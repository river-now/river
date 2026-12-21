import * as Cause from "effect/Cause";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import { compareValuesForStructuralEquality } from "primitives-ts/value-comparison";
import type { SearchObjectShape } from "../protocol/search.ts";
import { mergeSearchInput } from "../protocol/search.ts";
import type { DocumentAttrs } from "../protocol/wire.ts";
import { recordPreparedChain } from "./client-loaders.ts";
import type { CommittedFrame, RouteEntry, FrameError } from "./core-state.ts";
import type { ClientCtx } from "./ctx.ts";
import { RevalidationError } from "./errors.ts";
import { reportFailure } from "./events.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type { AnyPatternMatch } from "./generated-types.ts";
import { mountedEntry, sameHistoryEntry } from "./history.ts";
import type {
	HostStylesheetSet,
	HostDocumentPlan,
	HostHistoryEntry,
	HostHistoryFailure,
	HostHistoryWrite,
	HostScrollTarget,
} from "./host.ts";
import { runHistoryEffect, runHostEffect } from "./host.ts";
import { projectInvalidatedEntries } from "./immediate-reconciliation.ts";
import { retainLayerResources } from "./layer-resources.ts";
import { resumePageWork } from "./nav.ts";
import type { PreparedPage } from "./prepare.ts";
import { managedDocumentAttrs } from "./presentation.ts";
import type {
	FrameSource,
	MountedUpdate,
	Presentation,
} from "./presentation.ts";
import { bindFreshness, releaseFreshness } from "./refresh-waiters.ts";
import { refreshCommittedViews } from "./refresh.ts";
import { retireDocumentReads, retireMountedPageReads } from "./revalidation.ts";
import { prepareRouteRetirement, retireRouteReads } from "./route-cache.ts";
import { closeScope } from "./runtime.ts";
import { getCoreState, publishPageState } from "./state.ts";
import { readDestination } from "./targets.ts";
import type { FramePublication } from "./transitions.ts";
import { installClientEvent } from "./transitions.ts";
import type { CommitReason } from "./types.ts";

/** Apply local search to the visible matches without changing the inputs that produced the loaders' outputs. */
export function withClientOnlySearch(
	prepared: PreparedPage,
	url: URL,
): PreparedPage {
	return {
		...prepared,
		entries: prepared.entries.map((entry, index) => {
			const record = prepared.records[index];
			if (record?.clientOnlySearchShape === undefined) {
				return entry;
			}
			const input = mergeSearchInput({
				serverInput: record.searchInput,
				clientOnlySearchShape: record.clientOnlySearchShape,
				params: url.searchParams,
			});
			return {
				...entry,
				match: { ...entry.match, input } as AnyPatternMatch<RuntimeApp>,
			};
		}),
	};
}

/** Only successful ancestors and the active error component contribute styles. */
export function selectStylesheets(
	prepared: Pick<PreparedPage, "records" | "stylesheets">,
	failure: FrameError | undefined,
): Result.Result<HostStylesheetSet, Error> {
	const available = new Map(
		prepared.stylesheets.map((sheet) => [sheet.bundle, sheet]),
	);
	const active = new Set(
		prepared.records
			.slice(0, failure?.positionIndex)
			.flatMap((route) => route.cssBundles ?? []),
	);
	for (const sheet of failure?.presentation?.stylesheets ?? []) {
		active.add(sheet.bundle);
		available.set(sheet.bundle, sheet);
	}
	const stylesheets = [];
	for (const bundle of active) {
		const sheet = available.get(bundle);
		if (sheet === undefined) {
			return Result.fail(
				new Error(`Missing stylesheet handle for ${bundle}.`),
			);
		}
		stylesheets.push(sheet);
	}
	return Result.succeed(stylesheets);
}

