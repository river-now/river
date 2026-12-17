import * as Data from "effect/Data";
import * as Duration from "effect/Duration";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Option from "effect/Option";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import * as Stream from "effect/Stream";
import type { ReadableFetchMode } from "../../contract.ts";
import {
	FETCH_CACHE_NO_STORE,
	FETCH_MODE_NO_CORS,
	HTTP_HEADER_ACCEPT,
	HTTP_HEADER_CONTENT_TYPE,
	HTTP_HEADER_LAST_EVENT_ID,
	HTTP_METHOD_GET,
	MAX_TIMER_MILLIS,
	SSE_MEDIA_TYPE,
} from "../../contract.ts";
import { encodeUtf8 } from "../../encoding/utf8/index.ts";
import { fetchScoped } from "../fetch/index.ts";
import type { FetchRequestOptions } from "../request-init.ts";
import { withRequestFields } from "../request-init.ts";
import { trimHttpWhitespace } from "../syntax.ts";
import { createSseParser } from "./parser.ts";
import type { SseEvent, SseParser } from "./parser.ts";

/** Explicit reconnect attempt budget and bounded retry delay settings. */
export type SseReconnectPolicy = {
	/** Maximum number of reconnect attempts allowed across the lifetime of the stream. */
	readonly maxAttempts: number;
	/** Initial reconnect delay in milliseconds and lower bound applied to server `retry:` hints. */
	readonly minDelayMillis: number;
	/** Upper bound in milliseconds applied to reconnect delays, including server `retry:` hints. */
	readonly maxDelayMillis: number;
};

/** Observable connection state reported through `onStateChangeFn`. */
export type SseConnectionState =
	| "connecting"
	| "open"
	| "reconnecting"
	| "closed";

type SseRequestOptions = Omit<
	FetchRequestOptions,
	"method" | "body" | "signal" | "cache" | "mode"
> & {
	readonly mode?: ReadableFetchMode | undefined;
};

/** Explicit transport bounds and reconnect policy for a standard GET stream. */
export type SseClientOptions = {
	/** Target SSE endpoint URL. */
	readonly url: string | URL;
	/**
	 * Fetch options must allow a readable response. Omit method, body, signal, and cache. Every
	 * request uses the `no-store` cache mode. The client sets `Accept` and
	 * `Last-Event-ID`, so headers that contain either name are invalid options.
	 */
	readonly request?: SseRequestOptions | undefined;
	/** Optional Fetch implementation overriding `globalThis.fetch`. */
	readonly fetchFn?: (request: Request) => Promise<Response>;
	/** Maximum allowed input size in bytes for one SSE frame. */
	readonly maxFrameSize: number;
	/** Open deadline in milliseconds, or `undefined` to disable the open deadline. */
	readonly openTimeoutMillis: number | undefined;
	/** Pending-read idle deadline in milliseconds, or `undefined` to disable the idle deadline. */
	readonly idleTimeoutMillis: number | undefined;
	/**
	 * Total reconnect budget across the lifetime of this stream; each reconnect
	 * attempt consumes one attempt from this budget even after an intervening
	 * successful connection.
	 */
	readonly reconnect: SseReconnectPolicy;
	/** Optional callback notified synchronously on connection state transitions. */
	readonly onStateChangeFn?: (state: SseConnectionState) => void;
};

/**
 * Invalid limits, retry settings, timeouts, URL, native Request options, or
 * request headers that contain `Accept` or `Last-Event-ID`.
 */
export class SseOptionsError extends Data.TaggedError("SseOptionsError")<{
	/** Optional underlying error thrown while validating the URL or `Request` options. */
	readonly cause?: unknown;
}> {}

/** Terminal HTTP status error (status other than 200 or 204). */
export class SseHttpStatusError extends Data.TaggedError("SseHttpStatusError")<{
	/** Unexpected HTTP response status code returned by the server. */
	readonly status: number;
}> {}

/** Terminal Content-Type mismatch error (expected `text/event-stream`). */
export class SseContentTypeError extends Data.TaggedError(
	"SseContentTypeError",
)<{
	/** Raw `Content-Type` header value returned by the server, or `undefined` when absent. */
	readonly value: string | undefined;
}> {}

/** Terminal error when a 200 SSE response has no readable body stream. */
export class SseMissingBodyError extends Data.TaggedError(
	"SseMissingBodyError",
)<{}> {}

