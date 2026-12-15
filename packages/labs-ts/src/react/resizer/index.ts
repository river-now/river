import * as Result from "effect/Result";
import type { ObservableValue } from "primitives-ts/observable-values";
import {
	createElement,
	useCallback,
	useEffect,
	useLayoutEffect,
	useRef,
	useSyncExternalStore,
} from "react";
import type {
	CSSProperties,
	DependencyList,
	EffectCallback,
	HTMLAttributes,
	KeyboardEvent as ReactKeyboardEvent,
	ReactElement,
} from "react";
import { RESIZER_DOM } from "./contract.ts";
import {
	getResizeGroupState,
	getResizableRegionState,
	testEdgeIsHorizontal,
	toResizeDirection,
	applyRegionSizeUpdate,
	deriveKeyboardStep,
	stepRegionByKeyboard,
	jumpRegionToMinimum,
	jumpRegionToMaximum,
	toggleRegionCollapse,
	toggleIntersectionCollapse,
	deriveAriaValueNow,
} from "./group.ts";
import type {
	ResizeEdge,
	ResizeCorner,
	ResizeSizeError,
	ResizeCursor,
	ResizableRegionDef,
	ResizeGroup,
	InteractionTarget,
	ResizableRegionState,
} from "./group.ts";
import { useGrabAreaInteraction } from "./interaction.ts";

/** Applications that import this entry must declare `react` and `@types/react` and use a renderer that supports `useSyncExternalStore`. */
export {
	type ResizeEdge,
	type ResizeCorner,
	type ResizeConfigError,
	type ResizeSizeError,
	type ResizeGroupOptions,
	type ResizableRegionCollapseOption,
	type ResizableRegionOptions,
	type ResizableRegionDef,
	type ResizeGroup,
	createResizeGroup,
} from "./group.ts";

function useStableTarget({
	identity,
	regions,
	cursor,
	shouldSetCursorStyle,
}: InteractionTarget): InteractionTarget {
	const cache = useRef<InteractionTarget | null>(null);
	const cached = cache.current;
	if (
		cached !== null &&
		cached.identity === identity &&
		cached.cursor === cursor &&
		cached.shouldSetCursorStyle === shouldSetCursorStyle &&
		cached.regions.length === regions.length &&
		cached.regions.every((region, index) => region === regions[index])
	) {
		return cached;
	}
	const next: InteractionTarget = {
		identity,
		regions,
		cursor,
		shouldSetCursorStyle,
	};
	cache.current = next;
	return next;
}

function useResizeValue<Value>(value: ObservableValue<Value>): Value {
	const subscribe = useCallback(
		(onStoreChange: () => void) => value.subscribe(onStoreChange),
		[value],
	);
	return useSyncExternalStore(subscribe, value.getValue, value.getValue);
}

function stepRegionForArrow(
	event: ReactKeyboardEvent<HTMLDivElement>,
	regions: ReadonlyArray<ResizableRegionState>,
): boolean {
	const horizontal =
		event.key === RESIZER_DOM.keys.arrowLeft ||
		event.key === RESIZER_DOM.keys.arrowRight;
	if (
		!horizontal &&
		event.key !== RESIZER_DOM.keys.arrowUp &&
		event.key !== RESIZER_DOM.keys.arrowDown
	) {
		return false;
	}
	const state = regions.find(
		(region) => testEdgeIsHorizontal(region.edge) === horizontal,
	);
	if (!state) {
		return false;
	}
	event.preventDefault();
	const direction =
		event.key === RESIZER_DOM.keys.arrowDown ||
		event.key === RESIZER_DOM.keys.arrowRight
			? 1
			: -1;
	const step = deriveKeyboardStep({ state, isCoarse: event.shiftKey });
	stepRegionByKeyboard({
		state,
		signedStep: direction * step * toResizeDirection(state.edge),
	});
	return true;
}

function useBrowserLayoutEffect(
	effect: EffectCallback,
	deps: DependencyList,
): void {
	if (typeof window !== "undefined") {
		useLayoutEffect(effect, deps);
	} else {
		useEffect(effect, deps);
	}
}

function deriveRegionDimensionStyle(
	edge: ResizeEdge,
	size: number,
): CSSProperties {
	return testEdgeIsHorizontal(edge) ? { width: size } : { height: size };
}

