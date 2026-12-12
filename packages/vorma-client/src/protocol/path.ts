import * as Result from "effect/Result";
import { decodePercentText } from "primitives-ts/encoding/percent";
import { findUnpairedSurrogate } from "primitives-ts/encoding/utf8";
import { PATTERN_PROTOCOL } from "./contract.ts";

/*
Path wire encoding. A request pathname, a route pattern, and a param each
have one canonical spelling: well-formed Unicode, percent-encoded with the
characters of `encodeWireText`. The matcher consumes only that spelling.
*/

/** Validation error returned when encoding or decoding a route path or wire segment fails. */
export type PathWireError =
	/** Path or route pattern does not begin with `/`. */
	| {
			readonly kind: "path-must-be-absolute";
			/** Relative path or pattern text that failed validation. */
			readonly path: string;
	  }
	/** Percent escape in a wire segment is truncated or has non-hexadecimal digits. */
	| {
			readonly kind: "malformed-percent-encoding";
			/** Wire segment containing the invalid `%` escape. */
			readonly segment: string;
			/** Zero-based code-unit index of the malformed `%` escape within `segment`. */
			readonly offset: number;
	  }
	/** Percent-decoded bytes of a wire segment are not valid UTF-8. */
	| {
			readonly kind: "invalid-percent-encoded-utf8";
			/** Wire segment containing invalid UTF-8 byte escapes. */
			readonly segment: string;
	  }
	/** Input string contains an unpaired UTF-16 surrogate code unit. */
	| {
			readonly kind: "malformed-unicode";
			/** Input string containing the unpaired surrogate. */
			readonly value: string;
			/** Zero-based UTF-16 code-unit index of the unpaired surrogate within `value`. */
			readonly offset: number;
	  }
	/** Dynamic or splat path segment is empty. */
	| { readonly kind: "empty-path-segment" }
	/** Path segment is `.` or `..`, which URL normalization would remove. */
	| {
			readonly kind: "dot-path-segment";
			/** Forbidden dot segment (`"."` or `".."`). */
			readonly value: "." | "..";
	  }
	/** Single path wire segment contains a literal `/` separator. */
	| {
			readonly kind: "path-segment-contains-separator";
			/** Offending wire segment containing `/`. */
			readonly segment: string;
	  }
	/** Authored route pattern contains a literal `.` or `..` static segment. */
	| {
			readonly kind: "static-dot-path-segment";
			/** Authored route pattern containing the dot segment. */
			readonly pattern: string;
			/** Offending static dot segment (`"."` or `".."`). */
			readonly segment: "." | "..";
	  };

/** Converts an absolute request pathname to the canonical spelling used for matching. */
export function canonicalizeRequestPath(
	path: string,
): Result.Result<string, PathWireError> {
	if (!path.startsWith("/")) {
		return Result.fail({ kind: "path-must-be-absolute", path });
	}
	const wellFormed = checkWellFormedUnicode(path);
	if (Result.isFailure(wellFormed)) {
		return Result.fail(wellFormed.failure);
	}
	const encoded: Array<string> = [];
	for (const segment of path.split("/")) {
		if (segment === "") {
			encoded.push("");
			continue;
		}
		const decoded = decodePercentSegment(segment);
		if (Result.isFailure(decoded)) {
			return Result.fail(decoded.failure);
		}
		encoded.push(encodeWireText(decoded.success));
	}
	return Result.succeed(encoded.join("/"));
}

/** Encodes an authored route pattern without interpreting static percent escapes. */
export function encodeRoutePattern(
	pattern: string,
): Result.Result<string, PathWireError> {
	if (!pattern.startsWith("/")) {
		return Result.fail({
			kind: "path-must-be-absolute",
			path: pattern,
		});
	}
	const wellFormed = checkWellFormedUnicode(pattern);
	if (Result.isFailure(wellFormed)) {
		return Result.fail(wellFormed.failure);
	}
	const encoded: Array<string> = [];
	for (const segment of pattern.split("/")) {
		if (
			segment === "" ||
			segment === PATTERN_PROTOCOL.splatSegment ||
			segment.startsWith(PATTERN_PROTOCOL.dynamicParamPrefix)
		) {
			encoded.push(segment);
			continue;
		}
		if (segment === "." || segment === "..") {
			return Result.fail({
				kind: "static-dot-path-segment",
				pattern,
				segment,
			});
		}
		encoded.push(encodeWireText(segment));
	}
	return Result.succeed(encoded.join("/"));
}

export type DecodedMatch = {
	readonly params: Readonly<Record<string, string>>;
	readonly splatValues: ReadonlyArray<string>;
};

