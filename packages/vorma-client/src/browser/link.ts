import * as Effect from "effect/Effect";
import * as Result from "effect/Result";
import type { LinkIntentSource } from "../engine/link-intent.ts";
import { validatePrefetchDelayMillis } from "../engine/link-intent.ts";
import type { LinkStateRules, NavOptions } from "../engine/public-client.ts";
import {
	checkNavigableHref,
	reportUnhandledNavError,
} from "../engine/ui-adapter-api.ts";
import type {
	LinkAtomSnapshot,
	VormaUiAdapterHost,
} from "../engine/ui-adapter-api.ts";
import {
	DOCUMENT_PROTOCOL,
	LINK_INTERACTION_EVENTS,
	POINTER_TYPES,
} from "../protocol/contract.ts";

/*
Browser link behavior shared across renderers: single-pass link state
computation, click/pointer-down navigation with pre-nav intent reset, and
touchstart/pointerdown speculative prefetching.
*/

/** Shared navigation, prefetch, and link-state behavior props accepted by every UI adapter's `Link`. */
export type LinkBehaviorProps = {
	/** `"intent"` prefetches on hover, focus, or touch. The browser host
	 * allows 500 ms after touch release for a click to adopt the prefetch.
	 * A later click still navigates and can start a fresh request.
	 * `"none"` disables automatic prefetching. */
	readonly prefetch?: "intent" | "none" | undefined;
	/** Delay in milliseconds before hover or focus starts a prefetch under `prefetch: "intent"`; must be finite and between 0 and 2,147,483,647 milliseconds. Defaults to 100. */
	readonly prefetchDelayMillis?: number | undefined;
	/** When true, starts SPA navigation on primary mouse or pen `pointerdown` and suppresses the following click. */
	readonly navigateOnPointerDown?: boolean | undefined;
	/** Rules controlling how active and pending matching attributes are computed for this link. */
	readonly linkStateRules?: LinkStateRules | undefined;
	/** When true, replaces the current browser history entry instead of pushing a new entry. */
	readonly replace?: NavOptions["replace"];
	/** When false, preserves scroll position instead of scrolling to the top on navigation. */
	readonly scrollToTop?: NavOptions["scrollToTop"];
	/** When false, skips scrolling to the target URL hash element on navigation. */
	readonly scrollToHash?: NavOptions["scrollToHash"];
	/** Structured-cloneable user history state stored on the navigated history entry. */
	readonly historyState?: unknown;
	/** When true, excludes this navigation from the client work indicator. */
	readonly skipWorkIndicator?: boolean | undefined;
	/** When true, forces a server round trip even when only client-only search parameters changed. */
	readonly forceServerPreparation?: boolean | undefined;
};

/** An undefined prop forwards the default. Explicit overrides include false and null. */
export function withLinkDefaults<Props extends object>(input: {
	readonly defaults: Partial<Props> | undefined;
	readonly overrides: Props;
}): Props {
	const { defaults, overrides } = input;
	if (defaults === undefined) {
		return overrides;
	}
	const merged = { ...overrides };
	for (const name in defaults) {
		if (Object.hasOwn(defaults, name) && merged[name] === undefined) {
			const value = defaults[name];
			if (value !== undefined) {
				merged[name] = value;
			}
		}
	}
	return merged;
}

/** Copies navigation overrides from link props and omits absent overrides. */
export function pickDefinedNavOptions(input: {
	[Key in keyof NavOptions]?: NavOptions[Key] | undefined;
}): NavOptions {
	return {
		...(input.replace === undefined ? {} : { replace: input.replace }),
		...(input.scrollToTop === undefined
			? {}
			: { scrollToTop: input.scrollToTop }),
		...(input.scrollToHash === undefined
			? {}
			: { scrollToHash: input.scrollToHash }),
		...(input.historyState === undefined
			? {}
			: { historyState: input.historyState }),
		...(input.skipWorkIndicator === undefined
			? {}
			: { skipWorkIndicator: input.skipWorkIndicator }),
		...(input.forceServerPreparation === undefined
			? {}
			: { forceServerPreparation: input.forceServerPreparation }),
	};
}

/**
 * Computes active, pending, and `aria-current` attributes from a per-link
 * reactive `LinkAtomSnapshot`.
 */
export function computeLinkStateAttrsFromSnapshot<AriaCurrent>(input: {
	readonly snapshot: LinkAtomSnapshot;
	readonly ariaCurrent: AriaCurrent | undefined;
}): Readonly<
	Record<
		string,
		| AriaCurrent
		| ""
		| typeof DOCUMENT_PROTOCOL.ariaCurrentValues.page
		| undefined
	>
> {
	const names = DOCUMENT_PROTOCOL.attrs;
	const { state, isCurrentPage } = input.snapshot;
	return {
		[names.linkActiveExact]: state.active.exact ? "" : undefined,
		[names.linkActiveAncestor]: state.active.ancestor ? "" : undefined,
		[names.linkPendingExact]: state.pending.exact ? "" : undefined,
		[names.linkPendingAncestor]: state.pending.ancestor ? "" : undefined,
		[names.ariaCurrent]:
			input.ariaCurrent ??
			(isCurrentPage
				? DOCUMENT_PROTOCOL.ariaCurrentValues.page
				: undefined),
	};
}

