import * as Effect from "effect/Effect";
import * as Option from "effect/Option";
import * as Atom from "effect/reactivity/Atom";
import * as AtomRegistry from "effect/reactivity/AtomRegistry";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import * as Component from "effect/ui/Component";
import * as Html from "effect/ui/html/Html";
import * as Mount from "effect/ui/Mount";
import * as UiAtom from "effect/ui/UiAtom";
import {
	attachAnchorInteraction,
	computeLinkStateAttrsFromSnapshot,
	createLinkInteraction,
	pickDefinedNavOptions,
	withLinkDefaults,
} from "../browser/link.ts";
import type { LinkBehavior, LinkBehaviorProps } from "../browser/link.ts";
import { readLinkSnapshot } from "../engine/atoms.ts";
import type { RuntimeApp } from "../engine/generated-types.ts";
import { toHref } from "../engine/public-client.ts";
import type { LinkState, LinkStateRules } from "../engine/public-client.ts";
import { DOCUMENT_PROTOCOL } from "../protocol/contract.ts";
import { makeLinkAtomKey } from "../ui-adapter/index.ts";
import type { LinkAtomSnapshot } from "../ui-adapter/index.ts";
import { EFFECT_UI_CONTRACT } from "./contract.ts";
import { CssomDeclarations, ownCssom, paintCssom } from "./cssom.ts";
import { NavigationTarget, navOptionsFields } from "./schemas.ts";
import type { LinkDefaultHtmlProps, LinkProps } from "./schemas.ts";
import { effectUiAdapterCtxAtom, VormaUiAdapterCtxShared } from "./services.ts";
import type { EffectUiAdapterCtx } from "./services.ts";

type RuntimeLinkProps = LinkProps<RuntimeApp>;

type EffectUiLinkAtomKey = {
	readonly href: string | undefined;
	readonly invalidMsg: string | undefined;
	readonly targetPattern: string | undefined;
	readonly hasPropRules: boolean;
	readonly skipMatching: boolean;
	readonly includeSearch: boolean;
	readonly includeHash: boolean;
};

type ResolvedEffectUiLink = {
	readonly href: string | undefined;
	readonly invalidMsg: string | undefined;
	readonly snapshot: LinkAtomSnapshot;
};

function makeEffectUiLinkKey(props: RuntimeLinkProps): EffectUiLinkAtomKey {
	const resolved = toHref(props.to);
	const href = Result.isSuccess(resolved) ? resolved.success : undefined;
	const invalidMsg = Result.isFailure(resolved)
		? resolved.failure.msg
		: undefined;
	const rules = props.linkStateRules;
	return {
		href,
		invalidMsg,
		targetPattern: props.to.pattern,
		hasPropRules: rules !== undefined,
		skipMatching: rules?.skipMatching === true,
		includeSearch: rules?.includeSearch === true,
		includeHash: rules?.includeHash === true,
	};
}

function equalsResolvedEffectUiLink(
	left: ResolvedEffectUiLink,
	right: ResolvedEffectUiLink,
): boolean {
	return (
		left.href === right.href &&
		left.invalidMsg === right.invalidMsg &&
		left.snapshot.isCurrentPage === right.snapshot.isCurrentPage &&
		left.snapshot.state.active.exact ===
			right.snapshot.state.active.exact &&
		left.snapshot.state.active.ancestor ===
			right.snapshot.state.active.ancestor &&
		left.snapshot.state.pending.exact ===
			right.snapshot.state.pending.exact &&
		left.snapshot.state.pending.ancestor ===
			right.snapshot.state.pending.ancestor
	);
}

const effectUiLinkAtomFamily = Atom.family((key: EffectUiLinkAtomKey) => {
	const propRules: LinkStateRules | undefined = key.hasPropRules
		? {
				skipMatching: key.skipMatching,
				includeSearch: key.includeSearch,
				includeHash: key.includeHash,
			}
		: undefined;
	return Atom.readable((get): ResolvedEffectUiLink => {
		const rules =
			propRules ??
			Option.getOrUndefined(get(effectUiAdapterCtxAtom))?.defaultLinkProps
				?.linkStateRules;
		const snapshot = readLinkSnapshot(
			get,
			makeLinkAtomKey({
				href: key.href,
				targetPattern: key.targetPattern,
				rules,
			}),
		);
		return {
			href: key.href,
			invalidMsg: key.invalidMsg,
			snapshot,
		};
	}).pipe(Atom.withEquality(equalsResolvedEffectUiLink));
});

