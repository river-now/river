import * as Cause from "effect/Cause";
import * as Effect from "effect/Effect";
import * as Result from "effect/Result";
import { compareValuesForStructuralEquality } from "primitives-ts/value-comparison";
import type { AnyPatternMatch } from "../protocol/generated-types.ts";
import type { SearchObjectShape } from "../protocol/search.ts";
import type { DocumentAttrs } from "../protocol/wire.ts";
import type {
	CommittedFrame,
	CoreSlices,
	RouteEntry,
	FrameError,
} from "./core-state.ts";
import type { ClientCtx } from "./ctx.ts";
import { reportFailure } from "./events.ts";
import type {
	HostStylesheetSet,
	HostDocumentPlan,
	HostHistoryWrite,
	HostScrollTarget,
} from "./host.ts";
import { retainLayerResources } from "./layer-resources.ts";
import type { PreparedPage } from "./prepare.ts";
import { checkScopeClosed } from "./runtime.ts";
import { getCoreState, updateState } from "./state.ts";
import { readDestination } from "./targets.ts";
import type { CommitReason } from "./types.ts";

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
			readonly stage: "commit";
			readonly cause: unknown;
	  }
	| {
			readonly stage: "document";
			/** False when pre-mutation document validation failed before history or presentation changed. */
			readonly historyWritten: boolean;
			readonly cause: unknown;
	  };

type CommitInput = {
	readonly prepared: PreparedPage;
	/** The destination, including its hash. */
	readonly href: string;
	readonly historyState: unknown;
	readonly reason: CommitReason;
	/** `skip` leaves the host document untouched: initial server markup already reflects it. */
	readonly documentUpdate: "apply" | "skip";
	/** Attributes already present on the document when applying a replacement frame before any prior frame committed. */
	readonly previousDocumentAttrs?: DocumentAttrs;
	readonly historyEntry: HostHistoryWrite;
	readonly scrollIntent: HostScrollTarget | undefined;
	/** Fields that change in the same update that sets the frame. */
	readonly stateFields: Partial<CoreSlices> & {
		readonly lifecycle?: "ready" | "boot-failed";
	};
	/** Finalizes operation ownership before synchronous frame and state subscribers run, optionally supplying additional state fields for the atomic publication. */
	readonly beforePublishFn?: () => Partial<CoreSlices> | void;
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
		left: prevMatch.params,
		right: nextMatch.params,
	})
		? prevMatch.params
		: nextMatch.params;
	const splatValues = compareValuesForStructuralEquality({
		left: prevMatch.splatValues,
		right: nextMatch.splatValues,
	})
		? prevMatch.splatValues
		: nextMatch.splatValues;
	const input = compareValuesForStructuralEquality({
		left: prevMatch.input,
		right: nextMatch.input,
	})
		? prevMatch.input
		: nextMatch.input;
	const serverOutput = compareValuesForStructuralEquality({
		left: prevMatch.serverOutput,
		right: nextMatch.serverOutput,
	})
		? prevMatch.serverOutput
		: nextMatch.serverOutput;
	const resourceIdentityMatches =
		previous.layerResources === next.layerResources;
	const sameLayerAddress =
		previous.view === next.view &&
		params === prevMatch.params &&
		splatValues === prevMatch.splatValues;
	const keepPreviousResources =
		resourceIdentityMatches ||
		(sameLayerAddress &&
			next.view?.clientLoader === undefined &&
			!next.layerResources.used);
	const layerResources = keepPreviousResources
		? previous.layerResources
		: next.layerResources;
	const canReuseOutput =
		keepPreviousResources ||
		(!previous.layerResources.used && !next.layerResources.used);
	const clientOutput =
		canReuseOutput &&
		compareValuesForStructuralEquality({
			left: prevMatch.clientOutput,
			right: nextMatch.clientOutput,
		})
			? prevMatch.clientOutput
			: nextMatch.clientOutput;
	if (
		previous.view === next.view &&
		params === prevMatch.params &&
		splatValues === prevMatch.splatValues &&
		input === prevMatch.input &&
		serverOutput === prevMatch.serverOutput &&
		clientOutput === prevMatch.clientOutput &&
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
		} as AnyPatternMatch,
		view: next.view,
		layerResources,
	};
}

