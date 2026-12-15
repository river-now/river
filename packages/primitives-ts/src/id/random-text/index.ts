import type * as Result from "effect/Result";
import {
	HEX_LOWER_ALPHABET,
	BASE64URL_ALPHABET,
	RANDOM_LOWERCASE_ALPHANUMERIC,
	RANDOM_MIXED_CASE_ALPHANUMERIC,
} from "../../contract.ts";
import { fillRandomBytes } from "../../random/secure-bytes/index.ts";
import { generateRandomTextIdWithSource } from "./generation.ts";
import type {
	RandomTextIdAlphabet,
	RandomTextIdAlphabetError,
	RandomTextIdError,
	RandomTextIdOptions,
} from "./generation.ts";

export type {
	RandomTextIdAlphabet,
	RandomTextIdAlphabetError,
	RandomTextIdError,
	RandomTextIdOptions,
};

/** Explicit alphabet choices; custom alphabets use parseRandomTextIdAlphabet. */
export const RANDOM_TEXT_ID_ALPHABETS = {
	lowercaseHex: HEX_LOWER_ALPHABET as RandomTextIdAlphabet,
	lowercaseAlphanumeric:
		RANDOM_LOWERCASE_ALPHANUMERIC as RandomTextIdAlphabet,
	mixedCaseAlphanumeric:
		RANDOM_MIXED_CASE_ALPHANUMERIC as RandomTextIdAlphabet,
	base64Url: BASE64URL_ALPHABET as RandomTextIdAlphabet,
} as const;

export { parseRandomTextIdAlphabet } from "./generation.ts";

/**
 * Generates exactly length characters with unbiased secure sampling. The result
 * has length * log2(alphabet.length) bits of entropy and contains no timestamp.
 * It is ordinary public text; applications with persistent ID namespaces must
 * handle collisions. Memory exhaustion remains a runtime allocation failure.
 * Callers must pass a validated `RandomTextIdAlphabet` from
 * `RANDOM_TEXT_ID_ALPHABETS` or `parseRandomTextIdAlphabet`.
 */
export function generateRandomTextId(
	options: RandomTextIdOptions,
): Result.Result<string, RandomTextIdError> {
	return generateRandomTextIdWithSource(options, fillRandomBytes);
}
