import type * as Scope from "effect/Scope";
import type { NavEvent, NavRead } from "./candidate-slot.ts";
import { transitionNav } from "./candidate-slot.ts";
import type { Lifecycle } from "./core-state.ts";
import type {
	AttemptExecutor,
	ClientCtx,
	FreshnessFacts,
	NavMachine,
	RefreshRun,
} from "./ctx.ts";
import {
	checkStartableAttempt,
	startAttempt,
	getFreshnessAttempt,
	transferAttemptToNavigation,
	getRefreshOwner,
	getRefreshRun,
	captureFreshnessChange,
	registerDemand,
	abandonAttempt,
	decideFreshness,
	INITIAL_FRESHNESS,
} from "./freshness.ts";
import type { FreshnessEvent, FreshnessChange } from "./freshness.ts";
import type { HostUnsettledTraversal } from "./host.ts";
import type { LiveState, LiveEvent, LiveDecision } from "./live-decisions.ts";
import { decideLiveEvent } from "./live-decisions.ts";
import { departNavigation } from "./navigation-history.ts";
import {
	decideIntent,
	INITIAL_NAVIGATION_INTENT,
} from "./navigation-intent.ts";
import type {
	IntentDecision,
	IntentEvent,
	NavigationIntent,
} from "./navigation-intent.ts";
import type {
	AttemptEvent,
	ReconciliationTask,
	Reconciliation,
	PageIntent,
	PagePreparation,
	PageResponse,
} from "./page-preparation.ts";
import {
	advanceReconciliation,
	decidePagePreparation,
	decidePageResponse,
} from "./page-preparation.ts";
import {
	decidePresentation,
	hostCommitInProgress,
	INITIAL_PRESENTATION,
} from "./presentation.ts";
import type {
	FrameSource,
	Presentation,
	PresentationDecision,
	PresentationEvent,
} from "./presentation.ts";
import type {
	QueryDecisions,
	QueryEvent,
	QueryDecision,
} from "./query-decisions.ts";
import {
	decideQueryEvent,
	INITIAL_QUERY_DECISIONS,
} from "./query-decisions.ts";
import type { ClientGeneration } from "./resources.ts";
import type {
	RouteDecisions,
	RouteEvent,
	RouteRetirement,
	RouteDecision,
} from "./route-decisions.ts";
import {
	decideRouteEvent,
	recordWrite,
	transitionWrite,
	INITIAL_ROUTE_DECISIONS,
} from "./route-decisions.ts";

/** The pure transitions decide which work can start, publish, or satisfy a
 * refresh. Controllers bind scopes, data, and callbacks to those owners.
 * After a callback, check ownership again before any further host effect. */
export type ClientDecisions = {
	readonly navigation: NavMachine;
	readonly navigationIntent: NavigationIntent;
	readonly freshness: FreshnessFacts;
	readonly queries: QueryDecisions;
	readonly live: LiveState;
	readonly routes: RouteDecisions;
	readonly lifecycle: Lifecycle;
	readonly generation: ClientGeneration;
	readonly deferredMutationRefresh: symbol | undefined;
	/** Old HTTP responses can arrive even after the client releases a read. */
	readonly httpCachePolicy: "allow-fresh" | "revalidate";
	readonly firstReusableSequence: number;
	readonly earlierProofs: ReadonlyMap<string, number>;
	readonly retiredMountedRead: number | undefined;
	readonly reconciliation: Reconciliation | undefined;
	readonly sequence: number;
	readonly presentation: Presentation;
};

export function initialClientDecisions(
	generation: ClientGeneration,
): ClientDecisions {
	return {
		navigation: { kind: "idle" },
		navigationIntent: INITIAL_NAVIGATION_INTENT,
		freshness: INITIAL_FRESHNESS,
		queries: INITIAL_QUERY_DECISIONS,
		live: { kind: "idle" },
		routes: INITIAL_ROUTE_DECISIONS,
		lifecycle: "pre-boot",
		generation,
		deferredMutationRefresh: undefined,
		httpCachePolicy: "allow-fresh",
		firstReusableSequence: 0,
		earlierProofs: new Map(),
		retiredMountedRead: undefined,
		reconciliation: undefined,
		sequence: 0,
		presentation: INITIAL_PRESENTATION,
	};
}