function deriveGrabAreaStyle({
	state,
	isTargetActive,
	isTargetHovered,
	isExcludedByOtherDrag,
}: {
	state: ResizableRegionState;
	isTargetActive: boolean;
	isTargetHovered: boolean;
	isExcludedByOtherDrag: boolean;
}): CSSProperties {
	const grabSize = state.handleSize + state.grabAreaExtension * 2;
	const shared: CSSProperties = {
		position: "absolute",
		zIndex: 1,
		touchAction: "none",
		userSelect: "none",
	};

	if (state.shouldSetCursorStyle && (isTargetActive || isTargetHovered)) {
		shared.cursor = state.cursor;
	}

	if (isExcludedByOtherDrag) {
		shared.pointerEvents = "none";
	}

	switch (state.edge) {
		case "left":
			return {
				...shared,
				left: 0,
				top: 0,
				width: grabSize,
				height: "100%",
				transform: "translateX(-50%)",
			};
		case "right":
			return {
				...shared,
				right: 0,
				top: 0,
				width: grabSize,
				height: "100%",
				transform: "translateX(50%)",
			};
		case "top":
			return {
				...shared,
				left: 0,
				top: 0,
				width: "100%",
				height: grabSize,
				transform: "translateY(-50%)",
			};
		case "bottom":
			return {
				...shared,
				left: 0,
				bottom: 0,
				width: "100%",
				height: grabSize,
				transform: "translateY(50%)",
			};
	}
}

function mergeVisibleHandleStyles({
	state,
	style,
	isRegionHovered,
	isRegionActive,
}: {
	state: ResizableRegionState;
	style: CSSProperties | undefined;
	isRegionHovered: boolean;
	isRegionActive: boolean;
}): CSSProperties {
	const shared: CSSProperties = {
		position: "absolute",
		pointerEvents: "none",
		...style,
		...(isRegionHovered ? state.hoverStyle : undefined),
		...(isRegionActive ? state.dragStyle : undefined),
	};

	if (testEdgeIsHorizontal(state.edge)) {
		return {
			...shared,
			left: "50%",
			top: 0,
			width: state.handleSize,
			height: "100%",
			transform: "translateX(-50%)",
		};
	}

	return {
		...shared,
		left: 0,
		top: "50%",
		width: "100%",
		height: state.handleSize,
		transform: "translateY(-50%)",
	};
}

function deriveIntersectionGrabAreaStyle({
	corner,
	width,
	height,
	shouldSetCursorStyle,
	isTargetActive,
	isTargetHovered,
	isExcludedByOtherDrag,
	cursor,
}: {
	corner: ResizeCorner;
	width: number;
	height: number;
	shouldSetCursorStyle: boolean;
	isTargetActive: boolean;
	isTargetHovered: boolean;
	isExcludedByOtherDrag: boolean;
	cursor: ResizeCursor;
}): CSSProperties {
	const shared: CSSProperties = {
		position: "absolute",
		zIndex: 2,
		width,
		height,
		touchAction: "none",
		userSelect: "none",
	};

	if (shouldSetCursorStyle && (isTargetActive || isTargetHovered)) {
		shared.cursor = cursor;
	}

	if (isExcludedByOtherDrag) {
		shared.pointerEvents = "none";
	}

	switch (corner) {
		case "top-left":
			return {
				...shared,
				left: 0,
				top: 0,
				transform: "translate(-50%, -50%)",
			};
		case "top-right":
			return {
				...shared,
				right: 0,
				top: 0,
				transform: "translate(50%, -50%)",
			};
		case "bottom-left":
			return {
				...shared,
				left: 0,
				bottom: 0,
				transform: "translate(-50%, 50%)",
			};
		case "bottom-right":
			return {
				...shared,
				right: 0,
				bottom: 0,
				transform: "translate(50%, 50%)",
			};
	}
}

/** Reports whether any mounted handle in the group owns an active pointer drag. */
export function useIsResizeGroupActive(group: ResizeGroup) {
	const { activeTargetValue } = getResizeGroupState(group);
	return useResizeValue(activeTargetValue) !== null;
}

/** Returns the size and a setter that clamps finite values and returns ResizeSizeError for non-finite values. */
export function useResizableRegionSize(region: ResizableRegionDef) {
	const state = getResizableRegionState(region);
	const size = useResizeValue(state.sizeValue);
	const setSize = useCallback(
		(nextSize: number): Result.Result<void, ResizeSizeError> => {
			if (!Number.isFinite(nextSize)) {
				return Result.fail({
					kind: "invalid-size",
					size: nextSize,
				});
			}
			applyRegionSizeUpdate({
				state,
				nextSize,
				allowSnapCollapse: false,
			});
			return Result.succeed(undefined);
		},
		[state],
	);

	return [size, setSize] as const;
}

