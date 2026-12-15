import * as Effect from "effect/Effect";
import * as Option from "effect/Option";
import * as Atom from "effect/reactivity/Atom";
import * as AtomRegistry from "effect/reactivity/AtomRegistry";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";
import * as Scope from "effect/Scope";
import * as Stream from "effect/Stream";
import * as Component from "effect/ui/Component";
import * as Html from "effect/ui/html/Html";
import * as Mount from "effect/ui/Mount";
import * as UiAtom from "effect/ui/UiAtom";
import type { RuntimeApp } from "../engine/generated-types.ts";
import type { RawTarget } from "../engine/generated-types.ts";
import { toHref } from "../engine/public-client.ts";
import type {
	LinkState,
	LinkStateRules,
	NavTarget,
} from "../engine/public-client.ts";
import {
	computeLinkStateAttrsFromSnapshot,
	createLinkInteraction,
	pickDefinedNavOptions,
} from "../engine/ui-adapter-shared/link.ts";
import type {
	LinkBehavior,
	LinkBehaviorProps,
	LinkClickFacts,
	LinkPointerDownFacts,
} from "../engine/ui-adapter-shared/link.ts";
import {
	linkSnapshotAtomFamily,
	makeLinkAtomKey,
} from "../ui-adapter/index.ts";
import type { LinkAtomSnapshot } from "../ui-adapter/index.ts";
import { EFFECT_UI_CONTRACT } from "./contract.ts";
import { opaqueSchema } from "./schemas.ts";
import type { LinkDefaultHtmlProps, LinkProps } from "./schemas.ts";
import { effectUiAdapterCtxAtom, VormaUiAdapterCtxShared } from "./services.ts";
import type { EffectUiAdapterCtx } from "./services.ts";

type RuntimeLinkProps = LinkBehaviorProps &
	RawTarget & {
		readonly "aria-current"?: Html.AriaAttributes["aria-current"];
	};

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
	const resolved = toHref(props as NavTarget<RuntimeApp>);
	const href = Result.isSuccess(resolved) ? resolved.success : undefined;
	const invalidMsg = Result.isFailure(resolved)
		? resolved.failure.msg
		: undefined;
	const rules = props.linkStateRules;
	return {
		href,
		invalidMsg,
		targetPattern: props.pattern,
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
		const snapshot = get(
			linkSnapshotAtomFamily(
				makeLinkAtomKey({
					href: key.href,
					targetPattern: key.targetPattern,
					rules,
				}),
			),
		);
		return {
			href: key.href,
			invalidMsg: key.invalidMsg,
			snapshot,
		};
	}).pipe(Atom.withEquality(equalsResolvedEffectUiLink));
});