function registerFrameCommitWaiter(
	ctx: ClientCtx,
	revision: number,
	callbackFn: () => void,
): () => void {
	if (ctx.acknowledgedRevision >= revision) {
		callbackFn();
		return () => undefined;
	}
	let waiters = ctx.frameCommitWaiters.get(revision);
	if (waiters === undefined) {
		waiters = new Set();
		ctx.frameCommitWaiters.set(revision, waiters);
	}
	waiters.add(callbackFn);
	return () => {
		const bucket = ctx.frameCommitWaiters.get(revision);
		if (bucket === undefined) {
			return;
		}
		bucket.delete(callbackFn);
		if (bucket.size === 0) {
			ctx.frameCommitWaiters.delete(revision);
		}
	};
}

function applyScrollAndFocusForRevision(
	ctx: ClientCtx,
	revision: number,
): void {
	const frame = getCoreState(ctx).frame;
	const scroll = ctx.scrollApplication;
	if (
		frame === undefined ||
		frame.revision !== revision ||
		frame.scrollIntent === undefined ||
		scroll.kind !== "pending" ||
		scroll.revision !== revision
	) {
		return;
	}
	ctx.scrollApplication = { kind: "applied", revision };
	const applied = ctx.host.applyScrollAndFocus({
		target: frame.scrollIntent,
		moveFocus:
			frame.commitReason === "nav" || frame.commitReason === "popstate",
	});
	if (Result.isFailure(applied)) {
		reportFailure(ctx, "nav", applied.failure);
	}
}

/**
 * Returns an Effect that completes once `confirmFrameCommit` has been called
 * for `revision` (or a newer revision). Asynchronous adapters return this from
 * `RendererAdapter.awaitCommit`.
 */
export function awaitFrameCommit(
	ctx: ClientCtx,
	revision: number,
): Effect.Effect<void> {
	const effect = Effect.callback<void>((resume) => {
		if (ctx.acknowledgedRevision >= revision) {
			resume(Effect.void);
			return;
		}
		const unregister = registerFrameCommitWaiter(ctx, revision, () => {
			resume(Effect.void);
		});
		return Effect.sync(unregister);
	});
	awaitCommitTargets.set(effect, { ctx, revision });
	return effect;
}

/**
 * Releases all departing output closures that are still awaiting commit
 * confirmation during client teardown strictly after the renderer unmounts.
 */
export function releaseAllUnreleasedOutputs(ctx: ClientCtx): void {
	ctx.frameCommitWaiters.clear();
	const pending = Array.from(ctx.unreleasedDepartingOutputs);
	ctx.unreleasedDepartingOutputs.clear();
	for (const release of pending) {
		release();
	}
}

/**
 * Signals that the renderer has presented `revision` and unmounted departing
 * views. Synchronously settles any pending commit confirmations up to
 * `revision` (releasing departing output scopes) and applies scroll and focus
 * for `revision`.
 */
export function confirmFrameCommit(ctx: ClientCtx, revision: number): void {
	if (revision > ctx.acknowledgedRevision) {
		ctx.acknowledgedRevision = revision;
	}
	const readyRevisions = [...ctx.frameCommitWaiters.keys()]
		.filter((rev) => rev <= ctx.acknowledgedRevision)
		.sort((left, right) => left - right);
	for (const rev of readyRevisions) {
		const waiters = ctx.frameCommitWaiters.get(rev);
		if (waiters === undefined) {
			continue;
		}
		ctx.frameCommitWaiters.delete(rev);
		for (const notify of Array.from(waiters)) {
			notify();
		}
	}
	applyScrollAndFocusForRevision(ctx, revision);
}