/** Terminal error when a single SSE frame exceeds `maxFrameSize`. */
export class SseFrameTooLargeError extends Data.TaggedError(
	"SseFrameTooLargeError",
)<{}> {}

/** Fetch cannot send the exact committed event ID in the reconnect request. */
export class SseResumeIdError extends Data.TaggedError(
	"SseResumeIdError",
)<{}> {}

/** Underlying transport failure during Fetch or body reading. */
export class SseTransportError extends Data.TaggedError("SseTransportError")<{
	/** Underlying error thrown by `fetch` or the response body reader. */
	readonly cause: unknown;
}> {}

/** Open or read deadline expired before data arrived. */
export class SseTimeoutError extends Data.TaggedError("SseTimeoutError")<{
	/** Connection phase (`open` or `read`) that timed out. */
	readonly phase: "open" | "read";
}> {}

/** Why the final connection ended when the reconnect budget was exhausted. */
export type SseReconnectExhaustedReason =
	/** The server closed the response stream cleanly before an HTTP 204 end-of-stream signal. */
	| { readonly kind: "eof" }
	/** The attempt failed with a retryable transport or timeout error. */
	| {
			readonly kind: "error";
			/** Last retryable error that exhausted the reconnect budget. */
			readonly error: SseClientError;
	  };

/** Reconnect attempts reached `reconnect.maxAttempts`. */
export class SseReconnectExhaustedError extends Data.TaggedError(
	"SseReconnectExhaustedError",
)<{
	/** Whether reconnect exhaustion followed clean stream EOF or a retryable error. */
	readonly reason: SseReconnectExhaustedReason;
}> {}

/** Terminal failure emitted by an SSE stream. */
export type SseClientError =
	| SseHttpStatusError
	| SseContentTypeError
	| SseMissingBodyError
	| SseFrameTooLargeError
	| SseResumeIdError
	| SseTransportError
	| SseTimeoutError
	| SseReconnectExhaustedError;

type SseResumeState = {
	readonly remainingAttempts: number;
	readonly delayMillis: number;
	readonly lastEventId: string;
};

type BufferedInput =
	| { readonly kind: "awaiting-chunk" }
	| {
			readonly kind: "buffered";
			readonly chunk: Uint8Array;
			readonly offset: number;
	  };

type ActiveAttempt = {
	readonly scope: Scope.Closeable;
	readonly reader: ReadableStreamDefaultReader<Uint8Array>;
	readonly parser: SseParser;
	buffered: BufferedInput;
};

type StreamPhase =
	| { readonly kind: "initial" }
	| { readonly kind: "open"; readonly attempt: ActiveAttempt }
	| { readonly kind: "reconnect-wait"; readonly request: Request };

function checkDelay(value: number): boolean {
	return (
		Number.isSafeInteger(value) && value >= 0 && value <= MAX_TIMER_MILLIS
	);
}

function readResumeFields(
	state: SseResumeState,
	fields: {
		readonly retryMillis: bigint | undefined;
		readonly lastEventId: string;
		readonly policy: SseReconnectPolicy;
	},
): SseResumeState {
	const { retryMillis, policy, lastEventId } = fields;
	const delayMillis =
		retryMillis === undefined
			? state.delayMillis
			: retryMillis > BigInt(policy.maxDelayMillis)
				? policy.maxDelayMillis
				: retryMillis < BigInt(policy.minDelayMillis)
					? policy.minDelayMillis
					: Number(retryMillis);
	return delayMillis === state.delayMillis &&
		lastEventId === state.lastEventId
		? state
		: { ...state, delayMillis, lastEventId };
}

function takeReconnectAttempt(
	state: SseResumeState,
): SseResumeState | undefined {
	return state.remainingAttempts === 0
		? undefined
		: { ...state, remainingAttempts: state.remainingAttempts - 1 };
}

