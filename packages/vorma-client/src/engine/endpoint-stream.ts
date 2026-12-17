import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import type * as Scope from "effect/Scope";
import * as Stream from "effect/Stream";
import {
	createSseResumeRequest,
	FETCH_CACHE_NO_STORE,
	HTTP_HEADER_LAST_EVENT_ID,
	SSE_MEDIA_TYPE,
} from "primitives-ts/__internal";
import { getErrorMsg } from "primitives-ts/error-msgs";
import type { SseParser } from "primitives-ts/http/sse";
import { createSseParser } from "primitives-ts/http/sse";
import type { RedirectStatus } from "../protocol/contract.ts";
import { HTTP_PROTOCOL } from "../protocol/contract.ts";
import { createRandomId } from "../random-id.ts";
import {
	decodeEndpointResponse,
	encodeEndpointRequest,
	inspectEndpointResponse,
} from "./endpoint-transport.ts";
import type { EndpointResponseError } from "./endpoint-transport.ts";
import {
	DeclaredEndpointError,
	EndpointTransportError,
	InvalidEndpointInputError,
} from "./errors.ts";
import type {
	ApiEndpointDeclaredErrorOf,
	ApiEndpointOutputOf,
	ApiEndpointSelector,
	ApiContract,
	CheckedStreamApiEndpointCall,
	RawApiEndpointCall,
} from "./generated-types.ts";
import { responseMediaType } from "./http-transport.ts";
import type { PreparedRequestResult } from "./http-transport.ts";
import type { ApiEndpointCallId } from "./types.ts";

const events = HTTP_PROTOCOL.eventStream;

/** One event and its last committed server cursor. Empty means no cursor. */
export type ApiEndpointEvent<Value> = {
	/** The event payload declared by the server. */
	readonly data: Value;
	/** Latest observed server cursor. Store it only after applying the event durably. */
	readonly lastEventId: string;
	/** Identifier shared by the events in this subscription. */
	readonly callId: ApiEndpointCallId;
	/** Headers received when the server opened this stream. */
	readonly headers: Headers;
};

/** Each consumption opens one connection. No implicit reconnect or replay. */
export type ApiEndpointStreamOptions = {
	/** Resume from an application-defined checkpoint. An empty ID clears the cursor. */
	readonly lastEventId?: string;
	/** Encoded bytes per frame. Defaults to 1 MiB. */
	readonly maxFrameSize?: number;
};

/** A stream redirect is reported without changing the current page. */
export class EndpointStreamRedirectedError extends Data.TaggedError(
	"EndpointStreamRedirectedError",
)<{
	/** Identifier shared by the events in this subscription. */
	readonly callId: ApiEndpointCallId;
	/** Redirect target reported by the server. */
	readonly href: string;
	/** Intended redirect status, if supplied. */
	readonly redirectStatus: RedirectStatus | undefined;
}> {}

/** The response opened, then ended without a valid terminal event.
 * A mutation may have already taken effect. The last observed cursor is
 * diagnostic and does not imply the consumer durably applied an event.
 */
export class EndpointStreamInterruptedError extends Data.TaggedError(
	"EndpointStreamInterruptedError",
)<{
	/** Identifier shared by the events in this subscription. */
	readonly callId: ApiEndpointCallId;
	/** Latest observed server cursor. Store it only after applying the event durably. */
	readonly lastEventId: string;
	/** The transport, frame bound, or application protocol that interrupted delivery. */
	readonly reason: "truncated" | "read" | "frame-too-large" | "invalid-event";
	/** Underlying read or decoding error, if available. */
	readonly cause: unknown;
}> {}

/** Rejection before opening, declared failure during delivery or an interrupted response.
 * Consumer interruption closes the connection without retrying or undoing server effects. */
export type ApiEndpointStreamError<DeclaredError> =
	| EndpointResponseError<DeclaredError>
	| InvalidEndpointInputError
	| EndpointStreamRedirectedError
	| EndpointStreamInterruptedError;

export type StreamEndpointOperation<
	App extends ApiContract,
	Service = never,
> = <const Call extends ApiEndpointSelector>(
	call: CheckedStreamApiEndpointCall<App, Call>,
	options?: ApiEndpointStreamOptions,
) => Stream.Stream<
	ApiEndpointEvent<ApiEndpointOutputOf<App, Call>>,
	ApiEndpointStreamError<ApiEndpointDeclaredErrorOf<App, Call>>,
	Service
>;

