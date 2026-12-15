import * as Result from "effect/Result";

/** A failure to obtain secure randomness from Web Crypto. */
export type RandomBytesError =
	/** Runtime does not expose `globalThis.crypto.getRandomValues`. */
	| { readonly kind: "random-unavailable" }
	/** Accessing or calling `crypto.getRandomValues` threw an error. */
	| {
			readonly kind: "random-failed";
			/** Underlying platform exception. */
			readonly cause: unknown;
	  };

/**
 * Fills the entire array using Web Crypto in browsers or Node.js. Requests are
 * split at the platform's 65,536-byte limit. A failure clears the entire array,
 * including bytes from earlier successful requests. An empty array succeeds
 * without consulting the random source.
 */
export function fillRandomBytes(
	output: Uint8Array<ArrayBuffer>,
): Result.Result<void, RandomBytesError> {
	if (output.length === 0) {
		return Result.succeed(undefined);
	}
	// Web Crypto reports platform failures by throwing; this adapter returns them.
	const filled = Result.flatMap(
		Result.try({
			try: (): Result.Result<void, RandomBytesError> => {
				const crypto = globalThis.crypto;
				if (typeof crypto?.getRandomValues !== "function") {
					return Result.fail({ kind: "random-unavailable" });
				}
				for (let offset = 0; offset < output.length; offset += 65_536) {
					crypto.getRandomValues(
						output.subarray(offset, offset + 65_536),
					);
				}
				return Result.succeed(undefined);
			},
			catch: (cause): RandomBytesError => {
				return {
					kind: "random-failed",
					cause,
				};
			},
		}),
		(result) => result,
	);
	if (Result.isFailure(filled)) {
		output.fill(0);
	}
	return filled;
}
