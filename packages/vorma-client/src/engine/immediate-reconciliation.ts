import * as Cause from "effect/Cause";
import * as Deferred from "effect/Deferred";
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
import {
	awaitCandidate,
	checkNavIdle,
	getActiveCandidate,
} from "./candidate-slot.ts";
import type { ClientLoaderOutcome } from "./client-loaders.ts";
import {
	createConfirmation,
	reportClientLoaderFailure,
	startClientLoader,
	summarizeMatches,
} from "./client-loaders.ts";
import {
	commitFrame,
	commitMountedFrame,
	withClientOnlySearch,
} from "./commit.ts";
import type { CommittedFrame, RouteEntry } from "./core-state.ts";
import type { ClientCtx } from "./ctx.ts";
import { prepareErrorView } from "./error-view.ts";
import { reportFailure } from "./events.ts";
import { getRefreshOwner } from "./freshness.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type { AnyPatternMatch } from "./generated-types.ts";
import { mountedEntry } from "./history.ts";
import type { HostDocumentLoad } from "./host.ts";
import { preparePageAssets } from "./host.ts";
import type {
	ImmediateLayerPlan,
	ImmediateTransitionPlan,
} from "./immediate-packs.ts";
import {
	awaitMountedHistoryEntry,
	requestDocumentLoad,
} from "./navigation-host.ts";
import { toBrowserPageError, toServerPageError } from "./page-error.ts";
import type { AttemptEvent, ReconciliationTask } from "./page-preparation.ts";
import type {
	Preparation,
	PreparationOutcome,
	PreparedPage,
} from "./prepare.ts";
import { prepareFullPage, readPreparedPage } from "./prepare.ts";
import { hostCommitInProgress } from "./presentation.ts";
import type { LayerPublication } from "./presentation.ts";
import {
	captureHandoff,
	registerRevalidationDemand,
	retireDocumentReads,
} from "./revalidation.ts";
import type { RouteCacheWrite, RouteTimeMillis } from "./route-cache.ts";
import {
	createClientLoaderInputCheck,
	createRouteCacheWrite,
	earliestPreparationTimeMillis,
	recordBuildSkewAndRetire,
	recordPagePreparationTimeMillis,
	readRouteTimeMillis,
	retainCommittedFrameOutputs,
	retainLayerEntries,
	takePrefetchForNav,
	holdRouteCacheWrite,
	beginRouteCacheWrite,
} from "./route-cache.ts";
import { addSyncFinalizer, checkScopeClosed, closeScope } from "./runtime.ts";
import { getCoreState } from "./state.ts";
import {
	checkNavigableOrigin,
	readDestination,
	resolveHttpRedirectUrl,
} from "./targets.ts";
import { installClientEvent, invalidatedLayerLoad } from "./transitions.ts";
import type { LayerDataState } from "./types.ts";

/*
Background reconciliation for committed immediate transitions.
Runs concurrent `clientLoader`s and optional server `readPage` reconciliation
inside a cancellable Effect `Scope`, updating the live committed frame in place
without unmounting mounted layouts or views, handling redirects by replacing
the optimistic history entry, rendering domain errors at the failed route, reloading on build skew, and offering in-place `retryFn` recovery
on transport or offline errors.
*/

/** Keep mounted data visible. Offer retry on an empty layer only when no
 * replacement page read can still supply the value. */
export function syncInvalidatedLayers(ctx: ClientCtx): void {
	const current = getCoreState(ctx);
	if (current.lifecycle !== "ready") {
		return;
	}
	if (hostCommitInProgress(ctx.decisions.presentation)) {
		return;
	}
	const frame = current.frame;
	const entries = projectInvalidatedEntries(ctx, frame);
	if (entries !== frame.entries) {
		commitLayerUpdate(ctx, { kind: "layer", baseFrame: frame, entries });
	}
}

/** A local history write can replace a navigation without replacing the
 * mounted read. Project the retained layers before publishing that write. */
