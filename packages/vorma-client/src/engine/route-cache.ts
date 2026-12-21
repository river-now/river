import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import { compareValuesForStructuralEquality } from "primitives-ts/value-comparison";
import {
	ROUTE_CACHE_FAILURE_SOURCE,
	TRANSITION_MODE_PROTOCOL,
} from "../protocol/contract.ts";
import { checkOnlyClientOnlySearchChanged } from "../protocol/search.ts";
import type { RouteRecord } from "../protocol/wire.ts";
import { getActiveCandidate } from "./candidate-slot.ts";
import {
	canAdoptPrefetch,
	canRetainOutputs,
	decideInflightRelease,
} from "./route-decisions.ts";
import type {
	ActivePrefetch,
	CacheEvent,
	RetainedEntry,
	Store,
	PrefetchAction,
	PageSelection,
	RouteDecision,
	RouteEvent,
	RouteWrite,
	WriteState,
} from "./route-decisions.ts";
import { installClientEvent } from "./transitions.ts";
export type { PageSelection } from "./route-decisions.ts";
import { buildCacheKey } from "./client-cache.ts";
import { recordPreparedChain } from "./client-loaders.ts";
import type { CommittedFrame } from "./core-state.ts";
import type { ClientCtx } from "./ctx.ts";
import { PrefetchError } from "./errors.ts";
import { reportFailure } from "./events.ts";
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

type PrefetchExit = Exit.Exit<PrefetchResult, PrefetchError>;
export type PrefetchHandle =
	| { readonly kind: "hold" }
	| {
			readonly kind: "observer";
			readonly resolve: (exit: PrefetchExit) => void;
	  };

/** Cached per-layer data snapshot retained independently of ancestor cache opt-in. */
export type CachedLayerData = {
	readonly pattern: string;
	readonly destination: string;
	readonly clientLoaderInputRecords: ReadonlyArray<RouteRecord> | undefined;
	readonly rawServerOutput: unknown;
	readonly rawClientOutput: unknown;
	readonly clientLoaderLocation: PreparedPage["clientLoaderLocation"];
	readonly layerResources: LayerResources;
	readonly preparedAtMillis: number;
	readonly readSequence: number;
	readonly generation: ClientCtx["generation"];
};

/** A client loader can read any matched server output. Compare each shared response once per navigation. */
export function createClientLoaderInputCheck(
	records: ReadonlyArray<RouteRecord>,
) {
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
							propertyOrder: "compare",
							left: record.params,
							right: next.params,
						}) &&
						compareValuesForStructuralEquality({
							propertyOrder: "compare",
							left: record.splatValues,
							right: next.splatValues,
						}) &&
						compareValuesForStructuralEquality({
							propertyOrder: "compare",
							left: record.searchInput,
							right: next.searchInput,
						}) &&
						compareValuesForStructuralEquality({
							propertyOrder: "compare",
							left: record.clientOnlySearchShape,
							right: next.clientOnlySearchShape,
						}) &&
						compareValuesForStructuralEquality({
							propertyOrder: "compare",
							left: record.serverOutput,
							right: next.serverOutput,
						}))
				);
			});
		comparisons.set(previous, equal);
		return equal;
	};
}

/** Result of looking up a cached layer entry for one destination and route position. */
export type LayerCacheLookup = {
	readonly kind: "fresh" | "stale";
	readonly key: string;
	readonly data: CachedLayerData;
};

export type PrefetchResources = {
	readonly work: PrefetchWork;
	readonly href: string;
	readonly scope: Scope.Closeable;
};

/** An unavailable clock cannot authorize timed reuse. Keep that fact on
 * the answer so that a later clock read cannot give it a younger age. */
export type RouteTimeMillis = number | "unavailable";

export function readRouteTimeMillis(ctx: ClientCtx): RouteTimeMillis {
	const clock = Result.try(() => ctx.runtime.monotonicTimeMillis());
	if (Result.isSuccess(clock) && Number.isFinite(clock.success)) {
		return clock.success;
	}
	reportFailure(
		ctx,
		ROUTE_CACHE_FAILURE_SOURCE,
		Result.isFailure(clock)
			? clock.failure
			: new RangeError("The route clock returned a non-finite time."),
	);
	return "unavailable";
}

export function earliestPreparationTimeMillis(input: {
	readonly mounted: RouteTimeMillis | undefined;
	readonly reused: RouteTimeMillis;
}): RouteTimeMillis {
	const { mounted, reused } = input;
	if (mounted === "unavailable" || reused === "unavailable") {
		return "unavailable";
	}
	return mounted === undefined ? reused : Math.min(mounted, reused);
}

