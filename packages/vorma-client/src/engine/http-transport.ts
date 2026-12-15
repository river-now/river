import * as Cause from "effect/Cause";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import type * as Scope from "effect/Scope";
import { FETCH_MODE_NO_CORS } from "primitives-ts/__internal";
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
		readonly redirect?: RequestRedirect;
		readonly onBeforeFetch?: () => boolean;
	},
): Effect.Effect<PreparedRequestResult, never, Scope.Scope> {
	return Effect.gen(function* () {
		let request = input.request;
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
		const sent = yield* Effect.exit(
			fetchScoped({
				request,
				fetchFn: (outgoing) => {
					// Request construction and preflight cancellation can fail
					// before Vorma hands a mutation to the host.
					if (input.onBeforeFetch?.() === false) {
						return Promise.reject(
							new DOMException("Call cancelled", "AbortError"),
						);
					}
					return ctx.host.fetch(outgoing);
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
		return { kind: "ok", request, response: sent.value };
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