type Transport = {
	readonly baseHref: string;
	readonly apiVersion: string;
	readonly clientBuildId?: string;
	readonly sendFn: (input: {
		readonly request: Request;
		readonly callId: ApiEndpointCallId;
		readonly onBeforeFetch: () => boolean;
	}) => Effect.Effect<PreparedRequestResult, never, Scope.Scope>;
	readonly onCompleteFn?: () => void;
};

type Buffered =
	| { readonly kind: "reading" }
	| {
			readonly kind: "buffered";
			readonly chunk: Uint8Array;
			readonly offset: number;
	  };

function prepareStreamRequest(
	transport: Transport,
	call: RawApiEndpointCall,
	options?: ApiEndpointStreamOptions,
): Result.Result<
	{ readonly parser: SseParser; readonly request: Request },
	string
> {
	const maxFrameSize = options?.maxFrameSize ?? events.defaultFrameSize;
	const parserResult = createSseParser({
		maxFrameSize,
		...(options?.lastEventId === undefined
			? {}
			: { initialEventId: options.lastEventId }),
	});
	if (Result.isFailure(parserResult) || maxFrameSize < events.minFrameSize) {
		return Result.fail(
			"The cursor must be valid SSE text and the frame bound must fit a terminal event.",
		);
	}
	const parser = parserResult.success;
	const built = encodeEndpointRequest(transport, call);
	if (Result.isFailure(built)) {
		return Result.fail(built.failure);
	}
	const prepared = Result.try(() => {
		const source = built.success.request;
		if (
			source.headers.has(HTTP_HEADER_LAST_EVENT_ID) ||
			(built.success.options["cache"] !== undefined &&
				source.cache !== FETCH_CACHE_NO_STORE) ||
			(built.success.options["redirect"] !== undefined &&
				source.redirect !== HTTP_PROTOCOL.fetch.redirect.error)
		) {
			return undefined;
		}
		const request = new Request(source, {
			cache: FETCH_CACHE_NO_STORE,
			redirect: HTTP_PROTOCOL.fetch.redirect.error,
			referrer: source.referrer,
			referrerPolicy: source.referrerPolicy,
		});
		request.headers.set(
			HTTP_PROTOCOL.requestHeaders.accept,
			SSE_MEDIA_TYPE,
		);
		return Result.getOrUndefined(
			createSseResumeRequest(request, parser.getLastEventId()),
		);
	});
	if (Result.isFailure(prepared) || prepared.success === undefined) {
		return Result.fail(
			"Use an exact lastEventId option. A stream owns cache and redirect handling.",
		);
	}

	return Result.succeed({ parser, request: prepared.success });
}

function openEventStream(
	transport: Transport,
	request: Request,
	callId: ApiEndpointCallId,
) {
	return Effect.gen(function* () {
		let phase: "preparing" | "sent" = "preparing";
		function transportFailure(cause: unknown) {
			return Effect.fail(
				new EndpointTransportError({
					callId,
					phase,
					cause,
					msg: getErrorMsg(cause) ?? "Event stream request failed.",
				}),
			);
		}
		const sent = yield* transport.sendFn({
			request,
			callId,
			onBeforeFetch: () => {
				phase = "sent";
				return true;
			},
		});
		if (sent.kind === "failed") {
			return yield* transportFailure(sent.cause);
		}
		const { response } = sent;
		const input = {
			response,
			apiVersion: transport.apiVersion,
			sentRequestUrl: sent.request.url,
			callId,
		};
		const admitted = inspectEndpointResponse(input);
		if (Exit.isFailure(admitted)) {
			return yield* Effect.failCause(admitted.cause);
		}
		if (admitted.value.kind === "redirect") {
			return yield* Effect.fail(
				new EndpointStreamRedirectedError({
					callId,
					href: admitted.value.href,
					redirectStatus: admitted.value.redirectStatus,
				}),
			);
		}
		const mediaType = responseMediaType(response.headers);
		if (!response.ok && mediaType !== SSE_MEDIA_TYPE) {
			const failure = yield* decodeEndpointResponse(input);
			if (Exit.isFailure(failure)) {
				return yield* Effect.failCause(failure.cause);
			}
		}
		if (
			response.status !== 200 ||
			mediaType !== SSE_MEDIA_TYPE ||
			response.body === null ||
			response.headers.has(HTTP_PROTOCOL.responseHeaders.noOutput)
		) {
			return yield* transportFailure(
				new TypeError(
					"The endpoint did not open a server-sent event stream.",
				),
			);
		}
		const body = response.body;
		const reader = yield* Effect.acquireRelease(
			Effect.try({
				try: () => body.getReader(),
				catch: (cause) => {
					return new EndpointTransportError({
						callId,
						phase: "sent",
						cause,
						msg: "The stream body is unavailable.",
					});
				},
			}),
			(owned) => {
				return Effect.sync(() => {
					// The underlying source is allowed to defer cancellation indefinitely.
					void owned.cancel().catch(() => undefined);
					owned.releaseLock();
				});
			},
		);

		return { response, reader };
	});
}

