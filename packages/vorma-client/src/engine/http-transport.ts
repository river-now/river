import * as Cause from "effect/Cause";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import type * as Scope from "effect/Scope";
import {
	FETCH_MODE_NO_CORS,
	FETCH_CACHE_NO_STORE,
	HTTP_HEADER_LAST_EVENT_ID,
	SSE_MEDIA_TYPE,
} from "primitives-ts/__internal";
import { fetchScoped } from "primitives-ts/http/fetch";
import type { RedirectStatus } from "../protocol/contract.ts";
import { HTTP_PROTOCOL } from "../protocol/contract.ts";
import type { PayloadReadError } from "../protocol/wire.ts";
import { readRedirectStatus } from "../protocol/wire.ts";
import type { ClientCtx } from "./ctx.ts";
import type { ApiEndpointCallId, RequestKind } from "./types.ts";

const RESPONSE_HEADERS = HTTP_PROTOCOL.responseHeaders;

/** A media type is case-insensitive and excludes any parameters. */
export function responseMediaType(headers: Headers): string {
	return (
		headers
			.get(RESPONSE_HEADERS.contentType)
			?.split(";", 1)[0]
			?.trim()
			.toLowerCase() ?? ""
	);
}

export type PreparedRequestResult =
	| {
			readonly kind: "ok";
			readonly request: Request;
			readonly response: Response;
	  }
	| { readonly kind: "failed"; readonly cause: unknown };

/**
 * Runs optional application request preparation and sends the resulting request
 * inside the caller's `Scope` via `fetchScoped`. Closing the scope or
 * interrupting the fiber aborts both the fetch request and subsequent response
 * body reads.
 */
export function sendPreparedRequest(
	ctx: ClientCtx,
	input: {
		readonly request: Request;
		readonly requestKind: RequestKind;
		readonly callId: ApiEndpointCallId | undefined;
		readonly liveBody?: string;
		readonly redirect?: RequestRedirect;
		readonly onBeforeFetch?: () => boolean;
	},
): Effect.Effect<PreparedRequestResult, never, Scope.Scope> {
	return Effect.gen(function* () {
		let request = input.request;
		const headers = HTTP_PROTOCOL.requestHeaders;
		const coherence = request.headers.get(headers.coherence);
		const clientBuildId = request.headers.get(headers.clientBuildId);
		const apiVersion = request.headers.get(
			HTTP_PROTOCOL.requestHeaders.apiVersion,
		);
		const contractVersion = request.headers.get(
			HTTP_PROTOCOL.requestHeaders.contractVersion,
		);
		const page =
			contractVersion === null
				? undefined
				: {
						request,
						contractVersion,
						runtimeVersion: request.headers.get(
							HTTP_PROTOCOL.requestHeaders.runtimeVersion,
						),
					};
		const stream =
			request.headers.get(HTTP_PROTOCOL.requestHeaders.accept) ===
			SSE_MEDIA_TYPE
				? {
						lastEventId: request.headers.get(
							HTTP_HEADER_LAST_EVENT_ID,
						),
					}
				: undefined;
		const prepare = ctx.options.prepareRequestFn;
		if (prepare !== undefined) {
			const prepared = yield* Effect.exit(
				Effect.suspend(() => {
					return ctx.runtime.provideServices(
						prepare({
							request,
							requestKind: input.requestKind,
							callId: input.callId,
						}),
					);
				}),
			);
			if (Exit.isFailure(prepared)) {
				if (Cause.hasInterruptsOnly(prepared.cause)) {
					return yield* Effect.interrupt;
				}
				return {
					kind: "failed",
					cause: Cause.squash(prepared.cause),
				};
			}
			request = prepared.value;
			if (request.mode === FETCH_MODE_NO_CORS) {
				return {
					kind: "failed",
					cause: new TypeError(
						"The prepared request mode prevents Fetch from sending Vorma headers.",
					),
				};
			}
		}
		// Indices in the answer refer to the exact snapshot we submitted.
		// Never let preparation reorder that snapshot or forward it elsewhere.
		if (
			request.headers.get(headers.coherence) !== coherence ||
			(coherence !== null &&
				(request.method !== input.request.method ||
					new URL(request.url).origin !==
						new URL(input.request.url).origin ||
					request.headers.get(headers.clientBuildId) !==
						clientBuildId)) ||
			(input.liveBody !== undefined &&
				(request.url !== input.request.url ||
					request.headers.get(headers.contentType) !==
						HTTP_PROTOCOL.mediaTypes.json))
		) {
			return {
				kind: "failed",
				cause: new TypeError(
					"Request preparation changed the Vorma coherence contract.",
				),
			};
		}
		const liveBody = input.liveBody;
		if (liveBody !== undefined) {
			const prepared = Result.try(() => {
				return new Request(request, {
					method: HTTP_PROTOCOL.coherence.live.method,
					body: liveBody,
				});
			});
			if (Result.isFailure(prepared)) {
				return { kind: "failed", cause: prepared.failure };
			}
			request = prepared.success;
		}
		return yield* sendScopedRequest({
			...input,
			request,
			apiVersion,
			page,
			stream,
			fetchFn: (outgoing) => ctx.host.fetch(outgoing),
		});
	});
}

/** Own the response body for the caller's entire scope. Check the final
 * request after application hooks, immediately before dispatch. */
