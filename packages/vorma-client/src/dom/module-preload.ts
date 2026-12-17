import type { AssetRequestPriority } from "../protocol/contract.ts";
import {
	ASSET_REQUEST_PRIORITY,
	DOCUMENT_PROTOCOL,
	DOM_EVENT_LOAD,
	DOM_EVENT_ERROR,
	MODULE_PRELOAD_SELECTOR,
} from "../protocol/contract.ts";

/**
 * Writes a `modulepreload` link for each module path that has none yet. A
 * module that a preload link has fetched is in the document's module map, so
 * that a later import of the same URL uses it instead of fetching it again.
 */
export function preloadModules(
	paths: ReadonlyArray<string>,
	priority: AssetRequestPriority,
): void {
	if (paths.length === 0) {
		return;
	}
	const existing = new Map(
		[
			...document.head.querySelectorAll<HTMLLinkElement>(
				MODULE_PRELOAD_SELECTOR,
			),
		].map((link) => {
			return [
				link.getAttribute(DOCUMENT_PROTOCOL.attrs.href),
				link,
			] as const;
		}),
	);
	for (const path of paths) {
		const pending = existing.get(path);
		if (pending !== undefined) {
			if (
				priority === ASSET_REQUEST_PRIORITY.auto &&
				pending.fetchPriority === ASSET_REQUEST_PRIORITY.low
			) {
				pending.fetchPriority = ASSET_REQUEST_PRIORITY.auto;
			}
			continue;
		}
		const link = document.createElement(DOCUMENT_PROTOCOL.elements.link);
		link.rel = DOCUMENT_PROTOCOL.linkRelations.modulePreload;
		link.href = path;
		if (priority === ASSET_REQUEST_PRIORITY.low) {
			link.fetchPriority = ASSET_REQUEST_PRIORITY.low;
		}
		// The browser retains fetched modules in the document's module map.
		// Keep links only while they can deduplicate pending requests.
		function remove(): void {
			link.remove();
		}
		link.addEventListener(DOM_EVENT_LOAD, remove, { once: true });
		link.addEventListener(DOM_EVENT_ERROR, remove, { once: true });
		document.head.appendChild(link);
		existing.set(path, link);
	}
}