/** Props accepted by `ResizeGroupRoot`. */
export type ResizeGroupRootProps = HTMLAttributes<HTMLDivElement> & {
	/** Resize group managed by this root container. */
	group: ResizeGroup;
};

/**
 * Renders a group container with the active or hovered handle's cursor.
 * Place the group's regions inside this container to apply the cursor across
 * their shared area. Other HTML attributes, styles, and children are forwarded.
 */
export function ResizeGroupRoot({
	group,
	style,
	children,
	...props
}: ResizeGroupRootProps): ReactElement {
	const state = getResizeGroupState(group);
	const activeTarget = useResizeValue(state.activeTargetValue);
	const hoveredTarget = useResizeValue(state.hoveredTargetValue);
	const currentTarget = activeTarget ?? hoveredTarget;
	const cursor = currentTarget?.shouldSetCursorStyle
		? currentTarget.cursor
		: undefined;

	const isDragging = activeTarget !== null;
	const rootStyle: CSSProperties | undefined =
		cursor !== undefined || isDragging
			? {
					...style,
					...(cursor !== undefined ? { cursor } : undefined),
					...(isDragging ? { userSelect: "none" } : undefined),
				}
			: style;

	return createElement("div", { ...props, style: rootStyle }, children);
}

/** Props accepted by `ResizableRegion`. */
export type ResizableRegionProps = HTMLAttributes<HTMLDivElement> & {
	/** Resizable region bound to this container element. */
	region: ResizableRegionDef;
};

/**
 * Renders a positioned region with its current width or height. The region's
 * managed dimension takes precedence over supplied styles. After mount and
 * whenever `className`, `id`, or `style.position` changes, `ResizableRegion`
 * checks the element's computed CSS `position` and applies `position:
 * "relative"` only when the computed position is `"static"`, preserving
 * non-static positioning from either CSS stylesheets or inline `style`.
 * Mount ResizeHandle inside the region to resize its configured edge.
 */
export function ResizableRegion({
	region,
	style,
	children,
	...props
}: ResizableRegionProps): ReactElement {
	const state = getResizableRegionState(region);
	const size = useResizeValue(state.sizeValue);
	const elementRef = useRef<HTMLDivElement | null>(null);
	const latestStylePositionRef = useRef<CSSProperties["position"]>(
		style?.position,
	);
	latestStylePositionRef.current = style?.position;

	useBrowserLayoutEffect(() => {
		const element = elementRef.current;
		if (element === null) {
			return;
		}
		const view = element.ownerDocument.defaultView;
		if (view === null) {
			return;
		}
		const computedPosition = view.getComputedStyle(element).position;
		if (computedPosition !== "" && computedPosition !== "static") {
			return;
		}
		element.style.position = "relative";
		return () => {
			element.style.position = latestStylePositionRef.current ?? "";
		};
	}, [props.className, props.id, style?.position]);

	return createElement(
		"div",
		{
			...props,
			ref: elementRef,
			style: {
				...style,
				...deriveRegionDimensionStyle(state.edge, size),
			},
		},
		children,
	);
}

/** Props accepted by `ResizeHandle`. */
export type ResizeHandleProps = {
	/** Resizable region controlled by this handle. */
	region: ResizableRegionDef;
	/** Optional CSS class name applied to the inner visible handle element. */
	className?: string;
	/** Optional inline CSS properties applied to the inner visible handle element. */
	style?: CSSProperties;
	/** When true, disables pointer and keyboard resizing and removes the handle from tab order. */
	disabled?: boolean;
	/** Optional `aria-controls` attribute referencing the controlled region element ID. */
	"aria-controls"?: string;
	/** Optional accessible label applied to the separator grab area. */
	"aria-label"?: string;
	/** Optional element ID reference supplying the accessible label for the separator grab area. */
	"aria-labelledby"?: string;
};

