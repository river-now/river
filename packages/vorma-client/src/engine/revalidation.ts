import * as Cause from "effect/Cause";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Option from "effect/Option";
import * as Result from "effect/Result";
import type * as Schedule from "effect/Schedule";
import * as Scope from "effect/Scope";
import { BUILD_REFUSAL_MSG } from "../protocol/contract.ts";
import {
	checkNavIdle,
	getActiveCandidate,
	prepareNavRetirement,
} from "./candidate-slot.ts";
import type { ConfirmedInvalidation } from "./coherence.ts";
import { checkMountedRecordsAffected } from "./coherence.ts";
import { commitFrame } from "./commit.ts";
import type { CommittedFrame } from "./core-state.ts";
import type {
	ClientCtx,
	NavExit,
	NavMachine,
	RefreshRun,
	RevalidationExit,
	RevalidationWaiter,
} from "./ctx.ts";
import { RevalidationError } from "./errors.ts";
import { reportFailure } from "./events.ts";
import type { FreshnessEvent } from "./freshness.ts";
import {
	getFreshnessAttempt,
	getDebounceOwner,
	getRefreshOwner,
	getRefreshRun,
} from "./freshness.ts";
import { sameHistoryLocation } from "./history.ts";
import type { HostHistoryEntry, HostUnsettledTraversal } from "./host.ts";
import { runHostEffect } from "./host.ts";
import { syncInvalidatedLayers } from "./immediate-reconciliation.ts";
import { closeRetiredNavigation, retirePendingNavRead } from "./nav.ts";
import {
	awaitMountedHistoryEntry,
	requestDocumentLoad,
} from "./navigation-host.ts";
import { previewPage, runPageCommit } from "./page-commit.ts";
import type { Preparation, PreparedPage } from "./prepare.ts";
import { startPreparation } from "./prepare.ts";
import {
	prepareQueryRetirement,
	refreshActiveQueries,
	retireQueriesForRefresh,
	retireSelectedQueries,
} from "./queries.ts";
import type { RetiredQueries } from "./queries.ts";
import { bindFreshness } from "./refresh-waiters.ts";
import type { RouteTimeMillis } from "./route-cache.ts";
import {
	recordBuildSkewAndRetire,
	readRouteTimeMillis,
	earliestPreparationTimeMillis,
	retainCommittedFrameOutputs,
	prepareRouteRetirement,
	retireRouteReads,
} from "./route-cache.ts";
import { checkScopeClosed, closeScope } from "./runtime.ts";
import {
	getCoreState,
	updateState,
	publishPageState,
	syncDeferredMutationRefresh,
} from "./state.ts";
import {
	checkNavigableOrigin,
	readDestination,
	resolveHttpRedirectUrl,
} from "./targets.ts";
import type { ClientEvent, Retired } from "./transitions.ts";
import { canStartAttempt, installClientEvent } from "./transitions.ts";

/*
Revalidation: demands for fresh data and the independent Effect fiber that
satisfies them outside the navigation slot. Manual and focus demands debounce by 8 ms
with an attempt-owned timer so demands in one turn share
one read. A mutation's demand starts immediately.
*/

export const REVALIDATION_DEBOUNCE_MILLIS = 8;

function recordLastResult(ctx: ClientCtx, exit: RevalidationExit): void {
	updateState(ctx, (state) => {
		return {
			...state,
			revalidation: {
				...state.revalidation,
				lastResult: Option.some(exit),
			},
		};
	});
}

/** Detached completions belong to this event even when a listener starts another refresh. */
function applyFreshness(
	ctx: ClientCtx,
	event: FreshnessEvent,
	exit: RevalidationExit = Exit.succeed({ kind: "revalidated" }),
) {
	const previous = ctx.decisions.freshness;
	const transition = installClientEvent(ctx, { kind: "freshness", event });
	if (transition.facts === previous) {
		return;
	}
	const bound = bindFreshness(transition, exit);
	bound.release();
	if (transition.syncLayers) {
		syncInvalidatedLayers(ctx);
	}
	publishPageState(ctx);
	bound.deliver();
	startAttemptNow(ctx);
}

/** Retiring loaders can itself publish idle layer state without changing
 * which navigation requested the handoff. */
