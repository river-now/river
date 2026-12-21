import type * as Context from "effect/Context";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import * as Atom from "effect/reactivity/Atom";
import type * as AtomRegistry from "effect/reactivity/AtomRegistry";
import * as Result from "effect/Result";
import type { VormaClient } from "./coordinator.ts";
import { INITIAL_CORE_STATE } from "./core-state.ts";
import type { CommittedFrame, CoreState, CoreFrame } from "./core-state.ts";
import type { ClientUnavailableError } from "./errors.ts";
import { clientUnavailableError, InvalidTargetError } from "./errors.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type {
	AnyPatternMatch,
	NavTarget,
	PatternMatch,
	RawTarget,
	ViewPattern,
} from "./generated-types.ts";
import {
	computeLinkStateWithCurrentPage,
	NO_LINK_MATCH,
	parseLinkMatchFacts,
} from "./link-state.ts";
import type {
	LinkState,
	LinkStateRules,
	ParsedLinkMatchFacts,
} from "./link-state.ts";
import { resolveTargetHref } from "./targets.ts";
import type {
	BuildSkew,
	ClientState,
	NavState,
	PageState,
	RevalidationState,
	WorkState,
} from "./types.ts";

/*
All reactive state for a mounted Vorma client lives inside its own
`AtomRegistry` instance, keyed by module-level `Atom` definitions. No mutable
state is stored at module scope, so concurrent clients and parallel tests stay
strictly isolated.
*/

const writableCoreState = Atom.make<CoreState>(INITIAL_CORE_STATE).pipe(
	Atom.keepAlive,
);

export const coreStateAtom: Atom.Atom<CoreState> = writableCoreState;

/** Nested batches mark direct children stale but delay propagation through
 * intermediate atoms. Publish the small shared link input with the frame.
 * Individual selectors read one of these two snapshots directly. */
export function writeCoreState(
	registry: AtomRegistry.AtomRegistry,
	state: CoreState,
): void {
	Atom.batch(() => {
		registry.set(writableCoreState, state);
		if (registry.has(linkRawInputsAtom)) {
			registry.get(linkRawInputsAtom);
		}
	});
}

type RegistryMount = { readonly kind: "mounting" };
type ClientRegistration =
	| { readonly kind: "available" }
	| RegistryMount
	| {
			readonly kind: "mounted";
			readonly owner: RegistryMount;
			readonly services: Context.Context<never>;
	  }
	| { readonly kind: "disposing" };

const registrationAtom = Atom.make<ClientRegistration>({
	kind: "available",
}).pipe(Atom.keepAlive);

/** Services become available only after the client assembles the whole context. */
export const applicationContextsAtom = Atom.readable((get) => {
	const registration = get(registrationAtom);
	return registration.kind === "mounted"
		? Option.some(registration.services)
		: Option.none();
}).pipe(Atom.keepAlive);

/**
 * This Effect runtime provides the mounted client, its registry, and the
 * application's configured services. It fails with `ClientUnavailableError`
 * outside a mounted Vorma client.
 */
export const clientRuntime: Atom.AtomRuntime<
	VormaClient | AtomRegistry.AtomRegistry,
	ClientUnavailableError
> = Atom.runtime((get) => {
	return Option.match(get(applicationContextsAtom), {
		onNone: () => {
			return Layer.effectContext(Effect.fail(clientUnavailableError()));
		},
		onSome: (contexts) => Layer.succeedContext(contexts),
	}) as Layer.Layer<
		VormaClient | AtomRegistry.AtomRegistry,
		ClientUnavailableError
	>;
});

/** Reserve the registry before a host or application hook can start a second
 * client. An owned registry remains unavailable during disposal callbacks. */
export function reserveClientRegistry(
	registry: AtomRegistry.AtomRegistry,
	ownership: "owned" | "borrowed",
) {
	function setRegistration(registration: ClientRegistration) {
		// Invalidate every stage of a query before any stage rebuilds.
		// Keep cached runtime services in sync even when a subscriber
		// mounts a replacement client inside an outer batch.
		Atom.batch(() => {
			registry.set(registrationAtom, registration);
			if (registry.has(applicationContextsAtom)) {
				registry.get(applicationContextsAtom);
			}
			if (registry.has(clientRuntime.layer)) {
				registry.get(clientRuntime.layer);
			}
			if (registry.has(clientRuntime)) {
				registry.get(clientRuntime);
			}
		});
	}
	// Initialize both nodes before user code can observe service publication.
	registry.get(applicationContextsAtom);
	if (registry.get(registrationAtom).kind !== "available") {
		throw new Error("A Vorma client already owns this AtomRegistry.");
	}
	const mounting = { kind: "mounting" } as const;
	registry.set(registrationAtom, mounting);
	return {
		publish(services: Context.Context<never>) {
			if (registry.get(registrationAtom) !== mounting) {
				throw new Error(
					"The client no longer owns the registry mount.",
				);
			}
			setRegistration({
				kind: "mounted",
				owner: mounting,
				services,
			});
		},
		release() {
			const current = registry.get(registrationAtom);
			if (
				current !== mounting &&
				(current.kind !== "mounted" || current.owner !== mounting)
			) {
				return;
			}
			setRegistration(
				ownership === "owned"
					? { kind: "disposing" }
					: { kind: "available" },
			);
		},
	};
}

