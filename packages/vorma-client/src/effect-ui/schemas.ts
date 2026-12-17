import * as Equal from "effect/Equal";
import * as Schema from "effect/Schema";
import type * as Component from "effect/ui/Component";
import type * as Html from "effect/ui/html/Html";
import type * as View from "effect/ui/View";
import type { LinkBehaviorProps } from "../browser/link.ts";
import type { AppContract, RuntimeApp } from "../engine/generated-types.ts";
import type {
	NavTarget,
	PagePattern,
	ErrorViewPattern,
	ViewPattern,
} from "../engine/public-client.ts";
import { PATTERN_PROTOCOL } from "../protocol/contract.ts";
import type {
	ChildErrorProps,
	RouteEntry,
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
import { EFFECT_UI_CONTRACT } from "./contract.ts";

/** Slot name declared by Effect UI layout views to render their matched child route. */
export type OutletSlotName = typeof EFFECT_UI_CONTRACT.slotNames.outlet;

// Route props contain a live scope and a retain function. Their identity
// follows the committed entry. Never hash the resource graph or reconstruct
// capabilities from a log, even for structurally identical route data.
export class MountedViewProps {
	readonly pattern;
	readonly params;
	readonly splatValues;
	readonly input;
	readonly serverOutput;
	readonly clientOutput;
	readonly scope;
	readonly retainResource;
	constructor(entry: RouteEntry) {
		this.pattern = entry.pattern;
		this.params = entry.params;
		this.splatValues = entry.splatValues;
		this.input = entry.input;
		this.serverOutput = entry.serverOutput;
		this.clientOutput = entry.clientOutput;
		this.scope = entry.scope;
		this.retainResource = entry.retainResource;
		Equal.byReferenceUnsafe(this);
	}
}

export function mountedPropsSchema(pattern?: string) {
	return Schema.declare<MountedViewProps>(
		(props): props is MountedViewProps => {
			return (
				props instanceof MountedViewProps &&
				(pattern === undefined || props.pattern === pattern)
			);
		},
		{ toEquivalence: () => Object.is },
	);
}

const optionalBoolean = Schema.optional(Schema.Boolean);
export const navOptionsFields = {
	replace: optionalBoolean,
	scrollToTop: optionalBoolean,
	scrollToHash: optionalBoolean,
	skipWorkIndicator: optionalBoolean,
	forceServerPreparation: optionalBoolean,
	historyState: Schema.optional(Schema.Unknown),
};

export const pathFields = {
	pattern: Schema.String,
	params: Schema.optional(Schema.Record(Schema.String, Schema.String)),
	splatValues: Schema.optional(Schema.Array(Schema.String)),
	input: Schema.optional(Schema.Unknown),
};

const forbidden = Schema.optionalKey(Schema.Never);
const hrefTarget = {
	href: Schema.String,
	pattern: forbidden,
	params: forbidden,
	splatValues: forbidden,
	hash: forbidden,
	input: forbidden,
};
const pageTarget = {
	...pathFields,
	hash: Schema.optional(Schema.String),
	href: forbidden,
};

export const NavigationTarget = Schema.Union([
	Schema.Struct(hrefTarget),
	Schema.Struct(pageTarget),
]);

export const NavigationRequest = Schema.Union([
	Schema.Struct({ ...hrefTarget, ...navOptionsFields }),
	Schema.Struct({ ...pageTarget, ...navOptionsFields }),
]);

const browserFailureFields = {
	status: Schema.Number,
	clientMsg: Schema.String,
	cause: Schema.Unknown,
};

const ErrorProps = Schema.Struct({
	error: Schema.Union([
		Schema.Struct({
			kind: Schema.Literal("declared-error"),
			status: Schema.Number,
			declaredError: Schema.Unknown,
		}),
		Schema.Struct({
			kind: Schema.Literal("rejection"),
			status: Schema.Number,
			clientMsg: Schema.String,
		}),
		Schema.Struct({
			kind: Schema.Literal("undeclared-failure"),
			status: Schema.Number,
		}),
		Schema.Struct({
			kind: Schema.Literal("client-loader-failure"),
			pattern: Schema.String,
			...browserFailureFields,
		}),
		Schema.Struct({
			kind: Schema.Literal("render-failure"),
			pattern: Schema.UndefinedOr(Schema.String),
			...browserFailureFields,
		}),
		Schema.Struct({
			kind: Schema.Literal("transport-failure"),
			pattern: Schema.UndefinedOr(Schema.String),
			...browserFailureFields,
		}),
	]),
});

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
export type EffectUiViewComponent<
	Props,
	R = unknown,
> = Component.Mountable.Any &
	Pick<Component.Mountable.Members<Props, unknown, R>, "init">;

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
export type EffectUiRuntimeComponent = Component.Any;

/**
 * Typed `props` schema helper for an Effect UI route view component.
 *
 * Pass the route pattern to infer `params`, `input`, and `serverOutput` from
 * `vorma.gen.app.ts` (ready output on `"blocking"` routes, `LayerDataState` on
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
export function viewPropsSchema(
	pattern: string,
): Schema.Codec<unknown, unknown> {
	return mountedPropsSchema(pattern);
}

/** Typed `props` schema helper for an Effect UI dedicated not-found view component. */
export function notFoundViewPropsSchema<ClientOutput = undefined>(
	clientLoaderFn?: NotFoundClientLoaderFn<RuntimeApp, ClientOutput>,
): Schema.Codec<NotFoundViewProps<RuntimeApp, ClientOutput>, unknown>;
export function notFoundViewPropsSchema(): Schema.Codec<unknown, unknown> {
	return mountedPropsSchema(PATTERN_PROTOCOL.notFoundPattern);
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
	return ErrorProps;
}

/** Typed props for a layout's descendant error component. */
export function childErrorPropsSchema(): Schema.Codec<
	ChildErrorProps,
	unknown
> {
	return ErrorProps;
}

/** Typed `props` schema helper for `defaultErrorComponent`. */
export function defaultErrorPropsSchema(): Schema.Codec<
	DefaultErrorProps<RuntimeApp>,
	unknown
> {
	return ErrorProps;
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
		| (Readonly<Record<string, string | boolean | number | undefined>> &
				Html.AriaAttributes &
				Pick<Html.Attributes, "role"> & {
					readonly style?: never;
					readonly href?: never;
				})
		| undefined;
};

export function checkDefaultLinkAttrs(
	defaults: LinkDefaultHtmlProps | undefined,
) {
	for (const name of Object.keys(defaults?.attrs ?? {})) {
		const lower = name.toLowerCase();
		if (
			lower === EFFECT_UI_CONTRACT.attrs.style ||
			lower === EFFECT_UI_CONTRACT.attrs.href
		) {
			throw new TypeError(
				`Link owns ${name}. Supply the destination with to and dynamic styles with style.`,
			);
		}
	}
}

/** Each `Link` inherits these defaults for omitted and explicitly undefined props. */
export type DefaultLinkProps = Partial<
	LinkBehaviorProps & LinkDefaultHtmlProps
>;

/** Props accepted by the headless Effect UI `Link` component. */
export type LinkProps<
	App extends AppContract,
	Pattern extends PagePattern<App> = PagePattern<App>,
> = LinkBehaviorProps & {
	/** A typed page or a raw href. The target can be forwarded intact. */
	readonly to: NavTarget<App, Pattern>;
	/** CSSOM overrides in declaration order. Undefined inherits a default. Use false or null to clear it. */
	readonly style?: Html.Style | undefined;
	/** Optional explicit `aria-current` override when active. */
	readonly [EFFECT_UI_CONTRACT.attrs
		.ariaCurrent]?: Html.AriaAttributes[typeof EFFECT_UI_CONTRACT.attrs.ariaCurrent];
};
