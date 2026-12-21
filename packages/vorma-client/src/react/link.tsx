import { useAtomValue } from "@effect/atom-react/Hooks";
import * as Result from "effect/Result";
import { useEffect, useLayoutEffect, useMemo, useRef } from "react";
import type {
	ComponentProps,
	DragEvent,
	FocusEvent,
	KeyboardEvent,
	MouseEvent,
	PointerEvent,
	ReactElement,
	ReactNode,
	TouchEvent,
} from "react";
import {
	checkHoverPointer,
	computeLinkStateAttrsFromSnapshot,
	createLinkInteraction,
	pickDefinedNavOptions,
	withLinkDefaults,
} from "../browser/link.ts";
import type { LinkBehavior, LinkBehaviorProps } from "../browser/link.ts";
import type { AppContract, RuntimeApp } from "../engine/generated-types.ts";
import type { NavTarget, PagePattern } from "../engine/public-client.ts";
import { DOCUMENT_PROTOCOL, POINTER_TYPES } from "../protocol/contract.ts";
import {
	linkSnapshotAtomFamily,
	makeLinkAtomKey,
} from "../ui-adapter/index.ts";
import { useUiAdapterCtx } from "./runtime.tsx";

type AnchorProps = LinkBehaviorProps &
	Omit<
		ComponentProps<typeof DOCUMENT_PROTOCOL.elements.a>,
		typeof DOCUMENT_PROTOCOL.attrs.href
	> & {
		/** Link content rendered inside the `<a>` element. */
		readonly children?: ReactNode;
	};

/** Props accepted by the React `Link` component. */
export type LinkProps<
	App extends AppContract,
	Pattern extends PagePattern<App> = PagePattern<App>,
> = AnchorProps & {
	/** A typed page or a raw href. The target can be forwarded intact. */
	readonly to: NavTarget<App, Pattern>;
};

/**
 * React navigation link backed by Vorma's client router and per-link
 * `linkSnapshotAtomFamily` subscriptions. Unrelated links do not re-render when
 * other routes become active or pending.
 */
export function Link(props: LinkProps<RuntimeApp>): ReactElement {
	const { host, defaultLinkProps } = useUiAdapterCtx();
	const {
		to,
		prefetch,
		prefetchDelayMillis,
		navigateOnPointerDown,
		linkStateRules,
		replace,
		scrollToTop,
		scrollToHash,
		historyState,
		skipWorkIndicator,
		forceServerPreparation,
		children,
		onClick,
		onPointerDown,
		onKeyDown,
		onDragStart,
		onPointerEnter,
		onPointerLeave,
		onFocus,
		onBlur,
		onTouchStart,
		onPointerCancel,
		onTouchCancel,
		[DOCUMENT_PROTOCOL.attrs.ariaCurrent]: ariaCurrent,
		...restAnchorProps
	} = withLinkDefaults<LinkProps<RuntimeApp>>({
		defaults: defaultLinkProps,
		overrides: props,
	});

	const resolved = host.client.toHref(to);
	const href = Result.isSuccess(resolved) ? resolved.success : undefined;
	const invalidMsg = Result.isFailure(resolved)
		? resolved.failure.msg
		: undefined;

	const linkKey = makeLinkAtomKey({
		href,
		targetPattern: to.pattern,
		rules: linkStateRules,
	});
	const snapshot = useAtomValue(linkSnapshotAtomFamily(linkKey));

	const behavior: LinkBehavior = {
		href,
		prefetch,
		prefetchDelayMillis,
		navigateOnPointerDown,
		navOptions: pickDefinedNavOptions({
			replace,
			scrollToTop,
			scrollToHash,
			historyState,
			skipWorkIndicator,
			forceServerPreparation,
		}),
	};
	const behaviorRef = useRef(behavior);
	useLayoutEffect(() => {
		behaviorRef.current = behavior;
	});

	const interaction = useMemo(() => {
		return createLinkInteraction({
			host,
			readBehaviorFn: () => behaviorRef.current,
		});
	}, [host]);

	// The intent belongs to this target and prefetch policy. A mounted link
	// can change either while the pointer stays over it.
	useLayoutEffect(() => {
		return () => {
			interaction.reset();
		};
	}, [interaction, href, prefetch]);

	const lastReportedInvalidRef = useRef<string | undefined>(undefined);
	useEffect(() => {
		if (
			invalidMsg !== undefined &&
			invalidMsg !== lastReportedInvalidRef.current
		) {
			lastReportedInvalidRef.current = invalidMsg;
			host.reportLinkFailure(new Error(invalidMsg));
		} else if (invalidMsg === undefined) {
			lastReportedInvalidRef.current = undefined;
		}
	}, [host, invalidMsg]);

	const stateAttrs = computeLinkStateAttrsFromSnapshot({
		snapshot,
		ariaCurrent,
	});

	function handleClick(event: MouseEvent<HTMLAnchorElement>): void {
		interaction.handleClick({
			event,
			callApplicationHandlerFn: () => {
				onClick?.(event);
			},
		});
	}

	function handlePointerDown(event: PointerEvent<HTMLAnchorElement>): void {
		interaction.handlePointerDown({
			event,
			callApplicationHandlerFn: () => {
				onPointerDown?.(event);
			},
		});
	}

	function handleKeyDown(event: KeyboardEvent<HTMLAnchorElement>): void {
		interaction.endPointerActivation();
		onKeyDown?.(event);
	}

	function handleDragStart(event: DragEvent<HTMLAnchorElement>): void {
		interaction.endPointerActivation();
		onDragStart?.(event);
	}

	function handlePointerEnter(event: PointerEvent<HTMLAnchorElement>): void {
		if (checkHoverPointer(event.pointerType)) {
			interaction.startIntent("hover");
		}
		onPointerEnter?.(event);
	}

	function handlePointerLeave(event: PointerEvent<HTMLAnchorElement>): void {
		if (checkHoverPointer(event.pointerType)) {
			interaction.endIntent("hover");
		}
		onPointerLeave?.(event);
	}

	function handleFocus(event: FocusEvent<HTMLAnchorElement>): void {
		interaction.startIntent("focus");
		onFocus?.(event);
	}

	function handleBlur(event: FocusEvent<HTMLAnchorElement>): void {
		interaction.endIntent("focus");
		onBlur?.(event);
	}

	function handleTouchStart(event: TouchEvent<HTMLAnchorElement>): void {
		interaction.startIntent("touch");
		onTouchStart?.(event);
	}

	function handlePointerCancel(event: PointerEvent<HTMLAnchorElement>): void {
		interaction.cancelPointer(event.pointerType);
		onPointerCancel?.(event);
	}

	function handleTouchCancel(event: TouchEvent<HTMLAnchorElement>): void {
		interaction.cancelPointer(POINTER_TYPES.touch);
		onTouchCancel?.(event);
	}

	return (
		<a
			href={href}
			{...restAnchorProps}
			{...stateAttrs}
			onClick={handleClick}
			onPointerDown={handlePointerDown}
			onKeyDown={handleKeyDown}
			onDragStart={handleDragStart}
			onPointerEnter={handlePointerEnter}
			onPointerLeave={handlePointerLeave}
			onFocus={handleFocus}
			onBlur={handleBlur}
			onTouchStart={handleTouchStart}
			onPointerCancel={handlePointerCancel}
			onTouchCancel={handleTouchCancel}
		>
			{children}
		</a>
	);
}