/**
 * Renders a WAI-ARIA 1.2 `separator` grab area and its visible handle for one
 * region. The outer grab area extends around the configured edge; `className`
 * and `style` apply to the inner visible handle.
 *
 * Under WAI-ARIA 1.2 `separator` semantics, `aria-orientation` describes the
 * orientation of the divider bar itself: a handle on a `"left"` or `"right"`
 * edge divides horizontally arranged panes and has `aria-orientation="vertical"`,
 * whereas a handle on a `"top"` or `"bottom"` edge divides vertically stacked
 * panes and has `aria-orientation="horizontal"`.
 *
 * When `disabled` is not true, the handle is keyboard-focusable (`tabIndex={0}`):
 * unmodified arrow keys along the resize axis adjust the size by 2% of a bounded
 * range (or 10 CSS pixels when `maximumSize` is unbounded), `Shift+Arrow` adjusts
 * by 10% (or 50 CSS pixels), `Home` jumps to `minimumSize` (or `collapsedSize`
 * when `collapse` is `{ kind: "collapsible", collapsedSize }`), `End` jumps to `maximumSize` when `maximumSize`
 * is finite (or restores a collapsed unbounded region to its pre-collapse size),
 * and `Enter` or double-click toggles collapse and restoration when the region
 * is collapsible. Horizontal arrow keys move the physical `"left"` or `"right"`
 * handle left and right consistently in both LTR and RTL, matching pointer drag.
 * Unmounting releases pointer capture and removes this handle's active, hover,
 * and pending-hover state.
 */
export function ResizeHandle({
	region,
	className,
	style,
	disabled,
	"aria-controls": ariaControls,
	"aria-label": ariaLabel,
	"aria-labelledby": ariaLabelledBy,
}: ResizeHandleProps): ReactElement {
	const isDisabled = disabled === true;
	const state = getResizableRegionState(region);
	const size = useResizeValue(state.sizeValue);
	const groupState = getResizeGroupState(state.group);
	const activeTarget = useResizeValue(groupState.activeTargetValue);
	const hoveredTarget = useResizeValue(groupState.hoveredTargetValue);
	const identity = useRef(null);
	const target = useStableTarget({
		identity,
		regions: [region],
		cursor: state.cursor,
		shouldSetCursorStyle: !isDisabled && state.shouldSetCursorStyle,
	});
	const interaction = useGrabAreaInteraction({
		groupState,
		target,
		isDisabled,
	});
	const isHorizontalEdge = testEdgeIsHorizontal(state.edge);
	const isRegionActive =
		!isDisabled && (activeTarget?.regions.includes(region) ?? false);
	const isRegionHovered =
		!isDisabled && (hoveredTarget?.regions.includes(region) ?? false);
	const isTargetActive = !isDisabled && activeTarget?.identity === identity;
	const isTargetHovered = !isDisabled && hoveredTarget?.identity === identity;

	function handleKeyDown(event: ReactKeyboardEvent<HTMLDivElement>): void {
		if (isDisabled || event.altKey || event.ctrlKey || event.metaKey) {
			return;
		}
		if (stepRegionForArrow(event, [state])) {
			return;
		}
		if (event.key === RESIZER_DOM.keys.home) {
			event.preventDefault();
			jumpRegionToMinimum(state);
			return;
		}
		if (event.key === RESIZER_DOM.keys.end) {
			event.preventDefault();
			jumpRegionToMaximum(state);
			return;
		}
		if (
			event.key === RESIZER_DOM.keys.enter &&
			toggleRegionCollapse(state)
		) {
			event.preventDefault();
		}
	}

	function handleDoubleClick(): void {
		if (!isDisabled) {
			toggleRegionCollapse(state);
		}
	}

	const grabAreaStyle = deriveGrabAreaStyle({
		state,
		isTargetActive,
		isTargetHovered,
		isExcludedByOtherDrag: activeTarget !== null && !isRegionActive,
	});
	const visibleHandleStyle = mergeVisibleHandleStyles({
		state,
		style,
		isRegionHovered,
		isRegionActive,
	});

	return createElement(
		"div",
		{
			...interaction,
			role: RESIZER_DOM.separatorRole,
			tabIndex: isDisabled ? undefined : 0,
			"aria-disabled": isDisabled ? true : undefined,
			"aria-orientation": isHorizontalEdge
				? RESIZER_DOM.orientations.vertical
				: RESIZER_DOM.orientations.horizontal,
			"aria-valuemin": 0,
			"aria-valuemax": 100,
			"aria-valuenow": deriveAriaValueNow({ state, size }),
			"aria-controls": ariaControls,
			"aria-label": ariaLabel,
			"aria-labelledby": ariaLabelledBy,
			onKeyDown: handleKeyDown,
			onDoubleClick: handleDoubleClick,
			style: grabAreaStyle,
		},
		createElement("div", { className, style: visibleHandleStyle }),
	);
}