/** Only a replacement read for this mounted page can supply its missing
 * values. A navigation or a wait for unrelated queries cannot do so. */
export function invalidatedLayerLoad(
	state: ClientDecisions,
	readSequence: number,
): "unaffected" | "pending" | "idle" {
	if (
		state.lifecycle !== "ready" ||
		state.retiredMountedRead !== readSequence
	) {
		return "unaffected";
	}
	const attempt = getFreshnessAttempt(state.freshness);
	if (
		state.navigation.kind === "idle" &&
		(attempt.phase === "debouncing" ||
			checkStartableAttempt(state.freshness) ||
			(attempt.phase === "running" &&
				attempt.executor.kind === "revalidation"))
	) {
		return "pending";
	}
	return "idle";
}

function httpCachePolicy(
	state: ClientDecisions,
	routes?: RouteDecision,
	queries?: QueryDecision,
) {
	return routes?.kind === "retire" ||
		(queries?.kind === "retire" && queries.revalidate)
		? "revalidate"
		: state.httpCachePolicy;
}

function firstProofSequence(state: ClientDecisions, token: string) {
	return state.earlierProofs.get(token) ?? state.firstReusableSequence;
}

export function canReuseProof(
	state: ClientDecisions,
	readSequence: number,
	token: string,
): boolean {
	return readSequence >= firstProofSequence(state, token);
}

/** Only a token that survived every intervening invalidation can validate
 * an older result. Keep at most the latest submission's confirmed tokens. */
function retireRecords(
	state: ClientDecisions,
	unaffected?: ReadonlySet<string>,
): ClientDecisions {
	const earlierProofs = new Map<string, number>();
	for (const token of unaffected ?? []) {
		earlierProofs.set(token, firstProofSequence(state, token));
	}
	return {
		...state,
		firstReusableSequence: state.sequence + 1,
		earlierProofs,
	};
}

type Retirements = {
	readonly navigation?: Extract<NavEvent, { kind: "invalidate" }> | undefined;
	readonly mounted?:
		| {
				readonly readSequence: number | undefined;
				readonly skipRevalidate: boolean;
		  }
		| undefined;
	readonly queries?: QueryEvent | undefined;
	readonly routes?: RouteRetirement | undefined;
};
export type Retired = {
	readonly reconciliation: Reconciliation | undefined;
	readonly navigation: Extract<NavRead, { kind: "invalidated" }> | undefined;
	readonly freshness: FreshnessChange | undefined;
	readonly queries: QueryDecision | undefined;
	readonly routes: RouteDecision | undefined;
};

