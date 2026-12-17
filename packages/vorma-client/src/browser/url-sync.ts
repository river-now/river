import * as Result from "effect/Result";
import * as Stream from "effect/Stream";
import type { RuntimeApp } from "../engine/generated-types.ts";
import type { PageTarget, SyncUrlOptions } from "../engine/public-client.ts";
import { resolveTargetHref } from "../ui-adapter/index.ts";

/**
 * A target owns its pending work. Re-rendering with different options must
 * neither withdraw that work nor reapply the URL after an independent nav.
 * Both UI lifecycles restart only when the destination or enabled state changes.
 */
export function urlSyncTarget(
	options: PageTarget<RuntimeApp> &
		Omit<SyncUrlOptions<RuntimeApp>, "targets">,
) {
	const {
		pattern,
		params,
		splatValues,
		hash,
		input,
		debounceMillis,
		replace,
		scrollToTop,
		scrollToHash,
		skipWorkIndicator,
	} = options;
	const target = { pattern, params, splatValues, hash, input };
	const resolved = resolveTargetHref(target);
	return {
		identity: Result.isSuccess(resolved)
			? `href\0${resolved.success}`
			: `invalid\0${resolved.failure}`,
		request: {
			targets: Stream.make(target),
			...(debounceMillis === undefined ? {} : { debounceMillis }),
			...(replace === undefined ? {} : { replace }),
			...(scrollToTop === undefined ? {} : { scrollToTop }),
			...(scrollToHash === undefined ? {} : { scrollToHash }),
			...(skipWorkIndicator === undefined ? {} : { skipWorkIndicator }),
		},
	};
}
