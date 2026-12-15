import * as Effect from "effect/Effect";
import * as Option from "effect/Option";
import * as Atom from "effect/reactivity/Atom";
import * as Result from "effect/Result";
import * as UiAtom from "effect/ui/UiAtom";
import {
	linkStateAtomFamily,
	patternMatchAtomFamily,
} from "../engine/atoms.ts";
import type { AppContract, RuntimeApp } from "../engine/generated-types.ts";
import type { RawTarget } from "../engine/generated-types.ts";
import {
	buildSkewAtom,
	clientStateAtom,
	InvalidTargetError,
	navStateAtom,
	pageStateAtom,
	revalidationStateAtom,
	toHref,
	workIndicatorActiveAtom,
	workStateAtom,
} from "../engine/public-client.ts";
import type {
	AnyPatternMatch,
	LinkState,
	LinkStateRules,
	NavTarget,
} from "../engine/public-client.ts";
import {
	activeThemeAtom,
	themeAtom,
	ThemeUnavailableError,
} from "../engine/theme.ts";
import type { ThemePreference } from "../engine/theme.ts";
import { committedFrameAtom, makeLinkAtomKey } from "../ui-adapter/index.ts";
import type {
	UiAdapterFrame,
	LinkAtomKey,
	RouteEntry,
	VormaUiAdapterHost,
} from "../ui-adapter/index.ts";
import {
	EFFECT_UI_CONTRACT,
	THEME_STATE_NAME,
	SET_THEME_PREFERENCE_NAME,
} from "./contract.ts";
import type { DefaultLinkProps, EffectUiRuntimeComponent } from "./schemas.ts";

/** Internal UI adapter configuration shared by the Effect UI mount tree via its scoped `AtomRegistry`. */
export type EffectUiAdapterCtx = {
	readonly host: VormaUiAdapterHost;
	readonly defaultErrorComponent: EffectUiRuntimeComponent;
	readonly defaultLinkProps: DefaultLinkProps | undefined;
};

/** Per-registry atom holding the active Effect UI adapter context. */
export const effectUiAdapterCtxAtom: Atom.Writable<
	Option.Option<EffectUiAdapterCtx>
> = Atom.make<Option.Option<EffectUiAdapterCtx>>(Option.none()).pipe(
	Atom.keepAlive,
);

/** Internal `UiAtom.share` exposing `effectUiAdapterCtxAtom` to `Link`. */
export const VormaUiAdapterCtxShared = UiAtom.share(effectUiAdapterCtxAtom, {
	name: EFFECT_UI_CONTRACT.sharedKeyNames.uiAdapterCtx,
});

/** Internal `UiAtom.share` exposing the committed frame revision to `VormaFrameOutlet`. */
const committedFrameRevisionAtom = Atom.readable(
	(get) => get(committedFrameAtom)?.revision,
);

export const VormaCommittedFrameRevision = UiAtom.share(
	committedFrameRevisionAtom,
	{
		name: EFFECT_UI_CONTRACT.sharedKeyNames.committedFrameRevision,
	},
);

/** Per-position slice read by `VormaPositionOutlet` so unchanged ancestor layouts do not re-render on child navigations. */
export type PositionSlotSnapshot = {
	/*
	Placed first so Effect UI's `sharedEqual` short-circuits on a changed slot
	without structurally hashing `entry` (which holds view component metadata).
	When `trackRevision` is false (healthy positions), `equalsPositionSlot`
	ignores `revision` so unchanged ancestor slots retain their previous
	snapshot reference and short-circuit on `===`. When `trackRevision` is true
	(a position recovering from a render failure), `revision` is compared so
	any subsequent committed frame wakes the outlet to retry rendering.
	*/
	readonly revision: number;
	readonly entry: RouteEntry | undefined;
	readonly failedFrame: UiAdapterFrame | undefined;
};

const EMPTY_POSITION_SLOT: PositionSlotSnapshot = {
	revision: -1,
	entry: undefined,
	failedFrame: undefined,
};

function equalsPositionSlot(
	left: PositionSlotSnapshot,
	right: PositionSlotSnapshot,
	trackRevision: boolean,
): boolean {
	return (
		(!trackRevision || left.revision === right.revision) &&
		Object.is(left.entry, right.entry) &&
		Object.is(left.failedFrame, right.failedFrame)
	);
}

/** Structural selection key for `VormaPositionSlot`. */
export type PositionSlotKey = {
	readonly positionIndex: number;
	readonly trackRevision: boolean;
};

const positionSlotAtomFamily = Atom.family((key: PositionSlotKey) => {
	const { positionIndex, trackRevision } = key;
	return Atom.withEquality(
		Atom.readable((get): PositionSlotSnapshot => {
			const frame = get(committedFrameAtom);
			if (frame === undefined) {
				return EMPTY_POSITION_SLOT;
			}
			return {
				revision: frame.revision,
				entry: frame.entries[positionIndex],
				failedFrame:
					frame.error?.positionIndex === positionIndex
						? frame
						: undefined,
			};
		}),
		(left, right) => equalsPositionSlot(left, right, trackRevision),
	);
});

/** Internal `UiAtom.family` exposing per-position route slots to `VormaPositionOutlet`. */
export const VormaPositionSlot = UiAtom.family(positionSlotAtomFamily, {
	name: EFFECT_UI_CONTRACT.sharedKeyNames.positionSlot,
});

