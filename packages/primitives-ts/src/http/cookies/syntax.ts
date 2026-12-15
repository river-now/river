import {
	COOKIE_PREFIX_DEV,
	COOKIE_PREFIX_HOST,
	COOKIE_PREFIX_SECURE,
} from "../../contract.ts";

export const COOKIE_NAME_PATTERN = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
export const COOKIE_VALUE_PATTERN =
	/^[\x21\x23-\x2b\x2d-\x3a\x3c-\x5b\x5d-\x7e]*$/;

const RESERVED_COOKIE_PREFIXES = [
	COOKIE_PREFIX_HOST.toLowerCase(),
	COOKIE_PREFIX_DEV.toLowerCase(),
	COOKIE_PREFIX_SECURE.toLowerCase(),
] as const;

/** Checks a caller-supplied name before a cookie policy adds its own prefix. */
export function testUnprefixedCookieName(name: string): boolean {
	if (typeof name !== "string" || !COOKIE_NAME_PATTERN.test(name)) {
		return false;
	}
	const lowered = name.toLowerCase();
	return !RESERVED_COOKIE_PREFIXES.some((prefix) =>
		lowered.startsWith(prefix),
	);
}

export function testCookieSecurity(
	value: unknown,
): value is "https" | "loopback-http" {
	return value === "https" || value === "loopback-http";
}
