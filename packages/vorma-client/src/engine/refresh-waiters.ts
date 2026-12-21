import type { RevalidationExit } from "./ctx.ts";
import type { FreshnessChange } from "./freshness.ts";
import { closeScope } from "./runtime.ts";

/** A publishing refresh closes its own scope as its commit hook unwinds. */
export function releaseFreshness(
	transition: FreshnessChange,
	publication: "refresh" | "other" = "other",
): void {
	transition.retiredTimer?.cancel();
	for (const scope of transition.retiredQueryReads) {
		closeScope(scope);
	}
	if (transition.retiredRun !== undefined && publication !== "refresh") {
		closeScope(transition.retiredRun.scope);
	}
}

/** Take the completed observers before the first callback, including those
 * owned by a page commit that can still fail during renderer notification. */
export function bindFreshness(
	transition: FreshnessChange,
	exit: RevalidationExit,
) {
	const waiters = [...transition.completions];
	return {
		release() {
			releaseFreshness(transition);
		},
		deliver(outcome: RevalidationExit = exit) {
			for (const waiter of waiters.splice(0)) {
				waiter(outcome);
			}
		},
	};
}
