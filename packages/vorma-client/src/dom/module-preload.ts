import { DOCUMENT_PROTOCOL } from "../protocol/contract.ts";
/**
 * The request priority of a module preload: the browser's default for a
 * navigation's modules, or low for an asset preload or background pack.
 */
export type ModulePreloadPriority = "auto" | "low";

/**
 * Writes a `modulepreload` link for each module path that has none yet. A
 * module that a preload link has fetched is in the document's module map, so
 * that a later import of the same URL uses it instead of fetching it again.
 */
export function preloadModules(
	paths: ReadonlyArray<string>,
	priority: ModulePreloadPriority,
): void {
	if (paths.length === 0) {
		return;
	}
	const existing = new Map(
		[
			...document.head.querySelectorAll<HTMLLinkElement>(
				`link[rel="${DOCUMENT_PROTOCOL.linkRelations.modulePreload}"]`,
			),
		].map((link) => [link.getAttribute("href"), link] as const),
	);
	for (const path of paths) {
		const pending = existing.get(path);
		if (pending !== undefined) {
			if (priority === "auto" && pending.fetchPriority === "low") {
				pending.fetchPriority = "auto";
			}
			continue;
		}
		const link = document.createElement("link");
		link.rel = DOCUMENT_PROTOCOL.linkRelations.modulePreload;
		link.href = path;
		if (priority === "low") {
			link.fetchPriority = "low";
		}
		// The browser retains fetched modules in the document's module map.
		// Keep links only while they can deduplicate pending requests.
		function remove(): void {
			link.remove();
		}
		link.addEventListener("load", remove, { once: true });
		link.addEventListener("error", remove, { once: true });
		document.head.appendChild(link);
		existing.set(path, link);
	}
}
