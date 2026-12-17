import * as Schema from "effect/Schema";
import * as Component from "effect/ui/Component";
import * as Html from "effect/ui/html/Html";
import { LIVE_VIEWS } from "../protocol/contract.ts";
import type { ChildErrorProps } from "../ui-adapter/index.ts";
import { EFFECT_UI_CONTRACT } from "./contract.ts";
import { childErrorPropsSchema, mountedPropsSchema } from "./schemas.ts";
import type {
	MountedViewProps,
	EffectUiErrorComponent,
	EffectUiViewComponent,
	OutletSlotName,
	ReadOnlyViewFn,
} from "./schemas.ts";

function makeReadOnlyComponent<Props, Slot extends OutletSlotName>(
	renderFn: ReadOnlyViewFn<Props, Slot>,
	slots: ReadonlyArray<Slot>,
	props: Schema.Codec<Props, unknown>,
) {
	return Html.component({
		name: EFFECT_UI_CONTRACT.componentNames.readOnlyView,
		props,
		model: Schema.Void,
		message: Schema.Never,
		slots,
	}).make({
		init: () => undefined,
		update: ($) => $.model,
		view: renderFn,
	});
}

export function routeComponent<Props>(
	input: EffectUiViewComponent<Props> | ReadOnlyViewFn<Props, OutletSlotName>,
): Component.Any;
export function routeComponent(
	input:
		| EffectUiViewComponent<MountedViewProps>
		| ReadOnlyViewFn<MountedViewProps, OutletSlotName>,
) {
	if (Component.isComponent(input)) {
		if (
			input.definition.slots.some(
				(slot) => slot !== EFFECT_UI_CONTRACT.slotNames.outlet,
			)
		) {
			throw new TypeError(
				"A route component can only declare the outlet slot.",
			);
		}
		return input;
	}
	if (typeof input !== "function") {
		throw new TypeError(
			"A route needs an Effect UI component or read-only view.",
		);
	}
	const component = makeReadOnlyComponent(
		input,
		[EFFECT_UI_CONTRACT.slotNames.outlet],
		mountedPropsSchema(),
	);
	liveLayouts?.renderers.set(component, input);
	return component;
}

// A route boundary that uses the application's fallback must retain the same
// component identity so that the UI adapter can recognize that boundary.
const errorComponents = new WeakMap<object, Component.Any>();

export function errorComponent<Props extends ChildErrorProps>(
	input: EffectUiErrorComponent<Props>,
): Component.Any;
export function errorComponent(input: EffectUiErrorComponent<ChildErrorProps>) {
	if (Component.isComponent(input)) {
		if (input.definition.slots.length !== 0) {
			throw new TypeError(
				"An error component cannot declare child slots.",
			);
		}
		return input;
	}
	if (typeof input !== "function") {
		throw new TypeError(
			"A route needs an Effect UI component or read-only view.",
		);
	}
	const existing = errorComponents.get(input);
	if (existing !== undefined) {
		return existing;
	}
	const component = makeReadOnlyComponent(input, [], childErrorPropsSchema());
	errorComponents.set(input, component);
	return component;
}

// A pure layout has no state of its own. Dispatch through its committed
// props so changing the layout function never tears down a child tree.
// Different roots and pending navigations can reference different versions.
const liveLayouts = LIVE_VIEWS ? makeLiveLayouts() : undefined;
function makeLiveLayouts() {
	type Render = ReadOnlyViewFn<MountedViewProps, OutletSlotName>;
	const renderedByProps = new WeakMap<MountedViewProps, Render>();
	return {
		renderers: new WeakMap<object, Render>(),
		renderedByProps,
		layout: makeReadOnlyComponent<MountedViewProps, OutletSlotName>(
			(h) => renderedByProps.get(h.props)!(h),
			[EFFECT_UI_CONTRACT.slotNames.outlet],
			mountedPropsSchema(),
		),
	};
}

export function layoutForProps<ComponentType extends object>(
	component: ComponentType,
	props: MountedViewProps,
) {
	if (liveLayouts === undefined) {
		return component;
	}
	const renderFn = liveLayouts.renderers.get(component);
	if (renderFn === undefined) {
		return component;
	}
	liveLayouts.renderedByProps.set(props, renderFn);
	return liveLayouts.layout;
}
