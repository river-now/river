import type * as Context from "effect/Context";
import * as Option from "effect/Option";
import * as Atom from "effect/reactivity/Atom";
import * as Result from "effect/Result";
import type {
	AnyPatternMatch,
	NavTarget,
	PatternMatch,
	RawTarget,
	ViewPattern,
} from "../protocol/generated-types.ts";
import { INITIAL_CORE_STATE } from "./core-state.ts";
import type { CommittedFrame, CoreState, Frame } from "./core-state.ts";
import { InvalidTargetError } from "./errors.ts";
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

/** Authoritative internal state atom populated per client `AtomRegistry`. */
export const coreStateAtom: Atom.Writable<CoreState> = Atom.make<CoreState>(
	INITIAL_CORE_STATE,
).pipe(Atom.keepAlive);

/** Assembled Effect services for a mounted client (`VormaClient | AtomRegistry | Services`). */
export const applicationContextsAtom: Atom.Writable<
	Option.Option<Context.Context<never>>
> = Atom.make<Option.Option<Context.Context<never>>>(Option.none()).pipe(
	Atom.keepAlive,
);

/** Authoritative internal global query-refresh epoch incremented by revalidation and full invalidation. */
export const writableRefreshEpochAtom: Atom.Writable<number> = Atom.make(
	0,
).pipe(Atom.keepAlive, Atom.setLazy(false));

/** Global query-refresh epoch incremented by revalidation and full invalidation. */
export const refreshEpochAtom: Atom.Atom<number> = Atom.readable((get) =>
	get(writableRefreshEpochAtom),
);

const pageByFrame = new WeakMap<Frame, PageState>();

