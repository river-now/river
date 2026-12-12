import * as Result from "effect/Result";
import { findUnpairedSurrogate } from "../utf8/index.ts";

/** Offsets count UTF-16 code units from zero. Errors omit the input text. */
export type PercentDecodeError =
	/** The input contains an unpaired UTF-16 surrogate. */
	| {
			readonly kind: "malformed-unicode";
			/** Position of the first unpaired surrogate. */
			readonly offset: number;
	  }
	/** A percent sign lacks two hexadecimal digits. */
	| {
			readonly kind: "invalid-percent-encoding";
			/** Position of the first malformed escape. */
			readonly offset: number;
	  }
	/** The decoded bytes do not form valid UTF-8. */
	| { readonly kind: "invalid-utf8" };

/**
 * Decode UTF-8 percent escapes once. Preserve literal plus signs, slashes,
 * and Unicode text. Reject unpaired surrogates first and malformed escapes
 * before invalid UTF-8.
 */
export function decodePercentText(
	text: string,
): Result.Result<string, PercentDecodeError> {
	const offset = findUnpairedSurrogate(text);
	if (offset !== undefined) {
		return Result.fail({ kind: "malformed-unicode", offset });
	}
	if (!text.includes("%")) {
		return Result.succeed(text);
	}
	const decoded = Result.try(() => decodeURIComponent(text));
	if (Result.isSuccess(decoded)) {
		return Result.succeed(decoded.success);
	}
	const invalid = /%(?![0-9a-fA-F]{2})/.exec(text);
	return invalid === null
		? Result.fail({ kind: "invalid-utf8" })
		: Result.fail({
				kind: "invalid-percent-encoding",
				offset: invalid.index,
			});
}
