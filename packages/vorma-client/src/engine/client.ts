import * as Cause from "effect/Cause";
import * as Clock from "effect/Clock";
import * as Context from "effect/Context";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Fiber from "effect/Fiber";
import * as Option from "effect/Option";
import * as Atom from "effect/reactivity/Atom";
import type * as AtomRegistry from "effect/reactivity/AtomRegistry";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import { createActivityTracker } from "primitives-ts/async-work/activity-indicator";
import { getErrorMsg } from "primitives-ts/error-msgs";
import { preloadAssetsEffect } from "./asset-preload.ts";
import { projectClientState, writeCoreState } from "./atoms.ts";
import { awaitReady, closeBootMetadata, settleBoot } from "./boot-metadata.ts";
import type { AdmittedBootstrap } from "./boot.ts";
import { bootClient } from "./boot.ts";
import { prepareNavRetirement } from "./candidate-slot.ts";
import { createClientLoaderRegistry } from "./client-loaders.ts";
import {
	clearSessionDocument,
	interruptFrameCommitWaiters,
	releaseFrameOutputs,
} from "./commit.ts";
import { INITIAL_CORE_STATE } from "./core-state.ts";
import type { ClientCtx, RendererBinding } from "./ctx.ts";
import { registerClientService } from "./ctx.ts";
import {
	callApiEndpointEffect,
	createClientStreamOperations,
} from "./endpoints.ts";
import type { RevalidationError } from "./errors.ts";
import {
	AssetPreloadError,
	ClientBootError,
	NavError,
	PrefetchError,
} from "./errors.ts";
import { createClientEvents, reportFailure } from "./events.ts";
import { getRefreshOwner } from "./freshness.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type {
	NavTarget,
	RawApiEndpointCall,
	RawTarget,
} from "./generated-types.ts";
import type { NavigationHost } from "./host.ts";
import { checkHistoryDelta, runHostEffect } from "./host.ts";
import { createImmediatePackRegistry } from "./immediate-packs.ts";
import { createLiveInvalidation } from "./live-invalidation.ts";
import {
	closeRetiredNavigation,
	restartPendingNav,
	retirePendingNavRead,
	startNav,
} from "./nav.ts";
import {
	resolveNavigationTarget,
	rememberDepartureScroll,
} from "./navigation-host.ts";
import { applyingDocument, managedDocumentAttrs } from "./presentation.ts";
import {
	evictQueryCache,
	prepareQueryRetirement,
	refreshActiveQueries,
	retireSelectedQueries,
} from "./queries.ts";
import { bindFreshness } from "./refresh-waiters.ts";
import { closeRendererEffect } from "./renderer-ownership.ts";
import {
	awaitFreshReads,
	registerRevalidationDemand,
	retireMountedPageReads,
} from "./revalidation.ts";
import {
	checkSelectedPage,
	retireRouteReads,
	prefetchDestinationEffect,
	prepareRouteRetirement,
} from "./route-cache.ts";
import type { RouteDecision } from "./route-decisions.ts";
import { closeScope, createClientRuntime, runCleanup } from "./runtime.ts";
import { getCoreState, notifyObserver, publishLifecycle } from "./state.ts";
import { checkNavigableOrigin, toTargetHref } from "./targets.ts";
import { initialClientDecisions, installClientEvent } from "./transitions.ts";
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

	writeCoreState(input.registry, INITIAL_CORE_STATE);

	const ctx: ClientCtx = {
		decisions: initialClientDecisions({
			scope: Scope.forkUnsafe(scope, "parallel"),
			documentScope,
			getServices: readServices,
		}),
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
				forceServerPreparation: redirectInput.read === "own",
			});
		},
		clientContract: input.clientContract,
		syncLiveInvalidation: createLiveInvalidation(() => ctx),
		replacePendingPageReads: () => {
			const needsFreshPage =
				ctx.decisions.reconciliation !== undefined ||
				getRefreshOwner(ctx.decisions.freshness) !== undefined;
			if (needsFreshPage) {
				registerRevalidationDemand(ctx, {
					immediate: false,
					skipWorkIndicator: true,
					waiter: undefined,
					releaseRetiredReadsFn: retireMountedPageReads(ctx, {
						skipRevalidate: false,
					}),
				});
			}
			restartPendingNav(ctx);
		},
		host: input.host,
		options: input.options,
		renderer: input.renderer,
		runtime,
		scope,
		get generation() {
			return this.decisions.generation;
		},
		registry: input.registry,
		coreState: INITIAL_CORE_STATE,
		clientEvents: createClientEvents(),
		navStartListeners: new Set(),
		nextHistoryArrival: Deferred.makeUnsafe<void>(),
		frameListeners: new Set(),
		clientLoaderRegistry: createClientLoaderRegistry(scope, (cause) => {
			reportFailure(ctx, "pattern-matching", cause);
		}),
		immediatePacks: createImmediatePackRegistry(),

		applicationActivity: createActivityTracker({
			onListenerErrorFn: (cause) => reportFailure(ctx, "listener", cause),
		}),
		recordedRevalidationExits: new WeakSet(),
		bootMetadata: {
			kind: "unread",
			deferred: Deferred.makeUnsafe<boolean>(),
		},
		bootSettled: Deferred.makeUnsafe<boolean>(),
		rendererOwnership: { kind: "unmounted" },

		runsBySupersedeKey: new Map(),
		endpointRuns: new Set(),
	};
	return ctx;
}