export type CommitFailure =
	| {
			readonly stage: "superseded";
			readonly cause: Error;
			readonly interruptedEntry?: HostHistoryEntry | undefined;
	  }
	| ({
			readonly stage: "commit";
	  } & HostHistoryFailure)
	| {
			readonly stage: "document";
			/** False when pre-mutation document validation failed before history or presentation changed. */
			readonly historyWritten: boolean;
			/** Unpublished entry when the host changed before the document failed. */
			readonly interruptedEntry?: HostHistoryEntry;
			readonly cause: unknown;
	  };

type CommitInput = {
	readonly prepared: PreparedPage;
	readonly source: FrameSource;
	/** A direct navigation reserves its frame before it retires the previous candidate. */
	readonly reservation?: symbol;
	/** The destination, including its hash. */
	readonly href: string;
	readonly historyState: unknown;
	readonly reason: CommitReason;
	/** `skip` checks only the active styles. Data-only edits retain the installed set. */
	readonly documentUpdate: "apply" | "skip" | "retain";
	/** Attributes already present on the document when applying a replacement frame before any prior frame committed. */
	readonly previousDocumentAttrs?: DocumentAttrs;
	readonly historyEntry:
		| HostHistoryWrite
		| { readonly kind: "keep"; readonly entry: HostHistoryEntry };
	readonly scrollIntent: HostScrollTarget | undefined;
};

/** Maps Effects created by `awaitFrameCommit` back to their target revision so `confirmFrameCommit` can settle them synchronously. */
const awaitCommitTargets = new WeakMap<
	Effect.Effect<void>,
	{ readonly ctx: ClientCtx; readonly revision: number }
>();

/** Keeps the previous value at a position while it equals the next value. */
function reuseEntry(entries: {
	readonly previous: RouteEntry;
	readonly next: RouteEntry;
}): RouteEntry {
	const { previous, next } = entries;
	const prevMatch = previous.match;
	const nextMatch = next.match;
	if (prevMatch.pattern !== nextMatch.pattern) {
		return next;
	}
	const params = compareValuesForStructuralEquality({
		propertyOrder: "compare",
		left: prevMatch.params,
		right: nextMatch.params,
	})
		? prevMatch.params
		: nextMatch.params;
	const splatValues = compareValuesForStructuralEquality({
		propertyOrder: "compare",
		left: prevMatch.splatValues,
		right: nextMatch.splatValues,
	})
		? prevMatch.splatValues
		: nextMatch.splatValues;
	const input = compareValuesForStructuralEquality({
		propertyOrder: "compare",
		left: prevMatch.input,
		right: nextMatch.input,
	})
		? prevMatch.input
		: nextMatch.input;
	const serverOutput = compareValuesForStructuralEquality({
		propertyOrder: "compare",
		left: prevMatch.serverOutput,
		right: nextMatch.serverOutput,
	})
		? prevMatch.serverOutput
		: nextMatch.serverOutput;
	const resourceIdentityMatches =
		previous.layerResources === next.layerResources;
	const sameLayerAddress =
		previous.view === next.view &&
		previous.hasClientLoader === next.hasClientLoader &&
		params === prevMatch.params &&
		splatValues === prevMatch.splatValues;
	const keepPreviousResources =
		resourceIdentityMatches ||
		(sameLayerAddress &&
			!next.hasClientLoader &&
			!next.layerResources.used);
	const layerResources = keepPreviousResources
		? previous.layerResources
		: next.layerResources;
	// A client loader can return any application object, including a proxy
	// or a resource with private state. Only the loader can reuse that value.
	const clientOutput = nextMatch.clientOutput;
	if (
		previous.view === next.view &&
		previous.hasClientLoader === next.hasClientLoader &&
		params === prevMatch.params &&
		splatValues === prevMatch.splatValues &&
		Object.is(input, prevMatch.input) &&
		Object.is(serverOutput, prevMatch.serverOutput) &&
		Object.is(clientOutput, prevMatch.clientOutput) &&
		layerResources === previous.layerResources
	) {
		return previous;
	}
	return {
		match: {
			pattern: nextMatch.pattern,
			params,
			splatValues,
			input,
			serverOutput,
			clientOutput,
		} as AnyPatternMatch<RuntimeApp>,
		view: next.view,
		hasClientLoader: next.hasClientLoader,
		layerResources,
	};
}

