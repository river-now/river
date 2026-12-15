import * as Result from "effect/Result";
import { createObservableValue } from "primitives-ts/observable-values";
import type { ObservableValue } from "primitives-ts/observable-values";
import type { CSSProperties } from "react";
import { KEYBOARD_STEPS, MAX_TIMER_MILLIS, RESIZER_DOM } from "./contract.ts";

/** Edge of a resizable region that carries the resize handle. */
export type ResizeEdge = "left" | "right" | "top" | "bottom";

/** Corner where two perpendicular resizable regions meet. */
export type ResizeCorner =
	| "top-left"
	| "top-right"
	| "bottom-left"
	| "bottom-right";

/** Reports an invalid numeric option; creation creates no group or region when it fails. */
export type ResizeConfigError = {
	readonly kind: "invalid-option";
	/** Name of the option that failed numeric validation. */
	readonly option:
		| "handleSize"
		| "grabAreaExtension"
		| "hoverDelayMillis"
		| "minimumSize"
		| "maximumSize"
		| "initialSize"
		| "collapsedSize";
	/** Invalid numeric value that the caller supplied. */
	readonly value: number;
};

/** Reports a non-finite size update; the region retains its previous size. */
export type ResizeSizeError = {
	readonly kind: "invalid-size";
	/** Non-finite size value that the caller passed to the setter. */
	readonly size: number;
};

function createResizeValue<Value>(initialValue: Value): ObservableValue<Value> {
	return createObservableValue({
		initialValue,
		compareValuesForEqualityFn: ({ left, right }) => Object.is(left, right),
		onListenerErrorFn: (cause) => {
			globalThis.reportError(cause);
		},
	});
}

export type ResizeCursor =
	(typeof RESIZER_DOM.cursors)[keyof typeof RESIZER_DOM.cursors];

type ResizeAppearance = {
	handleSize: number;
	grabAreaExtension: number;
	shouldSetCursorStyle: boolean;
	hoverStyle: CSSProperties;
	dragStyle: CSSProperties;
};

/** Options for creating a coordinated resize group. */
export type ResizeGroupOptions = {
	/** Specifies the handle thickness in CSS pixels as a positive, finite number. */
	handleSize: number;
	/** Specifies the grab-area extension in CSS pixels on each side of the handle as a nonnegative, finite number. */
	grabAreaExtension: number;
	/** Controls whether the group applies a resize cursor style during hover and drag interactions. */
	shouldSetCursorStyle: boolean;
	/** Specifies the hover delay as a finite duration from zero through 2,147,483,647 milliseconds. */
	hoverDelayMillis: number;
	/** Optional inline CSS properties applied to visible handles while hovered. */
	hoverStyle?: CSSProperties;
	/** Optional inline CSS properties applied to visible handles during an active drag. */
	dragStyle?: CSSProperties;
};

/** Collapse behavior configuration for a resizable region. */
export type ResizableRegionCollapseOption =
	/** Region stays within its expanded minimum and maximum bounds and cannot collapse. */
	| { readonly kind: "fixed" }
	/** Region can collapse to `collapsedSize` and restore to its prior expanded size. */
	| {
			readonly kind: "collapsible";
			/** Specifies the collapsed size in CSS pixels as a finite, nonnegative number less than `minimumSize`. */
			readonly collapsedSize: number;
	  };

/** Options for creating a resizable region within a resize group. */
export type ResizableRegionOptions = {
	/** Edge of the region that owns the resize handle. */
	edge: ResizeEdge;
	/** Specifies the initial size in CSS pixels as a finite number, which creation clamps to the region's bounds. */
	initialSize: number;
	/** Specifies the expanded lower bound in CSS pixels as a finite, nonnegative number. */
	minimumSize: number;
	/** Specifies the upper bound in CSS pixels; positive Infinity permits an unbounded size. */
	maximumSize: number;
	/** Controls whether the region is fixed or can collapse to `collapsedSize` via `Enter`, `Home`, or double-click. Omitting this option creates a fixed region. */
	collapse?: ResizableRegionCollapseOption;
	/** Optional per-region override for handle thickness in CSS pixels. */
	handleSize?: number;
	/** Optional per-region override for grab-area extension in CSS pixels on each side of the handle. */
	grabAreaExtension?: number;
	/** Optional per-region override controlling whether hover and drag set the resize cursor style. */
	shouldSetCursorStyle?: boolean;
	/** Optional per-region override for inline CSS properties applied while hovered. */
	hoverStyle?: CSSProperties;
	/** Optional per-region override for inline CSS properties applied during an active drag. */
	dragStyle?: CSSProperties;
};