export function captureNavigationIntent(ctx: ClientCtx): () => boolean {
	const { navigation, navigationIntent, generation } = ctx.decisions;
	return () => {
		return (
			ctx.decisions.lifecycle !== "disposed" &&
			ctx.decisions.generation === generation &&
			ctx.decisions.navigationIntent === navigationIntent &&
			ctx.decisions.navigation === navigation
		);
	};
}

/** Layer cleanup can publish a new revision without replacing either the
 * mounted page read or its history entry. Retiring a generation also leaves
 * its last frame mounted until another read commits. */
export function getMountedDeparture(
	ctx: ClientCtx,
	departure: CommittedFrame | undefined,
): CommittedFrame | undefined {
	const { frame } = getCoreState(ctx);
	return ctx.decisions.lifecycle === "ready" &&
		frame !== undefined &&
		departure !== undefined &&
		frame.generation === departure.generation &&
		frame.readSequence === departure.readSequence &&
		frame.href === departure.href &&
		frame.entryKey === departure.entryKey &&
		frame.historyStateRevision === departure.historyStateRevision &&
		frame.entryNavigationIndex === departure.entryNavigationIndex &&
		frame.entryPosition?.epoch === departure.entryPosition?.epoch &&
		frame.entryPosition?.index === departure.entryPosition?.index
		? frame
		: undefined;
}

/** A successor intent, a different page read or a changed entry revokes a handoff. */
export function captureHandoff(ctx: ClientCtx): () => boolean {
	const current = captureNavigationIntent(ctx);
	const departure = getCoreState(ctx).frame;
	return () => current() && getMountedDeparture(ctx, departure) !== undefined;
}

/** Reloads the host's current URL as a document after client navigation cannot complete. */
export function reloadDocument(
	ctx: ClientCtx,
	cause: unknown,
	navExit?: NavExit,
): "requested" | "refused" | "superseded" {
	const ownsHandoff = captureHandoff(ctx);
	applyFreshness(
		ctx,
		{ kind: "retire" },
		Exit.fail(new RevalidationError({ reason: "page", cause })),
	);
	reportFailure(ctx, "nav", cause);
	// Freshness waiters and failure listeners can synchronously navigate.
	if (!ownsHandoff()) {
		return "superseded";
	}
	const reloaded = runHostEffect(() => ctx.host.reloadDocument());
	if (Result.isFailure(reloaded)) {
		reportFailure(ctx, "nav", reloaded.failure);
		return ownsHandoff() ? "refused" : "superseded";
	}
	if (ownsHandoff()) {
		retireDocumentReads(ctx, { navExit });
	}
	return "requested";
}

/** Revoke publication before cache eviction or cleanup can invoke application
 * code. Complete only the captured reads after the caller retires its other
 * selections. A navigation to a different page keeps its own attempt. */
export function retireMountedPageReads(
	ctx: ClientCtx,
	options: {
		readonly skipRevalidate: boolean;
		readonly exit?: RevalidationExit;
	},
	planned?: Retired,
): () => void {
	const frame = getCoreState(ctx).frame;
	const retired =
		planned ??
		installClientEvent(ctx, {
			kind: "invalidate",
			generation: "keep",
			mounted: {
				skipRevalidate: options.skipRevalidate,
				readSequence: frame?.readSequence,
			},
		});
	const immediate = retired.reconciliation;
	const transition =
		retired.freshness === undefined
			? undefined
			: bindFreshness(
					retired.freshness,
					options.exit ?? Exit.succeed({ kind: "cancelled" }),
				);
	return () => {
		if (immediate !== undefined) {
			closeScope(immediate.scope);
		}
		transition?.release();
		syncInvalidatedLayers(ctx);
		if (transition !== undefined) {
			publishPageState(ctx);
			transition.deliver();
		}
	};
}

/** Retire reads when the host accepts departure or cannot restore the
 * mounted entry. A failed restoration preserves the next queued request. */
