import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Scope from "effect/Scope";
import { compareValuesForStructuralEquality } from "primitives-ts/value-comparison";
import { checkOnlyClientOnlySearchChanged } from "../protocol/search.ts";
import type { RouteRecord } from "../protocol/wire.ts";
import { getActiveCandidate } from "./candidate-slot.ts";
import type { ClientCache } from "./client-cache.ts";
import { buildCacheKey, createClientCache } from "./client-cache.ts";
import type { CommittedFrame } from "./core-state.ts";
import type { ClientCtx } from "./ctx.ts";
import { PrefetchError } from "./errors.ts";
import { getFreshnessDemand } from "./freshness.ts";
import type { LayerResources } from "./layer-resources.ts";
import { retainLayerResources } from "./layer-resources.ts";
import type { PrefetchWork, Preparation, PreparedPage } from "./prepare.ts";
import { createPrefetchWork, startPreparation } from "./prepare.ts";
import type { ClientTimerHandle } from "./runtime.ts";
import {
	addSyncFinalizer,
	checkScopeClosed,
	closeScope,
	MAX_TIMER_MILLIS,
} from "./runtime.ts";
import { getCoreState, patchState, reportBuildSkew } from "./state.ts";
import { readDestination } from "./targets.ts";
import type { BuildSkew, LayerDataState, PrefetchResult } from "./types.ts";

/*
A whole destination is reusable only while every layer is fresh. Individual
layers can outlive that window for stale-while-revalidate. Lookups check the
clock directly. Timers release unused resources at the retention deadline.
*/

const MAX_RETAINED_DESTINATIONS = 64;
const MAX_RETAINED_LAYERS = 256;

export type PrefetchExit = Exit.Exit<PrefetchResult, PrefetchError>;
export type PrefetchObserver = {
	readonly resolve: (exit: PrefetchExit) => void;
};
export type PrefetchEnd = PrefetchExit;

type InflightOwners = {
	readonly scope: Scope.Closeable;
	readonly handles: Set<object>;
	readonly observers: Set<PrefetchObserver>;
};

/** Explicit state machine for an in-flight destination preparation. */
export type InflightPrefetchState =
	| (InflightOwners & {
			readonly kind: "inflight";
			readonly phase: "starting";
	  })
	| (InflightOwners & {
			readonly kind: "inflight";
			readonly phase: "preparing";
			readonly preparation: Preparation;
	  })
	| (InflightOwners & {
			readonly kind: "inflight";
			readonly phase: "ready";
			readonly preparation: Preparation;
			readonly keepers: Set<object>;
	  })
	| { readonly kind: "ended"; readonly exit: PrefetchEnd };

type InflightEvent =
	| { readonly kind: "start"; readonly preparation: Preparation }
	| { readonly kind: "ready" };

/** Advances an in-flight prefetch through `starting -> preparing -> ready`. */
export function transitionInflightPrefetch(
	state: InflightPrefetchState,
	event: InflightEvent,
): InflightPrefetchState {
	if (state.kind !== "inflight") {
		return state;
	}
	switch (event.kind) {
		case "start":
			return state.phase === "starting"
				? {
						...state,
						phase: "preparing",
						preparation: event.preparation,
					}
				: state;
		case "ready":
			return state.phase === "preparing"
				? { ...state, phase: "ready", keepers: new Set() }
				: state;
	}
}

/** Terminates an in-flight prefetch into `ended`, normalizing pre-start adoption to `superseded`. */
export function endInflightPrefetch(
	state: InflightPrefetchState,
	exit: PrefetchEnd,
): Extract<InflightPrefetchState, { readonly kind: "ended" }> {
	if (state.kind === "ended") {
		return state;
	}
	const normalized =
		state.phase === "starting" &&
		Exit.isSuccess(exit) &&
		exit.value.kind === "taken-by-nav"
			? Exit.succeed<PrefetchResult>({ kind: "superseded" })
			: exit;
	return { kind: "ended", exit: normalized };
}

/** A ready caller can keep one unheld destination until another preparation replaces it. */
export function decideInflightRelease(
	state: InflightPrefetchState,
): "unchanged" | "keep" | "retire" {
	if (state.kind === "ended" || state.handles.size > 0) {
		return "unchanged";
	}
	return state.phase === "ready" && state.keepers.size > 0
		? "keep"
		: "retire";
}

type Retention = {
	readonly release: () => void;
	readonly timer: ClientTimerHandle;
};