function decodeEventStream(input: {
	readonly callId: ApiEndpointCallId;
	readonly parser: SseParser;
	readonly response: Response;
	readonly reader: ReadableStreamDefaultReader<Uint8Array>;
	readonly onCompleteFn: (() => void) | undefined;
}) {
	const { callId, parser, response, reader, onCompleteFn } = input;
	function interrupted(
		reason: EndpointStreamInterruptedError["reason"],
		cause?: unknown,
	) {
		return new EndpointStreamInterruptedError({
			callId,
			lastEventId: parser.getLastEventId(),
			reason,
			cause,
		});
	}
	return Stream.unfold<
		Buffered,
		ApiEndpointEvent<unknown>,
		EndpointStreamInterruptedError | DeclaredEndpointError,
		never
	>({ kind: "reading" }, (initial) => {
		return Effect.gen(function* () {
			let state = initial;
			let terminal:
				| { kind: "open" }
				| { kind: "complete" }
				| { kind: "error"; declaredError: unknown } = {
				kind: "open",
			};
			while (true) {
				if (state.kind === "reading") {
					const read = yield* Effect.tryPromise({
						try: () => reader.read(),
						catch: (cause) => interrupted("read", cause),
					});
					if (read.done) {
						if (terminal.kind === "complete") {
							onCompleteFn?.();
							return undefined;
						}
						if (terminal.kind === "error") {
							return yield* Effect.fail(
								new DeclaredEndpointError({
									callId,
									status: response.status,
									headers: response.headers,
									declaredError: terminal.declaredError,
								}),
							);
						}
						return yield* Effect.fail(interrupted("truncated"));
					}
					state = {
						kind: "buffered",
						chunk: read.value,
						offset: 0,
					};
				}
				const parsed = parser.readFrame(state);
				if (Result.isFailure(parsed)) {
					return yield* Effect.fail(
						interrupted("frame-too-large", parsed.failure),
					);
				}
				const { offset, frame } = parsed.success;
				state =
					offset === state.chunk.length
						? { kind: "reading" }
						: { ...state, offset };
				if (frame?.event === undefined) {
					continue;
				}
				if (terminal.kind !== "open") {
					return yield* Effect.fail(interrupted("invalid-event"));
				}
				const event = frame.event;
				const data = Result.try(
					() => JSON.parse(event.data) as unknown,
				);
				if (Result.isFailure(data)) {
					return yield* Effect.fail(
						interrupted("invalid-event", data.failure),
					);
				}
				if (event.eventType === events.end && data.success === null) {
					terminal = { kind: "complete" };
					continue;
				}
				if (event.eventType === events.error) {
					terminal = {
						kind: "error",
						declaredError: data.success,
					};
					continue;
				}
				if (event.eventType !== events.data) {
					return yield* Effect.fail(interrupted("invalid-event"));
				}
				return [
					{
						data: data.success,
						lastEventId: event.id,
						callId,
						headers: response.headers,
					},
					state,
				] as const;
			}
		});
	});
}

/** Own fetch and its reader in the consuming stream's scope. Downstream demand
 * advances the parser by one data event, even when a chunk carries many. */
export function streamEndpoint(
	transport: Transport,
	call: RawApiEndpointCall,
	options?: ApiEndpointStreamOptions,
): Stream.Stream<ApiEndpointEvent<unknown>, ApiEndpointStreamError<unknown>> {
	return Stream.unwrap(
		Effect.gen(function* () {
			const callId = createRandomId() as ApiEndpointCallId;

			const prepared = prepareStreamRequest(transport, call, options);
			if (Result.isFailure(prepared)) {
				return yield* Effect.fail(
					new InvalidEndpointInputError({ msg: prepared.failure }),
				);
			}
			const { parser, request } = prepared.success;
			const { reader, response } = yield* openEventStream(
				transport,
				request,
				callId,
			);
			return decodeEventStream({
				callId,
				parser,
				response,
				reader,
				onCompleteFn: transport.onCompleteFn,
			});
		}),
	);
}
