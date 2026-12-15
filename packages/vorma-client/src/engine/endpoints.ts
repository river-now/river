import * as Cause from "effect/Cause";
import * as Data from "effect/Data";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Fiber from "effect/Fiber";
import * as Option from "effect/Option";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import {
	FETCH_MODE_NO_CORS,
	withRequestFields,
} from "primitives-ts/__internal";
import { getErrorMsg } from "primitives-ts/error-msgs";
import type { FormFields } from "primitives-ts/http/form-data";
import { createFormData } from "primitives-ts/http/form-data";
import type { RedirectStatus } from "../protocol/contract.ts";
import { HTTP_PROTOCOL } from "../protocol/contract.ts";
import type { HrefSearch } from "../protocol/href.ts";
import { buildHref } from "../protocol/href.ts";
import { checkWellFormedUnicode } from "../protocol/path.ts";
import { checkPlainObject } from "../protocol/search.ts";
import { readEndpointFailureEnvelope } from "../protocol/wire.ts";
import { createRandomId } from "../random-id.ts";
import {
	awaitBootMetadata,
	awaitReady,
	getBootMetadata,
} from "./boot-metadata.ts";
import type { ClientCtx, EndpointInterruption, EndpointRun } from "./ctx.ts";
import type {
	ApiEndpointError,
	NavError,
	RevalidationError,
} from "./errors.ts";
import {
	BuildSkewError,
	DeclaredEndpointError,
	EndpointRejectedError,
	EndpointSupersededError,
	EndpointTransportError,
	InvalidEndpointInputError,
	QueryRedirectedError,
	UndeclaredEndpointError,
} from "./errors.ts";
import { publishEvent } from "./events.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type { RawApiEndpointCall } from "./generated-types.ts";
import {
	readClientRedirect,
	readResponseText,
	responseMediaType,
	sendPreparedRequest,
} from "./http-transport.ts";
import { evictQueryCache } from "./queries.ts";
import { registerRevalidationDemand } from "./revalidation.ts";
import { retireAllRouteCache } from "./route-cache.ts";
import { checkScopeClosed, closeScope } from "./runtime.ts";
import { getCoreState, reportBuildSkew, updateState } from "./state.ts";
import {
	checkNavigableOrigin,
	readDestination,
	resolveHttpRedirectUrl,
} from "./targets.ts";
import type {
	ApiEndpointCallId,
	ApiEndpointSettlement,
	ApiEndpointSuccess,
	BuildSkew,
	NavResult,
	RevalidationResult,
} from "./types.ts";

/*
The generated types restrict endpoint calls to declared combinations of kind,
method, and pattern. A successful mutation started after the first
commit schedules revalidation unless the application sets `skipAutoRevalidate`.
This applies across builds. If the server refuses the
call for build skew, the mutation fails.

An initial client loader can await an endpoint call, so calls can start as
soon as boot reads the document's build ID. Before the first commit, there is
no page to revalidate. An in-app redirect waits until that commit.
*/

const REQUEST_HEADERS = HTTP_PROTOCOL.requestHeaders;
const RESPONSE_HEADERS = HTTP_PROTOCOL.responseHeaders;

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

/**
 * Writes a form's string entries directly as query pairs for a `GET` or `HEAD`
 * call. A file entry is an error because a URL query cannot carry binary files.
 */
function writeFormQuery(input: {
	readonly form: FormData;
	readonly method: string;
}): Result.Result<string, string> {
	const params = new URLSearchParams();
	for (const [name, value] of input.form.entries()) {
		if (typeof value !== "string") {
			return Result.fail(
				`The form field ${JSON.stringify(name)} holds a file, which a ${input.method} request cannot carry.`,
			);
		}
		params.append(name, value);
	}
	return Result.succeed(params.toString());
}

export type BuiltRequest = {
	readonly request: Request;
	readonly options: Readonly<Record<string, unknown>>;
	readonly href: string;
	/** A text that identifies the request's body, for sharing; undefined when the body cannot be compared. */
	readonly bodyKey: string | undefined;
};