/** Anchor attributes and document context consulted before intercepting a click. */
export type LinkAnchorLike = {
	readonly getAttribute: (name: string) => string | null;
	readonly ownerDocument?: {
		readonly URL?: string;
		readonly querySelector?: (
			selector: string,
		) => { readonly getAttribute: (name: string) => string | null } | null;
	} | null;
};

export type LinkClickFacts = {
	readonly currentTarget: LinkAnchorLike;
	readonly defaultPrevented: boolean;
	readonly metaKey: boolean;
	readonly altKey: boolean;
	readonly ctrlKey: boolean;
	readonly shiftKey: boolean;
	readonly button: number;
	readonly detail: number;
	readonly preventDefault: () => void;
};

export type LinkPointerDownFacts = LinkClickFacts & {
	readonly pointerType: string;
};

function anchorEvent(
	node: HTMLAnchorElement,
	event: MouseEvent,
): LinkClickFacts {
	return {
		currentTarget: node,
		get defaultPrevented() {
			return event.defaultPrevented;
		},
		metaKey: event.metaKey,
		altKey: event.altKey,
		ctrlKey: event.ctrlKey,
		shiftKey: event.shiftKey,
		button: event.button,
		detail: event.detail,
		preventDefault: () => event.preventDefault(),
	};
}

/** A touch emits synthetic enter and leave around pointerdown and click. */
export function checkHoverPointer(pointerType: string): boolean {
	return (
		pointerType === POINTER_TYPES.mouse || pointerType === POINTER_TYPES.pen
	);
}

// A renderer with delegated capture handlers has already run the application's
// handlers. The native event still carries cancellation, click count and target.
export function attachAnchorInteraction(
	node: HTMLAnchorElement,
	interaction: LinkInteraction,
) {
	return Effect.gen(function* () {
		const controller = new AbortController();
		yield* Effect.addFinalizer(() => {
			return Effect.sync(() => {
				controller.abort();
				interaction.reset();
			});
		});
		const options = { signal: controller.signal };
		const passive = { ...options, passive: true };
		const events = LINK_INTERACTION_EVENTS;
		node.addEventListener(
			events.click,
			(event) => {
				interaction.handleClick({
					event: anchorEvent(node, event),
					callApplicationHandlerFn: () => undefined,
				});
			},
			options,
		);
		node.addEventListener(
			events.pointerDown,
			(event) => {
				interaction.handlePointerDown({
					event: {
						...anchorEvent(node, event),
						pointerType: event.pointerType,
					},
					callApplicationHandlerFn: () => undefined,
				});
			},
			options,
		);
		node.addEventListener(
			events.keyDown,
			interaction.endPointerActivation,
			options,
		);
		node.addEventListener(
			events.dragStart,
			interaction.endPointerActivation,
			options,
		);
		node.addEventListener(
			events.pointerEnter,
			(event) => {
				if (checkHoverPointer(event.pointerType)) {
					interaction.startIntent("hover");
				}
			},
			options,
		);
		node.addEventListener(
			events.pointerLeave,
			(event) => {
				if (checkHoverPointer(event.pointerType)) {
					interaction.endIntent("hover");
				}
			},
			options,
		);
		node.addEventListener(
			events.focus,
			() => interaction.startIntent("focus"),
			options,
		);
		node.addEventListener(
			events.blur,
			() => interaction.endIntent("focus"),
			options,
		);
		node.addEventListener(
			events.touchStart,
			() => interaction.startIntent("touch"),
			passive,
		);
		node.addEventListener(
			events.pointerCancel,
			(event) => interaction.cancelPointer(event.pointerType),
			options,
		);
		node.addEventListener(
			events.touchCancel,
			() => interaction.cancelPointer(POINTER_TYPES.touch),
			passive,
		);
	});
}

function toAsciiLowercase(text: string): string {
	return text.replace(/[A-Z]/g, (letter) => letter.toLowerCase());
}

function readAnchorTarget(anchor: LinkAnchorLike): string {
	const own = anchor.getAttribute(DOCUMENT_PROTOCOL.attrs.target);
	if (own !== null) {
		return own;
	}
	return (
		anchor.ownerDocument
			?.querySelector?.(DOCUMENT_PROTOCOL.baseTargetSelector)
			?.getAttribute(DOCUMENT_PROTOCOL.attrs.target) ?? ""
	);
}

export function checkBrowserHandlesLinkClick(
	event: LinkClickFacts,
	baseHref?: string,
): boolean {
	const anchor = event.currentTarget;
	const target = toAsciiLowercase(readAnchorTarget(anchor));
	const href = anchor.getAttribute(DOCUMENT_PROTOCOL.attrs.href);
	const effectiveBaseHref =
		baseHref ??
		(anchor.ownerDocument?.URL !== undefined &&
		anchor.ownerDocument.URL !== ""
			? anchor.ownerDocument.URL
			: undefined);
	return (
		event.defaultPrevented ||
		event.metaKey ||
		event.altKey ||
		event.ctrlKey ||
		event.shiftKey ||
		event.button !== 0 ||
		(target !== "" && target !== DOCUMENT_PROTOCOL.selfTarget) ||
		anchor.getAttribute(DOCUMENT_PROTOCOL.attrs.download) !== null ||
		href === null ||
		!checkNavigableHref(href, effectiveBaseHref)
	);
}

