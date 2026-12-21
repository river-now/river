import * as Cause from "effect/Cause";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Fiber from "effect/Fiber";
import * as Option from "effect/Option";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import * as Stream from "effect/Stream";
import {
	createJoinableScope,
	FETCH_CACHE_ONLY_IF_CACHED,
} from "primitives-ts/__internal";
import { getErrorMsg } from "primitives-ts/error-msgs";
import type { RedirectStatus } from "../protocol/contract.ts";
import { HTTP_PROTOCOL } from "../protocol/contract.ts";
import {
	activeTokens,
	encodeTokenHeader,
	readUnaffectedTokens,
} from "./coherence.ts";
import { streamEndpoint } from "./endpoint-stream.ts";
import type {
	ApiEndpointEvent,
	ApiEndpointStreamError,
	ApiEndpointStreamOptions,
	StreamSubscription,
} from "./endpoint-stream.ts";
import type { BuiltRequest } from "./endpoint-transport.ts";
export type { BuiltRequest } from "./endpoint-transport.ts";
import { createRandomId } from "../random-id.ts";
import {
	awaitBootMetadata,
	awaitReady,
	getBootMetadata,
} from "./boot-metadata.ts";
import { prepareNavRetirement } from "./candidate-slot.ts";
import type { ClientCtx, EndpointInterruption, EndpointRun } from "./ctx.ts";
import {
	captureEndpointCall,
	endpointPreparationError,
	decodeEndpointResponse,
	followEndpointRedirects,
	encodeEndpointRequest,
} from "./endpoint-transport.ts";
import type {
	ApiEndpointError,
	NavError,
	RevalidationError,
} from "./errors.ts";
import {
	EndpointSupersededError,
	EndpointTransportError,
	InvalidEndpointInputError,
	QueryRedirectedError,
} from "./errors.ts";
import { publishEvent } from "./events.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type { RawApiEndpointCall } from "./generated-types.ts";
import { sendPreparedRequest } from "./http-transport.ts";
import { retirePendingNavRead } from "./nav.ts";
import { createStreamOperations } from "./projection.ts";
import {
	prepareQueryRetirement,
	refreshActiveQueries,
	retireSelectedQueries,
} from "./queries.ts";
import type { RetiredQueries } from "./queries.ts";
import type { QueryTransport } from "./query-decisions.ts";
import { canDispatchQuery } from "./query-decisions.ts";
import {
	captureNavigationIntent,
	registerWriteRevalidation,
	retireMountedPageReads,
} from "./revalidation.ts";
import { prepareRouteRetirement, retireRouteReads } from "./route-cache.ts";
import { checkScopeClosed, closeScope, runCleanup } from "./runtime.ts";
import {
	getCoreState,
	updateState,
	syncDeferredMutationRefresh,
} from "./state.ts";
import { checkNavigableOrigin } from "./targets.ts";
import { installClientEvent } from "./transitions.ts";
import type {
	ApiEndpointCallId,
	ApiEndpointSettlement,
	ApiEndpointSuccess,
	NavResult,
	RevalidationResult,
} from "./types.ts";

/*
The generated types restrict endpoint calls to declared combinations of kind,
method, and pattern. Vorma revalidates after a dispatched mutation
that may have committed, even on failure or cancellation.
The application can defer background reads with `skipAutoRevalidate`.
Every possible write still invalidates affected data.
Calls require a matching protocol and endpoint contract across builds.

An initial client loader can await an endpoint call, so calls can start as
soon as boot reads the document's build ID. Before the first commit, there is
no page to revalidate. Mutations that start during boot only evict cached
results after dispatch. An in-app redirect waits until the first commit.
*/

type RedirectRefresh = {
	readonly generation: ClientCtx["generation"];
	readonly afterSequence: number;
	readonly retiredQueries: RetiredQueries;
};

type MutationRefresh =
	| { readonly kind: "none" }
	| { readonly kind: "evict" }
	| {
			readonly kind: "revalidate";
			readonly register: (
				redirect?: RedirectRefresh,
			) => RevalidationEffect;
	  };

type EndpointExit = Exit.Exit<
	ApiEndpointSuccess<RuntimeApp>,
	ApiEndpointError<RuntimeApp>
>;
type RevalidationEffect = Effect.Effect<RevalidationResult, RevalidationError>;