export type RouteCacheWrite = RouteWrite & {
	/**
	 * The first complete page preparation or server reconciliation sets this
	 * timestamp. A new deployment can delay publication, and invalidation can
	 * forbid publication. Neither event changes the age of the server answer.
	 */
	firstPreparedAtMillis?: RouteTimeMillis;
};

function releaseEntries(entries: ReadonlyArray<RetainedEntry>): void {
	for (const entry of entries) {
		entry.timer.cancel();
		entry.release();
	}
}

export function changeRouteCache(ctx: ClientCtx, event: CacheEvent) {
	const decision = installClientEvent(ctx, { kind: "routes", event });
	if (decision.kind !== "change") {
		throw new Error("Expected a route cache operation.");
	}
	releaseEntries(decision.release);
	return decision.match;
}

export function createRouteCacheWrite(
	destination: string,
	readSequence: number,
	initial: WriteState = { kind: "pending", excluded: new Map() },
): RouteCacheWrite {
	return {
		owner: Symbol(),
		destination,
		readSequence,
		initial,
	};
}

/** Only a complete page or server reconciliation can establish the age of a shared read. */
export function recordPagePreparationTimeMillis(
	ctx: ClientCtx,
	write: RouteCacheWrite,
): RouteTimeMillis {
	write.firstPreparedAtMillis ??= readRouteTimeMillis(ctx);
	return write.firstPreparedAtMillis;
}

export function beginRouteCacheWrite(
	ctx: ClientCtx,
	write: RouteCacheWrite,
): () => void {
	const handle = Symbol();
	installClientEvent(ctx, {
		kind: "routes",
		event: { kind: "begin", write, handle },
	});
	return () => {
		installClientEvent(ctx, {
			kind: "routes",
			event: { kind: "release", handle },
		});
	};
}

/** A later hold cannot restore permission after the last owner releases a read. */
export function holdRouteCacheWrite(
	ctx: ClientCtx,
	write: RouteCacheWrite,
): () => void {
	const handle = Symbol();
	installClientEvent(ctx, {
		kind: "routes",
		event: { kind: "hold", owner: write.owner, handle },
	});
	return () => {
		installClientEvent(ctx, {
			kind: "routes",
			event: { kind: "release", handle },
		});
	};
}

export function consumeRouteCacheWrite(
	ctx: ClientCtx,
	write: RouteCacheWrite,
): void {
	installClientEvent(ctx, {
		kind: "routes",
		event: { kind: "consume", owner: write.owner },
	});
}

export function readRouteWrite(
	ctx: ClientCtx,
	write: RouteCacheWrite,
): WriteState {
	return (
		ctx.decisions.routes.writes.get(write.owner)?.state ?? {
			kind: "retired",
		}
	);
}

/** A retained destination supplies its outputs once to this navigation.
 * Preserve their original age and read sequence while tracking invalidation
 * independently of the prefetch and any other mounted copy. */
export function consumeDestination(
	ctx: ClientCtx,
	retained: PreparedPage,
	scope: Scope.Closeable,
): RouteCacheWrite {
	const write = createRouteCacheWrite(
		retained.cacheWrite.destination,
		retained.readSequence,
		{
			kind: "consumed",
			patterns: retained.records.map((record) => record.pattern),
		},
	);
	write.firstPreparedAtMillis = retained.preparedAtMillis;
	addSyncFinalizer(scope, beginRouteCacheWrite(ctx, write));
	return write;
}

export function prepareRouteRetirement(
	selection?: PageSelection,
	committing?: RouteCacheWrite,
	beforeSequence?: number,
): Extract<RouteEvent, { kind: "retire" }> {
	return {
		kind: "retire",
		beforeSequence,
		selection,
		committing: committing?.owner,
	};
}

/** Evaluates a retention deadline against the current monotonic clock and generation. */
export function readRetentionWindow(input: {
	readonly expiresAtMillis: number;
	readonly nowMillis: number;
	readonly generation: ClientCtx["generation"];
	readonly readGeneration: ClientCtx["generation"];
}):
	| { readonly kind: "stale" }
	| { readonly kind: "fresh"; readonly delayMillis: number } {
	const remainingMillis = input.expiresAtMillis - input.nowMillis;
	return input.readGeneration !== input.generation || remainingMillis <= 0
		? { kind: "stale" }
		: {
				kind: "fresh",
				delayMillis: Math.min(remainingMillis, MAX_TIMER_MILLIS),
			};
}