/** Authoritative internal global query-refresh epoch incremented by revalidation and full invalidation. */
export const writableRefreshEpochAtom: Atom.Writable<number> = Atom.make(
	0,
).pipe(Atom.keepAlive, Atom.setLazy(false));

/** Global query-refresh epoch incremented by revalidation and full invalidation. */
export const refreshEpochAtom: Atom.Atom<number> = Atom.readable((get) =>
	get(writableRefreshEpochAtom),
);

const pageByFrame = new WeakMap<CoreFrame, PageState<RuntimeApp>>();

function derivePage(frame: CoreFrame): PageState<RuntimeApp> {
	const cached = pageByFrame.get(frame);
	if (cached !== undefined) {
		return cached;
	}
	const page: PageState<RuntimeApp> = {
		href: frame.href,
		historyEntryKey: frame.entryKey,
		historyState: frame.historyState,
		matches: frame.entries.map((entry) => entry.match),
		error: frame.error?.error,
		commitReason: frame.commitReason,
	};
	pageByFrame.set(frame, page);
	return page;
}

/** Internal committed core frame atom; projected once by `ui-adapter-api.ts` for UI adapters. */
export const coreCommittedFrameAtom: Atom.Atom<CommittedFrame | undefined> =
	Atom.readable((get) => get(coreStateAtom).frame);

function equalsOptionRef<A>(
	left: Option.Option<A>,
	right: Option.Option<A>,
): boolean {
	return Option.isNone(left)
		? Option.isNone(right)
		: Option.isSome(right) && Object.is(left.value, right.value);
}

/** Derived public `PageState` atom; `Option.none()` before the first page commits. */
export const pageStateAtom: Atom.Atom<Option.Option<PageState<RuntimeApp>>> =
	Atom.withEquality(
		Atom.readable((get) => {
			const frame = get(coreStateAtom).frame;
			if (frame === undefined) {
				return Option.none();
			}
			return Option.some(derivePage(frame));
		}),
		equalsOptionRef,
	);

/** Derived navigation state atom (`pending` and `lastResult`). */
export const navStateAtom: Atom.Atom<NavState> = Atom.withEquality(
	Atom.readable((get) => {
		const core = get(coreStateAtom);
		return {
			pending: Option.fromNullishOr(core.nav),
			lastResult: Option.fromNullishOr(core.lastNavResult),
		};
	}),
	(left, right) => {
		return (
			equalsOptionRef(left.pending, right.pending) &&
			equalsOptionRef(left.lastResult, right.lastResult)
		);
	},
);

/** Derived revalidation state atom. */
export const revalidationStateAtom: Atom.Atom<RevalidationState> =
	Atom.readable((get) => get(coreStateAtom).revalidation);

/** Derived boolean atom indicating whether the work indicator is active. */
export const workIndicatorActiveAtom: Atom.Atom<boolean> = Atom.readable(
	(get) => get(coreStateAtom).workIndicatorActive,
);

/** Derived active-work state atom (prefetches, endpoint calls, and work indicator state). */
export const workStateAtom: Atom.Atom<WorkState> = Atom.withEquality(
	Atom.readable((get) => {
		const core = get(coreStateAtom);
		return {
			prefetches: core.prefetches,
			apiEndpointCalls: core.apiEndpointCalls,
			workIndicatorActive: core.workIndicatorActive,
		};
	}),
	(left, right) => {
		return (
			Object.is(left.prefetches, right.prefetches) &&
			Object.is(left.apiEndpointCalls, right.apiEndpointCalls) &&
			left.workIndicatorActive === right.workIndicatorActive
		);
	},
);

/** Derived build-skew atom; `Option.some(skew)` once build skew has been detected. */
export const buildSkewAtom: Atom.Atom<Option.Option<BuildSkew>> =
	Atom.withEquality(
		Atom.readable((get) =>
			Option.fromNullishOr(get(coreStateAtom).buildSkew),
		),
		equalsOptionRef,
	);