function retireWriteReads(
	ctx: ClientCtx,
	mode: "deferred" | "departed" | "redirect",
) {
	// A redirect replaces the pending navigation, but a cancelled redirect
	// leaves the current page mounted. Revoke its pre-write loaders before
	// the redirect or any release callback can observe their results.
	const retirement = installClientEvent(ctx, {
		kind: "invalidate",
		mounted: {
			readSequence: getCoreState(ctx).frame?.readSequence,
			skipRevalidate: false,
		},
		generation: "keep",
		records: mode === "redirect" ? "retire" : { deferred: Symbol() },
		queries: prepareQueryRetirement(
			mode === "redirect" ? undefined : "pending",
		),
		navigation: prepareNavRetirement(
			ctx,
			mode === "departed" ? "cancel" : "restart",
		),
		routes: prepareRouteRetirement(),
	});
	// Retirement changes the read's permission, but keeps the navigation
	// intent. Capture it before observers can submit a replacement.
	const ownsIntent = captureNavigationIntent(ctx);
	const finishMounted = retireMountedPageReads(
		ctx,
		{ skipRevalidate: false },
		retirement,
	);
	const finishNav = retirePendingNavRead(ctx, retirement.navigation);
	const releaseRoutes = retireRouteReads(
		ctx,
		undefined,
		undefined,
		retirement.routes,
	);
	const retiredQueries = retireSelectedQueries(
		ctx,
		mode === "redirect" ? undefined : "pending",
		retirement.queries,
	);
	ctx.syncLiveInvalidation();
	releaseRoutes();
	finishMounted();
	return {
		retiredQueries,
		ownsIntent,
		resumePendingNavigation: finishNav,
	};
}

/** Preserve reads that the application already requested. A redirect starts
 * its own page read immediately after eviction. */
function deferWriteRefresh(
	ctx: ClientCtx,
	call: RawApiEndpointCall,
	navigation: "preserve" | "departed",
): void {
	if (getCoreState(ctx).lifecycle === "disposed") {
		return;
	}
	const freshness = ctx.decisions.freshness.state;
	if (
		navigation === "preserve" &&
		(ctx.decisions.reconciliation !== undefined ||
			(freshness.kind === "outstanding" &&
				freshness.attempt.phase !== "failed"))
	) {
		// An earlier demand still needs a fresh page and query results.
		registerWriteRevalidation(ctx, {
			skipWorkIndicator: true,
			waiter: undefined,
		});
		return;
	}
	const retired = retireWriteReads(
		ctx,
		navigation === "preserve" ? "deferred" : "departed",
	);
	if (navigation === "departed") {
		for (const query of retired.retiredQueries.queries) {
			query.finishRetirement();
		}
	} else {
		refreshActiveQueries(ctx, retired.retiredQueries);
	}
	retired.resumePendingNavigation?.();
	publishDeferredRefresh(ctx, call);
}

function publishDeferredRefresh(
	ctx: ClientCtx,
	call: RawApiEndpointCall,
): void {
	syncDeferredMutationRefresh(ctx);
	publishEvent(ctx, {
		kind: "mutation-refresh-deferred",
		method: call.method,
		pattern: call.pattern,
	});
}

function describeSettlement(exit: EndpointExit): ApiEndpointSettlement {
	if (Exit.isSuccess(exit)) {
		return exit.value.kind === "redirect"
			? { outcome: "redirect", status: exit.value.redirectStatus }
			: { outcome: "success", status: exit.value.status };
	}
	// The endpoint pipeline converts defects into typed transport failures.
	const failure = Cause.findError(exit.cause);
	if (Result.isFailure(failure)) {
		return { outcome: "interrupted" };
	}
	const error = failure.success;
	return {
		outcome: "failure",
		errorTag: error._tag,
		status:
			"status" in error
				? error.status
				: "redirectStatus" in error
					? error.redirectStatus
					: undefined,
	};
}

export function buildEndpointRequest(
	ctx: ClientCtx,
	call: RawApiEndpointCall,
): Result.Result<BuiltRequest, string> {
	return encodeEndpointRequest(
		{ ...getBootMetadata(ctx), baseHref: ctx.host.getCurrentHref() },
		call,
	);
}

