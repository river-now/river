import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import type * as Scope from "effect/Scope";
import type { FetchRequestOptions } from "../request-init.ts";
import { withRequestFields } from "../request-init.ts";

/** Failed `Request` construction or underlying `fetch` network error. */
export class FetchError extends Data.TaggedError("FetchError")<{
	/** Underlying error thrown while building the `Request` or executing `fetch`. */
	readonly cause: unknown;
}> {}

/** Function signature matching `globalThis.fetch` when called with a `Request`. */
export type FetchFn = (request: Request) => Promise<Response>;

/** Options for a fetch that preserves an input Request's cancellation signal. */
export type FetchInput = {
	/** A URL or a Request. Aborting the original Request also aborts this fetch. */
	readonly request: RequestInfo | URL;
	/** A native options signal cancels the fetch in addition to the input Request's signal. */
	readonly options?: FetchRequestOptions | undefined;
	/** Transport that receives the prepared Request. Defaults to globalThis.fetch. */
	readonly fetchFn?: FetchFn;
};

function send(input: FetchInput, owner: AbortSignal): Promise<Response> {
	const { request: source, options, fetchFn } = input;
	const extra = options?.signal;
	const signals = [owner];
	const fields: RequestInit = {};
	if (typeof source === "object" && "signal" in source) {
		signals.push(source.signal);
		// Providing any RequestInit field (including our cancellation signal)
		// otherwise resets both referrer settings.
		fields.referrer = options?.referrer ?? source.referrer;
		fields.referrerPolicy =
			options?.referrerPolicy ?? source.referrerPolicy;
	}
	if (extra !== undefined && extra !== null) {
		signals.push(extra);
	}
	const signal = signals.length === 1 ? owner : AbortSignal.any(signals);
	signal.throwIfAborted();
	fields.signal = signal;
	const request = new Request(source, withRequestFields({ options, fields }));
	return fetchFn !== undefined ? fetchFn(request) : globalThis.fetch(request);
}

/**
 * Constructs and sends a native `Request` with ordinary Fetch options, tying
 * request cancellation to Effect fiber interruption. Interrupting the fiber
 * aborts the request's `AbortSignal` and settles immediately even if the
 * underlying `fetch` promise never settles. HTTP error statuses succeed with
 * their `Response` value.
 */
export function fetchEffect(
	input: FetchInput,
): Effect.Effect<Response, FetchError> {
	return Effect.tryPromise({
		try: (signal) => send(input, signal),
		catch: (cause) => new FetchError({ cause }),
	});
}

/**
 * Sends a native `Request` with an `AbortSignal` that is bound to the
 * surrounding `Scope`. Closing the scope (including via fiber interruption
 * while reading the response body) aborts both in-flight request headers and
 * subsequent response-body reads such as `response.text()` or `response.body`.
 */
export function fetchScoped(
	input: FetchInput,
): Effect.Effect<Response, FetchError, Scope.Scope> {
	return Effect.gen(function* () {
		const controller = yield* Effect.acquireRelease(
			Effect.sync(() => new AbortController()),
			(owned) => {
				return Effect.sync(() => {
					owned.abort();
				});
			},
		);
		return yield* Effect.tryPromise({
			try: () => send(input, controller.signal),
			catch: (cause) => new FetchError({ cause }),
		}).pipe(
			Effect.onInterrupt(() => {
				return Effect.sync(() => {
					controller.abort();
				});
			}),
		);
	});
}
