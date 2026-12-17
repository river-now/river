import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import {
	PATTERN_PROTOCOL,
	TRANSITION_MODE_PROTOCOL,
} from "../protocol/contract.ts";
import { mergeSearchInput } from "../protocol/search.ts";
import type { NavPayload, RouteRecord } from "../protocol/wire.ts";
import { awaitCandidate, getActiveCandidate } from "./candidate-slot.ts";
import type { RunningClientLoader } from "./client-loaders.ts";
import {
	createConfirmation,
	reportClientLoaderFailure,
	startClientLoader,
	summarizeMatches,
} from "./client-loaders.ts";
import { commitFrame, withClientOnlySearch } from "./commit.ts";
import type { CommittedFrame, RouteEntry } from "./core-state.ts";
import type { ClientCtx } from "./ctx.ts";
import { prepareErrorView } from "./error-view.ts";
import { RevalidationError } from "./errors.ts";
import { reportFailure } from "./events.ts";
import {
	failAttempt,
	getFreshnessAttempt,
	retireDemand,
	satisfyDemand,
} from "./freshness.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type { AnyPatternMatch } from "./generated-types.ts";
import type { HostHistoryEntry } from "./host.ts";
import { preparePageAssets } from "./host.ts";
import type {
	ImmediateLayerPlan,
	ImmediateTransitionPlan,
} from "./immediate-packs.ts";
import { toBrowserPageError, toServerPageError } from "./page-error.ts";
import type {
	Preparation,
	PreparationOutcome,
	PreparedPage,
} from "./prepare.ts";
import { prepareFullPage } from "./prepare.ts";
import { readPage } from "./read-page.ts";
import { applyFreshness } from "./revalidation.ts";
import type { RouteCacheWrite } from "./route-cache.ts";
import {
	acceptRouteRecords,
	createClientLoaderInputCheck,
	createRouteCacheWrite,
	recordBuildSkewAndRetire,
	recordPagePreparationTime,
	retainCommittedFrameOutputs,
	retainLayerEntries,
	takePrefetchForNav,
	holdRouteCacheWrite,
} from "./route-cache.ts";
import { addSyncFinalizer, checkScopeClosed, closeScope } from "./runtime.ts";
import { getCoreState } from "./state.ts";
import {
	checkNavigableOrigin,
	readDestination,
	resolveHttpRedirectUrl,
} from "./targets.ts";
import type { LayerDataState } from "./types.ts";

/*
Background reconciliation for committed immediate transitions.
Runs concurrent `clientLoader`s and optional server `readPage` reconciliation
inside a cancellable Effect `Scope`, updating the live committed frame in place
without unmounting mounted layouts or views, handling redirects by replacing
the optimistic history entry, rendering domain errors at the failed route, reloading on build skew, and offering in-place `retryFn` recovery
on transport or offline errors.
*/

/** Interrupts any active immediate reconciliation and clears it from `ctx`. */
export function cancelActiveImmediateReconciliation(ctx: ClientCtx): void {
	const active = ctx.activeImmediateReconciliation;
	if (active === undefined) {
		return;
	}
	ctx.activeImmediateReconciliation = undefined;
	closeScope(active.scope);
}

function readCurrentKeepEntry(frame: CommittedFrame): HostHistoryEntry {
	return {
		href: frame.href,
		userState: frame.historyState,
		entryKey: frame.entryKey,
		position: frame.entryPosition,
		navigationIndex: frame.entryNavigationIndex,
	};
}

type InPlaceUpdate = {
	readonly baseFrame: CommittedFrame;
	readonly entries: ReadonlyArray<RouteEntry>;
} & (
	| {
			readonly kind: "layer";
			readonly transferredOutput?:
				| {
						readonly positionIndex: number;
						readonly preparedAt: number;
				  }
				| undefined;
	  }
	| {
			readonly kind: "server";
			readonly preparedAt: number;
			readonly read: Pick<
				PreparedPage,
				| "coherence"
				| "cacheWrite"
				| "readSequence"
				| "records"
				| "serverFailure"
				| "immediatePacks"
				| "head"
				| "documentAttrs"
				| "stylesheets"
				| "error"
			> & { readonly guaranteedPrefixLength: number };
	  }
);

