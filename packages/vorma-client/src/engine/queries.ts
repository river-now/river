import * as Cause from "effect/Cause";
import * as Context from "effect/Context";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Option from "effect/Option";
import * as AsyncResult from "effect/reactivity/AsyncResult";
import * as Atom from "effect/reactivity/Atom";
import * as Result from "effect/Result";
import {
	HTTP_PROTOCOL,
	QUERY_CACHE_FAILURE_SOURCE,
} from "../protocol/contract.ts";
import { applicationContextsAtom, writableRefreshEpochAtom } from "./atoms.ts";
import { buildCacheKey } from "./client-cache.ts";
import { readDirectQueryToken } from "./coherence.ts";
import type { ConfirmedInvalidation } from "./coherence.ts";
import { VormaInternalCtx } from "./coordinator.ts";
import type {
	ActiveQueryHandle,
	ClientCtx,
	RetiredQuery,
	RevalidationExit,
	CachedQueryAnswer,
} from "./ctx.ts";
import {
	captureEndpointCall,
	endpointPreparationError,
	endpointUsesSearchInput,
} from "./endpoint-transport.ts";
import type { BuiltRequest } from "./endpoints.ts";
import {
	buildEndpointRequest,
	callApiEndpointEffect,
	setCallState,
} from "./endpoints.ts";
import type {
	ClientUnavailableError,
	QueryEndpointError,
	EndpointTransportError,
} from "./errors.ts";
import {
	clientUnavailableError,
	InvalidEndpointInputError,
	RevalidationError,
} from "./errors.ts";
import { reportFailure } from "./events.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type {
	QueryApiEndpointCall,
	RawApiEndpointCall,
} from "./generated-types.ts";
import { prohibitsResponseReuse } from "./http-transport.ts";
import type {
	CapturedQueryIdentity,
	QueryDecision,
	QueryEvent,
	QuerySelection as RetirementSelection,
	QueryTransport,
} from "./query-decisions.ts";
import { canKeepQueryInput, canRetainQueryAnswer } from "./query-decisions.ts";
import { awaitFreshReads } from "./revalidation.ts";
import { getCoreState, notifyObserver } from "./state.ts";
import { installClientEvent } from "./transitions.ts";
import type { QueryAtomOptions, QueryEndpointSuccess } from "./types.ts";

/*
Reactive query atoms built on `effect/reactivity` (`Atom` + `AsyncResult`).
Queries share in-flight requests and cached answers within one client. Each
mounted query registers its own refresh and completion with that client.
*/

function validateStaleTimeMillis(
	staleTimeMillis: number | undefined,
): Result.Result<number, InvalidEndpointInputError> {
	if (staleTimeMillis === undefined) {
		return Result.succeed(0);
	}
	if (
		staleTimeMillis === Number.POSITIVE_INFINITY ||
		(Number.isFinite(staleTimeMillis) && staleTimeMillis >= 0)
	) {
		return Result.succeed(staleTimeMillis);
	}
	return Result.fail(
		new InvalidEndpointInputError({
			msg: `Query staleTimeMillis must be 0 or greater (or Infinity), got ${String(staleTimeMillis)}.`,
		}),
	);
}

type PreparedQuery = {
	readonly call: RawApiEndpointCall;
	readonly identity: CapturedQueryIdentity | undefined;
	readonly cacheKey: string | undefined;
	readonly builtRequest: Result.Result<BuiltRequest, string> | undefined;
};

type RequestCapture = Result.Result<PreparedQuery, EndpointTransportError>;

function prepareQuery(
	ctx: ClientCtx,
	source: RawApiEndpointCall,
	pattern: string,
): RequestCapture {
	return Result.try({
		try: () => buildQuery(ctx, captureEndpointCall(source, pattern)),
		catch: endpointPreparationError,
	});
}