/** Synchronous reads and reactive subscriptions project the same installed frame. */
export function projectClientState(
	core: CoreState,
): Option.Option<ClientState<RuntimeApp>> {
	if (core.frame === undefined) {
		return Option.none();
	}
	const page = derivePage(core.frame);
	return Option.some<ClientState<RuntimeApp>>({
		page,
		nav: core.nav,
		lastNavResult: core.lastNavResult,
		revalidation: core.revalidation,
		hasDeferredMutationRefresh: core.hasDeferredMutationRefresh,
		prefetches: core.prefetches,
		apiEndpointCalls: core.apiEndpointCalls,
		workIndicator: { active: core.workIndicatorActive },
		buildSkew: core.buildSkew,
	});
}

/** Derived full `ClientState` snapshot atom; `Option.none()` before the first page commits. */
export const clientStateAtom: Atom.Atom<
	Option.Option<ClientState<RuntimeApp>>
> = Atom.withEquality(
	Atom.readable((get) => projectClientState(get(coreStateAtom))),
	(left, right) => {
		if (Option.isNone(left)) {
			return Option.isNone(right);
		}
		if (Option.isNone(right)) {
			return false;
		}
		const leftState = left.value;
		const rightState = right.value;
		return (
			Object.is(leftState.page, rightState.page) &&
			Object.is(leftState.nav, rightState.nav) &&
			Object.is(leftState.lastNavResult, rightState.lastNavResult) &&
			Object.is(leftState.revalidation, rightState.revalidation) &&
			leftState.hasDeferredMutationRefresh ===
				rightState.hasDeferredMutationRefresh &&
			Object.is(leftState.prefetches, rightState.prefetches) &&
			Object.is(
				leftState.apiEndpointCalls,
				rightState.apiEndpointCalls,
			) &&
			leftState.workIndicator.active ===
				rightState.workIndicator.active &&
			Object.is(leftState.buildSkew, rightState.buildSkew)
		);
	},
);

/** The matched entry for a route pattern in the committed frame. */
export const patternMatchAtomFamily: (
	pattern: string,
) => Atom.Atom<Option.Option<AnyPatternMatch<RuntimeApp>>> = Atom.family(
	(
		pattern: string,
	): Atom.Atom<Option.Option<AnyPatternMatch<RuntimeApp>>> => {
		return Atom.withEquality(
			Atom.readable((get): Option.Option<AnyPatternMatch<RuntimeApp>> => {
				const entry = get(coreStateAtom).frame?.entries.find(
					(entry) => entry.match.pattern === pattern,
				);
				return Option.fromNullishOr(entry?.match);
			}),
			equalsOptionRef,
		);
	},
);

/** Read-only atom for one pattern's committed match, with its exact generated types. */
export function getPatternMatchAtom<Pattern extends ViewPattern<RuntimeApp>>(
	pattern: Pattern,
): Atom.Atom<Option.Option<PatternMatch<RuntimeApp, Pattern>>> {
	return patternMatchAtomFamily(pattern) as Atom.Atom<
		Option.Option<PatternMatch<RuntimeApp, Pattern>>
	>;
}

/** Per-link snapshot consumed by React `<Link>` and Effect UI `Link` via `Atom.family`. */
export type LinkAtomSnapshot = {
	/** Active and pending match flags computed for the link target. */
	readonly state: LinkState;
	/** Whether the link matches the committed page pathname and query string for `aria-current="page"`. */
	readonly isCurrentPage: boolean;
};

const EMPTY_LINK_SNAPSHOT: LinkAtomSnapshot = {
	state: NO_LINK_MATCH,
	isCurrentPage: false,
};

type LinkRawInputs =
	| { readonly kind: "unbooted" }
	| {
			readonly kind: "ready";
			readonly committedHref: string;
			readonly committedPatterns: ReadonlyArray<string>;
			readonly pendingHref: string | undefined;
	  };

const LINK_RAW_UNBOOTED: LinkRawInputs = { kind: "unbooted" };

function equalsLinkRawInputs(
	left: LinkRawInputs,
	right: LinkRawInputs,
): boolean {
	if (left.kind !== right.kind) {
		return false;
	}
	if (left.kind !== "ready" || right.kind !== "ready") {
		return true;
	}
	return (
		left.committedHref === right.committedHref &&
		left.pendingHref === right.pendingHref &&
		left.committedPatterns.length === right.committedPatterns.length &&
		left.committedPatterns.every(
			(pattern, index) => pattern === right.committedPatterns[index],
		)
	);
}