const VormaLinkResolved = UiAtom.family(effectUiLinkAtomFamily, {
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

/*
`VormaLinkMount` reads `host` from `AtomRegistry` rather than accepting it in
`args`, and keeps all mount fields flat at top level. Effect UI checks mount
arg equivalence with `Schema.toEquivalence`, which uses `Equal.equals` on
`Schema.Any` fields; keeping `host` out of `args` and keeping fields flat
avoids deep structural hashing of the client runtime graph on every render.
*/
function toCssPropertyName(name: string): string {
	return name.startsWith("--")
		? name
		: name
				.replace(/[A-Z]/g, (letter) => `-${letter.toLowerCase()}`)
				.replace(/^(webkit|moz|ms)-/, "-$1-");
}

function applyDefaultStylesViaCssom(
	node: HTMLAnchorElement,
	style: Html.Style | undefined,
): ReadonlyArray<string> {
	if (style === undefined) {
		return [];
	}
	const applied: Array<string> = [];
	for (const [name, rawValue] of Object.entries(style)) {
		if (typeof rawValue !== "string" || rawValue.length === 0) {
			continue;
		}
		const cssName = toCssPropertyName(name);
		if (node.style.getPropertyValue(cssName) !== "") {
			continue;
		}
		const importantMatch = /^(.*?)\s*!important\s*$/i.exec(rawValue);
		if (importantMatch !== null) {
			node.style.setProperty(
				cssName,
				importantMatch[1] ?? "",
				EFFECT_UI_CONTRACT.css.importantPriority,
			);
		} else {
			node.style.setProperty(cssName, rawValue);
		}
		applied.push(cssName);
	}
	return applied;
}

const VormaLinkMount = Mount.make(
	EFFECT_UI_CONTRACT.mountNames.linkInteraction,
	{
		args: {
			href: Schema.UndefinedOr(Schema.String),
			invalidMsg: Schema.UndefinedOr(Schema.String),
			prefetch: opaqueSchema<LinkBehaviorProps["prefetch"]>(),
			prefetchDelayMillis: Schema.UndefinedOr(Schema.Number),
			navigateOnPointerDown: Schema.UndefinedOr(Schema.Boolean),
			replace: Schema.UndefinedOr(Schema.Boolean),
			scrollToTop: Schema.UndefinedOr(Schema.Boolean),
			scrollToHash: Schema.UndefinedOr(Schema.Boolean),
			skipWorkIndicator: Schema.UndefinedOr(Schema.Boolean),
			forceServerPreparation: Schema.UndefinedOr(Schema.Boolean),
			historyState: Schema.Unknown,
		},
		paint: () => undefined,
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
			const appliedDefaultStyleProps = applyDefaultStylesViaCssom(
				node,
				uiAdapterCtx.defaultLinkProps?.style,
			);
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

			function onClick(event: MouseEvent): void {
				interaction.handleClick({
					event: {
						currentTarget: node,
						defaultPrevented: event.defaultPrevented,
						metaKey: event.metaKey,
						altKey: event.altKey,
						ctrlKey: event.ctrlKey,
						shiftKey: event.shiftKey,
						button: event.button,
						detail: event.detail,
						preventDefault: () => event.preventDefault(),
					} satisfies LinkClickFacts,
					callApplicationHandlerFn: () => undefined,
				});
			}

			function onPointerDown(event: PointerEvent): void {
				interaction.handlePointerDown({
					event: {
						currentTarget: node,
						defaultPrevented: event.defaultPrevented,
						metaKey: event.metaKey,
						altKey: event.altKey,
						ctrlKey: event.ctrlKey,
						shiftKey: event.shiftKey,
						button: event.button,
						detail: event.detail,
						pointerType: event.pointerType,
						preventDefault: () => event.preventDefault(),
					} satisfies LinkPointerDownFacts,
					callApplicationHandlerFn: () => undefined,
				});
			}

			function onEndPointerActivation(): void {
				interaction.endPointerActivation();
			}

			function onPointerEnter(): void {
				interaction.startIntent("pointer");
			}

			function onPointerLeave(): void {
				interaction.endIntent("pointer");
			}

			function onFocus(): void {
				interaction.startIntent("focus");
			}

			function onBlur(): void {
				interaction.endIntent("focus");
			}

			function onTouchStart(): void {
				interaction.startIntent("touch");
			}

			function onCancelPointer(): void {
				interaction.cancelPointer();
			}

			node.addEventListener("click", onClick);
			node.addEventListener("pointerdown", onPointerDown);
			node.addEventListener("keydown", onEndPointerActivation);
			node.addEventListener("dragstart", onEndPointerActivation);
			node.addEventListener("pointerenter", onPointerEnter);
			node.addEventListener("pointerleave", onPointerLeave);
			node.addEventListener("focus", onFocus);
			node.addEventListener("blur", onBlur);
			node.addEventListener("touchstart", onTouchStart, {
				passive: true,
			});
			node.addEventListener("pointercancel", onCancelPointer);
			node.addEventListener("touchcancel", onCancelPointer, {
				passive: true,
			});

			yield* Scope.addFinalizer(
				yield* Scope.Scope,
				Effect.sync(() => {
					node.removeEventListener("click", onClick);
					node.removeEventListener("pointerdown", onPointerDown);
					node.removeEventListener("keydown", onEndPointerActivation);
					node.removeEventListener(
						"dragstart",
						onEndPointerActivation,
					);
					node.removeEventListener("pointerenter", onPointerEnter);
					node.removeEventListener("pointerleave", onPointerLeave);
					node.removeEventListener("focus", onFocus);
					node.removeEventListener("blur", onBlur);
					node.removeEventListener("touchstart", onTouchStart);
					node.removeEventListener("pointercancel", onCancelPointer);
					node.removeEventListener("touchcancel", onCancelPointer);
					for (const cssName of appliedDefaultStyleProps) {
						node.style.removeProperty(cssName);
					}
					interaction.reset();
				}),
			);

			yield* Stream.runForEach(changes, (args) => {
				return Effect.sync(() => {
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

function applyDefaultHtmlProps<
	Builder extends ReturnType<Html.H<never>["a"]["attr"]>,
>(anchor: Builder, defaults: LinkDefaultHtmlProps | undefined): Builder {
	if (defaults === undefined) {
		return anchor;
	}
	let current: Builder = anchor;
	if (defaults.class !== undefined) {
		current = Array.isArray(defaults.class)
			? current.class(...defaults.class)
			: current.class(defaults.class as Html.ClassToken);
	}
	const attrTarget = current as unknown as {
		readonly attr: (name: string, value: string | undefined) => Builder;
	};
	if (defaults.attrs !== undefined) {
		for (const [name, value] of Object.entries(defaults.attrs)) {
			current = (current as unknown as typeof attrTarget).attr(
				name,
				formatAttrValue(value),
			);
		}
	}
	if (defaults.target !== undefined) {
		current = (current as unknown as typeof attrTarget).attr(
			EFFECT_UI_CONTRACT.attrs.target,
			defaults.target,
		);
	}
	if (defaults.rel !== undefined) {
		current = (current as unknown as typeof attrTarget).attr(
			EFFECT_UI_CONTRACT.attrs.rel,
			defaults.rel,
		);
	}
	return current;
}

function applyAnchorAttrs<
	Builder extends ReturnType<Html.H<never>["a"]["attr"]>,
>(
	anchor: Builder,
	attrs: Readonly<Record<string, string | undefined>>,
): Builder {
	let current = anchor;
	for (const [name, value] of Object.entries(attrs)) {
		current = (
			current as unknown as {
				readonly attr: (
					name: string,
					value: string | undefined,
				) => Builder;
			}
		).attr(name, value);
	}
	return current;
}

/**
 * Headless Effect UI navigation link component backed by Vorma's client router
 * and per-link `UiAtom.family` subscriptions.
 *
 * Call with `view: (link) => link.anchor(h.a...).children(...)`. Consumers own
 * the `h.a` builder, so classes, styles, arbitrary attributes, and `.on("click",
 * msg, { preventDefault: true })` handlers compose directly without wrapper
 * prop limitations. Unrelated links do not re-render when other routes become
 * active or pending.
 */
export const Link = Html.component({
	name: EFFECT_UI_CONTRACT.componentNames.link,
	props: opaqueSchema<LinkProps<RuntimeApp>>(),
	model: Schema.Struct({}),
	message: Schema.Never,
	reads: {
		uiAdapterCtx: VormaUiAdapterCtxShared,
		resolved: {
			provider: VormaLinkResolved,
			select: (_model, props) =>
				makeEffectUiLinkKey(props as RuntimeLinkProps),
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
		const ownProps = p.props as RuntimeLinkProps;
		const merged = {
			...defaults,
			...ownProps,
		} as RuntimeLinkProps;

		const { href, invalidMsg, snapshot } = p.reads.resolved;
		const state: LinkState = snapshot.state;

		const anchor = p.part("a", (b) => {
			let current = applyDefaultHtmlProps(
				b as unknown as ReturnType<Html.H<never>["a"]["attr"]>,
				defaults,
			);
			const baseAttrs: Record<string, string | undefined> = {};
			if (href !== undefined) {
				baseAttrs[EFFECT_UI_CONTRACT.attrs.href] = href;
			}
			if (uiAdapterCtx === undefined) {
				if (ownProps["aria-current"] !== undefined) {
					baseAttrs[EFFECT_UI_CONTRACT.attrs.ariaCurrent] =
						ownProps["aria-current"];
				}
				return applyAnchorAttrs(
					current,
					baseAttrs,
				) as unknown as typeof b;
			}

			const stateAttrs = computeLinkStateAttrsFromSnapshot({
				snapshot,
				ariaCurrent: ownProps["aria-current"],
			});
			current = applyAnchorAttrs(current, {
				...baseAttrs,
				...(stateAttrs as Readonly<Record<string, string | undefined>>),
			});

			return current.onMount(
				VormaLinkMount({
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
			) as unknown as typeof b;
		});

		return {
			anchor,
			href,
			state,
		};
	},
});