/** Props accepted by `ResizeIntersectionHandle`. */
export type ResizeIntersectionHandleProps = {
	/** Two perpendicular resizable regions from the same group controlled together by this corner handle. */
	regions: readonly [ResizableRegionDef, ResizableRegionDef];
	/** Corner at which the grab area is positioned relative to its containing element. */
	corner: ResizeCorner;
	/** When true, disables pointer and keyboard resizing and removes the handle from tab order. */
	disabled?: boolean;
	/** Optional accessible label applied to the 2D resize handle. */
	"aria-label"?: string;
	/** Optional element ID reference supplying the accessible label for the 2D resize handle. */
	"aria-labelledby"?: string;
};

/**
 * Renders one grab area with `role="application"` and
 * `aria-roledescription="2D resize handle"` that resizes two perpendicular
 * regions together. Callers should supply `aria-label` or `aria-labelledby` to
 * name the handle for assistive technologies. Both regions must belong to the
 * same group and use different axes; violating either requirement throws. The
 * corner positions the grab area relative to its containing element. When
 * `disabled` is not true, `ArrowLeft` and `ArrowRight` resize the horizontal
 * region physically (matching pointer drag in both LTR and RTL), `ArrowUp` and
 * `ArrowDown` resize the vertical region, `Shift+Arrow` uses a coarse step, and
 * `Enter` or double-click toggles collapse on collapsible intersecting regions.
 * Unmounting removes its interaction state.
 */
export function ResizeIntersectionHandle({
	regions,
	corner,
	disabled,
	"aria-label": ariaLabel,
	"aria-labelledby": ariaLabelledBy,
}: ResizeIntersectionHandleProps): ReactElement {
	const isDisabled = disabled === true;
	const [firstRegion, secondRegion] = regions;
	const first = getResizableRegionState(firstRegion);
	const second = getResizableRegionState(secondRegion);

	if (first.group !== second.group) {
		throw new Error("Intersecting regions must belong to the same group");
	}

	if (
		testEdgeIsHorizontal(first.edge) === testEdgeIsHorizontal(second.edge)
	) {
		throw new Error("Intersecting regions must use different axes");
	}

	const groupState = getResizeGroupState(first.group);
	const activeTarget = useResizeValue(groupState.activeTargetValue);
	const hoveredTarget = useResizeValue(groupState.hoveredTargetValue);
	const identity = useRef(null);
	const cursor = RESIZER_DOM.cursors.intersection;
	const shouldSetCursorStyle =
		!isDisabled &&
		first.shouldSetCursorStyle &&
		second.shouldSetCursorStyle;
	const target = useStableTarget({
		identity,
		regions: [firstRegion, secondRegion],
		cursor,
		shouldSetCursorStyle,
	});
	const interaction = useGrabAreaInteraction({
		groupState,
		target,
		isDisabled,
	});
	const isTargetActive = !isDisabled && activeTarget?.identity === identity;
	const isTargetHovered = !isDisabled && hoveredTarget?.identity === identity;
	const horizontal = testEdgeIsHorizontal(first.edge) ? first : second;
	const vertical = testEdgeIsHorizontal(first.edge) ? second : first;
	const width = horizontal.handleSize + horizontal.grabAreaExtension * 2;
	const height = vertical.handleSize + vertical.grabAreaExtension * 2;

	function handleKeyDown(event: ReactKeyboardEvent<HTMLDivElement>): void {
		if (isDisabled || event.altKey || event.ctrlKey || event.metaKey) {
			return;
		}
		if (stepRegionForArrow(event, [horizontal, vertical])) {
			return;
		}
		if (
			event.key === RESIZER_DOM.keys.enter &&
			toggleIntersectionCollapse([horizontal, vertical])
		) {
			event.preventDefault();
		}
	}

	function handleDoubleClick(): void {
		if (!isDisabled) {
			toggleIntersectionCollapse([horizontal, vertical]);
		}
	}

	return createElement("div", {
		...interaction,
		role: RESIZER_DOM.intersectionRole,
		"aria-roledescription": RESIZER_DOM.intersectionRoleDescription,
		tabIndex: isDisabled ? undefined : 0,
		"aria-disabled": isDisabled ? true : undefined,
		"aria-label": ariaLabel,
		"aria-labelledby": ariaLabelledBy,
		onKeyDown: handleKeyDown,
		onDoubleClick: handleDoubleClick,
		style: deriveIntersectionGrabAreaStyle({
			corner,
			width,
			height,
			shouldSetCursorStyle,
			isTargetActive,
			isTargetHovered,
			isExcludedByOtherDrag: activeTarget !== null && !isTargetActive,
			cursor,
		}),
	});
}
