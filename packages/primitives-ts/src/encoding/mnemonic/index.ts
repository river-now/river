import { blake3 } from "@noble/hashes/blake3.js";
import * as Result from "effect/Result";
import { MNEMONIC_CHECKSUM_DOMAIN } from "../../contract.ts";
import { ENGLISH_WORDS } from "../english-words.ts";

/** Failures contain no mnemonic words or decoded bytes. */
export type MnemonicDecodeError =
	| {
			/** Limit, output-size, format, version, padding, or checksum failure category. */
			readonly kind:
				| "invalid-limit"
				| "output-too-small"
				| "invalid-mnemonic-format"
				| "unsupported-version"
				| "nonzero-padding"
				| "checksum-mismatch";
	  }
	/** Word at `wordIndex` is not in the BIP39 English word list. */
	| {
			readonly kind: "unknown-word";
			/** Zero-based index of the unrecognized word in the mnemonic phrase. */
			readonly wordIndex: number;
	  };

let wordIndices: Map<string, number> | undefined;
let checksumDomain: Uint8Array | undefined;

function getWordIndices(): Map<string, number> {
	wordIndices ??= new Map(ENGLISH_WORDS.map((word, index) => [word, index]));
	return wordIndices;
}

function getChecksumDomain(): Uint8Array {
	checksumDomain ??= new TextEncoder().encode(MNEMONIC_CHECKSUM_DOMAIN);
	return checksumDomain;
}

/**
 * Encodes arbitrary bytes in the Primitives mnemonic byte format. This is not
 * a BIP39 wallet mnemonic or seed derivation. Words use the BIP39 English list,
 * lowercase spelling, and single ASCII spaces. The checksum detects accidental
 * transcription errors; it does not authenticate data.
 *
 * The first word's index is 11 * version + padding, with version zero and 0–10
 * right zero bits. Data words encode MSB-first 11-bit groups. Two final words
 * encode the first 22 bits of BLAKE3(domain || u64be(byteLength) || bytes), with
 * domain "mnemonic-codec/v1/checksum". Empty input has three words.
 *
 * Applications importing this entry must declare `@noble/hashes` themselves.
 * The optional peer is required for this entry's BLAKE3 checksum. Other entries,
 * including random-word IDs, do not import the hashing dependency.
 */
export function encodeBytesAsMnemonic(bytes: Uint8Array): string {
	const padding = (11 - (((bytes.length % 11) * 8) % 11)) % 11;
	let text = ENGLISH_WORDS[padding]!;
	let accumulator = 0;
	let bits = 0;
	for (const byte of bytes) {
		accumulator = (accumulator << 8) | byte;
		bits += 8;
		if (bits >= 11) {
			bits -= 11;
			text += ` ${ENGLISH_WORDS[(accumulator >>> bits) & 2047]}`;
		}
	}
	if (bits > 0) {
		text += ` ${ENGLISH_WORDS[(accumulator << (11 - bits)) & 2047]}`;
	}
	const checksum = computeChecksum(bytes);
	return `${text} ${ENGLISH_WORDS[checksum >>> 11]} ${ENGLISH_WORDS[checksum & 2047]}`;
}

/**
 * Decodes canonical mnemonic text with an explicit decoded-byte allocation
 * limit. Applications must declare this entry's `@noble/hashes` peer.
 */
export function decodeMnemonicToBytes(
	text: string,
	options: { readonly maxDecodedSize: number },
): Result.Result<Uint8Array, MnemonicDecodeError> {
	const parsed = parseMnemonicWords(text, options.maxDecodedSize);
	if (Result.isFailure(parsed)) {
		return Result.fail(parsed.failure);
	}
	const output = new Uint8Array(parsed.success.size);
	const result = decodeWordsInto(parsed.success, output);
	if (Result.isFailure(result)) {
		output.fill(0);
		return Result.fail(result.failure);
	}
	return Result.succeed(output);
}

/**
 * Decodes into a caller-owned array and returns the written length. The entire
 * output is cleared on failure; bytes after the result are unchanged on success.
 * Applications must declare this entry's `@noble/hashes` peer.
 */
export function decodeMnemonicIntoBytes(
	text: string,
	{ output }: { readonly output: Uint8Array },
): Result.Result<number, MnemonicDecodeError> {
	const parsed = parseMnemonicWords(text, output.length);
	if (Result.isFailure(parsed)) {
		output.fill(0);
		return Result.fail(parsed.failure);
	}
	const result = decodeWordsInto(parsed.success, output);
	if (Result.isFailure(result)) {
		output.fill(0);
	}
	return result;
}

type ParsedMnemonic = {
	readonly words: ReadonlyArray<string>;
	readonly size: number;
};
function parseMnemonicWords(
	text: string,
	limit: number,
): Result.Result<ParsedMnemonic, MnemonicDecodeError> {
	if (!Number.isSafeInteger(limit) || limit < 0) {
		return Result.fail({ kind: "invalid-limit" });
	}
	if (text.length > (Math.ceil((limit * 8) / 11) + 3) * 9 - 1) {
		return Result.fail({ kind: "output-too-small" });
	}
	const words = text.split(" ");
	if (words.length < 3 || words.some((word) => word.length === 0)) {
		return Result.fail({ kind: "invalid-mnemonic-format" });
	}
	const header = getWordIndices().get(words[0]!);
	if (header === undefined) {
		return Result.fail({ kind: "unknown-word", wordIndex: 0 });
	}
	if (header >= 11) {
		return Result.fail({ kind: "unsupported-version" });
	}
	const bits = (words.length - 3) * 11 - header;
	if (bits < 0 || bits % 8 !== 0 || (bits === 0 && header !== 0)) {
		return Result.fail({ kind: "invalid-mnemonic-format" });
	}
	if (bits / 8 > limit) {
		return Result.fail({ kind: "output-too-small" });
	}
	return Result.succeed({ words, size: bits / 8 });
}
function decodeWordsInto(
	parsed: ParsedMnemonic,
	output: Uint8Array,
): Result.Result<number, MnemonicDecodeError> {
	const indices = getWordIndices();
	let accumulator = 0;
	let bits = 0;
	let written = 0;
	let checksum = 0;
	for (let index = 1; index < parsed.words.length; index++) {
		const value = indices.get(parsed.words[index]!);
		if (value === undefined) {
			return Result.fail({
				kind: "unknown-word",
				wordIndex: index,
			});
		}
		if (index >= parsed.words.length - 2) {
			checksum = (checksum << 11) | value;
			continue;
		}
		accumulator = (accumulator << 11) | value;
		bits += 11;
		while (bits >= 8 && written < parsed.size) {
			bits -= 8;
			output[written++] = accumulator >>> bits;
		}
		accumulator &= (1 << bits) - 1;
	}
	if (accumulator !== 0) {
		return Result.fail({ kind: "nonzero-padding" });
	}
	if (computeChecksum(output.subarray(0, parsed.size)) !== checksum) {
		return Result.fail({ kind: "checksum-mismatch" });
	}
	return Result.succeed(parsed.size);
}
function computeChecksum(bytes: Uint8Array): number {
	const size = new Uint8Array(8);
	new DataView(size.buffer).setBigUint64(0, BigInt(bytes.length));
	const hasher = blake3.create();
	hasher.update(getChecksumDomain()).update(size).update(bytes);
	const digest = hasher.digest();
	const checksum =
		((digest[0]! << 16) | (digest[1]! << 8) | digest[2]!) >>> 2;
	digest.fill(0);
	hasher.destroy();
	return checksum;
}
