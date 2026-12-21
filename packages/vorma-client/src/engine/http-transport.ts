import * as Cause from "effect/Cause";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import type * as Scope from "effect/Scope";
import {
	HTTP_METHOD_GET,
	withRequestFields,
	FETCH_MODE_NO_CORS,
	FETCH_CACHE_NO_STORE,
	FETCH_CACHE_ONLY_IF_CACHED,
	HTTP_HEADER_LAST_EVENT_ID,
	SSE_MEDIA_TYPE,
} from "primitives-ts/__internal";
import {
	fetchScoped,
	readResponseText as readFetchResponseText,
} from "primitives-ts/http/fetch";
import type { RedirectStatus } from "../protocol/contract.ts";
import { HTTP_PROTOCOL, TRANSPORT_QUERY_KEYS } from "../protocol/contract.ts";
import type { PayloadReadError } from "../protocol/wire.ts";
import { readRedirectStatus } from "../protocol/wire.ts";
import type { ClientCtx } from "./ctx.ts";
import type { ApiEndpointCallId, RequestKind } from "./types.ts";

const RESPONSE_HEADERS = HTTP_PROTOCOL.responseHeaders;

/** Application caches cannot match unobserved request headers. The public
 * reuse declaration covers identity. Additional Vary fields can still select
 * a different representation, for example a language that the browser sets. */
const knownSelectors = new Set<string>([
	...Object.values(HTTP_PROTOCOL.requestHeaders),
	HTTP_HEADER_LAST_EVENT_ID,
]);

/** The hook may edit the request in place or retain it. Copy the selected
 * values, including absent headers and the complete list for each page key. */
function captureSelection(input: {
	readonly request: Request;
	readonly apiVersion: string | null;
	readonly stream?: boolean;
	readonly bypassCache?: boolean | undefined;
}) {
	const { request, apiVersion, stream } = input;
	const page = apiVersion === null;
	const headers = HTTP_PROTOCOL.requestHeaders;
	const coherence = request.headers.get(headers.coherence);
	const target = page
		? capturePageTarget(new URL(request.url), coherence)
		: {
				kind: "endpoint" as const,
				href: request.url.split("#", 1)[0],
				hasBody: request.body !== null,
			};
	const selectors = {
		[headers.accept]: stream
			? SSE_MEDIA_TYPE
			: HTTP_PROTOCOL.mediaTypes.json,
		[headers.protocolVersion]: HTTP_PROTOCOL.version,
		[headers.clientAcceptsRedirect]: HTTP_PROTOCOL.headerFlagValue,
		[headers.coherence]: coherence,
		[headers.apiVersion]: apiVersion,
		[headers.contractVersion]: page
			? request.headers.get(headers.contractVersion)
			: null,
		[headers.runtimeVersion]: page
			? request.headers.get(headers.runtimeVersion)
			: null,
		[headers.clientBuildId]: page
			? null
			: request.headers.get(headers.clientBuildId),
		// Content-Type describes endpoint input. A page GET has no input body.
		[headers.contentType]: page
			? undefined
			: request.headers.get(headers.contentType),
		[HTTP_HEADER_LAST_EVENT_ID]: stream
			? request.headers.get(HTTP_HEADER_LAST_EVENT_ID)
			: null,
	} satisfies Record<
		| (typeof headers)[keyof typeof headers]
		| typeof HTTP_HEADER_LAST_EVENT_ID,
		string | null | undefined
	>;
	return {
		method: request.method,
		target,
		selectors: Object.entries(selectors),
		cacheOnly: request.cache === FETCH_CACHE_ONLY_IF_CACHED,
		bypassCache:
			input.bypassCache === true ||
			coherence !== null ||
			stream === true ||
			request.cache === FETCH_CACHE_NO_STORE,
	} as const;
}

function capturePageTarget(url: URL, coherence: string | null) {
	return {
		kind: "page",
		// Proof indices in the answer refer to the submitted snapshot.
		proofOrigin: coherence === null ? undefined : url.origin,
		query: TRANSPORT_QUERY_KEYS.map((key) => {
			return { key, values: url.searchParams.getAll(key) };
		}),
	} as const;
}

type RequestSelection = ReturnType<typeof captureSelection>;