export function setCallState(
	ctx: ClientCtx,
	callId: ApiEndpointCallId,
	change: {
		readonly href?: string;
		readonly phase?: "preparing" | "sent";
		readonly skipWorkIndicator?: boolean;
	},
): void {
	updateState(ctx, (state) => {
		const apiEndpointCalls = state.apiEndpointCalls.map((entry) => {
			return entry.callId === callId ? { ...entry, ...change } : entry;
		});
		return { ...state, apiEndpointCalls };
	});
}

function removeCallState(ctx: ClientCtx, callId: ApiEndpointCallId): void {
	updateState(ctx, (state) => {
		const apiEndpointCalls = state.apiEndpointCalls.filter((entry) => {
			return entry.callId !== callId;
		});
		return { ...state, apiEndpointCalls };
	});
}

/**
 * Sends an API endpoint call as an interruptible Effect. A query call sent with
 * `endsWithGeneration` interrupts when the client's generation advances.
 */
export function callApiEndpointEffect(
	ctx: ClientCtx,
	source: RawApiEndpointCall,
	options: {
		readonly endsWithGeneration: boolean;
		readonly queryTransport?: QueryTransport;
		readonly bypassCache?: boolean | undefined;
		readonly includeQueryWorkFn?: (callId: ApiEndpointCallId) => boolean;
		readonly onSourceHeadersFn?: (headers: Headers) => void;
		readonly builtRequest?: Result.Result<BuiltRequest, string>;
	},
): Effect.Effect<ApiEndpointSuccess<RuntimeApp>, ApiEndpointError<RuntimeApp>> {
	return Effect.callback<
		ApiEndpointSuccess<RuntimeApp>,
		ApiEndpointError<RuntimeApp>
	>((resume) => {
		const lifecycleAtCall = getCoreState(ctx).lifecycle;
		if (
			lifecycleAtCall !== "ready" &&
			lifecycleAtCall !== "pre-boot" &&
			lifecycleAtCall !== "booting"
		) {
			resume(Effect.interrupt);
			return;
		}
		const generation = ctx.generation;
		const captured = Result.try({
			try: () => captureEndpointCall(source),
			catch: endpointPreparationError,
		});
		if (Result.isFailure(captured)) {
			resume(Effect.fail(captured.failure));
			return;
		}
		const call = captured.success;
		if (
			ctx.decisions.lifecycle === "disposed" ||
			(options.endsWithGeneration &&
				call.kind === "query" &&
				generation !== ctx.generation)
		) {
			resume(Effect.interrupt);
			return;
		}
		const callId = createRandomId() as ApiEndpointCallId;
		const includeWork =
			options.includeQueryWorkFn?.(callId) ??
			call.skipWorkIndicator !== true;
		const scope = Scope.forkUnsafe(ctx.scope, "sequential");
		type CallState =
			| { readonly kind: "preparing" }
			| { readonly kind: "dispatched" }
			| {
					readonly kind: "interrupted";
					readonly cause: EndpointInterruption;
					readonly dispatched: boolean;
					readonly settlement:
						| { readonly kind: "immediate" }
						| {
								readonly kind: "deferred";
								pendingExit: EndpointExit | undefined;
						  };
			  }
			| {
					readonly kind: "settled";
					readonly exit: EndpointExit;
			  };
		let callState: CallState = { kind: "preparing" };
		let submitted: ReadonlyArray<string> | undefined;
		let unaffectedTokens: ReadonlySet<string> | undefined;

		// A synchronous observer can invalidate a query before the caller
		// receives its cancellation callback. Check again at every dispatch.
		function ownsTransport(): boolean {
			return (
				!checkScopeClosed(scope) &&
				ctx.decisions.lifecycle !== "disposed" &&
				(options.queryTransport === undefined ||
					canDispatchQuery(
						ctx.decisions.queries,
						options.queryTransport,
					))
			);
		}

		function getInterruptedExit(): EndpointExit | undefined {
			if (callState.kind !== "interrupted") {
				return ownsTransport() ? undefined : Exit.interrupt();
			}
			switch (callState.cause) {
				case "superseded":
					return Exit.fail(
						new EndpointSupersededError({
							callId,
							phase: callState.dispatched ? "sent" : "preparing",
							supersedeKey: call.supersedeKey ?? "",
						}),
					);
				case "disposed":
				case "caller-interrupted":
				case "generation-retired":
					return Exit.interrupt();
			}
		}

		function flushDeferredSettle(): void {
			if (
				callState.kind !== "interrupted" ||
				callState.settlement.kind !== "deferred"
			) {
				return;
			}
			const pending = callState.settlement.pendingExit;
			callState = {
				...callState,
				settlement: { kind: "immediate" },
			};
			if (pending !== undefined) {
				settle(pending);
			}
		}

		function interrupt(
			cause: EndpointInterruption,
			interruptOptions?: { readonly deferSettle?: boolean },
		): (() => void) | undefined {
			if (
				callState.kind === "settled" ||
				callState.kind === "interrupted"
			) {
				return undefined;
			}
			const defer = interruptOptions?.deferSettle === true;
			callState = {
				kind: "interrupted",
				cause,
				dispatched: callState.kind === "dispatched",
				settlement: defer
					? { kind: "deferred", pendingExit: undefined }
					: { kind: "immediate" },
			};
			closeScope(scope);
			return defer ? flushDeferredSettle : undefined;
		}

		const run: EndpointRun = {
			interrupt,
			endsWithGeneration:
				options.endsWithGeneration && call.kind === "query",
		};
		ctx.endpointRuns.add(run);
		let finishSuperseded: (() => void) | undefined;
		if (call.supersedeKey !== undefined) {
			const previous = ctx.runsBySupersedeKey.get(call.supersedeKey);
			ctx.runsBySupersedeKey.set(call.supersedeKey, run);
			finishSuperseded = previous?.interrupt("superseded", {
				deferSettle: true,
			});
		}
		const refresh: MutationRefresh =
			call.kind !== "mutation"
				? { kind: "none" }
				: lifecycleAtCall === "ready" &&
					  call.skipAutoRevalidate !== true
					? {
							kind: "revalidate",
							register: registerCallRevalidationDemand,
						}
					: { kind: "evict" };
		updateState(ctx, (state) => {
			if (checkScopeClosed(scope)) {
				return state;
			}
			const started = {
				callId,
				kind: call.kind,
				method: call.method,
				pattern: call.pattern,
				href: undefined,
				phase: "preparing" as const,
				skipWorkIndicator: !includeWork,
			};
			return {
				...state,
				apiEndpointCalls: [...state.apiEndpointCalls, started],
			};
		});

		let revalidationState:
			| { readonly kind: "unregistered" }
			| {
					readonly kind: "registered";
					readonly effect: RevalidationEffect;
			  } = { kind: "unregistered" };

		function registerCallRevalidationDemand(
			redirect?: RedirectRefresh,
		): RevalidationEffect {
			if (revalidationState.kind === "registered") {
				return revalidationState.effect;
			}
			if (
				redirect !== undefined &&
				redirect.generation !== ctx.decisions.generation
			) {
				const effect = Effect.succeed({ kind: "cancelled" as const });
				revalidationState = { kind: "registered", effect };
				return effect;
			}
			const completion = Deferred.makeUnsafe<
				RevalidationResult,
				RevalidationError
			>();
			const effect = Deferred.await(completion);
			revalidationState = { kind: "registered", effect };
			registerWriteRevalidation(ctx, {
				...(unaffectedTokens === undefined
					? {}
					: {
							invalidation: {
								source: "mutation",
								unaffected: unaffectedTokens,
							},
						}),
				skipWorkIndicator: call.skipWorkIndicator === true,
				waiter: (exit) => {
					Deferred.doneUnsafe(completion, exit);
				},
				...redirect,
			});
			return effect;
		}

		function settle(exit: EndpointExit): EndpointExit {
			const previous = callState;
			if (previous.kind === "settled") {
				return previous.exit;
			}
			const wasDispatched =
				previous.kind === "dispatched" ||
				(previous.kind === "interrupted" && previous.dispatched);
			callState = { kind: "settled", exit };
			ctx.endpointRuns.delete(run);
			if (
				call.supersedeKey !== undefined &&
				ctx.runsBySupersedeKey.get(call.supersedeKey) === run
			) {
				ctx.runsBySupersedeKey.delete(call.supersedeKey);
			}
			let settled = exit;
			if (
				Exit.isFailure(exit) &&
				wasDispatched &&
				refresh.kind !== "none"
			) {
				// A transport can repeat a POST within one Fetch call. Even a
				// direct refusal leaves earlier transmissions unaccounted for.
				unaffectedTokens = undefined;
				if (
					refresh.kind === "revalidate" &&
					getCoreState(ctx).lifecycle === "ready"
				) {
					refresh.register();
				} else {
					deferWriteRefresh(ctx, call, "preserve");
				}
			}
			if (
				Exit.isSuccess(exit) &&
				exit.value.kind !== "redirect" &&
				wasDispatched &&
				refresh.kind !== "none"
			) {
				if (
					refresh.kind === "revalidate" &&
					ctx.decisions.lifecycle === "ready"
				) {
					settled = Exit.succeed({
						...exit.value,
						revalidation: Option.some(refresh.register()),
					} as ApiEndpointSuccess<RuntimeApp>);
				} else {
					deferWriteRefresh(ctx, call, "preserve");
				}
			}
			removeCallState(ctx, callId);
			callState = { kind: "settled", exit: settled };
			closeScope(scope);
			publishEvent(ctx, {
				kind: "api-endpoint-call-settled",
				callId,
				method: call.method,
				pattern: call.pattern,
				phase: wasDispatched ? "sent" : "preparing",
				...describeSettlement(settled),
			});
			resume(settled);
			return settled;
		}

		function toTransportFailureExit(cause: unknown): EndpointExit {
			return Exit.fail(
				new EndpointTransportError({
					callId,
					phase:
						callState.kind === "preparing" ? "preparing" : "sent",
					msg: getErrorMsg(cause) ?? "The request failed.",
					cause,
				}),
			);
		}

		const callPipeline: Effect.Effect<EndpointExit> = Effect.scoped(
			Effect.gen(function* () {
				const interrupted = getInterruptedExit();
				if (interrupted !== undefined) {
					return interrupted;
				}
				if (
					lifecycleAtCall === "pre-boot" ||
					lifecycleAtCall === "booting"
				) {
					const metadataRead = yield* awaitBootMetadata(ctx);
					if (!metadataRead) {
						return getInterruptedExit() ?? Exit.interrupt();
					}
				}
				const built =
					options.builtRequest ?? buildEndpointRequest(ctx, call);
				if (Result.isFailure(built)) {
					return Exit.fail(
						new InvalidEndpointInputError({ msg: built.failure }),
					);
				}
				setCallState(ctx, callId, { href: built.success.href });
				const cancelled = getInterruptedExit();
				if (cancelled !== undefined) {
					return cancelled;
				}
				const request = built.success.request;
				if (
					refresh.kind === "revalidate" &&
					getCoreState(ctx).frame?.coherence !== undefined
				) {
					const tokens = activeTokens(ctx);
					const header = encodeTokenHeader(tokens);
					if (header !== undefined) {
						submitted = tokens;
						request.headers.set(
							HTTP_PROTOCOL.requestHeaders.coherence,
							header,
						);
					}
				}
				const sent = yield* sendPreparedRequest(ctx, {
					request,
					bypassCache:
						options.bypassCache ||
						call.cachePolicy !==
							HTTP_PROTOCOL.cachePolicy.publicReuse,
					redirect: HTTP_PROTOCOL.fetch.redirect.error,
					requestKind: call.kind,
					callId,
					onBeforeFetchFn: () => {
						if (
							callState.kind !== "preparing" ||
							!ownsTransport()
						) {
							return false;
						}
						callState = { kind: "dispatched" };
						return true;
					},
					onFetchStartedFn: () => {
						if (callState.kind === "dispatched") {
							setCallState(ctx, callId, { phase: "sent" });
						}
					},
				});
				if (sent.kind !== "ok") {
					return (
						getInterruptedExit() ??
						toTransportFailureExit(sent.cause)
					);
				}
				options.onSourceHeadersFn?.(sent.response.headers);
				const resolved = yield* followEndpointRedirects({
					sent,
					apiVersion: call.apiVersion,
					callId,
					sendFn: (request) => {
						return sendPreparedRequest(ctx, {
							request,
							requestKind: "query",
							callId,
							bypassCache: true,
							onBeforeFetchFn: ownsTransport,
						});
					},
				});
				if (Exit.isFailure(resolved)) {
					return Exit.failCause(resolved.cause);
				}
				const classified = yield* classifyResponse(ctx, {
					...resolved.value,
					cacheOnly:
						sent.request.cache === FETCH_CACHE_ONLY_IF_CACHED,
					watchedIntent: options.queryTransport?.redirectIntent,
					call,
					scope,
					getInterruptedExitFn: getInterruptedExit,
					refresh,
				});
				if (
					submitted !== undefined &&
					Exit.isSuccess(classified) &&
					classified.value.kind === "success" &&
					!resolved.value.followed &&
					sent.response.headers.get(
						HTTP_PROTOCOL.responseHeaders.clientBuildId,
					) === getBootMetadata(ctx).clientBuildId
				) {
					unaffectedTokens = readUnaffectedTokens(
						submitted,
						sent.response.headers.get(
							HTTP_PROTOCOL.responseHeaders.invalidated,
						),
					);
				}
				return classified;
			}),
		);

		function settleOrDefer(exit: EndpointExit): void {
			if (
				callState.kind === "interrupted" &&
				callState.settlement.kind === "deferred"
			) {
				callState.settlement.pendingExit ??= exit;
				return;
			}
			settle(exit);
		}

		ctx.runtime.forkInScope(scope, callPipeline, {
			onExit: (exit) => {
				if (Exit.isSuccess(exit)) {
					settleOrDefer(exit.value);
				} else if (Cause.hasInterruptsOnly(exit.cause)) {
					settleOrDefer(getInterruptedExit() ?? Exit.interrupt());
				} else {
					settleOrDefer(
						getInterruptedExit() ??
							toTransportFailureExit(Cause.squash(exit.cause)),
					);
				}
			},
		});
		finishSuperseded?.();

		return Effect.sync(() => {
			interrupt("caller-interrupted");
			settle(Exit.interrupt());
		});
	});
}