export function retireDocumentReads(
	ctx: ClientCtx,
	options: {
		readonly exit?: RevalidationExit;
		readonly navExit?: NavExit | undefined;
		readonly movement?: HostUnsettledTraversal | void;
		readonly unrestored?: Extract<NavMachine, { kind: "unrestored" }>;
	} = {},
): void {
	const {
		exit = Exit.succeed({ kind: "cancelled" } as const),
		navExit = Exit.succeed({ kind: "superseded" } as const),
		unrestored,
	} = options;
	const { navigation, navigationIntent } = ctx.decisions;
	const retired = installClientEvent(ctx, {
		...(unrestored ??
			({
				kind: "depart",
				movement: options.movement ?? undefined,
			} as const)),
		readSequence: getCoreState(ctx).frame?.readSequence,
	});
	if (retired === undefined) {
		return;
	}
	const finish = retireMountedPageReads(
		ctx,
		{ skipRevalidate: true, exit },
		retired,
	);
	publishPageState(
		ctx,
		Exit.isFailure(navExit) || navExit.value.kind === "cancelled"
			? { lastNavResult: navExit }
			: {},
	);
	closeRetiredNavigation(
		{ navigation, navigationIntent },
		{ kind: unrestored?.kind ?? "depart", exit: navExit },
	);
	if (retired.queries !== undefined) {
		const retiredQueries = retireSelectedQueries(
			ctx,
			"pending",
			retired.queries,
		);
		for (const query of retiredQueries.queries) {
			query.finishRetirement();
		}
	}
	finish();
}

/** A direct history edit can invalidate the pending page read. */
export function abandonActiveRevalidation(ctx: ClientCtx): void {
	if (getRefreshOwner(ctx.decisions.freshness) !== undefined) {
		applyFreshness(ctx, { kind: "abandon" });
	}
}

/** Completes on the first failed/cancelled read or after every selected read succeeds. */
export function awaitFreshReads(
	reads: ReadonlyArray<Effect.Effect<RevalidationExit>>,
): Effect.Effect<RevalidationExit> {
	if (reads.length === 0) {
		return Effect.succeed(Exit.succeed({ kind: "revalidated" }));
	}
	if (reads.length === 1) {
		return reads[0]!;
	}
	return Effect.forEach(
		reads,
		(read): Effect.Effect<void, RevalidationExit> => {
			return Effect.flatMap(read, (exit) => {
				const succeeded =
					Exit.isSuccess(exit) && exit.value.kind === "revalidated";
				return succeeded ? Effect.void : Effect.fail(exit);
			});
		},
		{ concurrency: "unbounded", discard: true },
	).pipe(
		Effect.as<RevalidationExit>(Exit.succeed({ kind: "revalidated" })),
		Effect.catch((earlyExit) => Effect.succeed(earlyExit)),
	);
}

/**
 * Revalidates the page and the selected active query atoms. A global demand
 * retires reusable data before it starts the new reads.
 */
