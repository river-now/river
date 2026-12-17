import * as Cause from "effect/Cause";
import * as Context from "effect/Context";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Option from "effect/Option";
import * as AsyncResult from "effect/reactivity/AsyncResult";
import * as Atom from "effect/reactivity/Atom";
import * as Result from "effect/Result";
import { compareValuesForStructuralEquality } from "primitives-ts/value-comparison";
import { applicationContextsAtom, writableRefreshEpochAtom } from "./atoms.ts";
import { buildCacheKey } from "./client-cache.ts";
import { readQueryToken } from "./coherence.ts";
import type { ConfirmedInvalidation } from "./coherence.ts";
import { VormaInternalCtx } from "./coordinator.ts";
import type {
	ActiveQueryHandle,
	ClientCtx,
	RevalidationExit,
	SharedQueryFetch,
} from "./ctx.ts";
import { endpointUsesSearchInput } from "./endpoint-transport.ts";
import type { BuiltRequest } from "./endpoints.ts";
import {
	buildEndpointRequest,
	callApiEndpointEffect,
	setCallState,
} from "./endpoints.ts";
import type { ClientUnavailableError, QueryEndpointError } from "./errors.ts";
import {
	clientUnavailableError,
	InvalidEndpointInputError,
	RevalidationError,
} from "./errors.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type {
	QueryApiEndpointCall,
	RawApiEndpointCall,
} from "./generated-types.ts";
import { getCoreState } from "./state.ts";
import type {
	ApiEndpointCallId,
	QueryAtomOptions,
	QueryEndpointSuccess,
	RevalidationResult,
} from "./types.ts";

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

function normalizeQueryCacheIdentity(
	ctx: ClientCtx,
	call: RawApiEndpointCall,
): {
	readonly cacheKey: string | undefined;
	readonly builtRequest: Result.Result<BuiltRequest, string> | undefined;
} {
	if (getCoreState(ctx).lifecycle !== "ready") {
		return { cacheKey: undefined, builtRequest: undefined };
	}
	const built = buildEndpointRequest(ctx, call);
	if (Result.isFailure(built)) {
		return { cacheKey: undefined, builtRequest: built };
	}
	const { request, href, bodyKey } = built.success;
	if (
		call.supersedeKey !== undefined ||
		(!endpointUsesSearchInput(request.method) &&
			(call.formInput !== undefined || bodyKey === undefined))
	) {
		return { cacheKey: undefined, builtRequest: built };
	}
	const cacheKey = buildCacheKey({
		pattern: call.pattern,
		method: request.method,
		href,
		bodyKey,
		options: {
			...built.success.options,
			headers: Object.fromEntries(
				Array.from(request.headers, ([name, value]) => {
					return [name.toLowerCase(), value] as const;
				}),
			),
		},
	});
	return {
		cacheKey,
		builtRequest: built,
	};
}

function readFreshCachedAnswer(input: {
	readonly ctx: ClientCtx;
	readonly cacheKey: string;
	readonly staleTimeMillis: number;
}) {
	if (input.staleTimeMillis <= 0) {
		return undefined;
	}
	const cached = input.ctx.queryCache.get(input.cacheKey);
	if (
		cached === undefined ||
		input.ctx.runtime.monotonicTimeMillis() - cached.settledAtMillis >=
			input.staleTimeMillis
	) {
		return undefined;
	}
	return cached;
}

/** Only the request registered for a key can populate the cache. Eviction
 * removes that authority even if a caller still awaits the original response.
 */
export function evictQueryCache(
	ctx: ClientCtx,
	endpoints?: ReadonlySet<string>,
): void {
	if (endpoints?.size === 0) {
		return;
	}
	for (const query of ctx.activeQueries) {
		if (endpoints === undefined || endpoints.has(query.pattern)) {
			query.retireProof();
		}
	}
	ctx.syncLiveInvalidation();
	if (endpoints === undefined) {
		ctx.queryCache.clear();
		ctx.sharedQueryFetches.clear();
		return;
	}
	for (const [key, entry] of ctx.queryCache.entries()) {
		if (endpoints.has(entry.pattern)) {
			ctx.queryCache.remove(key);
		}
	}
	for (const [key, shared] of ctx.sharedQueryFetches) {
		if (endpoints.has(shared.pattern)) {
			ctx.sharedQueryFetches.delete(key);
		}
	}
}

