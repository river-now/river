import * as Effect from "effect/Effect";
import * as Result from "effect/Result";
import { DOCUMENT_PROTOCOL } from "../../protocol/contract.ts";
import { checkNavigableHref, reportUnhandledNavError } from "../adapter-api.ts";
import type { LinkAtomSnapshot, VormaAdapterHost } from "../adapter-api.ts";
import { validatePrefetchDelayMillis } from "../link-intent.ts";
import type { LinkStateRules, NavOptions } from "../public-client.ts";

/*
The renderer-neutral part of every adapter's `Link`: single-pass link state
computation, click/pointer-down navigation with pre-nav intent reset, and
touchstart/pointerdown speculative prefetching.
*/

/** Shared navigation, prefetch, and link-state behavior props accepted by every adapter's `Link`. */
export type LinkBehaviorProps = {
	/** Prefetch policy for this link: `"intent"` prefetches on hover/focus/touch, and `"none"` disables automatic prefetching. */
	readonly prefetch?: "intent" | "none";
	/** Delay in milliseconds before hover or focus starts a prefetch under `prefetch: "intent"`; must be finite and between 0 and 2,147,483,647 milliseconds. Defaults to 100. */
	readonly prefetchDelayMillis?: number;
	/** When true, starts SPA navigation on primary mouse or pen `pointerdown` and suppresses the following click. */
	readonly navigateOnPointerDown?: boolean;
	/** Rules controlling how active and pending matching attributes are computed for this link. */
	readonly linkStateRules?: LinkStateRules;
	/** When true, replaces the current browser history entry instead of pushing a new entry. */
	readonly replace?: NavOptions["replace"];
	/** When false, preserves scroll position instead of scrolling to the top on navigation. */
	readonly scrollToTop?: NavOptions["scrollToTop"];
	/** When false, skips scrolling to the target URL hash element on navigation. */
	readonly scrollToHash?: NavOptions["scrollToHash"];
	/** Structured-cloneable user history state stored on the navigated history entry. */
	readonly historyState?: unknown;
	/** When true, excludes this navigation from the client work indicator. */
	readonly skipWorkIndicator?: boolean;
	/** When true, forces a server round trip even when only client-only search parameters changed. */
	readonly forceServerPreparation?: boolean;
};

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
	if (input.snapshot.bootFailed) {
		return {
			[names.linkActiveExact]: undefined,
			[names.linkActiveAncestor]: undefined,
			[names.linkPendingExact]: undefined,
			[names.linkPendingAncestor]: undefined,
			[names.ariaCurrent]: input.ariaCurrent,
		};
	}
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

/** Structural anchor shape satisfied by browser `HTMLAnchorElement` without coupling core engine code to DOM types. */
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

function toAsciiLowercase(text: string): string {
	return text.replace(/[A-Z]/g, (letter) => letter.toLowerCase());
}

function readAnchorTarget(anchor: LinkAnchorLike): string {
	const own = anchor.getAttribute("target");
	if (own !== null) {
		return own;
	}
	return (
		anchor.ownerDocument
			?.querySelector?.("base[target]")
			?.getAttribute("target") ?? ""
	);
}

export function checkBrowserHandlesLinkClick(
	event: LinkClickFacts,
	baseHref?: string,
): boolean {
	const anchor = event.currentTarget;
	const target = toAsciiLowercase(readAnchorTarget(anchor));
	const href = anchor.getAttribute("href");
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
		(target !== "" && target !== "_self") ||
		anchor.getAttribute("download") !== null ||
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
	readonly startIntent: (source: "pointer" | "focus" | "touch") => void;
	readonly endIntent: (source: "pointer" | "focus" | "touch") => void;
	readonly cancelPointer: () => void;
	readonly reset: () => void;
};

export function createLinkInteraction(input: {
	readonly readBehaviorFn: () => LinkBehavior;
	readonly host: VormaAdapterHost;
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
			if (
				suppress ||
				checkBrowserHandlesLinkClick(event, host.getBaseHref())
			) {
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
			const baseHref = host.getBaseHref();
			if (
				event.pointerType === "touch" &&
				behavior.prefetch === "intent" &&
				checkNavigableHref(behavior.href, baseHref)
			) {
				intent.start("touch", 0);
			}
			if (
				behavior.navigateOnPointerDown !== true ||
				(event.pointerType !== "mouse" &&
					event.pointerType !== "pen") ||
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
			if (
				behavior.prefetch === "intent" &&
				checkNavigableHref(behavior.href, host.getBaseHref())
			) {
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
		cancelPointer: () => {
			pointerActivation = "ready";
			intent.cancelPointer();
		},
		reset: () => intent.reset(),
	};
}
