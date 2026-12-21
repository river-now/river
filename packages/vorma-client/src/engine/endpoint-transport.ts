import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import type * as Scope from "effect/Scope";
import type { FetchRequestOptions } from "primitives-ts/__internal";
import {
	FETCH_CACHE_NO_STORE,
	FETCH_CACHE_ONLY_IF_CACHED,
	FETCH_MODE_NO_CORS,
	HTTP_HEADER_LAST_EVENT_ID,
	HTTP_METHOD_GET,
	HTTP_METHOD_HEAD,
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
	ApiVersionRejectedError,
	DeclaredEndpointError,
	EndpointRejectedError,
	EndpointTransportError,
	UndeclaredEndpointError,
} from "./errors.ts";
import type { RawApiEndpointCall } from "./generated-types.ts";
import type { PreparedRequestResult } from "./http-transport.ts";
import {
	readClientRedirect,
	readResponseText,
	requireFreshRequest,
	responseMediaType,
} from "./http-transport.ts";
import { resolveHttpRedirectUrl } from "./targets.ts";
import type { ApiEndpointCallId } from "./types.ts";

const REQUEST_HEADERS = HTTP_PROTOCOL.requestHeaders;
const RESPONSE_HEADERS = HTTP_PROTOCOL.responseHeaders;
const RESERVED_REQUEST_HEADERS = [
	HTTP_HEADER_LAST_EVENT_ID,
	REQUEST_HEADERS.coherence,
	REQUEST_HEADERS.clientBuildId,
	REQUEST_HEADERS.contractVersion,
	REQUEST_HEADERS.runtimeVersion,
	REQUEST_HEADERS.apiVersion,
	REQUEST_HEADERS.protocolVersion,
	REQUEST_HEADERS.clientAcceptsRedirect,
];