/** Evict before notifying watchers so that synchronous reads share only fresh work. */
export function refreshActiveQueries(
	ctx: ClientCtx,
	selection: {
		readonly endpoints?: ReadonlySet<string>;
		readonly invalidation?: ConfirmedInvalidation;
	},
): Array<Effect.Effect<RevalidationExit>> {
	const { endpoints, invalidation } = selection;
	if (getCoreState(ctx).lifecycle === "disposed" || endpoints?.size === 0) {
		return [];
	}
	if (invalidation === undefined) {
		evictQueryCache(ctx, endpoints);
	} else {
		const retained = new Set<string>();
		for (const query of ctx.activeQueries) {
			const token = query.readCoherenceToken();
			if (token !== undefined && invalidation.unaffected.has(token)) {
				retained.add(token);
			}
		}
		for (const [key, entry] of ctx.queryCache.entries()) {
			if (
				entry.coherenceToken === undefined ||
				!retained.has(entry.coherenceToken)
			) {
				ctx.queryCache.remove(key);
			}
		}
		ctx.sharedQueryFetches.clear();
	}
	// Atom.refresh replaces its handle. Match the atom identity across the
	// replacement so that only this selection contributes to completion.
	const selected = new Set<object>();
	function matches(query: ActiveQueryHandle): boolean {
		const token = query.readCoherenceToken();
		return (
			(endpoints === undefined || endpoints.has(query.pattern)) &&
			(token === undefined
				? invalidation?.source !== "live"
				: !invalidation?.unaffected.has(token))
		);
	}
	for (const query of Array.from(ctx.activeQueries)) {
		if (matches(query) && ctx.activeQueries.has(query)) {
			selected.add(query.identity);
			query.invalidate();
		}
	}
	if (endpoints === undefined && invalidation === undefined) {
		ctx.registry.update(writableRefreshEpochAtom, (epoch) => epoch + 1);
	}
	// Effect drops unobserved runs during refresh. Await only the runs that
	// still have an observer, without forcing a read of an idle atom.
	return Array.from(ctx.activeQueries)
		.filter((query) => selected.has(query.identity))
		.map((query) => query.awaitRefresh());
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

function equalsQueryCallOption(
	left: Option.Option<RawApiEndpointCall>,
	right: Option.Option<RawApiEndpointCall>,
): boolean {
	if (Option.isNone(left) || Option.isNone(right)) {
		return Option.isNone(left) && Option.isNone(right);
	}
	if (
		!compareValuesForStructuralEquality({
			left: left.value,
			right: right.value,
		})
	) {
		return false;
	}
	// Fetch also reads non-enumerable dictionary fields. Compare them without
	// invoking getters before the request is built.
	const leftOptionsDescriptor = Object.getOwnPropertyDescriptor(
		left.value,
		"requestOptions",
	);
	const rightOptionsDescriptor = Object.getOwnPropertyDescriptor(
		right.value,
		"requestOptions",
	);
	if (
		leftOptionsDescriptor === undefined &&
		rightOptionsDescriptor === undefined
	) {
		return true;
	}
	if (
		leftOptionsDescriptor === undefined ||
		rightOptionsDescriptor === undefined ||
		!("value" in leftOptionsDescriptor) ||
		!("value" in rightOptionsDescriptor)
	) {
		return left.value === right.value;
	}
	return (
		leftOptionsDescriptor.value === rightOptionsDescriptor.value ||
		(leftOptionsDescriptor.value != null &&
			rightOptionsDescriptor.value != null &&
			compareValuesForStructuralEquality({
				left: Object.getOwnPropertyDescriptors(
					leftOptionsDescriptor.value,
				),
				right: Object.getOwnPropertyDescriptors(
					rightOptionsDescriptor.value,
				),
			}))
	);
}

type SharedFetchState =
	| {
			readonly kind: "starting";
			readonly includeInWorkIndicator: boolean;
	  }
	| {
			readonly kind: "running";
			readonly callId: ApiEndpointCallId;
			readonly includeInWorkIndicator: boolean;
	  }
	| { readonly kind: "settled" };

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
	const stableInputAtom:
		| Atom.Atom<Option.Option<RawApiEndpointCall>>
		| undefined = Atom.isAtom(input)
		? Atom.withEquality(
				Atom.readable((get) =>
					get(input as Atom.Atom<Option.Option<RawApiEndpointCall>>),
				),
				equalsQueryCallOption,
			)
		: undefined;

	const lastIdentityByCtx = new WeakMap<
		ClientCtx,
		{
			readonly generation: ClientCtx["generation"];
			readonly cacheKey: string | undefined;
		}
	>();

	type QueryAtomResult = AsyncResult.AsyncResult<
		QueryEndpointSuccess<RuntimeApp, Call>,
		QueryEndpointError<RuntimeApp, Call> | ClientUnavailableError
	>;

	const queryAtom: Atom.Atom<QueryAtomResult> = Atom.make((get) => {
		if (Result.isFailure(validatedStaleTimeMillis)) {
			return AsyncResult.fail<
				QueryEndpointError<RuntimeApp, Call> | ClientUnavailableError,
				QueryEndpointSuccess<RuntimeApp, Call>
			>(validatedStaleTimeMillis.failure);
		}
		const staleTimeMillis = validatedStaleTimeMillis.success;
		const resolvedCall: Option.Option<RawApiEndpointCall> =
			stableInputAtom !== undefined
				? get(stableInputAtom)
				: Option.some(input as RawApiEndpointCall);

		if (Option.isNone(resolvedCall)) {
			return AsyncResult.initial<
				QueryEndpointSuccess<RuntimeApp, Call>,
				QueryEndpointError<RuntimeApp, Call> | ClientUnavailableError
			>(false);
		}
		const call = resolvedCall.value;
		const contextsOption = get(applicationContextsAtom);
		if (Option.isNone(contextsOption)) {
			return AsyncResult.fail<
				QueryEndpointError<RuntimeApp, Call> | ClientUnavailableError,
				QueryEndpointSuccess<RuntimeApp, Call>
			>(clientUnavailableError());
		}
		const ctx = Context.get(
			contextsOption.value as Context.Context<VormaInternalCtx>,
			VormaInternalCtx,
		);
		if (getCoreState(ctx).lifecycle === "disposed") {
			return AsyncResult.fail(clientUnavailableError());
		}
		const generation = ctx.generation;
		const previous = get.self<QueryAtomResult>();
		const { cacheKey, builtRequest } = normalizeQueryCacheIdentity(
			ctx,
			call,
		);
		const previousIdentity = lastIdentityByCtx.get(ctx);
		const retainPrevious =
			staleWhileRevalidate &&
			previousIdentity?.generation === generation &&
			previousIdentity.cacheKey === cacheKey &&
			(cacheKey !== undefined || stableInputAtom === undefined);
		lastIdentityByCtx.set(ctx, { generation, cacheKey });
		const cached =
			cacheKey === undefined
				? undefined
				: readFreshCachedAnswer({
						ctx,
						cacheKey,
						staleTimeMillis,
					});

		type RunState =
			| {
					readonly kind: "initializing";
					syncResult: QueryAtomResult | undefined;
			  }
			| { readonly kind: "active" }
			| { readonly kind: "stopped" };
		let runState: RunState =
			cached !== undefined
				? { kind: "active" }
				: { kind: "initializing", syncResult: undefined };
		const runOutcome = Deferred.makeUnsafe<RevalidationExit>();

		function resolveWaiters(outcome: RevalidationExit): void {
			Deferred.doneUnsafe(runOutcome, Effect.succeed(outcome));
		}

		if (cached !== undefined) {
			resolveWaiters(exitToRevalidationOutcome(cached.exit));
		}

		function awaitThisRun(): Effect.Effect<RevalidationExit> {
			return Effect.suspend(() => {
				if (runState.kind === "stopped") {
					return Effect.succeed(
						Exit.succeed<RevalidationResult>({
							kind: "revalidated",
						}),
					);
				}
				return Deferred.await(runOutcome);
			});
		}

		function publish(result: QueryAtomResult): void {
			if (runState.kind === "initializing") {
				runState.syncResult = result;
			} else if (runState.kind === "active") {
				get.setSelf(result);
			}
		}

		// An eviction also retires the proof of a response still in flight.
		// The caller may keep displaying the result without revalidating it.
		let proof:
			| { readonly kind: "retired" }
			| {
					readonly kind: "current";
					token: string | undefined;
			  } = { kind: "current", token: cached?.coherenceToken };
		const handle: ActiveQueryHandle = {
			identity: queryAtom,
			readCoherenceToken: () => {
				return generation === ctx.generation && proof.kind === "current"
					? proof.token
					: undefined;
			},
			retireProof: () => {
				proof = { kind: "retired" };
			},
			clear: () => {
				if (generation !== ctx.generation) {
					publish(AsyncResult.initial(false));
				}
			},
			pattern: call.pattern,
			invalidate: () => ctx.registry.refresh(queryAtom),
			awaitRefresh: awaitThisRun,
			stop: () => {
				// The renderer can still observe this atom while unmounting.
				// Never strand a read in its waiting state during teardown.
				if (!Deferred.isDoneUnsafe(runOutcome)) {
					publish(AsyncResult.fail(clientUnavailableError()));
				}
				runState = { kind: "stopped" };
				resolveWaiters(Exit.succeed({ kind: "revalidated" }));
			},
		};
		ctx.activeQueries.add(handle);
		ctx.syncLiveInvalidation();

		if (cached !== undefined) {
			get.addFinalizer(() => {
				runState = { kind: "stopped" };
				ctx.activeQueries.delete(handle);
				ctx.syncLiveInvalidation();
				resolveWaiters(Exit.succeed({ kind: "revalidated" }));
			});
			return AsyncResult.fromExit(cached.exit) as QueryAtomResult;
		}

		function onQueryExit(
			exit: Exit.Exit<
				QueryEndpointSuccess<RuntimeApp>,
				QueryEndpointError<RuntimeApp>
			>,
			token: string | undefined,
		): void {
			const typedExit = exit as Exit.Exit<
				QueryEndpointSuccess<RuntimeApp, Call>,
				QueryEndpointError<RuntimeApp, Call>
			>;
			if (runState.kind === "stopped" || generation !== ctx.generation) {
				resolveWaiters(exitToRevalidationOutcome(exit));
				return;
			}
			if (proof.kind === "current") {
				proof.token = token;
			}
			ctx.syncLiveInvalidation();
			const nextResult = retainPrevious
				? AsyncResult.fromExitWithPrevious(
						typedExit,
						runState.kind === "initializing"
							? previous
							: get.self<QueryAtomResult>(),
					)
				: AsyncResult.fromExit(typedExit);
			publish(nextResult);
			// Deferred completion can synchronously resume a reader of this atom.
			resolveWaiters(exitToRevalidationOutcome(exit));
		}

		const builtOption = builtRequest === undefined ? {} : { builtRequest };
		let detach: () => void;
		if (cacheKey !== undefined) {
			const listener = {
				cache: staleTimeMillis > 0,
				receive: onQueryExit,
			};
			let shared = ctx.sharedQueryFetches.get(cacheKey);
			if (shared === undefined) {
				let sharedState: SharedFetchState = {
					kind: "starting",
					includeInWorkIndicator: call.skipWorkIndicator !== true,
				};
				const listeners: SharedQueryFetch["listeners"] = new Set([
					listener,
				]);
				const effect = callApiEndpointEffect(ctx, call, {
					endsWithGeneration: true,
					...builtOption,
					onStart: (callId) => {
						if (sharedState.kind !== "starting") {
							return;
						}
						const includeInWorkIndicator =
							sharedState.includeInWorkIndicator;
						sharedState = {
							kind: "running",
							callId,
							includeInWorkIndicator,
						};
						if (includeInWorkIndicator && call.skipWorkIndicator) {
							setCallState(ctx, callId, {
								skipWorkIndicator: false,
							});
						}
					},
				});
				const record: SharedQueryFetch = {
					pattern: call.pattern,
					listeners,
					includeWork: () => {
						if (sharedState.kind === "starting") {
							sharedState = {
								kind: "starting",
								includeInWorkIndicator: true,
							};
						} else if (
							sharedState.kind === "running" &&
							!sharedState.includeInWorkIndicator
						) {
							sharedState = {
								...sharedState,
								includeInWorkIndicator: true,
							};
							setCallState(ctx, sharedState.callId, {
								skipWorkIndicator: false,
							});
						}
					},
					cancel: () => {
						cancelRun();
					},
				};
				ctx.sharedQueryFetches.set(cacheKey, record);
				const cancelRun = ctx.runtime.runCallback(effect, {
					onExit: (exit) => {
						sharedState = { kind: "settled" };
						const typedExit = exit as Exit.Exit<
							QueryEndpointSuccess<RuntimeApp>,
							QueryEndpointError<RuntimeApp>
						>;
						const snapshot = Array.from(listeners);
						listeners.clear();
						const token = Exit.isSuccess(typedExit)
							? readQueryToken(ctx, typedExit.value.headers)
							: undefined;
						if (ctx.sharedQueryFetches.get(cacheKey) === record) {
							ctx.sharedQueryFetches.delete(cacheKey);
							if (
								Exit.isSuccess(typedExit) &&
								snapshot.some((subscriber) => subscriber.cache)
							) {
								ctx.queryCache.put(cacheKey, {
									coherenceToken: token,
									pattern: call.pattern,
									exit: typedExit,
									settledAtMillis:
										ctx.runtime.monotonicTimeMillis(),
								});
							}
						}
						for (const subscriber of snapshot) {
							subscriber.receive(typedExit, token);
						}
					},
				});
				shared = record;
			} else {
				shared.listeners.add(listener);
				if (call.skipWorkIndicator !== true) {
					shared.includeWork();
				}
			}
			const ownedShared = shared;
			detach = () => {
				ownedShared.listeners.delete(listener);
				if (ownedShared.listeners.size === 0) {
					if (ctx.sharedQueryFetches.get(cacheKey) === ownedShared) {
						ctx.sharedQueryFetches.delete(cacheKey);
					}
					ownedShared.cancel();
				}
			};
		} else {
			const effect = callApiEndpointEffect(ctx, call, {
				endsWithGeneration: true,
				...builtOption,
			});
			detach = ctx.runtime.runCallback(effect, {
				onExit: (exit) => {
					onQueryExit(
						exit as Exit.Exit<
							QueryEndpointSuccess<RuntimeApp>,
							QueryEndpointError<RuntimeApp>
						>,
						Exit.isSuccess(exit) && exit.value.kind === "success"
							? readQueryToken(ctx, exit.value.headers)
							: undefined,
					);
				},
			});
		}

		const syncResult =
			runState.kind === "initializing" ? runState.syncResult : undefined;
		if (runState.kind === "initializing") {
			runState = { kind: "active" };
		}

		get.addFinalizer(() => {
			runState = { kind: "stopped" };
			ctx.activeQueries.delete(handle);
			ctx.syncLiveInvalidation();
			detach();
			resolveWaiters(Exit.succeed({ kind: "revalidated" }));
		});

		if (syncResult !== undefined) {
			return syncResult;
		}
		return retainPrevious
			? AsyncResult.waitingFrom(previous)
			: AsyncResult.initial(true);
	});

	return queryAtom;
}