function buildQuery(ctx: ClientCtx, call: RawApiEndpointCall): PreparedQuery {
	if (getCoreState(ctx).lifecycle !== "ready") {
		return {
			call,
			identity: undefined,
			cacheKey: undefined,
			builtRequest: undefined,
		};
	}
	const builtRequest = buildEndpointRequest(ctx, call);
	const policy = call.cachePolicy;
	const supersedeKey = call.supersedeKey;
	const skipWorkIndicator = call.skipWorkIndicator === true;
	if (Result.isFailure(builtRequest)) {
		// Repeated invalid input must not trigger a render loop.
		return {
			call,
			identity: {
				kind: "invalid",
				reason: builtRequest.failure,
				pattern: call.pattern,
				method: call.method,
			},
			cacheKey: undefined,
			builtRequest,
		};
	}
	const { request, href, bodyKey, multipart } = builtRequest.success;
	const headers: Record<string, string> = Object.create(null);
	for (const [name, value] of request.headers) {
		headers[name.toLowerCase()] = value;
	}
	if (multipart !== undefined) {
		delete headers[HTTP_PROTOCOL.requestHeaders.contentType];
	}
	const requestKey = buildCacheKey({
		apiVersion: call.apiVersion,
		pattern: call.pattern,
		method: request.method,
		href,
		bodyKey,
		options: { ...builtRequest.success.options, headers },
	});
	// An equivalent render may preserve its own running query. Sharing the
	// answer across queries additionally requires explicit reuse authority.
	const canShare =
		ctx.options.prepareRequestFn === undefined &&
		policy === HTTP_PROTOCOL.cachePolicy.publicReuse &&
		request.cache === HTTP_PROTOCOL.fetch.cache.default &&
		!request.headers.has(HTTP_PROTOCOL.responseHeaders.cacheControl) &&
		supersedeKey === undefined &&
		(endpointUsesSearchInput(request.method) || bodyKey !== undefined);
	return {
		call,
		identity:
			requestKey === undefined
				? undefined
				: {
						kind: "request",
						requestKey,
						policy,
						supersedeKey,
						skipWorkIndicator,
						fields:
							multipart === undefined
								? undefined
								: Array.from(
										FormData.prototype.entries.call(
											multipart,
										),
									),
					},
		cacheKey: canShare ? requestKey : undefined,
		builtRequest,
	};
}

/** The runtime can consult application services before a transport starts.
 * Give startup failures the same terminal path as any other query exit. */
function startQuery(
	ctx: ClientCtx,
	effect: ReturnType<typeof callApiEndpointEffect>,
	onExitFn: (exit: CachedQueryAnswer["exit"]) => void,
): () => void {
	const started = Result.try({
		try: () => {
			return ctx.runtime.runCallback(effect, {
				onExit: (exit) => onExitFn(exit as CachedQueryAnswer["exit"]),
			});
		},
		catch: endpointPreparationError,
	});
	if (Result.isFailure(started)) {
		onExitFn(Exit.fail(started.failure));
		return () => undefined;
	}
	return started.success;
}

function decide(ctx: ClientCtx, event: QueryEvent): QueryDecision {
	return installClientEvent(ctx, { kind: "queries", event });
}

export type RetiredQueries = {
	readonly scope: "all" | "selected";
	readonly queries: ReadonlyArray<RetiredQuery>;
};

export function prepareQueryRetirement(
	selection?: RetirementSelection,
): QueryEvent {
	return { kind: "invalidate", selection };
}

function takeRetirement(
	ctx: ClientCtx,
	decision: QueryDecision,
): RetiredQueries {
	if (decision.kind !== "retire") {
		throw new Error("Expected a query retirement.");
	}

	const queries: Array<RetiredQuery> = [];
	for (const owner of decision.reads) {
		const handle = ctx.decisions.queries.reads.get(owner)?.handle;
		if (handle !== undefined) {
			queries.push(handle.retirement(decision.sequence));
		}
	}
	for (const owner of decision.inputs) {
		const retireInput =
			ctx.decisions.queries.inputs.get(owner)?.handle.retire;
		if (retireInput !== undefined) {
			queries.push(retireInput(decision.sequence));
		}
	}
	ctx.syncLiveInvalidation();
	return { scope: decision.scope, queries };
}

export function evictQueryCache(
	ctx: ClientCtx,
	endpoints?: ReadonlySet<string>,
	planned?: QueryDecision,
): void {
	takeRetirement(
		ctx,
		planned ?? decide(ctx, { kind: "evict", selection: endpoints }),
	);
}

export function retireSelectedQueries(
	ctx: ClientCtx,
	selection?: ReadonlySet<string> | "pending",
	planned?: QueryDecision,
): RetiredQueries {
	return takeRetirement(
		ctx,
		planned ?? decide(ctx, prepareQueryRetirement(selection)),
	);
}

export function retireQueriesForRefresh(
	ctx: ClientCtx,
	selection: {
		readonly retiredQueries?: RetiredQueries;
		readonly invalidation?: ConfirmedInvalidation;
	},
	planned?: QueryDecision,
): RetiredQueries {
	if (
		selection.invalidation === undefined &&
		selection.retiredQueries !== undefined
	) {
		return selection.retiredQueries;
	}
	return takeRetirement(
		ctx,
		planned ?? decide(ctx, prepareQueryRetirement(selection.invalidation)),
	);
}

