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
	readSseChunk,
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
	endpointPreparationError,
	encodeEndpointRequest,
	inspectEndpointResponse,
	followEndpointRedirects,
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
	/** The ID field on this frame. Undefined if the event inherited a cursor. */
	readonly explicitId: string | undefined;
	/** Identifier shared by the events in this subscription. */
	readonly callId: ApiEndpointCallId;
	/** Headers received when the server opened this stream. */
	readonly headers: Headers;
};

/** Vorma does not reconnect automatically. Fetch can retransmit the opening request. */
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

/** Fetch failed or the response ended without a valid terminal event.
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
	readonly reason:
		| "connect"
		| "truncated"
		| "read"
		| "frame-too-large"
		| "invalid-event";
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
	readonly getTargetFn: () => {
		readonly baseHref: string;
		readonly clientBuildId?: string;
	};
	readonly sendFn: (input: {
		readonly apiVersion: string;
		readonly followed: boolean;
		readonly request: Request;
		readonly callId: ApiEndpointCallId;
		readonly onBeforeFetchFn: () => boolean;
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

/** A single stream operation. Queries with reconnection own one encoded GET
 * per consumption. Never retain a prepared request or reread mutable inputs. */
export type StreamSubscription =
	| { readonly delivery: "single"; readonly call: RawApiEndpointCall }
	| {
			readonly delivery: "projection";
			readonly onRedirectFn: () => void;
			readonly call: RawApiEndpointCall;
			template?: Request;
	  };

function streamTemplate(
	transport: Transport,
	subscription: StreamSubscription,
) {
	if (subscription.delivery === "projection" && subscription.template) {
		return Result.succeed(subscription.template);
	}
	const built = encodeEndpointRequest(
		transport.getTargetFn(),
		subscription.call,
		HTTP_PROTOCOL.responseKind.stream,
	);
	if (Result.isFailure(built)) {
		return Result.fail(built.failure);
	}
	const source = built.success.request;
	if (subscription.delivery === "projection") {
		subscription.template = source;
	}
	return Result.succeed(source);
}

function prepareStreamRequest(
	transport: Transport,
	subscription: StreamSubscription,
	options?: ApiEndpointStreamOptions,
): Result.Result<
	{
		readonly parser: SseParser;
		readonly request: Request;
		readonly maxFrameSize: number;
	},
	string
> {
	const { lastEventId, maxFrameSize = events.defaultFrameSize } =
		options ?? {};
	const parserResult = createSseParser({
		maxFrameSize,
		...(lastEventId === undefined ? {} : { initialEventId: lastEventId }),
	});
	if (Result.isFailure(parserResult) || maxFrameSize < events.minFrameSize) {
		return Result.fail(
			"The cursor must be valid SSE text and the frame bound must fit a terminal event.",
		);
	}
	const parser = parserResult.success;
	const built = streamTemplate(transport, subscription);
	if (Result.isFailure(built)) {
		return Result.fail(built.failure);
	}
	const prepared = Result.try(() => {
		const source = built.success;
		const request = new Request(source, {
			signal: null,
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
			"The stream request cannot carry the exact lastEventId.",
		);
	}

	return Result.succeed({ parser, request: prepared.success, maxFrameSize });
}

function openEventStream(
	transport: Transport,
	subscription: StreamSubscription,
	request: Request,
	callId: ApiEndpointCallId,
) {
	return Effect.gen(function* () {
		function transportFailure(
			cause: unknown,
			phase: "preparing" | "sent" = "sent",
		) {
			return Effect.fail(
				new EndpointTransportError({
					callId,
					phase,
					cause,
					msg: getErrorMsg(cause) ?? "Event stream request failed.",
				}),
			);
		}
		function send(
			nextRequest: Request,
			version: string,
			followed: boolean,
		) {
			return Effect.gen(function* () {
				let dispatched = false;
				const sent = yield* transport.sendFn({
					apiVersion: version,
					followed,
					request: nextRequest,
					callId,
					onBeforeFetchFn: () => {
						dispatched = true;
						return true;
					},
				});
				if (sent.kind === "ok") {
					return sent;
				}
				if (!dispatched) {
					// The phase describes the entire call. The original mutation
					// may have committed before Vorma prepared the redirected GET.
					return yield* transportFailure(
						sent.cause,
						followed ? "sent" : "preparing",
					);
				}
				return yield* Effect.fail(
					new EndpointStreamInterruptedError({
						callId,
						lastEventId:
							nextRequest.headers.get(
								HTTP_HEADER_LAST_EVENT_ID,
							) ?? "",
						reason: "connect",
						cause: sent.cause,
					}),
				);
			});
		}
		const { apiVersion } = subscription.call;
		const resolved = yield* followEndpointRedirects({
			sent: yield* send(request, apiVersion, false),
			apiVersion,
			callId,
			sendFn: (target, version) => {
				if (subscription.delivery === "projection") {
					subscription.onRedirectFn();
				}
				return send(target, version, true);
			},
		});
		if (Exit.isFailure(resolved)) {
			return yield* Effect.failCause(resolved.cause);
		}
		const input = resolved.value;
		const { response } = input;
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

		return { response, reader, followed: input.followed };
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
			let terminal: "open" | "complete" = "open";
			while (true) {
				if (state.kind === "reading") {
					const read = yield* readSseChunk(reader, (cause) =>
						interrupted("read", cause),
					);
					if (read.done) {
						if (terminal === "complete") {
							onCompleteFn?.();
							return undefined;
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
				if (terminal !== "open") {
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
					terminal = "complete";
					continue;
				}
				if (event.eventType === events.error) {
					// A complete denial is authoritative even if the connection
					// then hangs or breaks. Failing releases the scoped reader.
					return yield* Effect.fail(
						new DeclaredEndpointError({
							callId,
							status: response.status,
							headers: response.headers,
							declaredError: data.success,
						}),
					);
				}
				if (event.eventType !== events.data) {
					return yield* Effect.fail(interrupted("invalid-event"));
				}
				return [
					{
						data: data.success,
						lastEventId: event.id,
						explicitId: frame.explicitId,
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
	subscription: StreamSubscription,
	options?: ApiEndpointStreamOptions,
): Stream.Stream<ApiEndpointEvent<unknown>, ApiEndpointStreamError<unknown>> {
	return Stream.unwrap(
		Effect.gen(function* () {
			const prepared = yield* Effect.try({
				try: () =>
					prepareStreamRequest(transport, subscription, options),
				catch: endpointPreparationError,
			});
			if (Result.isFailure(prepared)) {
				return yield* Effect.fail(
					new InvalidEndpointInputError({ msg: prepared.failure }),
				);
			}
			const callId = createRandomId() as ApiEndpointCallId;
			const { parser, request, maxFrameSize } = prepared.success;
			const { reader, response, followed } = yield* openEventStream(
				transport,
				subscription,
				request,
				callId,
			);
			// A redirect clears the source cursor. The same frame bound
			// already passed validation before the source was sent.
			const initial = followed
				? Result.getOrThrow(createSseParser({ maxFrameSize }))
				: parser;
			return decodeEventStream({
				callId,
				parser: initial,
				response,
				reader,
				onCompleteFn: transport.onCompleteFn,
			});
		}),
	);
}