export type LinkBehavior = {
	readonly href: string | undefined;
	readonly prefetch: LinkBehaviorProps["prefetch"];
	readonly prefetchDelayMillis: number | undefined;
	readonly navigateOnPointerDown: boolean | undefined;
	readonly navOptions: NavOptions;
};

export type LinkInteraction = {
	readonly handleClick: (input: {
		readonly event: LinkClickFacts;
		readonly callApplicationHandlerFn: () => void;
	}) => void;
	readonly handlePointerDown: (input: {
		readonly event: LinkPointerDownFacts;
		readonly callApplicationHandlerFn: () => void;
	}) => void;
	readonly endPointerActivation: () => void;
	readonly startIntent: (source: LinkIntentSource) => void;
	readonly endIntent: (source: LinkIntentSource) => void;
	readonly cancelPointer: (pointerType: string) => void;
	readonly reset: () => void;
};

export function createLinkInteraction(input: {
	readonly readBehaviorFn: () => LinkBehavior;
	readonly host: VormaUiAdapterHost;
}): LinkInteraction {
	const { readBehaviorFn, host } = input;
	let pointerActivation: "ready" | "awaiting-click" = "ready";
	const intent = host.createLinkIntent({
		getHref: () => readBehaviorFn().href,
	});
	function navigateToLinkHref(): void {
		const behavior = readBehaviorFn();
		if (behavior.href !== undefined) {
			Effect.runFork(
				Effect.catch(
					host.client.navigate({
						href: behavior.href,
						...behavior.navOptions,
					}),
					(error) => {
						return Effect.sync(() => {
							reportUnhandledNavError(host.client, error);
						});
					},
				),
			);
		}
	}
	return {
		handleClick: ({ event, callApplicationHandlerFn }) => {
			const suppress =
				pointerActivation === "awaiting-click" && event.detail > 0;
			pointerActivation = "ready";
			if (suppress) {
				event.preventDefault();
			}
			callApplicationHandlerFn();
			if (suppress || event.defaultPrevented) {
				intent.end("touch");
				return;
			}
			const base = host.getBaseHref();
			if (Result.isFailure(base)) {
				// Do not turn a failed app click into an unexpected full
				// document load. Leave native browser gestures alone.
				if (!checkBrowserHandlesLinkClick(event)) {
					event.preventDefault();
				}
				intent.reset();
				host.reportLinkFailure(base.failure.cause);
				return;
			}
			if (checkBrowserHandlesLinkClick(event, base.success)) {
				intent.end("touch");
				return;
			}
			event.preventDefault();
			// Navigate first so an active hover prefetch is taken by navigation,
			// then reset intent so any pending hover delay timer cannot fire later.
			navigateToLinkHref();
			intent.reset();
		},
		handlePointerDown: ({ event, callApplicationHandlerFn }) => {
			pointerActivation = "ready";
			callApplicationHandlerFn();
			const behavior = readBehaviorFn();
			const base = host.getBaseHref();
			if (Result.isFailure(base)) {
				intent.reset();
				host.reportLinkFailure(base.failure.cause);
				return;
			}
			const baseHref = base.success;
			if (
				event.pointerType === POINTER_TYPES.touch &&
				behavior.prefetch === "intent" &&
				checkNavigableHref(behavior.href, baseHref)
			) {
				intent.start("touch", 0);
			}
			if (
				behavior.navigateOnPointerDown !== true ||
				!checkHoverPointer(event.pointerType) ||
				checkBrowserHandlesLinkClick(event, baseHref)
			) {
				return;
			}
			event.preventDefault();
			pointerActivation = "awaiting-click";
			navigateToLinkHref();
			intent.reset();
		},
		endPointerActivation: () => {
			pointerActivation = "ready";
		},
		startIntent: (source) => {
			const behavior = readBehaviorFn();
			if (behavior.prefetch !== "intent") {
				return;
			}
			const base = host.getBaseHref();
			if (Result.isFailure(base)) {
				intent.reset();
				host.reportLinkFailure(base.failure.cause);
				return;
			}
			if (checkNavigableHref(behavior.href, base.success)) {
				const validatedDelay = validatePrefetchDelayMillis(
					behavior.prefetchDelayMillis,
				);
				if (Result.isFailure(validatedDelay)) {
					host.reportLinkFailure(validatedDelay.failure);
					return;
				}
				intent.start(source, validatedDelay.success);
			}
		},
		endIntent: (source) => intent.end(source),
		cancelPointer: (pointerType) => {
			pointerActivation = "ready";
			if (pointerType === POINTER_TYPES.touch) {
				intent.end("touch");
			} else if (checkHoverPointer(pointerType)) {
				intent.end("hover");
			} else {
				intent.cancelPointer();
			}
		},
		reset: () => intent.reset(),
	};
}