export function registerRevalidationDemand(
	ctx: ClientCtx,
	input: {
		readonly immediate: boolean;
		readonly skipWorkIndicator: boolean;
		readonly waiter: RevalidationWaiter | undefined;
		readonly afterSequence?: number;
		readonly retiredQueries?: RetiredQueries;
		readonly releaseRetiredReadsFn?: () => void;
		readonly writeBarrier?: boolean;
		readonly invalidation?: ConfirmedInvalidation;
	},
): void {
	if (getCoreState(ctx).lifecycle !== "ready") {
		input.releaseRetiredReadsFn?.();
		input.waiter?.(Exit.interrupt());
		return;
	}
	const deferred =
		input.retiredQueries?.scope !== "selected" &&
		input.invalidation === undefined
			? ctx.decisions.deferredMutationRefresh
			: undefined;
	function waiter(exit: RevalidationExit): void {
		if (
			deferred !== undefined &&
			Exit.isSuccess(exit) &&
			exit.value.kind === "revalidated" &&
			installClientEvent(ctx, { kind: "full-refresh-complete", deferred })
		) {
			syncDeferredMutationRefresh(ctx);
		}
		if (
			!Cause.hasInterruptsOnly(
				Exit.isFailure(exit) ? exit.cause : Cause.empty,
			) &&
			!ctx.recordedRevalidationExits.has(exit)
		) {
			ctx.recordedRevalidationExits.add(exit);
			recordLastResult(ctx, exit);
			if (Exit.isFailure(exit)) {
				const err = Cause.findError(exit.cause);
				const cause =
					err._tag === "Success"
						? err.success.cause
						: Cause.squash(exit.cause);
				reportFailure(
					ctx,
					Result.isSuccess(err) && err.success.reason === "build-skew"
						? { source: "revalidation", reason: "build-skew" }
						: "revalidation",
					cause,
				);
			}
		}
		input.waiter?.(exit);
	}
	const queryRead = Scope.forkUnsafe(ctx.scope, "sequential");
	const debounce = input.immediate
		? undefined
		: ctx.runtime.createTimerHandle();
	const frame = getCoreState(ctx).frame;
	const retired = installClientEvent(ctx, {
		kind: "refresh",
		unaffected: input.invalidation?.unaffected,
		afterSequence: input.afterSequence,
		mounted: input.writeBarrier
			? { readSequence: frame?.readSequence, skipRevalidate: false }
			: undefined,
		navigation: input.writeBarrier
			? prepareNavRetirement(ctx, "restart")
			: undefined,
		queries:
			input.retiredQueries === undefined
				? prepareQueryRetirement(input.invalidation)
				: undefined,
		routes:
			input.afterSequence === undefined &&
			input.retiredQueries === undefined
				? prepareRouteRetirement()
				: undefined,
		request: {
			debounce,
			waiter,
			skipWorkIndicator: input.skipWorkIndicator,
			scoped:
				input.retiredQueries?.scope === "selected" ||
				input.invalidation !== undefined,
			queryRead,
		},
	});
	if (retired === undefined) {
		closeScope(queryRead);
		input.releaseRetiredReadsFn?.();
		input.waiter?.(Exit.interrupt());
		return;
	}
	const releaseMounted = retireMountedPageReads(
		ctx,
		{ skipRevalidate: false },
		retired,
	);
	const finishNav = retirePendingNavRead(ctx, retired.navigation);
	const releaseRoutes =
		retired.routes === undefined
			? undefined
			: retireRouteReads(ctx, undefined, undefined, retired.routes);
	const retiredQueries = retireQueriesForRefresh(ctx, input, retired.queries);
	if (input.afterSequence === undefined) {
		ctx.syncLiveInvalidation();
	}
	releaseRoutes?.();
	releaseMounted();
	input.releaseRetiredReadsFn?.();
	const reads = refreshActiveQueries(ctx, retiredQueries);
	if (reads.length !== 0) {
		ctx.runtime.forkInScope(
			queryRead,
			Effect.map(awaitFreshReads(reads), (exit) => {
				applyFreshness(
					ctx,
					{
						kind: "queries",
						queryRead,
						result:
							Exit.isSuccess(exit) &&
							exit.value.kind === "revalidated"
								? "revalidated"
								: "failed",
					},
					exit,
				);
			}),
		);
	}
	finishNav?.();
	if (
		debounce !== undefined &&
		getDebounceOwner(ctx.decisions.freshness) === debounce
	) {
		debounce.schedule(
			REVALIDATION_DEBOUNCE_MILLIS,
			() => {
				applyFreshness(ctx, {
					kind: "debounce-elapsed",
					owner: debounce,
				});
			},
			(cause) => {
				applyFreshness(
					ctx,
					{ kind: "debounce-failed", owner: debounce },
					Exit.fail(new RevalidationError({ reason: "page", cause })),
				);
			},
		);
	}
	if (reads.length === 0) {
		applyFreshness(ctx, {
			kind: "queries",
			queryRead,
			result: "revalidated",
		});
	} else {
		publishPageState(ctx);
		startAttemptNow(ctx);
	}
}

/** A write that may have committed invalidates even a pending page read.
 * Restart the read and preserve the navigation and its waiters. A mutation
 * redirect has already started a fresh read. */