declare const resizableRegionDefTypeId: unique symbol;

/** Opaque handle identifying a resizable region registered in a resize group. */
export type ResizableRegionDef = {
	readonly [resizableRegionDefTypeId]: true;
	/** Edge of the region that owns the resize handle. */
	readonly edge: ResizeEdge;
};

/** Coordinated group that creates resizable regions and shares hover and drag interaction state. */
export type ResizeGroup = {
	/** Creates an independent region with copied group appearance and explicit size bounds. */
	createResizableRegion(
		options: ResizableRegionOptions,
	): Result.Result<ResizableRegionDef, ResizeConfigError>;
};

export type InteractionTarget = {
	identity: object;
	regions: ReadonlyArray<ResizableRegionDef>;
	cursor: ResizeCursor;
	shouldSetCursorStyle: boolean;
};

export type PendingHover = {
	target: InteractionTarget;
	/** Records the monotonic `performance.now()` timestamp in milliseconds when hover becomes visible. */
	activateAtMillis: number;
	timeoutId: ReturnType<typeof globalThis.setTimeout>;
};

export type HoverState =
	| { readonly kind: "none" }
	| { readonly kind: "waiting"; readonly pending: PendingHover }
	| { readonly kind: "visible"; readonly target: InteractionTarget }
	| {
			readonly kind: "replacing";
			readonly target: InteractionTarget;
			readonly pending: PendingHover;
	  };

export type DragOwnership =
	| { readonly kind: "idle" }
	| { readonly kind: "dragging"; readonly drag: DragState };

export type ResizeGroupState = {
	readonly hoverDelayMillis: number;
	readonly activeTargetValue: ObservableValue<InteractionTarget | null>;
	readonly hoveredTargetValue: ObservableValue<InteractionTarget | null>;
	readonly getHover: () => HoverState;
	readonly setHover: (hover: HoverState) => void;
	readonly getDrag: () => DragOwnership;
	readonly setDrag: (drag: DragOwnership) => void;
};

type RegionCollapsePolicy =
	| { readonly kind: "fixed" }
	| {
			readonly kind: "collapsible";
			readonly collapsedSize: number;
			expansion:
				| { readonly kind: "expanded" }
				| {
						readonly kind: "collapsed";
						readonly restoreSize: number;
				  };
	  };

export type ResizableRegionState = ResizeAppearance & {
	group: ResizeGroup;
	sizeValue: ObservableValue<number>;
	edge: ResizeEdge;
	minimumSize: number;
	maximumSize: number;
	collapse: RegionCollapsePolicy;
	cursor:
		| typeof RESIZER_DOM.cursors.horizontal
		| typeof RESIZER_DOM.cursors.vertical;
};

export type DragState = {
	target: InteractionTarget;
	element: HTMLDivElement;
	pointerId: number;
	positions: ReadonlyArray<{
		state: ResizableRegionState;
		startCoordinate: number;
		startSize: number;
		restoreSizeOnCollapse: number;
	}>;
};

const resizeGroupStates = new WeakMap<ResizeGroup, ResizeGroupState>();
const resizableRegionStates = new WeakMap<
	ResizableRegionDef,
	ResizableRegionState
>();

/** Clamps a finite number between `minimum` and `maximum`; every caller verifies finiteness first. */
function clamp({
	value,
	minimum,
	maximum,
}: {
	value: number;
	minimum: number;
	maximum: number;
}) {
	return Math.min(Math.max(value, minimum), maximum);
}

export function getResizeGroupState(group: ResizeGroup) {
	const state = resizeGroupStates.get(group);

	if (!state) {
		throw new Error("Unknown resize group");
	}

	return state;
}