/**
 * Two-phase atomic commit: first validate and plan head, document attributes,
 * and stylesheets with zero side effects; then write host history; then apply
 * the pre-planned document changes and publish the frame into `coreStateAtom`.
 * Departing output scopes are released once `RendererAdapter.awaitCommit`
 * confirms (synchronously when omitted or returning `void`, or asynchronously
 * after departing views unmount).
 */
export function commitFrame(
	ctx: ClientCtx,
	input: CommitInput,
): Result.Result<CommittedFrame, CommitFailure> {
	const previous = getCoreState(ctx).frame;
	const { prepared } = input;
	// Phase 1: validate and plan document updates with zero history or host mutation.
	let documentPlan: HostDocumentPlan | undefined;
	const selected = selectStylesheets(prepared, prepared.error);
	if (Result.isFailure(selected)) {
		return Result.fail({
			stage: "document",
			historyWritten: false,
			cause: selected.failure,
		});
	}
	const stylesheets = selected.success;
	const stylesheetsOnly = input.documentUpdate === "skip";
	const current = previous?.stylesheets ?? prepared.stylesheets;
	if (
		!stylesheetsOnly ||
		current.length !== stylesheets.length ||
		stylesheets.some((sheet, index) => sheet !== current[index])
	) {
		const planned = ctx.host.planDocumentUpdate({
			head: prepared.head,
			previousDocumentAttrs:
				previous?.documentAttrs ??
				input.previousDocumentAttrs ??
				prepared.documentAttrs,
			nextDocumentAttrs: prepared.documentAttrs,
			stylesheets,
			stylesheetsOnly,
		});
		if (Result.isFailure(planned)) {
			return Result.fail({
				stage: "document",
				historyWritten: false,
				cause: planned.failure,
			});
		}
		documentPlan = planned.success;
	}
	// Phase 2: write history before applying live document mutations so a rejected
	// history write leaves presentation untouched and raw head scripts observe
	// the destination URL.
	const written = ctx.host.writeHistoryEntry({
		href: input.href,
		historyState: input.historyState,
		historyEntry: input.historyEntry,
	});
	if (Result.isFailure(written)) {
		return Result.fail({ stage: "commit", cause: written.failure });
	}
	const entry = written.success;
	if (documentPlan !== undefined) {
		const applied = ctx.host.applyDocumentUpdate(documentPlan);
		if (Result.isFailure(applied)) {
			return Result.fail({
				stage: "document",
				historyWritten: true,
				cause: applied.failure,
			});
		}
	}
	const entries = prepared.entries.map((routeEntry, index) => {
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
	const takesHostEntry =
		input.historyEntry.kind === "adopt" ||
		input.historyEntry.kind === "boot";
	const href = takesHostEntry ? entry.href : input.href;
	// A renderer can present several revisions of one navigation together.
	// Transfer an unconsumed request to the latest in-place revision only.
	const pendingScroll =
		input.historyEntry.kind === "keep" &&
		ctx.scrollApplication.kind === "pending" &&
		previous?.revision === ctx.scrollApplication.revision
			? previous.scrollIntent
			: undefined;
	const frame: CommittedFrame = {
		...prepared,
		stylesheets,
		destination: readDestination(new URL(href)),
		revision: ++ctx.frameRevision,
		href,
		historyState: takesHostEntry ? entry.userState : input.historyState,
		entryKey: entry.entryKey,
		entryPosition: entry.position,
		entryNavigationIndex: entry.navigationIndex,
		entries,
		commitReason: input.reason,
		clientOnlySearchShapes,
		scrollIntent: input.scrollIntent ?? pendingScroll,
	};

	return publishFrame(ctx, frame, input);
}

/** A render failure retires layers just like navigation, without changing history. */
export function commitRenderFailure(
	ctx: ClientCtx,
	current: CommittedFrame,
	error: FrameError,
	stylesheets: HostStylesheetSet,
): Result.Result<CommittedFrame, CommitFailure> {
	return publishFrame(
		ctx,
		{
			...current,
			revision: ++ctx.frameRevision,
			entries: current.entries.slice(0, error.positionIndex),
			error,
			stylesheets,
			scrollIntent:
				ctx.scrollApplication.kind === "pending" &&
				ctx.scrollApplication.revision === current.revision
					? current.scrollIntent
					: undefined,
		},
		{ stateFields: {} },
	);
}

/** Retain the new frame before publication, release the previous frame after acknowledgment. */
function publishFrame(
	ctx: ClientCtx,
	frame: CommittedFrame,
	input: Pick<CommitInput, "stateFields" | "beforePublishFn">,
): Result.Result<CommittedFrame, CommitFailure> {
	const releaseNextOutputs = retainLayerResources(frame.entries);
	const releasePreviousOutputs = ctx.releaseFrameOutputs;
	ctx.releaseFrameOutputs = releaseNextOutputs;
	ctx.scrollApplication =
		frame.scrollIntent === undefined
			? { kind: "unavailable" }
			: { kind: "pending", revision: frame.revision };

	let releasedDeparting = false;
	function releaseDepartingOnce(): void {
		if (releasedDeparting) {
			return;
		}
		releasedDeparting = true;
		ctx.unreleasedDepartingOutputs.delete(releaseDepartingOnce);
		releasePreviousOutputs();
	}
	ctx.unreleasedDepartingOutputs.add(releaseDepartingOnce);

	const published = Result.try(() => {
		const extraFields = input.beforePublishFn?.();
		updateState(ctx, (state) => {
			const lifecycle = input.stateFields.lifecycle ?? state.lifecycle;
			if (lifecycle === "pre-boot" || lifecycle === "booting") {
				throw new Error(
					"A boot commit must select its ready or failed lifecycle.",
				);
			}
			return {
				...state,
				...input.stateFields,
				...extraFields,
				lifecycle,
				frame,
			};
		});
	});
	if (Result.isFailure(published)) {
		releaseDepartingOnce();
		return Result.fail({
			stage: "document",
			historyWritten: true,
			cause: published.failure,
		});
	}

	if (getCoreState(ctx).frame === frame) {
		ctx.immediatePacks.releaseUnmounted(frame);
		if (frame.error !== undefined) {
			ctx.activeImmediateReconciliation?.releaseHiddenWork(frame);
		}
	}

	const ackResult = Result.try(() => ctx.renderer.awaitCommit?.(frame));
	if (Result.isFailure(ackResult)) {
		releaseDepartingOnce();
		return Result.fail({
			stage: "document",
			historyWritten: true,
			cause: ackResult.failure,
		});
	}
	const ack = ackResult.success;
	if (ack === undefined) {
		releaseDepartingOnce();
	} else if (Effect.isEffect(ack)) {
		const target = awaitCommitTargets.get(ack);
		if (target !== undefined && target.ctx === ctx) {
			registerFrameCommitWaiter(ctx, target.revision, () => {
				releaseDepartingOnce();
			});
		} else {
			ctx.runtime.forkInScope(
				ctx.scope,
				ack.pipe(
					Effect.matchCause({
						onSuccess: () => {
							releaseDepartingOnce();
							applyScrollAndFocusForRevision(ctx, frame.revision);
						},
						onFailure: (cause) => {
							if (!Cause.hasInterruptsOnly(cause)) {
								reportFailure(
									ctx,
									"render",
									Cause.squash(cause),
								);
								releaseDepartingOnce();
							}
						},
					}),
				),
			);
		}
	} else {
		void ack.then(
			() => {
				if (!checkScopeClosed(ctx.scope)) {
					releaseDepartingOnce();
					applyScrollAndFocusForRevision(ctx, frame.revision);
				}
			},
			(cause) => {
				if (!checkScopeClosed(ctx.scope)) {
					reportFailure(ctx, "render", cause);
					releaseDepartingOnce();
				}
			},
		);
	}
	return Result.succeed(frame);
}
