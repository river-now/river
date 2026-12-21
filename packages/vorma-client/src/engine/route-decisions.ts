import { MAX_TIMER_MILLIS } from "primitives-ts/__internal";
import { getFreshnessDemand } from "./freshness.ts";
import type { Preparation, PreparedPage } from "./prepare.ts";
import type {
	CachedLayerData,
	PrefetchHandle,
	PrefetchResources,
} from "./route-cache.ts";
import type { ClientTimerHandle } from "./runtime.ts";
import type { ClientDecisions } from "./transitions.ts";
/** Evaluates dual fresh/retain windows for unified `fresh | stale | ended` transitions. */
export function evaluateDualRetentionWindow<Generation>(input: {
	readonly freshUntilMillis: number;
	readonly retainUntilMillis: number;
	readonly nowMillis: number;
	readonly generation: Generation;
	readonly readGeneration: Generation;
}):
	| { readonly kind: "fresh"; readonly delayMillis: number }
	| { readonly kind: "stale"; readonly delayMillis: number }
	| { readonly kind: "ended" } {
	if (input.readGeneration !== input.generation) {
		return { kind: "ended" };
	}
	const freshRemainingMillis = input.freshUntilMillis - input.nowMillis;
	if (freshRemainingMillis > 0) {
		return {
			kind: "fresh",
			delayMillis: Math.min(freshRemainingMillis, MAX_TIMER_MILLIS),
		};
	}
	const retainRemainingMillis = input.retainUntilMillis - input.nowMillis;
	if (retainRemainingMillis > 0) {
		return {
			kind: "stale",
			delayMillis: Math.min(retainRemainingMillis, MAX_TIMER_MILLIS),
		};
	}
	return { kind: "ended" };
}

export type PageSelection = {
	readonly destinations: ReadonlySet<string>;
	readonly patterns: ReadonlySet<string>;
};

export type WriteState =
	| {
			readonly kind: "pending";
			readonly excluded: ReadonlyMap<string, "discard" | "skip-cache">;
	  }
	| {
			readonly kind: "received" | "consumed";
			readonly patterns: ReadonlyArray<string>;
	  }
	| { readonly kind: "retired" | "no-reuse" };

/** Each attempt has its own write permission, even when it adopts a
 * retained result with the same original read sequence. */
export type RouteWrite = {
	readonly owner: symbol;
	readonly destination: string;
	readonly readSequence: number;
	readonly initial: WriteState;
};

type ActiveWrite = {
	readonly destination: string;
	readonly readSequence: number;
	readonly state: WriteState;
};

/** A local transition would copy this read into a new frame. A deferred
 * mutation can outlast its original read, so check the read's sequence. */
export function canReuseMountedPage(input: {
	readonly state: WriteState;
	readonly readSequence: number;
	readonly firstReusableSequence: number;
	readonly retiredMountedRead: number | undefined;
}): boolean {
	return (
		(input.state.kind === "received" || input.state.kind === "consumed") &&
		input.readSequence >= input.firstReusableSequence &&
		input.readSequence !== input.retiredMountedRead
	);
}

/** A loader may observe any matched record, even before the server
 * confirms the chain. Check the entire destination before transfer. */
export function canAdoptPrefetch(
	state: WriteState,
	patterns: ReadonlyArray<string>,
): boolean {
	switch (state.kind) {
		case "pending":
			return !patterns.some((pattern) => state.excluded.has(pattern));
		case "received":
		case "consumed":
			return true;
		case "retired":
		case "no-reuse":
			return false;
	}
}

/** A completed prefetch or a stylesheet replacement can end cache writes
 * while the mounted data remains valid. */
export function consumeCacheWrite(state: WriteState): WriteState {
	return state.kind === "received"
		? { kind: "consumed", patterns: state.patterns }
		: state;
}

export function receiveRecords(
	state: WriteState,
	patterns: ReadonlyArray<string>,
	prohibitsReuse: boolean,
) {
	if (state.kind !== "pending") {
		return {
			state: prohibitsReuse ? ({ kind: "no-reuse" } as const) : state,
			accept: true,
		};
	}
	let next: WriteState = prohibitsReuse
		? { kind: "no-reuse" }
		: { kind: "received", patterns };
	for (const pattern of patterns) {
		const action = state.excluded.get(pattern);
		if (action !== undefined && !prohibitsReuse) {
			next = { kind: "retired" };
		}
		if (action === "discard") {
			return { state: next, accept: false };
		}
	}
	return { state: next, accept: true };
}

