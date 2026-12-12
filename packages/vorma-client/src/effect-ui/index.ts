/**
 * `@vorma/client/effect-ui` provides the Effect UI adapter: mounting the root
 * outlet without Effect UI's router, nesting routes through `h.slots.outlet`,
 * sharing reactive Vorma state through `UiAtom`, providing the headless
 * navigation `Link`, and exposing Effect-native Commands and Subscriptions. Import all
 * renderer-neutral Vorma utilities and types from `@vorma/client`.
 * Applications must declare `effect` 4.2 or later.
 */

import { brandRendererNeutralView, defineErrorView } from "../adapter/index.ts";
import type {
	ChildErrorProps,
	ErrorViewProps,
	ClientLoaderFn,
	NotFoundClientLoaderFn,
} from "../adapter/index.ts";
import type { ErrorViewPattern, ViewPattern } from "../engine/public-client.ts";
import { PATTERN_PROTOCOL } from "../protocol/contract.ts";
import {
	VormaCallApiEndpoint,
	VormaCommandsLayer,
	VormaGo,
	VormaInvalidateClientData,
	VormaNavigate,
	VormaPrefetch,
	VormaPreloadAssets,
	VormaRevalidate,
	backCommand,
	callApiEndpointCommand,
	forwardCommand,
	goCommand,
	invalidateClientDataCommand,
	navigateCommand,
	prefetchCommand,
	preloadAssetsCommand,
	revalidateCommand,
} from "./commands.ts";
import type { VormaCommandServices } from "./commands.ts";
import { Link } from "./link.ts";
import { errorComponent, routeComponent } from "./read-only.ts";
import { createVormaClient } from "./runtime.ts";
import type { VormaClientOptions, VormaProvidedServices } from "./runtime.ts";
import {
	errorViewPropsSchema,
	childErrorPropsSchema,
	defaultErrorPropsSchema,
	notFoundViewPropsSchema,
	viewPropsSchema,
} from "./schemas.ts";
import type {
	DefaultErrorProps,
	DefaultLinkProps,
	EffectUiErrorComponent,
	EffectUiRouteComponent,
	EffectUiViewComponent,
	LinkDefaultHtmlProps,
	LinkProps,
	NotFoundViewDef,
	NotFoundViewOptions,
	NotFoundViewProps,
	OutletSlotName,
	ReadOnlyViewFn,
	ViewDef,
	ViewOptions,
	ViewProps,
} from "./schemas.ts";
import {
	VormaBuildSkew,
	VormaTheme,
	VormaSetThemePreference,
	VormaClientState,
	VormaLinkState,
	VormaNavState,
	VormaPageState,
	VormaPatternMatch,
	VormaRevalidationState,
	VormaWorkIndicatorActive,
	VormaWorkState,
} from "./services.ts";
import type { LinkStateSelection } from "./services.ts";
import {
	clientEventsSubscription,
	clientStateSubscription,
	urlSyncSubscription,
} from "./subscriptions.ts";
import type { UrlSyncSubscriptionOptions } from "./subscriptions.ts";

export {
	Link,
	VormaBuildSkew,
	VormaTheme,
	VormaSetThemePreference,
	VormaCallApiEndpoint,
	VormaClientState,
	VormaCommandsLayer,
	VormaGo,
	VormaInvalidateClientData,
	VormaLinkState,
	VormaNavState,
	VormaNavigate,
	VormaPageState,
	VormaPatternMatch,
	VormaPrefetch,
	VormaPreloadAssets,
	VormaRevalidate,
	VormaRevalidationState,
	VormaWorkIndicatorActive,
	VormaWorkState,
	backCommand,
	callApiEndpointCommand,
	errorViewPropsSchema,
	clientEventsSubscription,
	clientStateSubscription,
	createVormaClient,
	childErrorPropsSchema,
	defaultErrorPropsSchema,
	forwardCommand,
	goCommand,
	invalidateClientDataCommand,
	navigateCommand,
	notFoundViewPropsSchema,
	prefetchCommand,
	preloadAssetsCommand,
	revalidateCommand,
	urlSyncSubscription,
	viewPropsSchema,
};