export function getResizableRegionState(region: ResizableRegionDef) {
	const state = resizableRegionStates.get(region);

	if (!state) {
		throw new Error("Unknown resizable region");
	}

	return state;
}

export function testEdgeIsHorizontal(edge: ResizeEdge) {
	return edge === "left" || edge === "right";
}

export function toResizeDirection(edge: ResizeEdge) {
	return edge === "right" || edge === "bottom" ? 1 : -1;
}

function expandRegion(state: ResizableRegionState, size: number): void {
	if (state.collapse.kind === "collapsible") {
		state.collapse.expansion = { kind: "expanded" };
	}
	state.sizeValue.setValue(
		clamp({
			value: size,
			minimum: state.minimumSize,
			maximum: state.maximumSize,
		}),
	);
}

function collapseRegion(
	state: ResizableRegionState,
	policy: Extract<RegionCollapsePolicy, { kind: "collapsible" }>,
	restoreSizeOverride?: number,
): void {
	if (policy.expansion.kind === "expanded") {
		policy.expansion = {
			kind: "collapsed",
			restoreSize: restoreSizeOverride ?? state.sizeValue.getValue(),
		};
	}
	state.sizeValue.setValue(policy.collapsedSize);
}

export function applyRegionSizeUpdate({
	state,
	nextSize,
	allowSnapCollapse,
	restoreSizeOnCollapse,
}: {
	state: ResizableRegionState;
	nextSize: number;
	allowSnapCollapse: boolean;
	restoreSizeOnCollapse?: number;
}): void {
	const policy = state.collapse;
	if (policy.kind === "collapsible") {
		const threshold = allowSnapCollapse
			? policy.collapsedSize +
				(state.minimumSize - policy.collapsedSize) / 2
			: policy.collapsedSize;
		if (nextSize <= threshold) {
			collapseRegion(state, policy, restoreSizeOnCollapse);
			return;
		}
	}
	expandRegion(state, nextSize);
}

export function deriveKeyboardStep({
	state,
	isCoarse,
}: {
	state: ResizableRegionState;
	isCoarse: boolean;
}): number {
	if (
		Number.isFinite(state.maximumSize) &&
		state.maximumSize > state.minimumSize
	) {
		const span = state.maximumSize - state.minimumSize;
		const fraction = isCoarse
			? KEYBOARD_STEPS.coarseFraction
			: KEYBOARD_STEPS.fineFraction;
		return Math.max(1, span * fraction);
	}
	return isCoarse
		? KEYBOARD_STEPS.unboundedCoarsePixels
		: KEYBOARD_STEPS.unboundedFinePixels;
}

export function stepRegionByKeyboard({
	state,
	signedStep,
}: {
	state: ResizableRegionState;
	signedStep: number;
}): void {
	if (
		state.collapse.kind === "collapsible" &&
		state.collapse.expansion.kind === "collapsed" &&
		signedStep <= 0
	) {
		return;
	}
	expandRegion(state, state.sizeValue.getValue() + signedStep);
}

export function jumpRegionToMinimum(state: ResizableRegionState): void {
	if (state.collapse.kind === "collapsible") {
		collapseRegion(state, state.collapse);
	} else {
		state.sizeValue.setValue(state.minimumSize);
	}
}

export function jumpRegionToMaximum(state: ResizableRegionState): void {
	if (Number.isFinite(state.maximumSize)) {
		expandRegion(state, state.maximumSize);
	} else if (
		state.collapse.kind === "collapsible" &&
		state.collapse.expansion.kind === "collapsed"
	) {
		expandRegion(state, state.collapse.expansion.restoreSize);
	}
}

export function toggleRegionCollapse(state: ResizableRegionState): boolean {
	const policy = state.collapse;
	if (policy.kind === "fixed") {
		return false;
	}
	if (policy.expansion.kind === "collapsed") {
		expandRegion(state, policy.expansion.restoreSize);
	} else {
		collapseRegion(state, policy);
	}
	return true;
}