function selectWrite(
	write: ActiveWrite,
	selection: PageSelection | undefined,
	speculative: boolean,
): WriteState {
	const { state, destination } = write;
	if (state.kind === "retired" || state.kind === "no-reuse") {
		return state;
	}
	if (
		selection === undefined ||
		selection.destinations.has(destination) ||
		("patterns" in state &&
			state.patterns.some((pattern) => selection.patterns.has(pattern)))
	) {
		return { kind: "retired" };
	}
	if (state.kind !== "pending" || selection.patterns.size === 0) {
		return state;
	}
	const excluded = new Map(state.excluded);
	for (const pattern of selection.patterns) {
		if (!excluded.has(pattern)) {
			excluded.set(pattern, speculative ? "discard" : "skip-cache");
		}
	}
	return { kind: "pending", excluded };
}

export type Store = "destinations" | "layers";
type Retention = {
	readonly freshUntilMillis: number;
	readonly timer: ClientTimerHandle;
	readonly release: () => void;
};

type RetainedDestination = Retention & { readonly prepared: PreparedPage };
type RetainedLayer = Retention & {
	readonly data: CachedLayerData;
	readonly retainUntilMillis: number;
};
export type RetainedEntry = RetainedDestination | RetainedLayer;

function retainedRead(entry: RetainedEntry) {
	return "prepared" in entry ? entry.prepared : entry.data;
}

export type ActivePrefetch = {
	readonly resources: PrefetchResources;
	readonly state: Extract<InflightPrefetchState, { kind: "inflight" }>;
};

export type RouteDecisions = {
	readonly writes: ReadonlyMap<symbol, ActiveWrite>;
	readonly mounted: symbol | undefined;
	readonly holds: ReadonlyMap<symbol, symbol>;
	readonly prefetches: ReadonlyMap<string, ActivePrefetch>;
	readonly destinations: ReadonlyMap<string, RetainedDestination>;
	readonly layers: ReadonlyMap<string, RetainedLayer>;
};
export const INITIAL_ROUTE_DECISIONS: RouteDecisions = {
	writes: new Map(),
	mounted: undefined,
	holds: new Map(),
	prefetches: new Map(),
	destinations: new Map(),
	layers: new Map(),
};
const CAPACITY = { destinations: 64, layers: 256 };

export type RouteRetirement = {
	readonly kind: "retire";
	readonly selection: PageSelection | undefined;
	readonly committing?: symbol | undefined;
	readonly beforeSequence?: number | undefined;
};

type WriteEvent =
	| {
			readonly kind: "begin";
			readonly write: RouteWrite;
			readonly handle: symbol;
	  }
	| { readonly kind: "hold"; readonly owner: symbol; readonly handle: symbol }
	| { readonly kind: "release"; readonly handle: symbol }
	| { readonly kind: "mount"; readonly owner: symbol }
	| { readonly kind: "consume"; readonly owner: symbol }
	| { readonly kind: "prohibit"; readonly owner: symbol };

/** A published read stays eligible for invalidation after its preparation
 * finishes. Discard the record once the last owner and the frame release it. */
export function transitionWrite(
	state: RouteDecisions,
	event: WriteEvent,
): RouteDecisions {
	const { writes, holds, mounted } = state;
	function withoutUnused(
		owner: symbol | undefined,
		retained: ReadonlyMap<symbol, symbol>,
		nextMounted: symbol | undefined,
	) {
		if (owner === undefined || owner === nextMounted) {
			return writes;
		}
		for (const held of retained.values()) {
			if (held === owner) {
				return writes;
			}
		}
		const remaining = new Map(writes);
		remaining.delete(owner);
		return remaining;
	}
	switch (event.kind) {
		case "release": {
			const owner = holds.get(event.handle);
			if (owner === undefined) {
				return state;
			}
			const remaining = new Map(holds);
			remaining.delete(event.handle);
			return {
				...state,
				holds: remaining,
				writes: withoutUnused(owner, remaining, mounted),
			};
		}
		case "begin": {
			const { owner, initial, readSequence, destination } = event.write;
			if (holds.has(event.handle) || writes.has(owner)) {
				return state;
			}
			return {
				...state,
				holds: new Map(holds).set(event.handle, owner),
				writes: new Map(writes).set(owner, {
					destination,
					readSequence,
					state: initial,
				}),
			};
		}
		case "hold":
			if (!writes.has(event.owner) || holds.has(event.handle)) {
				return state;
			}
			return {
				...state,
				holds: new Map(holds).set(event.handle, event.owner),
			};
		case "mount": {
			if (mounted === event.owner) {
				return state;
			}
			const nextMounted = writes.has(event.owner)
				? event.owner
				: undefined;
			return {
				...state,
				mounted: nextMounted,
				writes: withoutUnused(mounted, holds, nextMounted),
			};
		}
		case "consume":
		case "prohibit": {
			const current = writes.get(event.owner);
			if (current === undefined) {
				return state;
			}
			const next =
				event.kind === "consume"
					? consumeCacheWrite(current.state)
					: ({ kind: "no-reuse" } as const);
			return recordWrite(state, event.owner, next);
		}
	}
}