/** Apply a cursor without allowing Fetch to turn it into a different one. */
export function createSseResumeRequest(
	base: Request,
	id: string,
): Result.Result<Request, SseResumeIdError> {
	if (id === "") {
		return Result.succeed(base);
	}
	const encoded = encodeUtf8(id, { invalidText: "reject" });
	if (Result.isFailure(encoded)) {
		return Result.fail(new SseResumeIdError());
	}
	let header = "";
	for (const byte of encoded.success) {
		// Some Fetch implementations accept control bytes that HTTP forbids.
		if ((byte < 0x20 && byte !== 0x09) || byte === 0x7f) {
			return Result.fail(new SseResumeIdError());
		}
		header += String.fromCharCode(byte);
	}
	// Fetch trims boundary whitespace and can omit a header under a request
	// guard. Resuming with a different cursor could skip or replay events.
	const result = Result.try(() => {
		const request = new Request(base);
		request.headers.set(HTTP_HEADER_LAST_EVENT_ID, header);
		return request;
	});
	if (
		Result.isFailure(result) ||
		result.success.headers.get(HTTP_HEADER_LAST_EVENT_ID) !== header
	) {
		return Result.fail(new SseResumeIdError());
	}
	return Result.succeed(result.success);
}

function parseEventStreamBody(
	response: Response,
): Result.Result<ReadableStream<Uint8Array>, SseClientError> {
	if (response.status !== 200) {
		return Result.fail(new SseHttpStatusError({ status: response.status }));
	}
	const contentType = response.headers.get(HTTP_HEADER_CONTENT_TYPE);
	if (
		contentType === null ||
		trimHttpWhitespace(contentType.split(";", 1)[0]!).toLowerCase() !==
			SSE_MEDIA_TYPE
	) {
		return Result.fail(
			new SseContentTypeError({ value: contentType ?? undefined }),
		);
	}
	const body = response.body;
	return body === null
		? Result.fail(new SseMissingBodyError())
		: Result.succeed(body);
}

function validateSseOptions(input: SseClientOptions): Result.Result<
	{
		readonly baseRequest: Request;
		readonly fetchFn: ((request: Request) => Promise<Response>) | undefined;
		readonly maxFrameSize: number;
		readonly openTimeoutMillis: number | undefined;
		readonly idleTimeoutMillis: number | undefined;
		readonly reconnect: SseReconnectPolicy;
		readonly onStateChangeFn:
			| ((state: SseConnectionState) => void)
			| undefined;
	},
	SseOptionsError
> {
	const { maxFrameSize, openTimeoutMillis, idleTimeoutMillis } = input;
	const reconnect = input.reconnect;
	if (!reconnect) {
		return Result.fail(new SseOptionsError({}));
	}
	const { maxAttempts, minDelayMillis, maxDelayMillis } = reconnect;
	if (
		!Number.isSafeInteger(maxFrameSize) ||
		maxFrameSize < 1 ||
		!Number.isSafeInteger(maxAttempts) ||
		maxAttempts < 0 ||
		!checkDelay(minDelayMillis) ||
		!checkDelay(maxDelayMillis) ||
		maxDelayMillis < minDelayMillis ||
		[openTimeoutMillis, idleTimeoutMillis].some(
			(value) =>
				value !== undefined && (!checkDelay(value) || value === 0),
		)
	) {
		return Result.fail(new SseOptionsError({}));
	}
	const initial = Result.try({
		try: () => {
			const options: FetchRequestOptions = input.request ?? {};
			const headers = new Headers(options.headers);
			// Inspect the original fields before the native Request guard can
			// silently remove a header, for example in no-cors mode.
			if (
				options.method !== undefined ||
				options.body !== undefined ||
				options.signal !== undefined ||
				options.cache !== undefined ||
				headers.has(HTTP_HEADER_ACCEPT) ||
				headers.has(HTTP_HEADER_LAST_EVENT_ID)
			) {
				return undefined;
			}
			headers.set(HTTP_HEADER_ACCEPT, SSE_MEDIA_TYPE);
			return new Request(
				input.url,
				withRequestFields({
					options,
					fields: {
						headers,
						method: HTTP_METHOD_GET,
						cache: FETCH_CACHE_NO_STORE,
						body: null,
						signal: null,
					},
				}),
			);
		},
		catch: (cause) => new SseOptionsError({ cause }),
	});
	if (Result.isFailure(initial)) {
		return Result.fail(initial.failure);
	}
	const baseRequest = initial.success;
	if (baseRequest === undefined || baseRequest.mode === FETCH_MODE_NO_CORS) {
		return Result.fail(new SseOptionsError({}));
	}
	return Result.succeed({
		baseRequest,
		fetchFn: input.fetchFn,
		maxFrameSize,
		openTimeoutMillis,
		idleTimeoutMillis,
		reconnect: { maxAttempts, minDelayMillis, maxDelayMillis },
		onStateChangeFn: input.onStateChangeFn,
	});
}

