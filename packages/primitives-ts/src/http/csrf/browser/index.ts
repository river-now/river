import * as Result from "effect/Result";
import { COOKIE_PREFIX_DEV, COOKIE_PREFIX_HOST } from "../../../contract.ts";
import type { CookieDocument } from "../../cookies/browser/index.ts";
import { parseRawCookieValue } from "../../cookies/headers/index.ts";
import type { RawCookieHeaderParseError } from "../../cookies/headers/index.ts";
import { testUnprefixedCookieName } from "../../cookies/syntax.ts";

export { CSRF_COOKIE_NAME, CSRF_HEADER_NAME } from "../../../contract.ts";

/** Failure returned when reading a browser CSRF cookie value. */
export type CsrfTokenReadError =
	| RawCookieHeaderParseError
	| {
			/** Reading `document.cookie` threw a browser security or access error. */
			readonly kind: "cookie-access-denied";
	  };

/** Reads the server-issued encrypted CSRF value without decrypting or percent decoding it.
 * Attach the returned value to the configured CSRF request header. The cookie
 * name must not start with `__Host-`, `__Dev-`, or `__Secure-` in any ASCII case.
 */
export function getCsrfToken(options: {
	readonly document: CookieDocument;
	readonly security: "https" | "loopback-http";
	readonly cookieName: string;
}): Result.Result<string | undefined, CsrfTokenReadError> {
	if (!testUnprefixedCookieName(options.cookieName)) {
		return Result.fail({ kind: "invalid-name" });
	}
	const text = Result.try({
		try: () => options.document.cookie,
		catch: (): CsrfTokenReadError => {
			return { kind: "cookie-access-denied" };
		},
	});
	const prefixedName = `${options.security === "https" ? COOKIE_PREFIX_HOST : COOKIE_PREFIX_DEV}${options.cookieName}`;
	return Result.flatMap(text, (header) =>
		parseRawCookieValue(header, prefixedName),
	);
}