export type ClientEvent =
	| { readonly kind: "live"; readonly event: LiveEvent }
	| { readonly kind: "prepare"; readonly intent: PageIntent }
	| { readonly kind: "page-response"; readonly response: PageResponse }
	| (Retirements & {
			readonly kind: "refresh";
			readonly unaffected?: ReadonlySet<string> | undefined;
			readonly afterSequence: number | undefined;
			readonly request: Omit<
				Parameters<typeof registerDemand>[1],
				"sequence"
			>;
	  })
	| { readonly kind: "navigation"; readonly event: NavEvent }
	| { readonly kind: "full-refresh-complete"; readonly deferred: symbol }
	| IntentEvent
	| {
			readonly kind: "start-attempt";
			readonly returningHistory: boolean;
			readonly executor:
				| { readonly kind: "navigation" }
				| Omit<RefreshRun, "generation" | "skipWorkIndicator">;
	  }
	| { readonly kind: "freshness"; readonly event: FreshnessEvent }
	| { readonly kind: "queries"; readonly event: QueryEvent }
	| { readonly kind: "routes"; readonly event: RouteEvent }
	| (Retirements & {
			readonly kind: "invalidate";
			readonly generation: ClientGeneration | "keep";
			readonly records?:
				| "retire"
				| { readonly deferred: symbol }
				| undefined;
	  })
	| { readonly kind: "boot" }
	| ((
			| {
					readonly kind: "depart";
					readonly movement?: HostUnsettledTraversal | undefined;
			  }
			| Extract<NavMachine, { kind: "unrestored" }>
	  ) & {
			readonly readSequence: number | undefined;
	  })
	| (Retirements & {
			readonly kind: "dispose";
			readonly reason: "disposed" | "session-ended";
	  })
	| ({
			readonly kind: "reconciliation";
			readonly owner: symbol;
	  } & (
			| { readonly action: "release" }
			| { readonly action: "fail"; readonly readSequence: number }
			| {
					readonly action: "claim";
					readonly scope: Reconciliation["scope"];
					readonly releaseHiddenWork: Reconciliation["releaseHiddenWork"];
					readonly readSequence: number;
					readonly tasks: ReadonlyArray<ReconciliationTask>;
			  }
			| {
					readonly action: "advance";
					readonly task: ReconciliationTask;
					readonly event: AttemptEvent;
			  }
	  ))
	| {
			readonly kind: "publish";
			readonly writer: symbol;
			readonly event: Extract<PresentationEvent, { kind: "publish" }>;
			readonly routes: RouteRetirement | undefined;
			readonly readSequence: number;
			readonly failed: boolean;
	  }
	| { readonly kind: "sequence" }
	| {
			readonly kind: "presentation";
			readonly event: Exclude<PresentationEvent, { kind: "publish" }>;
	  };

export type FramePublication = Extract<
	PresentationDecision,
	{ kind: "published" }
> & {
	readonly source: FrameSource;
	readonly routes: RouteDecision | undefined;
	readonly freshness: FreshnessChange | undefined;
	readonly departingReconciliation: Reconciliation | undefined;
	readonly retargetRefresh: RefreshRun | undefined;
};

/** The visible frame can outlive its retired read and several retries.
 * Only the exact running server attempt can apply an answer to it. */
function ownsServerAttempt(
	state: ClientDecisions,
	attemptScope: Scope.Closeable,
): boolean {
	const attempt = state.reconciliation?.tasks.get("server");
	return attempt?.kind === "running" && attempt.scope === attemptScope;
}

function canPublish(state: ClientDecisions, source: FrameSource) {
	if (source.kind === "boot") {
		return state.lifecycle === "booting";
	}
	if (state.lifecycle !== "ready") {
		return false;
	}
	switch (source.kind) {
		case "refresh":
			return getRefreshOwner(state.freshness) === source.owner;
		case "reconciliation":
			return (
				ownsServerAttempt(state, source.attemptScope) &&
				state.presentation.visible === source.revision
			);
		case "navigation":
			return (
				state.navigation.kind === "running" &&
				state.navigation.candidate.owner === source.owner &&
				state.navigation.read.kind !== "invalidated"
			);
		case "current":
			return (
				state.presentation.visible === source.revision &&
				(source.update.kind !== "server" ||
					ownsServerAttempt(state, source.update.attemptScope)) &&
				(source.update.kind !== "layer" ||
					state.reconciliation?.owner === source.update.owner)
			);
		case "local":
		case "immediate":
			return (
				state.navigation.kind === "direct" &&
				state.navigation.owner ===
					state.presentation.reservation?.owner &&
				state.presentation.reservation.source === source &&
				state.presentation.visible === source.revision
			);
	}
}