/** Reactive `ClientState` (`Option<ClientState>`) shared via `AtomRegistry`. */
export const VormaClientState = UiAtom.share(clientStateAtom, {
	name: EFFECT_UI_CONTRACT.sharedKeyNames.clientState,
});

/** Reactive `PageState` (`Option<PageState>`) shared via `AtomRegistry`. */
export const VormaPageState = UiAtom.share(pageStateAtom, {
	name: EFFECT_UI_CONTRACT.sharedKeyNames.pageState,
});

/** Reactive `NavState` shared via `AtomRegistry`. */
export const VormaNavState = UiAtom.share(navStateAtom, {
	name: EFFECT_UI_CONTRACT.sharedKeyNames.navState,
});

/** Reactive `RevalidationState` shared via `AtomRegistry`. */
export const VormaRevalidationState = UiAtom.share(revalidationStateAtom, {
	name: EFFECT_UI_CONTRACT.sharedKeyNames.revalidationState,
});

/** Reactive `WorkState` shared via `AtomRegistry`. */
export const VormaWorkState = UiAtom.share(workStateAtom, {
	name: EFFECT_UI_CONTRACT.sharedKeyNames.workState,
});

/** Reactive boolean indicating whether the work indicator is active. */
export const VormaWorkIndicatorActive = UiAtom.share(workIndicatorActiveAtom, {
	name: EFFECT_UI_CONTRACT.sharedKeyNames.workIndicatorActive,
});

/** Reactive `Option<BuildSkew>` shared via `AtomRegistry`. */
export const VormaBuildSkew = UiAtom.share(buildSkewAtom, {
	name: EFFECT_UI_CONTRACT.sharedKeyNames.buildSkew,
});

/** Reactive per-pattern committed route match family (`select: () => "/pattern"`). */
export const VormaPatternMatch: UiAtom.Family<
	typeof EFFECT_UI_CONTRACT.sharedKeyNames.patternMatch,
	string,
	Option.Option<AnyPatternMatch<RuntimeApp>>
> = UiAtom.family(patternMatchAtomFamily, {
	name: EFFECT_UI_CONTRACT.sharedKeyNames.patternMatch,
});

/** Target and optional matching rules selected by a component reading `VormaLinkState`. */
export type LinkStateSelection<App extends AppContract> = NavTarget<App> & {
	/** Matching rules controlling exact, search, and hash matching for this link. */
	readonly linkStateRules?: LinkStateRules;
};

function equalsLinkStateResult(
	left: Result.Result<LinkState, InvalidTargetError>,
	right: Result.Result<LinkState, InvalidTargetError>,
): boolean {
	if (Result.isSuccess(left)) {
		return (
			Result.isSuccess(right) &&
			left.success.active.exact === right.success.active.exact &&
			left.success.active.ancestor === right.success.active.ancestor &&
			left.success.pending.exact === right.success.pending.exact &&
			left.success.pending.ancestor === right.success.pending.ancestor
		);
	}
	return Result.isFailure(right) && left.failure.msg === right.failure.msg;
}

const invalidLinkStateAtomFamily = Atom.family((msg: string) => {
	const failure: Result.Result<LinkState, InvalidTargetError> = Result.fail(
		new InvalidTargetError({ msg }),
	);
	return Atom.readable(() => failure);
});

const validLinkStateResultAtomFamily = Atom.family((key: LinkAtomKey) => {
	const stateAtom = linkStateAtomFamily(key);
	return Atom.readable(
		(get): Result.Result<LinkState, InvalidTargetError> => {
			return Result.succeed(get(stateAtom));
		},
	).pipe(Atom.withEquality(equalsLinkStateResult));
});

/**
 * Reactive per-link `Result<LinkState, InvalidTargetError>` family keyed by a
 * typed `LinkStateSelection` (for example `select: () => ({ href: "/about" })`
 * or `select: (_model, props) => ({ pattern: "/items/:id", params: { id: props.id } })`).
 */
export const VormaLinkState: UiAtom.Family<
	typeof EFFECT_UI_CONTRACT.sharedKeyNames.linkState,
	LinkStateSelection<RuntimeApp>,
	Result.Result<LinkState, InvalidTargetError>
> = UiAtom.family(
	(selection: LinkStateSelection<RuntimeApp>) => {
		const raw = selection as RawTarget & {
			readonly linkStateRules?: LinkStateRules;
		};
		const resolved = toHref(selection as NavTarget<RuntimeApp>);
		if (Result.isFailure(resolved)) {
			return invalidLinkStateAtomFamily(resolved.failure.msg);
		}
		return validLinkStateResultAtomFamily(
			makeLinkAtomKey({
				href: resolved.success,
				targetPattern: raw.pattern,
				rules: raw.linkStateRules,
			}),
		);
	},
	{
		name: EFFECT_UI_CONTRACT.sharedKeyNames.linkState,
	},
);

/** The active theme or `undefined` if the theme is disabled or failed to initialize. */
export const VormaTheme = /* @__PURE__ */ UiAtom.share(themeAtom, {
	name: THEME_STATE_NAME,
});

/** Updates the theme. Read the mutation result to observe a storage failure. */
export const VormaSetThemePreference = /* @__PURE__ */ UiAtom.share(
	/* @__PURE__ */ Atom.fn((preference: ThemePreference, get) => {
		const theme = get(activeThemeAtom);
		return theme === undefined
			? Effect.fail(new ThemeUnavailableError())
			: theme.setPreference(preference);
	}),
	{ name: SET_THEME_PREFERENCE_NAME },
);