function registerFrameCommitWaiter(
	ctx: ClientCtx,
	revision: number,
	callbackFn: (outcome: "confirmed" | "disposed") => void,
): () => void {
	if (ctx.decisions.presentation.acknowledged >= revision) {
		callbackFn("confirmed");
		return () => undefined;
	}
	if (getCoreState(ctx).lifecycle === "disposed") {
		callbackFn("disposed");
		return () => undefined;
	}
	installClientEvent(ctx, {
		kind: "presentation",
		event: { kind: "observe", revision, waiter: callbackFn },
	});
	return () => {
		installClientEvent(ctx, {
			kind: "presentation",
			event: { kind: "withdraw", revision, waiter: callbackFn },
		});
	};
}

function applyScrollAndFocusForRevision(
	ctx: ClientCtx,
	revision: number,
): void {
	const { frame, lifecycle } = getCoreState(ctx);
	if (
		lifecycle !== "ready" ||
		frame === undefined ||
		frame.revision !== revision ||
		frame.scrollIntent === undefined ||
		installClientEvent(ctx, {
			kind: "presentation",
			event: { kind: "apply-scroll", revision },
		}).kind !== "apply-scroll"
	) {
		return;
	}
	applyScrollAndFocus(ctx, {
		target: frame.scrollIntent,
		moveFocus:
			frame.commitReason === "nav" || frame.commitReason === "popstate",
	});
}

export function applyScrollAndFocus(
	ctx: ClientCtx,
	input: Parameters<ClientCtx["host"]["applyScrollAndFocus"]>[0],
): void {
	const applied = runHostEffect(() => ctx.host.applyScrollAndFocus(input));
	if (Result.isFailure(applied)) {
		reportFailure(ctx, "nav", applied.failure);
	}
}

/**
 * Returns an Effect that completes once `confirmFrameCommit` has been called
 * for `revision` (or a newer revision). Asynchronous UI adapters return this from
 * `UiAdapter.awaitCommit`.
 */
export function awaitFrameCommit(
	ctx: ClientCtx,
	revision: number,
): Effect.Effect<void> {
	const effect = Effect.callback<void>((resume) => {
		const unregister = registerFrameCommitWaiter(
			ctx,
			revision,
			(outcome) => {
				resume(
					outcome === "confirmed" ? Effect.void : Effect.interrupt,
				);
			},
		);
		return Effect.sync(unregister);
	});
	awaitCommitTargets.set(effect, { ctx, revision });
	return effect;
}

/** Waiting for presentation cannot block unmount. Departing outputs stay
 * owned by the client until the renderer has finished unmounting. */
export function interruptFrameCommitWaiters(presentation: Presentation): void {
	for (const target of presentation.pending.values()) {
		for (const notify of target.waiters) {
			notify("disposed");
		}
	}
}

/** Release all outputs after the renderer has unmounted. */
export function releaseFrameOutputs(
	presentation: Presentation,
	frame: CommittedFrame | undefined,
): void {
	for (const target of presentation.pending.values()) {
		target.releaseDeparting?.();
	}
	frame?.releaseOutputs();
}

/**
 * Signals that the renderer has presented `revision` and unmounted departing
 * views. Synchronously settles any pending commit confirmations up to
 * `revision` (releasing departing output scopes) and applies scroll and focus
 * for `revision`.
 */
export function confirmFrameCommit(ctx: ClientCtx, revision: number): void {
	const decision = installClientEvent(ctx, {
		kind: "presentation",
		event: { kind: "acknowledge", revision },
	});
	if (decision.kind !== "release") {
		return;
	}
	// The transition detached every covered revision before any release or
	// observer can synchronously publish another frame or dispose the client.
	for (const target of decision.confirmed) {
		target.releaseDeparting?.();
	}
	for (const target of decision.confirmed) {
		for (const notify of target.waiters) {
			notify("confirmed");
		}
	}
	applyScrollAndFocusForRevision(ctx, revision);
}

