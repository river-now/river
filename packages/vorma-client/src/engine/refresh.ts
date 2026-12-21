import {
	LIVE_VIEWS,
	REFRESH_COLLECTOR,
	REFRESH_HOOK,
} from "../protocol/contract.ts";
import type { RouteEntry } from "./core-state.ts";
import type { RuntimeViewDef } from "./views.ts";

type ComponentGraph = Map<string, Iterable<readonly [string, unknown]>>;
type CollectFamilies = (graph: ComponentGraph) => void;
type RefreshRuntime = {
	readonly commit: (
		graph: ComponentGraph,
		views: ReadonlyArray<RuntimeViewDef>,
	) => void;
};

// A module can arrive after cancellation or be fetched exclusively for prefetch.
// Only an accepted frame owns the authority to apply its definitions.
const collectors = LIVE_VIEWS
	? new WeakMap<RuntimeViewDef, CollectFamilies>()
	: undefined;

export function rememberRefreshFamilies(
	view: RuntimeViewDef,
	imported: unknown,
): void {
	if (
		collectors !== undefined &&
		typeof imported === "object" &&
		imported !== null &&
		REFRESH_COLLECTOR in imported
	) {
		const collect = imported[REFRESH_COLLECTOR];
		if (typeof collect === "function") {
			collectors.set(view, collect as CollectFamilies);
		}
	}
}

export function refreshCommittedViews(
	entries: ReadonlyArray<RouteEntry>,
): void {
	if (collectors === undefined) {
		return;
	}
	const graph: ComponentGraph = new Map();
	const views: Array<RuntimeViewDef> = [];
	for (const { view } of entries) {
		if (view === undefined) {
			continue;
		}
		const collect = collectors.get(view);
		if (collect !== undefined) {
			collect(graph);
			views.push(view);
		}
	}
	const runtime = Reflect.get(globalThis, Symbol.for(REFRESH_HOOK)) as
		| RefreshRuntime
		| undefined;
	runtime?.commit(graph, views);
}
