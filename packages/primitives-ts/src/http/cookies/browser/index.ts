import * as Result from "effect/Result";
import {
	COOKIE_ATTR_DOMAIN,
	COOKIE_ATTR_MAX_AGE,
	COOKIE_ATTR_PARTITIONED,
	COOKIE_ATTR_PATH,
	COOKIE_ATTR_SAME_SITE,
	COOKIE_ATTR_SECURE,
	COOKIE_PREFIX_DEV,
	COOKIE_PREFIX_HOST,
	COOKIE_SAME_SITE_LAX,
	COOKIE_SAME_SITE_NONE,
	COOKIE_SAME_SITE_STRICT,
	MAX_COOKIE_ATTRIBUTE_VALUE_SIZE,
	MAX_COOKIE_SIZE,
} from "../../../contract.ts";
import type { CookieHeaderParseError } from "../headers/index.ts";
import { parseCookieValue } from "../headers/index.ts";
import {
	COOKIE_VALUE_PATTERN,
	testCookieSecurity,
	testUnprefixedCookieName,
} from "../syntax.ts";

/** Minimal browser document cookie surface required by browser cookie helpers. */
export type CookieDocument = Pick<Document, "cookie">;

/** Failure returned when validating a `BrowserCookieOptions` definition. */
export type BrowserCookieDefinitionError = {
	/** Failure category identifying which cookie definition option was rejected. */
	readonly kind:
		| "invalid-name"
		| "invalid-policy"
		| "invalid-path"
		| "invalid-domain"
		| "invalid-max-age"
		| "same-site-requires-secure"
		| "partitioned-requires-secure"
		| "cookie-too-large";
};

/** Failure returned when reading a browser cookie value. */
export type BrowserCookieReadError =
	| CookieHeaderParseError
	| {
			/** Reading `document.cookie` threw a browser security or access error. */
			readonly kind: "cookie-access-denied";
	  };

/** Failure returned when writing a browser cookie value. */
export type BrowserCookieWriteError = {
	/** Failure category identifying why the browser cookie write was rejected. */
	readonly kind:
		| "invalid-value"
		| "invalid-utf8"
		| "cookie-too-large"
		| "cookie-access-denied";
};

/** Failure returned when deleting a browser cookie. */
export type BrowserCookieDeleteError = {
	/** Writing `document.cookie` threw a browser security or access error. */
	readonly kind: "cookie-access-denied";
};

/** Browser scope, with either a managed host prefix or explicit path/domain. */
export type CookieScope =
	/** Managed host-only scope (`__Host-` over HTTPS or `__Dev-` over loopback HTTP, `Path=/`, no `Domain`). */
	| { readonly kind: "host-only" }
	/** Caller-supplied path and optional domain scope using the unprefixed cookie name. */
	| {
			readonly kind: "explicit";
			/** Path attribute written to the cookie. */
			readonly path: string;
			/** Optional Domain attribute written to the cookie, or `undefined` to omit `Domain`. */
			readonly domain: string | undefined;
	  };

/** Explicit browser policy. Browser-created cookies cannot be HttpOnly. */
export type BrowserCookieOptions = {
	/** Unprefixed cookie name before any managed scope prefix is prepended. */
	readonly name: string;
	/** Defaults to host-only scope. Supply an explicit path and domain to use an unprefixed name. */
	readonly scope?: CookieScope;
	/**
	 * `https` writes Secure and uses `__Host-` for host-only scope.
	 * `loopback-http` adapts the attributes for local development over loopback
	 * HTTP: it writes neither Secure nor Partitioned, uses `__Dev-` for host-only
	 * scope, and rejects `sameSite: "none"` and `partitioned: true`.
	 */
	readonly security: "https" | "loopback-http";
	/** Defaults to `lax`. Select `none` only for cross-site delivery over HTTPS. */
	readonly sameSite?: "lax" | "strict" | "none";
	/** Defaults to unpartitioned storage. Partitioned cookies require `https`. */
	readonly partitioned?: boolean;
	/** Undefined selects a browser-session cookie; supplied lifetimes must be positive integers. */
	readonly maxAgeSeconds?: number | undefined;
	/** Percent encoding supports arbitrary Unicode text; raw values use cookie syntax directly. */
	readonly encoding: "raw" | "percent";
};

const cookieDefinitionBrand: unique symbol = Symbol(
	"browser-cookie-definition",
);