function recoverDocument(ctx: ClientCtx, owner: symbol, cause: unknown): void {
	// A callback may already have closed the initiating fiber. Drive the
	// obligation synchronously while this writer still owns the host.
	const reloaded = runHostEffect(() => ctx.host.reloadDocument());
	const recovery = installClientEvent(ctx, {
		kind: "presentation",
		event: {
			kind: "document-recovery",
			owner,
			outcome: Result.isSuccess(reloaded) ? "accepted" : "refused",
		},
	});
	const exit = Exit.fail(new RevalidationError({ reason: "page", cause }));
	if (recovery.kind === "retire-document") {
		retireDocumentReads(ctx, { exit });
	} else if (recovery.kind === "retire-mounted") {
		retireMountedPageReads(ctx, { skipRevalidate: true, exit })();
	}
	reportFailure(ctx, "nav", cause);
	if (Result.isFailure(reloaded)) {
		reportFailure(ctx, "nav", reloaded.failure);
	}
}

function supersededCommit(
	interruptedEntry?: HostHistoryEntry,
): Result.Result<CommittedFrame, CommitFailure> {
	return Result.fail({
		stage: "superseded",
		cause: new Error("The frame lost permission to publish."),
		interruptedEntry,
	});
}

/**
 * Two-phase atomic commit: first validate and plan head, document attributes,
 * and stylesheets with zero side effects; then write host history; then apply
 * the pre-planned document changes and publish the frame into `coreStateAtom`.
 * Departing output scopes are released once `UiAdapter.awaitCommit`
 * confirms (synchronously when omitted or returning `void`, or asynchronously
 * after departing views unmount).
 */
export function commitFrame(
	ctx: ClientCtx,
	input: CommitInput,
): Result.Result<CommittedFrame, CommitFailure> {
	const result = commitReservedFrame(ctx, input);
	// A failed navigation still owns any movement until it records the
	// interrupted entry and settles recovery. The other writers can release
	// deferred requests as soon as the visible frame and host agree.
	if (
		Result.isSuccess(result) ||
		ctx.decisions.navigation.kind === "idle" ||
		(input.source.kind !== "navigation" &&
			input.source.kind !== "immediate" &&
			input.source.kind !== "local")
	) {
		resumePageWork(ctx);
	}
	return result;
}

export function clearSessionDocument(
	ctx: ClientCtx,
	previousDocumentAttrs: DocumentAttrs | undefined,
): void {
	const host = ctx.host;
	if (
		previousDocumentAttrs === undefined ||
		host.moduleDelivery === "bundled"
	) {
		return;
	}
	const cleared = runHostEffect(() => {
		const plan = host.planDocumentUpdate({
			head: [],
			previousDocumentAttrs,
			nextDocumentAttrs: { html: {}, head: {}, body: {} },
			stylesheets: [],
		});
		return Result.isFailure(plan)
			? Result.fail(plan.failure)
			: host.applyDocumentUpdate(plan.success);
	});
	if (Result.isFailure(cleared)) {
		reportFailure(ctx, "client-output-cleanup", cleared.failure);
	}
}