type RetainedDestination = Retention & {
	readonly prepared: PreparedPage;
	readonly freshUntil: number;
};

/** Cached per-layer data snapshot retained independently of ancestor cache opt-in. */
export type CachedLayerData = {
	readonly pattern: string;
	readonly destination: string;
	readonly loaderRecords: ReadonlyArray<RouteRecord> | undefined;
	readonly rawServerOutput: unknown;
	readonly rawClientOutput: unknown;
	readonly loaderLocation: PreparedPage["loaderLocation"];
	readonly layerResources: LayerResources;
	readonly preparedAt: number;
	readonly readSequence: number;
	readonly generation: ClientCtx["generation"];
};

/** A client loader can read any matched server output. Compare each shared response once per navigation. */
export function createLoaderInputCheck(records: ReadonlyArray<RouteRecord>) {
	const comparisons = new Map<ReadonlyArray<RouteRecord>, boolean>();
	return (previous: ReadonlyArray<RouteRecord> | undefined): boolean => {
		if (previous === undefined) {
			return false;
		}
		const known = comparisons.get(previous);
		if (known !== undefined) {
			return known;
		}
		const equal =
			previous.length === records.length &&
			previous.every((record, index) => {
				const next = records[index]!;
				return (
					record === next ||
					(record.pattern === next.pattern &&
						compareValuesForStructuralEquality({
							left: record.params,
							right: next.params,
						}) &&
						compareValuesForStructuralEquality({
							left: record.splatValues,
							right: next.splatValues,
						}) &&
						compareValuesForStructuralEquality({
							left: record.searchInput,
							right: next.searchInput,
						}) &&
						compareValuesForStructuralEquality({
							left: record.clientOnlySearchShape,
							right: next.clientOnlySearchShape,
						}) &&
						compareValuesForStructuralEquality({
							left: record.loaderOutput,
							right: next.loaderOutput,
						}))
				);
			});
		comparisons.set(previous, equal);
		return equal;
	};
}

type RetainedLayer = Retention & {
	readonly data: CachedLayerData;
	readonly freshUntil: number;
	readonly retainUntil: number;
};

/** Result of looking up a cached layer entry for one destination and route position. */
export type LayerCacheLookup =
	| {
			readonly kind: "fresh";
			readonly data: CachedLayerData;
	  }
	| {
			readonly kind: "stale";
			readonly data: CachedLayerData;
	  };

export type InflightDestinationEntry = {
	readonly work: PrefetchWork;
	readonly destination: string;
	readonly href: string;
	state: InflightPrefetchState;
};

export type RouteCacheWrite = {
	state:
		| {
				readonly kind: "pending";
				readonly excluded: Map<string, "discard" | "skip-cache">;
		  }
		| {
				readonly kind: "received";
				readonly records: ReadonlyArray<RouteRecord>;
		  }
		| { readonly kind: "retired" };
};

/** Unified route cache store owned by `ClientCtx`. */
export type RouteCacheStore = {
	readonly inflight: Map<string, InflightDestinationEntry>;
	readonly writes: Map<RouteCacheWrite, string>;
	readonly destinations: ClientCache<RetainedDestination>;
	readonly layers: ClientCache<RetainedLayer>;
};

export type PageSelection = {
	readonly destinations: ReadonlySet<string>;
	readonly patterns: ReadonlySet<string>;
};

function releaseRetention(entry: Retention): void {
	entry.timer.cancel();
	entry.release();
}

/** Closing the owner cancels timers and releases retained layers. */
export function createRouteCacheStore(owner: Scope.Closeable): RouteCacheStore {
	return {
		inflight: new Map(),
		writes: new Map(),
		destinations: createClientCache<RetainedDestination>({
			owner,
			capacity: MAX_RETAINED_DESTINATIONS,
			onEvictFn: releaseRetention,
		}),
		layers: createClientCache<RetainedLayer>({
			owner,
			capacity: MAX_RETAINED_LAYERS,
			onEvictFn: releaseRetention,
		}),
	};
}

export function createRouteCacheWrite(): RouteCacheWrite {
	return { state: { kind: "pending", excluded: new Map() } };
}

/** A speculative read that lost eligibility before adoption must restart.
 * A navigation can finish after eviction without repopulating the cache.
 */