export function recordWrite(
	state: RouteDecisions,
	owner: symbol,
	next: WriteState,
): RouteDecisions {
	const current = state.writes.get(owner);
	if (current === undefined || next === current.state) {
		return state;
	}
	return {
		...state,
		writes: new Map(state.writes).set(owner, { ...current, state: next }),
	};
}

export type CacheEvent =
	| {
			readonly kind: "put";
			readonly writer: symbol;
			readonly key: string;
			readonly entry: RetainedEntry;
	  }
	| {
			readonly kind: "get";
			readonly nowMillis: number;
			readonly store: Store;
			readonly key: string;
	  }
	| {
			readonly kind: "remove";
			readonly store: Store;
			readonly key: string;
			readonly timer: ClientTimerHandle;
	  };

export type RouteEvent =
	| WriteEvent
	| RouteRetirement
	| {
			readonly kind: "prefetch";
			readonly resources: PrefetchResources;
			readonly action: PrefetchAction;
	  }
	| CacheEvent;

type Change = {
	readonly kind: "change";
	readonly match?: {
		readonly entry: RetainedEntry;
		readonly freshness: "fresh" | "stale";
	};
	readonly release: ReadonlyArray<RetainedEntry>;
};

export type RouteDecision =
	| { readonly kind: "write" }
	| Change
	| {
			readonly kind: "prefetch";
			readonly next:
				| ActivePrefetch["state"]
				| (Extract<InflightPrefetchState, { kind: "ended" }> & {
						readonly detached: ActivePrefetch;
				  })
				| undefined;
	  }
	| {
			readonly kind: "retire";
			readonly destinations: ReadonlyArray<RetainedDestination>;
			readonly layers: ReadonlyArray<RetainedLayer>;
			readonly prefetches: ReadonlyArray<ActivePrefetch>;
	  };

function selected(entry: RetainedEntry, selection: PageSelection): boolean {
	if ("prepared" in entry) {
		return (
			selection.destinations.has(entry.prepared.cacheWrite.destination) ||
			entry.prepared.records.some((record) =>
				selection.patterns.has(record.pattern),
			)
		);
	}
	return (
		selection.destinations.has(entry.data.destination) ||
		selection.patterns.has(entry.data.pattern)
	);
}

function select<Entry extends RetainedEntry>(
	entries: ReadonlyMap<string, Entry>,
	{ selection, beforeSequence }: RouteRetirement,
) {
	const keep = new Map<string, Entry>();
	const release: Array<Entry> = [];
	for (const [key, entry] of entries) {
		if (
			(beforeSequence === undefined ||
				retainedRead(entry).readSequence < beforeSequence) &&
			(selection === undefined || selected(entry, selection))
		) {
			release.push(entry);
		} else {
			keep.set(key, entry);
		}
	}
	return { keep, release };
}

type RouteContext = Pick<
	ClientDecisions,
	"routes" | "generation" | "lifecycle" | "freshness"
>;

function canRetainRead(
	client: RouteContext,
	owner: symbol,
	read: Pick<PreparedPage, "generation" | "readSequence">,
): boolean {
	const writer = client.routes.writes.get(owner);
	const demand = getFreshnessDemand(client.freshness);
	return (
		client.lifecycle === "ready" &&
		read.generation === client.generation &&
		writer?.state.kind === "received" &&
		writer.readSequence === read.readSequence &&
		(demand === null || read.readSequence > demand.afterSequence)
	);
}

/** Check the prepared outputs before allocating timers and retaining resources.
 * Either operation may reenter the client, so put must recheck the read. */
export function canRetainOutputs(
	client: RouteContext,
	prepared: PreparedPage,
	store: Store,
): boolean {
	return (
		canRetainRead(client, prepared.cacheWrite.owner, prepared) &&
		prepared.cacheWrite.firstPreparedAtMillis !== "unavailable" &&
		prepared.preparedAtMillis !== "unavailable" &&
		prepared.error === undefined &&
		(store === "layers" || prepared.coherence === undefined) &&
		!prepared.records.some((record) => record.requiresServerRead === true)
	);
}