function commitReservedFrame(
	ctx: ClientCtx,
	input: CommitInput,
): Result.Result<CommittedFrame, CommitFailure> {
	const previous = getCoreState(ctx).frame;
	const { prepared } = input;
	const owner = input.reservation ?? Symbol();
	if (
		(input.source.kind !== "current" &&
			prepared.generation !== ctx.generation) ||
		(input.reservation === undefined
			? installClientEvent(ctx, {
					kind: "presentation",
					event: { kind: "reserve", owner, source: input.source },
				}).kind !== "reserved"
			: ctx.decisions.presentation.reservation?.owner !== owner ||
				ctx.decisions.presentation.reservation.source !== input.source)
	) {
		return supersededCommit();
	}
	function abandon(cause: unknown): boolean {
		const outcome = installClientEvent(ctx, {
			kind: "presentation",
			event: { kind: "abandon", owner },
		});
		if (outcome.kind !== "reload-document") {
			return outcome.kind === "abandoned" && outcome.historyWritten;
		}
		recoverDocument(ctx, owner, cause);
		return outcome.historyWritten;
	}
	// Phase 1: validate and plan document updates with zero history or host mutation.
	let documentPlan: HostDocumentPlan | undefined;
	const selected =
		input.documentUpdate === "retain" && previous !== undefined
			? Result.succeed(previous.stylesheets)
			: selectStylesheets(prepared, prepared.error);
	if (Result.isFailure(selected)) {
		return Result.fail({
			stage: "document",
			historyWritten: abandon(selected.failure),
			cause: selected.failure,
		});
	}
	const stylesheets = selected.success;
	const ownership = ctx.decisions.presentation.documentOwnership;
	const previousDocumentAttrs =
		ownership.kind === "unpublished"
			? managedDocumentAttrs(ownership)
			: (previous?.documentAttrs ??
				input.previousDocumentAttrs ??
				prepared.documentAttrs);
	const stylesheetsOnly = input.documentUpdate !== "apply";
	const current = previous?.stylesheets ?? prepared.stylesheets;
	if (
		ctx.host.moduleDelivery !== "bundled" &&
		(!stylesheetsOnly ||
			current.length !== stylesheets.length ||
			stylesheets.some((sheet, index) => sheet !== current[index]))
	) {
		const host = ctx.host;
		const planned = runHostEffect(() => {
			return host.planDocumentUpdate({
				head: prepared.head,
				previousDocumentAttrs,
				nextDocumentAttrs: prepared.documentAttrs,
				stylesheets,
				stylesheetsOnly,
			});
		});
		if (Result.isFailure(planned)) {
			return Result.fail({
				stage: "document",
				historyWritten: abandon(planned.failure),
				cause: planned.failure,
			});
		}
		documentPlan = planned.success;
	}
	const entries =
		input.documentUpdate === "retain"
			? prepared.entries
			: prepared.entries.map((routeEntry, index) => {
					const earlier =
						previous?.generation === prepared.generation
							? previous.entries[index]
							: undefined;
					return earlier === undefined
						? routeEntry
						: reuseEntry({ previous: earlier, next: routeEntry });
				});
	const clientOnlySearchShapes: Array<SearchObjectShape> = [];
	for (const record of prepared.records) {
		if (record.clientOnlySearchShape !== undefined) {
			clientOnlySearchShapes.push(record.clientOnlySearchShape);
		}
	}
	const historyEntry = input.historyEntry;
	if (historyEntry.kind !== "keep" && historyEntry.expected !== undefined) {
		const observed = runHostEffect(() => ctx.host.readHistoryEntry());
		if (
			Result.isFailure(observed) ||
			!sameHistoryEntry({
				expected: historyEntry.expected,
				observed: observed.success,
			})
		) {
			const cause = Result.isFailure(observed)
				? observed.failure
				: new Error(
						"The expected history entry changed before the write.",
					);
			abandon(cause);
			return input.source.kind === "refresh" && Result.isSuccess(observed)
				? supersededCommit()
				: Result.fail({ stage: "commit", cause });
		}
	}
	// Phase 2: write history before applying live document mutations so a rejected
	// history write leaves presentation untouched and raw head scripts observe
	// the destination URL.
	if (
		installClientEvent(ctx, {
			kind: "presentation",
			event: { kind: "write-history", owner },
		}).kind !== "write-history"
	) {
		return supersededCommit();
	}
	const written =
		historyEntry.kind === "keep"
			? Result.succeed(historyEntry.entry)
			: runHistoryEffect(() => {
					return ctx.host.writeHistoryEntry({
						href: input.href,
						historyState: input.historyState,
						historyEntry,
					});
				});
	if (Result.isFailure(written)) {
		const { cause, unrestored } = written.failure;
		abandon(cause);
		return Result.fail({
			stage: "commit",
			cause,
			...(unrestored === undefined ? {} : { unrestored }),
		});
	}
	const entry = written.success;
	if (
		(historyEntry.kind === "adopt" || historyEntry.kind === "boot") &&
		(entry.href !== input.href ||
			(historyEntry.expected.entryKey !== undefined &&
				entry.entryKey !== historyEntry.expected.entryKey))
	) {
		// The host checked user state before serialization. A clone may
		// contain new object identities, and adoption can assign a first key.
		const cause = new Error("The host adopted a different history entry.");
		abandon(cause);
		return input.source.kind === "refresh"
			? supersededCommit()
			: Result.fail({ stage: "commit", cause });
	}
	const documentUpdate =
		documentPlan === undefined
			? undefined
			: {
					previous: previousDocumentAttrs,
					next: prepared.documentAttrs,
					stylesheetsOnly,
				};
	const outcome = installClientEvent(ctx, {
		kind: "presentation",
		event: {
			kind: "history-written",
			owner,
			departure: previous?.revision ?? 0,
			documentUpdate,
		},
	});
	if (outcome.kind !== "history-written") {
		// An invalidation can defer retirement, or a new navigation can
		// supersede this writer. Only the still-visible departure needs help.
		return supersededCommit(
			outcome.kind === "recover-history" &&
				(input.historyEntry.kind === "write" ||
					input.historyEntry.kind === "adopt")
				? entry
				: undefined,
		);
	}
	if (
		documentUpdate !== undefined &&
		documentPlan !== undefined &&
		ctx.host.moduleDelivery !== "bundled"
	) {
		const host = ctx.host;
		const applied = runHostEffect(() =>
			host.applyDocumentUpdate(documentPlan),
		);
		// A script can end the session during this synchronous host call.
		// The writer must clear the document after the host finishes mutating it.
		if (
			ctx.decisions.presentation.documentOwnership.kind ===
			"session-ended"
		) {
			clearSessionDocument(ctx, managedDocumentAttrs(documentUpdate));
			return supersededCommit();
		}
		if (Result.isFailure(applied)) {
			if (!abandon(applied.failure)) {
				return supersededCommit(entry);
			}
			return Result.fail({
				stage: "document",
				historyWritten: true,
				interruptedEntry: entry,
				cause: applied.failure,
			});
		}
	}
	const takesHostEntry =
		input.historyEntry.kind === "adopt" ||
		input.historyEntry.kind === "boot";
	const href = takesHostEntry ? entry.href : input.href;
	const publication = installClientEvent(ctx, {
		kind: "publish",
		writer: prepared.cacheWrite.owner,
		readSequence: prepared.readSequence,
		failed: prepared.error !== undefined,
		routes:
			previous !== undefined &&
			previous.assetBuildId !== prepared.assetBuildId
				? prepareRouteRetirement(undefined, prepared.cacheWrite)
				: undefined,
		event: {
			kind: "publish",
			owner,
			releaseDeparting: previous?.releaseOutputs,
			scroll:
				input.scrollIntent !== undefined
					? "new"
					: input.historyEntry.kind === "keep"
						? "transfer"
						: "none",
		},
	});
	if (publication === undefined) {
		const cause = new Error(
			"The page was invalidated during its document update.",
		);
		if (
			abandon(cause) &&
			(documentPlan !== undefined || historyEntry.kind !== "keep")
		) {
			// Head scripts can already have run. Restoring history alone
			// cannot make this document represent the old page again.
			return Result.fail({
				stage: "document",
				historyWritten: true,
				interruptedEntry: entry,
				cause,
			});
		}
		return supersededCommit(entry);
	}
	if (publication.render === "preserve" && previous !== undefined) {
		const frame = {
			...previous,
			stylesheets,
			error: prepared.error,
			records: prepared.records,
			immediatePacks: prepared.immediatePacks,
		};
		publishPageState(ctx, { frame });
		return Result.succeed(frame);
	}
	const publishedEntries =
		publication.source.kind === "local"
			? projectInvalidatedEntries(ctx, {
					entries,
					records: prepared.records,
					readSequence: prepared.readSequence,
				})
			: entries;
	const frame: CommittedFrame = {
		...prepared,
		releaseOutputs: retainLayerResources(publishedEntries),
		stylesheets,
		destination: readDestination(new URL(href)),
		revision: publication.revision,
		href,
		historyState: takesHostEntry ? entry.userState : input.historyState,
		entryKey: entry.entryKey,
		historyStateRevision: entry.stateRevision,
		entryPosition: entry.position,
		entryNavigationIndex: entry.navigationIndex,
		entries: publishedEntries,
		commitReason: input.reason,
		clientOnlySearchShapes,
		scrollIntent: publication.transferScroll
			? previous?.scrollIntent
			: input.scrollIntent,
	};

	const observers =
		publication.freshness === undefined
			? undefined
			: bindFreshness(
					publication.freshness,
					frame.error === undefined
						? Exit.succeed({ kind: "revalidated" })
						: Exit.fail(
								new RevalidationError({
									reason: "page",
									cause: frame.error.error,
								}),
							),
				);
	const result = publishFrame(ctx, frame, publication);
	if (Result.isFailure(result)) {
		if (
			installClientEvent(ctx, {
				kind: "presentation",
				event: {
					kind: "confirmation-failed",
					owner,
					revision: frame.revision,
					source: publication.source,
				},
			}).kind === "reload-document"
		) {
			recoverDocument(ctx, owner, result.failure.cause);
		}
		observers?.deliver(
			Exit.fail(
				new RevalidationError({
					reason: "page",
					cause: result.failure.cause,
				}),
			),
		);
	} else {
		observers?.deliver();
	}
	if (
		Result.isSuccess(result) &&
		frame.readSequence !== previous?.readSequence
	) {
		const current = getCoreState(ctx);
		if (
			current.lifecycle === "ready" &&
			current.frame?.readSequence === frame.readSequence &&
			current.frame.error === undefined
		) {
			recordPreparedChain(ctx.clientLoaderRegistry, frame);
		}
	}
	return result;
}