export function refreshActiveQueries(
	ctx: ClientCtx,
	retired: RetiredQueries,
): Array<Effect.Effect<RevalidationExit>> {
	if (getCoreState(ctx).lifecycle === "disposed") {
		return [];
	}
	const reads = retired.queries.map((query) => query.refresh());
	if (retired.scope === "all") {
		notifyObserver(ctx, () => {
			ctx.registry.update(writableRefreshEpochAtom, (epoch) => epoch + 1);
		});
	}
	return reads;
}

function exitToRevalidationOutcome(
	exit: Exit.Exit<
		QueryEndpointSuccess<RuntimeApp>,
		QueryEndpointError<RuntimeApp>
	>,
): RevalidationExit {
	if (Exit.isSuccess(exit)) {
		return Exit.succeed({ kind: "revalidated" });
	}
	const failure = Cause.findError(exit.cause);
	if (failure._tag === "Success") {
		const err = failure.success;
		if (
			err._tag === "DeclaredEndpointError" ||
			err._tag === "EndpointRejectedError" ||
			err._tag === "EndpointSupersededError" ||
			err._tag === "QueryRedirectedError" ||
			err._tag === "InvalidEndpointInputError"
		) {
			return Exit.succeed({ kind: "revalidated" });
		}
		return Exit.fail(
			new RevalidationError({ reason: "query", cause: err }),
		);
	}
	return Exit.succeed({ kind: "revalidated" });
}

function beginQueryInput(ctx: ClientCtx, pattern: string) {
	// Atom replaces subscribers in a batch. Each input owns the refreshes
	// that its replacement subscribers must finish, even after unmount.
	type Handoff =
		| { readonly kind: "idle" }
		| {
				readonly kind: "pending";
				readonly sequence: number;
				readonly completion: Deferred.Deferred<RevalidationExit>;
				readonly copies: Array<RetiredQuery>;
		  };
	let handoff: Handoff = { kind: "idle" };
	function retire(sequence: number): RetiredQuery {
		const completion =
			handoff.kind === "pending"
				? handoff.completion
				: Deferred.makeUnsafe<RevalidationExit>();
		const pending = {
			kind: "pending",
			sequence,
			completion,
			copies: handoff.kind === "pending" ? handoff.copies : [],
		} as const;
		const current = ctx.decisions.queries.inputs.get(owner);
		if (current?.kind === "retired" && current.sequence === sequence) {
			handoff = pending;
		} else if (handoff.kind === "idle") {
			Deferred.doneUnsafe(
				completion,
				Effect.succeed(Exit.succeed({ kind: "cancelled" })),
			);
		}
		return {
			finishRetirement: () => {
				if (handoff !== pending) {
					return;
				}
				handoff = { kind: "idle" };
				for (const copy of pending.copies) {
					copy.finishRetirement();
				}
				Deferred.doneUnsafe(
					completion,
					Effect.succeed(Exit.succeed({ kind: "cancelled" })),
				);
			},
			refresh: () => {
				// Atom can still mount another copy before the batch ends.
				if (handoff === pending) {
					queueMicrotask(() => {
						if (handoff !== pending) {
							return;
						}
						handoff = { kind: "idle" };
						Deferred.doneUnsafe(
							completion,
							awaitFreshReads(
								pending.copies.map((copy) => copy.refresh()),
							),
						);
					});
				}
				return Deferred.await(completion);
			},
		};
	}
	const comparison = decide(ctx, {
		kind: "compare",
		pattern,
		handle: { retire },
	});
	if (comparison.kind !== "compare") {
		return undefined;
	}
	const { owner } = comparison;
	return {
		owner,
		adopt: (handle: ActiveQueryHandle, sequence: number) => {
			if (handoff.kind !== "pending" || handoff.sequence !== sequence) {
				return false;
			}
			handoff.copies.push(handle.retirement(sequence));
			return true;
		},
		release: () => {
			decide(ctx, { kind: "release-input", owner });
		},
	};
}

type WatchedQuery = {
	redirectIntent?: QueryTransport["redirectIntent"];
	readonly pattern: string;
	readonly ctx: ClientCtx;
	readonly call: RawApiEndpointCall;
	input?: ReturnType<typeof beginQueryInput>;
	capture?: RequestCapture | undefined;
	identity?: CapturedQueryIdentity | undefined;
};

type QuerySelection = WatchedQuery | "idle" | "invalid" | "unavailable";

function readSessionContext(get: Atom.AtomContext): ClientCtx | undefined {
	const services = get(applicationContextsAtom);
	return Option.isSome(services)
		? Context.get(
				services.value as Context.Context<VormaInternalCtx>,
				VormaInternalCtx,
			)
		: undefined;
}

function readRedirectIntent(
	ctx: ClientCtx | undefined,
): QueryTransport["redirectIntent"] {
	if (ctx === undefined) {
		return "blocked";
	}
	const { navigation, navigationIntent } = ctx.decisions;
	return navigation.kind === "idle" && navigationIntent.kind !== "deferred"
		? navigationIntent
		: "blocked";
}