function matchesSelection(
	request: Request,
	selection: RequestSelection,
): boolean {
	const { target } = selection;
	if (
		request.method !== selection.method ||
		request.mode === FETCH_MODE_NO_CORS ||
		(selection.cacheOnly && request.cache !== FETCH_CACHE_ONLY_IF_CACHED) ||
		selection.selectors.some(
			([name, value]) =>
				value !== undefined && request.headers.get(name) !== value,
		)
	) {
		return false;
	}
	if (target.kind === "endpoint") {
		return (
			request.redirect === HTTP_PROTOCOL.fetch.redirect.error &&
			(target.hasBody || request.body === null) &&
			request.url.split("#", 1)[0] === target.href
		);
	}
	const url = new URL(request.url);
	if (target.proofOrigin !== undefined && url.origin !== target.proofOrigin) {
		return false;
	}
	return target.query.every(({ key, values }) => {
		const actual = url.searchParams.getAll(key);
		return (
			values.length === actual.length &&
			values.every((value, index) => value === actual[index])
		);
	});
}

export function prohibitsResponseReuse(headers: Headers): boolean {
	const control = headers.get(RESPONSE_HEADERS.cacheControl);
	if (
		control !== null &&
		control.split(",").some((directive) => {
			return (
				directive.split("=", 1)[0]?.trim().toLowerCase() ===
				FETCH_CACHE_NO_STORE
			);
		})
	) {
		return true;
	}
	const vary = headers.get(RESPONSE_HEADERS.vary);
	return (
		vary !== null &&
		vary
			.split(",")
			.some((name) => !knownSelectors.has(name.trim().toLowerCase()))
	);
}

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

/** The caller can forbid network access even when Vorma requires fresh data.
 * Supplying any Fetch options resets both referrer fields unless the options
 * explicitly preserve them. */
export function requireFreshRequest(
	request: Request,
	cache:
		| typeof FETCH_CACHE_NO_STORE
		| typeof HTTP_PROTOCOL.fetch.cache.revalidate,
): Result.Result<Request, unknown> {
	if (request.cache === FETCH_CACHE_ONLY_IF_CACHED) {
		return Result.fail(
			new TypeError("A cache-only request cannot fetch fresh data."),
		);
	}
	return Result.try(() => {
		return new Request(request, {
			cache,
			referrer: request.referrer,
			referrerPolicy: request.referrerPolicy,
		});
	});
}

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
		readonly bypassCache?: boolean | undefined;
		readonly redirect?: RequestRedirect;
		readonly onBeforeFetchFn?: () => boolean;
		readonly onFetchStartedFn?: () => void;
	},
): Effect.Effect<PreparedRequestResult, never, Scope.Scope> {
	return Effect.gen(function* () {
		let request = input.request;
		const apiVersion = request.headers.get(
			HTTP_PROTOCOL.requestHeaders.apiVersion,
		);
		const selection = captureSelection({
			request,
			apiVersion,
			stream:
				request.headers.get(HTTP_PROTOCOL.requestHeaders.accept) ===
				SSE_MEDIA_TYPE,
			bypassCache: input.bypassCache,
		});
		const { bypassCache } = selection;
		if (bypassCache && request.cache !== FETCH_CACHE_NO_STORE) {
			const uncached = requireFreshRequest(request, FETCH_CACHE_NO_STORE);
			if (Result.isFailure(uncached)) {
				return { kind: "failed", cause: uncached.failure };
			}
			request = uncached.success;
		}
		const prepare = ctx.options.prepareRequestFn;
		if (prepare !== undefined) {
			const original = request;
			// Even a bodyless request can carry the cursor an interrupted
			// stream must report. A retained preview cannot edit that request.
			const preview = original.clone();
			const prepared = yield* Effect.exit(
				Effect.suspend(() => {
					return ctx.runtime.provideServices(
						prepare({
							request: preview,
							requestKind: input.requestKind,
							callId: input.callId,
						}),
					);
				}),
			);
			// An unused branch of a cloned upload would buffer the entire body.
			// Cancellation can wait for the original upload to finish.
			if (!preview.bodyUsed) {
				void preview.body?.cancel().catch(() => undefined);
			}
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
			if (selection.target.kind === "endpoint") {
				if (!matchesSelection(request, selection)) {
					return {
						kind: "failed",
						cause: new TypeError(
							"Request preparation changed the selected endpoint or transport.",
						),
					};
				}
				// Use the original bytes and multipart boundary even if the hook
				// consumed or replaced its copy. Fetch inherits the input body
				// when the body option is null.
				if (original.body !== null) {
					const decorated = Result.try(() => {
						return new Request(
							original,
							withRequestFields({
								options: request,
								fields: { body: null },
							}),
						);
					});
					if (Result.isFailure(decorated)) {
						return { kind: "failed", cause: decorated.failure };
					}
					request = decorated.success;
				}
			}
		}
		// HTTP caches also hold inactive reads. Refreshing visible data with
		// no-store cannot remove those entries, or an older in-flight reply.
		// Check after preparation so the hook cannot restore stale reuse.
		const cache = HTTP_PROTOCOL.fetch.cache;
		if (
			ctx.decisions.httpCachePolicy === "revalidate" &&
			request.method === HTTP_METHOD_GET &&
			!bypassCache &&
			request.cache !== FETCH_CACHE_NO_STORE &&
			request.cache !== cache.reload &&
			request.cache !== cache.revalidate
		) {
			const revalidating = requireFreshRequest(request, cache.revalidate);
			if (Result.isFailure(revalidating)) {
				return { kind: "failed", cause: revalidating.failure };
			}
			request = revalidating.success;
		}
		return yield* dispatchSelectedRequest({
			...input,
			request,
			selection,
			fetchFn: (outgoing) => {
				try {
					return ctx.host.fetch(outgoing);
				} finally {
					// Even a synchronous host failure follows dispatch. Subscribers
					// can cancel other work as soon as they observe the sent phase.
					input.onFetchStartedFn?.();
				}
			},
		});
	});
}