type Decisions = {
	readonly prepare: PagePreparation;
	readonly "page-response": ReturnType<typeof decidePageResponse> & {
		readonly retirement?: RouteDecision | undefined;
	};
	readonly publish: FramePublication | undefined;
	readonly refresh: Retired | undefined;
	readonly boot: boolean;
	readonly "full-refresh-complete": boolean;
	readonly intent: IntentDecision;
	readonly "start-attempt": "idle" | AttemptExecutor;
	readonly dispose: Retired | undefined;
	readonly depart: Retired | undefined;
	readonly unrestored: Retired | undefined;
	readonly invalidate: Retired;
	readonly navigation: NavMachine;
	readonly freshness: FreshnessChange & { readonly syncLayers: boolean };
	readonly queries: QueryDecision;
	readonly live: LiveDecision;
	readonly routes: RouteDecision;
	readonly reconciliation: boolean;
	readonly sequence: number;
	readonly presentation: PresentationDecision;
};

type Transition<Decision> = {
	readonly state: ClientDecisions;
	readonly decision: Decision;
};

export function canStartAttempt(state: ClientDecisions): boolean {
	return (
		state.lifecycle === "ready" &&
		!hostCommitInProgress(state.presentation) &&
		state.navigationIntent.kind !== "deferred" &&
		(state.navigation.kind === "idle" ||
			(state.navigation.kind === "running" &&
				state.navigation.read.kind !== "invalidated")) &&
		checkStartableAttempt(state.freshness)
	);
}

