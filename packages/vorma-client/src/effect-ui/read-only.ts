import * as Schema from "effect/Schema";
import * as Component from "effect/ui/Component";
import * as Html from "effect/ui/html/Html";
import { EFFECT_UI_CONTRACT } from "./contract.ts";
import { opaqueSchema } from "./schemas.ts";
import type {
	EffectUiErrorComponent,
	EffectUiViewComponent,
	OutletSlotName,
	ReadOnlyViewFn,
} from "./schemas.ts";

function makeReadOnlyComponent<Props, Slot extends OutletSlotName>(
	renderFn: ReadOnlyViewFn<Props, Slot>,
	slots: ReadonlyArray<Slot>,
) {
	return Html.component({
		name: EFFECT_UI_CONTRACT.componentNames.readOnlyView,
		props: opaqueSchema<Props>(),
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
) {
	return typeof input === "function" && !Component.isComponent(input)
		? makeReadOnlyComponent(input, [EFFECT_UI_CONTRACT.slotNames.outlet])
		: input;
}

// A route boundary that uses the application's fallback must retain the same
// component identity so that the UI adapter can recognize that boundary.
const errorComponents = new WeakMap<object, EffectUiViewComponent<never>>();

export function errorComponent<Props>(input: EffectUiErrorComponent<Props>) {
	if (typeof input !== "function" || Component.isComponent(input)) {
		return input;
	}
	const existing = errorComponents.get(input);
	if (existing !== undefined) {
		return existing;
	}
	const component = makeReadOnlyComponent(input, []);
	errorComponents.set(input, component);
	return component;
}