export function acceptRouteRecords(
	write: RouteCacheWrite,
	records: ReadonlyArray<RouteRecord>,
): boolean {
	const { state } = write;
	if (state.kind !== "pending") {
		return true;
	}
	write.state = { kind: "received", records };
	for (const record of records) {
		const action = state.excluded.get(record.pattern);
		if (action !== undefined) {
			write.state = { kind: "retired" };
			if (action === "discard") {
				return false;
			}
		}
	}
	return true;
}

/** Track reads only until their owner closes. The committed frame can keep writing during immediate reconciliation. */
export function trackRouteCacheWrite(
	ctx: ClientCtx,
	input: {
		readonly scope: Scope.Closeable;
		readonly destination: string;
		readonly cacheWrite: RouteCacheWrite;
	},
): void {
	ctx.routeCache.writes.set(input.cacheWrite, input.destination);
	addSyncFinalizer(input.scope, () => {
		ctx.routeCache.writes.delete(input.cacheWrite);
	});
}

function retireWrites(ctx: ClientCtx, selection?: PageSelection): void {
	const frame = getCoreState(ctx).frame;
	if (
		frame !== undefined &&
		(selection === undefined || checkSelectedPage(selection, frame))
	) {
		frame.cacheWrite.state = { kind: "retired" };
	}
	for (const [write, destination] of ctx.routeCache.writes) {
		const { state } = write;
		if (
			selection === undefined ||
			selection.destinations.has(destination) ||
			(state.kind === "received" &&
				state.records.some((record) =>
					selection.patterns.has(record.pattern),
				))
		) {
			write.state = { kind: "retired" };
		} else if (state.kind === "pending") {
			const speculative =
				ctx.routeCache.inflight.get(destination)?.work.cacheWrite ===
				write;
			for (const pattern of selection.patterns) {
				if (!state.excluded.has(pattern)) {
					state.excluded.set(
						pattern,
						speculative ? "discard" : "skip-cache",
					);
				}
			}
		}
	}
}

/** Evaluates a retention deadline against the current monotonic clock and generation. */
export function readRetentionWindow(input: {
	readonly expiresAt: number;
	readonly now: number;
	readonly generation: ClientCtx["generation"];
	readonly readGeneration: ClientCtx["generation"];
}):
	| { readonly kind: "stale" }
	| { readonly kind: "fresh"; readonly delayMillis: number } {
	const remaining = input.expiresAt - input.now;
	return input.readGeneration !== input.generation || remaining <= 0
		? { kind: "stale" }
		: { kind: "fresh", delayMillis: Math.min(remaining, MAX_TIMER_MILLIS) };
}

/** Evaluates dual fresh/retain windows for unified `fresh | stale | ended` transitions. */
export function evaluateDualRetentionWindow(input: {
	readonly freshUntil: number;
	readonly retainUntil: number;
	readonly now: number;
	readonly generation: ClientCtx["generation"];
	readonly readGeneration: ClientCtx["generation"];
}):
	| { readonly kind: "fresh"; readonly delayMillis: number }
	| { readonly kind: "stale"; readonly delayMillis: number }
	| { readonly kind: "ended" } {
	if (input.readGeneration !== input.generation) {
		return { kind: "ended" };
	}
	const freshRemaining = input.freshUntil - input.now;
	if (freshRemaining > 0) {
		return {
			kind: "fresh",
			delayMillis: Math.min(freshRemaining, MAX_TIMER_MILLIS),
		};
	}
	const retainRemaining = input.retainUntil - input.now;
	if (retainRemaining > 0) {
		return {
			kind: "stale",
			delayMillis: Math.min(retainRemaining, MAX_TIMER_MILLIS),
		};
	}
	return { kind: "ended" };
}

/** Extracts raw data from a `LayerDataState` when ready, or passes raw blocking data through. */
function unwrapLayerOutput(input: {
	readonly value: unknown;
	readonly isImmediate: boolean;
	readonly present: boolean;
}): { readonly ready: boolean; readonly raw: unknown } {
	if (!input.present) {
		return { ready: true, raw: undefined };
	}
	if (!input.isImmediate) {
		return { ready: true, raw: input.value };
	}
	const state = input.value as LayerDataState<unknown> | undefined;
	if (state !== undefined && state.kind === "ready" && !state.revalidating) {
		return { ready: true, raw: state.data };
	}
	return { ready: false, raw: undefined };
}