/**
 * Decodes a match's wire params to the logical values supplied to application
 * code. The params are an ordinary object, in which every param, including one
 * named `__proto__`, is an own property.
 */
export function decodeMatch(match: {
	readonly dynamicParams: Readonly<Record<string, string>>;
	readonly splatValues: ReadonlyArray<string>;
}): Result.Result<DecodedMatch, PathWireError> {
	const paramEntries: Array<readonly [string, string]> = [];
	for (const [name, value] of Object.entries(match.dynamicParams)) {
		const decoded = decodePathSegment(value);
		if (Result.isFailure(decoded)) {
			return Result.fail(decoded.failure);
		}
		paramEntries.push([name, decoded.success]);
	}
	const params: Readonly<Record<string, string>> =
		Object.fromEntries(paramEntries);
	const splatValues: Array<string> = [];
	for (const value of match.splatValues) {
		const decoded = decodePathSegment(value);
		if (Result.isFailure(decoded)) {
			return Result.fail(decoded.failure);
		}
		splatValues.push(decoded.success);
	}
	return Result.succeed({ params, splatValues });
}

/** Encodes one non-empty logical dynamic or splat value as one wire segment. */
export function encodePathSegment(
	value: string,
): Result.Result<string, PathWireError> {
	if (value === "") {
		return Result.fail({ kind: "empty-path-segment" });
	}
	if (value === "." || value === "..") {
		return Result.fail({ kind: "dot-path-segment", value });
	}
	const wellFormed = checkWellFormedUnicode(value);
	if (Result.isFailure(wellFormed)) {
		return Result.fail(wellFormed.failure);
	}
	return Result.succeed(encodeWireText(value));
}

/** Decodes one matched wire segment to the logical value supplied to application code. */
export function decodePathSegment(
	segment: string,
): Result.Result<string, PathWireError> {
	if (segment === "") {
		return Result.fail({ kind: "empty-path-segment" });
	}
	if (segment.includes("/")) {
		return Result.fail({
			kind: "path-segment-contains-separator",
			segment,
		});
	}
	const decoded = decodePercentSegment(segment);
	if (Result.isFailure(decoded)) {
		return Result.fail(decoded.failure);
	}
	return decoded.success === "." || decoded.success === ".."
		? Result.fail({ kind: "dot-path-segment", value: decoded.success })
		: decoded;
}

/** Formats a `PathWireError` as a human-readable message fragment. */
export function formatPathWireError(error: PathWireError): string {
	switch (error.kind) {
		case "path-must-be-absolute":
			return `path ${JSON.stringify(error.path)} must begin with /`;
		case "malformed-percent-encoding":
			return `malformed percent encoding at offset ${error.offset} of path segment ${JSON.stringify(error.segment)}`;
		case "invalid-percent-encoded-utf8":
			return `percent-decoded path segment is not UTF-8: ${JSON.stringify(error.segment)}`;
		case "malformed-unicode":
			return `value contains an unpaired Unicode surrogate at offset ${error.offset}`;
		case "empty-path-segment":
			return "path segment cannot be empty";
		case "dot-path-segment":
			return `path segment ${JSON.stringify(error.value)} would be erased by URL normalization`;
		case "path-segment-contains-separator":
			return "one path wire segment cannot contain a literal / separator";
		case "static-dot-path-segment":
			return `route pattern ${JSON.stringify(error.pattern)} contains static segment ${JSON.stringify(error.segment)}, which URL normalization would erase`;
	}
}

/** Returns an error for a value with an unpaired surrogate, which is not well-formed Unicode. */
export function checkWellFormedUnicode(
	value: string,
): Result.Result<void, PathWireError> {
	const offset = findUnpairedSurrogate(value);
	return offset === undefined
		? Result.succeed(undefined)
		: Result.fail({ kind: "malformed-unicode", value, offset });
}

function decodePercentSegment(
	segment: string,
): Result.Result<string, PathWireError> {
	const decoded = decodePercentText(segment);
	if (Result.isSuccess(decoded)) {
		return Result.succeed(decoded.success);
	}
	const error = decoded.failure;
	switch (error.kind) {
		case "malformed-unicode":
			return Result.fail({ ...error, value: segment });
		case "invalid-percent-encoding":
			return Result.fail({
				kind: "malformed-percent-encoding",
				segment,
				offset: error.offset,
			});
		case "invalid-utf8":
			return Result.fail({
				kind: "invalid-percent-encoded-utf8",
				segment,
			});
	}
}

function encodeWireText(value: string): string {
	return encodeURIComponent(value)
		.replaceAll("%2B", "+")
		.replace(/[!'()*]/g, (character) => {
			return `%${character.charCodeAt(0).toString(16).toUpperCase()}`;
		});
}