// Native FormData accepts forms from other windows. Some hosts check the
// receiver when iteration starts, so advance the iterator once.
function checkFormData(value: unknown): value is FormData {
	return (
		typeof value === "object" &&
		value !== null &&
		Result.isSuccess(
			Result.try(() => FormData.prototype.entries.call(value).next()),
		)
	);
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
	for (const [name, value] of FormData.prototype.entries.call(input.form)) {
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
	/** Compare multipart fields separately from Fetch's generated boundary. */
	readonly multipart?: FormData;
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

/** A getter must not change work tracking, ownership or request policy between
 * preparation and settlement. The encoder owns the input and Fetch option
 * reads, including their field-specific errors. A watched query keeps its
 * declared endpoint until the source supplies another call. */
export function captureEndpointCall(
	source: RawApiEndpointCall,
	queryPattern?: string,
): RawApiEndpointCall {
	const kind = queryPattern === undefined ? source.kind : "query";
	return {
		kind,
		pattern: queryPattern ?? source.pattern,
		method: source.method,
		responseKind: source.responseKind,
		apiVersion: source.apiVersion,
		cachePolicy: source.cachePolicy,
		supersedeKey: source.supersedeKey,
		skipWorkIndicator: source.skipWorkIndicator,
		skipAutoRevalidate:
			kind === "mutation" ? source.skipAutoRevalidate : undefined,
		get params() {
			return source.params;
		},
		get splatValues() {
			return source.splatValues;
		},
		get input() {
			return source.input;
		},
		get formInput() {
			return source.formInput;
		},
		get requestOptions() {
			return source.requestOptions;
		},
	};
}

export function endpointPreparationError(
	cause: unknown,
): EndpointTransportError {
	return new EndpointTransportError({
		phase: "preparing",
		callId: createRandomId() as ApiEndpointCallId,
		msg: "The endpoint request could not be prepared.",
		cause,
	});
}

/** A URL identifies all request input for these methods, including form fields. */
export function endpointUsesSearchInput(method: string) {
	return method === HTTP_METHOD_GET || method === HTTP_METHOD_HEAD;
}

/** Builds the request for a call, or says why its input cannot be sent. */
export function encodeEndpointRequest(
	metadata: {
		readonly baseHref: string;
		readonly clientBuildId?: string;
	},
	call: RawApiEndpointCall,
	responseKind: RawApiEndpointCall["responseKind"] = HTTP_PROTOCOL
		.responseKind.json,
): Result.Result<BuiltRequest, string> {
	if (call.responseKind !== responseKind) {
		return Result.fail(
			"The endpoint requires a different response transport.",
		);
	}
	const method = call.method.toUpperCase();
	const shouldCarryInputInSearch = endpointUsesSearchInput(method);
	let search: HrefSearch = { kind: "none" };
	let multipart: FormData | undefined;
	let bodyKey: string | undefined;
	// Application getters can fail before the form, URL, and JSON encoders
	// receive their values. Capture each field once for this request.
	const fields = Result.try(() => {
		return {
			formInput: call.formInput,
			input: call.input,
			params: call.params,
			splatValues: call.splatValues,
		};
	});
	if (Result.isFailure(fields)) {
		return Result.fail("The endpoint input cannot be read.");
	}
	const {
		formInput,
		input: explicitInput,
		params,
		splatValues,
	} = fields.success;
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
	const input = formInput === undefined ? explicitInput : formInput;
	let form: FormData | undefined;
	if (checkFormData(input)) {
		form = input;
	} else if (formInput !== undefined) {
		const converted = createFormData(formInput as FormFields);
		if (Result.isFailure(converted)) {
			return Result.fail(
				"The form input contains a value that cannot be sent as a form field.",
			);
		}
		form = converted.success;
	}
	if (form !== undefined) {
		if (shouldCarryInputInSearch) {
			const query = writeFormQuery({ form, method });
			if (Result.isFailure(query)) {
				return Result.fail(query.failure);
			}
			search = { kind: "query-text", text: query.success };
		} else {
			multipart = form;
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
		bodyKey = text.success;
	}
	const href = buildHref({
		kind: "endpoint",
		pattern: call.pattern,
		params,
		splatValues,
		search,
	});
	if (Result.isFailure(href)) {
		return Result.fail(href.failure.msg);
	}
	const base = new URL(metadata.baseHref);
	const url = new URL(href.success, base);
	if (url.origin !== base.origin) {
		return Result.fail("An endpoint path cannot change the server origin.");
	}
	const parsed = Result.try(() => {
		const options: FetchRequestOptions | undefined = call.requestOptions;
		const redirect = options?.redirect;
		if (
			options !== undefined &&
			((redirect !== undefined &&
				redirect !== HTTP_PROTOCOL.fetch.redirect.error) ||
				options.method !== undefined ||
				options.body !== undefined ||
				options.signal !== undefined)
		) {
			throw new TypeError(
				"Endpoint requestOptions must omit method, body, and signal and cannot enable redirects.",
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
	for (const header of RESERVED_REQUEST_HEADERS) {
		if (headers.has(header)) {
			return Result.fail(
				`Endpoint requests reserve the ${header} header for Vorma.`,
			);
		}
	}
	if (multipart !== undefined && headers.has(REQUEST_HEADERS.contentType)) {
		return Result.fail(
			"A call with form input must not set the content-type header because the browser writes that header with the boundary of the form's parts.",
		);
	}
	headers.set(REQUEST_HEADERS.accept, HTTP_PROTOCOL.mediaTypes.json);
	if (metadata.clientBuildId !== undefined) {
		headers.set(REQUEST_HEADERS.clientBuildId, metadata.clientBuildId);
	}
	if (
		typeof call.apiVersion !== "string" ||
		!checkEndpointVersion(call.apiVersion)
	) {
		return Result.fail("An endpoint requires one valid version.");
	}
	headers.set(REQUEST_HEADERS.apiVersion, call.apiVersion);
	headers.set(REQUEST_HEADERS.protocolVersion, HTTP_PROTOCOL.version);
	headers.set(
		REQUEST_HEADERS.clientAcceptsRedirect,
		HTTP_PROTOCOL.headerFlagValue,
	);
	if (bodyKey !== undefined && !headers.has(REQUEST_HEADERS.contentType)) {
		headers.set(REQUEST_HEADERS.contentType, HTTP_PROTOCOL.mediaTypes.json);
	}
	// Cache the same option values that Fetch receives, even for inherited
	// getters. Reading them again can produce a different request identity.
	const observed: Record<string, unknown> = Object.create(null);
	const stream = responseKind === HTTP_PROTOCOL.responseKind.stream;
	const bypassCache =
		stream || call.cachePolicy !== HTTP_PROTOCOL.cachePolicy.publicReuse;
	const encoded = Result.try(() => {
		const requestFields: RequestInit = {
			method,
			redirect: HTTP_PROTOCOL.fetch.redirect.error,
			headers,
			body: multipart ?? bodyKey ?? null,
			signal: null,
		};
		// Fetch must validate explicit cache options even when this endpoint
		// requires a fresh response. Read each application getter only once.
		if (bypassCache) {
			const cache = options?.cache;
			if (
				stream &&
				cache !== undefined &&
				cache !== FETCH_CACHE_NO_STORE
			) {
				throw new TypeError("A stream must bypass the HTTP cache.");
			}
			requestFields.cache =
				cache === undefined ? FETCH_CACHE_NO_STORE : cache;
		}
		return new Request(
			url,
			withRequestFields({
				options,
				fields: requestFields,
				onOptionReadFn(key, value) {
					if (typeof key === "string" && value !== undefined) {
						observed[key] = value;
					}
				},
			}),
		);
	});
	const built =
		bypassCache &&
		Result.isSuccess(encoded) &&
		encoded.success.cache !== FETCH_CACHE_NO_STORE
			? requireFreshRequest(encoded.success, FETCH_CACHE_NO_STORE)
			: encoded;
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
		...(multipart === undefined ? {} : { multipart }),
	});
}

export type EndpointResponse<Output> = {
	readonly callId: ApiEndpointCallId;
	readonly status: number;
	readonly headers: Headers;
} & (
	| { readonly kind: "success"; readonly output: Output }
	| {
			readonly kind: "redirect";
			readonly href: string;
			readonly redirectStatus: RedirectStatus | undefined;
	  }
);

export type EndpointResponseError<DeclaredError> =
	| ApiVersionRejectedError
	| DeclaredEndpointError<DeclaredError>
	| EndpointRejectedError
	| UndeclaredEndpointError
	| EndpointTransportError;

export type EndpointResponseInput = {
	readonly followed?: boolean;
	readonly response: Response;
	readonly apiVersion: string;
	readonly sentRequestUrl: string;
	readonly callId: ApiEndpointCallId;
};

function checkEndpointVersion(version: string): boolean {
	return /^[0-9a-f]{64}$/u.test(version);
}

function checkRefusal(
	input: EndpointResponseInput,
	versions: { readonly api: string; readonly protocol: string },
): boolean {
	const { response, apiVersion } = input;
	if (
		response.redirected ||
		response.status !== 409 ||
		[
			RESPONSE_HEADERS.noOutput,
			RESPONSE_HEADERS.clientRedirect,
			RESPONSE_HEADERS.clientRedirectStatus,
			RESPONSE_HEADERS.apiRedirectVersion,
			RESPONSE_HEADERS.invalidated,
			RESPONSE_HEADERS.coherenceToken,
		].some((name) => response.headers.has(name))
	) {
		return false;
	}
	if (versions.protocol === HTTP_PROTOCOL.unversioned) {
		return versions.api === HTTP_PROTOCOL.unversioned;
	}
	return (
		/^[1-9][0-9]*$/u.test(versions.protocol) &&
		(checkEndpointVersion(versions.api) ||
			versions.api === HTTP_PROTOCOL.absentApiVersion) &&
		(versions.api !== apiVersion ||
			versions.protocol !== HTTP_PROTOCOL.version)
	);
}

/** Check the response version and redirect before reading any body, including a stream. */
export function inspectEndpointResponse(
	input: EndpointResponseInput,
): Exit.Exit<
	| Extract<EndpointResponse<never>, { kind: "redirect" }>
	| { readonly kind: "body" },
	EndpointResponseError<never>
> {
	const { response, callId, apiVersion } = input;
	const responseUrl = response.url || input.sentRequestUrl;
	const responseMeta = {
		status: response.status,
		headers: response.headers,
	};
	const serverProtocolVersion = response.headers.get(
		RESPONSE_HEADERS.protocolVersion,
	);
	const serverApiVersion = response.headers.get(RESPONSE_HEADERS.apiVersion);
	const rejected = response.headers.get(RESPONSE_HEADERS.apiVersionRejected);
	const pageVersion =
		response.headers.has(RESPONSE_HEADERS.contractVersion) ||
		response.headers.has(RESPONSE_HEADERS.runtimeVersion);
	const buildSkew = response.headers.get(RESPONSE_HEADERS.buildSkew);
	// A build-only refusal or the unversioned rollout guard may also
	// signal skew to clients that do not understand endpoint versions.
	if (
		!pageVersion &&
		(buildSkew === null || buildSkew === HTTP_PROTOCOL.headerFlagValue) &&
		rejected === HTTP_PROTOCOL.headerFlagValue &&
		serverApiVersion &&
		serverProtocolVersion &&
		checkRefusal(input, {
			api: serverApiVersion,
			protocol: serverProtocolVersion,
		})
	) {
		return Exit.fail(
			new ApiVersionRejectedError({
				...responseMeta,
				callId,
				clientApiVersion: apiVersion,
				serverApiVersion,
				clientProtocolVersion: HTTP_PROTOCOL.version,
				serverProtocolVersion,
				redirected: response.redirected || input.followed === true,
			}),
		);
	}
	// A response can be rewritten, stale or from a server that never
	// checked the request. No assertion about execution is safe here.
	if (
		response.redirected ||
		pageVersion ||
		buildSkew !== null ||
		(response.headers.has(RESPONSE_HEADERS.coherenceToken) &&
			response.headers.has(RESPONSE_HEADERS.invalidated)) ||
		rejected !== null ||
		(response.headers.has(RESPONSE_HEADERS.noOutput) &&
			(!response.ok ||
				response.headers.get(RESPONSE_HEADERS.noOutput) !==
					HTTP_PROTOCOL.headerFlagValue)) ||
		serverProtocolVersion !== HTTP_PROTOCOL.version ||
		serverApiVersion !== apiVersion
	) {
		return Exit.fail(
			new EndpointTransportError({
				phase: "sent",
				callId,
				msg: "The response does not match the Vorma protocol and API versions.",
				cause: { serverProtocolVersion, serverApiVersion },
			}),
		);
	}
	if (response.status === 304) {
		return Exit.fail(
			new EndpointTransportError({
				phase: "sent",
				callId,
				msg: "The server sent 304 Not Modified without a usable response body.",
				cause: new Error("The endpoint answered 304 Not Modified."),
			}),
		);
	}

	const redirect = readClientRedirect(response.headers);
	if (
		redirect.kind === "invalid" ||
		(redirect.kind === "none" &&
			response.headers.has(RESPONSE_HEADERS.clientRedirectStatus)) ||
		(redirect.kind === "redirect" &&
			(response.status !== 200 ||
				response.headers.has(RESPONSE_HEADERS.noOutput)))
	) {
		return Exit.fail(
			new EndpointTransportError({
				phase: "sent",
				callId,
				msg: "The redirect response is malformed.",
				cause:
					redirect.kind === "invalid"
						? redirect.error
						: response.status,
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
		return Exit.succeed({
			kind: "redirect",
			callId,
			href: target.success.href,
			redirectStatus: redirect.status,
			...responseMeta,
		});
	}
	return Exit.succeed({ kind: "body" });
}

/** Only a typed, same-origin GET may continue an admitted endpoint call. */
export function followEndpointRedirects<SendError>(input: {
	readonly sent: Extract<PreparedRequestResult, { kind: "ok" }>;
	readonly apiVersion: string;
	readonly callId: ApiEndpointCallId;
	readonly sendFn: (
		request: Request,
		version: string,
	) => Effect.Effect<PreparedRequestResult, SendError, Scope.Scope>;
}): Effect.Effect<
	Exit.Exit<EndpointResponseInput, EndpointResponseError<never>>,
	SendError,
	Scope.Scope
> {
	return Effect.gen(function* () {
		const { callId } = input;
		let sent = input.sent;
		let apiVersion = input.apiVersion;
		const seen = new Set<string>();
		function failed(cause: unknown) {
			return Exit.fail(
				new EndpointTransportError({
					callId,
					phase: "sent",
					msg: "The endpoint redirect could not be followed.",
					cause,
				}),
			);
		}
		for (let hops = 0; ; hops++) {
			const { request, response } = sent;
			const current = {
				callId,
				apiVersion,
				response,
				sentRequestUrl: request.url,
				followed: hops > 0,
			};
			const version = response.headers.get(
				RESPONSE_HEADERS.apiRedirectVersion,
			);
			if (version === null) {
				return Exit.succeed(current);
			}
			const admitted = inspectEndpointResponse(current);
			if (Exit.isFailure(admitted)) {
				return Exit.failCause(admitted.cause);
			}
			if (request.cache === FETCH_CACHE_ONLY_IF_CACHED) {
				return failed(
					new TypeError(
						"A cache-only request cannot follow an uncached endpoint redirect.",
					),
				);
			}
			const redirect = admitted.value;
			if (
				redirect.kind !== "redirect" ||
				redirect.redirectStatus === undefined ||
				(request.method !== HTTP_METHOD_GET &&
					redirect.redirectStatus !== 303 &&
					!(
						request.method === HTTP_PROTOCOL.postMethod &&
						redirect.redirectStatus === 302
					)) ||
				!checkEndpointVersion(version) ||
				hops >= HTTP_PROTOCOL.maxEndpointRedirects
			) {
				return failed(
					new TypeError(
						"Invalid endpoint target version, redirect or hop count.",
					),
				);
			}
			const target = new URL(redirect.href);
			if (
				target.origin !== new URL(request.url).origin ||
				target.username ||
				target.password ||
				target.href.includes("#")
			) {
				return failed(
					new TypeError(
						"Endpoint redirects require a same-origin URL without credentials or a fragment.",
					),
				);
			}
			if (request.method === HTTP_METHOD_GET) {
				seen.add(request.url.split("#", 1)[0]!);
			}
			if (seen.has(target.href)) {
				return failed(
					new TypeError("The endpoint redirect contains a cycle."),
				);
			}
			const headers = new Headers();
			for (const key of [
				REQUEST_HEADERS.accept,
				REQUEST_HEADERS.clientBuildId,
			]) {
				const value = request.headers.get(key);
				if (value !== null) {
					headers.set(key, value);
				}
			}
			headers.set(REQUEST_HEADERS.apiVersion, version);
			headers.set(REQUEST_HEADERS.protocolVersion, HTTP_PROTOCOL.version);
			headers.set(
				REQUEST_HEADERS.clientAcceptsRedirect,
				HTTP_PROTOCOL.headerFlagValue,
			);
			const fresh = Result.try(() => {
				return new Request(target, {
					headers,
					method: HTTP_METHOD_GET,
					redirect: HTTP_PROTOCOL.fetch.redirect.error,
					credentials: request.credentials,
					mode: request.mode,
					cache: FETCH_CACHE_NO_STORE,
					referrer: request.referrer,
					referrerPolicy: request.referrerPolicy,
				});
			});
			if (Result.isFailure(fresh)) {
				return failed(fresh.failure);
			}
			// The destination can stream indefinitely. Release this response
			// before opening another connection.
			void response.body?.cancel().catch(() => undefined);
			const next = yield* input.sendFn(fresh.success, version);
			if (next.kind === "failed") {
				return failed(next.cause);
			}
			sent = next;
			apiVersion = version;
		}
	});
}

export function decodeEndpointResponse(
	input: EndpointResponseInput,
): Effect.Effect<
	Exit.Exit<EndpointResponse<unknown>, EndpointResponseError<unknown>>
> {
	return Effect.gen(function* () {
		const admitted = inspectEndpointResponse(input);
		if (Exit.isFailure(admitted)) {
			return Exit.failCause(admitted.cause);
		}
		if (admitted.value.kind === "redirect") {
			return Exit.succeed(admitted.value);
		}
		const { response, callId } = input;
		const responseMeta = {
			status: response.status,
			headers: response.headers,
		};
		const mediaType = responseMediaType(response.headers);
		const suffix = HTTP_PROTOCOL.mediaTypes.jsonSuffix;
		if (
			!response.headers.has(RESPONSE_HEADERS.noOutput) &&
			mediaType !== HTTP_PROTOCOL.mediaTypes.json &&
			!(
				mediaType.endsWith(suffix) &&
				/^[a-z0-9!#$%&'*+.^_`|~-]+\/[a-z0-9!#$%&'*+.^_`|~-]+$/u.test(
					mediaType.slice(0, -suffix.length),
				)
			)
		) {
			return Exit.fail(
				new EndpointTransportError({
					callId,
					phase: "sent",
					msg: "The endpoint did not return a JSON media type.",
					cause: mediaType,
				}),
			);
		}
		const body = yield* readResponseText(response);
		if (body.kind !== "ok") {
			return Exit.fail(
				new EndpointTransportError({
					phase: "sent",
					callId,
					msg: "The response body could not be read.",
					cause: body.cause,
				}),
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
				? Exit.succeed({
						kind: "success",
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
			? Exit.succeed({
					kind: "success",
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