/** Immutable creation/deletion scope. Construct it with defineBrowserCookie. */
export type BrowserCookieDefinition = {
	readonly [cookieDefinitionBrand]: true;
	/** Final resolved cookie name, including any managed `__Host-` or `__Dev-` prefix. */
	readonly name: string;
	/** Value encoding mode (`raw` or `percent`) used when reading and writing the cookie. */
	readonly encoding: "raw" | "percent";
	/** Pre-serialized static cookie attribute suffix appended when writing or deleting the cookie. */
	readonly attrs: string;
	/** Configured lifetime in seconds, or `undefined` for a browser-session cookie. */
	readonly maxAgeSeconds: number | undefined;
};

const COOKIE_ATTRIBUTE_PATTERN = /^[\x20-\x3a\x3c-\x7e]*$/;

/**
 * Parses browser cookie policy and resolves its final name and scope.
 * Host-only scope uses __Host- over HTTPS and __Dev- over loopback HTTP, with
 * Path=/ and no Domain. Explicit scope retains the supplied unprefixed name.
 * Loopback HTTP disables Secure and rejects Partitioned for either scope. Applications
 * must use that transport mode only for local development. A name that starts
 * with `__Host-`, `__Dev-`, or `__Secure-` in any ASCII case is invalid.
 * Definition construction does not access document or write a cookie.
 */
export function defineBrowserCookie(
	options: BrowserCookieOptions,
): Result.Result<BrowserCookieDefinition, BrowserCookieDefinitionError> {
	const {
		name: unprefixed,
		scope = { kind: "host-only" },
		partitioned = false,
		security,
		sameSite: policy = "lax",
		maxAgeSeconds,
		encoding,
	} = options;
	const scopeKind = scope?.kind;
	if (
		!testCookieSecurity(security) ||
		typeof partitioned !== "boolean" ||
		(policy !== "none" && policy !== "lax" && policy !== "strict") ||
		(encoding !== "percent" && encoding !== "raw") ||
		(scopeKind !== "host-only" && scopeKind !== "explicit")
	) {
		return Result.fail({ kind: "invalid-policy" });
	}
	if (!testUnprefixedCookieName(unprefixed)) {
		return Result.fail({ kind: "invalid-name" });
	}
	const secure = security === "https";
	if (!secure && policy === "none") {
		return Result.fail({ kind: "same-site-requires-secure" });
	}
	if (!secure && partitioned) {
		return Result.fail({ kind: "partitioned-requires-secure" });
	}
	if (
		maxAgeSeconds !== undefined &&
		(!Number.isSafeInteger(maxAgeSeconds) || maxAgeSeconds <= 0)
	) {
		return Result.fail({ kind: "invalid-max-age" });
	}
	let name = unprefixed;
	let path = "/";
	let domain: string | undefined;
	if (scopeKind === "host-only") {
		name = `${secure ? COOKIE_PREFIX_HOST : COOKIE_PREFIX_DEV}${name}`;
	} else {
		path = scope.path;
		if (
			typeof path !== "string" ||
			!path.startsWith("/") ||
			path.endsWith(" ") ||
			path.length > MAX_COOKIE_ATTRIBUTE_VALUE_SIZE ||
			!COOKIE_ATTRIBUTE_PATTERN.test(path)
		) {
			return Result.fail({ kind: "invalid-path" });
		}
		domain = scope.domain;
		if (domain !== undefined && typeof domain !== "string") {
			return Result.fail({ kind: "invalid-domain" });
		}
		domain = domain?.replace(/^\./, "");
		if (domain !== undefined && !/^[A-Za-z0-9.-]+$/.test(domain)) {
			return Result.fail({ kind: "invalid-domain" });
		}
		domain = domain?.toLowerCase();
		const domainLabels = domain?.split(".");
		const lastLabel = domainLabels?.at(-1);
		if (
			domain !== undefined &&
			(domain.length === 0 ||
				domain.length > 253 ||
				(lastLabel !== undefined &&
					(/^[0-9]+$/.test(lastLabel) ||
						/^0x[0-9a-f]*$/.test(lastLabel))) ||
				(domainLabels ?? []).some((label) => {
					return (
						label.length === 0 ||
						label.length > 63 ||
						!/^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$/.test(label)
					);
				}))
		) {
			return Result.fail({ kind: "invalid-domain" });
		}
	}
	const sameSite =
		policy === "none"
			? COOKIE_SAME_SITE_NONE
			: policy === "lax"
				? COOKIE_SAME_SITE_LAX
				: COOKIE_SAME_SITE_STRICT;
	const attrs = `; ${COOKIE_ATTR_PATH}=${path}${domain === undefined ? "" : `; ${COOKIE_ATTR_DOMAIN}=${domain}`}; ${COOKIE_ATTR_SAME_SITE}=${sameSite}${secure ? `; ${COOKIE_ATTR_SECURE}` : ""}${partitioned ? `; ${COOKIE_ATTR_PARTITIONED}` : ""}`;
	const definition: BrowserCookieDefinition = Object.freeze({
		[cookieDefinitionBrand]: true as const,
		name,
		encoding,
		attrs,
		maxAgeSeconds,
	});
	if (
		serializeCookie({
			definition,
			value: "",
			maxAgeSeconds: definition.maxAgeSeconds,
		}).length > MAX_COOKIE_SIZE ||
		serializeCookie({ definition, value: "", maxAgeSeconds: 0 }).length >
			MAX_COOKIE_SIZE
	) {
		return Result.fail({ kind: "cookie-too-large" });
	}
	return Result.succeed(definition);
}