export function sendScopedRequest(input: {
	readonly request: Request;
	readonly apiVersion: string | null;
	readonly page?:
		| {
				readonly request: Request;
				readonly contractVersion: string;
				readonly runtimeVersion: string | null;
		  }
		| undefined;
	readonly stream?: { readonly lastEventId: string | null } | undefined;
	readonly fetchFn: (request: Request) => Promise<Response>;
	readonly redirect?: RequestRedirect;
	readonly onBeforeFetch?: () => boolean;
}): Effect.Effect<PreparedRequestResult, never, Scope.Scope> {
	return Effect.gen(function* () {
		const { request } = input;
		const sent = yield* Effect.exit(
			fetchScoped({
				request,
				fetchFn: (outgoing) => {
					if (
						input.stream &&
						(outgoing.headers.get(
							HTTP_PROTOCOL.requestHeaders.accept,
						) !== SSE_MEDIA_TYPE ||
							outgoing.headers.get(HTTP_HEADER_LAST_EVENT_ID) !==
								input.stream.lastEventId ||
							outgoing.redirect !==
								HTTP_PROTOCOL.fetch.redirect.error ||
							outgoing.cache !== FETCH_CACHE_NO_STORE)
					) {
						return Promise.reject(
							new TypeError(
								"Request preparation changed the event stream cursor or delivery options.",
							),
						);
					}
					const page = input.page;
					if (
						page &&
						(outgoing.headers.get(
							HTTP_PROTOCOL.requestHeaders.contractVersion,
						) !== page.contractVersion ||
							outgoing.headers.get(
								HTTP_PROTOCOL.requestHeaders.runtimeVersion,
							) !== page.runtimeVersion ||
							outgoing.headers.get(
								HTTP_PROTOCOL.requestHeaders.protocolVersion,
							) !== HTTP_PROTOCOL.version ||
							outgoing.headers.has(
								HTTP_PROTOCOL.requestHeaders.apiVersion,
							) ||
							outgoing.method !== page.request.method ||
							[
								HTTP_PROTOCOL.queryKeys.assetPreload,
								HTTP_PROTOCOL.queryKeys.viewPayload,
							].some((key) => {
								const expected = new URL(
									page.request.url,
								).searchParams.getAll(key);
								const actual = new URL(
									outgoing.url,
								).searchParams.getAll(key);
								return (
									expected.length !== actual.length ||
									expected.some(
										(value, index) =>
											value !== actual[index],
									)
								);
							}))
					) {
						return Promise.reject(
							new TypeError(
								"Request preparation changed the Vorma page protocol headers.",
							),
						);
					}
					if (
						input.apiVersion !== null &&
						(outgoing.headers.has(
							HTTP_PROTOCOL.requestHeaders.contractVersion,
						) ||
							outgoing.headers.has(
								HTTP_PROTOCOL.requestHeaders.runtimeVersion,
							) ||
							outgoing.headers.get(
								HTTP_PROTOCOL.requestHeaders.apiVersion,
							) !== input.apiVersion ||
							outgoing.headers.get(
								HTTP_PROTOCOL.requestHeaders.protocolVersion,
							) !== HTTP_PROTOCOL.version ||
							outgoing.headers.get(
								HTTP_PROTOCOL.requestHeaders
									.clientAcceptsRedirect,
							) !== HTTP_PROTOCOL.headerFlagValue)
					) {
						return Promise.reject(
							new TypeError(
								"Request preparation changed the Vorma API protocol headers.",
							),
						);
					}
					// Request construction and preflight cancellation can fail
					// before Vorma hands a mutation to the host.
					if (input.onBeforeFetch?.() === false) {
						return Promise.reject(
							new DOMException("Call cancelled", "AbortError"),
						);
					}
					return input.fetchFn(outgoing);
				},
				...(input.redirect === undefined
					? {}
					: { options: { redirect: input.redirect } }),
			}),
		);
		if (Exit.isFailure(sent)) {
			if (Cause.hasInterruptsOnly(sent.cause)) {
				return yield* Effect.interrupt;
			}
			const error = Cause.findError(sent.cause);
			return {
				kind: "failed",
				cause:
					error._tag === "Success"
						? error.success.cause
						: Cause.squash(sent.cause),
			};
		}
		const response = sent.value;
		// A custom Fetch host can return a stream independent of the request's
		// signal. Relinquish unread replies on redirects and admission failures.
		yield* Effect.addFinalizer(() => {
			return Effect.sync(() => {
				if (!response.bodyUsed && !response.body?.locked) {
					void response.body?.cancel().catch(() => undefined);
				}
			});
		});
		return { kind: "ok", request, response };
	});
}

export type ResponseTextResult =
	| { readonly kind: "ok"; readonly text: string }
	| { readonly kind: "failed"; readonly cause: unknown };

/** Reads a response body as text; fiber interruption exits immediately and aborts the scoped fetch. */
export function readResponseText(
	response: Response,
): Effect.Effect<ResponseTextResult> {
	return Effect.tryPromise({
		try: () => response.text(),
		catch: (cause) => cause,
	}).pipe(
		Effect.match({
			onSuccess: (text): ResponseTextResult => {
				return { kind: "ok", text };
			},
			onFailure: (cause): ResponseTextResult => {
				return { kind: "failed", cause };
			},
		}),
	);
}

export type ClientRedirectHeader =
	| { readonly kind: "none" }
	| {
			readonly kind: "redirect";
			readonly location: string;
			readonly status: RedirectStatus;
	  }
	| { readonly kind: "invalid"; readonly error: PayloadReadError };

/** Reads Vorma's client-redirect headers from a server response. */
export function readClientRedirect(headers: Headers): ClientRedirectHeader {
	const location = headers.get(RESPONSE_HEADERS.clientRedirect);
	if (location === null) {
		return { kind: "none" };
	}
	const status = readRedirectStatus(
		headers.get(RESPONSE_HEADERS.clientRedirectStatus),
	);
	return Result.isFailure(status)
		? { kind: "invalid", error: status.failure }
		: { kind: "redirect", location, status: status.success };
}