export function registerWriteRevalidation(
	ctx: ClientCtx,
	input: {
		readonly skipWorkIndicator: boolean;
		readonly waiter: RevalidationWaiter | undefined;
		readonly afterSequence?: number;
		readonly retiredQueries?: RetiredQueries;
		readonly invalidation?: ConfirmedInvalidation;
	},
): void {
	const barrier = input.afterSequence === undefined;
	const pending = barrier ? getActiveCandidate(ctx) : undefined;
	// Live events address subscribed results. A mutation additionally needs
	// the page middleware to run, even when every loader can be skipped.
	if (
		input.invalidation?.source === "live" &&
		pending === undefined &&
		ctx.decisions.reconciliation === undefined &&
		ctx.decisions.freshness.state.kind === "idle" &&
		!checkMountedRecordsAffected(ctx, input.invalidation)
	) {
		const retired = installClientEvent(ctx, {
			kind: "invalidate",
			generation: "keep",
			queries: prepareQueryRetirement(input.invalidation),
			routes: prepareRouteRetirement(),
		});
		const releaseRoutes = retireRouteReads(
			ctx,
			undefined,
			undefined,
			retired.routes,
		);
		const retiredQueries = retireQueriesForRefresh(
			ctx,
			input,
			retired.queries,
		);
		releaseRoutes();
		const reads = refreshActiveQueries(ctx, retiredQueries);
		ctx.runtime.forkInScope(
			ctx.scope,
			Effect.map(awaitFreshReads(reads), (exit) => {
				if (Exit.isFailure(exit)) {
					reportFailure(
						ctx,
						"live-invalidation",
						Cause.squash(exit.cause),
					);
				}
			}),
		);
		return;
	}
	registerRevalidationDemand(ctx, {
		...input,
		immediate: true,
		writeBarrier: barrier,
	});
}

/** Starts the attempt for the outstanding demand when nothing else blocks it. */
export function startAttemptNow(ctx: ClientCtx): void {
	if (!canStartAttempt(ctx.decisions)) {
		return;
	}
	const pending = ctx.decisions.freshness;
	const returning = Result.try(() => ctx.host.checkReturningHistory());
	if (
		pending !== ctx.decisions.freshness ||
		!canStartAttempt(ctx.decisions)
	) {
		return;
	}
	if (Result.isFailure(returning)) {
		applyFreshness(
			ctx,
			{ kind: "retire" },
			Exit.fail(
				new RevalidationError({
					reason: "page",
					cause: returning.failure,
				}),
			),
		);
		return;
	}
	const returningHistory = returning.success;
	const executor: Extract<
		ClientEvent,
		{ kind: "start-attempt" }
	>["executor"] =
		ctx.decisions.navigation.kind === "running"
			? { kind: "navigation" }
			: {
					kind: "revalidation",
					owner: Symbol(),
					scope: Scope.forkUnsafe(ctx.scope, "sequential"),
					locationChanged: Deferred.makeUnsafe<void>(),
				};
	const start = installClientEvent(ctx, {
		kind: "start-attempt",
		executor,
		returningHistory,
	});
	if (start === "idle") {
		if (executor.kind === "revalidation") {
			closeScope(executor.scope);
		}
		return;
	}
	publishPageState(ctx);
	if (
		start.kind === "revalidation" &&
		getRefreshRun(ctx.decisions.freshness) === start
	) {
		startIndependentRevalidation(ctx, start);
	}
}

/** Fragments and history state are loader inputs. Only path or search changes
 * require a different server read. The preview must also name the live entry. */
function decideRefreshLocation(input: {
	readonly expected: HostHistoryEntry;
	readonly observed: HostHistoryEntry;
}): "read" | "assemble" | "continue" {
	const { expected, observed } = input;
	if (
		readDestination(new URL(expected.href)) !==
		readDestination(new URL(observed.href))
	) {
		return "read";
	}
	return sameHistoryLocation(input) ? "continue" : "assemble";
}

function startIndependentRevalidation(ctx: ClientCtx, run: RefreshRun): void {
	// A retry is a new server request, even when a schedule delayed it.
	const singleAttempt = Effect.suspend(() =>
		executeRevalidationAttempt(ctx, run),
	);
	const schedule = ctx.options.revalidationRetrySchedule;
	const withRetries: Effect.Effect<void, RevalidationError> =
		schedule === undefined
			? singleAttempt
			: Effect.retry(singleAttempt, {
					schedule: schedule as Schedule.Schedule<
						unknown,
						RevalidationError
					>,
					while: (error) => {
						return (
							getRefreshOwner(ctx.decisions.freshness) ===
								run.owner && error.reason !== "build-skew"
						);
					},
				});
	const handled = withRetries.pipe(
		Effect.catchCause((cause) => {
			return Effect.sync(() => {
				if (getRefreshOwner(ctx.decisions.freshness) !== run.owner) {
					closeScope(run.scope);
					return;
				}
				const error = Cause.findError(cause);
				const exit = Cause.hasInterruptsOnly(cause)
					? Exit.succeed({ kind: "cancelled" as const })
					: Exit.fail(
							Result.isSuccess(error)
								? error.success
								: new RevalidationError({
										reason: "page",
										cause: Cause.squash(cause),
									}),
						);
				applyFreshness(
					ctx,
					{
						kind: "finish-refresh",
						owner: run.owner,
						outcome: "failed",
					},
					exit,
				);
			});
		}),
	);
	ctx.runtime.forkInScope(run.scope, handled);
}