/** Every layer must still be fresh for the browser to skip a server request. */
function resolvePageFreshUntil(prepared: PreparedPage): number | undefined {
	if (prepared.entries.length === 0) {
		return undefined;
	}
	let deadline = Infinity;
	for (const [index, entry] of prepared.entries.entries()) {
		const millis = entry.view?.staleTimeMillis;
		if (millis === undefined) {
			return undefined;
		}
		const preparedAt =
			prepared.reusedLayerPreparedAt?.get(index) ?? prepared.preparedAt;
		deadline = Math.min(deadline, preparedAt + millis);
	}
	return deadline;
}

function scheduleEviction(
	ctx: ClientCtx,
	input: {
		readonly expiresAt: number;
		readonly readGeneration: ClientCtx["generation"];
		readonly evictFn: () => void;
	},
): ClientTimerHandle | undefined {
	function remaining() {
		return readRetentionWindow({
			expiresAt: input.expiresAt,
			readGeneration: input.readGeneration,
			now: ctx.runtime.monotonicTimeMillis(),
			generation: ctx.generation,
		});
	}
	const initial = remaining();
	if (initial.kind === "stale") {
		input.evictFn();
		return undefined;
	}
	const timer = ctx.runtime.createTimerHandle();
	function expire(): void {
		const next = remaining();
		if (next.kind === "stale") {
			input.evictFn();
		} else {
			timer.schedule(next.delayMillis, expire);
		}
	}
	timer.schedule(initial.delayMillis, expire);
	return timer;
}

/** Retains one individual route layer according to its `staleTimeMillis` and `retainTimeMillis`. */
export function retainLayerEntry(
	ctx: ClientCtx,
	input: PreparedPage,
	index: number,
): void {
	if (
		input.reusedLayerPreparedAt?.has(index) === true ||
		input.generation !== ctx.generation
	) {
		return;
	}
	const entry = input.entries[index];
	if (entry === undefined) {
		return;
	}
	const record = input.records[index];
	const staleTimeMillis = entry.view?.staleTimeMillis ?? 0;
	const retainTimeMillis = entry.view?.retainTimeMillis ?? 0;
	const effectiveRetainMillis = Math.max(staleTimeMillis, retainTimeMillis);
	if (
		effectiveRetainMillis <= 0 ||
		input.cacheWrite.state.kind === "retired"
	) {
		return;
	}
	const demand = getFreshnessDemand(ctx.freshness);
	if (demand !== null && input.readSequence <= demand.afterSequence) {
		return;
	}
	const isImmediate = record?.transitionMode === "immediate";
	const hasServerLoader = record?.hasServerLoader ?? false;
	const hasClientLoader = entry.view?.clientLoader !== undefined;

	const serverUnwrapped = unwrapLayerOutput({
		value: entry.match.serverOutput,
		isImmediate,
		present: hasServerLoader,
	});
	const clientUnwrapped = unwrapLayerOutput({
		value: entry.match.clientOutput,
		isImmediate,
		present: hasClientLoader,
	});
	if (!serverUnwrapped.ready || !clientUnwrapped.ready) {
		return;
	}
	const key = buildCacheKey({
		destination: input.destination,
		pattern: entry.match.pattern,
		params: entry.match.params,
		splatValues: entry.match.splatValues,
		searchInput: entry.match.input,
	});
	if (key === undefined) {
		return;
	}
	const existing = ctx.routeCache.layers.get(key);
	if (
		existing !== undefined &&
		existing.data.readSequence >= input.readSequence
	) {
		return;
	}
	const freshUntil = input.preparedAt + staleTimeMillis;
	const retainUntil = input.preparedAt + effectiveRetainMillis;
	const timer = scheduleEviction(ctx, {
		expiresAt: retainUntil,
		readGeneration: input.generation,
		evictFn: () => ctx.routeCache.layers.remove(key),
	});
	if (timer === undefined) {
		return;
	}
	const release = entry.layerResources.retain();
	if (release === undefined) {
		timer.cancel();
		return;
	}
	const data: CachedLayerData = {
		pattern: entry.match.pattern,
		destination: input.destination,
		loaderRecords: hasClientLoader ? input.records : undefined,
		rawServerOutput: serverUnwrapped.raw,
		rawClientOutput: clientUnwrapped.raw,
		loaderLocation: input.loaderLocation,
		layerResources: entry.layerResources,
		preparedAt: input.preparedAt,
		readSequence: input.readSequence,
		generation: input.generation,
	};

	ctx.routeCache.layers.put(key, {
		data,
		freshUntil,
		retainUntil,
		release,
		timer,
	});
}