function createSuccessExit(input: {
	readonly call: RawApiEndpointCall;
	readonly callId: ApiEndpointCallId;
	readonly output: unknown;
	readonly status: number;
	readonly headers: Headers;
}): EndpointExit {
	if (input.call.kind === "mutation") {
		return Exit.succeed({
			kind: "success",
			callId: input.callId,
			output: input.output,
			status: input.status,
			headers: input.headers,
			revalidation: Option.none(),
		} as ApiEndpointSuccess<RuntimeApp>);
	}
	return Exit.succeed({
		kind: "success",
		callId: input.callId,
		output: input.output,
		status: input.status,
		headers: input.headers,
	} as ApiEndpointSuccess<RuntimeApp>);
}

function classifyResponse(
	ctx: ClientCtx,
	input: {
		readonly response: Response;
		readonly call: RawApiEndpointCall;
		readonly callId: ApiEndpointCallId;

		readonly sentRequestUrl: string;
		readonly cacheOnly: boolean;
		readonly watchedIntent: QueryTransport["redirectIntent"] | undefined;
		readonly apiVersion: string;
		readonly followed?: boolean;
		readonly scope: Scope.Closeable;
		readonly getInterruptedExitFn: () => EndpointExit | undefined;
		readonly refresh: MutationRefresh;
	},
): Effect.Effect<EndpointExit> {
	return Effect.gen(function* () {
		const { call } = input;
		if (checkScopeClosed(input.scope)) {
			return input.getInterruptedExitFn() ?? Exit.interrupt();
		}
		const decoded = yield* decodeEndpointResponse(input);
		if (checkScopeClosed(input.scope)) {
			return input.getInterruptedExitFn() ?? Exit.interrupt();
		}
		if (Exit.isFailure(decoded)) {
			return Exit.failCause(decoded.cause);
		}
		if (decoded.value.kind === "redirect") {
			if (input.cacheOnly) {
				return Exit.fail(
					new EndpointTransportError({
						callId: input.callId,
						phase: "sent",
						msg: "A cache-only request cannot start a navigation.",
						cause: decoded.value.href,
					}),
				);
			}
			return startRedirect(ctx, {
				...decoded.value,
				watchedIntent: input.watchedIntent,
				call,
				scope: input.scope,
				getInterruptedExitFn: input.getInterruptedExitFn,
				refresh: input.refresh,
			});
		}
		return createSuccessExit({ ...decoded.value, call });
	});
}

