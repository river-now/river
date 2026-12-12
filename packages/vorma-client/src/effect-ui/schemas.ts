import * as Schema from "effect/Schema";
import type * as Component from "effect/ui/Component";
import type * as Html from "effect/ui/html/Html";
import type * as View from "effect/ui/View";
import type {
	BeforeLeaveFn,
	BeforePageCommitFn,
	ChildErrorProps,
	ErrorViewProps,
	ClientLoaderFn,
	NotFoundClientLoaderFn,
	NotFoundViewDef as GenericNotFoundViewDef,
	NotFoundViewOptions as GenericNotFoundViewOptions,
	NotFoundViewProps as GenericNotFoundViewProps,
	PageError,
	ViewDef as GenericViewDef,
	ViewProps as GenericViewProps,
} from "../adapter/index.ts";
import type { LinkBehaviorProps } from "../engine/adapter-shared/link.ts";
import type {
	NavTarget,
	ErrorViewDeclaredErrorOf,
	ErrorViewPattern,
	ViewPattern,
} from "../engine/public-client.ts";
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
 * `ClientOutput`. Layouts place `h.slots.outlet` where their matched child
 * should render. Stateful layouts declare the slot with `slots: ["outlet"]`.
 */
export type ViewProps<
	Pattern extends ViewPattern = ViewPattern,
	ClientOutput = undefined,
	HasClientLoader extends boolean = [ClientOutput] extends [undefined]
		? false
		: true,
> = Omit<
	GenericViewProps<Pattern, ClientOutput, never, HasClientLoader>,
	"Outlet"
>;

/** Props received by an Effect UI dedicated not-found view component. */
export type NotFoundViewProps<ClientOutput = undefined> = Omit<
	GenericNotFoundViewProps<ClientOutput, never>,
	"Outlet"
>;

/** Props received by the root `defaultErrorComponent`. */
export type DefaultErrorProps = {
	/** Committed page or boot error rendered by the default error screen. */
	readonly error: PageError<ErrorViewDeclaredErrorOf<ErrorViewPattern>>;
};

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

/** Runtime-erased Effect UI component stored inside a `ViewDef` or adapter context. */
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
	const Pattern extends ViewPattern,
	ClientOutput,
>(
	_pattern: Pattern,
	_clientLoaderFn: ClientLoaderFn<NoInfer<Pattern>, ClientOutput>,
): Schema.Codec<ViewProps<Pattern, ClientOutput, true>, unknown>;
export function viewPropsSchema<
	const Pattern extends ViewPattern,
	ClientOutput = undefined,
>(
	_pattern: Pattern,
): Schema.Codec<
	ViewProps<
		Pattern,
		ClientOutput,
		[ClientOutput] extends [undefined] ? false : true
	>,
	unknown
>;
export function viewPropsSchema(
	_pattern: ViewPattern,
	_clientLoaderFn?: ClientLoaderFn<any, any>,
): Schema.Codec<ViewProps<any, any, any>, unknown> {
	return opaqueSchema<ViewProps<any, any, any>>();
}

/** Typed `props` schema helper for an Effect UI dedicated not-found view component. */
export function notFoundViewPropsSchema<ClientOutput = undefined>(
	_clientLoaderFn?: NotFoundClientLoaderFn<ClientOutput>,
): Schema.Codec<NotFoundViewProps<ClientOutput>, unknown> {
	return opaqueSchema<NotFoundViewProps<ClientOutput>>();
}

/** Options accepted by `@vorma/client/effect-ui`'s `createNotFoundView`. */
export type NotFoundViewOptions = GenericNotFoundViewOptions;

/** An Effect UI dedicated not-found view definition read by `vorma-build` and `@vorma/client`. */
export type NotFoundViewDef<ClientOutput = undefined> = GenericNotFoundViewDef<
	ClientOutput,
	EffectUiRuntimeComponent
>;

/** Typed `props` schema helper for a route's error component. */
export function errorViewPropsSchema<const Pattern extends ErrorViewPattern>(
	_pattern: Pattern,
): Schema.Codec<ErrorViewProps<Pattern>, unknown> {
	return opaqueSchema<ErrorViewProps<Pattern>>();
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
	DefaultErrorProps,
	unknown
> {
	return opaqueSchema<DefaultErrorProps>();
}

/** Options accepted by `@vorma/client/effect-ui`'s `createView`. */
export type ViewOptions<Pattern extends ViewPattern = ViewPattern> = {
	/** Route pattern owned by this view definition. */
	readonly pattern: Pattern;
	/** Renders descendant failures in the outlet after closer error components fail or are absent. */
	readonly childErrorComponent?: EffectUiErrorComponent<ChildErrorProps>;
	/** Optional guard invoked before navigating away from this view. */
	readonly beforeLeave?: BeforeLeaveFn;
	/** Optional hook invoked before committing a prepared destination page while this view is mounted. */
	readonly beforePageCommit?: BeforePageCommitFn;
	/**
	 * Opts this view position into fresh layer retention for up to this many
	 * milliseconds. Blocking full-destination fast-paths retain a route chain
	 * when every position declares `staleTimeMillis` (using the minimum across
	 * the chain); individual layers are retained independently regardless of
	 * ancestor opt-in.
	 */
	readonly staleTimeMillis?: number;
	/**
	 * Keeps stale outputs for this view position in the unified route cache for
	 * up to this many milliseconds after `staleTimeMillis` expires so immediate
	 * revisits can render stale-while-revalidate data synchronously at `t = 0 ms`.
	 */
	readonly retainTimeMillis?: number;
};

/**
 * An Effect UI view definition read by `vorma-build` and `@vorma/client`.
 *
 * @vormaViewDef The build identifies view definitions through this declaration.
 */
export type ViewDef<Pattern extends ViewPattern, ClientOutput> = GenericViewDef<
	Pattern,
	ClientOutput,
	EffectUiRuntimeComponent
>;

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
export type LinkProps = NavTarget &
	LinkBehaviorProps & {
		/** Optional explicit `aria-current` override when active. */
		readonly "aria-current"?: Html.AriaAttributes["aria-current"];
	};