export function toggleIntersectionCollapse(
	states: ReadonlyArray<ResizableRegionState>,
): boolean {
	const collapsibleStates = states.filter(
		(
			state,
		): state is ResizableRegionState & {
			collapse: Extract<RegionCollapsePolicy, { kind: "collapsible" }>;
		} => state.collapse.kind === "collapsible",
	);
	if (collapsibleStates.length === 0) {
		return false;
	}
	const hasCollapsedRegion = collapsibleStates.some(
		(state) => state.collapse.expansion.kind === "collapsed",
	);
	if (hasCollapsedRegion) {
		for (const state of collapsibleStates) {
			if (state.collapse.expansion.kind === "collapsed") {
				toggleRegionCollapse(state);
			}
		}
		return true;
	}
	for (const state of collapsibleStates) {
		toggleRegionCollapse(state);
	}
	return true;
}

export function deriveAriaValueNow({
	state,
	size,
}: {
	state: ResizableRegionState;
	size: number;
}): number {
	const lowerBound =
		state.collapse.kind === "collapsible"
			? state.collapse.collapsedSize
			: state.minimumSize;
	if (Number.isFinite(state.maximumSize)) {
		const span = state.maximumSize - lowerBound;
		if (span <= 0) {
			return 0;
		}
		return clamp({
			value: Math.round(((size - lowerBound) / span) * 100),
			minimum: 0,
			maximum: 100,
		});
	}
	const offset = Math.max(0, size - lowerBound);
	if (offset === 0) {
		return 0;
	}
	const scale = Math.max(100, state.minimumSize);
	return clamp({
		value: Math.round(100 / (1 + scale / offset)),
		minimum: 1,
		maximum: 99,
	});
}

function parseAppearance(appearance: {
	handleSize: number;
	grabAreaExtension: number;
}): Result.Result<void, ResizeConfigError> {
	if (!Number.isFinite(appearance.handleSize) || appearance.handleSize <= 0) {
		return Result.fail({
			kind: "invalid-option",
			option: "handleSize",
			value: appearance.handleSize,
		});
	}

	if (
		!Number.isFinite(appearance.grabAreaExtension) ||
		appearance.grabAreaExtension < 0
	) {
		return Result.fail({
			kind: "invalid-option",
			option: "grabAreaExtension",
			value: appearance.grabAreaExtension,
		});
	}
	return Result.succeed(undefined);
}

/**
 * Creates a resize group without starting timers. Pointer interactions and
 * mounted handles own event listeners and hover timers. The application chooses
 * bounds, geometry, hover delay, cursor behavior, and appearance. Numeric
 * configuration failures return ResizeConfigError. Appearance defaults are
 * copied at creation; later mutation of the supplied options does not change
 * the group or subsequently created regions.
 */