function startRedirect(
	ctx: ClientCtx,
	input: {
		readonly watchedIntent: QueryTransport["redirectIntent"] | undefined;
		readonly callId: ApiEndpointCallId;
		readonly href: string;
		readonly redirectStatus: RedirectStatus | undefined;
		readonly scope: Scope.Closeable;
		readonly getInterruptedExitFn: () => EndpointExit | undefined;
		readonly call: RawApiEndpointCall;
		readonly refresh: MutationRefresh;
	},
): EndpointExit {
	let ownsIntent = captureNavigationIntent(ctx);
	let resumePendingNavigation: (() => void) | undefined;
	let redirectRefresh: RedirectRefresh | undefined;
	const needsFreshRead =
		input.refresh.kind !== "none" &&
		checkNavigableOrigin(new URL(input.href), ctx.host.getCurrentHref());
	const redirectInput = {
		href: input.href,
		skipWorkIndicator: input.call.skipWorkIndicator === true,
		read: needsFreshRead ? ("own" as const) : ("shared" as const),
	};
	if (needsFreshRead) {
		const generation = ctx.decisions.generation;
		const afterSequence = ctx.decisions.sequence;
		const retired = retireWriteReads(
			ctx,
			input.refresh.kind === "evict" ? "deferred" : "redirect",
		);
		ownsIntent = retired.ownsIntent;
		resumePendingNavigation = retired.resumePendingNavigation;
		if (input.refresh.kind === "evict") {
			refreshActiveQueries(ctx, retired.retiredQueries);
			publishDeferredRefresh(ctx, input.call);
		} else {
			redirectRefresh = {
				generation,
				afterSequence,
				retiredQueries: retired.retiredQueries,
			};
		}
	}
	// The completed write still retires earlier reads. Callers can supersede
	// this endpoint or navigate elsewhere during release of those reads.
	if (checkScopeClosed(input.scope)) {
		resumePendingNavigation?.();
		for (const query of redirectRefresh?.retiredQueries.queries ?? []) {
			query.finishRetirement();
		}
		return input.getInterruptedExitFn() ?? Exit.interrupt();
	}
	function startIfCurrent(): Effect.Effect<NavResult, NavError> {
		// A passive subscription cannot replace a queued or newer navigation.
		const watched = input.watchedIntent;
		return ownsIntent() &&
			(watched === undefined ||
				(ctx.decisions.navigation.kind === "idle" &&
					watched === ctx.decisions.navigationIntent))
			? ctx.startRedirectNav(redirectInput)
			: Effect.succeed({ kind: "superseded" });
	}
	const lifecycle = getCoreState(ctx).lifecycle;
	let nav: Effect.Effect<NavResult, NavError>;
	if (lifecycle === "pre-boot" || lifecycle === "booting") {
		const redirect = ctx.runtime.forkInScope(
			ctx.scope,
			Effect.andThen(awaitReady(ctx), startIfCurrent),
		);
		nav = redirect === undefined ? Effect.interrupt : Fiber.join(redirect);
	} else {
		nav = startIfCurrent();
	}
	if (input.call.kind === "query") {
		return Exit.fail(
			new QueryRedirectedError({
				callId: input.callId,
				href: input.href,
				redirectStatus: input.redirectStatus,
				nav,
			}),
		);
	}
	const { refresh, call } = input;
	let revalidation = Option.none<RevalidationEffect>();
	if (needsFreshRead) {
		if (refresh.kind === "revalidate") {
			revalidation = Option.some(refresh.register(redirectRefresh));
		}
		// An accepted navigation owns the fresh read. Otherwise the previous
		// navigation or an outstanding refresh must resume after eviction.
		resumePendingNavigation?.();
	} else if (lifecycle === "ready") {
		// The host can refuse a departure. In that case the write still
		// requires a refresh of the mounted page and its watched queries.
		const response = ctx.runtime.forkInScope(
			ctx.scope,
			Effect.flatMap(Effect.exit(nav), (result): RevalidationEffect => {
				const departed =
					Exit.isSuccess(result) &&
					result.value.kind === "document-nav";
				if (!departed && refresh.kind === "revalidate") {
					return refresh.register();
				}
				deferWriteRefresh(
					ctx,
					call,
					departed ? "departed" : "preserve",
				);
				return Effect.succeed({ kind: "cancelled" });
			}),
		);
		if (refresh.kind === "revalidate") {
			revalidation = Option.some(
				response === undefined
					? Effect.interrupt
					: Fiber.join(response),
			);
		}
	} else {
		deferWriteRefresh(ctx, call, "preserve");
	}
	return Exit.succeed({
		kind: "redirect",
		callId: input.callId,
		href: input.href,
		redirectStatus: input.redirectStatus,
		nav,
		revalidation,
	} as ApiEndpointSuccess<RuntimeApp>);
}