function watchQuery(
	source: RawApiEndpointCall | Atom.Atom<Option.Option<RawApiEndpointCall>>,
) {
	return Atom.readable((get): QuerySelection => {
		// Reading a dynamic input or a request getter can start a navigation.
		const ctx = readSessionContext(get);
		const redirectIntent = readRedirectIntent(ctx);
		const input = Atom.isAtom(source) ? get(source) : Option.some(source);
		if (Option.isNone(input)) {
			return "idle";
		}
		const call = input.value;
		const declaration = Result.try(() => {
			return call.kind === "query" ? call.pattern : undefined;
		});
		if (
			Result.isFailure(declaration) ||
			declaration.success === undefined
		) {
			return "invalid";
		}
		const pattern = declaration.success;
		if (ctx === undefined || getCoreState(ctx).lifecycle === "disposed") {
			return "unavailable";
		}
		const previous = Option.getOrUndefined(get.self<QuerySelection>());
		if (
			previous === undefined ||
			typeof previous === "string" ||
			previous.ctx !== ctx
		) {
			return { ctx, call, pattern };
		}
		// Identity comparison runs application encoders. A matching
		// invalidation can retire this input before we even know its key.
		const comparison = beginQueryInput(ctx, pattern);
		if (comparison === undefined) {
			return "unavailable";
		}
		previous.input = comparison;
		const { release } = comparison;
		let prepared: WatchedQuery | undefined;
		function releaseComparison(): void {
			if (prepared !== undefined && prepared.input === comparison) {
				delete prepared.input;
				delete prepared.redirectIntent;
				delete prepared.capture;
				delete prepared.identity;
			}
			release();
		}
		try {
			const query =
				previous.pattern === pattern
					? prepareQuery(ctx, call, pattern)
					: undefined;
			const input = ctx.decisions.queries.inputs.get(comparison.owner);
			const captured = input?.kind === "preparing" ? query : undefined;
			prepared = {
				ctx,
				call,
				pattern,
				redirectIntent,
				input: comparison,
				capture: captured,
				identity:
					captured !== undefined && Result.isSuccess(captured)
						? captured.success.identity
						: undefined,
			};
			get.addFinalizer(releaseComparison);
			queueMicrotask(releaseComparison);
			return prepared;
		} finally {
			delete previous.input;
			if (prepared === undefined) {
				releaseComparison();
			}
		}
	});
}

// A nested batch marks direct dependents stale immediately. Read the session
// directly at each stage so that a remount invalidates every selection before
// the outer batch flushes. Keep client services in the registry because
// cached results can outlive a client.
function readSessionSelection<A>(
	get: Atom.AtomContext,
	selection: Atom.Atom<A>,
): A {
	get(applicationContextsAtom);
	return get(selection);
}

type QuerySubscription = {
	watched: WatchedQuery;
	owner?: number;
};

type QueryCopy = {
	readonly selection: Atom.Atom<
		QuerySubscription | Exclude<QuerySelection, WatchedQuery>
	>;
	refresh?: Deferred.Deferred<RevalidationExit>;
};

/** All copies see the same source change. Each copy keeps its own
 * equivalent read and rebuilds only when its input changes. */
function createQueryCopy(source: Atom.Atom<QuerySelection>): QueryCopy {
	return {
		selection: Atom.readable((get) => {
			const watched = readSessionSelection(get, source);
			if (typeof watched === "string") {
				return watched;
			}
			const previous = Option.getOrUndefined(
				get.self<
					QuerySubscription | Exclude<QuerySelection, WatchedQuery>
				>(),
			);
			if (
				previous !== undefined &&
				typeof previous !== "string" &&
				previous.watched.ctx === watched.ctx &&
				previous.owner !== undefined &&
				watched.input !== undefined &&
				canKeepQueryInput(watched.ctx.decisions.queries, {
					subscriber: previous.owner,
					input: watched.input.owner,
					identity: watched.identity,
				})
			) {
				previous.watched = watched;
				return previous;
			}
			return { watched };
		}),
	};
}

function takeRequest(
	watched: WatchedQuery,
	preparation: "encode" | "captured",
): RequestCapture {
	// A Request can own a single-use body. Explicit refreshes build a new
	// request, including new values from application getters and encoders.
	if (preparation === "captured" && watched.capture !== undefined) {
		const query = watched.capture;
		delete watched.capture;
		return query;
	}
	return prepareQuery(watched.ctx, watched.call, watched.pattern);
}