/*
Isolates the exact URL and route-pattern inputs that links depend on so that
unrelated state updates (API endpoint calls, prefetches, work indicator
activity, revalidation, build skew, lastNavResult) never trigger URL parsing
or wake any link atom.
*/
const linkRawInputsAtom: Atom.Atom<LinkRawInputs> = Atom.withEquality(
	Atom.readable((get): LinkRawInputs => {
		const core = get(coreStateAtom);
		if (core.frame === undefined) {
			return LINK_RAW_UNBOOTED;
		}
		return {
			kind: "ready",
			committedHref: core.frame.href,
			committedPatterns: core.frame.entries.map(
				(entry) => entry.match.pattern,
			),
			pendingHref: core.nav?.href,
		};
	}),
	equalsLinkRawInputs,
);

const linkFacts = new WeakMap<
	LinkRawInputs,
	ParsedLinkMatchFacts | undefined
>();

function equalsLinkState(left: LinkState, right: LinkState): boolean {
	return (
		left.active.exact === right.active.exact &&
		left.active.ancestor === right.active.ancestor &&
		left.pending.exact === right.pending.exact &&
		left.pending.ancestor === right.pending.ancestor
	);
}

function equalsLinkAtomSnapshot(
	left: LinkAtomSnapshot,
	right: LinkAtomSnapshot,
): boolean {
	return (
		left.isCurrentPage === right.isCurrentPage &&
		equalsLinkState(left.state, right.state)
	);
}

/** Normalized structural key accepted by `linkSnapshotAtomFamily` and `linkStateAtomFamily`. */
export type LinkAtomKey = {
	/** Resolved link href, or `undefined` when the target is invalid. */
	readonly href: string | undefined;
	/** Authored target route pattern used for ancestor matching, or `undefined` for raw href targets. */
	readonly targetPattern: string | undefined;
	/** Whether matching is disabled for this link. */
	readonly skipMatching: boolean;
	/** Whether exact matching compares URL query strings. */
	readonly includeSearch: boolean;
	/** Whether exact matching compares URL hash fragments. */
	readonly includeHash: boolean;
};

/** Builds a normalized structural `LinkAtomKey` directly usable in `Atom.family` without JSON encoding. */
export function makeLinkAtomKey(input: {
	readonly href: string | undefined;
	readonly targetPattern: string | undefined;
	readonly rules: LinkStateRules | undefined;
}): LinkAtomKey {
	return {
		href: input.href,
		targetPattern: input.targetPattern,
		skipMatching: input.rules?.skipMatching === true,
		includeSearch: input.rules?.includeSearch === true,
		includeHash: input.rules?.includeHash === true,
	};
}

/** All links share one parse per distinct set of navigation inputs. */
export function readLinkSnapshot(
	get: Atom.AtomContext,
	key: LinkAtomKey,
): LinkAtomSnapshot {
	const raw = get(linkRawInputsAtom);
	if (raw.kind === "unbooted" || key.href === undefined) {
		return EMPTY_LINK_SNAPSHOT;
	}
	if (!linkFacts.has(raw)) {
		linkFacts.set(raw, parseLinkMatchFacts(raw));
	}
	return computeLinkStateWithCurrentPage({
		href: key.href,
		targetPattern: key.targetPattern,
		facts: linkFacts.get(raw),
		rules: key,
	});
}

/** Unrelated links do not notify or re-render on navigation. */
export const linkSnapshotAtomFamily = Atom.family((key: LinkAtomKey) => {
	return Atom.readable((get) => readLinkSnapshot(get, key)).pipe(
		Atom.withEquality(equalsLinkAtomSnapshot),
	);
});

/** Per-link public `LinkState` family keyed structurally by `LinkAtomKey`. */
export const linkStateAtomFamily = Atom.family((key: LinkAtomKey) => {
	return Atom.readable((get) => readLinkSnapshot(get, key).state).pipe(
		Atom.withEquality(equalsLinkState),
	);
});

/**
 * Returns a read-only `Atom<LinkState>` for a navigation target, or an
 * `InvalidTargetError` if the target cannot be encoded.
 */
export function getLinkStateAtom(
	target: NavTarget<RuntimeApp>,
	rules?: LinkStateRules,
): Result.Result<Atom.Atom<LinkState>, InvalidTargetError> {
	const runtimeTarget = target as RawTarget;
	const resolved = resolveTargetHref(runtimeTarget);
	if (Result.isFailure(resolved)) {
		return Result.fail(new InvalidTargetError({ msg: resolved.failure }));
	}
	const key = makeLinkAtomKey({
		href: resolved.success,
		targetPattern: runtimeTarget.pattern,
		rules,
	});
	return Result.succeed(linkStateAtomFamily(key));
}
