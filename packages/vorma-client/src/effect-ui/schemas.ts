import * as Schema from "effect/Schema";
import type * as Component from "effect/ui/Component";
import type * as Html from "effect/ui/html/Html";
import type * as View from "effect/ui/View";
import type { AppContract, RuntimeApp } from "../engine/generated-types.ts";
import type {
	NavTarget,
	ErrorViewPattern,
	ViewPattern,
} from "../engine/public-client.ts";
import type { LinkBehaviorProps } from "../engine/ui-adapter-shared/link.ts";
import type {
	ChildErrorProps,
	DefaultErrorProps,
	ErrorViewProps,
	ClientLoaderFn,
	NoClientLoader,
	NotFoundClientLoaderFn,
	NotFoundViewDef as GenericNotFoundViewDef,
	NotFoundViewOptions as GenericNotFoundViewOptions,
	NotFoundViewProps as GenericNotFoundViewProps,
	ViewDef as GenericViewDef,
	ViewOptions as GenericViewOptions,
	ViewProps as GenericViewProps,
} from "../ui-adapter/index.ts";
import type { EFFECT_UI_CONTRACT } from "./contract.ts";

/** Slot name declared by Effect UI layout views to render their matched child route. */
export type OutletSlotName = typeof EFFECT_UI_CONTRACT.slotNames.outlet;

/**
 * Wraps a TypeScript type as an Effect `Schema.Codec` backed by `Schema.Any`.
 * Values compare by identity and are passed through without runtime parsing.
 */
export function opaqueSchema<Value>(): Schema.Codec<Value, unknown> {
	return Schema.Any as unknown as Schema.Codec<Value, unknown>;
}

/**
 * Props received by an Effect UI view component for `Pattern` and its
 * `ClientOutput`. Omit the output type only without a client loader. An explicit
 * `undefined` or `never` still describes a loader. Layouts place `h.slots.outlet` where their matched child
 * should render. Stateful layouts declare the slot with `slots: ["outlet"]`.
 */
export type ViewProps<
	App extends AppContract,
	Pattern extends ViewPattern<App> = ViewPattern<App>,
	ClientOutput = NoClientLoader,
> = Pattern extends string
	? Omit<GenericViewProps<App, Pattern, ClientOutput, never>, "Outlet">
	: never;

/** Props received by an Effect UI dedicated not-found view component. */
export type NotFoundViewProps<
	App extends AppContract,
	ClientOutput = undefined,
> = Omit<GenericNotFoundViewProps<App, ClientOutput, never>, "Outlet">;

export type { DefaultErrorProps };

/**
 * Effect UI component accepted as a route view. Layouts declare
 * `slots: ["outlet"]`; leaf views omit `slots`.
 *
 * Checked contravariantly on `Props` (through `init`) so components with
 * narrower prop schemas or wider optional fields compose cleanly with
 * `createView`'s generic inference while still rejecting incompatible props.
 */
export type EffectUiViewComponent<Props, R = unknown> = {
	readonly [Component.TypeId]: {
		readonly _R: (_: never) => R;
	};
	/** Underlying Effect UI component definition metadata, including declared slots. */
	readonly definition: Component.Definition.Any;
	/** Component initialization function receiving the route view props. */
	readonly init: (props: Props) => unknown;
};

/** A pure HTML view reads the current props and explicitly places any child outlet. */
export type ReadOnlyViewFn<
	Props,
	Slot extends OutletSlotName = never,
	R = unknown,
> = (
	h: View.WithTags<never, Props, Html.Elements> & Component.SlotHelpers<Slot>,
) => View.Content<never, R>;

/** Route input for a stateful Effect UI component or a read-only view. */
export type EffectUiRouteComponent<Props> =
	| EffectUiViewComponent<Props>
	| ReadOnlyViewFn<Props, OutletSlotName>;

/** Renders an application-defined error boundary with a component or a pure HTML view. */
export type EffectUiErrorComponent<Props, R = unknown> =
	| EffectUiViewComponent<Props, R>
	| ReadOnlyViewFn<Props, never, R>;

/** Runtime-erased Effect UI component stored inside a `ViewDef` or UI adapter context. */
export type EffectUiRuntimeComponent = Component.Mountable<
	unknown,
	unknown,
	unknown,
	never
>;

/**
 * Typed `props` schema helper for an Effect UI route view component.
 *
 * Pass the route pattern to infer `params`, `input`, and `serverOutput` from
 * `vorma.gen.ts` (ready output on `"blocking"` routes, `LayerDataState` on
 * `"immediate"` routes with a server loader, or `undefined` on client-only
 * routes). When the view defines a `clientLoader`, pass that function as the
 * second argument to infer `clientOutput` automatically (also wrapped in
 * `LayerDataState` on `"immediate"` routes), or specify `ClientOutput` as an
 * explicit type parameter. Every route props object also includes `scope` and
 * `retainResource`.
 */