/** Keep history and scroll on a change to the mounted frame. The reservation
 * includes the exact revision from which the change was derived. */
export function commitMountedFrame(
	ctx: ClientCtx,
	input: {
		readonly current: CommittedFrame;
		readonly prepared: PreparedPage;
		readonly update: MountedUpdate;
	},
): Result.Result<CommittedFrame, CommitFailure> {
	const { current, update } = input;
	return commitFrame(ctx, {
		source: { kind: "current", revision: current.revision, update },
		prepared: input.prepared,
		documentUpdate:
			update.kind === "server"
				? "apply"
				: update.kind === "data" ||
					  update.kind === "layer" ||
					  update.kind === "asset-metadata"
					? "retain"
					: "skip",
		href: current.href,
		historyState: current.historyState,
		reason: current.commitReason,
		historyEntry: {
			kind: "keep",
			entry: mountedEntry(current),
		},
		scrollIntent: undefined,
	});
}

/** Retain the new frame before publication, release the previous frame after acknowledgment. */
function publishFrame(
	ctx: ClientCtx,
	frame: CommittedFrame,
	publication: FramePublication,
): Result.Result<CommittedFrame, CommitFailure> {
	// The host accepted this commit. Withdraw old ownership before publishing,
	// then run the detached finalizers with the new frame visible. They can
	// synchronously invalidate the incoming read.
	const replaced = publication.departingReconciliation;
	const retarget = publication.retargetRefresh;
	const wake = retarget?.locationChanged;
	if (retarget !== undefined) {
		retarget.locationChanged = Deferred.makeUnsafe<void>();
	}
	const deploymentChanged = publication.routes !== undefined;
	if (deploymentChanged) {
		ctx.clientLoaderRegistry.clearDeployment();
	}
	const releasePacks = deploymentChanged
		? ctx.immediatePacks.retire()
		: undefined;
	const releaseRoutes = deploymentChanged
		? retireRouteReads(ctx, undefined, frame.cacheWrite, publication.routes)
		: undefined;
	const published = Result.try(() => {
		const navigated =
			publication.source.kind === "navigation" ||
			publication.source.kind === "immediate" ||
			publication.source.kind === "local";
		publishPageState(ctx, {
			frame,
			...(navigated
				? {
						lastNavResult: Exit.succeed({
							kind: "committed",
							href: frame.href,
						}),
					}
				: {}),
			beforeNotifyFn: () => {
				const current = getCoreState(ctx);
				if (
					current.lifecycle === "ready" &&
					current.frame.revision === frame.revision
				) {
					refreshCommittedViews(current.frame.entries);
				}
			},
		});
	});
	if (wake !== undefined) {
		Deferred.doneUnsafe(wake, Effect.void);
	}
	if (replaced !== undefined) {
		closeScope(replaced.scope);
	}
	if (publication.freshness !== undefined) {
		releaseFreshness(
			publication.freshness,
			publication.source.kind === "refresh" ? "refresh" : "other",
		);
	}
	releasePacks?.();
	releaseRoutes?.();
	if (Result.isFailure(published)) {
		return Result.fail({
			stage: "document",
			historyWritten: true,
			cause: published.failure,
		});
	}

	const current = getCoreState(ctx);
	if (
		current.lifecycle === "ready" &&
		current.frame.revision === frame.revision
	) {
		ctx.immediatePacks.releaseUnmounted(current.frame);
		if (current.frame.error !== undefined) {
			ctx.decisions.reconciliation?.releaseHiddenWork(current.frame);
		}
	}

	if (publication.source.kind === "boot") {
		// The first frame has no departing views. The renderer can confirm
		// its initial presentation only after its root has mounted.
		return Result.succeed(frame);
	}
	return requestFrameConfirmation(ctx, frame);
}