export function projectInvalidatedEntries(
	ctx: ClientCtx,
	frame: Pick<PreparedPage, "entries" | "records" | "readSequence">,
): ReadonlyArray<RouteEntry> {
	const sequence = frame.readSequence;
	const load = invalidatedLayerLoad(ctx.decisions, sequence);
	if (load === "unaffected") {
		return frame.entries;
	}
	const refreshing = load === "pending";
	function settle(
		index: number,
		field: "serverOutput" | "clientOutput",
	): LayerDataState<unknown> {
		const state = frame.entries[index]!.match[
			field
		] as LayerDataState<unknown>;
		switch (state.kind) {
			case "idle":
			case "pending":
			case "error": {
				if (state.kind === load) {
					return state;
				}
				if (refreshing) {
					return { kind: "pending" };
				}
				const idle: LayerDataState<unknown> = {
					kind: "idle",
					retryFn: () => {
						const core = getCoreState(ctx);
						if (
							core.lifecycle !== "ready" ||
							core.frame.readSequence !== sequence ||
							core.frame.entries[index]?.match[field] !== idle ||
							getActiveCandidate(ctx) !== undefined ||
							getRefreshOwner(ctx.decisions.freshness) !==
								undefined
						) {
							return;
						}
						registerRevalidationDemand(ctx, {
							immediate: true,
							skipWorkIndicator: false,
							retiredQueries: { scope: "selected", queries: [] },
							waiter: undefined,
						});
					},
				};
				return idle;
			}
			case "ready":
				return state.revalidating !== refreshing
					? { ...state, revalidating: refreshing }
					: state;
		}
	}
	const entries = frame.entries.map((entry, index) => {
		const record = frame.records[index]!;
		if (record.transitionMode !== TRANSITION_MODE_PROTOCOL.immediate) {
			return entry;
		}
		const match = entry.match;
		const serverOutput = record.hasServerLoader
			? settle(index, "serverOutput")
			: match.serverOutput;
		const clientOutput = entry.hasClientLoader
			? settle(index, "clientOutput")
			: match.clientOutput;
		return serverOutput === match.serverOutput &&
			clientOutput === match.clientOutput
			? entry
			: {
					...entry,
					match: {
						...match,
						serverOutput,
						clientOutput,
					} as AnyPatternMatch<RuntimeApp>,
				};
	});
	return entries.some((entry, index) => entry !== frame.entries[index])
		? entries
		: frame.entries;
}