/** Looks up a per-layer cache entry, advancing expiry state synchronously if a deadline has passed. */
export function findCachedLayer(
	ctx: ClientCtx,
	input: {
		readonly destination: string;
		readonly pattern: string;
		readonly params: Readonly<Record<string, string>>;
		readonly splatValues: ReadonlyArray<string>;
		readonly searchInput: unknown;
	},
): LayerCacheLookup | undefined {
	const key = buildCacheKey(input);
	if (key === undefined) {
		return undefined;
	}
	const entry = ctx.routeCache.layers.get(key);
	if (entry === undefined) {
		return undefined;
	}
	const retentionWindow = evaluateDualRetentionWindow({
		freshUntil: entry.freshUntil,
		retainUntil: entry.retainUntil,
		now: ctx.runtime.monotonicTimeMillis(),
		generation: ctx.generation,
		readGeneration: entry.data.generation,
	});
	if (retentionWindow.kind === "ended") {
		ctx.routeCache.layers.remove(key);
		return undefined;
	}
	return { kind: retentionWindow.kind, data: entry.data };
}

/** Retains a prepared destination and every eligible individual layer in the unified route cache. */
export function retainPreparedOutputs(
	ctx: ClientCtx,
	input: { readonly prepared: PreparedPage },
): void {
	const { prepared } = input;
	if (
		prepared.cacheWrite.state.kind === "retired" ||
		prepared.error !== undefined ||
		getCoreState(ctx).lifecycle !== "ready" ||
		prepared.generation !== ctx.generation
	) {
		return;
	}
	const demand = getFreshnessDemand(ctx.freshness);
	if (demand !== null && prepared.readSequence <= demand.afterSequence) {
		return;
	}

	// Retain each individual layer independently (without requiring ancestors to declare staleTimeMillis),
	// preserving the original TTL for any position reused from a fresh cache entry.
	for (let index = 0; index < prepared.entries.length; index += 1) {
		retainLayerEntry(ctx, prepared, index);
	}

	const freshUntil = resolvePageFreshUntil(prepared);
	if (freshUntil === undefined) {
		return;
	}
	const key = prepared.destination;
	const existing = ctx.routeCache.destinations.get(key);
	if (
		existing !== undefined &&
		existing.prepared.readSequence >= prepared.readSequence
	) {
		return;
	}
	const timer = scheduleEviction(ctx, {
		expiresAt: freshUntil,
		readGeneration: prepared.generation,
		evictFn: () => ctx.routeCache.destinations.remove(key),
	});
	if (timer !== undefined) {
		ctx.routeCache.destinations.put(key, {
			prepared,
			freshUntil,
			release: retainLayerResources(prepared.entries),
			timer,
		});
	}
}

/** Retains a committed frame (both destination fast-path and per-layer entries). */
export function retainCommittedFrameOutputs(
	ctx: ClientCtx,
	input: {
		readonly frame: CommittedFrame;
		readonly prepared?: PreparedPage | undefined;
		readonly generation: ClientCtx["generation"];
	},
): void {
	const current = getCoreState(ctx);
	if (
		input.frame.error === undefined &&
		current.lifecycle === "ready" &&
		current.frame === input.frame &&
		input.generation === ctx.generation
	) {
		retainPreparedOutputs(ctx, {
			prepared: input.prepared ?? input.frame,
		});
	}
}

/** Returns a fresh retained destination for blocking fast-path reuse while its window is open. */
export function findFreshDestinationOutputs(
	ctx: ClientCtx,
	destination: string,
): PreparedPage | undefined {
	const retained = ctx.routeCache.destinations.get(destination);
	if (retained === undefined) {
		return undefined;
	}
	if (
		readRetentionWindow({
			expiresAt: retained.freshUntil,
			now: ctx.runtime.monotonicTimeMillis(),
			generation: ctx.generation,
			readGeneration: retained.prepared.generation,
		}).kind === "stale"
	) {
		ctx.routeCache.destinations.remove(destination);
		return undefined;
	}
	return retained.prepared;
}

export function checkSelectedPage(
	selection: PageSelection,
	page: Pick<PreparedPage, "destination" | "records">,
): boolean {
	return (
		selection.destinations.has(page.destination) ||
		page.records.some((record) => selection.patterns.has(record.pattern))
	);
}

// In-flight destination prefetch coordination