export function decideRouteEvent(
	client: RouteContext,
	event: RouteEvent,
): { readonly state: RouteDecisions; readonly decision: RouteDecision } {
	const { routes: state } = client;
	if (
		event.kind === "begin" ||
		event.kind === "hold" ||
		event.kind === "release" ||
		event.kind === "mount" ||
		event.kind === "consume" ||
		event.kind === "prohibit"
	) {
		return {
			state: transitionWrite(state, event),
			decision: { kind: "write" },
		};
	}
	if (event.kind === "prefetch") {
		const { resources, action } = event;
		const { destination } = resources.work.cacheWrite;
		const active = state.prefetches.get(destination);
		if (action.kind === "open") {
			if (active !== undefined) {
				return {
					state,
					decision: { kind: "prefetch", next: undefined },
				};
			}
			const next = {
				kind: "inflight",
				phase: "starting",
				handles: new Set([action.handle]),
			} as const;
			const prefetches = new Map(state.prefetches).set(destination, {
				resources,
				state: next,
			});
			return {
				state: { ...state, prefetches },
				decision: { kind: "prefetch", next },
			};
		}
		if (active?.resources !== resources) {
			return { state, decision: { kind: "prefetch", next: undefined } };
		}
		const prefetches = new Map(state.prefetches);
		if (action.kind === "end") {
			prefetches.delete(destination);
			const ended = endInflightPrefetch(active.state, action.outcome);
			return {
				state: { ...state, prefetches },
				decision: {
					kind: "prefetch",
					next: { ...ended, detached: active },
				},
			};
		}
		const next = transitionInflightPrefetch(active.state, action);
		if (next === active.state || next.kind === "ended") {
			return { state, decision: { kind: "prefetch", next: undefined } };
		}
		prefetches.set(destination, { resources, state: next });
		return {
			state: { ...state, prefetches },
			decision: { kind: "prefetch", next },
		};
	}
	if (event.kind === "retire") {
		const prefetches = new Map(state.prefetches);
		const writes = new Map(state.writes);
		const detached: Array<ActivePrefetch> = [];
		for (const [owner, write] of state.writes) {
			if (owner === event.committing) {
				continue;
			}
			if (
				event.beforeSequence !== undefined &&
				write.readSequence >= event.beforeSequence
			) {
				continue;
			}
			const active = state.prefetches.get(write.destination);
			const speculative =
				active?.resources.work.cacheWrite.owner === owner;
			const next = selectWrite(write, event.selection, speculative);
			if (next !== write.state) {
				writes.set(owner, { ...write, state: next });
			}
		}
		// Opening a prefetch precedes registration of its write. Retire the
		// resources even if the preparation has not acquired that write yet.
		for (const [destination, active] of state.prefetches) {
			const { owner, readSequence } = active.resources.work.cacheWrite;
			if (
				owner !== event.committing &&
				(event.beforeSequence === undefined ||
					readSequence < event.beforeSequence) &&
				(event.selection === undefined ||
					event.selection.destinations.has(destination) ||
					writes.get(owner)?.state.kind === "retired")
			) {
				detached.push(active);
				prefetches.delete(destination);
			}
		}
		const destinations = select(state.destinations, event);
		const layers = select(state.layers, event);
		return {
			state: {
				...state,
				prefetches,
				writes,
				destinations: destinations.keep,
				layers: layers.keep,
			},
			decision: {
				kind: "retire",
				destinations: destinations.release,
				layers: layers.release,
				prefetches: detached,
			},
		};
	}
	const store =
		event.kind === "put"
			? "prepared" in event.entry
				? "destinations"
				: "layers"
			: event.store;
	const current = state[store];
	const previous = current.get(event.key);
	const unchanged = {
		state,
		decision: { kind: "change", release: [] },
	} as const;
	if (event.kind === "put") {
		const read = retainedRead(event.entry);
		if (
			!canRetainRead(client, event.writer, read) ||
			(previous !== undefined &&
				retainedRead(previous).readSequence >= read.readSequence)
		) {
			return {
				state,
				decision: { kind: "change", release: [event.entry] },
			};
		}
		// Publish the replacement before the caller releases detached resources.
		const entries = new Map<string, RetainedEntry>(current);
		const release: Array<RetainedEntry> = [];
		if (previous !== undefined) {
			entries.delete(event.key);
			release.push(previous);
		}
		entries.set(event.key, event.entry);
		if (entries.size > CAPACITY[store]) {
			const [key, oldest] = entries.entries().next().value!;
			entries.delete(key);
			release.push(oldest);
		}
		return {
			state: { ...state, [store]: entries },
			decision: { kind: "change", release },
		};
	}
	if (
		previous === undefined ||
		(event.kind === "remove" && previous.timer !== event.timer)
	) {
		return unchanged;
	}
	const entries = new Map<string, RetainedEntry>(current);
	entries.delete(event.key);
	if (event.kind === "get") {
		const retention = evaluateDualRetentionWindow({
			freshUntilMillis: previous.freshUntilMillis,
			retainUntilMillis:
				"data" in previous
					? previous.retainUntilMillis
					: previous.freshUntilMillis,
			nowMillis: event.nowMillis,
			generation: client.generation,
			readGeneration: retainedRead(previous).generation,
		});
		if (retention.kind !== "ended") {
			entries.set(event.key, previous);
			return {
				state: { ...state, [store]: entries },
				decision: {
					kind: "change",
					match: { entry: previous, freshness: retention.kind },
					release: [],
				},
			};
		}
	}
	return {
		state: { ...state, [store]: entries },
		decision: { kind: "change", release: [previous] },
	};
}