function executeRevalidationAttempt(
	ctx: ClientCtx,
	run: RefreshRun,
): Effect.Effect<void, RevalidationError> {
	function checkStillActive(): boolean {
		return (
			!checkScopeClosed(run.scope) &&
			getRefreshOwner(ctx.decisions.freshness) === run.owner
		);
	}

	function cancelRevalidation(): void {
		applyFreshness(
			ctx,
			{
				kind: "finish-refresh",
				owner: run.owner,
				outcome: "failed",
			},
			Exit.succeed({ kind: "cancelled" }),
		);
	}

	// Loader and hook callbacks are bound to a single location. A local
	// edit wakes this loop even if one of those callbacks never settles.
	function publishRefresh(input: {
		readonly outcome: PreparedPage;
		readonly target: HostHistoryEntry;
		readonly attempt: Deferred.Deferred<void>;
	}) {
		const { outcome, target, attempt } = input;
		return runPageCommit(ctx, {
			scope: run.scope,
			prepared: outcome,
			reason: "revalidation",
			next: previewPage({
				prepared: outcome,
				href: target.href,
				historyEntryKey: target.entryKey,
				historyState: target.userState,
				reason: "revalidation",
			}),
			commitNowFn: () => {
				if (
					!checkStillActive() ||
					!checkNavIdle(ctx) ||
					getCoreState(ctx).lifecycle !== "ready" ||
					outcome.generation !== ctx.generation
				) {
					return undefined;
				}
				const position = runHostEffect(() =>
					ctx.host.readHistoryEntry(),
				);
				if (!checkStillActive()) {
					return undefined;
				}
				if (Result.isFailure(position)) {
					return Result.fail({
						stage: "commit",
						cause: position.failure,
					});
				}
				if (
					run.locationChanged !== attempt ||
					decideRefreshLocation({
						expected: target,
						observed: position.success,
					}) !== "continue"
				) {
					return undefined;
				}
				return commitFrame(ctx, {
					prepared: outcome,
					source: {
						kind: "refresh",
						owner: run.owner,
					},
					href: target.href,
					historyState: target.userState,
					reason: "revalidation",
					documentUpdate: "apply",
					historyEntry: { kind: "adopt", expected: target },
					scrollIntent: undefined,
				});
			},
		});
	}

	function useRead(preparation: Preparation, initial: HostHistoryEntry) {
		return Effect.gen(function* () {
			let active = preparation;
			let location = initial;
			let signal = changed;
			while (checkStillActive()) {
				const target = location;
				const attempt = signal;
				const retarget = Effect.as(Deferred.await(attempt), {
					kind: "retarget",
				} as const);
				const outcome = yield* Effect.raceFirst(
					active.outcome,
					retarget,
				);
				if (!checkStillActive()) {
					return;
				}
				if (
					outcome.kind === "redirect" &&
					ctx.decisions.navigationIntent.kind === "deferred"
				) {
					cancelRevalidation();
					return;
				}
				let observed =
					outcome.kind === "redirect"
						? yield* Effect.result(awaitMountedHistoryEntry(ctx))
						: runHostEffect(() => ctx.host.readHistoryEntry());
				if (!checkStillActive()) {
					return;
				}
				if (Result.isFailure(observed)) {
					return yield* Effect.fail(
						new RevalidationError({
							reason: "page",
							cause: observed.failure,
						}),
					);
				}
				if (
					outcome.kind !== "retarget" &&
					attempt === run.locationChanged &&
					decideRefreshLocation({
						expected: target,
						observed: observed.success,
					}) === "continue"
				) {
					switch (outcome.kind) {
						case "invalidated-prefetch":
						case "aborted":
							cancelRevalidation();
							return;
						case "failure":
							return yield* Effect.fail(
								new RevalidationError({
									reason: "page",
									cause: outcome.cause,
								}),
							);
						case "document":
							return yield* Effect.fail(
								new RevalidationError({
									reason: "page",
									cause: new Error(
										"The page request answered with a response that is not Vorma's.",
									),
								}),
							);
						case "build-skew":
							recordBuildSkewAndRetire(ctx, outcome.skew);
							return yield* Effect.fail(
								new RevalidationError({
									reason: "build-skew",
									cause: new Error(BUILD_REFUSAL_MSG),
								}),
							);
						case "redirect": {
							// A link can be waiting for the host to restore history
							// without having started a navigation candidate yet.
							if (
								ctx.decisions.navigationIntent.kind ===
								"deferred"
							) {
								cancelRevalidation();
								return;
							}
							const redirect = resolveHttpRedirectUrl({
								location: outcome.location,
								baseUrl: outcome.baseUrl,
								fragmentSourceHref: target.href,
							});
							if (Result.isFailure(redirect)) {
								return yield* Effect.fail(
									new RevalidationError({
										reason: "page",
										cause: redirect.failure,
									}),
								);
							}
							const handoff = captureHandoff(ctx);
							if (
								!checkNavigableOrigin(
									redirect.success,
									observed.success.href,
								)
							) {
								const loaded = requestDocumentLoad(ctx, {
									load: {
										kind: "replace",
										href: redirect.success.href,
									},
								});
								if (!checkStillActive()) {
									return;
								}
								if (!handoff()) {
									// A local edit can supersede the handoff without
									// taking over this independent refresh.
									cancelRevalidation();
									return;
								}
								if (Result.isFailure(loaded)) {
									applyFreshness(
										ctx,
										{
											kind: "finish-refresh",
											owner: run.owner,
											outcome: "failed",
										},
										Exit.fail(
											new RevalidationError({
												reason: "page",
												cause: loaded.failure.cause,
											}),
										),
									);
								} else {
									retireDocumentReads(ctx);
								}
								return;
							}
							applyFreshness(
								ctx,
								{
									kind: "finish-refresh",
									owner: run.owner,
									outcome: "redirect",
								},
								Exit.succeed({ kind: "cancelled" }),
							);
							if (!handoff()) {
								return;
							}
							void ctx.startRedirectNav({
								href: redirect.success.href,
								skipWorkIndicator: run.skipWorkIndicator,
								read: "shared",
							});
							return;
						}
						case "prepared": {
							const decision = yield* Effect.raceFirst(
								publishRefresh({ outcome, target, attempt }),
								retarget,
							);
							if (decision.kind === "committed") {
								closeScope(run.scope);
								const committedFrame = decision.frame;
								retainCommittedFrameOutputs(ctx, {
									frame: committedFrame,
									generation: run.generation,
								});
								ctx.immediatePacks.registerServerPacks(
									ctx,
									outcome,
								);
								return;
							}
							if (!checkStillActive()) {
								closeScope(run.scope);
								return;
							}
							if (
								decision.kind !== "retarget" &&
								attempt === run.locationChanged
							) {
								if (decision.kind === "failure") {
									return yield* Effect.fail(
										new RevalidationError({
											reason: "page",
											cause: decision.cause,
										}),
									);
								}
								if (decision.kind === "cancelled") {
									cancelRevalidation();
									return;
								}
							}
							observed = runHostEffect(() =>
								ctx.host.readHistoryEntry(),
							);
							if (!checkStillActive()) {
								return;
							}
							if (Result.isFailure(observed)) {
								return yield* Effect.fail(
									new RevalidationError({
										reason: "page",
										cause: observed.failure,
									}),
								);
							}
							if (
								decision.kind === "superseded" &&
								attempt === run.locationChanged &&
								decideRefreshLocation({
									expected: target,
									observed: observed.success,
								}) === "continue"
							) {
								cancelRevalidation();
								return;
							}
						}
					}
				}
				signal = run.locationChanged;
				switch (
					decideRefreshLocation({
						expected: target,
						observed: observed.success,
					})
				) {
					case "read":
						applyFreshness(ctx, {
							kind: "finish-refresh",
							owner: run.owner,
							outcome: "destination-changed",
						});
						return;
					case "assemble":
						location = observed.success;
						active = active.forFullPage({
							url: new URL(location.href),
							historyState: location.userState,
						});
						break;
					case "continue":
						break;
				}
			}
		});
	}
	const changed = run.locationChanged;
	const initial = runHostEffect(() => ctx.host.readHistoryEntry());
	if (!checkStillActive()) {
		return Effect.void;
	}
	if (Result.isFailure(initial)) {
		return Effect.fail(
			new RevalidationError({ reason: "page", cause: initial.failure }),
		);
	}
	const url = new URL(initial.success.href);

	return Effect.acquireUseRelease(
		Effect.sync(() => {
			return startPreparation(ctx, {
				owner: run.scope,
				url,
				plan: installClientEvent(ctx, {
					kind: "prepare",
					intent: { kind: "refresh" },
				}),
				historyState: initial.success.userState,
			});
		}),
		(preparation) => useRead(preparation, initial.success),
		(preparation) => {
			return Effect.sync(() => {
				closeScope(preparation.scope);
			});
		},
	);
}