/** Internal link data read by the Effect UI renderer. */
export const VormaLinkResolved = UiAtom.family(effectUiLinkAtomFamily, {
	name: EFFECT_UI_CONTRACT.sharedKeyNames.linkSnapshot,
});

type LinkMountArgs = {
	readonly href: string | undefined;
	readonly invalidMsg: string | undefined;
	readonly prefetch: LinkBehaviorProps["prefetch"];
	readonly prefetchDelayMillis: number | undefined;
	readonly navigateOnPointerDown: boolean | undefined;
	readonly replace: boolean | undefined;
	readonly scrollToTop: boolean | undefined;
	readonly scrollToHash: boolean | undefined;
	readonly skipWorkIndicator: boolean | undefined;
	readonly forceServerPreparation: boolean | undefined;
	readonly historyState: unknown;
};

function toLinkBehavior(args: LinkMountArgs): LinkBehavior {
	return {
		href: args.href,
		prefetch: args.prefetch,
		prefetchDelayMillis: args.prefetchDelayMillis,
		navigateOnPointerDown: args.navigateOnPointerDown,
		navOptions: pickDefinedNavOptions(args),
	};
}

const VormaLinkMount = Mount.make(
	EFFECT_UI_CONTRACT.mountNames.linkInteraction,
	{
		args: {
			defaultStyle: Schema.UndefinedOr(CssomDeclarations),
			style: Schema.UndefinedOr(CssomDeclarations),
			href: Schema.UndefinedOr(Schema.String),
			invalidMsg: Schema.UndefinedOr(Schema.String),
			prefetch: Schema.UndefinedOr(Schema.Literals(["intent", "none"])),
			prefetchDelayMillis: Schema.UndefinedOr(Schema.Number),
			navigateOnPointerDown: Schema.UndefinedOr(Schema.Boolean),
			replace: Schema.UndefinedOr(Schema.Boolean),
			scrollToTop: Schema.UndefinedOr(Schema.Boolean),
			scrollToHash: Schema.UndefinedOr(Schema.Boolean),
			skipWorkIndicator: Schema.UndefinedOr(Schema.Boolean),
			forceServerPreparation: Schema.UndefinedOr(Schema.Boolean),
			historyState: Schema.Unknown,
		},
		paint: (node: HTMLAnchorElement, args) => {
			paintCssom(node, args);
		},
	},
	(node: HTMLAnchorElement, initial, changes) => {
		return Effect.gen(function* () {
			const registry = yield* AtomRegistry.AtomRegistry;
			const uiAdapterCtx = Option.getOrUndefined(
				registry.get(effectUiAdapterCtxAtom),
			);
			if (uiAdapterCtx === undefined) {
				return Component.noop;
			}
			const host = uiAdapterCtx.host;
			const updateStyle = yield* ownCssom(node);
			let latest: LinkBehavior = toLinkBehavior(initial);
			let lastReportedInvalidMsg: string | undefined;

			function syncConfig(args: LinkMountArgs): void {
				const next = toLinkBehavior(args);
				if (
					next.href !== latest.href ||
					next.prefetch !== latest.prefetch
				) {
					interaction.reset();
				}
				latest = next;
				if (
					args.invalidMsg !== undefined &&
					args.invalidMsg !== lastReportedInvalidMsg
				) {
					lastReportedInvalidMsg = args.invalidMsg;
					host.reportLinkFailure(new Error(args.invalidMsg));
				} else if (args.invalidMsg === undefined) {
					lastReportedInvalidMsg = undefined;
				}
			}

			const interaction = createLinkInteraction({
				host,
				readBehaviorFn: () => latest,
			});

			yield* attachAnchorInteraction(node, interaction);

			yield* Stream.runForEach(changes, (args) => {
				return Effect.sync(() => {
					updateStyle(args);
					syncConfig(args);
				});
			});
			return Component.noop;
		});
	},
);

function formatAttrValue(
	value: string | boolean | number | undefined,
): string | undefined {
	if (value === undefined || value === false) {
		return undefined;
	}
	if (value === true) {
		return "";
	}
	return String(value);
}