// Preserve JSON.stringify's property order and explicit toJSON conversions.
// A missing optional property may be omitted. Silently sending null for a
// malformed number or array item could change what a mutation writes.
class InvalidJsonField extends TypeError {}

function validateJsonField(
	this: unknown,
	key: string,
	value: unknown,
): unknown {
	if (
		Result.isFailure(checkWellFormedUnicode(key)) ||
		(typeof value === "string" &&
			Result.isFailure(checkWellFormedUnicode(value))) ||
		(typeof value === "number" && !Number.isFinite(value)) ||
		(value === undefined && Array.isArray(this)) ||
		typeof value === "function" ||
		typeof value === "symbol" ||
		typeof value === "bigint" ||
		(typeof value === "object" &&
			value !== null &&
			!Array.isArray(value) &&
			!checkPlainObject(value) &&
			!(value instanceof Data.Class))
	) {
		throw new InvalidJsonField(
			key === ""
				? "Invalid JSON value at the input root."
				: `Invalid JSON value for field ${JSON.stringify(key)}.`,
		);
	}
	return value;
}

/** Builds the request for a call, or says why its input cannot be sent. */
export function buildEndpointRequest(
	ctx: ClientCtx,
	call: RawApiEndpointCall,
): Result.Result<BuiltRequest, string> {
	const metadata = getBootMetadata(ctx);
	const method = call.method.toUpperCase();
	const shouldCarryInputInSearch = method === "GET" || method === "HEAD";
	let search: HrefSearch = { kind: "none" };
	let body: BodyInit | undefined;
	let bodyKey: string | undefined;
	let jsonBody = false;
	const { formInput, input: explicitInput } = call;
	if (explicitInput !== undefined && formInput !== undefined) {
		return Result.fail("Supply either input or formInput, never both.");
	}
	if (
		formInput !== undefined &&
		(typeof formInput !== "object" || formInput === null)
	) {
		return Result.fail(
			"The form input must be an object of the form's fields or a FormData.",
		);
	}
	let input = formInput === undefined ? explicitInput : formInput;
	if (formInput !== undefined && !(formInput instanceof FormData)) {
		const converted = createFormData(formInput as FormFields);
		if (Result.isFailure(converted)) {
			return Result.fail(
				"The form input contains a value that cannot be sent as a form field.",
			);
		}
		input = converted.success;
	}
	if (input instanceof FormData) {
		if (shouldCarryInputInSearch) {
			const query = writeFormQuery({ form: input, method });
			if (Result.isFailure(query)) {
				return Result.fail(query.failure);
			}
			search = { kind: "query-text", text: query.success };
		} else {
			body = input;
		}
	} else if (shouldCarryInputInSearch) {
		search = { kind: "input", input };
	} else if (input !== undefined) {
		const generic = "The input cannot be written as JSON.";
		const text = Result.try({
			try: () => JSON.stringify(input, validateJsonField),
			catch: (error) =>
				error instanceof InvalidJsonField ? error.message : generic,
		});
		if (Result.isFailure(text)) {
			return Result.fail(text.failure);
		}
		if (typeof text.success !== "string") {
			return Result.fail(generic);
		}
		body = text.success;
		bodyKey = text.success;
		jsonBody = true;
	}
	const href = buildHref({
		kind: "endpoint",
		pattern: call.pattern,
		params: call.params,
		splatValues: call.splatValues,
		search,
	});
	if (Result.isFailure(href)) {
		return Result.fail(href.failure.msg);
	}
	const url = new URL(href.success, ctx.host.getCurrentHref());
	const parsed = Result.try(() => {
		const options: RequestInit | undefined = call.requestOptions;
		if (
			options !== undefined &&
			(options.method !== undefined ||
				options.body !== undefined ||
				options.signal !== undefined)
		) {
			throw new TypeError(
				"Endpoint requestOptions must omit method, body, and signal.",
			);
		}
		return { options, headers: new Headers(options?.headers) };
	});
	if (Result.isFailure(parsed)) {
		return Result.fail(
			getErrorMsg(parsed.failure) ??
				"The request options cannot be read.",
		);
	}
	const { headers, options } = parsed.success;
	if (body instanceof FormData && headers.has(REQUEST_HEADERS.contentType)) {
		return Result.fail(
			"A call with form input must not set the content-type header because the browser writes that header with the boundary of the form's parts.",
		);
	}
	headers.set(REQUEST_HEADERS.accept, HTTP_PROTOCOL.mediaTypes.json);
	headers.set(REQUEST_HEADERS.clientBuildId, metadata.clientBuildId);
	headers.set(
		REQUEST_HEADERS.clientAcceptsRedirect,
		HTTP_PROTOCOL.headerFlagValue,
	);
	if (jsonBody && !headers.has(REQUEST_HEADERS.contentType)) {
		headers.set(REQUEST_HEADERS.contentType, HTTP_PROTOCOL.mediaTypes.json);
	}
	// Cache the same option values that Fetch receives, even for inherited
	// getters. Reading them again can produce a different request identity.
	const observed: Record<string, unknown> = Object.create(null);
	const built = Result.try(() => {
		return new Request(
			url,
			withRequestFields({
				options,
				fields: {
					method,
					headers,
					body: body ?? null,
					signal: null,
				},
				onOptionReadFn(key, value) {
					if (typeof key === "string" && value !== undefined) {
						observed[key] = value;
					}
				},
			}),
		);
	});
	if (Result.isFailure(built)) {
		return Result.fail(
			getErrorMsg(built.failure) ?? "The request cannot be built.",
		);
	}
	if (built.success.mode === FETCH_MODE_NO_CORS) {
		return Result.fail(
			"The endpoint request mode prevents Fetch from sending Vorma headers.",
		);
	}
	return Result.succeed({
		request: built.success,
		options: observed,
		href: url.href,
		bodyKey,
	});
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
			registerRevalidationDemand(ctx, {
				immediate: true,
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
						retireAllRouteCache(ctx);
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
				const sent = yield* sendPreparedRequest(ctx, {
					request: built.success.request,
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
				return yield* classifyResponse(ctx, {
					response: sent.response,
					call,
					callId,
					requestHref: built.success.href,
					sentRequestUrl: sent.request.url,
					scope,
					getInterruptedExitFn: getInterruptedExit,
					refresh,
				});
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
		readonly requestHref: string;
		readonly sentRequestUrl: string;
		readonly scope: Scope.Closeable;
		readonly getInterruptedExitFn: () => EndpointExit | undefined;
		readonly refresh: MutationRefresh;
	},
): Effect.Effect<EndpointExit> {
	return Effect.gen(function* () {
		const { response, call, callId } = input;
		const responseUrl =
			response.url === "" ? input.requestHref : response.url;
		if (checkScopeClosed(input.scope)) {
			return input.getInterruptedExitFn() ?? Exit.interrupt();
		}
		const serverBuildId = response.headers.get(
			RESPONSE_HEADERS.clientBuildId,
		);
		const responseMeta = {
			status: response.status,
			headers: response.headers,
		};
		if (response.status === 304) {
			return Exit.fail(
				new EndpointTransportError({
					phase: "sent",
					callId,
					msg: "The endpoint answered 304 Not Modified to a conditional request header, such as If-None-Match, that application code set. Endpoint calls do not support conditional request headers.",
					cause: new Error("The endpoint answered 304 Not Modified."),
				}),
			);
		}
		if (
			response.redirected &&
			(serverBuildId === null ||
				responseMediaType(response.headers) ===
					HTTP_PROTOCOL.mediaTypes.html)
		) {
			return startRedirect(ctx, {
				callId,
				href: responseUrl,
				redirectStatus: undefined,
				call,
				refresh: input.refresh,
			});
		}
		if (response.headers.get(RESPONSE_HEADERS.buildSkew) !== null) {
			const skew: BuildSkew = {
				clientBuildId: getBootMetadata(ctx).clientBuildId,
				serverBuildId: serverBuildId ?? undefined,
				requestedHref: readDestination(new URL(input.requestHref)),
				requestKind: call.kind,
				status: response.status,
			};
			reportBuildSkew(ctx, skew);
			return Exit.fail(
				new BuildSkewError({
					callId,
					skew,
				}),
			);
		}
		if (serverBuildId === null) {
			return Exit.fail(
				new EndpointTransportError({
					phase: "sent",
					callId,
					msg: "The response is not Vorma's.",
					cause: new Error("The response names no Vorma build."),
				}),
			);
		}
		if (serverBuildId !== getBootMetadata(ctx).clientBuildId) {
			reportBuildSkew(ctx, {
				clientBuildId: getBootMetadata(ctx).clientBuildId,
				serverBuildId,
				requestedHref: readDestination(new URL(input.requestHref)),
				requestKind: call.kind,
				status: response.status,
			});
		}
		const redirect = readClientRedirect(response.headers);
		if (redirect.kind === "invalid") {
			return Exit.fail(
				new EndpointTransportError({
					phase: "sent",
					callId,
					msg: "The redirect response is malformed.",
					cause: redirect.error,
				}),
			);
		}
		if (redirect.kind === "redirect") {
			const target = resolveHttpRedirectUrl({
				location: redirect.location,
				baseUrl: responseUrl,
				fragmentSourceHref: input.sentRequestUrl,
			});
			if (Result.isFailure(target)) {
				return Exit.fail(
					new EndpointTransportError({
						phase: "sent",
						callId,
						msg: "The redirect response is malformed.",
						cause: target.failure,
					}),
				);
			}
			return startRedirect(ctx, {
				callId,
				href: target.success.href,
				redirectStatus: redirect.status,
				call,
				refresh: input.refresh,
			});
		}
		const body = yield* readResponseText(response);
		if (body.kind !== "ok") {
			return (
				input.getInterruptedExitFn() ??
				Exit.fail(
					new EndpointTransportError({
						phase: "sent",
						callId,
						msg: "The response body could not be read.",
						cause: body.cause,
					}),
				)
			);
		}
		if (response.status < 200 || response.status >= 300) {
			const parsed = Result.try(() => JSON.parse(body.text) as unknown);
			const envelope = Result.isSuccess(parsed)
				? readEndpointFailureEnvelope(parsed.success)
				: parsed;
			if (
				Result.isFailure(envelope) ||
				envelope.success.status !== response.status
			) {
				return Exit.fail(
					new EndpointTransportError({
						phase: "sent",
						callId,
						msg: "The failure response does not match its status.",
						cause: Result.isFailure(envelope)
							? envelope.failure
							: envelope.success,
					}),
				);
			}
			const failure = envelope.success;
			switch (failure.kind) {
				case "declared-error":
					return Exit.fail(
						new DeclaredEndpointError({
							callId,
							declaredError: failure.declaredError,
							...responseMeta,
						}),
					);
				case "rejection":
					return Exit.fail(
						new EndpointRejectedError({
							callId,
							clientMsg: failure.clientMsg,
							...responseMeta,
						}),
					);
				case "undeclared-failure":
					return Exit.fail(
						new UndeclaredEndpointError({
							callId,
							...responseMeta,
						}),
					);
			}
		}
		if (response.headers.get(RESPONSE_HEADERS.noOutput) !== null) {
			return body.text === ""
				? createSuccessExit({
						call,
						callId,
						output: undefined,
						...responseMeta,
					})
				: Exit.fail(
						new EndpointTransportError({
							phase: "sent",
							callId,
							msg: "A response without output has a body.",
							cause: new Error(
								"The response has a body and the no-output header.",
							),
						}),
					);
		}
		const output = Result.try(() => JSON.parse(body.text) as unknown);
		return Result.isSuccess(output)
			? createSuccessExit({
					call,
					callId,
					output: output.success,
					...responseMeta,
				})
			: Exit.fail(
					new EndpointTransportError({
						phase: "sent",
						callId,
						msg: "The response body is not JSON.",
						cause: output.failure,
					}),
				);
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
		retireAllRouteCache(ctx);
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