export function createResizeGroup(
	options: ResizeGroupOptions,
): Result.Result<ResizeGroup, ResizeConfigError> {
	const appearanceResult = parseAppearance(options);
	if (Result.isFailure(appearanceResult)) {
		return Result.fail(appearanceResult.failure);
	}

	if (
		!Number.isFinite(options.hoverDelayMillis) ||
		options.hoverDelayMillis < 0 ||
		options.hoverDelayMillis > MAX_TIMER_MILLIS
	) {
		return Result.fail({
			kind: "invalid-option",
			option: "hoverDelayMillis",
			value: options.hoverDelayMillis,
		});
	}
	const groupAppearance: ResizeAppearance = {
		handleSize: options.handleSize,
		grabAreaExtension: options.grabAreaExtension,
		shouldSetCursorStyle: options.shouldSetCursorStyle,
		hoverStyle: { ...options.hoverStyle },
		dragStyle: { ...options.dragStyle },
	};

	const activeTargetValue = createResizeValue<InteractionTarget | null>(null);
	const hoveredTargetValue = createResizeValue<InteractionTarget | null>(
		null,
	);
	let hover: HoverState = { kind: "none" };
	let drag: DragOwnership = { kind: "idle" };

	const groupState: ResizeGroupState = {
		hoverDelayMillis: options.hoverDelayMillis,
		activeTargetValue,
		hoveredTargetValue,
		getHover: () => hover,
		setHover: (nextHover) => {
			hover = nextHover;
			hoveredTargetValue.setValue(
				nextHover.kind === "visible" || nextHover.kind === "replacing"
					? nextHover.target
					: null,
			);
		},
		getDrag: () => drag,
		setDrag: (nextDrag) => {
			drag = nextDrag;
			activeTargetValue.setValue(
				nextDrag.kind === "dragging" ? nextDrag.drag.target : null,
			);
		},
	};

	const group: ResizeGroup = {
		createResizableRegion(regionOptions) {
			if (!Number.isFinite(regionOptions.initialSize)) {
				return Result.fail({
					kind: "invalid-option",
					option: "initialSize",
					value: regionOptions.initialSize,
				});
			}
			if (
				!Number.isFinite(regionOptions.minimumSize) ||
				regionOptions.minimumSize < 0
			) {
				return Result.fail({
					kind: "invalid-option",
					option: "minimumSize",
					value: regionOptions.minimumSize,
				});
			}
			if (
				Number.isNaN(regionOptions.maximumSize) ||
				regionOptions.maximumSize < regionOptions.minimumSize
			) {
				return Result.fail({
					kind: "invalid-option",
					option: "maximumSize",
					value: regionOptions.maximumSize,
				});
			}
			const collapseOption: ResizableRegionCollapseOption =
				regionOptions.collapse ?? { kind: "fixed" };
			if (
				collapseOption.kind === "collapsible" &&
				(!Number.isFinite(collapseOption.collapsedSize) ||
					collapseOption.collapsedSize < 0 ||
					collapseOption.collapsedSize >= regionOptions.minimumSize)
			) {
				return Result.fail({
					kind: "invalid-option",
					option: "collapsedSize",
					value: collapseOption.collapsedSize,
				});
			}

			const appearance: ResizeAppearance = {
				handleSize:
					regionOptions.handleSize ?? groupAppearance.handleSize,
				grabAreaExtension:
					regionOptions.grabAreaExtension ??
					groupAppearance.grabAreaExtension,
				shouldSetCursorStyle:
					regionOptions.shouldSetCursorStyle ??
					groupAppearance.shouldSetCursorStyle,
				hoverStyle: {
					...groupAppearance.hoverStyle,
					...regionOptions.hoverStyle,
				},
				dragStyle: {
					...groupAppearance.dragStyle,
					...regionOptions.dragStyle,
				},
			};

			const parsed = parseAppearance(appearance);
			if (Result.isFailure(parsed)) {
				return Result.fail(parsed.failure);
			}

			const expandedInitialSize = clamp({
				value: regionOptions.initialSize,
				minimum: regionOptions.minimumSize,
				maximum: regionOptions.maximumSize,
			});
			const startsCollapsed =
				collapseOption.kind === "collapsible" &&
				regionOptions.initialSize <= collapseOption.collapsedSize;
			const initialSize =
				collapseOption.kind === "collapsible" && startsCollapsed
					? collapseOption.collapsedSize
					: expandedInitialSize;
			const collapse: RegionCollapsePolicy =
				collapseOption.kind === "collapsible"
					? {
							kind: "collapsible",
							collapsedSize: collapseOption.collapsedSize,
							expansion: startsCollapsed
								? {
										kind: "collapsed",
										restoreSize: expandedInitialSize,
									}
								: { kind: "expanded" },
						}
					: { kind: "fixed" };

			const region = Object.freeze({
				edge: regionOptions.edge,
			}) as ResizableRegionDef;

			resizableRegionStates.set(region, {
				group,
				sizeValue: createResizeValue(initialSize),
				edge: regionOptions.edge,
				minimumSize: regionOptions.minimumSize,
				maximumSize: regionOptions.maximumSize,
				collapse,
				cursor: testEdgeIsHorizontal(regionOptions.edge)
					? RESIZER_DOM.cursors.horizontal
					: RESIZER_DOM.cursors.vertical,
				...appearance,
			});

			return Result.succeed(region);
		},
	};

	resizeGroupStates.set(group, groupState);

	return Result.succeed(group);
}