export { evaluateDualRetentionWindow } from "./route-decisions.ts";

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
function resolvePageFreshUntilMillis(
	prepared: PreparedPage,
): number | undefined {
	if (prepared.entries.length === 0) {
		return undefined;
	}
	let deadlineMillis = Infinity;
	for (const [index, entry] of prepared.entries.entries()) {
		const staleTimeMillis = entry.view?.staleTimeMillis;
		if (staleTimeMillis === undefined) {
			return undefined;
		}
		const preparedAtMillis =
			prepared.reusedLayerPreparedAtMillis?.get(index) ??
			prepared.preparedAtMillis;
		if (preparedAtMillis === "unavailable") {
			return undefined;
		}
		deadlineMillis = Math.min(
			deadlineMillis,
			preparedAtMillis + staleTimeMillis,
		);
	}
	return deadlineMillis;
}

function scheduleEviction(
	ctx: ClientCtx,
	input: {
		readonly expiresAtMillis: number;
		readonly readGeneration: ClientCtx["generation"];
		readonly key: string;
		readonly store: Store;
	},
): ClientTimerHandle | undefined {
	function readWindow() {
		const nowMillis = readRouteTimeMillis(ctx);
		if (nowMillis === "unavailable") {
			return undefined;
		}
		return readRetentionWindow({
			expiresAtMillis: input.expiresAtMillis,
			readGeneration: input.readGeneration,
			nowMillis,
			generation: ctx.generation,
		});
	}
	const initial = readWindow();
	if (initial?.kind !== "fresh") {
		return undefined;
	}
	const timer = ctx.runtime.createTimerHandle();
	function arm(delayMillis: number): ClientTimerHandle | undefined {
		// A clock can complete sleep synchronously. Never insert an entry
		// after its timer has gone, or recurse on an early synchronous wake.
		const registration: { phase: "starting" | "waiting" | "ended" } = {
			phase: "starting",
		};
		function remove(): void {
			registration.phase = "ended";
			changeRouteCache(ctx, {
				kind: "remove",
				store: input.store,
				key: input.key,
				timer,
			});
		}
		timer.schedule(
			delayMillis,
			() => {
				if (registration.phase === "starting") {
					remove();
					return;
				}
				const next = readWindow();
				if (next?.kind !== "fresh") {
					remove();
				} else if (
					ctx.decisions.routes[input.store].get(input.key)?.timer ===
					timer
				) {
					arm(next.delayMillis);
				}
			},
			(cause) => {
				remove();
				reportFailure(ctx, ROUTE_CACHE_FAILURE_SOURCE, cause);
			},
		);
		if (registration.phase === "ended") {
			return undefined;
		}
		registration.phase = "waiting";
		return timer;
	}
	return arm(initial.delayMillis);
}

/** Layer eviction can run application cleanup, including navigation or invalidation of this very read. */
export function retainLayerEntries(
	ctx: ClientCtx,
	prepared: PreparedPage,
	positions: Iterable<number>,
): void {
	const releaseWrite = holdRouteCacheWrite(ctx, prepared.cacheWrite);
	try {
		for (const index of positions) {
			if (!canRetainOutputs(ctx.decisions, prepared, "layers")) {
				return;
			}
			retainLayerEntry(ctx, prepared, index);
		}
	} finally {
		releaseWrite();
	}
}

/** Retains one individual route layer according to its `staleTimeMillis` and `retainTimeMillis`. */
function retainLayerEntry(
	ctx: ClientCtx,
	input: PreparedPage,
	index: number,
): void {
	if (
		input.preparedAtMillis === "unavailable" ||
		input.reusedLayerPreparedAtMillis?.has(index) === true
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
	if (effectiveRetainMillis <= 0) {
		return;
	}
	const isImmediate =
		record?.transitionMode === TRANSITION_MODE_PROTOCOL.immediate;
	const hasServerLoader = record?.hasServerLoader ?? false;
	const { hasClientLoader } = entry;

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
		destination: input.cacheWrite.destination,
		pattern: entry.match.pattern,
		params: entry.match.params,
		splatValues: entry.match.splatValues,
		searchInput: entry.match.input,
	});
	if (key === undefined) {
		return;
	}

	const freshUntilMillis = input.preparedAtMillis + staleTimeMillis;
	const retainUntilMillis = input.preparedAtMillis + effectiveRetainMillis;
	const timer = scheduleEviction(ctx, {
		expiresAtMillis: retainUntilMillis,
		readGeneration: input.generation,
		store: "layers",
		key,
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
		destination: input.cacheWrite.destination,
		clientLoaderInputRecords: hasClientLoader ? input.records : undefined,
		rawServerOutput: serverUnwrapped.raw,
		rawClientOutput: clientUnwrapped.raw,
		clientLoaderLocation: input.clientLoaderLocation,
		layerResources: entry.layerResources,
		preparedAtMillis: input.preparedAtMillis,
		readSequence: input.readSequence,
		generation: input.generation,
	};

	changeRouteCache(ctx, {
		kind: "put",
		key,
		writer: input.cacheWrite.owner,
		entry: { data, release, timer, freshUntilMillis, retainUntilMillis },
	});
}