function updatePrefetchState(ctx: ClientCtx): void {
	const preparing = [...ctx.routeCache.inflight.values()]
		.filter((entry) => {
			return (
				entry.state.kind === "inflight" &&
				(entry.state.phase === "starting" ||
					entry.state.phase === "preparing")
			);
		})
		.map((entry) => {
			return { href: entry.href };
		});
	const current = getCoreState(ctx).prefetches;
	if (
		current.length === preparing.length &&
		current.every((item, index) => item.href === preparing[index]?.href)
	) {
		return;
	}
	patchState(ctx, { prefetches: preparing });
}

function settleObservers(
	observers: Set<PrefetchObserver>,
	exit: PrefetchExit,
): void {
	const pendingObservers = [...observers];
	for (const observer of pendingObservers) {
		observers.delete(observer);
		observer.resolve(exit);
	}
}

/** Transfers preparation ownership before publishing or invoking cleanup. */
function endInflightEntry(
	ctx: ClientCtx,
	entry: InflightDestinationEntry,
	exit: PrefetchEnd,
): Preparation | undefined {
	const state = entry.state;
	if (state.kind === "ended") {
		return undefined;
	}
	const ended = endInflightPrefetch(state, exit);
	entry.state = ended;
	if (ctx.routeCache.inflight.get(entry.destination) === entry) {
		ctx.routeCache.inflight.delete(entry.destination);
	}
	const preparation =
		state.phase === "starting" ? undefined : state.preparation;
	const takenByNav =
		Exit.isSuccess(ended.exit) && ended.exit.value.kind === "taken-by-nav";
	if (!takenByNav && preparation !== undefined) {
		closeScope(preparation.scope);
	}
	closeScope(state.scope);
	settleObservers(state.observers, ended.exit);
	updatePrefetchState(ctx);
	return preparation;
}

/** Retires all in-flight preparations, retained destinations, and cached per-layer entries. */
export function retireAllRouteCache(ctx: ClientCtx): void {
	retireWrites(ctx);
	ctx.routeCache.destinations.clear();
	ctx.routeCache.layers.clear();
	const entries = [...ctx.routeCache.inflight.values()];
	for (const entry of entries) {
		endInflightEntry(ctx, entry, Exit.succeed({ kind: "superseded" }));
	}
}

/** Records a page build-skew response, retires all route caches, and clears server-provided immediate packs. */
export function recordBuildSkewAndRetire(
	ctx: ClientCtx,
	skew: BuildSkew,
): void {
	ctx.immediatePacks.clear();
	retireAllRouteCache(ctx);
	reportBuildSkew(ctx, skew);
}

/** Evicts matching in-flight prefetches, retained destinations, and per-layer cache entries. */
export function evictRouteCacheSelection(
	ctx: ClientCtx,
	selection: PageSelection,
): void {
	retireWrites(ctx, selection);
	for (const entry of Array.from(ctx.routeCache.inflight.values())) {
		if (entry.work.cacheWrite.state.kind === "retired") {
			endInflightEntry(ctx, entry, Exit.succeed({ kind: "superseded" }));
		}
	}
	for (const [
		destination,
		retained,
	] of ctx.routeCache.destinations.entries()) {
		if (checkSelectedPage(selection, retained.prepared)) {
			ctx.routeCache.destinations.remove(destination);
		}
	}
	for (const [layerKey, cached] of ctx.routeCache.layers.entries()) {
		if (
			selection.destinations.has(cached.data.destination) ||
			selection.patterns.has(cached.data.pattern)
		) {
			ctx.routeCache.layers.remove(layerKey);
		}
	}
}

function retireUnheldEntries(
	ctx: ClientCtx,
	keep: InflightDestinationEntry,
): void {
	const entries = [...ctx.routeCache.inflight.values()];
	for (const entry of entries) {
		if (
			entry !== keep &&
			entry.state.kind === "inflight" &&
			entry.state.handles.size === 0
		) {
			endInflightEntry(ctx, entry, Exit.succeed({ kind: "superseded" }));
		}
	}
}