function withOptionalTimeout<A, E>(
	effect: Effect.Effect<A, E>,
	timeoutMillis: number | undefined,
	phase: "open" | "read",
): Effect.Effect<A, E | SseTimeoutError> {
	if (timeoutMillis === undefined) {
		return effect;
	}
	return Effect.flatMap(
		Effect.timeoutOption(effect, Duration.millis(timeoutMillis)),
		(result) => {
			return Option.isSome(result)
				? Effect.succeed(result.value)
				: Effect.fail(new SseTimeoutError({ phase }));
		},
	);
}

/**
 * Creates a pull-driven Effect `Stream` over a standard GET SSE endpoint.
 * No network activity starts until the stream is consumed. Each emitted event
 * suspends further parsing and reads until downstream pulls the next item.
 * Ending or interrupting consumption aborts the active Fetch and cancels its
 * body reader immediately, even during a stalled read.
 *
 * HTTP 204 ends the stream cleanly. Other non-200 statuses, invalid MIME
 * types, missing bodies, and frame-size overflows fail immediately without
 * reconnecting. Transient transport errors, deadlines, and EOFs consume the
 * lifetime `reconnect` budget and resume with `Last-Event-ID`. If Fetch cannot
 * send the exact ID, for example because it starts or ends with a space or
 * tab, the stream fails with `SseResumeIdError` before sending a new request.
 */
