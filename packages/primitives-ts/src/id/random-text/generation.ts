import * as Result from "effect/Result";
import { MAX_RANDOM_TEXT_LENGTH } from "../../contract.ts";
import type { RandomBytesError } from "../../random/secure-bytes/index.ts";

declare const RANDOM_ID_ALPHABET: unique symbol;

/** An alphabet of 2–128 distinct ASCII characters, produced by parsing or a named constant. */
export type RandomTextIdAlphabet = string & {
	readonly [RANDOM_ID_ALPHABET]: true;
};

/** A malformed random-ID alphabet. */
export type RandomTextIdAlphabetError =
	/** Alphabet contains fewer than 2 or more than 128 characters. */
	| { readonly kind: "invalid-alphabet-length" }
	| {
			/** Alphabet character validation failure category. */
			readonly kind:
				| "non-ascii-alphabet"
				| "duplicate-alphabet-character";
			/** Zero-based code-unit index of the offending character in the alphabet string. */
			readonly index: number;
	  };

/** A malformed alphabet, identifier length or a secure-randomness failure. */
export type RandomTextIdError =
	/** Requested identifier length is not a positive integer up to `MAX_RANDOM_TEXT_LENGTH`. */
	| { readonly kind: "invalid-length" }
	| RandomTextIdAlphabetError
	| RandomBytesError;

/** Explicit alphabet and character count for a random text identifier. */
export type RandomTextIdOptions = {
	/** Validated ASCII alphabet from which characters are sampled uniformly. */
	readonly alphabet: RandomTextIdAlphabet;
	/** A positive integer up to 268,435,455. ASCII character and byte counts are equal. */
	readonly length: number;
};

/**
 * Parses distinct ASCII characters without normalization or case conversion.
 * Explicit whitespace and control characters are allowed. Duplicate characters
 * are rejected so that each character has the same sampling probability.
 */
export function parseRandomTextIdAlphabet(
	symbols: string,
): Result.Result<RandomTextIdAlphabet, RandomTextIdAlphabetError> {
	if (
		typeof symbols !== "string" ||
		symbols.length < 2 ||
		symbols.length > 128
	) {
		return Result.fail({ kind: "invalid-alphabet-length" });
	}
	const seen = new Uint32Array(4);
	for (let index = 0; index < symbols.length; index += 1) {
		const code = symbols.charCodeAt(index);
		if (code > 127) {
			return Result.fail({ kind: "non-ascii-alphabet", index });
		}
		const group = code >>> 5;
		const mask = 1 << (code & 31);
		if ((seen[group]! & mask) !== 0) {
			return Result.fail({
				kind: "duplicate-alphabet-character",
				index,
			});
		}
		seen[group]! |= mask;
	}
	return Result.succeed(symbols as RandomTextIdAlphabet);
}

let asciiDecoder: TextDecoder | undefined;

export function generateRandomTextIdWithSource(
	{ alphabet, length }: RandomTextIdOptions,
	randomFillFn: (
		output: Uint8Array<ArrayBuffer>,
	) => Result.Result<void, RandomBytesError>,
): Result.Result<string, RandomTextIdError> {
	if (
		!Number.isSafeInteger(length) ||
		length <= 0 ||
		length > MAX_RANDOM_TEXT_LENGTH
	) {
		return Result.fail({ kind: "invalid-length" });
	}
	// The brand disappears at runtime. Invalid alphabets can otherwise stall rejection sampling.
	const validated = parseRandomTextIdAlphabet(alphabet);
	if (Result.isFailure(validated)) {
		return Result.fail(validated.failure);
	}
	const output = new Uint8Array(length);
	const random = new Uint8Array(Math.min(length, 256));
	const acceptedValues = Math.floor(256 / alphabet.length) * alphabet.length;
	let written = 0;
	while (written < output.length) {
		const chunk = random.subarray(
			0,
			Math.min(output.length - written, random.length),
		);
		const filled = randomFillFn(chunk);
		if (Result.isFailure(filled)) {
			output.fill(0);
			random.fill(0);
			return Result.fail(filled.failure);
		}
		for (const byte of chunk) {
			if (byte < acceptedValues) {
				output[written] = alphabet.charCodeAt(byte % alphabet.length);
				written += 1;
			}
		}
	}
	asciiDecoder ??= new TextDecoder();
	// Every byte is ASCII, so UTF-8 decoding preserves the selected characters.
	const text = asciiDecoder.decode(output);
	output.fill(0);
	random.fill(0);
	return Result.succeed(text);
}