export type {
	ChildErrorProps,
	ErrorViewProps,
	DefaultErrorProps,
	DefaultLinkProps,
	EffectUiErrorComponent,
	EffectUiRouteComponent,
	EffectUiViewComponent,
	LinkDefaultHtmlProps,
	LinkProps,
	LinkStateSelection,
	NotFoundViewDef,
	NotFoundViewOptions,
	NotFoundViewProps,
	OutletSlotName,
	ReadOnlyViewFn,
	UrlSyncSubscriptionOptions,
	ViewDef,
	ViewOptions,
	ViewProps,
	VormaClientOptions,
	VormaCommandServices,
	VormaProvidedServices,
};

/** Exports a route's error component from its independent module. */
export function createErrorView<const Pattern extends ErrorViewPattern>(def: {
	readonly pattern: Pattern;
	readonly component: EffectUiErrorComponent<
		ErrorViewProps<NoInfer<Pattern>>
	>;
}) {
	return defineErrorView({
		pattern: def.pattern,
		component: errorComponent(def.component),
	});
}

/**
 * Defines the Effect UI view for one route pattern.
 *
 * A read-only component receives typed route props in `h.props` and renders its
 * matched child wherever it includes `h.slots.outlet`. Stateful components
 * use `viewPropsSchema(pattern, clientLoader)` so
 * that generated types shape `props.serverOutput` and `props.clientOutput`
 * automatically from the Rust route declaration: ready values on default
 * `"blocking"` routes, `LayerDataState` (`pending`, `ready` with
 * `revalidating`, or `error` with `retryFn`) on `.immediate()` routes, and
 * `undefined` on client-only routes or views without a `clientLoader`. Every
 * mounted view also receives `props.scope` and `props.retainResource`. Use
 * `staleTimeMillis` and `retainTimeMillis` to control fresh reuse and
 * immediate-route stale-while-revalidate retention.
 */
export function createView<const Pattern extends ViewPattern, ClientOutput>(
	def: ViewOptions<Pattern> & {
		readonly clientLoader: ClientLoaderFn<Pattern, ClientOutput>;
		readonly component?: EffectUiRouteComponent<
			ViewProps<Pattern, ClientOutput, true>
		>;
	},
): ViewDef<Pattern, ClientOutput>;
export function createView<const Pattern extends ViewPattern>(
	def: ViewOptions<Pattern> & {
		readonly clientLoader?: never;
		readonly component?: EffectUiRouteComponent<
			ViewProps<Pattern, undefined, false>
		>;
	},
): ViewDef<Pattern, undefined>;
export function createView(def: {
	readonly childErrorComponent?: EffectUiErrorComponent<ChildErrorProps>;
	readonly component?: EffectUiRouteComponent<never>;
}): object {
	return brandRendererNeutralView({
		...def,
		...(def.childErrorComponent === undefined
			? {}
			: { childErrorComponent: errorComponent(def.childErrorComponent) }),
		...(def.component === undefined
			? {}
			: { component: routeComponent(def.component) }),
	});
}

/** Defines the dedicated in-layout Effect UI not-found view. */
export function createNotFoundView<ClientOutput>(
	def: NotFoundViewOptions & {
		readonly clientLoader: NotFoundClientLoaderFn<ClientOutput>;
		readonly component?: EffectUiRouteComponent<
			NotFoundViewProps<ClientOutput>
		>;
	},
): NotFoundViewDef<ClientOutput>;
export function createNotFoundView(
	def: NotFoundViewOptions & {
		readonly clientLoader?: never;
		readonly component?: EffectUiRouteComponent<
			NotFoundViewProps<undefined>
		>;
	},
): NotFoundViewDef<undefined>;
export function createNotFoundView(def: {
	readonly component?: EffectUiRouteComponent<never>;
}): object {
	return brandRendererNeutralView({
		...def,
		pattern: PATTERN_PROTOCOL.notFoundPattern,
		...(def.component === undefined
			? {}
			: { component: routeComponent(def.component) }),
	});
}

export type {} from "../index.ts";