export function createSseStream(
	input: SseClientOptions,
): Stream.Stream<SseEvent, SseOptionsError | SseClientError> {
	const validated = validateSseOptions(input);
	if (Result.isFailure(validated)) {
		return Stream.fail(validated.failure);
	}
	const config = validated.success;

	return Stream.unwrap(
		Effect.gen(function* () {
			const streamScope = yield* Effect.scope;
			let reportedState: SseConnectionState | undefined;

			function reportState(next: SseConnectionState): void {
				if (reportedState === "closed" || reportedState === next) {
					return;
				}
				reportedState = next;
				config.onStateChangeFn?.(next);
			}

			yield* Effect.addFinalizer(() => {
				return Effect.sync(() => {
					reportState("closed");
				});
			});

			let resume: SseResumeState = {
				lastEventId: "",
				delayMillis: config.reconnect.minDelayMillis,
				remainingAttempts: config.reconnect.maxAttempts,
			};

			function scheduleReconnect(
				reason: SseReconnectExhaustedReason,
			): Effect.Effect<
				StreamPhase,
				SseReconnectExhaustedError | SseResumeIdError
			> {
				const next = takeReconnectAttempt(resume);
				if (next === undefined) {
					return Effect.fail(
						new SseReconnectExhaustedError({ reason }),
					);
				}
				const request = createSseResumeRequest(
					config.baseRequest,
					next.lastEventId,
				);
				if (Result.isFailure(request)) {
					return Effect.fail(request.failure);
				}
				resume = next;
				reportState("reconnecting");
				return Effect.succeed({
					kind: "reconnect-wait",
					request: request.success,
				});
			}

			function openAttempt(
				request: Request,
			): Effect.Effect<
				| { readonly kind: "opened"; readonly attempt: ActiveAttempt }
				| { readonly kind: "ended" }
				| { readonly kind: "retry"; readonly cause: SseClientError },
				SseClientError
			> {
				return Effect.gen(function* () {
					const attemptScope = yield* Scope.fork(
						streamScope,
						"sequential",
					);

					const fetchEffect = Scope.provide(
						fetchScoped({
							request,
							...(config.fetchFn === undefined
								? {}
								: { fetchFn: config.fetchFn }),
						}).pipe(
							Effect.mapError((error) => {
								return new SseTransportError({
									cause: error.cause,
								});
							}),
						),
						attemptScope,
					);

					const opened = yield* Effect.result(
						withOptionalTimeout(
							fetchEffect,
							config.openTimeoutMillis,
							"open",
						),
					);
					if (Result.isFailure(opened)) {
						yield* Scope.close(attemptScope, Exit.void);
						return { kind: "retry", cause: opened.failure };
					}

					const response = opened.success;
					if (response.status === 204) {
						yield* Scope.close(attemptScope, Exit.void);
						return { kind: "ended" };
					}

					const body = parseEventStreamBody(response);
					if (Result.isFailure(body)) {
						void response.body?.cancel().catch(() => undefined);
						yield* Scope.close(attemptScope, Exit.void);
						return yield* Effect.fail(body.failure);
					}

					const parser = createSseParser({
						maxFrameSize: config.maxFrameSize,
						initialEventId: resume.lastEventId,
					});
					if (Result.isFailure(parser)) {
						yield* Scope.close(attemptScope, Exit.void);
						return yield* Effect.die(
							new Error(
								"Retained SSE parser configuration became invalid",
							),
						);
					}

					const readerResult = Result.try(() =>
						body.success.getReader(),
					);
					if (Result.isFailure(readerResult)) {
						void response.body?.cancel().catch(() => undefined);
						yield* Scope.close(attemptScope, Exit.void);
						return {
							kind: "retry",
							cause: new SseTransportError({
								cause: readerResult.failure,
							}),
						};
					}
					const reader = readerResult.success;
					yield* Scope.addFinalizer(
						attemptScope,
						Effect.sync(() => {
							// Cancellation finishes pending reads synchronously. The
							// underlying source's cleanup promise can stay pending.
							void reader.cancel().catch(() => undefined);
							reader.releaseLock();
						}),
					);

					reportState("open");
					return {
						kind: "opened",
						attempt: {
							scope: attemptScope,
							reader,
							parser: parser.success,
							buffered: { kind: "awaiting-chunk" },
						},
					};
				});
			}

			function pullNext(
				initialPhase: StreamPhase,
			): Effect.Effect<
				readonly [SseEvent, StreamPhase] | undefined,
				SseClientError
			> {
				return Effect.gen(function* () {
					let phase = initialPhase;
					while (true) {
						if (
							phase.kind === "initial" ||
							phase.kind === "reconnect-wait"
						) {
							if (phase.kind === "reconnect-wait") {
								yield* Effect.sleep(
									Duration.millis(resume.delayMillis),
								);
							} else {
								reportState("connecting");
							}
							const result = yield* openAttempt(
								phase.kind === "initial"
									? config.baseRequest
									: phase.request,
							);
							if (result.kind === "ended") {
								return undefined;
							}
							if (result.kind === "retry") {
								phase = yield* scheduleReconnect({
									kind: "error",
									error: result.cause,
								});
								continue;
							}
							phase = { kind: "open", attempt: result.attempt };
							continue;
						}

						const { attempt } = phase;
						if (attempt.buffered.kind === "buffered") {
							const buffered = attempt.buffered;
							const parsed = attempt.parser.readFrame({
								chunk: buffered.chunk,
								offset: buffered.offset,
							});
							if (Result.isFailure(parsed)) {
								yield* Scope.close(attempt.scope, Exit.void);
								return yield* Effect.fail(
									new SseFrameTooLargeError(),
								);
							}
							attempt.buffered =
								parsed.success.offset === buffered.chunk.length
									? { kind: "awaiting-chunk" }
									: {
											kind: "buffered",
											chunk: buffered.chunk,
											offset: parsed.success.offset,
										};
							resume = readResumeFields(resume, {
								retryMillis: attempt.parser.getRetryMillis(),
								lastEventId: attempt.parser.getLastEventId(),
								policy: config.reconnect,
							});
							if (parsed.success.frame?.event !== undefined) {
								return [
									parsed.success.frame.event,
									phase,
								] as const;
							}
							continue;
						}

						const readChunk = Effect.tryPromise({
							try: () => attempt.reader.read(),
							catch: (cause) => new SseTransportError({ cause }),
						});

						const read = yield* Effect.result(
							withOptionalTimeout(
								readChunk,
								config.idleTimeoutMillis,
								"read",
							),
						);

						if (Result.isFailure(read) || read.success.done) {
							yield* Scope.close(attempt.scope, Exit.void);
							phase = yield* scheduleReconnect(
								Result.isFailure(read)
									? { kind: "error", error: read.failure }
									: { kind: "eof" },
							);
							continue;
						}

						if (read.success.value.length > 0) {
							attempt.buffered = {
								kind: "buffered",
								chunk: read.success.value,
								offset: 0,
							};
						}
					}
				});
			}

			return Stream.unfold<StreamPhase, SseEvent, SseClientError, never>(
				{ kind: "initial" },
				pullNext,
			);
		}),
	);
}