/**
 * The caller has withdrawn permission for old page and query reads to publish.
 * Detach the old routes and capture the old requests before cleanup can start
 * work in the new generation.
 */
function releaseRetiredGeneration(
	ctx: ClientCtx,
	previous: ClientCtx["generation"],
	retirement: RouteDecision | undefined,
): () => void {
	const runs = Array.from(ctx.endpointRuns);
	const releaseRoutes = retireRouteReads(
		ctx,
		undefined,
		undefined,
		retirement,
	);
	ctx.clientLoaderRegistry.clearConfirmedPaths();
	const releasePacks = ctx.immediatePacks.retire();
	return () => {
		releasePacks();
		releaseRoutes();
		closeScope(previous.scope);
		for (const run of runs) {
			if (run.endsWithGeneration) {
				run.interrupt("generation-retired");
			}
		}
	};
}

export type ManagedClient = {
	readonly client: VormaClientService<RuntimeApp>;
	readonly boot: (
		admitted?: AdmittedBootstrap,
	) => Effect.Effect<void, ClientBootError>;
	readonly dispose: () => void;
	readonly disposeEffect: () => Effect.Effect<void>;
};

type TargetInterceptors = {
	readonly [Operation in "navigate" | "prefetch" | "preloadAssets"]: (
		target: Parameters<VormaClientService<RuntimeApp>[Operation]>[0],
		href: string,
	) => ReturnType<VormaClientService<RuntimeApp>[Operation]> | undefined;
};

