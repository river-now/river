import * as Result from "effect/Result";
import type { FetchFn } from "./index.ts";

export type FetchTransport = {
	readonly kind: "global" | "custom";
	readonly fetchFn: FetchFn;
};

/** The platform can require the global object as the receiver. */
export function captureGlobalFetchTransport(
	fetchFn: FetchFn = globalThis.fetch,
): FetchTransport {
	if (typeof fetchFn !== "function") {
		throw new TypeError("No Fetch implementation is available.");
	}
	return {
		kind: "global",
		fetchFn: (request) => Reflect.apply(fetchFn, globalThis, [request]),
	};
}

/** Capture the method and its receiver once. Forward the transport kind
 * with the function when cache policy depends on the transport. */
export function captureFetchTransport(
	options: { readonly fetchFn?: FetchFn } | undefined,
): FetchTransport | undefined {
	const fetchFn = options?.fetchFn;
	if (fetchFn === undefined) {
		return undefined;
	}
	if (typeof fetchFn !== "function") {
		throw new TypeError("The supplied fetchFn must be a function.");
	}
	// The global may be unavailable even when the application supplied its own transport.
	const platformFetch = Result.try(() => globalThis.fetch);
	if (Result.isSuccess(platformFetch) && fetchFn === platformFetch.success) {
		return captureGlobalFetchTransport(fetchFn);
	}
	return {
		kind: "custom",
		fetchFn: (request) => Reflect.apply(fetchFn, options, [request]),
	};
}