function derivePage(frame: Frame): PageState {
	const cached = pageByFrame.get(frame);
	if (cached !== undefined) {
		return cached;
	}
	const page: PageState = {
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

/** Internal committed core frame atom; projected once by `adapter-api.ts` for renderer adapters. */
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
export const pageStateAtom: Atom.Atom<Option.Option<PageState>> =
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

/** Derived boolean atom indicating whether the debounced work indicator is visible. */
export const workIndicatorActiveAtom: Atom.Atom<boolean> = Atom.readable(
	(get) => get(coreStateAtom).workIndicatorVisible,
);

/** Derived active-work state atom (prefetches, endpoint calls, and work indicator visibility). */
export const workStateAtom: Atom.Atom<WorkState> = Atom.withEquality(
	Atom.readable((get) => {
		const core = get(coreStateAtom);
		return {
			prefetches: core.prefetches,
			apiEndpointCalls: core.apiEndpointCalls,
			workIndicatorVisible: core.workIndicatorVisible,
		};
	}),
	(left, right) => {
		return (
			Object.is(left.prefetches, right.prefetches) &&
			Object.is(left.apiEndpointCalls, right.apiEndpointCalls) &&
			left.workIndicatorVisible === right.workIndicatorVisible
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

/** Derived full `ClientState` snapshot atom; `Option.none()` before the first page commits. */
export const clientStateAtom: Atom.Atom<Option.Option<ClientState>> =
	Atom.withEquality(
		Atom.readable((get) => {
			const core = get(coreStateAtom);
			if (core.frame === undefined) {
				return Option.none();
			}
			const page = derivePage(core.frame);
			return Option.some<ClientState>({
				page,
				nav: core.nav,
				lastNavResult: core.lastNavResult,
				revalidation: core.revalidation,
				prefetches: core.prefetches,
				apiEndpointCalls: core.apiEndpointCalls,
				workIndicator: { visible: core.workIndicatorVisible },
				buildSkew: core.buildSkew,
			});
		}),
		(left, right) => {
			if (Option.isNone(left)) {
				return Option.isNone(right);
			}
			if (Option.isNone(right)) {
				return false;
			}
			const l = left.value;
			const r = right.value;
			return (
				Object.is(l.page, r.page) &&
				Object.is(l.nav, r.nav) &&
				Object.is(l.lastNavResult, r.lastNavResult) &&
				Object.is(l.revalidation, r.revalidation) &&
				Object.is(l.prefetches, r.prefetches) &&
				Object.is(l.apiEndpointCalls, r.apiEndpointCalls) &&
				l.workIndicator.visible === r.workIndicator.visible &&
				Object.is(l.buildSkew, r.buildSkew)
			);
		},
	);

/** Internal family yielding the matched entry for a route pattern from `pageStateAtom`. */
export const patternMatchAtomFamily: (
	pattern: string,
) => Atom.Atom<Option.Option<AnyPatternMatch>> = Atom.family(
	(pattern: string): Atom.Atom<Option.Option<AnyPatternMatch>> => {
		return Atom.withEquality(
			Atom.readable((get): Option.Option<AnyPatternMatch> => {
				const page = get(pageStateAtom);
				if (Option.isNone(page)) {
					return Option.none();
				}
				const found = page.value.matches.find(
					(match) => match.pattern === pattern,
				);
				return Option.fromNullishOr(found);
			}),
			equalsOptionRef,
		);
	},
);

/** Read-only atom for one pattern's committed match, with its exact generated types. */
export function getPatternMatchAtom<Pattern extends ViewPattern>(
	pattern: Pattern,
): Atom.Atom<Option.Option<PatternMatch<Pattern>>> {
	return patternMatchAtomFamily(pattern) as Atom.Atom<
		Option.Option<PatternMatch<Pattern>>
	>;
}

/** Per-link snapshot consumed by React `<Link>` and Effect UI `Link` via `Atom.family`. */
export type LinkAtomSnapshot = {
	/** Active and pending match flags computed for the link target. */
	readonly state: LinkState;
	/** Whether the link matches the committed page pathname and query string for `aria-current="page"`. */
	readonly isCurrentPage: boolean;
	/** Whether the client is in the `boot-failed` state, where links degrade to plain anchors. */
	readonly bootFailed: boolean;
};

const EMPTY_LINK_SNAPSHOT: LinkAtomSnapshot = {
	state: NO_LINK_MATCH,
	isCurrentPage: false,
	bootFailed: false,
};

const BOOT_FAILED_LINK_SNAPSHOT: LinkAtomSnapshot = {
	state: NO_LINK_MATCH,
	isCurrentPage: false,
	bootFailed: true,
};

type LinkRawInputs =
	| { readonly kind: "unbooted" }
	| { readonly kind: "boot-failed" }
	| {
			readonly kind: "ready";
			readonly committedHref: string;
			readonly committedPatterns: ReadonlyArray<string>;
			readonly pendingHref: string | undefined;
	  };

const LINK_RAW_UNBOOTED: LinkRawInputs = { kind: "unbooted" };
const LINK_RAW_BOOT_FAILED: LinkRawInputs = { kind: "boot-failed" };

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
visibility, revalidation, build skew, lastNavResult) never trigger URL parsing
or wake any link atom.
*/
const linkRawInputsAtom: Atom.Atom<LinkRawInputs> = Atom.withEquality(
	Atom.readable((get): LinkRawInputs => {
		const core = get(coreStateAtom);
		if (core.frame === undefined) {
			return LINK_RAW_UNBOOTED;
		}
		if (core.frame.error?.error.kind === "boot-failure") {
			return LINK_RAW_BOOT_FAILED;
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

type LinkMatchBase =
	| { readonly kind: "unbooted" }
	| { readonly kind: "boot-failed" }
	| {
			readonly kind: "ready";
			readonly facts: ParsedLinkMatchFacts | undefined;
	  };

/** Pre-parsed navigation facts shared across all link atoms for a single navigation state. */
const linkMatchBaseAtom: Atom.Atom<LinkMatchBase> = Atom.readable(
	(get): LinkMatchBase => {
		const raw = get(linkRawInputsAtom);
		if (raw.kind !== "ready") {
			return raw;
		}
		return {
			kind: "ready",
			facts: parseLinkMatchFacts(raw),
		};
	},
);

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
		left.bootFailed === right.bootFailed &&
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

/**
 * Per-link reactive snapshot family keyed structurally by `LinkAtomKey`.
 * Because equality compares only the link's own booleans, unrelated links do
 * not notify or re-render on navigation.
 */
export const linkSnapshotAtomFamily = Atom.family((key: LinkAtomKey) => {
	const rules: LinkStateRules = {
		skipMatching: key.skipMatching,
		includeSearch: key.includeSearch,
		includeHash: key.includeHash,
	};
	return Atom.readable((get): LinkAtomSnapshot => {
		const base = get(linkMatchBaseAtom);
		if (base.kind === "unbooted") {
			return EMPTY_LINK_SNAPSHOT;
		}
		if (base.kind === "boot-failed") {
			return BOOT_FAILED_LINK_SNAPSHOT;
		}
		if (key.href === undefined) {
			return EMPTY_LINK_SNAPSHOT;
		}
		const computed = computeLinkStateWithCurrentPage({
			href: key.href,
			targetPattern: key.targetPattern,
			facts: base.facts,
			rules,
		});
		return {
			state: computed.state,
			isCurrentPage: computed.isCurrentPage,
			bootFailed: false,
		};
	}).pipe(Atom.withEquality(equalsLinkAtomSnapshot));
});

/** Per-link public `LinkState` family keyed structurally by `LinkAtomKey`. */
export const linkStateAtomFamily = Atom.family((key: LinkAtomKey) => {
	const snapshotAtom = linkSnapshotAtomFamily(key);
	return Atom.readable((get) => get(snapshotAtom).state).pipe(
		Atom.withEquality(equalsLinkState),
	);
});

/**
 * Returns a read-only `Atom<LinkState>` for a navigation target, or an
 * `InvalidTargetError` if the target cannot be encoded.
 */
export function getLinkStateAtom(
	target: NavTarget,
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