/** Creates a `VormaClientService` and its lifecycle controls bound directly to `ctx`. */
export function createManagedClientFromCtx(
	ctx: ClientCtx,
	closeSession?: Effect.Effect<void>,
	interceptors?: TargetInterceptors,
): ManagedClient {
	function reportOutputCleanupError(cause: unknown): void {
		reportFailure(ctx, "client-output-cleanup", cause);
	}

	function closeDocumentEffect(
		releaseOutputsFn: () => void,
	): Effect.Effect<void> {
		return Effect.suspend(() => {
			releaseOutputsFn();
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

	function closeClientEffect(
		presentation: ClientCtx["decisions"]["presentation"],
		visible: ClientCtx["coreState"]["frame"],
		releaseReadsFn: () => void,
	): Effect.Effect<void> {
		return Effect.gen(function* () {
			interruptFrameCommitWaiters(presentation);
			const frame = getCoreState(ctx).frame;
			if (frame?.entryKey !== undefined) {
				rememberDepartureScroll(ctx, frame.entryKey);
			}
			ctx.immediatePacks.clear();
			releaseReadsFn();
			for (const run of Array.from(ctx.endpointRuns)) {
				run.interrupt("disposed");
			}
			closeBootMetadata(ctx);
			settleBoot(ctx, false);
			// Signal every independent task before a host finalizer can wait
			// for one of them. Join all cleanup before releasing services.
			const stoppingTasks = yield* Effect.forkChild(
				Scope.close(ctx.runtime.taskScope, Exit.void),
				{ startImmediately: true },
			);
			yield* ctx.clientEvents.shutdown;
			// A hook interrupted by endSession can still use these scopes
			// while its cancellation runs. Join it before releasing them.
			yield* Deferred.await(installationFinished);
			const stopping = yield* Effect.forkChild(
				Scope.close(ctx.scope, Exit.void),
				{
					startImmediately: true,
				},
			);
			yield* closeRendererEffect(ctx);
			yield* closeDocumentEffect(() =>
				releaseFrameOutputs(presentation, visible),
			);
			const exits = yield* Fiber.awaitAll([stoppingTasks, stopping]);
			for (const exit of exits) {
				if (
					Exit.isFailure(exit) &&
					!Cause.hasInterruptsOnly(exit.cause)
				) {
					reportOutputCleanupError(Cause.squash(exit.cause));
				}
			}
		});
	}

	function navigate(
		target: NavTarget<RuntimeApp> & NavOptions,
	): Effect.Effect<NavResult, NavError> {
		return Effect.suspend(() => {
			const previousIntent =
				ctx.decisions.lifecycle === "ready"
					? ctx.decisions.navigationIntent
					: undefined;
			const runtimeTarget = target as RawTarget & NavOptions;
			const resolved = resolveNavigationTarget(ctx, runtimeTarget);
			if (Result.isFailure(resolved)) {
				return Effect.fail(resolved.failure);
			}
			return Effect.gen(function* () {
				yield* awaitReady(ctx);
				const expectedIntent =
					previousIntent ?? ctx.decisions.navigationIntent;
				const input = Result.try(() => {
					return {
						href: resolved.success.href,
						interceptFn:
							interceptors === undefined
								? undefined
								: () => {
										return interceptors.navigate(
											target,
											resolved.success.href,
										);
									},
						replace: runtimeTarget.replace === true,
						historyState: runtimeTarget.historyState,
						scrollToTop: runtimeTarget.scrollToTop,
						scrollToHash: runtimeTarget.scrollToHash,
						skipWorkIndicator:
							runtimeTarget.skipWorkIndicator === true,
						forceServerPreparation:
							runtimeTarget.forceServerPreparation === true,
						source: "navigate",
						read: "shared",
					} as const;
				});
				if (Result.isFailure(input)) {
					return yield* Effect.fail(
						new NavError({
							stage: "target",
							msg: "The navigation options could not be read.",
							cause: input.failure,
						}),
					);
				}
				return yield* startNav(ctx, input.success, expectedIntent);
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
	): Result.Result<
		{ readonly href: string; readonly url: URL },
		{ readonly msg: string; readonly cause: unknown }
	> {
		const resolved = resolveNavigationTarget(ctx, target as RawTarget);
		if (Result.isFailure(resolved)) {
			return Result.fail({
				msg: resolved.failure.msg,
				cause: resolved.failure.cause,
			});
		}
		const { href, baseHref } = resolved.success;
		const url = Result.try(() => new URL(href, baseHref));
		if (Result.isFailure(url)) {
			return Result.fail({ msg: msgForOtherOrigin, cause: url.failure });
		}
		if (!checkNavigableOrigin(url.success, baseHref)) {
			return Result.fail({
				msg: msgForOtherOrigin,
				cause: new Error(msgForOtherOrigin),
			});
		}
		return Result.succeed({ href, url: url.success });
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
			return Effect.andThen(awaitReady(ctx), () => {
				return (
					interceptors?.prefetch(target, url.success.href) ??
					prefetchDestinationEffect(ctx, { url: url.success.url })
				);
			});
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
			return Effect.andThen(awaitReady(ctx), () => {
				return (
					interceptors?.preloadAssets(target, url.success.href) ??
					preloadAssetsEffect(ctx, { url: url.success.url })
				);
			});
		});
	}

	function startRevalidation(
		input: Omit<Parameters<typeof registerRevalidationDemand>[1], "waiter">,
	): Effect.Effect<RevalidationResult, RevalidationError> {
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
	}

	function revalidate(
		options?: RevalidationOptions,
	): Effect.Effect<RevalidationResult, RevalidationError> {
		return Effect.gen(function* () {
			yield* awaitReady(ctx);
			return yield* startRevalidation({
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
			const skipRevalidate = options?.skipRevalidate === true;
			const scoped =
				options !== undefined &&
				(options.destinations !== undefined ||
					options.patterns !== undefined ||
					options.endpoints !== undefined);
			const selection = scoped
				? {
						destinations: new Set(options.destinations),
						patterns: new Set(options.patterns),
					}
				: undefined;
			const endpoints = scoped ? new Set(options.endpoints) : undefined;
			const currentFrame = getCoreState(ctx).frame;
			const selectedPage =
				selection === undefined ||
				(currentFrame !== undefined &&
					// A local edit changes the visible destination but keeps the
					// data of the original read. Both select this mounted page.
					(checkSelectedPage(selection, currentFrame) ||
						selection.destinations.has(
							currentFrame.cacheWrite.destination,
						)));
			const selectsRoutes =
				selection === undefined ||
				selection.destinations.size > 0 ||
				selection.patterns.size > 0;
			const previousGeneration = ctx.decisions.generation;
			const previousReads = ctx.decisions.queries.reads;
			const retired = installClientEvent(ctx, {
				kind: "invalidate",
				records: selectedPage ? "retire" : undefined,
				generation: scoped
					? "keep"
					: {
							...previousGeneration,
							scope: Scope.forkUnsafe(ctx.scope, "parallel"),
						},
				navigation: selectsRoutes
					? prepareNavRetirement(
							ctx,
							skipRevalidate ? "cancel" : "restart",
							selection,
						)
					: undefined,
				mounted: selectedPage
					? {
							readSequence: currentFrame?.readSequence,
							skipRevalidate,
						}
					: undefined,
				queries: prepareQueryRetirement(endpoints),
				routes: selectsRoutes
					? prepareRouteRetirement(selection)
					: undefined,
			});
			const releaseRoutes =
				ctx.decisions.generation !== previousGeneration
					? releaseRetiredGeneration(
							ctx,
							previousGeneration,
							retired.routes,
						)
					: selectsRoutes
						? retireRouteReads(
								ctx,
								selection,
								undefined,
								retired.routes,
							)
						: undefined;
			const finishNav = retirePendingNavRead(ctx, retired.navigation);
			const finishMounted = selectedPage
				? retireMountedPageReads(ctx, { skipRevalidate }, retired)
				: undefined;
			const retiredQueries = retireSelectedQueries(
				ctx,
				endpoints,
				retired.queries,
			);
			if (!scoped) {
				notifyObserver(ctx, () => {
					Atom.batch(() => {
						for (const read of previousReads.values()) {
							read.handle.withdraw(
								skipRevalidate ? "idle" : "refresh",
							);
						}
					});
				});
			}
			if (skipRevalidate) {
				if (selectedPage) {
					ctx.syncLiveInvalidation();
				}
				releaseRoutes?.();
				for (const query of retiredQueries.queries) {
					query.finishRetirement();
				}
				finishMounted?.();
				finishNav?.();
				return { kind: "revalidated" as const };
			}
			if (selectedPage) {
				const result = startRevalidation({
					immediate: true,
					skipWorkIndicator: false,
					retiredQueries,
					releaseRetiredReadsFn: () => {
						releaseRoutes?.();
						finishMounted?.();
					},
				});
				finishNav?.();
				return yield* result;
			}
			releaseRoutes?.();
			finishNav?.();
			return yield* Effect.flatten(
				awaitFreshReads(refreshActiveQueries(ctx, retiredQueries)),
			);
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
				const moved = runHostEffect(() =>
					ctx.host.traverseHistory(delta),
				);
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
		...createClientStreamOperations(ctx),
		callApiEndpoint: (call) => {
			return callApiEndpointEffect(ctx, call as RawApiEndpointCall, {
				endsWithGeneration: true,
			}) as never;
		},
		revalidate,
		endSession,
		invalidateClientData,
		trackWork: (effect) => trackWorkOnCtx(ctx, effect),
		events: ctx.clientEvents.events,
		syncUrl: (options) => syncUrlOnCtx(ctx, options),
		getState: Effect.sync(() => {
			const core = getCoreState(ctx);
			return core.lifecycle === "disposed"
				? Option.none()
				: projectClientState(core);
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
			if (!installClientEvent(ctx, { kind: "boot" })) {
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
			publishLifecycle(ctx, getCoreState(ctx));
			return ctx.runtime.provideServices(
				bootClient(ctx, admitted).pipe(
					Effect.tap(
						Deferred.succeed(installationFinished, undefined),
					),
					Effect.onError(disposeEffect),
				),
			);
		});
	}

	const installationFinished = Deferred.makeUnsafe<void>();
	const disposed = Deferred.makeUnsafe<void>();

	function endSession(): Effect.Effect<void> {
		return shutDown("session-ended");
	}

	function disposeEffect(): Effect.Effect<void> {
		return shutDown("disposed");
	}

	function shutDown(
		reason: "session-ended" | "disposed",
	): Effect.Effect<void> {
		return Effect.suspend(() => {
			if (reason === "disposed" || closeSession === undefined) {
				Deferred.doneUnsafe(installationFinished, Exit.void);
			}
			const coreState = getCoreState(ctx);
			const { navigation, navigationIntent, queries, presentation } =
				ctx.decisions;
			const retired = installClientEvent(ctx, {
				kind: "dispose",
				reason,
				queries: { kind: "evict", selection: undefined },
			});
			if (retired !== undefined) {
				const releaseRoutes = retireRouteReads(
					ctx,
					undefined,
					undefined,
					retired.routes,
				);
				evictQueryCache(ctx, undefined, retired.queries);
				const finish =
					retired.freshness === undefined
						? undefined
						: bindFreshness(retired.freshness, Exit.interrupt());
				// Publish disposal before invoking any listener or renderer. A caller
				// can stop waiting without interrupting the client's finalizers.
				notifyObserver(ctx, () => {
					Atom.batch(() => {
						for (const read of queries.reads.values()) {
							read.handle.withdraw("disposed");
						}
						publishLifecycle(
							ctx,
							reason === "session-ended"
								? INITIAL_CORE_STATE
								: coreState,
						);
					});
				});
				if (
					reason === "session-ended" &&
					!applyingDocument(presentation)
				) {
					clearSessionDocument(
						ctx,
						presentation.documentOwnership.kind === "unpublished"
							? managedDocumentAttrs(
									presentation.documentOwnership,
								)
							: coreState.frame?.documentAttrs,
					);
				}
				// Start interrupting the browser program before a renderer or
				// loader can wait for it. The session owns this client's dispose
				// finalizer, so services still wait for both to finish.
				if (reason === "session-ended" && closeSession !== undefined) {
					runCleanup(closeSession, reportOutputCleanupError);
				}
				Effect.runCallback(
					ctx.runtime.provideServices(
						closeClientEffect(presentation, coreState.frame, () => {
							if (retired.reconciliation !== undefined) {
								closeScope(retired.reconciliation.scope);
							}
							finish?.release();
							for (const read of queries.reads.values()) {
								read.handle.stop();
							}
							for (const request of queries.requests.values()) {
								request.cancel?.();
							}
							closeRetiredNavigation(
								{ navigation, navigationIntent },
								{ kind: "disposed" },
							);
							finish?.deliver();
							releaseRoutes();
						}),
					),
					{
						onExit: (exit) => {
							Deferred.doneUnsafe(disposed, exit);
						},
					},
				);
			}
			// A loader, renderer, or service finalizer can end its own session.
			// Only the client owner can join cleanup without waiting on itself.
			return reason === "session-ended"
				? Effect.void
				: Deferred.await(disposed);
		});
	}

	function dispose(): void {
		Effect.runCallback(disposeEffect());
	}

	return { client, boot, dispose, disposeEffect };
}