/** End a subscription when either its consumer or the client closes.
 * Pull on demand so that a paused consumer never causes a read ahead. */
function subscribeInClientScope<A, E>(
	ctx: ClientCtx,
	openFn: () => Stream.Stream<A, E>,
): Stream.Stream<A, E> {
	return Stream.fromPull(
		Effect.gen(function* () {
			const { scope, close } = yield* Effect.acquireRelease(
				Effect.sync(() => createJoinableScope(ctx.runtime.taskScope)),
				(subscription, exit) => subscription.close(exit),
			);
			const run: EndpointRun = {
				endsWithGeneration: false,
				interrupt: () => {
					runCleanup(close(Exit.void));
					return undefined;
				},
			};
			yield* Scope.addFinalizer(
				scope,
				Effect.sync(() => {
					ctx.endpointRuns.delete(run);
				}),
			);
			if (
				checkScopeClosed(scope) ||
				ctx.decisions.lifecycle === "disposed"
			) {
				return yield* Effect.interrupt;
			}
			ctx.endpointRuns.add(run);
			const stream = openFn();
			const pull = yield* ctx.runtime.runTask(
				Scope.provide(Stream.toPull(stream), scope),
				scope,
			);
			return ctx.runtime.runTask(pull, scope);
		}),
	).pipe(Stream.scoped);
}

