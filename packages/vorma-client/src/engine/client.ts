import * as Cause from "effect/Cause";
import * as Clock from "effect/Clock";
import * as Context from "effect/Context";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Fiber from "effect/Fiber";
import * as Option from "effect/Option";
import type * as AtomRegistry from "effect/reactivity/AtomRegistry";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import { createActivityTracker } from "primitives-ts/async-work/activity-indicator";
import { getErrorMsg } from "primitives-ts/error-msgs";
import { preloadAssetsEffect } from "./asset-preload.ts";
import { clientStateAtom, coreStateAtom } from "./atoms.ts";
import { awaitReady, closeBootMetadata, settleBoot } from "./boot-metadata.ts";
import type { AdmittedBootstrap } from "./boot.ts";
import { bootClient } from "./boot.ts";
import { createClientCache } from "./client-cache.ts";
import { createClientLoaderRegistry } from "./client-loaders.ts";
import { invalidateMountedRecords } from "./coherence.ts";
import {
	interruptFrameCommitWaiters,
	releaseAllUnreleasedOutputs,
} from "./commit.ts";
import { INITIAL_CORE_STATE } from "./core-state.ts";
import type { ClientCtx, RendererBinding } from "./ctx.ts";
import { registerClientService } from "./ctx.ts";
import { callApiEndpointEffect, streamApiEndpointOnCtx } from "./endpoints.ts";
import type { RevalidationError } from "./errors.ts";
import {
	AssetPreloadError,
	ClientBootError,
	NavError,
	PrefetchError,
} from "./errors.ts";
import { createClientEvents, reportFailure } from "./events.ts";
import { INITIAL_FRESHNESS, retireDemand } from "./freshness.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type {
	NavTarget,
	RawApiEndpointCall,
	RawTarget,
} from "./generated-types.ts";
import type { NavigationHost } from "./host.ts";
import { checkHistoryDelta } from "./host.ts";
import { createImmediatePackRegistry } from "./immediate-packs.ts";
import { cancelActiveImmediateReconciliation } from "./immediate-reconciliation.ts";
import { createLiveInvalidation } from "./live-invalidation.ts";
import { closeActiveCandidate, restartPendingNav, startNav } from "./nav.ts";
import { evictQueryCache, refreshActiveQueries } from "./queries.ts";
import { closeRendererEffect } from "./renderer-ownership.ts";
import {
	applyFreshness,
	awaitFreshReads,
	cancelActiveRevalidation,
	cancelScheduledRevalidation,
	registerRevalidationDemand,
} from "./revalidation.ts";
import {
	checkSelectedPage,
	createRouteCacheStore,
	evictRouteCacheSelection,
	prefetchDestinationEffect,
	retireAllRouteCache,
} from "./route-cache.ts";
import { closeScope, createClientRuntime } from "./runtime.ts";
import { getCoreState, updateState, writeCoreState } from "./state.ts";
import {
	checkNavigableOrigin,
	resolveTargetHref,
	toTargetHref,
} from "./targets.ts";
import type {
	SharedClientOptions,
	InvalidateClientDataOptions,
	RevalidationOptions,
	NavOptions,
	NavResult,
	PrefetchResult,
	RevalidationResult,
	VormaClientService,
} from "./types.ts";
import { syncUrlOnCtx } from "./url-sync.ts";
import { trackWorkOnCtx } from "./work-indicator.ts";

/*
Creating a client context starts nothing and touches no host APIs. Each client
instance owns an Effect v4 runtime (`ClientRuntime`), a scoped `AtomRegistry`,
a bounded buffer for client events, and per-instance caches with zero
document singletons or module-level mutable globals.
*/