export function requestFrameConfirmation(
	ctx: ClientCtx,
	frame: CommittedFrame,
): Result.Result<CommittedFrame, CommitFailure> {
	// A subscriber can update CSS metadata without changing the rendered
	// revision. The renderer must still confirm that revision exactly once.
	const current = getCoreState(ctx);
	if (
		current.lifecycle !== "ready" ||
		current.frame.revision !== frame.revision
	) {
		return Result.succeed(frame);
	}
	const ackResult = Result.try(() =>
		ctx.renderer.awaitCommit?.(current.frame),
	);
	if (Result.isFailure(ackResult)) {
		return Result.fail({
			stage: "document",
			historyWritten: true,
			cause: ackResult.failure,
		});
	}
	const ack = ackResult.success;
	const revision = frame.revision;
	if (ack === undefined) {
		confirmFrameCommit(ctx, revision);
	} else if (Effect.isEffect(ack)) {
		const target = awaitCommitTargets.get(ack);
		if (target?.ctx !== ctx || target.revision !== revision) {
			const fiber = ctx.runtime.forkInScope(ctx.scope, ack, {
				onExit: (exit) => {
					if (Exit.isSuccess(exit)) {
						confirmFrameCommit(ctx, revision);
					} else if (!Cause.hasInterruptsOnly(exit.cause)) {
						reportFailure(ctx, "render", Cause.squash(exit.cause));
					}
				},
			});
			if (fiber !== undefined && fiber.pollUnsafe() === undefined) {
				registerFrameCommitWaiter(ctx, revision, () =>
					fiber.interruptUnsafe(),
				);
			}
		}
	} else {
		void ack.then(
			() => confirmFrameCommit(ctx, revision),
			(cause) => {
				if (ctx.decisions.lifecycle !== "disposed") {
					reportFailure(ctx, "render", cause);
				}
			},
		);
	}
	return Result.succeed(frame);
}