/**
 * Checks the window-focus option before boot attaches it: its stale time must
 * be a finite number of milliseconds that is zero or more.
 */
export function checkRevalidationOptions(
	ctx: ClientCtx,
): Result.Result<void, Error> {
	const options = ctx.options.revalidateOnWindowFocus;
	if (options === undefined) {
		return Result.succeed(undefined);
	}
	const staleMillis = options.focusRevalidateStaleMillis;
	if (Number.isFinite(staleMillis) && staleMillis >= 0) {
		return Result.succeed(undefined);
	}
	return Result.fail(
		new Error(
			`revalidateOnWindowFocus.focusRevalidateStaleMillis must be a finite number of milliseconds that is zero or more, not ${String(staleMillis)}.`,
		),
	);
}

/** A server answer has one preparation time, even when client work was reused.
 * A local transition has no new answer. Its oldest reused output can already
 * be due for revalidation. Ignore outputs hidden by a view failure.
 */
function readFocusPreparationTimeMillis(
	frame: CommittedFrame,
): RouteTimeMillis {
	const serverPreparedAtMillis = frame.cacheWrite.firstPreparedAtMillis;
	if (serverPreparedAtMillis !== undefined) {
		return serverPreparedAtMillis;
	}
	let oldestMillis = frame.preparedAtMillis;
	for (const [index, preparedAtMillis] of frame.reusedLayerPreparedAtMillis ??
		[]) {
		const entry = frame.entries[index];
		if (
			entry !== undefined &&
			(entry.hasClientLoader || frame.records[index]?.hasServerLoader)
		) {
			oldestMillis = earliestPreparationTimeMillis({
				mounted: oldestMillis,
				reused: preparedAtMillis,
			});
		}
	}
	return oldestMillis;
}

