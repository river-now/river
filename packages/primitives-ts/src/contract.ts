/**
 * Internal protocol, wire, header, event, and limit constants shared across
 * `primitives-ts` modules and tests.
 */

/** Maximum safe 32-bit signed timer delay accepted by standard JS timers. */
export const MAX_TIMER_MILLIS = 2_147_483_647;

/** Default capacity for bounded event streams. */
export const DEFAULT_EVENT_BUFFER_SIZE = 64;

export const DOM_EVENT_ABORT = "abort";

export const DOM_EVENT_FOCUS = "focus";

export const DOM_EVENT_VISIBILITY_CHANGE = "visibilitychange";

export const MNEMONIC_CHECKSUM_DOMAIN = "mnemonic-codec/v1/checksum";

export const COOKIE_PREFIX_HOST = "__Host-";

export const COOKIE_PREFIX_DEV = "__Dev-";

export const COOKIE_PREFIX_SECURE = "__Secure-";

/** The standard CSRF token cookie name before the transport prefix. */
export const CSRF_COOKIE_NAME = "csrf_token";

/** The standard header for submitting a CSRF token. */
export const CSRF_HEADER_NAME = "x-csrf-token";

/** Maximum accepted serialized browser cookie length in UTF-16 code units. */
export const MAX_COOKIE_SIZE = 4096;

/** Maximum accepted individual cookie attribute value length per RFC 6265bis §5.6. */
export const MAX_COOKIE_ATTRIBUTE_VALUE_SIZE = 1024;

/** Maximum accepted Cookie header length in UTF-16 code units (exclusive upper bound). */
export const MAX_COOKIE_HEADER_SIZE = 16 * 1024;

export const COOKIE_ATTR_PATH = "Path";

export const COOKIE_ATTR_DOMAIN = "Domain";

export const COOKIE_ATTR_SAME_SITE = "SameSite";

export const COOKIE_ATTR_SECURE = "Secure";

export const COOKIE_ATTR_PARTITIONED = "Partitioned";

export const COOKIE_ATTR_MAX_AGE = "Max-Age";

export const COOKIE_SAME_SITE_NONE = "None";

export const COOKIE_SAME_SITE_LAX = "Lax";

export const COOKIE_SAME_SITE_STRICT = "Strict";

export const HTTP_METHOD_GET = "GET";
export const HTTP_METHOD_HEAD = "HEAD";

/** Request modes supporting protocol headers and a readable response. */
export const READABLE_FETCH_MODES = {
	cors: "cors",
	sameOrigin: "same-origin",
} as const;

/** Fetch modes usable by a protocol that reads the response. */
export type ReadableFetchMode =
	(typeof READABLE_FETCH_MODES)[keyof typeof READABLE_FETCH_MODES];

export const FETCH_MODE_NO_CORS = "no-cors";
export const FETCH_CACHE_NO_STORE = "no-store";
export const FETCH_CACHE_ONLY_IF_CACHED = "only-if-cached";

export const HTTP_HEADER_ACCEPT = "accept";

export const HTTP_HEADER_CONTENT_TYPE = "content-type";

export const HTTP_HEADER_LAST_EVENT_ID = "last-event-id";

export const SSE_MEDIA_TYPE = "text/event-stream";

export const SSE_DEFAULT_EVENT_TYPE = "message";

export const SSE_FIELD_DATA = "data";

export const SSE_FIELD_EVENT = "event";

export const SSE_FIELD_ID = "id";

export const SSE_FIELD_RETRY = "retry";

/** Maximum character length accepted by `generateRandomTextId`. */
export const MAX_RANDOM_TEXT_LENGTH = 0x0fff_ffff;

/** Maximum word count accepted by `generateRandomWordId`. */
export const MAX_RANDOM_WORD_COUNT = Math.floor(MAX_RANDOM_TEXT_LENGTH / 9);

export const HEX_LOWER_ALPHABET = "0123456789abcdef";

export const HEX_UPPER_ALPHABET = "0123456789ABCDEF";

export const BASE64_ALPHABET =
	"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

export const BASE64URL_ALPHABET =
	"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

export const BASE32_ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

export const BASE32_LOWER_ALPHABET = "abcdefghijklmnopqrstuvwxyz234567";

export const CROCKFORD_ALPHABET = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";

export const BASE58_ALPHABET =
	"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

export const RANDOM_LOWERCASE_ALPHANUMERIC =
	"0123456789abcdefghijklmnopqrstuvwxyz";

export const RANDOM_MIXED_CASE_ALPHANUMERIC =
	"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