export function decideClientEvent<const Event extends ClientEvent>(
	state: ClientDecisions,
	event: Event,
): Transition<Decisions[Event["kind"]]>;
export function decideClientEvent(
	state: ClientDecisions,
	event: ClientEvent,
): Transition<Decisions[keyof Decisions]> {
	switch (event.kind) {
		case "prepare":
			return {
				state,
				decision: decidePagePreparation(event.intent, state.generation),
			};
		case "page-response": {
			if (state.lifecycle === "disposed") {
				return { state, decision: { kind: "obsolete" } };
			}
			const response = decidePageResponse(
				event.response,
				state.generation,
				state.routes.writes.get(event.response.owner)?.state,
			);
			const restriction = event.response.restriction;
			if (response.kind === "obsolete") {
				return { state, decision: response };
			}
			const received = recordWrite(
				state.routes,
				event.response.owner,
				response.write,
			);
			if (restriction === undefined) {
				return {
					state: { ...state, routes: received },
					decision: response,
				};
			}
			const routes = decideRouteEvent(
				{ ...state, routes: received },
				restriction,
			);
			return {
				state: {
					...state,
					routes: routes.state,
					httpCachePolicy: httpCachePolicy(state, routes.decision),
				},
				decision: { ...response, retirement: routes.decision },
			};
		}
		case "refresh": {
			if (state.lifecycle !== "ready") {
				return { state, decision: undefined };
			}
			const retired = decideClientEvent(state, {
				...event,
				kind: "invalidate",
				generation: "keep",
			});
			const sequence =
				event.afterSequence === undefined
					? state.sequence + 1
					: state.sequence;
			const registration = registerDemand(retired.state.freshness, {
				...event.request,
				sequence: event.afterSequence ?? sequence,
			});
			// A refresh cannot adopt an uncommitted history entry. Only a
			// navigation can reconcile the host with the mounted page.
			const freshness =
				state.navigation.kind === "handoff" ||
				state.navigation.kind === "unrestored"
					? captureFreshnessChange(
							registration.facts,
							decideFreshness(registration.facts, {
								kind: "retire",
							}),
						)
					: captureFreshnessChange(state.freshness, {
							facts: registration.facts,
							completions:
								retired.decision.freshness?.completions ?? [],
						});
			const next = {
				...retired.state,
				sequence,
				freshness: freshness.facts,
			};
			return {
				state:
					event.afterSequence === undefined
						? retireRecords(next, event.unaffected)
						: next,
				decision: { ...retired.decision, freshness },
			};
		}
		case "full-refresh-complete":
			return state.lifecycle === "ready" &&
				event.deferred === state.deferredMutationRefresh
				? {
						state: { ...state, deferredMutationRefresh: undefined },
						decision: true,
					}
				: { state, decision: false };
		case "intent":
			return decideIntent(state, event);
		case "start-attempt": {
			if (
				event.returningHistory ||
				!canStartAttempt(state) ||
				state.freshness.state.kind !== "outstanding" ||
				(state.navigation.kind === "running") !==
					(event.executor.kind === "navigation")
			) {
				return { state, decision: "idle" };
			}
			const executor: AttemptExecutor =
				event.executor.kind === "navigation"
					? event.executor
					: {
							...event.executor,
							generation: state.generation,
							skipWorkIndicator:
								state.freshness.state.demand.skipWorkIndicator,
						};
			const freshness = startAttempt(state.freshness, executor);
			return {
				state: { ...state, freshness },
				decision: executor,
			};
		}
		case "navigation": {
			if (state.lifecycle !== "ready") {
				return { state, decision: state.navigation };
			}
			const navigation = transitionNav(state.navigation, event.event);
			if (navigation === state.navigation) {
				return { state, decision: navigation };
			}
			const attempt = getFreshnessAttempt(state.freshness);
			const activate = event.event.kind === "activate";
			const direct = event.event.kind === "direct";
			const abandon =
				(event.event.kind === "vacate" ||
					(event.event.kind === "restored" &&
						navigation.kind === "idle") ||
					event.event.kind === "stop" ||
					event.event.kind === "departing" ||
					direct) &&
				attempt.phase === "running" &&
				attempt.executor.kind === "navigation";
			const reserve =
				event.event.kind === "direct"
					? decidePresentation(state.presentation, {
							kind: "reserve",
							owner: event.event.owner,
							source: event.event.source,
						})
					: undefined;
			if (reserve !== undefined && reserve.decision.kind !== "reserved") {
				return { state, decision: state.navigation };
			}
			return {
				state: {
					...state,
					navigation,
					presentation:
						reserve?.state ??
						(activate || event.event.kind === "departing"
							? decidePresentation(state.presentation, {
									kind: "invalidate",
								}).state
							: state.presentation),
					freshness: activate
						? transferAttemptToNavigation(state.freshness)
						: abandon
							? abandonAttempt(state.freshness).facts
							: state.freshness,
				},
				decision: navigation,
			};
		}
		case "freshness": {
			const decision =
				state.lifecycle !== "ready"
					? {
							facts: state.freshness,
							completions: [],
						}
					: decideFreshness(state.freshness, event.event);
			const next = { ...state, freshness: decision.facts };
			const read = next.retiredMountedRead;
			// Settle the old layer before notifying refresh waiters. A listener
			// can start a navigation that supersedes a server redirect.
			const syncLayers =
				read !== undefined &&
				!hostCommitInProgress(next.presentation) &&
				invalidatedLayerLoad(state, read) !==
					invalidatedLayerLoad(next, read);
			return {
				state: next,
				decision: {
					...captureFreshnessChange(state.freshness, decision),
					syncLayers,
				},
			};
		}
		case "live": {
			if (state.lifecycle !== "ready") {
				return { state, decision: "ignore" };
			}
			const next = decideLiveEvent(state.live, event.event);
			return {
				state:
					next.state === state.live
						? state
						: { ...state, live: next.state },
				decision: next.decision,
			};
		}
		case "queries": {
			if (
				state.lifecycle === "disposed" &&
				event.event.kind !== "invalidate" &&
				event.event.kind !== "evict"
			) {
				return { state, decision: { kind: "ignored" } };
			}
			const result = decideQueryEvent(state.queries, event.event);
			return {
				state: {
					...state,
					queries: result.state,
					httpCachePolicy: httpCachePolicy(
						state,
						undefined,
						result.decision,
					),
				},
				decision: result.decision,
			};
		}
		case "routes": {
			if (
				state.lifecycle === "disposed" &&
				event.event.kind !== "retire"
			) {
				return {
					state,
					decision: {
						kind: "change",
						release:
							event.event.kind === "put"
								? [event.event.entry]
								: [],
					},
				};
			}
			const result = decideRouteEvent(state, event.event);
			return {
				state: {
					...state,
					routes: result.state,
					httpCachePolicy: httpCachePolicy(state, result.decision),
				},
				decision: result.decision,
			};
		}
		case "boot":
			return state.lifecycle === "pre-boot"
				? { state: { ...state, lifecycle: "booting" }, decision: true }
				: { state, decision: false };
		case "unrestored":
		case "depart": {
			if (state.lifecycle !== "ready") {
				return { state, decision: undefined };
			}
			const freshness = decideFreshness(state.freshness, {
				kind: "retire",
			});
			const queries =
				state.freshness.state.kind === "outstanding" &&
				(state.freshness.state.demand.queryReads === "failed" ||
					state.freshness.state.demand.queryReads.size > 0)
					? decideQueryEvent(state.queries, {
							kind: "invalidate",
							selection: "pending",
						})
					: undefined;
			return {
				state: {
					...state,
					navigation:
						event.kind === "unrestored"
							? { kind: "unrestored", traversal: event.traversal }
							: departNavigation(
									state.navigation,
									event.movement,
								),
					// A fresh identity also revokes requests that are still cloning user state.
					navigationIntent:
						event.kind === "unrestored"
							? state.navigationIntent
							: { kind: "idle" },
					freshness: freshness.facts,
					reconciliation: undefined,
					retiredMountedRead: event.readSequence,
					queries: queries?.state ?? state.queries,
					httpCachePolicy: httpCachePolicy(
						state,
						undefined,
						queries?.decision,
					),
					presentation: decidePresentation(state.presentation, {
						kind: "invalidate",
					}).state,
				},
				decision: {
					freshness: captureFreshnessChange(
						state.freshness,
						freshness,
					),
					reconciliation: state.reconciliation,
					queries: queries?.decision,
					navigation: undefined,
					routes: undefined,
				},
			};
		}
		case "dispose":
		case "invalidate": {
			if (state.lifecycle === "disposed") {
				return {
					state,
					decision:
						event.kind === "dispose"
							? undefined
							: {
									navigation: undefined,
									freshness: undefined,
									reconciliation: undefined,
									queries: undefined,
									routes: undefined,
								},
				};
			}
			// No query may outlive its generation, including reads that are
			// still preparing a request and have no transport to interrupt.
			const queries =
				event.kind === "invalidate" && event.generation !== "keep"
					? decideQueryEvent(state.queries, {
							kind: "invalidate",
							selection: undefined,
						})
					: event.queries === undefined
						? undefined
						: decideQueryEvent(state.queries, event.queries);
			const routes =
				event.kind === "dispose" || event.generation !== "keep"
					? decideRouteEvent(state, {
							kind: "retire",
							selection: undefined,
						})
					: event.routes === undefined
						? undefined
						: decideRouteEvent(state, event.routes);
			const navigation =
				event.kind === "dispose"
					? ({ kind: "idle" } as const)
					: event.navigation === undefined
						? state.navigation
						: transitionNav(state.navigation, event.navigation);
			const retireMounted =
				event.kind === "dispose" || event.mounted !== undefined;
			const attempt = getFreshnessAttempt(state.freshness);
			const ownsPage =
				state.navigation.kind !== "running" ||
				attempt.phase === "awaiting-queries" ||
				attempt.phase === "failed" ||
				(navigation.kind === "running" &&
					navigation.read.kind === "invalidated" &&
					navigation.read.action === "cancel");
			const freshness =
				event.kind === "dispose"
					? decideFreshness(state.freshness, { kind: "retire" })
					: event.mounted !== undefined && ownsPage
						? decideFreshness(state.freshness, {
								kind: event.mounted.skipRevalidate
									? "retire"
									: "abandon",
							})
						: undefined;
			const affected =
				navigation !== state.navigation &&
				navigation.kind === "running" &&
				navigation.read.kind === "invalidated"
					? navigation.read
					: undefined;
			const source = state.presentation.reservation?.source;
			// A resident pack can commit synchronously without allocating a
			// navigation candidate. It still owns a distinct destination read.
			const selection =
				event.routes?.kind === "retire"
					? event.routes.selection
					: undefined;
			const retireImmediate =
				source?.kind === "immediate" &&
				event.routes?.kind === "retire" &&
				(selection === undefined ||
					selection.destinations.has(source.destination) ||
					source.patterns.some((pattern) =>
						selection.patterns.has(pattern),
					));
			const invalidatedPresentation =
				(source?.kind === "navigation"
					? affected !== undefined
					: retireMounted || retireImmediate) ||
				(event.kind === "invalidate" && event.generation !== "keep")
					? decidePresentation(state.presentation, {
							kind: "invalidate",
						})
					: undefined;
			const next = {
				...(event.kind === "dispose" ||
				event.generation !== "keep" ||
				event.records !== undefined
					? retireRecords(state)
					: state),
				deferredMutationRefresh:
					event.kind === "dispose"
						? undefined
						: typeof event.records === "object"
							? event.records.deferred
							: state.deferredMutationRefresh,
				httpCachePolicy: httpCachePolicy(
					state,
					routes?.decision,
					queries?.decision,
				),
				live:
					event.kind === "dispose" || event.generation !== "keep"
						? ({ kind: "idle" } as const)
						: state.live,
				navigation,
				freshness: freshness?.facts ?? state.freshness,
				retiredMountedRead:
					event.mounted?.readSequence ?? state.retiredMountedRead,
				reconciliation: retireMounted
					? undefined
					: state.reconciliation,
				presentation:
					invalidatedPresentation?.state ?? state.presentation,
				queries: queries?.state ?? state.queries,
				routes: routes?.state ?? state.routes,
			};
			return {
				state:
					event.kind === "dispose"
						? {
								...next,
								lifecycle: "disposed",
								queries: INITIAL_QUERY_DECISIONS,
								routes: INITIAL_ROUTE_DECISIONS,
								navigationIntent: { kind: "idle" },
								presentation: {
									...state.presentation,
									documentOwnership:
										event.reason === "session-ended"
											? { kind: "session-ended" }
											: { kind: "mounted" },
									pending: new Map(),
									reservation: undefined,
									scroll: "absent",
								},
							}
						: event.generation !== "keep"
							? {
									...next,
									generation: event.generation,
								}
							: next,
				decision: {
					queries: queries?.decision,
					routes: routes?.decision,
					navigation:
						source?.kind === "navigation" &&
						invalidatedPresentation?.decision.kind ===
							"defer-retirement"
							? undefined
							: affected,
					reconciliation: retireMounted
						? state.reconciliation
						: undefined,
					freshness:
						freshness === undefined
							? undefined
							: captureFreshnessChange(
									state.freshness,
									freshness,
								),
				},
			};
		}
		case "reconciliation": {
			const active = state.reconciliation;
			if (event.action === "claim") {
				if (
					state.lifecycle !== "ready" ||
					active !== undefined ||
					state.retiredMountedRead === event.readSequence
				) {
					return { state, decision: false };
				}
				const tasks = new Map(
					event.tasks.map(
						(task) => [task, { kind: "scheduled" }] as const,
					),
				);
				return {
					state: {
						...state,
						reconciliation: {
							owner: event.owner,
							scope: event.scope,
							releaseHiddenWork: event.releaseHiddenWork,
							tasks,
						},
					},
					decision: true,
				};
			}
			if (active?.owner !== event.owner) {
				return { state, decision: false };
			}
			if (event.action === "advance") {
				const reconciliation = advanceReconciliation(
					active,
					event.task,
					event.event,
				);
				return reconciliation === active
					? { state, decision: false }
					: { state: { ...state, reconciliation }, decision: true };
			}
			return {
				state: {
					...state,
					reconciliation: undefined,
					retiredMountedRead:
						event.action === "fail"
							? event.readSequence
							: state.retiredMountedRead,
				},
				decision: true,
			};
		}
		case "sequence": {
			const sequence =
				state.lifecycle === "disposed"
					? state.sequence
					: state.sequence + 1;
			return { state: { ...state, sequence }, decision: sequence };
		}
		case "publish": {
			const source = state.presentation.reservation?.source;
			const presentation = decidePresentation(
				state.presentation,
				event.event,
			);
			if (
				source === undefined ||
				!canPublish(state, source) ||
				presentation.decision.kind !== "published"
			) {
				return { state, decision: undefined };
			}
			const routes =
				event.routes === undefined
					? undefined
					: decideRouteEvent(state, event.routes);
			const satisfy =
				source.kind === "refresh" ||
				(source.kind === "navigation" && !source.immediate);
			const freshness =
				source.kind === "immediate" ||
				(source.kind === "navigation" && source.immediate)
					? abandonAttempt(state.freshness)
					: satisfy &&
						  (!event.failed ||
								getFreshnessAttempt(state.freshness).phase ===
									"running")
						? decideFreshness(
								state.freshness,
								event.failed
									? { kind: "fail" }
									: {
											kind: "satisfy",
											sequence: event.readSequence,
										},
							)
						: undefined;
			const preserveReconciliation =
				source.kind === "current" || source.kind === "local";
			let reconciliation = preserveReconciliation
				? state.reconciliation
				: undefined;
			if (source.kind === "current" && source.update.kind === "layer") {
				if (reconciliation === undefined) {
					return { state, decision: undefined };
				}
				const next = advanceReconciliation(
					reconciliation,
					source.update.task,
					source.update.event,
				);
				if (next === reconciliation) {
					return { state, decision: undefined };
				}
				reconciliation = next;
			}
			const departingReconciliation = preserveReconciliation
				? undefined
				: state.reconciliation;
			return {
				state: {
					...state,
					lifecycle: "ready",
					presentation: presentation.state,
					navigation:
						source.kind === "navigation" ||
						source.kind === "immediate" ||
						source.kind === "local"
							? { kind: "idle" }
							: state.navigation,
					reconciliation,
					freshness: freshness?.facts ?? state.freshness,
					routes: transitionWrite(routes?.state ?? state.routes, {
						kind: "mount",
						owner: event.writer,
					}),
					httpCachePolicy: httpCachePolicy(state, routes?.decision),
				},
				decision: {
					...presentation.decision,
					source,
					routes: routes?.decision,
					freshness:
						freshness === undefined
							? undefined
							: captureFreshnessChange(
									state.freshness,
									freshness,
								),
					departingReconciliation,
					retargetRefresh:
						source.kind === "local"
							? getRefreshRun(state.freshness)
							: undefined,
				},
			};
		}
		case "presentation": {
			if (
				state.lifecycle === "disposed" ||
				state.lifecycle === "pre-boot" ||
				(event.event.kind === "reserve" &&
					!canPublish(state, event.event.source))
			) {
				return { state, decision: { kind: "ignored" } };
			}
			// A query can fail or a reconciliation can lose authority inside
			// a host callback. Recheck before each irreversible host effect.
			const reservation = state.presentation.reservation;
			const interrupted =
				(event.event.kind === "write-history" ||
					event.event.kind === "history-written") &&
				reservation !== undefined &&
				reservation.owner === event.event.owner &&
				!canPublish(state, reservation.source);
			const presentation = interrupted
				? decidePresentation(state.presentation, { kind: "invalidate" })
						.state
				: state.presentation;
			const result = decidePresentation(presentation, event.event);
			return {
				state:
					result.state === state.presentation
						? state
						: {
								...state,
								presentation: result.state,
							},
				decision: result.decision,
			};
		}
	}
}

/** No effects run until the entire decision has been installed. */
export function installClientEvent<const Event extends ClientEvent>(
	ctx: ClientCtx,
	event: Event,
): Decisions[Event["kind"]] {
	const result = decideClientEvent(ctx.decisions, event);
	ctx.decisions = result.state;
	return result.decision;
}