/** Handles a host focus or visibility revalidation signal when the current page is stale. */
export function handleFocusRevalidation(ctx: ClientCtx): void {
	const options = ctx.options.revalidateOnWindowFocus;
	if (options === undefined) {
		return;
	}
	const staleMillis = options.focusRevalidateStaleMillis;
	const skipWorkIndicator = options.skipWorkIndicator === true;
	const coreState = getCoreState(ctx);
	const frame = coreState.frame;
	if (
		frame === undefined ||
		coreState.lifecycle !== "ready" ||
		!checkNavIdle(ctx) ||
		getFreshnessAttempt(ctx.decisions.freshness).phase === "running" ||
		getFreshnessAttempt(ctx.decisions.freshness).phase ===
			"awaiting-queries" ||
		coreState.apiEndpointCalls.some((call) => call.kind === "mutation")
	) {
		return;
	}
	if (staleMillis > 0) {
		const preparedAtMillis = readFocusPreparationTimeMillis(frame);
		if (preparedAtMillis === "unavailable") {
			return;
		}
		const previous = ctx.decisions;
		const nowMillis = readRouteTimeMillis(ctx);
		if (
			nowMillis === "unavailable" ||
			nowMillis - preparedAtMillis < staleMillis ||
			// A clock callback can start a newer read or navigation.
			ctx.decisions !== previous ||
			getCoreState(ctx) !== coreState
		) {
			return;
		}
	}
	registerRevalidationDemand(ctx, {
		immediate: false,
		skipWorkIndicator,
		waiter: undefined,
	});
}
