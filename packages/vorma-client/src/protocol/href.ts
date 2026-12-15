import * as Result from "effect/Result";
import { PATTERN_PROTOCOL, TRANSPORT_QUERY_KEYS } from "./contract.ts";
import type { PathWireError } from "./path.ts";
import {
	encodePathSegment,
	encodeRoutePattern,
	formatPathWireError,
} from "./path.ts";
import { serializeSearch } from "./search.ts";

export type HrefError = {
	readonly kind: "href-error";
	readonly msg: string;
};

/**
 * The search of an href: none; the search input of a target or a call, which
 * the grammar serializes; or query text that the caller already wrote in the
 * grammar, without its leading question mark.
 */
export type HrefSearch =
	| { readonly kind: "none" }
	| { readonly kind: "input"; readonly input: unknown }
	| { readonly kind: "query-text"; readonly text: string };

type HrefInput = {
	/** A view pattern collapses its index segment; an endpoint pattern keeps a trailing slash. */
	readonly kind: "view" | "endpoint";
	readonly pattern: string;
	readonly params?: Readonly<Record<string, string>> | undefined;
	readonly splatValues?: ReadonlyArray<string> | undefined;
	readonly search: HrefSearch;
	readonly hash?: string | undefined;
};

/** The build validates declared patterns. Calls made before type generation
 * can still supply arbitrary strings. A pattern must always produce an
 * origin-relative path, even when no declarations are available. */
export function buildHref(input: HrefInput): Result.Result<string, HrefError> {
	const built = Result.try(() => buildPatternHref(input));
	return Result.isSuccess(built)
		? built.success
		: failHref("the route inputs could not be read");
}

function buildPatternHref(input: HrefInput): Result.Result<string, HrefError> {
	if (input.hash !== undefined && typeof input.hash !== "string") {
		return failHref("a fragment must be a string");
	}
	if (input.splatValues !== undefined && !Array.isArray(input.splatValues)) {
		return failHref("splat values must be an array of strings");
	}
	const encodedPattern = encodeRoutePattern(input.pattern);
	if (Result.isFailure(encodedPattern)) {
		return failPathWire(encodedPattern.failure);
	}
	const encodedPatternText = encodedPattern.success;
	const hasTrailingSlash =
		input.kind === "endpoint" &&
		encodedPatternText.length > 1 &&
		encodedPatternText.endsWith("/");
	const patternSegments =
		encodedPatternText === "/"
			? []
			: encodedPatternText
					.slice(1, hasTrailingSlash ? -1 : undefined)
					.split("/");
	let trailingSlash = hasTrailingSlash;
	const params: Readonly<Record<string, string>> = input.params ?? {};
	const splatValues: ReadonlyArray<string> = input.splatValues ?? [];
	const segments: Array<string> = [];
	let hasSplat = false;
	for (const [index, segment] of patternSegments.entries()) {
		const isLast = index === patternSegments.length - 1;
		if (
			input.kind === "view" &&
			isLast &&
			segment === PATTERN_PROTOCOL.indexSegment
		) {
			continue;
		}
		if (segment === PATTERN_PROTOCOL.splatSegment) {
			hasSplat = true;
			if (splatValues.length === 0) {
				if (input.kind === "view" && patternSegments.length > 1) {
					return failHref(
						`view pattern ${JSON.stringify(input.pattern)} cannot select its non-root splat with no values`,
					);
				}
				if (input.kind === "endpoint" && segments.length > 0) {
					trailingSlash = true;
				}
			}
			for (const splatValue of splatValues) {
				if (typeof splatValue !== "string") {
					return failHref("a splat value must be a string");
				}
				const encoded = encodePathSegment(splatValue);
				if (Result.isFailure(encoded)) {
					return failPathWire(encoded.failure);
				}
				segments.push(encoded.success);
			}
			continue;
		}
		if (segment.startsWith(PATTERN_PROTOCOL.dynamicParamPrefix)) {
			const paramName = segment.slice(
				PATTERN_PROTOCOL.dynamicParamPrefix.length,
			);
			// An own property only: `{}` carries `constructor` and `toString`
			// from its prototype, and neither is a param.
			const value = Object.hasOwn(params, paramName)
				? params[paramName]
				: undefined;
			if (value === undefined) {
				return failHref(
					`missing param ${paramName} for ${input.pattern}`,
				);
			}
			if (typeof value !== "string") {
				return failHref(`param ${paramName} must be a string`);
			}
			const encoded = encodePathSegment(value);
			if (Result.isFailure(encoded)) {
				return failPathWire(encoded.failure);
			}
			segments.push(encoded.success);
			continue;
		}
		segments.push(segment);
	}
	if (!hasSplat && splatValues.length > 0) {
		return failHref(
			`pattern ${JSON.stringify(input.pattern)} does not accept splat values`,
		);
	}
	const path =
		segments.length === 0
			? "/"
			: `/${segments.join("/")}${trailingSlash ? "/" : ""}`;
	if (path.startsWith("//")) {
		return failHref("a route pattern must produce an origin-relative path");
	}
	const query = toQueryString(input.search);
	if (Result.isFailure(query)) {
		return Result.fail(query.failure);
	}
	return Result.succeed(`${path}${query.success}${toHash(input.hash)}`);
}