function applyDefaultHtmlProps(
	anchor: Component.PartBuilder<
		Html.H<never>[typeof DOCUMENT_PROTOCOL.elements.a]
	>,
	defaults: LinkDefaultHtmlProps | undefined,
) {
	let current = anchor;
	if (defaults?.class !== undefined) {
		const tokens = defaults.class;
		current =
			typeof tokens === "object" && tokens !== null
				? current.class(...tokens)
				: current.class(tokens);
	}
	if (defaults?.attrs !== undefined) {
		for (const [name, value] of Object.entries(defaults.attrs)) {
			current = current.attr(name, formatAttrValue(value));
		}
	}
	if (defaults?.target !== undefined) {
		current = current.attr(
			EFFECT_UI_CONTRACT.attrs.target,
			defaults.target,
		);
	}
	if (defaults?.rel !== undefined) {
		current = current.attr(EFFECT_UI_CONTRACT.attrs.rel, defaults.rel);
	}
	return current;
}

/**
 * Headless Effect UI navigation link component backed by Vorma's client router
 * and per-link `UiAtom.family` subscriptions.
 *
 * Call with `view: (link) => link.anchor(h.a...).children(...)`. Consumers own
 * the `h.a` builder, so classes, attributes, and `.on("click",
 * msg, { preventDefault: true })` handlers compose directly without wrapper
 * prop limitations. Set dynamic styles with the Link style prop under strict CSP.
 * Unrelated links do not re-render when other routes become
 * active or pending.
 */
export const Link = Html.component({
	name: EFFECT_UI_CONTRACT.componentNames.link,
	props: Schema.Struct({
		to: NavigationTarget,
		style: Schema.optional(CssomDeclarations),
		...navOptionsFields,
		prefetch: Schema.optional(Schema.Literals(["intent", "none"])),
		prefetchDelayMillis: Schema.optional(Schema.Number),
		navigateOnPointerDown: Schema.optional(Schema.Boolean),
		linkStateRules: Schema.optional(
			Schema.Struct({
				skipMatching: Schema.optional(Schema.Boolean),
				includeSearch: Schema.optional(Schema.Boolean),
				includeHash: Schema.optional(Schema.Boolean),
			}),
		),
		[EFFECT_UI_CONTRACT.attrs.ariaCurrent]: Schema.optional(
			Schema.Literals(Object.values(DOCUMENT_PROTOCOL.ariaCurrentValues)),
		),
	}),
	model: Schema.Struct({}),
	message: Schema.Never,
	reads: {
		uiAdapterCtx: VormaUiAdapterCtxShared,
		resolved: {
			provider: VormaLinkResolved,
			select: (_model, props) => makeEffectUiLinkKey(props),
		},
	},
}).make({
	init: () => {
		return {};
	},
	update: ($) => $.model,
	parts: (p) => {
		const uiAdapterCtx: EffectUiAdapterCtx | undefined =
			Option.getOrUndefined(p.reads.uiAdapterCtx);
		const defaults = uiAdapterCtx?.defaultLinkProps;
		const ownProps = p.props;
		const merged = withLinkDefaults({ defaults, overrides: ownProps });

		const { href, invalidMsg, snapshot } = p.reads.resolved;
		const state: LinkState = snapshot.state;

		const anchor = p.part(DOCUMENT_PROTOCOL.elements.a, (b) => {
			const current = applyDefaultHtmlProps(b, defaults).attr(
				EFFECT_UI_CONTRACT.attrs.href,
				href,
			);
			if (uiAdapterCtx === undefined) {
				return current.attr(
					EFFECT_UI_CONTRACT.attrs.ariaCurrent,
					ownProps[EFFECT_UI_CONTRACT.attrs.ariaCurrent],
				);
			}
			const stateAttrs = computeLinkStateAttrsFromSnapshot({
				snapshot,
				ariaCurrent: ownProps[EFFECT_UI_CONTRACT.attrs.ariaCurrent],
			});

			return current.attrs(stateAttrs).onMount(
				VormaLinkMount({
					defaultStyle: defaults?.style,
					style: ownProps.style,
					href,
					invalidMsg,
					prefetch: merged.prefetch,
					prefetchDelayMillis: merged.prefetchDelayMillis,
					navigateOnPointerDown: merged.navigateOnPointerDown,
					replace: merged.replace,
					scrollToTop: merged.scrollToTop,
					scrollToHash: merged.scrollToHash,
					skipWorkIndicator: merged.skipWorkIndicator,
					forceServerPreparation: merged.forceServerPreparation,
					historyState: merged.historyState,
				}),
			);
		});

		return {
			anchor,
			href,
			state,
		};
	},
});
