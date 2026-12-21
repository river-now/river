import * as Effect from "effect/Effect";
import type * as Scope from "effect/Scope";
import { DOM_EVENT_ABORT, FETCH_CACHE_ONLY_IF_CACHED } from "../../contract.ts";
import type { FetchRequestOptions } from "../request-init.ts";
import { withRequestFields } from "../request-init.ts";
import { FetchError } from "./error.ts";
import { captureFetchTransport } from "./transport.ts";

export { FetchError } from "./error.ts";
export { readResponseText } from "./read-text.ts";

/** Function signature matching `globalThis.fetch` when called with a `Request`. */
export type FetchFn = (request: Request) => Promise<Response>;

/** Options for a fetch that preserves an input Request's cancellation signal. */
export type FetchInput = {
	/** A URL or a Request. Aborting the original Request also aborts this fetch. */
	readonly request: RequestInfo | URL;
	/** A native options signal cancels the fetch in addition to the input Request's signal. */
	readonly options?: FetchRequestOptions | undefined;
	/** The default transport is globalThis.fetch. Cache-only requests require a
	 * custom transport that never uses the network for those requests. After delivery,
	 * custom transports must honor the request signal during body reads. */
	readonly fetchFn?: FetchFn;
};

function ownBody(input: {
	readonly requestSignal: AbortSignal;
	readonly owner: AbortSignal;
	readonly body: NonNullable<Response["body"]>;
}): void {
	const { body, requestSignal, owner } = input;
	function cancelBody(): void {
		// An active reader owns its lock and must cancel its own reads.
		if (!body.locked) {
			void body.cancel().catch(() => undefined);
		}
	}
	if (requestSignal.aborted) {
		cancelBody();
	} else {
		owner.addEventListener(DOM_EVENT_ABORT, cancelBody, { once: true });
	}
}

function send(input: FetchInput, owner: AbortSignal): Promise<Response> {
	const { request: source, options } = input;
	const transport = captureFetchTransport(input);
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
	// Request construction reads options that can cancel the operation.
	signal.throwIfAborted();
	// Some Fetch implementations accept cache-only mode and still use the network.
	if (
		transport?.kind !== "custom" &&
		request.cache === FETCH_CACHE_ONLY_IF_CACHED
	) {
		throw new TypeError(
			"A cache-only request requires a custom fetchFn that honors cache-only mode.",
		);
	}
	const fetchFn = transport?.fetchFn;
	const reply =
		fetchFn !== undefined ? fetchFn(request) : globalThis.fetch(request);
	// A custom host may ignore cancellation and never settle. Observe the
	// combined signal until delivery, even if the host aborts during dispatch.
	return new Promise<Response>((resolve, reject) => {
		function abort(): void {
			reject(signal.reason);
		}
		if (signal.aborted) {
			abort();
		} else {
			signal.addEventListener(DOM_EVENT_ABORT, abort, { once: true });
		}
		void reply
			.then((response) => {
				const body = response.body;
				signal.removeEventListener(DOM_EVENT_ABORT, abort);
				// Transfer the body to the Effect owner before resuming the caller.
				// A long-lived application signal must not retain each response.
				if (body !== null) {
					ownBody({ requestSignal: signal, owner, body });
				}
				signal.throwIfAborted();
				resolve(response);
			})
			.catch((cause: unknown) => {
				signal.removeEventListener(DOM_EVENT_ABORT, abort);
				reject(cause);
			});
	});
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
 * Consume the response inside the surrounding scope. Closing the scope aborts
 * the native request and cancels unlocked bodies, including late responses
 * from custom transports. If a custom stream ignores the request signal, its
 * reader must handle interruption. Use `readResponseText` for text bodies.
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