function openInflightEntry(
	ctx: ClientCtx,
	url: URL,
	handle: object,
): InflightDestinationEntry {
	const starting: Extract<
		InflightPrefetchState,
		{ readonly kind: "inflight"; readonly phase: "starting" }
	> = {
		kind: "inflight",
		phase: "starting",
		scope: Scope.forkUnsafe(ctx.scope, "sequential"),
		handles: new Set([handle]),
		observers: new Set(),
	};
	const entry: InflightDestinationEntry = {
		work: createPrefetchWork(),
		destination: readDestination(url),
		href: url.href,
		state: starting,
	};
	ctx.routeCache.inflight.set(entry.destination, entry);
	const preparation = startPreparation(ctx, {
		url,
		requestKind: "prefetch",
		prefetch: entry.work,
		historyState: undefined,
		mayPrestartLoaders: true,
	});
	if (entry.state !== starting || checkScopeClosed(starting.scope)) {
		closeScope(preparation.scope);
		if (entry.state === starting) {
			endInflightEntry(ctx, entry, Exit.succeed({ kind: "superseded" }));
		}
		return entry;
	}
	entry.state = transitionInflightPrefetch(starting, {
		kind: "start",
		preparation,
	});
	retireUnheldEntries(ctx, entry);
	updatePrefetchState(ctx);
	ctx.runtime.forkInScope(
		starting.scope,
		Effect.map(preparation.ready, (ready) => {
			const state = entry.state;
			if (
				!ready ||
				state.kind !== "inflight" ||
				state.phase !== "preparing"
			) {
				return;
			}
			entry.state = transitionInflightPrefetch(state, { kind: "ready" });
			updatePrefetchState(ctx);
			settleObservers(state.observers, Exit.succeed({ kind: "ready" }));
		}),
	);
	ctx.runtime.forkInScope(
		starting.scope,
		Effect.map(preparation.outcome, (outcome) => {
			if (entry.state.kind === "ended") {
				return;
			}
			if (outcome.kind === "prepared") {
				retainPreparedOutputs(ctx, { prepared: outcome });
				return;
			}
			endInflightEntry(
				ctx,
				entry,
				outcome.kind === "aborted" ||
					outcome.kind === "invalidated-prefetch"
					? Exit.succeed({ kind: "superseded" })
					: Exit.fail(
							new PrefetchError({
								reason: "failed",
								msg: "Prefetch preparation failed.",
								cause: outcome,
							}),
						),
			);
			if (outcome.kind === "build-skew") {
				recordBuildSkewAndRetire(ctx, outcome.skew);
			}
		}),
	);
	return entry;
}

function releaseHandle(
	ctx: ClientCtx,
	entry: InflightDestinationEntry,
	handle: object,
): void {
	const state = entry.state;
	if (state.kind === "ended") {
		return;
	}
	state.handles.delete(handle);
	switch (decideInflightRelease(state)) {
		case "unchanged":
			return;
		case "retire":
			endInflightEntry(ctx, entry, Exit.succeed({ kind: "superseded" }));
			return;
		case "keep":
			retireUnheldEntries(ctx, entry);
	}
}

function acquireInflightEntry(
	ctx: ClientCtx,
	url: URL,
	handle: object,
): InflightDestinationEntry {
	const entry = ctx.routeCache.inflight.get(readDestination(url));
	if (entry === undefined || entry.state.kind === "ended") {
		return openInflightEntry(ctx, url, handle);
	}
	entry.state.handles.add(handle);
	return entry;
}

function checkDestinationActiveOrCommitted(ctx: ClientCtx, url: URL): boolean {
	const destination = readDestination(url);
	const frame = getCoreState(ctx).frame;
	if (
		frame?.generation === ctx.generation &&
		(destination === frame.destination ||
			checkOnlyClientOnlySearchChanged({
				currentUrl: new URL(frame.href),
				nextUrl: url,
				clientOnlySearchShapes: frame.clientOnlySearchShapes,
			}))
	) {
		return true;
	}
	const candidate = getActiveCandidate(ctx);
	return (
		candidate?.generation === ctx.generation &&
		destination === readDestination(new URL(candidate.intent.href))
	);
}