function commitInPlaceUpdate(
	ctx: ClientCtx,
	input: InPlaceUpdate,
): CommittedFrame | undefined {
	// During a server reconciliation only the mounted shell has reused
	// timestamps. A local transition can also adopt a complete client output.
	let reusedLayerPreparedAt = input.baseFrame.reusedLayerPreparedAt;
	if (input.kind === "layer" && input.transferredOutput !== undefined) {
		const { positionIndex, preparedAt } = input.transferredOutput;
		const mountedPreparedAt = reusedLayerPreparedAt?.get(positionIndex);
		reusedLayerPreparedAt = new Map(reusedLayerPreparedAt).set(
			positionIndex,
			mountedPreparedAt === undefined
				? preparedAt
				: Math.min(mountedPreparedAt, preparedAt),
		);
	}
	// A new server answer replaces its sequence and cache write together.
	const prepared: PreparedPage = {
		...input.baseFrame,
		...(input.kind === "server"
			? { ...input.read, preparedAt: input.preparedAt }
			: {}),
		reusedLayerPreparedAt,
		entries: input.entries,
	};
	const committed = commitFrame(ctx, {
		prepared,
		href: input.baseFrame.href,
		historyState: input.baseFrame.historyState,
		reason: input.baseFrame.commitReason,
		documentUpdate: input.kind === "server" ? "apply" : "skip",
		historyEntry: {
			kind: "keep",
			entry: readCurrentKeepEntry(input.baseFrame),
		},
		scrollIntent: undefined,
		stateFields: {},
	});
	if (Result.isFailure(committed)) {
		reportFailure(ctx, "nav", committed.failure.cause);
		return undefined;
	}
	return committed.success;
}

/**
 * Starts concurrent `clientLoader`s and background server reconciliation for
 * an immediately committed destination frame.
 */