type PrefetchHolders = { readonly handles: ReadonlySet<PrefetchHandle> };
type PrefetchEnd = "taken-by-nav" | "superseded" | "failure";

export type InflightPrefetchState =
	| (PrefetchHolders & {
			readonly kind: "inflight";
			readonly phase: "starting";
	  })
	| (PrefetchHolders & {
			readonly kind: "inflight";
			readonly phase: "preparing";
			readonly preparation: Preparation;
	  })
	| (PrefetchHolders & {
			readonly kind: "inflight";
			readonly phase: "ready";
			readonly preparation: Preparation;
			readonly retention: "held" | "kept";
	  })
	| { readonly kind: "ended"; readonly outcome: PrefetchEnd };

type InflightEvent =
	| { readonly kind: "start"; readonly preparation: Preparation }
	| { readonly kind: "ready" }
	| { readonly kind: "acquire" | "release"; readonly handle: PrefetchHandle };

export type PrefetchAction =
	| InflightEvent
	| { readonly kind: "open"; readonly handle: PrefetchHandle }
	| { readonly kind: "end"; readonly outcome: PrefetchEnd };

export function transitionInflightPrefetch(
	state: InflightPrefetchState,
	event: InflightEvent,
): InflightPrefetchState {
	if (state.kind === "ended") {
		return state;
	}
	switch (event.kind) {
		case "acquire":
		case "release": {
			if (
				event.kind === "acquire" &&
				state.phase === "ready" &&
				event.handle.kind === "observer"
			) {
				return { ...state, retention: "kept" };
			}
			if (
				state.handles.has(event.handle) ===
				(event.kind === "acquire")
			) {
				return state;
			}
			const handles = new Set(state.handles);
			if (event.kind === "acquire") {
				handles.add(event.handle);
			} else {
				handles.delete(event.handle);
			}
			return { ...state, handles };
		}
		case "start":
			return state.phase === "starting"
				? {
						...state,
						phase: "preparing",
						preparation: event.preparation,
					}
				: state;
		case "ready": {
			if (state.phase !== "preparing") {
				return state;
			}
			// Publish readiness only after removing the completed observers.
			// An invalidation in a listener can no longer supersede their exits.
			const handles = new Set(
				[...state.handles].filter((handle) => handle.kind === "hold"),
			);
			return {
				...state,
				phase: "ready",
				handles,
				retention:
					handles.size === state.handles.size ? "held" : "kept",
			};
		}
	}
}

/** Navigation can adopt only a preparation that has started. */
export function endInflightPrefetch(
	state: InflightPrefetchState,
	outcome: PrefetchEnd,
): Extract<InflightPrefetchState, { kind: "ended" }> {
	if (state.kind === "ended") {
		return state;
	}
	return {
		kind: "ended",
		outcome:
			state.phase === "starting" && outcome === "taken-by-nav"
				? "superseded"
				: outcome,
	};
}

export function decideInflightRelease(
	state: InflightPrefetchState,
): "unchanged" | "keep" | "retire" {
	if (state.kind === "ended" || state.handles.size > 0) {
		return "unchanged";
	}
	return state.phase === "ready" && state.retention === "kept"
		? "keep"
		: "retire";
}