export function viewPropsSchema<
	const Pattern extends ViewPattern<RuntimeApp>,
	ClientOutput = NoClientLoader,
>(
	pattern: Pattern,
	clientLoaderFn?: ClientLoaderFn<RuntimeApp, NoInfer<Pattern>, ClientOutput>,
): Schema.Codec<ViewProps<RuntimeApp, Pattern, ClientOutput>, unknown>;
export function viewPropsSchema(): Schema.Codec<unknown, unknown> {
	return opaqueSchema<unknown>();
}

/** Typed `props` schema helper for an Effect UI dedicated not-found view component. */
export function notFoundViewPropsSchema<ClientOutput = undefined>(
	clientLoaderFn?: NotFoundClientLoaderFn<RuntimeApp, ClientOutput>,
): Schema.Codec<NotFoundViewProps<RuntimeApp, ClientOutput>, unknown>;
export function notFoundViewPropsSchema(): Schema.Codec<unknown, unknown> {
	return opaqueSchema<unknown>();
}

/** Options accepted by `@vorma/client/effect-ui`'s `createNotFoundView`. */
export type NotFoundViewOptions<App extends AppContract> =
	GenericNotFoundViewOptions<App>;

/** An Effect UI dedicated not-found view definition read by `vorma-build` and `@vorma/client`. */
export type NotFoundViewDef<
	App extends AppContract,
	ClientOutput = undefined,
> = GenericNotFoundViewDef<App, ClientOutput, EffectUiRuntimeComponent>;

/** Typed `props` schema helper for a route's error component. */
export function errorViewPropsSchema<
	const Pattern extends ErrorViewPattern<RuntimeApp>,
>(pattern: Pattern): Schema.Codec<ErrorViewProps<RuntimeApp, Pattern>, unknown>;
export function errorViewPropsSchema(): Schema.Codec<unknown, unknown> {
	return opaqueSchema<unknown>();
}

/** Typed props for a layout's descendant error component. */
export function childErrorPropsSchema(): Schema.Codec<
	ChildErrorProps,
	unknown
> {
	return opaqueSchema<ChildErrorProps>();
}

/** Typed `props` schema helper for `defaultErrorComponent`. */
export function defaultErrorPropsSchema(): Schema.Codec<
	DefaultErrorProps<RuntimeApp>,
	unknown
> {
	return opaqueSchema<DefaultErrorProps<RuntimeApp>>();
}

/** Options accepted by `@vorma/client/effect-ui`'s `createView`. */
export type ViewOptions<
	App extends AppContract,
	Pattern extends ViewPattern<App> = ViewPattern<App>,
> = GenericViewOptions<App, Pattern> & {
	/** Renders descendant failures in the outlet after closer error components fail or are absent. */
	readonly childErrorComponent?: EffectUiErrorComponent<ChildErrorProps>;
};

/**
 * An Effect UI view definition read by `vorma-build` and `@vorma/client`.
 *
 * @vormaViewDef The build identifies view definitions through this declaration.
 */
export type ViewDef<
	App extends AppContract,
	Pattern extends ViewPattern<App>,
	ClientOutput,
> = GenericViewDef<App, Pattern, ClientOutput, EffectUiRuntimeComponent>;

/** Default HTML attributes optionally shared across every `Link` through `defaultLinkProps`. */
export type LinkDefaultHtmlProps = {
	/** Default CSS class token or token array applied to every `Link` anchor. */
	readonly class?:
		| Html.ClassToken
		| ReadonlyArray<Html.ClassToken>
		| undefined;
	/** Default inline styles applied via CSSOM without writing an inline `style` attribute. */
	readonly style?: Html.Style | undefined;
	/** Default HTML `target` attribute applied to every `Link` anchor. */
	readonly target?: string | undefined;
	/** Default HTML `rel` attribute applied to every `Link` anchor. */
	readonly rel?: string | undefined;
	/** Additional default HTML attributes applied to every `Link` anchor. */
	readonly attrs?:
		| Readonly<Record<string, string | boolean | number | undefined>>
		| undefined;
};

/** Default props shared by every `Link`; props or attributes on an individual `Link` take precedence. */
export type DefaultLinkProps = Partial<
	LinkBehaviorProps & LinkDefaultHtmlProps
>;

/** Props accepted by the headless Effect UI `Link` component. */
export type LinkProps<App extends AppContract> = NavTarget<App> &
	LinkBehaviorProps & {
		/** Optional explicit `aria-current` override when active. */
		readonly "aria-current"?: Html.AriaAttributes["aria-current"];
	};
