import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import type { FetchRequestOptions } from "primitives-ts/__internal";
import {
	FETCH_MODE_NO_CORS,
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
import {
	ApiVersionRejectedError,
	DeclaredEndpointError,
	EndpointRejectedError,
	EndpointTransportError,
	UndeclaredEndpointError,
} from "./errors.ts";
import type { RawApiEndpointCall } from "./generated-types.ts";
import {
	readClientRedirect,
	readResponseText,
	responseMediaType,
} from "./http-transport.ts";
import { resolveHttpRedirectUrl } from "./targets.ts";
import type { ApiEndpointCallId } from "./types.ts";

const REQUEST_HEADERS = HTTP_PROTOCOL.requestHeaders;
const RESPONSE_HEADERS = HTTP_PROTOCOL.responseHeaders;
const RESERVED_REQUEST_HEADERS = [
	REQUEST_HEADERS.coherence,
	REQUEST_HEADERS.clientBuildId,
	REQUEST_HEADERS.contractVersion,
	REQUEST_HEADERS.runtimeVersion,
	REQUEST_HEADERS.apiVersion,
	REQUEST_HEADERS.protocolVersion,
	REQUEST_HEADERS.clientAcceptsRedirect,
];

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

/** A URL identifies all request input for these methods, including form fields. */
export function endpointUsesSearchInput(method: string) {
	return method === HTTP_METHOD_GET || method === HTTP_METHOD_HEAD;
}

/** Builds the request for a call, or says why its input cannot be sent. */
export function encodeEndpointRequest(
	metadata: {
		readonly baseHref: string;
		readonly apiVersion: string;
		readonly clientBuildId?: string;
	},
	call: RawApiEndpointCall,
): Result.Result<BuiltRequest, string> {
	const method = call.method.toUpperCase();
	const shouldCarryInputInSearch = endpointUsesSearchInput(method);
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
	const base = new URL(metadata.baseHref);
	const url = new URL(href.success, base);
	if (url.origin !== base.origin) {
		return Result.fail("An endpoint path cannot change the server origin.");
	}
	const parsed = Result.try(() => {
		const options: FetchRequestOptions | undefined = call.requestOptions;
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
	for (const header of RESERVED_REQUEST_HEADERS) {
		if (headers.has(header)) {
			return Result.fail(
				`Endpoint requests reserve the ${header} header for Vorma.`,
			);
		}
	}
	if (body instanceof FormData && headers.has(REQUEST_HEADERS.contentType)) {
		return Result.fail(
			"A call with form input must not set the content-type header because the browser writes that header with the boundary of the form's parts.",
		);
	}
	headers.set(REQUEST_HEADERS.accept, HTTP_PROTOCOL.mediaTypes.json);
	if (metadata.clientBuildId !== undefined) {
		headers.set(REQUEST_HEADERS.clientBuildId, metadata.clientBuildId);
	}
	headers.set(REQUEST_HEADERS.apiVersion, metadata.apiVersion);
	headers.set(REQUEST_HEADERS.protocolVersion, HTTP_PROTOCOL.version);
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
	readonly response: Response;
	readonly apiVersion: string;
	readonly sentRequestUrl: string;
	readonly callId: ApiEndpointCallId;
};

/** Version and redirect admission precedes all body readers, including streams. */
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
	if (
		rejected === HTTP_PROTOCOL.headerFlagValue &&
		response.status === 409 &&
		serverApiVersion &&
		serverProtocolVersion
	) {
		return Exit.fail(
			new ApiVersionRejectedError({
				...responseMeta,
				callId,
				clientApiVersion: apiVersion,
				serverApiVersion,
				clientProtocolVersion: HTTP_PROTOCOL.version,
				serverProtocolVersion,
				redirected: response.redirected,
			}),
		);
	}
	// A followed HTTP redirect can end at a page or identity provider.
	// Never decode that destination's body as an endpoint reply.
	if (
		response.redirected &&
		rejected === null &&
		serverApiVersion === null &&
		(serverProtocolVersion === null ||
			responseMediaType(response.headers) ===
				HTTP_PROTOCOL.mediaTypes.html)
	) {
		return Exit.succeed({
			kind: "redirect",
			callId,
			href: responseUrl,
			redirectStatus: undefined,
			...responseMeta,
		});
	}
	// A response can be rewritten, stale or from a server that never
	// checked the request. No assertion about execution is safe here.
	if (
		rejected !== null ||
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
				msg: "The endpoint answered 304 Not Modified to a conditional request header, such as If-None-Match, that application code set. Endpoint calls do not support conditional request headers.",
				cause: new Error("The endpoint answered 304 Not Modified."),
			}),
		);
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