type ScopedRequest = {
	readonly request: Request;
	readonly fetchFn: (request: Request) => Promise<Response>;
	readonly redirect?: RequestRedirect;
	readonly onBeforeFetchFn?: () => boolean;
};

export function sendScopedRequest(
	input: ScopedRequest & {
		readonly apiVersion: string;
		readonly stream?: boolean;
		readonly bypassCache?: boolean;
	},
): Effect.Effect<PreparedRequestResult, never, Scope.Scope> {
	return dispatchSelectedRequest({
		...input,
		selection: captureSelection(input),
	});
}

/** Own the response body for the caller's entire scope. Check the final
 * request after application hooks, immediately before dispatch. */
function dispatchSelectedRequest(
	input: ScopedRequest & {
		readonly selection: RequestSelection;
	},
): Effect.Effect<PreparedRequestResult, never, Scope.Scope> {
	return Effect.gen(function* () {
		let sentRequest = input.request;
		const sent = yield* Effect.exit(
			fetchScoped({
				request: input.request,
				fetchFn: (outgoing) => {
					if (
						input.selection.bypassCache &&
						outgoing.cache !== FETCH_CACHE_NO_STORE
					) {
						return Promise.reject(
							new TypeError(
								"This request must bypass the HTTP cache.",
							),
						);
					}
					if (
						outgoing.method === HTTP_METHOD_GET &&
						HTTP_PROTOCOL.conditionalHeaders.some((name) =>
							outgoing.headers.has(name),
						)
					) {
						return Promise.reject(
							new TypeError(
								"Typed reads do not support conditional request headers.",
							),
						);
					}
					if (!matchesSelection(outgoing, input.selection)) {
						return Promise.reject(
							new TypeError(
								"Request preparation changed the Vorma request target or protocol.",
							),
						);
					}
					// Request construction and preflight cancellation can fail
					// before Vorma hands a mutation to the host.
					if (input.onBeforeFetchFn?.() === false) {
						return Promise.reject(
							new DOMException("Call cancelled", "AbortError"),
						);
					}
					// A redirect must follow the request that was sent, even if
					// the hook edits its request again while waiting for a reply.
					sentRequest = outgoing;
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
		return { kind: "ok", request: sentRequest, response: sent.value };
	});
}

export type ResponseTextResult =
	| { readonly kind: "ok"; readonly text: string }
	| { readonly kind: "failed"; readonly cause: unknown };

/** Preserve the underlying cause for page and endpoint failures. */
export function readResponseText(
	response: Response,
): Effect.Effect<ResponseTextResult> {
	return readFetchResponseText(response).pipe(
		Effect.match({
			onSuccess: (text): ResponseTextResult => {
				return { kind: "ok", text };
			},
			onFailure: ({ cause }): ResponseTextResult => {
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
