import * as Result from "effect/Result";
import { reportDiagnostic } from "../engine/runtime.ts";

/** Browser content that can render without the application runtime. */
export type StartupFallbackOptions = {
	/**
	 * Creates static content for terminal startup failures after Vorma releases
	 * application services. Return a fresh DOM node that needs no cleanup.
	 * Vorma uses a generic message if this function is absent or throws.
	 */
	readonly startupFallbackFn?: (document: Document) => Node;
};

export function createStartupRenderer(
	options: StartupFallbackOptions,
): (target: HTMLElement) => void {
	const fallback = options.startupFallbackFn;
	return (target) => {
		if (fallback !== undefined) {
			const rendered = Result.try(() =>
				target.replaceChildren(fallback(target.ownerDocument)),
			);
			if (Result.isSuccess(rendered)) {
				return;
			}
			reportDiagnostic("The custom startup fallback failed.");
		}
		target.textContent =
			"The application could not start. Please reload the page.";
	};
}
