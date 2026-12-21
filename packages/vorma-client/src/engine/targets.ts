import * as Result from "effect/Result";
import { resolveRedirectUrl } from "primitives-ts/http/redirects";
import { DEFAULT_BASE_HREF, URL_SCHEMES } from "../protocol/contract.ts";
import { buildHref } from "../protocol/href.ts";
import { InvalidTargetError } from "./errors.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type { NavTarget, RawTarget } from "./generated-types.ts";

/** Whether a link target URL uses an allowed scheme (`http:`, `https:`, `mailto:`, or `tel:`). */
export function checkAllowedLinkProtocol(url: URL): boolean {
	return (
		checkAllowedNavProtocol(url) ||
		url.protocol === URL_SCHEMES.mailto ||
		url.protocol === URL_SCHEMES.tel
	);
}

/** Whether a navigation URL uses an allowed HTTP(S) scheme (`http:` or `https:`). */
export function checkAllowedNavProtocol(url: URL): boolean {
	return (
		url.protocol === URL_SCHEMES.http || url.protocol === URL_SCHEMES.https
	);
}

export type ResolvedTarget = {
	readonly href: string;
	readonly target: RawTarget;
};

/**
 * Turns a target into a validated href, or an error message. A raw href must
 * parse as a URL and use an allowed link scheme (`http:`, `https:`, `mailto:`,
 * or `tel:`).
 */
export function resolveTargetHref(
	target: RawTarget,
	baseHref: string = DEFAULT_BASE_HREF,
): Result.Result<string, string> {
	return Result.map(
		resolveTarget(target, baseHref),
		(resolved) => resolved.href,
	);
}

/** Keep the encoded URL and its inputs together across asynchronous dispatch. */
export function resolveTarget(
	target: RawTarget,
	baseHref: string,
): Result.Result<ResolvedTarget, string> {
	const resolved = Result.try(() => readTarget(target, baseHref));
	return Result.isSuccess(resolved)
		? resolved.success
		: Result.fail("the target could not be read");
}

function readTarget(
	target: RawTarget,
	baseHref: string,
): Result.Result<ResolvedTarget, string> {
	const href = target.href;
	if (href !== undefined) {
		if (typeof href !== "string") {
			return Result.fail("a target href must be a string");
		}
		const url = Result.try(() => new URL(href, baseHref));
		if (Result.isFailure(url)) {
			return Result.fail("a target href must be a valid URL");
		}
		if (!checkAllowedLinkProtocol(url.success)) {
			return Result.fail(
				`a target does not accept a ${url.success.protocol} URL`,
			);
		}
		return Result.succeed({ href, target: { href } });
	}
	const pattern = target.pattern;
	if (typeof pattern !== "string") {
		return Result.fail("a target needs an href or a pattern");
	}
	const { params, splatValues, input, hash } = target;
	const built = buildHref({
		kind: "view",
		pattern,
		params,
		splatValues,
		search: { kind: "input", input },
		hash,
	});
	return Result.isSuccess(built)
		? Result.succeed({
				href: built.success,
				target: { pattern, params, splatValues, input, hash },
			})
		: Result.fail(built.failure.msg);
}

/** Resolves a `NavTarget` to a validated href string, or fails with `InvalidTargetError`. */
export function toTargetHref(
	target: NavTarget<RuntimeApp>,
): Result.Result<string, InvalidTargetError> {
	const href = resolveTargetHref(target as RawTarget);
	return Result.isSuccess(href)
		? Result.succeed(href.success)
		: Result.fail(new InvalidTargetError({ msg: href.failure }));
}

/** Whether `navigate` handles `url` within `baseHref`'s origin: HTTP or HTTPS on the same origin. */
export function checkNavigableOrigin(
	url: URL,
	baseHref: string = DEFAULT_BASE_HREF,
): boolean {
	const origin = new URL(baseHref).origin;
	return checkAllowedNavProtocol(url) && url.origin === origin;
}

/** Whether the client, not an external load, navigates to `href` relative to `baseHref`. */
export function checkNavigableHref(
	href: string | undefined,
	baseHref: string = DEFAULT_BASE_HREF,
): boolean {
	return (
		href !== undefined &&
		URL.canParse(href, baseHref) &&
		checkNavigableOrigin(new URL(href, baseHref), baseHref)
	);
}

/** The path and search that identify a destination; hashes do not. */
export function readDestination(url: URL): string {
	return `${url.pathname}${url.search}`;
}

/**
 * Resolves a redirect `Location` value against `baseUrl` (preserving any
 * fragment from `fragmentSourceHref` when the base URL has none) and rejects
 * non-HTTP(S) schemes.
 */
export function resolveHttpRedirectUrl(input: {
	readonly location: string;
	readonly baseUrl: URL | string;
	readonly fragmentSourceHref?: string | undefined;
}): Result.Result<URL, unknown> {
	const requestUrl = Result.try(() => {
		const parsed = new URL(
			typeof input.baseUrl === "string"
				? input.baseUrl
				: input.baseUrl.href,
		);
		if (
			input.fragmentSourceHref !== undefined &&
			!parsed.href.includes("#")
		) {
			const fragmentStart = input.fragmentSourceHref.indexOf("#");
			if (fragmentStart !== -1) {
				parsed.hash = input.fragmentSourceHref.slice(fragmentStart);
			}
		}
		return parsed;
	});
	if (Result.isFailure(requestUrl)) {
		return Result.fail(requestUrl.failure);
	}
	const target = resolveRedirectUrl({
		location: input.location,
		requestUrl: requestUrl.success,
	});
	if (Result.isFailure(target)) {
		return Result.fail(target.failure.cause);
	}
	if (!checkAllowedNavProtocol(target.success)) {
		return Result.fail(
			new Error(
				`A redirect named a non-HTTP target: ${target.success.href}`,
			),
		);
	}
	return Result.succeed(target.success);
}
