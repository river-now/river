import * as Data from "effect/Data";

/** A request construction, transport, or response body error. */
export class FetchError extends Data.TaggedError("FetchError")<{
	/** The original error from the request, transport, or response body. */
	readonly cause: unknown;
}> {}
