import * as Result from "effect/Result";
import {
	HEX_LOWER_ALPHABET,
	HEX_UPPER_ALPHABET,
	BASE64_ALPHABET,
	BASE64URL_ALPHABET,
	BASE32_ALPHABET,
	BASE32_LOWER_ALPHABET,
	CROCKFORD_ALPHABET,
	BASE58_ALPHABET,
} from "../../contract.ts";

/** Each encoding defines exactly one accepted spelling, including case and padding. */
export type ByteEncoding =
	| "hex-lower"
	| "hex-upper"
	| "base64"
	| "base64-unpadded"
	| "base64url"
	| "base64url-unpadded"
	| "base32"
	| "base32-unpadded"
	| "base32-lower-unpadded"
	| "crockford-base32"
	| "base58-bitcoin";

/** Errors contain positions and categories, never input or decoded content. */
export type ByteDecodeError =
	| {
			/** Length, padding, buffer-size, or limit failure category. */
			readonly kind:
				| "invalid-length"
				| "invalid-padding"
				| "output-too-small"
				| "invalid-limit";
	  }
	| {
			/** Symbol or trailing-bit failure category with an offending offset. */
			readonly kind: "invalid-symbol" | "nonzero-trailing-bits";
			/** Zero-based code-unit index in the encoded input where decoding failed. */
			readonly index: number;
	  };

const FIXED_WIDTH_ENCODINGS = {
	"hex-lower": {
		alphabet: HEX_LOWER_ALPHABET,
		bitsPerSymbol: 4,
		paddingMultiple: 1,
	},
	"hex-upper": {
		alphabet: HEX_UPPER_ALPHABET,
		bitsPerSymbol: 4,
		paddingMultiple: 1,
	},
	base64: {
		alphabet: BASE64_ALPHABET,
		bitsPerSymbol: 6,
		paddingMultiple: 4,
	},
	"base64-unpadded": {
		alphabet: BASE64_ALPHABET,
		bitsPerSymbol: 6,
		paddingMultiple: 1,
	},
	base64url: {
		alphabet: BASE64URL_ALPHABET,
		bitsPerSymbol: 6,
		paddingMultiple: 4,
	},
	"base64url-unpadded": {
		alphabet: BASE64URL_ALPHABET,
		bitsPerSymbol: 6,
		paddingMultiple: 1,
	},
	base32: {
		alphabet: BASE32_ALPHABET,
		bitsPerSymbol: 5,
		paddingMultiple: 8,
	},
	"base32-unpadded": {
		alphabet: BASE32_ALPHABET,
		bitsPerSymbol: 5,
		paddingMultiple: 1,
	},
	"base32-lower-unpadded": {
		alphabet: BASE32_LOWER_ALPHABET,
		bitsPerSymbol: 5,
		paddingMultiple: 1,
	},
	"crockford-base32": {
		alphabet: CROCKFORD_ALPHABET,
		bitsPerSymbol: 5,
		paddingMultiple: 1,
	},
} as const;

/**
 * Encodes bytes without changing them. Crockford uses MSB-first byte groups and
 * right zero bits, without aliases, separators, or a check symbol. Base58 uses
 * Bitcoin's alphabet and preserves leading zeros; it has no Base58Check checksum.
 */
export function encodeBytes(
	bytes: Uint8Array,
	{ encoding }: { readonly encoding: ByteEncoding },
): string {
	if (encoding === "base58-bitcoin") {
		return encodeBase58(bytes);
	}
	const { alphabet, bitsPerSymbol, paddingMultiple } =
		FIXED_WIDTH_ENCODINGS[encoding];
	let accumulator = 0;
	let availableBits = 0;
	let output = "";
	for (const byte of bytes) {
		accumulator = (accumulator << 8) | byte;
		availableBits += 8;
		while (availableBits >= bitsPerSymbol) {
			availableBits -= bitsPerSymbol;
			output +=
				alphabet[
					(accumulator >>> availableBits) & ((1 << bitsPerSymbol) - 1)
				];
		}
	}
	if (availableBits > 0) {
		output +=
			alphabet[
				(accumulator << (bitsPerSymbol - availableBits)) &
					((1 << bitsPerSymbol) - 1)
			];
	}
	return output.padEnd(
		Math.ceil(output.length / paddingMultiple) * paddingMultiple,
		"=",
	);
}

/**
 * Decodes canonical text with an explicit allocation limit in bytes. Whitespace,
 * prefixes, alternate case, misplaced padding, and nonzero unused bits fail.
 * Encoded strings and returned arrays are ordinary application-owned values.
 * `maxDecodedSize` must be a nonnegative safe integer. Base58 conversion takes
 * quadratic work, so choose a limit appropriate for identifiers or keys and use
 * Base64 for large payloads. Allocation failures remain runtime failures.
 */
export function decodeBytes(
	text: string,
	{
		encoding,
		maxDecodedSize,
	}: {
		readonly encoding: ByteEncoding;
		readonly maxDecodedSize: number;
	},
): Result.Result<Uint8Array, ByteDecodeError> {
	const size = getDecodeBufferSize(text, { encoding, maxDecodedSize });
	if (Result.isFailure(size)) {
		return Result.fail(size.failure);
	}
	const output = new Uint8Array(size.success);
	const result = decodeValidatedBuffer(text, {
		encoding,
		decodedSize: size.success,
		output,
	});
	if (Result.isFailure(result)) {
		output.fill(0);
		return Result.fail(result.failure);
	}
	if (result.success === output.length) {
		return Result.succeed(output);
	}
	const exact = output.slice(0, result.success);
	output.fill(0);
	return Result.succeed(exact);
}

/**
 * Decodes into a caller-owned array and returns the written length. The entire
 * output is cleared on failure; bytes after the result are unchanged on success.
 * Input/output overlap cannot occur because the input is a JavaScript string.
 */
