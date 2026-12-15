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
import type { RunningClientLoader } from "./client-loaders.ts";
import {
	createConfirmation,
	startClientLoader,
	summarizeMatches,
} from "./client-loaders.ts";
import { commitFrame } from "./commit.ts";
import type { CommittedFrame, FrameError, RouteEntry } from "./core-state.ts";
import type { ClientCtx } from "./ctx.ts";
import { prepareErrorView } from "./error-view.ts";
import { RevalidationError } from "./errors.ts";
import { reportFailure } from "./events.ts";
import {
	failAttempt,
	getFreshnessAttempt,
	satisfyDemand,
} from "./freshness.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type { AnyPatternMatch } from "./generated-types.ts";
import type { HostHistoryEntry, HostStylesheetSet } from "./host.ts";
import type {
	ImmediateLayerPlan,
	ImmediateTransitionPlan,
} from "./immediate-packs.ts";
import { createLayerResources } from "./layer-resources.ts";
import { toBrowserPageError, toServerPageError } from "./page-error.ts";
import type { PreparedPage } from "./prepare.ts";
import { prepareBootPage } from "./prepare.ts";
import { readPage } from "./read-page.ts";
import { applyFreshness } from "./revalidation.ts";
import {
	createClientLoaderInputCheck,
	recordBuildSkewAndRetire,
	retainLayerEntry,
	takePrefetchForNav,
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

function commitInPlaceUpdate(
	ctx: ClientCtx,
	input: {
		readonly baseFrame: CommittedFrame;
		readonly entries: ReadonlyArray<RouteEntry>;
		readonly records: ReadonlyArray<RouteRecord>;
		readonly error: FrameError | undefined;
		readonly head: CommittedFrame["head"];
		readonly documentAttrs: CommittedFrame["documentAttrs"];
		readonly stylesheets: HostStylesheetSet;
		readonly documentUpdate: "apply" | "skip";
		readonly readSequence: number;
		readonly preparedAt: number;
		readonly serverFailure: CommittedFrame["serverFailure"];
	},
): CommittedFrame | undefined {
	const prepared: PreparedPage = {
		kind: "prepared",
		destination: input.baseFrame.destination,
		cacheWrite: input.baseFrame.cacheWrite,
		reusedLayerPreparedAt: input.baseFrame.reusedLayerPreparedAt,
		entries: input.entries,
		error: input.error,
		head: input.head,
		documentAttrs: input.documentAttrs,
		stylesheets: input.stylesheets,
		readSequence: input.readSequence,
		generation: input.baseFrame.generation,
		preparedAt: input.preparedAt,
		clientLoaderLocation: input.baseFrame.clientLoaderLocation,
		records: input.records,
		serverFailure: input.serverFailure,
		immediatePacks: [],
	};
	const committed = commitFrame(ctx, {
		prepared,
		href: input.baseFrame.href,
		historyState: input.baseFrame.historyState,
		reason: input.baseFrame.commitReason,
		documentUpdate: input.documentUpdate,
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

	const prefetch = takePrefetchForNav(ctx, destination, false);
	if (!plan.needsServerReconciliation && !plan.needsClientLoaders) {
		if (prefetch !== undefined) {
			closeScope(prefetch.preparation.scope);
		}
		// A local transition keeps the mounted shell. Its outputs belong
		// to the original page, so only cache layers from this pack.
		for (const layer of plan.layers) {
			retainLayerEntry(ctx, committedFrame, layer.positionIndex);
		}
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

	// A completed prefetch can have exposed a different shell to its client
	// loaders. Reuse its server read independently of those client results.
	const resolved = prefetch?.work.confirmation.resolved;
	const sameAnswer =
		resolved === undefined ||
		(plan.needsServerReconciliation
			? createClientLoaderInputCheck(withMountedShell(resolved.records))(
					resolved.records,
				)
			: resolved.route.kind === "complete" &&
				createClientLoaderInputCheck(plan.prepared.records)(
					resolved.records,
				));
	const adopted =
		plan.needsServerReconciliation || sameAnswer ? prefetch : undefined;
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
	if (adopted !== undefined) {
		adopted.work.owner = "immediate";
		addSyncFinalizer(scope, () => closeScope(adopted.preparation.scope));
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
				!checkScopeClosed(clientLoader.scope)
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
			(adopted === undefined ||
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
				readonly scope: Scope.Closeable;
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

	function retainSettledLayer(positionIndex: number): void {
		const frame = getCoreState(ctx).frame;
		if (frame === undefined || frame.error !== undefined) {
			return;
		}
		if (serverWork.kind === "settled") {
			retainLayerEntry(ctx, frame, positionIndex);
		}
	}

	function checkAndFinalizeIfDone(): void {
		if (!checkStillActive()) {
			return;
		}
		if (serverWork.kind === "settled" && clientWork.size === 0) {
			for (const layer of plan.layers) {
				retainSettledLayer(layer.positionIndex);
			}
			cancel();
		}
	}

	const matches = summarizeMatches(plan.prepared.records, url.searchParams);
	if (!plan.needsServerReconciliation) {
		confirmation.confirm({
			records: plan.prepared.records,
			matches,
			failure: undefined,
		});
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
		const clientLoader =
			transferred.get(index) ??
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
					const updated = commitInPlaceUpdate(ctx, {
						baseFrame: liveFrame,
						entries: nextEntries,
						records: liveFrame.records,
						error: liveFrame.error,
						head: liveFrame.head,
						documentAttrs: liveFrame.documentAttrs,
						stylesheets: liveFrame.stylesheets,
						documentUpdate: "skip",
						readSequence: liveFrame.readSequence,
						preparedAt: ctx.runtime.monotonicTimeMillis(),
						serverFailure: liveFrame.serverFailure,
					});
					// The frame now owns this output. A pending server request
					// must not retain it after the view unmounts.
					closeScope(clientLoader.scope);
					if (updated !== undefined) {
						retainSettledLayer(layerPlan.positionIndex);
					}
					checkAndFinalizeIfDone();
					return;
				}

				// Client loader failed on an immediate route: update clientOutput in place with retryFn.
				clientWork.set(index, {
					kind: "failed",
					retryFn: retryClientFn,
				});
				reportFailure(ctx, "client-loader", outcome.cause);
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
						baseFrame: frameNow,
						entries: resetEntries,
						records: frameNow.records,
						error: frameNow.error,
						head: frameNow.head,
						documentAttrs: frameNow.documentAttrs,
						stylesheets: frameNow.stylesheets,
						documentUpdate: "skip",
						readSequence: frameNow.readSequence,
						preparedAt: frameNow.preparedAt,
						serverFailure: frameNow.serverFailure,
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
					baseFrame: liveFrame,
					entries: nextEntries,
					records: liveFrame.records,
					error: liveFrame.error,
					head: liveFrame.head,
					documentAttrs: liveFrame.documentAttrs,
					stylesheets: liveFrame.stylesheets,
					documentUpdate: "skip",
					readSequence: liveFrame.readSequence,
					preparedAt: liveFrame.preparedAt,
					serverFailure: liveFrame.serverFailure,
				});
			}),
		);
	}

	function handleServerPayload(
		payload: NavPayload,
		readSequence: number,
		attemptScope: Scope.Closeable,
	): Effect.Effect<void> {
		return Effect.gen(function* () {
			if (!checkStillActive()) {
				return;
			}
			// Excluded client loaders must stop before their ancestors receive the answer.
			for (const index of clientWork.keys()) {
				if (
					plan.prepared.records[index]?.pattern !==
					payload.routes[index]?.pattern
				) {
					stopClientWork(index);
				}
			}
			const records = withMountedShell(payload.routes);
			confirmation.confirm({
				records,
				matches: summarizeMatches(records, url.searchParams),
				failure: payload.failure,
			});
			const isNotFoundView =
				payload.failure === undefined &&
				payload.routes.at(-1)?.pattern ===
					PATTERN_PROTOCOL.notFoundPattern;

			const preparedCss = yield* Scope.provide(
				ctx.host.prepareStylesheets(payload.cssBundles),
				attemptScope,
			);
			ctx.host.preloadModules(payload.modulePreloadUrls);
			yield* preparedCss.ready;
			if (!checkStillActive()) {
				return;
			}

			// Dedicated NotFoundView returned by server: mount NotFoundView cleanly.
			if (isNotFoundView) {
				const liveFrame = getCoreState(ctx).frame;
				if (liveFrame === undefined) {
					return;
				}
				const preparedNotFound = yield* prepareBootPage(ctx, {
					records: payload.routes,
					guaranteedPrefixLength: payload.guaranteedPrefixLength,
					serverFailure: undefined,
					immediatePacks: payload.immediatePacks,
					url,
					historyState: input.historyState,
					head: payload.head,
					documentAttrs: payload.documentAttrs,
					stylesheets: preparedCss.stylesheets,
					scope: attemptScope,
				});
				if (
					!checkStillActive() ||
					preparedNotFound.kind !== "prepared"
				) {
					return;
				}
				const committed = commitFrame(ctx, {
					prepared: preparedNotFound,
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
				});
				if (Result.isFailure(committed)) {
					reportFailure(ctx, "nav", committed.failure.cause);
				} else {
					ctx.immediatePacks.registerServerPacks(
						ctx,
						preparedNotFound,
					);
				}
				cancel();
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
					existing !== undefined &&
					existing.match.pattern === record.pattern
				) {
					nextEntries.push({
						match: {
							pattern: record.pattern,
							params: record.params,
							splatValues: record.splatValues,
							input: mergedInput,
							serverOutput: nextServerOutput,
							clientOutput: existing.match.clientOutput,
						} as AnyPatternMatch<RuntimeApp>,
						view: existing.view,
						layerResources: existing.layerResources,
					});
				} else {
					const fallbackView =
						ctx.immediatePacks.resolveResidentPackView(
							record.pattern,
						) ??
						ctx.host.resolveResidentView?.({
							pattern: record.pattern,
							url: record.moduleUrl,
						});
					nextEntries.push({
						match: {
							pattern: record.pattern,
							params: record.params,
							splatValues: record.splatValues,
							input: mergedInput,
							serverOutput: nextServerOutput,
							clientOutput: undefined,
						} as AnyPatternMatch<RuntimeApp>,
						view: fallbackView,
						layerResources: createLayerResources({
							owner: generation,
							onCleanupErrorFn: (cause) => {
								reportFailure(
									ctx,
									"client-output-cleanup",
									cause,
								);
							},
						}),
					});
				}
			}

			const updatedFrame = commitInPlaceUpdate(ctx, {
				baseFrame: liveFrame,
				entries: nextEntries,
				records,
				error: frameError,
				head: payload.head,
				documentAttrs: payload.documentAttrs,
				stylesheets: preparedCss.stylesheets,
				documentUpdate: "apply",
				readSequence,
				preparedAt: ctx.runtime.monotonicTimeMillis(),
				serverFailure: payload.failure,
			});
			if (updatedFrame !== undefined && checkStillActive()) {
				serverWork = { kind: "settled" };
				ctx.immediatePacks.registerServerPacks(ctx, {
					generation,
					immediatePacks: payload.immediatePacks,
				});
				if (frameError !== undefined) {
					if (
						getFreshnessAttempt(ctx.freshness).phase === "running"
					) {
						applyFreshness(
							ctx,
							failAttempt(
								ctx.freshness,
								Exit.fail(
									new RevalidationError({
										reason: "page",
										cause: frameError.error,
									}),
								),
							),
						);
					}
					checkAndFinalizeIfDone();
					return;
				}
				ctx.clientLoaderRegistry.recordConfirmedChain({
					guaranteedPrefixLength: payload.guaranteedPrefixLength,
					url,
					positions: payload.routes.map((record, index) => {
						return {
							record,
							view: updatedFrame.entries[index]?.view,
						};
					}),
				});
				for (const layerPlan of plan.layers) {
					retainSettledLayer(layerPlan.positionIndex);
				}
				applyFreshness(
					ctx,
					satisfyDemand(ctx.freshness, { sequence: readSequence }),
				);
				checkAndFinalizeIfDone();
			}
		});
	}

	function handleServerTransportFailure(cause: unknown): void {
		if (!checkStillActive()) {
			return;
		}
		if (serverWork.kind !== "running") {
			return;
		}
		serverWork = {
			kind: "failed",
			scope: serverWork.scope,
			retryFn: retryServerFn,
		};
		reportFailure(ctx, "nav", cause);
		const liveFrame = getCoreState(ctx).frame;
		if (liveFrame === undefined) {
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
			closeScope(serverWork.scope);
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
				baseFrame: frameNow,
				entries: pendingEntries,
				records: frameNow.records,
				error: frameNow.error,
				head: frameNow.head,
				documentAttrs: frameNow.documentAttrs,
				stylesheets: frameNow.stylesheets,
				documentUpdate: "skip",
				readSequence: frameNow.readSequence,
				preparedAt: frameNow.preparedAt,
				serverFailure: undefined,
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
			baseFrame: liveFrame,
			entries: nextEntries,
			records: liveFrame.records,
			error: liveFrame.error,
			head: liveFrame.head,
			documentAttrs: liveFrame.documentAttrs,
			stylesheets: liveFrame.stylesheets,
			documentUpdate: "skip",
			readSequence: liveFrame.readSequence,
			preparedAt: liveFrame.preparedAt,
			serverFailure: undefined,
		});
	}

	function launchServerReconciliation(serverPrefetch?: typeof adopted): void {
		if (!checkStillActive()) {
			return;
		}
		const attemptScope = Scope.forkUnsafe(scope, "sequential");
		serverWork = { kind: "running", scope: attemptScope };
		ctx.runtime.forkInScope(
			attemptScope,
			Effect.gen(function* () {
				const readSequence =
					serverPrefetch?.preparation.readSequence ??
					++ctx.lastSequence;
				const result = yield* serverPrefetch === undefined
					? readPage(ctx, {
							url,
							requestKind: "nav",
						})
					: serverPrefetch.preparation.read;
				if (!checkStillActive()) {
					return;
				}
				switch (result.kind) {
					case "invalidated-prefetch":
						launchServerReconciliation();
						return;
					case "payload":
						yield* handleServerPayload(
							result.payload,
							readSequence,
							attemptScope,
						);
						return;
					case "redirect": {
						cancel();
						const target = resolveHttpRedirectUrl({
							location: result.location,
							baseUrl: result.baseUrl,
							fragmentSourceHref: url.href,
						});
						if (Result.isFailure(target)) {
							reportFailure(ctx, "nav", target.failure);
							return;
						}
						if (
							!checkNavigableOrigin(
								target.success,
								ctx.host.getCurrentHref(),
							)
						) {
							ctx.host.leaveDocument({
								load: {
									kind: "replace",
									href: target.success.href,
								},
							});
							return;
						}
						// Replace the optimistic history entry so Back does not loop.
						ctx.runtime.forkInScope(
							ctx.scope,
							ctx
								.startRedirectNav({
									href: target.success.href,
									skipWorkIndicator: input.skipWorkIndicator,
									read: "own",
								})
								.pipe(Effect.ignore),
						);
						return;
					}
					case "build-skew":
						cancel();
						recordBuildSkewAndRetire(ctx, result.skew);
						ctx.host.leaveDocument({
							load: { kind: "replace", href: url.href },
						});
						return;
					case "document":
						cancel();
						ctx.host.leaveDocument({
							load: { kind: "replace", href: url.href },
						});
						return;
					case "failure":
						handleServerTransportFailure(result.cause);
						return;
				}
			}),
		);
	}

	// A synchronous renderer can report a failure during the initial commit.
	releaseHiddenWork(getCoreState(ctx).frame!);
	for (const layerPlan of plan.layers) {
		if (clientWork.has(layerPlan.positionIndex)) {
			launchLayerClientLoader(layerPlan, false);
		}
	}

	if (plan.needsServerReconciliation) {
		launchServerReconciliation(adopted);
	}
}
