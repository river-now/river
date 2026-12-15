import * as Result from "effect/Result";

/** The Location value is not a URL reference relative to the request URL. */
export type RedirectUrlError = {
	readonly kind: "invalid-location";
	/** Underlying `URL` parsing error. */
	readonly cause: unknown;
};

/**
 * Resolves an HTTP redirect's Location against the original request URL,
 * including its client-side fragment. A Location without a fragment inherits
 * that fragment; an explicit fragment, including an empty `#`, replaces it.
 * The caller decides which destination origins and schemes it accepts.
 */
export function resolveRedirectUrl(input: {
	readonly location: string;
	readonly requestUrl: URL;
}): Result.Result<URL, RedirectUrlError> {
	return Result.try({
		try: () => {
			const href = input.requestUrl.href;
			const target = new URL(input.location, href);
			const fragmentStart = href.indexOf("#");
			if (!target.href.includes("#") && fragmentStart !== -1) {
				target.hash = href.slice(fragmentStart);
			}
			return target;
		},
		catch: (cause): RedirectUrlError => {
			return {
				kind: "invalid-location",
				cause,
			};
		},
	});
}