function toHash(hash: string | undefined): string {
	if (hash === undefined || hash === "") {
		return "";
	}
	const base = "about:blank";
	const url = new URL(base);
	url.hash = hash;
	// `URL.hash` reads an explicitly empty hash as an empty string;
	// the serialized URL preserves its authored `#`.
	return url.href.slice(base.length);
}

/**
 * Query text is used as given. A search input is serialized in the search
 * grammar. A route search is a record of fields, and one with no fields
 * present is the absence of a query, not the grammar's spelling of an empty
 * record. A query that carries Vorma's reserved `vorma-json` parameter is an
 * error, because the server removes that key before an application reads it.
 */
function toQueryString(search: HrefSearch): Result.Result<string, HrefError> {
	const query = serializeQuery(search);
	if (Result.isFailure(query)) {
		return Result.fail(query.failure);
	}
	const params = new URLSearchParams(query.success);
	const reserved = TRANSPORT_QUERY_KEYS.find((key) => params.has(key));
	if (reserved !== undefined) {
		return failHref(
			`the search parameter ${JSON.stringify(reserved)} is reserved for Vorma's wire protocol`,
		);
	}
	return query;
}

function serializeQuery(search: HrefSearch): Result.Result<string, HrefError> {
	switch (search.kind) {
		case "none":
			return Result.succeed("");
		case "query-text":
			return Result.succeed(search.text === "" ? "" : `?${search.text}`);
		case "input":
			return serializeSearchInput(search.input);
	}
}

function serializeSearchInput(
	input: unknown,
): Result.Result<string, HrefError> {
	if (input === undefined) {
		return Result.succeed("");
	}
	if (typeof input !== "object" || input === null || Array.isArray(input)) {
		return failHref(
			"a search input must be an object of fields or undefined",
		);
	}
	const reserved = Result.try(() => {
		return TRANSPORT_QUERY_KEYS.find((key) => {
			return (
				Object.hasOwn(input, key) &&
				(input as Record<string, unknown>)[key] !== undefined
			);
		});
	});
	if (Result.isFailure(reserved)) {
		return failHref("the fields of the search input could not be read");
	}
	if (reserved.success !== undefined) {
		return failHref(
			`the search parameter ${JSON.stringify(reserved.success)} is reserved for Vorma's wire protocol`,
		);
	}
	const serialized = serializeSearch(input);
	if (Result.isFailure(serialized)) {
		return failHref(
			`search parameters cannot be serialized: ${serialized.failure.msg}`,
		);
	}
	return Result.succeed(
		serialized.success === "" ? "" : `?${serialized.success}`,
	);
}

function failHref(msg: string): Result.Result<never, HrefError> {
	return Result.fail({ kind: "href-error", msg });
}

function failPathWire(cause: PathWireError): Result.Result<never, HrefError> {
	return failHref(formatPathWireError(cause));
}