/** A long-lived feed belongs to its consuming scope and the mounted client.
 * It survives unrelated navigations and does not keep the work indicator on. */
export function createClientStreamOperations(
	ctx: ClientCtx,
	interceptFn?: (
		subscription: StreamSubscription,
		options?: ApiEndpointStreamOptions,
	) =>
		| Stream.Stream<
				ApiEndpointEvent<unknown>,
				ApiEndpointStreamError<unknown>
		  >
		| undefined,
) {
	return createStreamOperations<RuntimeApp>(
		(subscription, options) => {
			return (
				interceptFn?.(subscription, options) ??
				streamApiEndpointOnCtx(ctx, subscription, options)
			);
		},
		(openFn) => subscribeInClientScope(ctx, openFn),
	);
}

function streamApiEndpointOnCtx(
	ctx: ClientCtx,
	subscription: StreamSubscription,
	options?: ApiEndpointStreamOptions,
): Stream.Stream<ApiEndpointEvent<unknown>, ApiEndpointStreamError<unknown>> {
	const { call } = subscription;
	// A mutation that starts before boot must retire the first page proof
	// even if boot completes before the fiber opens the connection.
	const startedReady = getCoreState(ctx).lifecycle === "ready";
	return Stream.unwrap(
		Effect.gen(function* () {
			const scope = yield* Effect.scope;
			if (
				!(yield* awaitBootMetadata(ctx)) ||
				ctx.decisions.lifecycle === "disposed"
			) {
				return yield* Effect.interrupt;
			}
			let dispatch: "preparing" | "sent" | "complete" = "preparing";
			function refreshMutation(): void {
				if (
					call.kind !== "mutation" ||
					getCoreState(ctx).lifecycle === "disposed"
				) {
					return;
				}
				if (!startedReady || call.skipAutoRevalidate === true) {
					deferWriteRefresh(ctx, call, "preserve");
				} else {
					registerWriteRevalidation(ctx, {
						skipWorkIndicator: false,
						waiter: undefined,
					});
				}
			}
			yield* Scope.addFinalizer(
				scope,
				Effect.sync(() => {
					if (dispatch === "sent") {
						refreshMutation();
					}
				}),
			);
			return streamEndpoint(
				{
					getTargetFn: () => {
						return {
							...getBootMetadata(ctx),
							baseHref: ctx.host.getCurrentHref(),
						};
					},
					sendFn: (input) => {
						return sendPreparedRequest(ctx, {
							...input,
							onBeforeFetchFn: () => {
								if (
									checkScopeClosed(scope) ||
									!input.onBeforeFetchFn()
								) {
									return false;
								}
								dispatch = "sent";
								return true;
							},
							requestKind: input.followed ? "query" : call.kind,
						});
					},
					onCompleteFn: () => {
						dispatch = "complete";
						refreshMutation();
					},
				},
				subscription,
				options,
			);
		}),
	);
}