export function startImmediateReconciliation(
	ctx: ClientCtx,
	input: {
		readonly url: URL;
		readonly historyState: unknown;
		readonly skipWorkIndicator: boolean;
		readonly plan: ImmediateTransitionPlan;
		readonly committedFrame: CommittedFrame;
	},
): void {
	const { url, plan, committedFrame } = input;
	// A synchronous subscriber may already have committed a newer navigation.
	if (
		getCoreState(ctx).frame?.readSequence !== committedFrame.readSequence ||
		ctx.generation !== committedFrame.generation
	) {
		return;
	}
	const destination = readDestination(url);
	const generation = committedFrame.generation;

	const prefetch = takePrefetchForNav(
		ctx,
		destination,
		committedFrame.coherence !== undefined,
	);
	if (!plan.needsServerReconciliation && !plan.needsClientLoaders) {
		if (prefetch !== undefined) {
			closeScope(prefetch.preparation.scope);
		}
		// A local transition keeps the mounted shell. Its outputs belong
		// to the original page, so only cache layers from this pack.
		retainLayerEntries(
			ctx,
			committedFrame,
			plan.layers.map((layer) => layer.positionIndex),
		);
		applyFreshness(
			ctx,
			satisfyDemand(ctx.freshness, {
				sequence: committedFrame.readSequence,
			}),
		);
		return;
	}

	// A server failure still truncates the chain. Within the surviving prefix
	// the shell keeps both outputs and the resources that produced them.
	function withMountedShell(records: ReadonlyArray<RouteRecord>) {
		return records.map((record, index) => {
			const mounted = plan.prepared.records[index];
			return index < plan.mountedPrefixLength &&
				mounted?.pattern === record.pattern
				? { ...record, serverOutput: mounted.serverOutput }
				: record;
		});
	}

	// A failure that only shortens the chain keeps its successful prefix.
	function requiresReplacement(input: {
		readonly assetBuildId: string;
		readonly records: ReadonlyArray<RouteRecord>;
		readonly failed: boolean;
	}): boolean {
		return (
			input.assetBuildId !== plan.prepared.assetBuildId ||
			(!input.failed &&
				(input.records.length !== plan.prepared.records.length ||
					input.records.at(-1)?.pattern ===
						PATTERN_PROTOCOL.notFoundPattern)) ||
			input.records.some(
				(record, index) =>
					record.pattern !== plan.prepared.records[index]?.pattern,
			)
		);
	}

	// A completed prefetch can have exposed a different shell to its client
	// loaders. Reuse its server read independently of those client results.
	const resolved = prefetch?.work.confirmation.resolved;
	const prefetchedReplacement =
		resolved !== undefined &&
		requiresReplacement({
			assetBuildId: resolved.assetBuildId,
			records: resolved.records,
			failed: resolved.route.kind === "failed",
		});
	const sameAnswer =
		resolved === undefined ||
		(!prefetchedReplacement &&
			(plan.needsServerReconciliation
				? createClientLoaderInputCheck(
						withMountedShell(resolved.records),
					)(resolved.records)
				: resolved.route.kind === "complete" &&
					createClientLoaderInputCheck(plan.prepared.records)(
						resolved.records,
					)));
	const adopted =
		plan.needsServerReconciliation || sameAnswer ? prefetch : undefined;
	// A transferred loader keeps the prefetch time only if the whole prefetch
	// had finished at adoption. Otherwise the loader settles independently.
	const prefetchedAt = adopted?.work.cacheWrite.firstPreparedAt;
	if (prefetch !== undefined && adopted === undefined) {
		closeScope(prefetch.preparation.scope);
	}

	const scope = Scope.forkUnsafe(ctx.scope, "sequential");
	// Local query and history updates retain the committed scope. A replacement
	// commit retires it before any subscribers can start work for the next page.
	ctx.activeImmediateReconciliation = { scope, releaseHiddenWork };
	function cancel(): void {
		if (ctx.activeImmediateReconciliation?.scope === scope) {
			cancelActiveImmediateReconciliation(ctx);
		}
	}

	function checkStillActive(): boolean {
		const core = getCoreState(ctx);
		return (
			!checkScopeClosed(scope) &&
			ctx.activeImmediateReconciliation?.scope === scope &&
			core.lifecycle === "ready" &&
			core.frame !== undefined &&
			ctx.generation === generation
		);
	}

	// A prefetch has no history state. The server read belongs to the destination,
	// but a client loader also receives the complete href and the history state.
	const transferred = new Map<number, RunningClientLoader>();
	// A replacement prepared with the actual navigation inputs already
	// has the complete new chain. Adopt it as a unit, never layer by layer.
	const replacementPreparation =
		prefetchedReplacement &&
		input.historyState === undefined &&
		adopted?.href === url.href
			? adopted.preparation.forFullPage({
					url,
					historyState: input.historyState,
				})
			: undefined;
	if (adopted !== undefined) {
		addSyncFinalizer(scope, () => closeScope(adopted.preparation.scope));
	}
	if (adopted !== undefined && replacementPreparation === undefined) {
		closeScope(adopted.work.assemblyScope);
		for (const [index, clientLoader] of adopted.work.clientLoaders) {
			const layer = plan.layers.find(
				(item) => item.positionIndex === index,
			);
			if (
				sameAnswer &&
				input.historyState === undefined &&
				adopted.href === url.href &&
				layer?.needsClientLoader &&
				clientLoader.pattern === layer.route.pattern &&
				clientLoader.transferable
			) {
				transferred.set(index, clientLoader);
			} else {
				closeScope(clientLoader.scope);
			}
		}
	}
	const confirmation =
		sameAnswer && adopted !== undefined
			? adopted.work.confirmation
			: createConfirmation();
	type ClientWork =
		| { readonly kind: "scheduled" }
		| {
				readonly kind: "running";
				readonly clientLoader: RunningClientLoader;
		  }
		| { readonly kind: "failed"; readonly retryFn: () => void };
	const clientWork = new Map<number, ClientWork>();
	for (const layer of plan.layers) {
		if (
			layer.needsClientLoader &&
			(!sameAnswer ||
				adopted === undefined ||
				resolved === undefined ||
				resolved.records[layer.positionIndex]?.pattern ===
					layer.route.pattern)
		) {
			clientWork.set(layer.positionIndex, { kind: "scheduled" });
		}
	}
	type ServerWork =
		| { readonly kind: "scheduled" }
		| { readonly kind: "running"; readonly scope: Scope.Closeable }
		| {
				readonly kind: "failed";
				readonly retryFn: () => void;
		  }
		| { readonly kind: "settled" };
	let serverWork: ServerWork = plan.needsServerReconciliation
		? { kind: "scheduled" }
		: { kind: "settled" };

	function stopClientWork(index: number): void {
		const work = clientWork.get(index);
		clientWork.delete(index);
		if (work?.kind === "running") {
			closeScope(work.clientLoader.scope);
		}
		const pending = transferred.get(index);
		if (pending !== undefined) {
			transferred.delete(index);
			closeScope(pending.scope);
		}
	}

	function releaseHiddenWork(frame: CommittedFrame): void {
		if (frame.error === undefined) {
			return;
		}
		for (const index of clientWork.keys()) {
			if (index >= frame.error.positionIndex) {
				stopClientWork(index);
			}
		}
		checkAndFinalizeIfDone();
	}

	function retainSettledLayers(
		layers: ReadonlyArray<ImmediateLayerPlan>,
		layerPreparedAt?: number,
	): void {
		const frame = getCoreState(ctx).frame;
		if (
			!checkStillActive() ||
			frame === undefined ||
			frame.error !== undefined ||
			serverWork.kind !== "settled"
		) {
			return;
		}
		// The visible matches can change during a local edit. Retain the
		// original URL and inputs of the read that produced these outputs.
		const source =
			frame.destination === destination
				? frame
				: withClientOnlySearch(frame, url);
		retainLayerEntries(
			ctx,
			layerPreparedAt === undefined
				? source
				: { ...source, preparedAt: layerPreparedAt },
			layers.map((layer) => layer.positionIndex),
		);
	}

	function checkAndFinalizeIfDone(): void {
		if (!checkStillActive()) {
			return;
		}
		if (serverWork.kind === "settled" && clientWork.size === 0) {
			cancel();
		}
	}

	const matches = summarizeMatches(plan.prepared.records, url.searchParams);
	if (!plan.needsServerReconciliation) {
		addSyncFinalizer(
			scope,
			holdRouteCacheWrite(ctx, committedFrame.cacheWrite),
		);
		confirmation.confirm({
			assetBuildId: plan.prepared.assetBuildId,
			records: plan.prepared.records,
			matches,
			failure: undefined,
		});
		// Cache outputs at their own settlement. A later loader cannot
		// renew a sibling, even after eviction removes its cache entry.
		retainSettledLayers(plan.layers);
	}

	function launchLayerClientLoader(
		layerPlan: ImmediateLayerPlan,
		isRetry: boolean,
	): void {
		if (
			layerPlan.view?.clientLoader === undefined ||
			!checkStillActive() ||
			clientWork.get(layerPlan.positionIndex)?.kind !== "scheduled"
		) {
			return;
		}
		const index = layerPlan.positionIndex;
		const reuseMountedScope = !isRetry && !layerPlan.refreshingClientOutput;
		const transferredLoader = transferred.get(index);
		const clientLoader =
			transferredLoader ??
			startClientLoader({
				runtime: ctx.runtime,
				view: layerPlan.view,
				positionIndex: layerPlan.positionIndex,
				href: url.href,
				historyState: input.historyState,
				matches,
				confirmation,
				parentScope: scope,
				generation,
				layerResources: reuseMountedScope
					? committedFrame.entries[index]?.layerResources
					: undefined,
				onCleanupErrorFn: (cause) => {
					reportFailure(ctx, "client-output-cleanup", cause);
				},
			});
		transferred.delete(index);
		// Application code can change the frame before startClientLoader returns.
		if (clientWork.get(index)?.kind !== "scheduled") {
			closeScope(clientLoader.scope);
			return;
		}
		const work: ClientWork = { kind: "running", clientLoader };
		clientWork.set(index, work);

		ctx.runtime.forkInScope(
			scope,
			Effect.map(clientLoader.outcome, (outcome) => {
				if (!checkStillActive() || clientWork.get(index) !== work) {
					return;
				}
				clientWork.delete(index);
				const liveFrame = getCoreState(ctx).frame;
				if (
					liveFrame === undefined ||
					liveFrame.entries[index]?.match.pattern !==
						layerPlan.route.pattern ||
					(liveFrame.error !== undefined &&
						liveFrame.error.positionIndex <= index)
				) {
					closeScope(clientLoader.scope);
					checkAndFinalizeIfDone();
					return;
				}
				if (outcome.kind === "no-result") {
					checkAndFinalizeIfDone();
					return;
				}
				if (outcome.kind === "success") {
					const readyClientState: LayerDataState<unknown> = {
						kind: "ready",
						data: outcome.value,
						revalidating: false,
					};
					const nextEntries = liveFrame.entries.map(
						(entry, index) => {
							if (index !== layerPlan.positionIndex) {
								return entry;
							}
							return {
								...entry,
								match: {
									...entry.match,
									clientOutput: readyClientState,
								} as AnyPatternMatch<RuntimeApp>,
								layerResources: clientLoader.layerResources,
							};
						},
					);
					const transferredOutput =
						transferredLoader === undefined ||
						prefetchedAt === undefined
							? undefined
							: {
									positionIndex: index,
									preparedAt: prefetchedAt,
								};
					const layerPreparedAt =
						transferredOutput?.preparedAt ??
						ctx.runtime.monotonicTimeMillis();
					const updated = commitInPlaceUpdate(ctx, {
						kind: "layer",
						baseFrame: liveFrame,
						entries: nextEntries,
						transferredOutput: plan.needsServerReconciliation
							? undefined
							: transferredOutput,
					});
					// The frame now owns this output. A pending server request
					// must not retain it after the view unmounts.
					closeScope(clientLoader.scope);
					if (updated !== undefined) {
						retainSettledLayers([layerPlan], layerPreparedAt);
					}
					checkAndFinalizeIfDone();
					return;
				}

				// Client loader failed on an immediate route: update clientOutput in place with retryFn.
				clientWork.set(index, {
					kind: "failed",
					retryFn: retryClientFn,
				});
				reportClientLoaderFailure(ctx, outcome);
				const errorObj = toBrowserPageError({
					kind: "client-loader-failure",
					pattern: layerPlan.route.pattern,
					cause: outcome.cause,
				});
				function retryClientFn(): void {
					const failed = clientWork.get(index);
					if (
						!checkStillActive() ||
						failed?.kind !== "failed" ||
						failed.retryFn !== retryClientFn
					) {
						return;
					}
					const frameNow = getCoreState(ctx).frame;
					if (frameNow === undefined) {
						return;
					}
					clientWork.set(index, { kind: "scheduled" });
					const resetEntries = frameNow.entries.map(
						(entry, index) => {
							if (index !== layerPlan.positionIndex) {
								return entry;
							}
							return {
								...entry,
								match: {
									...entry.match,
									clientOutput: { kind: "pending" },
								} as AnyPatternMatch<RuntimeApp>,
							};
						},
					);
					commitInPlaceUpdate(ctx, {
						kind: "layer",
						baseFrame: frameNow,
						entries: resetEntries,
					});
					launchLayerClientLoader(layerPlan, true);
				}
				const errorState: LayerDataState<unknown> = {
					kind: "error",
					error: errorObj,
					retryFn: retryClientFn,
				};
				const nextEntries = liveFrame.entries.map((entry, index) => {
					if (index !== layerPlan.positionIndex) {
						return entry;
					}
					return {
						...entry,
						match: {
							...entry.match,
							clientOutput: errorState,
						} as AnyPatternMatch<RuntimeApp>,
					};
				});
				commitInPlaceUpdate(ctx, {
					kind: "layer",
					baseFrame: liveFrame,
					entries: nextEntries,
				});
			}),
		);
	}

	// A newer navigation or an independent revalidation owns its own waiters.
	function ownsFreshness(): boolean {
		return (
			getActiveCandidate(ctx) === undefined &&
			ctx.activeRevalidation === undefined
		);
	}

	function failFreshness(cause: unknown): void {
		if (
			ownsFreshness() &&
			getFreshnessAttempt(ctx.freshness).phase === "running"
		) {
			applyFreshness(
				ctx,
				failAttempt(
					ctx.freshness,
					Exit.fail(new RevalidationError({ reason: "page", cause })),
				),
			);
		}
	}

	function settleServerFrame(
		payload: NavPayload,
		frame: CommittedFrame,
		replacement?: PreparedPage,
	): void {
		const current = getCoreState(ctx);
		// Synchronous subscribers can change local state, fail a view or
		// commit a different page while the update is being published.
		if (
			current.lifecycle !== "ready" ||
			ctx.generation !== generation ||
			current.frame?.readSequence !== frame.readSequence
		) {
			return;
		}
		serverWork = { kind: "settled" };
		ctx.immediatePacks.registerServerPacks(ctx, {
			generation,
			immediatePacks: payload.immediatePacks,
		});
		if (current.frame.error !== undefined) {
			failFreshness(current.frame.error.error);
			return;
		}
		if (replacement !== undefined) {
			retainCommittedFrameOutputs(ctx, {
				frame: current.frame,
				prepared: replacement,
				generation,
			});
		} else {
			retainSettledLayers(plan.layers);
		}
		if (ownsFreshness()) {
			applyFreshness(
				ctx,
				satisfyDemand(ctx.freshness, { sequence: frame.readSequence }),
			);
		}
	}

	function handleServerPayload(
		payload: NavPayload,
		assetBuildId: string,
		readSequence: number,
		attemptScope: Scope.Closeable,
		cacheWrite: RouteCacheWrite,
		prefetched: Preparation | undefined,
	): Effect.Effect<void> {
		return Effect.gen(function* () {
			if (!checkStillActive()) {
				return;
			}
			const replaceChain =
				requiresReplacement({
					assetBuildId,
					records: payload.routes,
					failed: payload.failure !== undefined,
				}) ||
				((payload.coherence !== undefined ||
					plan.prepared.coherence !== undefined) &&
					// A new response can change the principal even when its data is
					// structurally equal. Only a verified marker retains the same field.
					payload.routes
						.slice(0, plan.mountedPrefixLength)
						.some((record, index) => {
							const mounted = plan.prepared.records[index]!;
							return (
								(record.hasServerLoader ||
									mounted.hasServerLoader) &&
								record.serverOutput !== mounted.serverOutput
							);
						}));
			// A replacement prepares its own loaders. Keep the mounted loaders
			// and their one-shot confirmation available if a retry returns to
			// the original deployment.
			if (replaceChain) {
				let replacement: PreparationOutcome;
				if (prefetched === undefined) {
					const preparedCss = yield* Scope.provide(
						preparePageAssets(ctx.host, payload),
						attemptScope,
					);
					replacement = yield* prepareFullPage(ctx, {
						coherence: payload.coherence,
						assetBuildId,
						records: payload.routes,
						read: {
							kind: "reconciliation",
							readSequence,
							cacheWrite,
						},
						guaranteedPrefixLength: payload.guaranteedPrefixLength,
						serverFailure: payload.failure,
						immediatePacks: payload.immediatePacks,
						url,
						historyState: input.historyState,
						head: payload.head,
						documentAttrs: payload.documentAttrs,
						stylesheets: preparedCss.stylesheets,
						stylesheetsReady: preparedCss.ready,
						scope: attemptScope,
					});
				} else {
					replacement = yield* prefetched.outcome;
				}
				if (replacement.kind === "failure") {
					handleServerTransportFailure(replacement.cause);
					return;
				}
				const liveFrame = getCoreState(ctx).frame;
				if (
					!checkStillActive() ||
					replacement.kind !== "prepared" ||
					liveFrame === undefined
				) {
					return;
				}
				const liveUrl = new URL(liveFrame.href);
				const committed = commitFrame(ctx, {
					prepared:
						liveUrl.search === url.search
							? replacement
							: withClientOnlySearch(replacement, liveUrl),
					href: liveFrame.href,
					historyState: liveFrame.historyState,
					reason: liveFrame.commitReason,
					documentUpdate: "apply",
					historyEntry: {
						kind: "keep",
						entry: readCurrentKeepEntry(liveFrame),
					},
					scrollIntent: undefined,
					stateFields: {},
					beforePublishFn: cancel,
				});
				if (Result.isFailure(committed)) {
					if (checkStillActive()) {
						handleServerTransportFailure(committed.failure.cause);
					} else {
						reportFailure(ctx, "nav", committed.failure.cause);
					}
					return;
				}
				settleServerFrame(payload, committed.success, replacement);
				return;
			}

			const records =
				payload.coherence !== undefined ||
				plan.prepared.coherence !== undefined
					? payload.routes
					: withMountedShell(payload.routes);
			// Stop excluded loaders before their ancestors receive the answer.
			for (const index of clientWork.keys()) {
				if (
					plan.prepared.records[index]?.pattern !==
					records[index]?.pattern
				) {
					stopClientWork(index);
				}
			}
			confirmation.confirm({
				assetBuildId,
				records,
				matches: summarizeMatches(records, url.searchParams),
				failure: payload.failure,
			});
			// A retry can confirm the mounted deployment after a prefetched
			// replacement failed. Start only the work we held back for it.
			if (prefetchedReplacement) {
				launchScheduledClientLoaders();
			}

			const preparedCss = yield* Scope.provide(
				preparePageAssets(ctx.host, payload),
				attemptScope,
			);
			yield* preparedCss.ready;
			if (!checkStillActive()) {
				return;
			}
			const serverError = yield* prepareErrorView(
				ctx,
				payload.failure === undefined
					? undefined
					: {
							positionIndex: payload.failure.positionIndex,
							pattern: payload.failure.errorView?.pattern,
							error: toServerPageError(payload.failure),
						},
				payload.failure?.errorView,
			).pipe(Scope.provide(attemptScope));
			if (!checkStillActive()) {
				return;
			}
			const liveFrame = getCoreState(ctx).frame;
			if (liveFrame === undefined) {
				return;
			}
			// A server reply can settle a surviving layout, but cannot
			// remount a view that already failed during this navigation.
			const frameError =
				liveFrame.error !== undefined &&
				(serverError === undefined ||
					liveFrame.error.positionIndex < serverError.positionIndex)
					? liveFrame.error
					: serverError;
			const liveUrl = new URL(liveFrame.href);
			const nextEntries: Array<RouteEntry> = [];
			const end = frameError?.positionIndex ?? payload.routes.length;
			for (let index = 0; index < end; index += 1) {
				const record = records[index]!;
				const existing = liveFrame.entries[index];
				const isImmediate =
					record.transitionMode ===
					TRANSITION_MODE_PROTOCOL.immediate;
				const rawServerValue =
					record.serverOutput.kind === "present"
						? record.serverOutput.value
						: undefined;
				const nextServerOutput = isImmediate
					? record.hasServerLoader
						? ({
								kind: "ready",
								data: rawServerValue,
								revalidating: false,
							} satisfies LayerDataState<unknown>)
						: undefined
					: rawServerValue;
				const mergedInput = mergeSearchInput({
					serverInput: record.searchInput,
					clientOnlySearchShape: record.clientOnlySearchShape,
					params: liveUrl.searchParams,
				});
				if (
					existing === undefined ||
					existing.match.pattern !== record.pattern
				) {
					handleServerTransportFailure(
						new Error(
							`Immediate route no longer mounted at position ${index}.`,
						),
					);
					return;
				}
				nextEntries.push({
					...existing,
					match: {
						pattern: record.pattern,
						params: record.params,
						splatValues: record.splatValues,
						input: mergedInput,
						serverOutput: nextServerOutput,
						clientOutput: existing.match.clientOutput,
					} as AnyPatternMatch<RuntimeApp>,
				});
			}

			const updatedFrame = commitInPlaceUpdate(ctx, {
				kind: "server",
				baseFrame: liveFrame,
				entries: nextEntries,
				preparedAt: recordPagePreparationTime(ctx, cacheWrite),
				read: {
					coherence: payload.coherence,
					readSequence,
					cacheWrite,
					guaranteedPrefixLength: payload.guaranteedPrefixLength,
					records,
					error: frameError,
					head: payload.head,
					documentAttrs: payload.documentAttrs,
					stylesheets: preparedCss.stylesheets,
					serverFailure: payload.failure,
					immediatePacks: payload.immediatePacks,
				},
			});
			if (updatedFrame !== undefined && checkStillActive()) {
				settleServerFrame(payload, updatedFrame);
				checkAndFinalizeIfDone();
			}
		});
	}

	function handleServerTransportFailure(
		cause: unknown,
		reporting: "report" | "silent" = "report",
	): void {
		if (!checkStillActive()) {
			return;
		}
		if (serverWork.kind !== "running") {
			return;
		}
		const failedScope = serverWork.scope;
		serverWork = {
			kind: "failed",
			retryFn: retryServerFn,
		};
		closeScope(failedScope);
		if (reporting === "report") {
			reportFailure(ctx, "nav", cause);
		}
		if (!checkStillActive()) {
			return;
		}
		failFreshness(cause);
		const liveFrame = getCoreState(ctx).frame;
		if (!checkStillActive() || liveFrame === undefined) {
			return;
		}
		function retryServerFn(): void {
			if (
				!checkStillActive() ||
				serverWork.kind !== "failed" ||
				serverWork.retryFn !== retryServerFn
			) {
				return;
			}
			const frameNow = getCoreState(ctx).frame;
			if (frameNow === undefined) {
				return;
			}
			serverWork = { kind: "scheduled" };
			const pendingEntries = frameNow.entries.map((entry, index) => {
				const layerPlan = plan.layers.find(
					(candidate) => candidate.positionIndex === index,
				);
				if (
					layerPlan === undefined ||
					!layerPlan.needsServerReconciliation
				) {
					return entry;
				}
				const resetState: LayerDataState<unknown> = { kind: "pending" };
				return {
					...entry,
					match: {
						...entry.match,
						serverOutput: resetState,
					} as AnyPatternMatch<RuntimeApp>,
				};
			});
			commitInPlaceUpdate(ctx, {
				kind: "layer",
				baseFrame: frameNow,
				entries: pendingEntries,
			});
			launchServerReconciliation();
		}
		const nextEntries = liveFrame.entries.map((entry, index) => {
			const layerPlan = plan.layers.find(
				(candidate) => candidate.positionIndex === index,
			);
			if (
				layerPlan === undefined ||
				!layerPlan.needsServerReconciliation
			) {
				return entry;
			}
			const transportError = toBrowserPageError({
				kind: "transport-failure",
				pattern: layerPlan.route.pattern,
				cause,
			});
			const errorState: LayerDataState<unknown> = {
				kind: "error",
				error: transportError,
				retryFn: retryServerFn,
			};
			return {
				...entry,
				match: {
					...entry.match,
					serverOutput: errorState,
				} as AnyPatternMatch<RuntimeApp>,
			};
		});
		commitInPlaceUpdate(ctx, {
			kind: "layer",
			baseFrame: liveFrame,
			entries: nextEntries,
		});
	}

	function leaveDocument(href: string): void {
		const left = ctx.host.leaveDocument({
			load: { kind: "replace", href },
		});
		if (!checkStillActive()) {
			return;
		}
		if (Result.isFailure(left)) {
			handleServerTransportFailure(left.failure);
			return;
		}
		cancel();
		if (ownsFreshness()) {
			applyFreshness(
				ctx,
				retireDemand(
					ctx.freshness,
					Exit.succeed({ kind: "cancelled" }),
				),
			);
		}
	}

	// A newer navigation owns the destination. Follow successive candidates
	// without starting a competing redirect or reporting supersession as a
	// failure. Only a page that survives them all needs a retry.
	function awaitSupersedingNavigation(): Effect.Effect<void> {
		return Effect.gen(function* () {
			while (checkStillActive()) {
				if (ctx.host.getLeavingNav() !== undefined) {
					cancel();
					return;
				}
				const candidate = getActiveCandidate(ctx);
				if (
					candidate === undefined ||
					candidate.completion.kind === "ended"
				) {
					handleServerTransportFailure(
						new Error(
							"A newer navigation interrupted the handoff without replacing this page.",
						),
						"silent",
					);
					return;
				}
				const result = yield* Effect.result(awaitCandidate(candidate));
				if (
					Result.isSuccess(result) &&
					(result.success.kind === "document-nav" ||
						result.success.kind === "committed")
				) {
					cancel();
					return;
				}
			}
		});
	}

	function launchServerReconciliation(serverPrefetch?: typeof adopted): void {
		if (!checkStillActive()) {
			return;
		}
		const attemptScope = Scope.forkUnsafe(scope, "sequential");
		const prefetched =
			serverPrefetch === undefined ? undefined : replacementPreparation;
		if (prefetched !== undefined) {
			addSyncFinalizer(attemptScope, () => closeScope(prefetched.scope));
		}
		serverWork = { kind: "running", scope: attemptScope };
		ctx.runtime.forkInScope(
			attemptScope,
			Effect.gen(function* () {
				const readSequence =
					serverPrefetch?.preparation.readSequence ??
					++ctx.lastSequence;
				const cacheWrite =
					serverPrefetch?.preparation.cacheWrite ??
					createRouteCacheWrite(destination);
				if (serverPrefetch === undefined) {
					addSyncFinalizer(
						attemptScope,
						holdRouteCacheWrite(ctx, cacheWrite),
					);
				}
				const result = yield* serverPrefetch === undefined
					? readPage(ctx, {
							url,
							requestKind: "nav",
						})
					: serverPrefetch.preparation.read;
				if (!checkStillActive()) {
					return;
				}
				if (result.kind === "build-skew") {
					recordBuildSkewAndRetire(ctx, result.skew);
					if (!checkStillActive()) {
						return;
					}
				}
				if (
					(result.kind === "redirect" ||
						result.kind === "build-skew" ||
						result.kind === "document") &&
					getActiveCandidate(ctx) !== undefined
				) {
					yield* awaitSupersedingNavigation();
					return;
				}
				switch (result.kind) {
					case "invalidated-prefetch":
						closeScope(attemptScope);
						launchServerReconciliation();
						return;
					case "payload":
						acceptRouteRecords(cacheWrite, result.payload.routes);
						yield* handleServerPayload(
							result.payload,
							result.assetBuildId,
							readSequence,
							attemptScope,
							cacheWrite,
							prefetched,
						);
						return;
					case "redirect": {
						const target = resolveHttpRedirectUrl({
							location: result.location,
							baseUrl: result.baseUrl,
							fragmentSourceHref: getCoreState(ctx).frame!.href,
						});
						if (Result.isFailure(target)) {
							handleServerTransportFailure(target.failure);
							return;
						}
						if (
							!checkNavigableOrigin(
								target.success,
								ctx.host.getCurrentHref(),
							)
						) {
							leaveDocument(target.success.href);
							return;
						}
						// Replace the optimistic history entry so Back does not loop.
						const redirect = yield* Effect.result(
							ctx.startRedirectNav({
								href: target.success.href,
								skipWorkIndicator: input.skipWorkIndicator,
								read: "own",
							}),
						);
						if (Result.isFailure(redirect)) {
							handleServerTransportFailure(
								redirect.failure.cause,
								"silent",
							);
						} else if (redirect.success.kind === "superseded") {
							yield* awaitSupersedingNavigation();
						} else if (
							redirect.success.kind === "document-nav" ||
							redirect.success.kind === "committed"
						) {
							cancel();
						} else if (checkStillActive()) {
							handleServerTransportFailure(
								new Error(
									`Immediate redirect did not commit: ${redirect.success.kind}.`,
								),
							);
						}
						return;
					}
					case "build-skew":
					case "document":
						leaveDocument(getCoreState(ctx).frame!.href);
						return;
					case "failure":
						handleServerTransportFailure(result.cause);
						return;
				}
			}),
		);
	}

	function launchScheduledClientLoaders(): void {
		for (const layerPlan of plan.layers) {
			launchLayerClientLoader(layerPlan, false);
		}
	}

	// A synchronous renderer can report a failure during the initial commit.
	releaseHiddenWork(getCoreState(ctx).frame!);
	if (adopted === undefined || !prefetchedReplacement) {
		launchScheduledClientLoaders();
	}

	if (plan.needsServerReconciliation) {
		launchServerReconciliation(adopted);
	}
}