/**
 * Creates a read-only `Atom<AsyncResult<QueryEndpointSuccess<Call>, QueryEndpointError<Call> | ClientUnavailableError>>`
 * for a declared query endpoint.
 *
 * Accepts either a static call object or an `Atom<Option<Call>>` (passing
 * `Option.none()` keeps the atom idle at `AsyncResult.initial(false)` without
 * fetching). Composes directly with `Atom.setIdleTTL`, `Atom.keepAlive`,
 * `Atom.swr`, `Atom.family`, `@effect/atom-react`, and `UiAtom.share`.
 */
export function createQueryAtom<
	const Call extends QueryApiEndpointCall<RuntimeApp>,
>(
	input: Call | Atom.Atom<Option.Option<Call>>,
	options: QueryAtomOptions = {},
): Atom.Atom<
	AsyncResult.AsyncResult<
		QueryEndpointSuccess<RuntimeApp, Call>,
		QueryEndpointError<RuntimeApp, Call> | ClientUnavailableError
	>
> {
	const validatedStaleTimeMillis = validateStaleTimeMillis(
		options.staleTimeMillis,
	);
	const staleWhileRevalidate = options.staleWhileRevalidate !== false;
	const dynamic = Atom.isAtom(input);
	const watchedInput = watchQuery(input);

	// Copies of one atom can have different previous results and lifetimes.
	// Tie stale display eligibility to the value this node actually showed.
	const keysByGeneration = new WeakMap<
		ClientCtx["generation"],
		WeakMap<QueryEndpointSuccess<RuntimeApp>, string>
	>();

	type QueryAtomResult = AsyncResult.AsyncResult<
		QueryEndpointSuccess<RuntimeApp, Call>,
		QueryEndpointError<RuntimeApp, Call> | ClientUnavailableError
	>;
	// Copies share the watched input, but each owns its AsyncResult instance.
	// Scope a refresh handoff to that node and the synchronous refreshSelf call.
	const copies = new WeakMap<QueryAtomResult, QueryCopy>();

	const queryAtom: Atom.Atom<QueryAtomResult> = Atom.make((get) => {
		const previous = get.self<QueryAtomResult>();
		const copy =
			(Option.isSome(previous)
				? copies.get(previous.value)
				: undefined) ?? createQueryCopy(watchedInput);
		function bind(result: QueryAtomResult): QueryAtomResult {
			copies.set(result, copy);
			return result;
		}
		if (Result.isFailure(validatedStaleTimeMillis)) {
			return bind(AsyncResult.fail(validatedStaleTimeMillis.failure));
		}
		const staleTimeMillis = validatedStaleTimeMillis.success;
		// Each copy starts a new read. Capture navigation before selection
		// can run application getters, even when another copy is mounted.
		const intentAtSelection = readRedirectIntent(readSessionContext(get));
		const selection = get(copy.selection);
		if (selection === "idle") {
			return bind(AsyncResult.initial(false));
		}
		if (selection === "unavailable") {
			return bind(AsyncResult.fail(clientUnavailableError()));
		}
		if (selection === "invalid") {
			return bind(
				AsyncResult.fail(
					new InvalidEndpointInputError({
						msg: "A reactive query requires a query endpoint.",
					}),
				),
			);
		}
		const subscription = selection;
		const { watched } = subscription;
		const changedInput = subscription.owner === undefined;
		const { ctx, pattern } = watched;
		if (getCoreState(ctx).lifecycle === "disposed") {
			return bind(AsyncResult.fail(clientUnavailableError()));
		}
		let refresh = copy.refresh;
		delete copy.refresh;
		const requiresRefresh = refresh !== undefined;
		let retainPrevious = false;
		const input = Option.isSome(previous) ? watched.input : undefined;
		const handle: ActiveQueryHandle = {
			receive: onQueryExit,
			retirement,
			withdraw: (reason) => {
				publish(
					reason === "disposed"
						? AsyncResult.fail(clientUnavailableError())
						: AsyncResult.initial(reason === "refresh"),
				);
			},
			stop: () => {
				cancelRebuild();
				releaseRead();
				resolveWaiters(
					Exit.succeed({ kind: "revalidated" }),
					takeRefresh(),
				);
			},
		};
		const mounted = decide(ctx, {
			handle,
			kind: "mount",
			pattern,
			input: input?.owner,
		});
		if (mounted.kind !== "mount") {
			if (refresh !== undefined) {
				Deferred.doneUnsafe(
					refresh,
					Effect.succeed(Exit.succeed({ kind: "cancelled" })),
				);
			}
			return bind(AsyncResult.fail(clientUnavailableError()));
		}
		const { owner } = mounted;
		subscription.owner = owner;
		const generation = ctx.generation;
		type Delivery =
			| {
					readonly kind: "initializing";
					syncResult: QueryAtomResult | undefined;
			  }
			| { readonly kind: "reactive" };
		let delivery: Delivery = {
			kind: "initializing",
			syncResult: undefined,
		};

		function takeRefresh() {
			const pending = refresh;
			refresh = undefined;
			return pending;
		}
		function resolveWaiters(
			outcome: RevalidationExit,
			completion: Deferred.Deferred<RevalidationExit> | undefined,
		): void {
			if (completion !== undefined) {
				Deferred.doneUnsafe(completion, Effect.succeed(outcome));
			}
		}

		function publish(result: QueryAtomResult): void {
			if (delivery.kind === "initializing") {
				delivery.syncResult = result;
			} else {
				notifyObserver(ctx, () => get.setSelf(bind(result)));
			}
		}
		function finishMount(fallback: QueryAtomResult): QueryAtomResult {
			const result =
				delivery.kind === "initializing"
					? delivery.syncResult
					: undefined;
			delivery = { kind: "reactive" };
			return bind(result ?? fallback);
		}

		let detach: (() => void) | undefined;
		function releaseRead(): void {
			const release = detach;
			detach = undefined;
			release?.();
		}
		function checkRetired(): boolean {
			return (
				ctx.decisions.queries.reads.get(owner)?.delivery === "retired"
			);
		}
		function checkStopped(): boolean {
			return !ctx.decisions.queries.reads.has(owner);
		}
		let scheduledRebuild: (() => void) | undefined;
		function cancelRebuild(): void {
			const stop = scheduledRebuild;
			scheduledRebuild = undefined;
			stop?.();
		}
		get.addFinalizer(cancelRebuild);
		function checkInputRetired(): boolean {
			return (
				subscription.watched.input !== undefined &&
				ctx.decisions.queries.inputs.get(
					subscription.watched.input.owner,
				)?.kind === "retired"
			);
		}

		function finishRetirement(): void {
			decide(ctx, { kind: "skip-refresh", owner });
			const cancelled = takeRefresh();
			cancelRebuild();
			// The client withdraws every old-generation result in one batch.
			if (generation !== ctx.generation) {
				const result = get.self<QueryAtomResult>();
				if (
					delivery.kind === "initializing" ||
					(Option.isSome(result) && result.value.waiting)
				) {
					publish(AsyncResult.initial(false));
				}
			} else if (checkRetired()) {
				// Keep only data that was already visible while refreshing.
				publish(
					retainPrevious &&
						Option.isSome(previous) &&
						AsyncResult.isSuccess(previous.value)
						? AsyncResult.success(previous.value.value, {
								timestamp: previous.value.timestamp,
							})
						: AsyncResult.initial(false),
				);
			}
			releaseRead();
			resolveWaiters(Exit.succeed({ kind: "cancelled" }), cancelled);
		}
		function retirement(sequence: number): RetiredQuery {
			// Capture coverage before any cleanup can replace this read.
			// Every replacement inherits the same completion until it settles.
			const completion = (refresh ??=
				Deferred.makeUnsafe<RevalidationExit>());
			function checkCurrent(): boolean {
				return (
					refresh === completion &&
					ctx.decisions.queries.reads.get(owner)?.retirement ===
						sequence
				);
			}
			function scheduleRebuild(): void {
				if (!checkCurrent()) {
					return;
				}
				// Atom notifies listeners after it rebuilds batched dependencies.
				// Refresh this exact node, including copies with their own idle TTL.
				cancelRebuild();
				const trigger = Atom.make(false);
				const stop = ctx.registry.subscribe(trigger, () => {
					if (scheduledRebuild !== stop) {
						return;
					}
					cancelRebuild();
					if (!checkCurrent()) {
						return;
					}
					releaseRead();
					if (!checkCurrent()) {
						return;
					}
					const prior = get.self<QueryAtomResult>();
					if (Option.isNone(prior)) {
						resolveWaiters(
							Exit.succeed({ kind: "revalidated" }),
							takeRefresh(),
						);
						return;
					}
					// Detach before refreshSelf runs the retiring node's finalizers.
					refresh = undefined;
					copy.refresh = completion;
					try {
						notifyObserver(ctx, () => get.refreshSelf());
					} finally {
						// An idle or unobserved atom has no replacement to await.
						if (copy.refresh === completion) {
							delete copy.refresh;
							resolveWaiters(
								Exit.succeed({ kind: "revalidated" }),
								completion,
							);
						}
					}
				});
				scheduledRebuild = stop;
				notifyObserver(ctx, () => ctx.registry.set(trigger, true));
			}
			function refreshQuery(): Effect.Effect<RevalidationExit> {
				if (!checkInputRetired() && delivery.kind !== "initializing") {
					scheduleRebuild();
				} else if (checkCurrent()) {
					// A comparison can outlive publication while other copies
					// mount. Wait for it to finish before encoding again. The
					// replacement read checks the key before retaining an answer.
					if (
						delivery.kind === "initializing" &&
						generation === ctx.generation
					) {
						publish(AsyncResult.initial(true));
					}
					queueMicrotask(scheduleRebuild);
				}
				return Deferred.await(completion);
			}
			return {
				refresh: refreshQuery,
				finishRetirement: () => {
					if (checkCurrent()) {
						finishRetirement();
					}
				},
			};
		}

		get.addFinalizer(() => {
			// A registry refresh can replace this same input. Its cleanup
			// callbacks can invalidate the replacement before the next read.
			const latest = subscription.watched;
			if (
				latest.input === undefined &&
				ctx.decisions.lifecycle !== "disposed"
			) {
				const replacement = beginQueryInput(ctx, latest.pattern);
				if (replacement !== undefined) {
					latest.input = replacement;
					queueMicrotask(() => {
						if (latest.input === replacement) {
							delete latest.input;
						}
						replacement.release();
					});
				}
			}
			decide(ctx, { kind: "unmount", owner });

			ctx.syncLiveInvalidation();
			releaseRead();
			resolveWaiters(
				Exit.succeed({ kind: "revalidated" }),
				takeRefresh(),
			);
		});

		// Bind retirement before input encoders or the application clock can
		// invalidate this read. Only a pending owner may use their results.
		if (mounted.preparation === "retired") {
			if (!input?.adopt(handle, mounted.sequence)) {
				// A skip-revalidate invalidation can finish while the old
				// subscriber's finalizers run. The new node still owns the
				// earlier caller's completion until it transfers or settles it.
				resolveWaiters(
					Exit.succeed({ kind: "cancelled" }),
					takeRefresh(),
				);
			}
			return finishMount(AsyncResult.initial(false));
		}
		const redirectIntent =
			changedInput && input !== undefined
				? (watched.redirectIntent ?? intentAtSelection)
				: intentAtSelection;
		const request = takeRequest(
			watched,
			changedInput ? mounted.preparation : "encode",
		);
		const preparation = Result.flatMap(request, (captured) => {
			return Result.try({
				try: () => {
					return {
						...captured,
						nowMillis: ctx.runtime.monotonicTimeMillis(),
					};
				},
				catch: endpointPreparationError,
			});
		});
		if (Result.isFailure(preparation)) {
			// An application callback can retire the read and then throw. Only
			// the current attempt can publish or complete an inherited refresh.
			if (
				decide(ctx, { kind: "preparation-failed", owner }).kind !==
				"publish"
			) {
				return finishMount(AsyncResult.initial(false));
			}
			const failure = preparation.failure;
			const result = finishMount(AsyncResult.fail(failure));
			resolveWaiters(
				exitToRevalidationOutcome(Exit.fail(failure)),
				takeRefresh(),
			);
			return result;
		}
		const { call, cacheKey, builtRequest, identity, nowMillis } =
			preparation.success;
		function rememberKey(value: QueryEndpointSuccess<RuntimeApp>) {
			if (cacheKey === undefined) {
				return;
			}
			let keys = keysByGeneration.get(generation);
			if (keys === undefined) {
				keys = new WeakMap();
				keysByGeneration.set(generation, keys);
			}
			keys.set(value, cacheKey);
		}
		retainPrevious =
			staleWhileRevalidate &&
			cacheKey !== undefined &&
			Option.isSome(previous) &&
			AsyncResult.isSuccess(previous.value) &&
			keysByGeneration.get(generation)?.get(previous.value.value) ===
				cacheKey;
		const prepared = decide(ctx, {
			kind: "prepared",
			owner,
			identity: dynamic ? identity : undefined,
			key: cacheKey,
			nowMillis,
			staleTimeMillis,
			refresh: requiresRefresh,
			includeWork: call.skipWorkIndicator !== true,
		});
		if (prepared.kind === "ignored") {
			return finishMount(AsyncResult.initial(false));
		}
		if (prepared.kind === "cached") {
			const cached = prepared.answer;
			if (Exit.isSuccess(cached.exit)) {
				rememberKey(cached.exit.value);
			}
			ctx.syncLiveInvalidation();
			return finishMount(
				AsyncResult.fromExit(cached.exit) as QueryAtomResult,
			);
		}

		function onQueryExit(
			exit: Exit.Exit<
				QueryEndpointSuccess<RuntimeApp>,
				QueryEndpointError<RuntimeApp>
			>,
			token: string | undefined,
			allowReuse = false,
		): void {
			const typedExit = exit as Exit.Exit<
				QueryEndpointSuccess<RuntimeApp, Call>,
				QueryEndpointError<RuntimeApp, Call>
			>;
			if (checkRetired()) {
				return;
			}
			if (checkStopped()) {
				resolveWaiters(exitToRevalidationOutcome(exit), takeRefresh());
				return;
			}
			decide(ctx, { kind: "proof", owner, token });
			ctx.syncLiveInvalidation();
			if (checkRetired() || checkStopped()) {
				return;
			}
			if (decide(ctx, { kind: "publish", owner }).kind !== "publish") {
				return;
			}
			if (allowReuse && Exit.isSuccess(exit)) {
				rememberKey(exit.value);
			}
			const nextResult =
				retainPrevious && allowReuse
					? AsyncResult.fromExitWithPrevious(
							typedExit,
							delivery.kind === "initializing"
								? previous
								: get.self<QueryAtomResult>(),
						)
					: AsyncResult.fromExit(typedExit);
			const completed = takeRefresh();
			publish(nextResult);
			// Deferred completion can synchronously resume a reader of this atom.
			resolveWaiters(exitToRevalidationOutcome(exit), completed);
		}

		const builtOption = builtRequest === undefined ? {} : { builtRequest };
		let sourceToken: string | undefined;
		function recordSourceProof(headers: Headers): void {
			sourceToken = readDirectQueryToken(ctx, headers);
		}
		if (prepared.kind === "start" || prepared.kind === "join") {
			detach = () => {
				const decision = decide(ctx, {
					kind: "detach",
					owner: prepared.owner,
					subscriber: owner,
				});
				if (decision.kind === "cancel") {
					decision.cancel?.();
				}
			};
			if (prepared.kind === "join" && prepared.show !== undefined) {
				setCallState(ctx, prepared.show, { skipWorkIndicator: false });
			}
			if (prepared.kind === "start") {
				const effect = callApiEndpointEffect(ctx, call, {
					queryTransport: { kind: "shared", owner, redirectIntent },
					onSourceHeadersFn: (headers) => {
						recordSourceProof(headers);
						if (
							headers.has(
								HTTP_PROTOCOL.responseHeaders
									.apiRedirectVersion,
							) ||
							prohibitsResponseReuse(headers)
						) {
							decide(ctx, { kind: "restrict", owner });
						}
					},
					endsWithGeneration: true,
					bypassCache: requiresRefresh,
					...builtOption,
					includeQueryWorkFn: (callId) => {
						const decision = decide(ctx, {
							kind: "started",
							owner,
							callId,
						});
						return (
							decision.kind === "started" && decision.includeWork
						);
					},
				});
				const cancel = startQuery(ctx, effect, (typedExit) => {
					const token = Exit.isSuccess(typedExit)
						? sourceToken
						: undefined;
					// If the clock fails, subscribers still own the answer and
					// its proof. Only timed cache retention needs a timestamp.
					const clock =
						Exit.isSuccess(typedExit) &&
						canRetainQueryAnswer(ctx.decisions.queries, owner)
							? Result.try(() =>
									ctx.runtime.monotonicTimeMillis(),
								)
							: Result.succeed(undefined);
					const decision = decide(ctx, {
						kind: "finish",
						owner,
						token,
						nowMillis: Result.isSuccess(clock)
							? clock.success
							: undefined,
						exit: typedExit,
					});
					if (decision.kind !== "deliver") {
						return;
					}

					for (const subscriber of decision.subscribers) {
						ctx.decisions.queries.reads
							.get(subscriber)
							?.handle.receive(
								typedExit,
								token,
								decision.allowReuse,
							);
					}
					if (Result.isFailure(clock)) {
						reportFailure(
							ctx,
							QUERY_CACHE_FAILURE_SOURCE,
							clock.failure,
						);
					}
				});
				// The transport can finish or lose its last subscriber synchronously.
				if (
					decide(ctx, { kind: "bind", owner, cancel }).kind !==
					"bound"
				) {
					cancel();
				}
			}
		} else if (prepared.kind === "private") {
			const effect = callApiEndpointEffect(ctx, call, {
				queryTransport: { kind: "private", owner, redirectIntent },
				onSourceHeadersFn: recordSourceProof,
				endsWithGeneration: true,
				bypassCache: requiresRefresh,
				...builtOption,
			});
			detach = startQuery(ctx, effect, (exit) => {
				onQueryExit(
					exit,
					Exit.isSuccess(exit) ? sourceToken : undefined,
				);
			});
		}

		if (checkRetired() || checkStopped()) {
			releaseRead();
		}
		return finishMount(
			retainPrevious
				? AsyncResult.waitingFrom(previous)
				: AsyncResult.initial(true),
		);
	});

	return queryAtom;
}