/** Prepares a destination as an interruptible Effect; interruption releases caller ownership. */
export function prefetchDestinationEffect(
	ctx: ClientCtx,
	input: { readonly url: URL },
): Effect.Effect<PrefetchResult, PrefetchError> {
	return Effect.callback<PrefetchResult, PrefetchError>((resume) => {
		const coreState = getCoreState(ctx);
		if (coreState.lifecycle !== "ready" || coreState.frame === undefined) {
			resume(Effect.interrupt);
			return;
		}
		if (checkDestinationActiveOrCommitted(ctx, input.url)) {
			resume(Effect.succeed({ kind: "not-needed" }));
			return;
		}
		const handle = {};
		const entry = acquireInflightEntry(ctx, input.url, handle);
		const active = entry.state;
		if (active.kind === "ended") {
			resume(active.exit);
			return;
		}
		const scope = Scope.forkUnsafe(active.scope, "sequential");
		const observers = active.observers;
		type CallerState =
			| { readonly kind: "pending" }
			| { readonly kind: "keeping"; readonly keepers: Set<object> }
			| { readonly kind: "ended" };
		let state: CallerState = { kind: "pending" };

		function finish(exit: PrefetchExit): void {
			const previous = state;
			if (previous.kind === "ended") {
				return;
			}
			state = { kind: "ended" };
			observers.delete(observer);
			if (previous.kind === "keeping") {
				previous.keepers.delete(handle);
			}
			closeScope(scope);
			if (previous.kind === "pending") {
				resume(exit);
			}
		}

		const observer: PrefetchObserver = {
			resolve(exit) {
				if (state.kind !== "pending") {
					return;
				}
				if (!Exit.isSuccess(exit) || exit.value.kind !== "ready") {
					finish(exit);
					return;
				}
				const current = entry.state;
				if (current.kind !== "inflight" || current.phase !== "ready") {
					finish(
						current.kind === "ended"
							? current.exit
							: Exit.succeed({ kind: "superseded" }),
					);
					return;
				}
				const { keepers } = current;
				keepers.add(handle);
				state = { kind: "keeping", keepers };
				releaseHandle(ctx, entry, handle);
				resume(Effect.succeed({ kind: "ready" }));
			},
		};

		addSyncFinalizer(scope, () => {
			finish(
				getCoreState(ctx).lifecycle === "disposed"
					? Exit.interrupt()
					: entry.state.kind === "ended"
						? entry.state.exit
						: Exit.succeed({ kind: "superseded" }),
			);
		});

		if (checkScopeClosed(scope)) {
			return;
		}
		if (entry.state.kind === "inflight" && entry.state.phase === "ready") {
			observer.resolve(Exit.succeed({ kind: "ready" }));
		} else if (entry.state.kind === "ended") {
			finish(entry.state.exit);
		} else {
			entry.state.observers.add(observer);
		}

		return Effect.sync(() => {
			const previous = state;
			finish(Exit.interrupt());
			if (previous.kind === "pending") {
				releaseHandle(ctx, entry, handle);
			} else if (
				previous.kind === "keeping" &&
				decideInflightRelease(entry.state) === "retire"
			) {
				endInflightEntry(
					ctx,
					entry,
					Exit.succeed({ kind: "superseded" }),
				);
			}
		});
	});
}

/**
 * Holds speculative work until the returned function releases its ownership.
 * Skips destinations that are already committed or actively being navigated to.
 */
export function holdPrefetch(ctx: ClientCtx, url: URL): () => void {
	const coreState = getCoreState(ctx);
	if (
		coreState.lifecycle !== "ready" ||
		coreState.frame === undefined ||
		checkDestinationActiveOrCommitted(ctx, url)
	) {
		return () => undefined;
	}
	const handle = {};
	const entry = acquireInflightEntry(ctx, url, handle);
	let ownership: "held" | "released" = "held";
	return () => {
		if (ownership === "released") {
			return;
		}
		ownership = "released";
		releaseHandle(ctx, entry, handle);
	};
}

/**
 * Holds an already-active prefetch for `destination` without starting a new
 * request, returning a release function when a live entry exists.
 */
export function holdExistingPrefetch(
	ctx: ClientCtx,
	destination: string,
): (() => void) | undefined {
	const entry = ctx.routeCache.inflight.get(destination);
	if (entry === undefined || entry.state.kind === "ended") {
		return undefined;
	}
	const handle = {};
	entry.state.handles.add(handle);
	let ownership: "held" | "released" = "held";
	return () => {
		if (ownership === "released") {
			return;
		}
		ownership = "released";
		releaseHandle(ctx, entry, handle);
	};
}

/** Transfers preparation ownership to navigation and ends prefetch observers. */
export function takePrefetchForNav(
	ctx: ClientCtx,
	destination: string,
	forceServerPreparation: boolean,
):
	| {
			readonly preparation: Preparation;
			readonly work: PrefetchWork;
			readonly href: string;
	  }
	| undefined {
	const entry = ctx.routeCache.inflight.get(destination);
	if (entry === undefined) {
		return undefined;
	}
	if (forceServerPreparation) {
		endInflightEntry(ctx, entry, Exit.succeed({ kind: "superseded" }));
		return undefined;
	}
	const preparation = endInflightEntry(
		ctx,
		entry,
		Exit.succeed({ kind: "taken-by-nav" }),
	);
	return preparation === undefined
		? undefined
		: { preparation, work: entry.work, href: entry.href };
}
