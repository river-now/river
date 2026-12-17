import * as Cause from "effect/Cause";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Fiber from "effect/Fiber";
import * as Option from "effect/Option";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import * as Stream from "effect/Stream";
import { getErrorMsg } from "primitives-ts/error-msgs";
import type { RedirectStatus } from "../protocol/contract.ts";
import { HTTP_PROTOCOL } from "../protocol/contract.ts";
import {
	activeTokens,
	encodeTokenHeader,
	invalidateMountedRecords,
	readUnaffectedTokens,
} from "./coherence.ts";
import { streamEndpoint } from "./endpoint-stream.ts";
import type {
	ApiEndpointEvent,
	ApiEndpointStreamError,
	ApiEndpointStreamOptions,
} from "./endpoint-stream.ts";
import type { BuiltRequest } from "./endpoint-transport.ts";
export type { BuiltRequest } from "./endpoint-transport.ts";
import { createRandomId } from "../random-id.ts";
import {
	awaitBootMetadata,
	awaitReady,
	getBootMetadata,
} from "./boot-metadata.ts";
import type { ClientCtx, EndpointInterruption, EndpointRun } from "./ctx.ts";
import {
	decodeEndpointResponse,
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
import { evictQueryCache } from "./queries.ts";
import { registerWriteRevalidation } from "./revalidation.ts";
import { retireAllRouteCache } from "./route-cache.ts";
import { checkScopeClosed, closeScope } from "./runtime.ts";
import { getCoreState, updateState } from "./state.ts";
import { checkNavigableOrigin } from "./targets.ts";
import type {
	ApiEndpointCallId,
	ApiEndpointSettlement,
	ApiEndpointSuccess,
	NavResult,
	RevalidationResult,
} from "./types.ts";

/*
The generated types restrict endpoint calls to declared combinations of kind,
method, and pattern. Mutations that start after the first commit schedule
revalidation on success. With coherence enabled, Vorma also revalidates if
a mutation fails or is cancelled after dispatch because it may have committed.
The application can opt out for a call with `skipAutoRevalidate`.
Calls require a matching protocol and endpoint contract across builds.

An initial client loader can await an endpoint call, so calls can start as
soon as boot reads the document's build ID. Before the first commit, there is
no page to revalidate. Mutations that start during boot only evict cached
results after dispatch. An in-app redirect waits until the first commit.
*/

type MutationRefresh =
	| { readonly kind: "none" }
	| { readonly kind: "evict" }
	| {
			readonly kind: "revalidate";
			readonly register: (afterSequence?: number) => RevalidationEffect;
	  };

type EndpointExit = Exit.Exit<
	ApiEndpointSuccess<RuntimeApp>,
	ApiEndpointError<RuntimeApp>
>;
type RevalidationEffect = Effect.Effect<RevalidationResult, RevalidationError>;

function retirePageData(ctx: ClientCtx): void {
	invalidateMountedRecords(ctx);
	retireAllRouteCache(ctx);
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
	call: RawApiEndpointCall,
	options: {
		readonly endsWithGeneration: boolean;
		readonly onStart?: (callId: ApiEndpointCallId) => void;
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
		const callId = createRandomId() as ApiEndpointCallId;
		options.onStart?.(callId);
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

		function getInterruptedExit(): EndpointExit | undefined {
			if (callState.kind !== "interrupted") {
				return undefined;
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
			call.kind !== "mutation" || call.skipAutoRevalidate === true
				? { kind: "none" }
				: lifecycleAtCall === "ready"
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
				skipWorkIndicator: call.skipWorkIndicator === true,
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
			afterSequence?: number,
		): RevalidationEffect {
			if (revalidationState.kind === "registered") {
				return revalidationState.effect;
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
				...(afterSequence === undefined ? {} : { afterSequence }),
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
				refresh.kind !== "none" &&
				(refresh.kind === "evict" ||
					getCoreState(ctx).frame?.coherence !== undefined ||
					submitted !== undefined)
			) {
				// Losing the response (including local cancellation) does not
				// establish rollback. Never apply a partial invalidation here.
				unaffectedTokens = undefined;
				if (
					refresh.kind === "revalidate" &&
					getCoreState(ctx).lifecycle === "ready"
				) {
					refresh.register();
				} else {
					evictQueryCache(ctx);
					retirePageData(ctx);
				}
			}
			if (
				Exit.isSuccess(exit) &&
				wasDispatched &&
				refresh.kind !== "none"
			) {
				const isLeavingApplication =
					exit.value.kind === "redirect" &&
					!checkNavigableOrigin(
						new URL(exit.value.href),
						ctx.host.getCurrentHref(),
					);
				if (refresh.kind === "evict") {
					// Startup calls must not automatically run initial loaders again.
					// Still discard answers read before the mutation settled. A local
					// redirect already retired route caches before its own page read.
					evictQueryCache(ctx);
					if (
						exit.value.kind !== "redirect" ||
						isLeavingApplication
					) {
						retirePageData(ctx);
					}
				} else if (getCoreState(ctx).lifecycle === "ready") {
					const revalidationEffect = isLeavingApplication
						? Effect.succeed<RevalidationResult>({
								kind: "cancelled",
							})
						: refresh.register();
					settled = Exit.succeed({
						...exit.value,
						revalidation: Option.some(revalidationEffect),
					} as ApiEndpointSuccess<RuntimeApp>);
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
					...(submitted === undefined
						? {}
						: { redirect: HTTP_PROTOCOL.fetch.redirect.error }),
					requestKind: call.kind,
					callId,
					onBeforeFetch: () => {
						if (callState.kind !== "preparing") {
							return false;
						}
						callState = { kind: "dispatched" };
						setCallState(ctx, callId, { phase: "sent" });
						return true;
					},
				});
				if (sent.kind !== "ok") {
					return (
						getInterruptedExit() ??
						toTransportFailureExit(sent.cause)
					);
				}
				const classified = yield* classifyResponse(ctx, {
					response: sent.response,
					call,
					callId,

					sentRequestUrl: sent.request.url,
					scope,
					getInterruptedExitFn: getInterruptedExit,
					refresh,
				});
				if (
					submitted !== undefined &&
					Exit.isSuccess(classified) &&
					classified.value.kind === "success" &&
					!sent.response.redirected &&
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
		readonly scope: Scope.Closeable;
		readonly getInterruptedExitFn: () => EndpointExit | undefined;
		readonly refresh: MutationRefresh;
	},
): Effect.Effect<EndpointExit> {
	return Effect.gen(function* () {
		const { response, call, callId } = input;
		if (checkScopeClosed(input.scope)) {
			return input.getInterruptedExitFn() ?? Exit.interrupt();
		}
		const decoded = yield* decodeEndpointResponse({
			response,
			callId,
			apiVersion: getBootMetadata(ctx).apiVersion,
			sentRequestUrl: input.sentRequestUrl,
		});
		if (checkScopeClosed(input.scope)) {
			return input.getInterruptedExitFn() ?? Exit.interrupt();
		}
		if (Exit.isFailure(decoded)) {
			return Exit.failCause(decoded.cause);
		}
		if (decoded.value.kind === "redirect") {
			return startRedirect(ctx, {
				...decoded.value,
				call,
				refresh: input.refresh,
			});
		}
		return createSuccessExit({ ...decoded.value, call });
	});
}

function startRedirect(
	ctx: ClientCtx,
	input: {
		readonly callId: ApiEndpointCallId;
		readonly href: string;
		readonly redirectStatus: RedirectStatus | undefined;
		readonly call: RawApiEndpointCall;
		readonly refresh: MutationRefresh;
	},
): EndpointExit {
	const sequenceBeforeRead = ctx.lastSequence;
	const needsFreshRead =
		input.refresh.kind !== "none" &&
		checkNavigableOrigin(new URL(input.href), ctx.host.getCurrentHref());
	const redirectInput = {
		href: input.href,
		skipWorkIndicator: input.call.skipWorkIndicator === true,
		read: needsFreshRead ? ("own" as const) : ("shared" as const),
	};
	if (needsFreshRead) {
		evictQueryCache(ctx);
		retirePageData(ctx);
	}
	const lifecycle = getCoreState(ctx).lifecycle;
	let nav: Effect.Effect<NavResult, NavError>;
	if (lifecycle === "pre-boot" || lifecycle === "booting") {
		const redirect = ctx.runtime.forkInScope(
			ctx.scope,
			Effect.andThen(awaitReady(ctx), () =>
				ctx.startRedirectNav(redirectInput),
			),
		);
		nav = redirect === undefined ? Effect.interrupt : Fiber.join(redirect);
	} else {
		nav = ctx.startRedirectNav(redirectInput);
	}
	if (needsFreshRead && input.refresh.kind === "revalidate") {
		input.refresh.register(sequenceBeforeRead);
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
	return Exit.succeed({
		kind: "redirect",
		callId: input.callId,
		href: input.href,
		redirectStatus: input.redirectStatus,
		nav,
		revalidation: Option.none(),
	} as ApiEndpointSuccess<RuntimeApp>);
}

/** A long-lived feed belongs to its consuming scope and the mounted client.
 * It survives unrelated navigations and does not keep the work indicator on. */
export function streamApiEndpointOnCtx(
	ctx: ClientCtx,
	call: RawApiEndpointCall,
	options?: ApiEndpointStreamOptions,
): Stream.Stream<ApiEndpointEvent<unknown>, ApiEndpointStreamError<unknown>> {
	return Stream.fromPull(
		Effect.gen(function* () {
			const startedReady = getCoreState(ctx).lifecycle === "ready";
			if (!(yield* awaitBootMetadata(ctx))) {
				return yield* Effect.interrupt;
			}
			// Both owners can retire the transport while a downstream consumer
			// is paused. A background merge would read ahead of that consumer.
			const scope = yield* Effect.acquireRelease(
				Effect.sync(() => Scope.forkUnsafe(ctx.scope, "sequential")),
				(lifetime, exit) => Scope.close(lifetime, exit),
			);
			const run: EndpointRun = {
				endsWithGeneration: false,
				interrupt: () => {
					closeScope(scope);
					return undefined;
				},
			};
			yield* Scope.addFinalizer(
				scope,
				Effect.sync(() => {
					ctx.endpointRuns.delete(run);
				}),
			);
			if (getCoreState(ctx).lifecycle === "disposed") {
				return yield* Effect.interrupt;
			}
			ctx.endpointRuns.add(run);
			let dispatch: "preparing" | "sent" | "complete" = "preparing";
			function refreshMutation(): void {
				if (
					call.kind !== "mutation" ||
					call.skipAutoRevalidate ||
					getCoreState(ctx).lifecycle === "disposed"
				) {
					return;
				}
				if (!startedReady) {
					evictQueryCache(ctx);
					retirePageData(ctx);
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
					if (
						dispatch === "sent" &&
						(!startedReady ||
							getCoreState(ctx).frame?.coherence !== undefined)
					) {
						refreshMutation();
					}
				}),
			);
			const stream = streamEndpoint(
				{
					...getBootMetadata(ctx),
					baseHref: ctx.host.getCurrentHref(),
					sendFn: (input) => {
						return sendPreparedRequest(ctx, {
							...input,
							onBeforeFetch: () => {
								if (!input.onBeforeFetch()) {
									return false;
								}
								dispatch = "sent";
								return true;
							},
							requestKind: call.kind,
						});
					},
					onCompleteFn: () => {
						dispatch = "complete";
						refreshMutation();
					},
				},
				call,
				options,
			);
			const pull = yield* Scope.provide(Stream.toPull(stream), scope);
			return Effect.suspend(() => {
				if (checkScopeClosed(scope)) {
					return Effect.interrupt;
				}
				return Effect.flatMap(
					Effect.forkIn(pull, scope, { startImmediately: true }),
					Fiber.join,
				);
			});
		}),
	).pipe(Stream.scoped);
}