function lookupRouteCache(ctx: ClientCtx, store: Store, key: string) {
	const nowMillis = readRouteTimeMillis(ctx);
	return nowMillis === "unavailable"
		? undefined
		: changeRouteCache(ctx, { kind: "get", store, key, nowMillis });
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
	const match = lookupRouteCache(ctx, "layers", key);
	if (match === undefined || !("data" in match.entry)) {
		return undefined;
	}
	return { kind: match.freshness, key, data: match.entry.data };
}

/** Retains a prepared destination and every eligible individual layer in the unified route cache. */
export function retainPreparedOutputs(
	ctx: ClientCtx,
	input: { readonly prepared: PreparedPage },
): void {
	const { prepared } = input;
	// Retain each individual layer independently (without requiring ancestors to declare staleTimeMillis),
	// preserving the original TTL for any position reused from a fresh cache entry.
	retainLayerEntries(ctx, prepared, prepared.entries.keys());
	// Only reuse client loader work after the server has verified the inputs.
	if (!canRetainOutputs(ctx.decisions, prepared, "destinations")) {
		return;
	}

	const freshUntilMillis = resolvePageFreshUntilMillis(prepared);
	if (freshUntilMillis === undefined) {
		return;
	}
	const key = prepared.cacheWrite.destination;

	const timer = scheduleEviction(ctx, {
		expiresAtMillis: freshUntilMillis,
		readGeneration: prepared.generation,
		store: "destinations",
		key,
	});
	if (timer !== undefined) {
		changeRouteCache(ctx, {
			kind: "put",
			key,
			writer: prepared.cacheWrite.owner,
			entry: {
				prepared,
				release: retainLayerResources(prepared.entries),
				timer,
				freshUntilMillis,
			},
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
	const match = lookupRouteCache(ctx, "destinations", destination);
	return match !== undefined && "prepared" in match.entry
		? match.entry.prepared
		: undefined;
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

function activePrefetch(ctx: ClientCtx, resources: PrefetchResources) {
	const active = ctx.decisions.routes.prefetches.get(
		resources.work.cacheWrite.destination,
	);
	return active?.resources === resources ? active.state : undefined;
}

function movePrefetch(
	ctx: ClientCtx,
	entry: PrefetchResources,
	action: PrefetchAction,
) {
	const decision = installClientEvent(ctx, {
		kind: "routes",
		event: {
			kind: "prefetch",
			resources: entry,
			action,
		},
	});
	return decision.kind === "prefetch" ? decision.next : undefined;
}

function updatePrefetchState(ctx: ClientCtx): void {
	const preparing = [...ctx.decisions.routes.prefetches.values()]
		.filter((entry) => entry.state.phase !== "ready")
		.map((entry) => {
			return { href: entry.resources.href };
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
	handles: ReadonlySet<PrefetchHandle>,
	exit: PrefetchExit,
): void {
	for (const handle of handles) {
		if (handle.kind === "observer") {
			handle.resolve(exit);
		}
	}
}

function releasePrefetch(
	ctx: ClientCtx,
	detached: ActivePrefetch,
	exit: PrefetchExit,
): Preparation | undefined {
	const { resources, state } = detached;
	const preparation =
		state.phase === "starting" ? undefined : state.preparation;
	const adopted = Exit.isSuccess(exit) && exit.value.kind === "taken-by-nav";
	if (!adopted) {
		closeScope(preparation?.scope ?? resources.work.assemblyScope);
	}
	closeScope(resources.scope);
	settleObservers(state.handles, exit);
	updatePrefetchState(ctx);
	return adopted ? preparation : undefined;
}

/** Transfers preparation ownership before publishing or invoking cleanup. */
function endInflightEntry(
	ctx: ClientCtx,
	entry: PrefetchResources,
	exit: PrefetchExit,
): Preparation | undefined {
	const outcome = Exit.isFailure(exit)
		? "failure"
		: exit.value.kind === "taken-by-nav"
			? "taken-by-nav"
			: "superseded";
	const ended = movePrefetch(ctx, entry, { kind: "end", outcome });
	if (ended?.kind !== "ended") {
		return undefined;
	}
	return releasePrefetch(
		ctx,
		ended.detached,
		ended.outcome === "superseded"
			? Exit.succeed({ kind: "superseded" })
			: exit,
	);
}

function releasePrefetches(
	ctx: ClientCtx,
	detached: ReadonlyArray<ActivePrefetch>,
	exit: PrefetchExit,
) {
	for (const entry of detached) {
		releasePrefetch(ctx, entry, exit);
	}
}

/** Detach every selected read before releasing the first resource. Cleanup can
 * synchronously start a new navigation or prefetch the same destination. */
export function retireRouteReads(
	ctx: ClientCtx,
	selection?: PageSelection,
	committing?: RouteCacheWrite,
	planned?: RouteDecision,
): () => void {
	const decision =
		planned ??
		installClientEvent(ctx, {
			kind: "routes",
			event: prepareRouteRetirement(selection, committing),
		});
	if (decision.kind !== "retire") {
		throw new Error("Expected a route retirement.");
	}
	// An abort listener may itself end the session. Its disposal cannot
	// change the result of an earlier retirement.
	const exit: PrefetchExit =
		ctx.decisions.lifecycle === "disposed"
			? Exit.interrupt()
			: Exit.succeed({ kind: "superseded" });
	return () => {
		releasePrefetches(ctx, decision.prefetches, exit);
		releaseEntries(decision.destinations);
		releaseEntries(decision.layers);
	};
}

/** A new deployment keeps only its committing read. */
export function retireAllRouteCache(
	ctx: ClientCtx,
	committing?: RouteCacheWrite,
	planned?: RouteDecision,
): void {
	const release = retireRouteReads(ctx, undefined, committing, planned);
	release();
}

/** Records a page build-skew response, retires all route caches, and clears server-provided immediate packs. */
export function recordBuildSkewAndRetire(
	ctx: ClientCtx,
	skew: BuildSkew,
): void {
	ctx.immediatePacks.clear();
	ctx.clientLoaderRegistry.clearDeployment();
	retireAllRouteCache(ctx);

	reportBuildSkew(ctx, skew);
}

function retireUnheldEntries(ctx: ClientCtx, keep: PrefetchResources): void {
	const detached: Array<ActivePrefetch> = [];
	for (const {
		resources,
		state,
	} of ctx.decisions.routes.prefetches.values()) {
		if (resources !== keep && state.handles.size === 0) {
			const ended = movePrefetch(ctx, resources, {
				kind: "end",
				outcome: "superseded",
			});
			if (ended?.kind === "ended") {
				detached.push(ended.detached);
			}
		}
	}
	releasePrefetches(ctx, detached, Exit.succeed({ kind: "superseded" }));
}

function openInflightEntry(
	ctx: ClientCtx,
	url: URL,
	handle: PrefetchHandle,
): PrefetchResources {
	const destination = readDestination(url);
	const entry: PrefetchResources = {
		work: createPrefetchWork(
			destination,
			installClientEvent(ctx, { kind: "sequence" }),
		),
		href: url.href,
		scope: Scope.forkUnsafe(ctx.scope, "sequential"),
	};
	// Install the first observer before application work can synchronously
	// supersede this read. Its exit never needs a second mutable record.
	if (movePrefetch(ctx, entry, { kind: "open", handle }) === undefined) {
		closeScope(entry.scope);
		closeScope(entry.work.assemblyScope);
		if (handle.kind === "observer") {
			handle.resolve(Exit.interrupt());
		}
		return entry;
	}
	const preparation = startPreparation(ctx, {
		url,
		plan: installClientEvent(ctx, {
			kind: "prepare",
			intent: { kind: "prefetch" },
		}),
		prefetch: entry.work,
		historyState: undefined,
	});
	if (
		checkScopeClosed(entry.scope) ||
		movePrefetch(ctx, entry, { kind: "start", preparation }) === undefined
	) {
		closeScope(preparation.scope);
		endInflightEntry(ctx, entry, Exit.succeed({ kind: "superseded" }));
		return entry;
	}
	retireUnheldEntries(ctx, entry);
	updatePrefetchState(ctx);
	ctx.runtime.forkInScope(
		entry.scope,
		Effect.map(preparation.ready, (ready) => {
			const active = activePrefetch(ctx, entry);
			if (!ready || active === undefined) {
				return;
			}
			const next = movePrefetch(ctx, entry, { kind: "ready" });
			if (next?.kind !== "inflight") {
				return;
			}
			if (decideInflightRelease(next) === "keep") {
				retireUnheldEntries(ctx, entry);
			}
			updatePrefetchState(ctx);
			settleObservers(active.handles, Exit.succeed({ kind: "ready" }));
		}),
	);
	ctx.runtime.forkInScope(
		entry.scope,
		Effect.map(preparation.outcome, (outcome) => {
			if (activePrefetch(ctx, entry) === undefined) {
				return;
			}
			if (outcome.kind === "prepared") {
				// A different deployment stays available for adoption as a
				// complete page. Its views and outputs cannot serve this one.
				if (
					outcome.assetBuildId ===
					getCoreState(ctx).frame?.assetBuildId
				) {
					recordPreparedChain(ctx.clientLoaderRegistry, outcome);
					retainPreparedOutputs(ctx, { prepared: outcome });
					consumeRouteCacheWrite(ctx, outcome.cacheWrite);
				}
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
				ctx.replacePendingPageReads();
			}
		}),
	);
	return entry;
}

function releaseHandle(
	ctx: ClientCtx,
	entry: PrefetchResources,
	handle: PrefetchHandle,
): void {
	const state = movePrefetch(ctx, entry, { kind: "release", handle });
	if (state === undefined) {
		return;
	}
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
	handle: PrefetchHandle,
): PrefetchResources {
	const current = ctx.decisions.routes.prefetches.get(readDestination(url));
	if (current === undefined) {
		return openInflightEntry(ctx, url, handle);
	}
	const { resources, state } = current;
	movePrefetch(ctx, resources, { kind: "acquire", handle });
	if (state.phase === "ready" && handle.kind === "observer") {
		if (state.handles.size === 0) {
			retireUnheldEntries(ctx, resources);
		}
		handle.resolve(Exit.succeed({ kind: "ready" }));
	}
	return resources;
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
		ctx.decisions.navigation.kind === "running" &&
		destination ===
			readDestination(new URL(ctx.decisions.navigation.plan.intent.href))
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
		const observer: PrefetchHandle = { kind: "observer", resolve: resume };
		const entry = acquireInflightEntry(ctx, input.url, observer);
		return Effect.sync(() => releaseHandle(ctx, entry, observer));
	});
}

/** A stale release must neither retain the page nor drop a later caller's hold. */
function heldRelease(
	ctx: ClientCtx,
	destination: string,
	handle: PrefetchHandle,
): () => void {
	return () => {
		const current =
			ctx.decisions.routes.prefetches.get(destination)?.resources;
		if (current !== undefined) {
			releaseHandle(ctx, current, handle);
		}
	};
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
	const handle: PrefetchHandle = { kind: "hold" };
	const entry = acquireInflightEntry(ctx, url, handle);
	return heldRelease(ctx, entry.work.cacheWrite.destination, handle);
}

/**
 * Holds an already-active prefetch for `destination` without starting a new
 * request, returning a release function when a live entry exists.
 */
export function holdExistingPrefetch(
	ctx: ClientCtx,
	destination: string,
): (() => void) | undefined {
	const entry = ctx.decisions.routes.prefetches.get(destination)?.resources;
	if (entry === undefined) {
		return undefined;
	}
	const handle: PrefetchHandle = { kind: "hold" };
	if (movePrefetch(ctx, entry, { kind: "acquire", handle }) === undefined) {
		return undefined;
	}
	return heldRelease(ctx, entry.work.cacheWrite.destination, handle);
}

/** Transfers preparation ownership to navigation and ends prefetch observers. */
export function takePrefetchForNav(
	ctx: ClientCtx,
	destination: string,
	forceServerPreparation: boolean,
	patterns?: ReadonlyArray<string>,
):
	| {
			readonly preparation: Preparation;
			readonly work: PrefetchWork;
			readonly href: string;
	  }
	| undefined {
	const entry = ctx.decisions.routes.prefetches.get(destination)?.resources;
	if (entry === undefined) {
		return undefined;
	}
	if (
		forceServerPreparation ||
		(patterns !== undefined &&
			!canAdoptPrefetch(
				readRouteWrite(ctx, entry.work.cacheWrite),
				patterns,
			))
	) {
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
