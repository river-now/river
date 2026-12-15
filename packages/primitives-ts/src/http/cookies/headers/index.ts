import * as Result from "effect/Result";
import { MAX_COOKIE_HEADER_SIZE } from "../../../contract.ts";
import { decodePercentText } from "../../../encoding/percent/index.ts";
import { trimHttpWhitespace } from "../../syntax.ts";
import { COOKIE_NAME_PATTERN, COOKIE_VALUE_PATTERN } from "../syntax.ts";

/** Failure returned while locating and syntax-checking a raw cookie header entry. */
export type RawCookieHeaderParseError = {
	/** Failure category identifying why the raw cookie header lookup was rejected. */
	readonly kind:
		| "invalid-name"
		| "header-too-large"
		| "malformed-header"
		| "duplicate-cookie";
};

/** Failure returned by `parseCookieValue`. Errors contain no cookie values. */
export type CookieHeaderParseError =
	| RawCookieHeaderParseError
	| {
			/** Percent-decoding failure category for percent-encoded cookie values. */
			readonly kind: "invalid-percent-encoding" | "invalid-utf8";
	  };

/** Parses a unique raw cookie value from a Cookie header without percent decoding. */
export function parseRawCookieValue({
	header,
	name,
}: {
	readonly header: string;
	readonly name: string;
}): Result.Result<string | undefined, RawCookieHeaderParseError> {
	if (!COOKIE_NAME_PATTERN.test(name)) {
		return Result.fail({ kind: "invalid-name" });
	}
	if (header.length >= MAX_COOKIE_HEADER_SIZE) {
		return Result.fail({ kind: "header-too-large" });
	}
	let requested:
		| { readonly kind: "absent" }
		| { readonly kind: "valid"; readonly value: string }
		| { readonly kind: "invalid" } = { kind: "absent" };
	for (const rawPair of header.split(";")) {
		const pair = trimHttpWhitespace(rawPair);
		const separator = pair.indexOf("=");
		// The requested name is valid, so a pair with an invalid name never matches it.
		if (separator < 0 || pair.slice(0, separator) !== name) {
			continue;
		}
		if (requested.kind !== "absent") {
			return Result.fail({ kind: "duplicate-cookie" });
		}
		let value = pair.slice(separator + 1);
		if (value.startsWith('"') && value.endsWith('"') && value.length >= 2) {
			value = value.slice(1, -1);
		}
		requested = COOKIE_VALUE_PATTERN.test(value)
			? { kind: "valid", value }
			: { kind: "invalid" };
	}
	switch (requested.kind) {
		case "absent":
			return Result.succeed(undefined);
		case "invalid":
			return Result.fail({ kind: "malformed-header" });
		case "valid":
			return Result.succeed(requested.value);
	}
}

/**
 * Parses a unique cookie value without accessing the browser. Missing values
 * return undefined; empty values remain empty strings. The header must contain
 * fewer than 16,384 UTF-16 code units. Parsing splits the header at every `;`,
 * removes spaces and tabs around each piece, and splits each piece at its first
 * `=`. Pieces without `=` and pairs with other names never cause an error, even
 * when their names or values are outside the cookie grammar. Two or more pairs
 * with the requested name return `duplicate-cookie`, whatever their values are.
 * One pair with the requested name and a value outside the cookie grammar
 * returns `malformed-header`. One pair of surrounding double quotes is removed
 * from the value. Percent decoding applies only to the requested value and
 * rejects malformed escapes or UTF-8; plus signs remain literal plus signs.
 */
export function parseCookieValue(
	header: string,
	options: { readonly name: string; readonly encoding: "raw" | "percent" },
): Result.Result<string | undefined, CookieHeaderParseError> {
	const raw = parseRawCookieValue({ header, name: options.name });
	if (Result.isFailure(raw) || raw.success === undefined) {
		return raw;
	}
	if (options.encoding === "raw") {
		return raw;
	}
	const decoded = decodePercentText(raw.success);
	if (Result.isSuccess(decoded)) {
		return Result.succeed(decoded.success);
	}
	return Result.fail({
		kind:
			decoded.failure.kind === "invalid-percent-encoding"
				? "invalid-percent-encoding"
				: "invalid-utf8",
	});
}