export function decodeBytesInto(
	text: string,
	{
		encoding,
		output,
	}: { readonly encoding: ByteEncoding; readonly output: Uint8Array },
): Result.Result<number, ByteDecodeError> {
	const size = getDecodeBufferSize(text, {
		encoding,
		maxDecodedSize: output.length,
	});
	if (Result.isFailure(size)) {
		output.fill(0);
		return size;
	}
	const result = decodeValidatedBuffer(text, {
		encoding,
		decodedSize: size.success,
		output,
	});
	if (Result.isFailure(result)) {
		output.fill(0);
	}
	return result;
}

function getDecodeBufferSize(
	text: string,
	options: {
		readonly encoding: ByteEncoding;
		readonly maxDecodedSize: number;
	},
): Result.Result<number, ByteDecodeError> {
	const limit = options.maxDecodedSize;
	if (!Number.isSafeInteger(limit) || limit < 0) {
		return Result.fail({ kind: "invalid-limit" });
	}
	if (options.encoding === "base58-bitcoin") {
		if (text.length > Math.floor(limit * 1.38) + 1) {
			return Result.fail({ kind: "output-too-small" });
		}
		return Result.succeed(Math.min(text.length, limit));
	}
	const { bitsPerSymbol, paddingMultiple } =
		FIXED_WIDTH_ENCODINGS[options.encoding];
	const firstPadding = text.indexOf("=");
	const symbolCount = firstPadding < 0 ? text.length : firstPadding;
	const padding = text.length - symbolCount;
	if (
		padding !==
		(paddingMultiple - (symbolCount % paddingMultiple)) % paddingMultiple
	) {
		return Result.fail({ kind: "invalid-padding" });
	}
	for (let index = symbolCount; index < text.length; index++) {
		if (text[index] !== "=") {
			return Result.fail({ kind: "invalid-padding" });
		}
	}
	const size = Math.floor((symbolCount * bitsPerSymbol) / 8);
	if (Math.ceil((size * 8) / bitsPerSymbol) !== symbolCount) {
		return Result.fail({ kind: "invalid-length" });
	}
	if (size > limit) {
		return Result.fail({ kind: "output-too-small" });
	}
	return Result.succeed(size);
}

function decodeValidatedBuffer(
	text: string,
	options: {
		readonly encoding: ByteEncoding;
		readonly decodedSize: number;
		readonly output: Uint8Array;
	},
): Result.Result<number, ByteDecodeError> {
	if (options.encoding === "base58-bitcoin") {
		return decodeBase58Into(text, options.output);
	}
	const { alphabet, bitsPerSymbol } = FIXED_WIDTH_ENCODINGS[options.encoding];
	let accumulator = 0;
	let availableBits = 0;
	let written = 0;
	const symbolCount = Math.ceil((options.decodedSize * 8) / bitsPerSymbol);
	for (let index = 0; index < symbolCount; index++) {
		const value = alphabet.indexOf(text[index]!);
		if (value < 0) {
			return Result.fail({ kind: "invalid-symbol", index });
		}
		accumulator = (accumulator << bitsPerSymbol) | value;
		availableBits += bitsPerSymbol;
		if (availableBits >= 8) {
			availableBits -= 8;
			options.output[written++] = accumulator >>> availableBits;
		}
	}
	if ((accumulator & ((1 << availableBits) - 1)) !== 0) {
		return Result.fail({
			kind: "nonzero-trailing-bits",
			index: symbolCount - 1,
		});
	}
	return Result.succeed(written);
}

function encodeBase58(bytes: Uint8Array): string {
	let leadingZeros = 0;
	while (leadingZeros < bytes.length && bytes[leadingZeros] === 0) {
		leadingZeros++;
	}
	const digits = new Uint8Array(
		Math.ceil((bytes.length - leadingZeros) * 1.38),
	);
	let used = 0;
	for (let index = leadingZeros; index < bytes.length; index++) {
		let carry = bytes[index]!;
		for (let digit = 0; digit < used; digit++) {
			carry += digits[digit]! * 256;
			digits[digit] = carry % 58;
			carry = Math.floor(carry / 58);
		}
		while (carry > 0) {
			digits[used++] = carry % 58;
			carry = Math.floor(carry / 58);
		}
	}
	let output = BASE58_ALPHABET[0]!.repeat(leadingZeros);
	for (let index = used - 1; index >= 0; index--) {
		output += BASE58_ALPHABET[digits[index]!];
	}
	digits.fill(0);
	return output;
}

function decodeBase58Into(
	text: string,
	output: Uint8Array,
): Result.Result<number, ByteDecodeError> {
	let leadingZeros = 0;
	while (
		leadingZeros < text.length &&
		text[leadingZeros] === BASE58_ALPHABET[0]
	) {
		leadingZeros++;
	}
	if (leadingZeros > output.length) {
		return Result.fail({ kind: "output-too-small" });
	}
	let used = 0;
	for (let index = leadingZeros; index < text.length; index++) {
		let carry = BASE58_ALPHABET.indexOf(text[index]!);
		if (carry < 0) {
			return Result.fail({ kind: "invalid-symbol", index });
		}
		for (let byte = 0; byte < used; byte++) {
			carry += output[byte]! * 58;
			output[byte] = carry & 255;
			carry >>>= 8;
		}
		while (carry > 0) {
			if (used + leadingZeros === output.length) {
				return Result.fail({ kind: "output-too-small" });
			}
			output[used++] = carry & 255;
			carry >>>= 8;
		}
	}
	output.subarray(0, used).reverse();
	output.copyWithin(leadingZeros, 0, used);
	output.fill(0, 0, leadingZeros);
	return Result.succeed(used + leadingZeros);
}