/** Reads a unique value from `options.document.cookie` using the selected encoding. */
export function getCookieValue(options: {
	readonly document: CookieDocument;
	readonly name: string;
	readonly encoding: "raw" | "percent";
}): Result.Result<string | undefined, BrowserCookieReadError> {
	const text = Result.try({
		try: () => options.document.cookie,
		catch: (): BrowserCookieReadError => {
			return { kind: "cookie-access-denied" };
		},
	});
	return Result.flatMap(text, (value) => parseCookieValue(value, options));
}

/**
 * Writes one cookie to `options.document.cookie` using its validated scope and
 * selected value encoding. Success reports an accepted `document.cookie`
 * assignment; browser storage policy can still reject the cookie without
 * reporting an error.
 */
export function setCookieValue(options: {
	readonly document: CookieDocument;
	readonly definition: BrowserCookieDefinition;
	readonly value: string;
}): Result.Result<void, BrowserCookieWriteError> {
	const { definition, value } = options;
	let encoded: string;
	if (definition.encoding === "raw") {
		if (!COOKIE_VALUE_PATTERN.test(value)) {
			return Result.fail({ kind: "invalid-value" });
		}
		encoded = value;
	} else {
		const percent = encodePercentText(value);
		if (Result.isFailure(percent)) {
			return Result.fail(percent.failure);
		}
		encoded = percent.success;
	}
	const serialized = serializeCookie({
		definition,
		value: encoded,
		maxAgeSeconds: definition.maxAgeSeconds,
	});
	if (serialized.length > MAX_COOKIE_SIZE) {
		return Result.fail({ kind: "cookie-too-large" });
	}
	return assignCookie(options.document, serialized);
}

/** Writes Max-Age=0 using the definition's exact name, path, domain, and partition policy. */
export function deleteCookie(options: {
	readonly document: CookieDocument;
	readonly definition: BrowserCookieDefinition;
}): Result.Result<void, BrowserCookieDeleteError> {
	return assignCookie(
		options.document,
		serializeCookie({
			definition: options.definition,
			value: "",
			maxAgeSeconds: 0,
		}),
	);
}

function serializeCookie(input: {
	readonly definition: BrowserCookieDefinition;
	readonly value: string;
	readonly maxAgeSeconds: number | undefined;
}): string {
	const { definition, value, maxAgeSeconds } = input;
	return `${definition.name}=${value}${definition.attrs}${maxAgeSeconds === undefined ? "" : `; ${COOKIE_ATTR_MAX_AGE}=${maxAgeSeconds}`}`;
}

function assignCookie(
	targetDocument: CookieDocument,
	text: string,
): Result.Result<void, BrowserCookieDeleteError> {
	return Result.try({
		try: () => {
			targetDocument.cookie = text;
		},
		catch: (): BrowserCookieDeleteError => {
			return { kind: "cookie-access-denied" };
		},
	});
}

function encodePercentText(
	text: string,
): Result.Result<
	string,
	{ readonly kind: "invalid-utf8" | "cookie-too-large" }
> {
	if (text.length > MAX_COOKIE_SIZE) {
		return Result.fail({ kind: "cookie-too-large" });
	}
	const encoded = Result.try({
		try: () => encodeURIComponent(text),
		catch: () => {
			return { kind: "invalid-utf8" } as const;
		},
	});
	if (Result.isFailure(encoded)) {
		return encoded;
	}
	if (encoded.success.length > MAX_COOKIE_SIZE) {
		return Result.fail({ kind: "cookie-too-large" });
	}
	return encoded;
}