export function createClientCtx(input: {
	readonly clientContract: ClientCtx["clientContract"];
	readonly host: NavigationHost<any>;
	readonly registry: AtomRegistry.AtomRegistry;
	readonly services?: Context.Context<never>;
	readonly getServices?: () => Context.Context<never>;
	readonly options: SharedClientOptions<RuntimeApp, any, any, any>;
	readonly renderer: RendererBinding;
	readonly clock?: Clock.Clock;
}): ClientCtx {
	const readInherited =
		input.getServices ?? (() => input.services ?? Context.empty());
	function readServices(): Context.Context<never> {
		const inherited = readInherited();
		return input.clock === undefined
			? inherited
			: Context.add(inherited, Clock.Clock, input.clock);
	}
	const scope = Scope.makeUnsafe("sequential");
	const documentScope = Scope.makeUnsafe("sequential");
	const runtime = createClientRuntime(scope, readServices);

	input.registry.set(coreStateAtom, INITIAL_CORE_STATE);

	const ctx: ClientCtx = {
		startRedirectNav: (redirectInput) => {
			return startNav(ctx, {
				href: redirectInput.href,
				replace: true,
				historyState: undefined,
				scrollToTop: undefined,
				scrollToHash: undefined,
				skipWorkIndicator: redirectInput.skipWorkIndicator,
				source: "redirect",
				read: redirectInput.read,
			});
		},
		clientContract: input.clientContract,
		restartPendingNav: () => restartPendingNav(ctx),
		invalidatedRecords: new WeakSet(),
		firstReusableSequence: 0,
		syncLiveInvalidation: createLiveInvalidation(() => ctx),
		replacePendingPageReads: () => {
			const needsFreshPage =
				ctx.activeImmediateReconciliation !== undefined ||
				ctx.activeRevalidation !== undefined;
			cancelActiveImmediateReconciliation(ctx);
			cancelActiveRevalidation(ctx, { abandonRunningAttempt: true });
			if (needsFreshPage) {
				registerRevalidationDemand(ctx, {
					immediate: false,
					skipWorkIndicator: true,
					waiter: undefined,
				});
			}
			restartPendingNav(ctx);
		},
		host: input.host,
		options: input.options,
		renderer: input.renderer,
		runtime,
		scope,
		generation: {
			scope: Scope.forkUnsafe(scope, "parallel"),
			documentScope,
			getServices: readServices,
		},
		releaseFrameOutputs: () => undefined,
		acknowledgedRevision: 0,
		frameCommitWaiters: new Map(),
		unreleasedDepartingOutputs: new Map(),
		registry: input.registry,
		coreState: INITIAL_CORE_STATE,
		clientEvents: createClientEvents(),
		navStartListeners: new Set(),
		clientLoaderRegistry: createClientLoaderRegistry(scope, (cause) => {
			reportFailure(ctx, "pattern-matching", cause);
		}),
		routeCache: createRouteCacheStore(scope),
		immediatePacks: createImmediatePackRegistry(),
		activeImmediateReconciliation: undefined,
		queryCache: createClientCache({ owner: scope }),
		sharedQueryFetches: new Map(),
		applicationActivity: createActivityTracker({
			onListenerErrorFn: (cause) => reportFailure(ctx, "listener", cause),
		}),
		revalidationDebounce: runtime.createTimerHandle(),
		pointerModality: "other",
		recordedRevalidationExits: new WeakSet(),
		bootMetadata: {
			kind: "unread",
			deferred: Deferred.makeUnsafe<boolean>(),
		},
		bootSettled: Deferred.makeUnsafe<boolean>(),
		lastSequence: 0,
		frameRevision: 0,
		scrollApplication: { kind: "unavailable" },
		navMachine: { kind: "idle" },
		activeRevalidation: undefined,
		freshness: INITIAL_FRESHNESS,
		rendererOwnership: { kind: "unmounted" },
		activeQueries: new Set(),
		runsBySupersedeKey: new Map(),
		endpointRuns: new Set(),
	};
	return ctx;
}

/**
 * Advances the generation: late results of older reads are discarded, reusable
 * page and query caches are retired, and any running revalidation is cancelled
 * so that the caller's demand starts a fresh read.
 */
function advanceGeneration(ctx: ClientCtx): void {
	const previous = ctx.generation;
	ctx.generation = {
		scope: Scope.forkUnsafe(ctx.scope, "parallel"),
		documentScope: previous.documentScope,
		getServices: previous.getServices,
	};
	ctx.syncLiveInvalidation();
	closeScope(previous.scope);
	evictQueryCache(ctx);
	ctx.clientLoaderRegistry.clearConfirmedPaths();
	cancelActiveImmediateReconciliation(ctx);
	ctx.immediatePacks.clear();
	retireAllRouteCache(ctx);
	for (const run of Array.from(ctx.endpointRuns)) {
		if (run.endsWithGeneration) {
			run.interrupt("generation-retired");
		}
	}
	cancelActiveRevalidation(ctx, { abandonRunningAttempt: true });
}