type InPlaceUpdate = {
	readonly baseFrame: CommittedFrame;
	readonly entries: ReadonlyArray<RouteEntry>;
} & (
	| {
			readonly kind: "layer";
			readonly layer?: LayerPublication;
			readonly transferredOutput?:
				| {
						readonly positionIndex: number;
						readonly preparedAtMillis: RouteTimeMillis;
				  }
				| undefined;
	  }
	| {
			readonly kind: "server";
			readonly attemptScope: Scope.Closeable;
			readonly preparedAtMillis: RouteTimeMillis;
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

function commitInPlaceUpdate(ctx: ClientCtx, input: InPlaceUpdate) {
	// During a server reconciliation only the mounted shell has reused
	// timestamps. A local transition can also adopt a complete client output.
	let reusedLayerPreparedAtMillis =
		input.baseFrame.reusedLayerPreparedAtMillis;
	if (input.kind === "layer" && input.transferredOutput !== undefined) {
		const { positionIndex, preparedAtMillis } = input.transferredOutput;
		const mountedPreparedAtMillis =
			reusedLayerPreparedAtMillis?.get(positionIndex);
		reusedLayerPreparedAtMillis = new Map(reusedLayerPreparedAtMillis).set(
			positionIndex,
			earliestPreparationTimeMillis({
				mounted: mountedPreparedAtMillis,
				reused: preparedAtMillis,
			}),
		);
	}
	// A new server answer replaces its sequence and cache write together.
	const prepared: PreparedPage = {
		...input.baseFrame,
		...(input.kind === "server"
			? { ...input.read, preparedAtMillis: input.preparedAtMillis }
			: {}),
		reusedLayerPreparedAtMillis,
		entries: input.entries,
	};
	return commitMountedFrame(ctx, {
		current: input.baseFrame,
		prepared,
		update:
			input.kind === "server"
				? { kind: "server", attemptScope: input.attemptScope }
				: input.layer === undefined
					? { kind: "data" }
					: { kind: "layer", ...input.layer },
	});
}

function commitLayerUpdate(
	ctx: ClientCtx,
	input: Extract<InPlaceUpdate, { kind: "layer" }>,
): boolean {
	const committed = commitInPlaceUpdate(ctx, input);
	if (Result.isSuccess(committed)) {
		return true;
	}
	if (committed.failure.stage === "superseded") {
		return false;
	}
	// Data-only publication has no fallible host effects. A renderer can
	// refuse confirmation after the new frame and its task are installed.
	reportFailure(ctx, "render", committed.failure.cause);
	return true;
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
		ctx.decisions.retiredMountedRead === committedFrame.readSequence ||
		ctx.generation !== committedFrame.generation
	) {
		return;
	}
	const destination = readDestination(url);
	const generation = committedFrame.generation;

	const preparation = installClientEvent(ctx, {
		kind: "prepare",
		intent: {
			kind: "reconciliation",
			mandatoryServerCheck: plan.mandatoryServerCheck,
			coherent: committedFrame.coherence !== undefined,
		},
	});
	const prefetch = takePrefetchForNav(
		ctx,
		destination,
		preparation.source === "server",
		plan.prepared.records.map((record) => record.pattern),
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
	const prefetchedAtMillis = adopted?.work.cacheWrite.firstPreparedAtMillis;
	if (prefetch !== undefined && adopted === undefined) {
		closeScope(prefetch.preparation.scope);
	}
	if (
		ctx.decisions.retiredMountedRead === committedFrame.readSequence ||
		getCoreState(ctx).frame?.readSequence !== committedFrame.readSequence ||
		ctx.generation !== generation
	) {
		if (adopted !== undefined) {
			closeScope(adopted.preparation.scope);
		}
		return;
	}

	const scope = Scope.forkUnsafe(ctx.scope, "sequential");
	// Local query and history updates retain the committed scope. A replacement
	// commit retires it before any subscribers can start work for the next page.
	const owner = Symbol();
	const tasks: Array<ReconciliationTask> = plan.needsServerReconciliation
		? ["server"]
		: [];
	for (const layer of plan.layers) {
		if (
			layer.needsClientLoader &&
			(!sameAnswer ||
				adopted === undefined ||
				resolved === undefined ||
				resolved.records[layer.positionIndex]?.pattern ===
					layer.route.pattern)
		) {
			tasks.push(layer.positionIndex);
		}
	}
	if (
		!installClientEvent(ctx, {
			kind: "reconciliation",
			owner,
			action: "claim",
			scope,
			releaseHiddenWork,
			tasks,
			readSequence: committedFrame.readSequence,
		})
	) {
		closeScope(scope);
		if (adopted !== undefined) {
			closeScope(adopted.preparation.scope);
		}
		return;
	}
	function cancel(): void {
		if (
			installClientEvent(ctx, {
				kind: "reconciliation",
				action: "release",
				owner,
			})
		) {
			closeScope(scope);
		}
	}

	function checkStillActive(): boolean {
		const core = getCoreState(ctx);
		return (
			!checkScopeClosed(scope) &&
			ctx.decisions.reconciliation?.owner === owner &&
			core.lifecycle === "ready" &&
			core.frame !== undefined &&
			ctx.generation === generation
		);
	}

	// A prefetch has no history state. The server read belongs to the destination,
	// but a client loader also receives the complete href and the history state.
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
				clientLoader.transferable &&
				moveTask(index, { kind: "transfer", loader: clientLoader })
			) {
				continue;
			}
			closeScope(clientLoader.scope);
		}
	}
	const confirmation =
		sameAnswer && adopted !== undefined
			? adopted.work.confirmation
			: createConfirmation();
	function activeTasks() {
		const active = ctx.decisions.reconciliation;
		return active?.owner === owner ? active.tasks : undefined;
	}

	function clientPositions() {
		return Array.from(activeTasks()?.keys() ?? []).filter(
			(task) => task !== "server",
		);
	}

	function moveTask(task: ReconciliationTask, event: AttemptEvent) {
		return installClientEvent(ctx, {
			kind: "reconciliation",
			owner,
			action: "advance",
			task,
			event,
		});
	}

	function stopClientWork(index: number): void {
		const task = activeTasks()?.get(index);
		if (!moveTask(index, { kind: "stop" })) {
			return;
		}
		if (task?.kind === "running") {
			closeScope(task.scope);
		} else if (
			task?.kind === "scheduled" &&
			task.transferred !== undefined
		) {
			closeScope(task.transferred.scope);
		}
	}

	function releaseHiddenWork(frame: CommittedFrame): void {
		if (frame.error === undefined) {
			return;
		}
		for (const index of clientPositions()) {
			if (index >= frame.error.positionIndex) {
				stopClientWork(index);
			}
		}
		checkAndFinalizeIfDone();
	}

	function retainSettledLayers(
		layers: ReadonlyArray<ImmediateLayerPlan>,
		layerPreparedAtMillis?: RouteTimeMillis,
	): void {
		const frame = getCoreState(ctx).frame;
		if (
			!checkStillActive() ||
			frame === undefined ||
			frame.error !== undefined ||
			activeTasks()?.has("server")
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
			layerPreparedAtMillis === undefined
				? source
				: { ...source, preparedAtMillis: layerPreparedAtMillis },
			layers.map((layer) => layer.positionIndex),
		);
	}

	function checkAndFinalizeIfDone(): void {
		if (!checkStillActive()) {
			return;
		}
		if (activeTasks()?.size === 0) {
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
		const index = layerPlan.positionIndex;
		const task = activeTasks()?.get(index);
		if (
			layerPlan.view?.clientLoader === undefined ||
			!checkStillActive() ||
			task?.kind !== "scheduled"
		) {
			return;
		}
		const transferredLoader = task.transferred;
		const loaderScope =
			transferredLoader?.scope ?? Scope.forkUnsafe(scope, "sequential");
		if (!moveTask(index, { kind: "start", scope: loaderScope })) {
			closeScope(loaderScope);
			return;
		}
		function ownsLoader(): boolean {
			const running = activeTasks()?.get(index);
			return running?.kind === "running" && running.scope === loaderScope;
		}
		const reuseMountedScope = !isRetry && !layerPlan.refreshingClientOutput;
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
				scope: loaderScope,
				generation,
				layerResources: reuseMountedScope
					? committedFrame.entries[index]?.layerResources
					: undefined,
				onCleanupErrorFn: (cause) => {
					reportFailure(ctx, "client-output-cleanup", cause);
				},
			});

		// Application code can change the frame before startClientLoader returns.
		if (!ownsLoader()) {
			closeScope(clientLoader.scope);
			return;
		}

		function publishClientOutput(outcome: ClientLoaderOutcome): void {
			if (!checkStillActive() || !ownsLoader()) {
				return;
			}
			if (hostCommitInProgress(ctx.decisions.presentation)) {
				queueMicrotask(() => publishClientOutput(outcome));
				return;
			}
			const result = Result.try(() => applyClientOutput(outcome));
			if (
				Result.isFailure(result) &&
				checkStillActive() &&
				ownsLoader()
			) {
				failMountedRead(getCoreState(ctx).frame!);
				reportFailure(ctx, "nav", result.failure);
			}
		}
		function applyClientOutput(outcome: ClientLoaderOutcome): void {
			if (outcome.kind === "failure") {
				reportClientLoaderFailure(ctx, outcome);
			}
			const transferredOutput =
				transferredLoader === undefined ||
				prefetchedAtMillis === undefined ||
				outcome.kind !== "success"
					? undefined
					: {
							positionIndex: index,
							preparedAtMillis: prefetchedAtMillis,
						};
			const layerPreparedAtMillis =
				outcome.kind === "success"
					? (transferredOutput?.preparedAtMillis ??
						readRouteTimeMillis(ctx))
					: undefined;
			// Clock and failure callbacks can navigate, invalidate the
			// read, or hide this layer. Derive the update after listeners.
			if (!checkStillActive() || !ownsLoader()) {
				return;
			}
			const liveFrame = getCoreState(ctx).frame;
			if (
				liveFrame?.entries[index]?.match.pattern !==
					layerPlan.route.pattern ||
				(liveFrame.error !== undefined &&
					liveFrame.error.positionIndex <= index)
			) {
				stopClientWork(index);
				checkAndFinalizeIfDone();
				return;
			}

			if (outcome.kind === "no-result") {
				// A cancelled preparation supplies no data. A still-mounted
				// layer must be retriable even if another task remains.
				failMountedRead(liveFrame);
				return;
			}
			const retry = Symbol();
			function retryClientFn(): void {
				if (!checkStillActive()) {
					return;
				}
				if (hostCommitInProgress(ctx.decisions.presentation)) {
					queueMicrotask(retryClientFn);
					return;
				}
				const frameNow = getCoreState(ctx).frame;
				if (
					frameNow !== undefined &&
					commitLayerUpdate(ctx, {
						kind: "layer",
						layer: {
							owner,
							task: index,
							event: { kind: "retry", retry },
						},
						baseFrame: frameNow,
						entries: withClientOutput(frameNow, {
							kind: "pending",
						}),
					})
				) {
					launchLayerClientLoader(layerPlan, true);
				}
			}
			const output: LayerDataState<unknown> =
				outcome.kind === "success"
					? {
							kind: "ready",
							data: outcome.value,
							revalidating: false,
						}
					: {
							kind: "error",
							error: toBrowserPageError({
								kind: "client-loader-failure",
								pattern: layerPlan.route.pattern,
								cause: outcome.cause,
							}),
							retryFn: retryClientFn,
						};
			const published = commitLayerUpdate(ctx, {
				kind: "layer",
				layer: {
					owner,
					task: index,
					event:
						outcome.kind === "success"
							? { kind: "settle" }
							: { kind: "failure", retry },
				},
				baseFrame: liveFrame,
				entries: withClientOutput(liveFrame, output),
				transferredOutput: plan.needsServerReconciliation
					? undefined
					: transferredOutput,
			});
			// Only a published frame can own this output. A pending server
			// request must never retain it after the view unmounts.
			closeScope(clientLoader.scope);
			if (!published && checkStillActive()) {
				failMountedRead(liveFrame);
				return;
			}
			if (outcome.kind === "success") {
				retainSettledLayers([layerPlan], layerPreparedAtMillis);
			}
			checkAndFinalizeIfDone();
		}

		function withClientOutput(
			frame: CommittedFrame,
			output: LayerDataState<unknown>,
		): ReadonlyArray<RouteEntry> {
			return frame.entries.map((entry, position) => {
				return position !== index
					? entry
					: {
							...entry,
							match: {
								...entry.match,
								clientOutput: output,
							} as AnyPatternMatch<RuntimeApp>,
							layerResources:
								output.kind === "ready"
									? clientLoader.layerResources
									: entry.layerResources,
						};
			});
		}
		ctx.runtime.forkInScope(
			scope,
			Effect.map(clientLoader.outcome, publishClientOutput),
		);
	}

	function failMountedRead(frame: CommittedFrame): void {
		if (
			installClientEvent(ctx, {
				kind: "reconciliation",
				action: "fail",
				owner,
				readSequence: frame.readSequence,
			})
		) {
			closeScope(scope);
			syncInvalidatedLayers(ctx);
		}
	}

	function settleServerTask(): void {
		const task = activeTasks()?.get("server");
		if (
			task?.kind === "running" &&
			moveTask("server", { kind: "settle" })
		) {
			closeScope(task.scope);
		}
	}

	function settleServerFrame(
		payload: NavPayload,
		frame: CommittedFrame,
		replacement?: PreparedPage,
	): void {
		settleServerTask();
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
		ctx.immediatePacks.registerServerPacks(ctx, {
			generation,
			immediatePacks: payload.immediatePacks,
		});
		if (current.frame.error !== undefined) {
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
					source: {
						kind: "reconciliation",
						attemptScope,
						revision: liveFrame.revision,
					},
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
						entry: mountedEntry(liveFrame),
					},
					scrollIntent: undefined,
				});
				if (Result.isFailure(committed)) {
					if (
						committed.failure.stage === "document" &&
						committed.failure.interruptedEntry !== undefined
					) {
						return;
					}
					if (committed.failure.stage === "superseded") {
						if (checkStillActive()) {
							failMountedRead(liveFrame);
						}
						return;
					}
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
			// The confirmation is one-shot. A failed asset handoff must not
			// feed dependent loaders a response that the retry will replace.
			const preparedCss = yield* Scope.provide(
				preparePageAssets(ctx.host, payload),
				attemptScope,
			);
			yield* preparedCss.ready;
			if (!checkStillActive()) {
				return;
			}
			// Stop excluded loaders before their ancestors receive the answer.
			for (const index of clientPositions()) {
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
			const preparedAtMillis = recordPagePreparationTimeMillis(
				ctx,
				cacheWrite,
			);
			const liveFrame = getCoreState(ctx).frame;
			if (!checkStillActive() || liveFrame === undefined) {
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

			const committed = commitInPlaceUpdate(ctx, {
				kind: "server",
				attemptScope,
				baseFrame: liveFrame,
				entries: nextEntries,
				preparedAtMillis,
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
			if (Result.isFailure(committed)) {
				const { stage, cause } = committed.failure;
				if (
					stage === "document" &&
					committed.failure.interruptedEntry !== undefined
				) {
					return;
				}
				if (checkStillActive()) {
					if (getCoreState(ctx).frame?.cacheWrite === cacheWrite) {
						// The server answer committed before renderer confirmation failed.
						settleServerTask();
						checkAndFinalizeIfDone();
					} else {
						// Loaders may already have read this answer. A retry must
						// replace the page and all of its dependent outputs.
						failMountedRead(liveFrame);
					}
				}
				if (stage !== "superseded") {
					reportFailure(ctx, "nav", cause);
				}
			} else if (checkStillActive()) {
				settleServerFrame(payload, committed.success);
				checkAndFinalizeIfDone();
			}
		});
	}

	function handleServerTransportFailure(
		cause: unknown,
		reporting: "report" | "silent" = "report",
	): void {
		const task = activeTasks()?.get("server");
		if (!checkStillActive() || task?.kind !== "running") {
			return;
		}
		if (hostCommitInProgress(ctx.decisions.presentation)) {
			queueMicrotask(() =>
				handleServerTransportFailure(cause, reporting),
			);
			return;
		}
		const retry = Symbol();
		closeScope(task.scope);
		if (!checkStillActive() || activeTasks()?.get("server") !== task) {
			return;
		}
		if (reporting === "report") {
			reportFailure(ctx, "nav", cause);
		}
		function publishServerOutput(event: AttemptEvent): boolean {
			const liveFrame = getCoreState(ctx).frame;
			if (!checkStillActive() || liveFrame === undefined) {
				return false;
			}
			const entries = liveFrame.entries.map((entry, index) => {
				const layerPlan = plan.layers.find(
					(candidate) => candidate.positionIndex === index,
				);
				if (!layerPlan?.needsServerReconciliation) {
					return entry;
				}
				const output: LayerDataState<unknown> =
					event.kind === "retry"
						? { kind: "pending" }
						: {
								kind: "error",
								error: toBrowserPageError({
									kind: "transport-failure",
									pattern: layerPlan.route.pattern,
									cause,
								}),
								retryFn: retryServerFn,
							};
				return {
					...entry,
					match: {
						...entry.match,
						serverOutput: output,
					} as AnyPatternMatch<RuntimeApp>,
				};
			});
			return commitLayerUpdate(ctx, {
				kind: "layer",
				layer: { owner, task: "server", event },
				baseFrame: liveFrame,
				entries,
			});
		}
		function retryServerFn(): void {
			if (hostCommitInProgress(ctx.decisions.presentation)) {
				queueMicrotask(retryServerFn);
				return;
			}
			if (publishServerOutput({ kind: "retry", retry })) {
				launchServerReconciliation();
			}
		}
		if (
			!publishServerOutput({ kind: "failure", retry }) &&
			checkStillActive()
		) {
			const frame = getCoreState(ctx).frame;
			if (frame !== undefined) {
				failMountedRead(frame);
			}
		}
	}

	function leaveDocument(load: HostDocumentLoad): Effect.Effect<void> {
		const ownsHandoff = captureHandoff(ctx);
		const left = requestDocumentLoad(ctx, { load });
		if (!ownsHandoff()) {
			return awaitSupersedingNavigation();
		}
		if (checkStillActive()) {
			if (Result.isFailure(left)) {
				handleServerTransportFailure(left.failure.cause);
			} else {
				retireDocumentReads(ctx);
			}
		}
		return Effect.void;
	}

	// A queued link owns the destination even while the host returns to the
	// previous entry. Wait for dispatch, then follow the active candidate.
	// Only a page that survives every successor needs a retry.
	function awaitSupersedingNavigation(): Effect.Effect<void> {
		return Effect.gen(function* () {
			while (checkStillActive()) {
				const { navigation, navigationIntent } = ctx.decisions;
				if (navigation.kind === "handoff") {
					cancel();
					return;
				}
				if (navigationIntent.kind === "deferred") {
					yield* Deferred.await(navigationIntent.dispatch);
					continue;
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
		if (
			!checkStillActive() ||
			activeTasks()?.get("server")?.kind !== "scheduled"
		) {
			return;
		}
		const attemptScope = Scope.forkUnsafe(scope, "sequential");
		if (!moveTask("server", { kind: "start", scope: attemptScope })) {
			closeScope(attemptScope);
			return;
		}
		const prefetched =
			serverPrefetch === undefined ? undefined : replacementPreparation;
		if (prefetched !== undefined) {
			addSyncFinalizer(attemptScope, () => closeScope(prefetched.scope));
		}

		ctx.runtime.forkInScope(
			attemptScope,
			Effect.gen(function* () {
				const readSequence =
					serverPrefetch?.preparation.readSequence ??
					installClientEvent(ctx, { kind: "sequence" });
				const cacheWrite =
					serverPrefetch?.preparation.cacheWrite ??
					createRouteCacheWrite(destination, readSequence);
				if (serverPrefetch === undefined) {
					addSyncFinalizer(
						attemptScope,
						beginRouteCacheWrite(ctx, cacheWrite),
					);
				}
				const result = yield* serverPrefetch === undefined
					? readPreparedPage(ctx, {
							url,
							plan: preparation,
							cacheWrite,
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
					result.kind === "redirect" ||
					result.kind === "build-skew" ||
					result.kind === "document"
				) {
					if (
						ctx.decisions.navigationIntent.kind === "deferred" ||
						!checkNavIdle(ctx)
					) {
						yield* awaitSupersedingNavigation();
						return;
					}
					const current = captureHandoff(ctx);
					const settled = yield* Effect.result(
						awaitMountedHistoryEntry(ctx),
					);
					if (!checkStillActive() || !current()) {
						yield* awaitSupersedingNavigation();
						return;
					}
					if (Result.isFailure(settled)) {
						handleServerTransportFailure(settled.failure);
						return;
					}
				}
				switch (result.kind) {
					case "invalidated-prefetch":
						if (!moveTask("server", { kind: "restart" })) {
							return;
						}

						closeScope(attemptScope);
						launchServerReconciliation();
						return;
					case "payload":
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
								getCoreState(ctx).frame!.href,
							)
						) {
							yield* leaveDocument({
								kind: "replace",
								href: target.success.href,
							});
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
						yield* leaveDocument({ kind: "reload" });
						return;
					case "failure":
						handleServerTransportFailure(result.cause);
						return;
				}
			}),
			{
				onExit: (exit) => {
					const active = activeTasks()?.get("server");
					if (
						Exit.isSuccess(exit) ||
						!checkStillActive() ||
						active?.kind !== "running" ||
						active.scope !== attemptScope ||
						checkScopeClosed(attemptScope)
					) {
						return;
					}
					const cause = Cause.squash(exit.cause);
					if (confirmation.resolved === undefined) {
						handleServerTransportFailure(cause);
					} else {
						// A loader could already depend on the failed answer. A
						// new page read must replace the entire dependent chain.
						failMountedRead(getCoreState(ctx).frame!);
						reportFailure(ctx, "nav", cause);
					}
				},
			},
		);
	}

	function launchScheduledClientLoaders(): void {
		for (const layerPlan of plan.layers) {
			launchLayerClientLoader(layerPlan, false);
		}
	}

	// A synchronous renderer can report a failure during the initial commit.
	if (!checkStillActive()) {
		return;
	}
	releaseHiddenWork(getCoreState(ctx).frame!);
	if (adopted === undefined || !prefetchedReplacement) {
		launchScheduledClientLoaders();
	}

	if (plan.needsServerReconciliation) {
		launchServerReconciliation(adopted);
	}
}