export type ManagedClient = {
	readonly client: VormaClientService<RuntimeApp>;
	readonly boot: (
		admitted?: AdmittedBootstrap,
	) => Effect.Effect<void, ClientBootError>;
	readonly dispose: () => void;
	readonly disposeEffect: () => Effect.Effect<void>;
};

/** Creates a `VormaClientService` and its lifecycle controls bound directly to `ctx`. */
export function createManagedClientFromCtx(ctx: ClientCtx): ManagedClient {
	function reportOutputCleanupError(cause: unknown): void {
		reportFailure(ctx, "client-output-cleanup", cause);
	}

	function closeDocumentEffect(): Effect.Effect<void> {
		return Effect.suspend(() => {
			releaseAllUnreleasedOutputs(ctx);
			ctx.releaseFrameOutputs();
			return Scope.close(ctx.generation.documentScope, Exit.void).pipe(
				Effect.catchCause((cause) => {
					if (!Cause.hasInterruptsOnly(cause)) {
						reportOutputCleanupError(Cause.squash(cause));
					}
					return Effect.void;
				}),
			);
		});
	}

	function closeClientEffect(): Effect.Effect<void> {
		return Effect.gen(function* () {
			interruptFrameCommitWaiters(ctx);
			const frame = getCoreState(ctx).frame;
			if (frame?.entryKey !== undefined) {
				ctx.host.rememberScroll(
					frame.entryKey,
					ctx.host.readScrollPosition(),
				);
			}
			closeActiveCandidate(ctx);
			ctx.host.clearPendingHostState();
			cancelActiveImmediateReconciliation(ctx);
			ctx.immediatePacks.clear();
			cancelActiveRevalidation(ctx);
			cancelScheduledRevalidation(ctx);
			for (const query of Array.from(ctx.activeQueries)) {
				query.stop();
			}
			applyFreshness(ctx, retireDemand(ctx.freshness, Exit.interrupt()));
			retireAllRouteCache(ctx);
			evictQueryCache(ctx);
			for (const run of Array.from(ctx.endpointRuns)) {
				run.interrupt("disposed");
			}
			closeBootMetadata(ctx);
			settleBoot(ctx, false);
			yield* ctx.clientEvents.shutdown;
			const stopping = yield* Effect.forkChild(
				Scope.close(ctx.scope, Exit.void),
				{
					startImmediately: true,
				},
			);
			yield* closeRendererEffect(ctx);
			yield* closeDocumentEffect();
			yield* Fiber.join(stopping);
		});
	}

	function navigate(
		target: NavTarget<RuntimeApp> & NavOptions,
	): Effect.Effect<NavResult, NavError> {
		return Effect.suspend(() => {
			const runtimeTarget = target as RawTarget & NavOptions;
			const href = resolveTargetHref(
				runtimeTarget,
				ctx.host.getCurrentHref(),
			);
			if (Result.isFailure(href)) {
				return Effect.fail(
					new NavError({
						stage: "target",
						msg: href.failure,
						cause: new Error(href.failure),
					}),
				);
			}
			return Effect.gen(function* () {
				yield* awaitReady(ctx);
				return yield* startNav(ctx, {
					href: href.success,
					replace: runtimeTarget.replace === true,
					historyState: runtimeTarget.historyState,
					scrollToTop: runtimeTarget.scrollToTop,
					scrollToHash: runtimeTarget.scrollToHash,
					skipWorkIndicator: runtimeTarget.skipWorkIndicator === true,
					forceServerPreparation:
						runtimeTarget.forceServerPreparation === true,
					source: "navigate",
					read: "shared",
				});
			});
		});
	}

	/**
	 * The same-origin page URL of a prefetch or an asset preload target, or
	 * the reason that the target is invalid, with its cause.
	 */
	function resolveSameOriginPage(
		target: NavTarget<RuntimeApp>,
		msgForOtherOrigin: string,
	): Result.Result<URL, { readonly msg: string; readonly cause: unknown }> {
		const baseHref = ctx.host.getCurrentHref();
		const href = resolveTargetHref(target as RawTarget, baseHref);
		if (Result.isFailure(href)) {
			return Result.fail({
				msg: href.failure,
				cause: new Error(href.failure),
			});
		}
		const url = Result.try(() => new URL(href.success, baseHref));
		if (Result.isFailure(url)) {
			return Result.fail({ msg: msgForOtherOrigin, cause: url.failure });
		}
		if (!checkNavigableOrigin(url.success, baseHref)) {
			return Result.fail({
				msg: msgForOtherOrigin,
				cause: new Error(msgForOtherOrigin),
			});
		}
		return Result.succeed(url.success);
	}

	function prefetch(
		target: NavTarget<RuntimeApp>,
	): Effect.Effect<PrefetchResult, PrefetchError> {
		return Effect.suspend(() => {
			const url = resolveSameOriginPage(
				target,
				"A prefetch needs a page on this origin.",
			);
			if (Result.isFailure(url)) {
				return Effect.fail(
					new PrefetchError({
						reason: "invalid-target",
						...url.failure,
					}),
				);
			}
			return Effect.andThen(
				awaitReady(ctx),
				prefetchDestinationEffect(ctx, { url: url.success }),
			);
		});
	}

	function preloadAssets(
		target: NavTarget<RuntimeApp>,
	): Effect.Effect<void, AssetPreloadError> {
		return Effect.suspend(() => {
			const url = resolveSameOriginPage(
				target,
				"An asset preload needs a page on this origin.",
			);
			if (Result.isFailure(url)) {
				return Effect.fail(
					new AssetPreloadError({
						reason: "invalid-target",
						...url.failure,
					}),
				);
			}
			return Effect.andThen(
				awaitReady(ctx),
				preloadAssetsEffect(ctx, { url: url.success }),
			);
		});
	}

	function requestRevalidation(
		input: Omit<Parameters<typeof registerRevalidationDemand>[1], "waiter">,
	): Effect.Effect<RevalidationResult, RevalidationError> {
		return Effect.suspend(() => {
			const completion = Deferred.makeUnsafe<
				RevalidationResult,
				RevalidationError
			>();
			registerRevalidationDemand(ctx, {
				...input,
				waiter: (exit) => {
					Deferred.doneUnsafe(completion, exit);
				},
			});
			return Deferred.await(completion);
		});
	}

	function revalidate(
		options?: RevalidationOptions,
	): Effect.Effect<RevalidationResult, RevalidationError> {
		return Effect.gen(function* () {
			yield* awaitReady(ctx);
			return yield* requestRevalidation({
				immediate: false,
				skipWorkIndicator: options?.skipWorkIndicator === true,
			});
		});
	}

	function invalidateClientData(
		options?: InvalidateClientDataOptions,
	): Effect.Effect<RevalidationResult, RevalidationError> {
		return Effect.gen(function* () {
			yield* awaitReady(ctx);
			const scoped =
				options !== undefined &&
				(options.destinations !== undefined ||
					options.patterns !== undefined ||
					options.endpoints !== undefined);
			if (scoped) {
				const selection = {
					destinations: new Set(options.destinations),
					patterns: new Set(options.patterns),
				};
				if (
					selection.destinations.size > 0 ||
					selection.patterns.size > 0
				) {
					evictRouteCacheSelection(ctx, selection);
				}
				const endpoints = new Set(options.endpoints);
				const currentFrame = getCoreState(ctx).frame;
				const selectedPage =
					currentFrame !== undefined &&
					// A local edit changes the visible destination but keeps the
					// data of the original read. Both select this mounted page.
					(checkSelectedPage(selection, currentFrame) ||
						selection.destinations.has(
							currentFrame.cacheWrite.destination,
						));
				if (options.skipRevalidate === true) {
					if (selectedPage) {
						invalidateMountedRecords(ctx);
					}
					evictQueryCache(ctx, endpoints);
					return { kind: "revalidated" as const };
				}
				if (selectedPage) {
					return yield* requestRevalidation({
						immediate: true,
						skipWorkIndicator: false,
						endpoints,
					});
				}
				return yield* Effect.flatten(
					awaitFreshReads(refreshActiveQueries(ctx, { endpoints })),
				);
			}
			advanceGeneration(ctx);
			if (options?.skipRevalidate === true) {
				for (const query of Array.from(ctx.activeQueries)) {
					query.clear();
				}
				return { kind: "revalidated" as const };
			}
			const completion = Deferred.makeUnsafe<
				RevalidationResult,
				RevalidationError
			>();
			registerRevalidationDemand(ctx, {
				immediate: true,
				skipWorkIndicator: false,
				waiter: (exit) => {
					Deferred.doneUnsafe(completion, exit);
				},
			});
			restartPendingNav(ctx);
			return yield* Deferred.await(completion);
		});
	}

	function traverseHistory(delta: number): Effect.Effect<void, NavError> {
		return Effect.suspend(() => {
			if (!checkHistoryDelta(delta)) {
				const msg = `History traversal delta must be a signed 32-bit integer (received ${String(delta)}).`;
				return Effect.fail(
					new NavError({
						stage: "target",
						msg,
						cause: new RangeError(msg),
					}),
				);
			}
			return Effect.gen(function* () {
				yield* awaitReady(ctx);
				if (delta === 0) {
					return;
				}
				const moved = ctx.host.traverseHistory(delta);
				if (Result.isFailure(moved)) {
					const msg =
						getErrorMsg(moved.failure) ??
						"The host history traversal failed.";
					return yield* Effect.fail(
						new NavError({
							stage: "commit",
							msg,
							cause: moved.failure,
						}),
					);
				}
			});
		});
	}

	function goBackInHistory(): Effect.Effect<void, NavError> {
		return traverseHistory(-1);
	}

	function goForwardInHistory(): Effect.Effect<void, NavError> {
		return traverseHistory(1);
	}

	const client: VormaClientService<RuntimeApp> = {
		registry: ctx.registry,
		navigate,
		traverseHistory,
		goBackInHistory,
		goForwardInHistory,
		prefetch,
		preloadAssets,
		toHref: toTargetHref,
		streamApiEndpoint: ((call: RawApiEndpointCall, options) => {
			return streamApiEndpointOnCtx(ctx, call, options);
		}) as VormaClientService<RuntimeApp>["streamApiEndpoint"],
		callApiEndpoint: (call) => {
			return callApiEndpointEffect(ctx, call as RawApiEndpointCall, {
				endsWithGeneration: true,
			}) as never;
		},
		revalidate,
		invalidateClientData,
		trackWork: (effect) => trackWorkOnCtx(ctx, effect),
		events: ctx.clientEvents.events,
		syncUrl: (options) => syncUrlOnCtx(ctx, options),
		getState: Effect.sync(() => {
			return getCoreState(ctx).lifecycle === "disposed"
				? Option.none()
				: ctx.registry.get(clientStateAtom);
		}),
	};
	registerClientService(client, {
		ctx,
		reportNavFailureFn: (error) => reportFailure(ctx, "nav", error),
	});

	function boot(
		admitted?: AdmittedBootstrap,
	): Effect.Effect<void, ClientBootError> {
		return Effect.suspend(() => {
			if (getCoreState(ctx).lifecycle !== "pre-boot") {
				return Effect.fail(
					new ClientBootError({
						reason: "disposed",
						msg: "A client boots once, and never after it is disposed.",
						cause: new Error(
							"The client already started or was disposed.",
						),
					}),
				);
			}
			updateState(ctx, (state) => {
				return {
					...state,
					lifecycle: "booting",
					frame: undefined,
				};
			});
			return ctx.runtime.provideServices(
				bootClient(ctx, admitted).pipe(Effect.onError(disposeEffect)),
			);
		});
	}

	const disposed = Deferred.makeUnsafe<void>();

	function disposeEffect(): Effect.Effect<void> {
		return Effect.suspend(() => {
			const coreState = getCoreState(ctx);
			if (coreState.lifecycle !== "disposed") {
				// Publish disposal before invoking any listener or renderer. A caller
				// can stop waiting without interrupting the client's finalizers.
				writeCoreState(ctx, { ...coreState, lifecycle: "disposed" });
				Effect.runCallback(
					ctx.runtime.provideServices(closeClientEffect()),
					{
						onExit: (exit) => {
							Deferred.doneUnsafe(disposed, exit);
						},
					},
				);
			}
			return Deferred.await(disposed);
		});
	}

	function dispose(): void {
		Effect.runCallback(disposeEffect());
	}

	return { client, boot, dispose, disposeEffect };
}
