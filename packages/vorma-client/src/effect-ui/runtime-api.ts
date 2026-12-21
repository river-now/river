import type { RuntimeApp } from "../engine/generated-types.ts";
import type { ErrorViewPattern, ViewPattern } from "../engine/public-client.ts";
import {
	defineAdapterNotFoundView,
	defineAdapterView,
} from "../engine/views.ts";
import type {
	AdapterNotFoundViewOptions,
	AdapterViewOptions,
} from "../engine/views.ts";
import { defineErrorView } from "../ui-adapter/index.ts";
import type {
	ChildErrorProps,
	ErrorViewProps,
	ClientLoaderFn,
	NotFoundClientLoaderFn,
} from "../ui-adapter/index.ts";
import {
	VormaCallApiEndpoint,
	VormaCommandsLayer,
	VormaTraverseHistory,
	VormaEndSession,
	VormaInvalidateClientData,
	VormaNavigate,
	VormaPrefetch,
	VormaPreloadAssets,
	VormaRevalidate,
	goBackInHistoryCommand,
	callApiEndpointCommand,
	goForwardInHistoryCommand,
	traverseHistoryCommand,
	endSessionCommand,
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

export type { UiAdapterBindings } from "./bindings.ts";
export { VormaLinkResolved } from "./link.ts";
export {
	Link,
	VormaBuildSkew,
	VormaTheme,
	VormaSetThemePreference,
	VormaCallApiEndpoint,
	VormaClientState,
	VormaCommandsLayer,
	VormaTraverseHistory,
	VormaEndSession,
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
	goBackInHistoryCommand,
	callApiEndpointCommand,
	errorViewPropsSchema,
	clientEventsSubscription,
	clientStateSubscription,
	createVormaClient,
	childErrorPropsSchema,
	defaultErrorPropsSchema,
	goForwardInHistoryCommand,
	traverseHistoryCommand,
	endSessionCommand,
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
export function createErrorView<
	const Pattern extends ErrorViewPattern<RuntimeApp>,
>(def: {
	readonly pattern: Pattern;
	readonly component: EffectUiErrorComponent<
		ErrorViewProps<RuntimeApp, NoInfer<Pattern>>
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
 * `"blocking"` routes, `LayerDataState` (`idle` with `retryFn`, `pending`, `ready` with
 * `revalidating`, or `error` with `retryFn`) on `.immediate()` routes, and
 * `undefined` on client-only routes or views without a `clientLoader`. Every
 * mounted view also receives `props.scope` and `props.retainResource`. Use
 * `staleTimeMillis` and `retainTimeMillis` to control fresh reuse and
 * immediate-route stale-while-revalidate retention.
 */
export function createView<
	const Pattern extends ViewPattern<RuntimeApp>,
	ClientOutput,
>(
	def: ViewOptions<RuntimeApp, Pattern> & {
		readonly clientLoader: ClientLoaderFn<
			RuntimeApp,
			Pattern,
			ClientOutput
		>;
		readonly component?: EffectUiRouteComponent<
			ViewProps<RuntimeApp, Pattern, ClientOutput>
		>;
	},
): ViewDef<RuntimeApp, Pattern, ClientOutput> & {
	readonly clientLoader: ClientLoaderFn<RuntimeApp, Pattern, ClientOutput>;
};
export function createView<const Pattern extends ViewPattern<RuntimeApp>>(
	def: ViewOptions<RuntimeApp, Pattern> & {
		readonly clientLoader?: never;
		readonly component?: EffectUiRouteComponent<
			ViewProps<RuntimeApp, Pattern>
		>;
	},
): ViewDef<RuntimeApp, Pattern, undefined> & { readonly clientLoader?: never };
export function createView(
	def: AdapterViewOptions<
		EffectUiRouteComponent<never>,
		EffectUiErrorComponent<ChildErrorProps>
	>,
): object {
	return defineAdapterView(def, {
		componentFn: routeComponent,
		childErrorComponentFn: errorComponent,
	});
}

/** Defines the dedicated in-layout Effect UI not-found view. */
export function createNotFoundView<ClientOutput>(
	def: NotFoundViewOptions<RuntimeApp> & {
		readonly clientLoader: NotFoundClientLoaderFn<RuntimeApp, ClientOutput>;
		readonly component?: EffectUiRouteComponent<
			NotFoundViewProps<RuntimeApp, ClientOutput>
		>;
	},
): NotFoundViewDef<RuntimeApp, ClientOutput> & {
	readonly clientLoader: NotFoundClientLoaderFn<RuntimeApp, ClientOutput>;
};
export function createNotFoundView(
	def: NotFoundViewOptions<RuntimeApp> & {
		readonly clientLoader?: never;
		readonly component?: EffectUiRouteComponent<
			NotFoundViewProps<RuntimeApp, undefined>
		>;
	},
): NotFoundViewDef<RuntimeApp, undefined> & { readonly clientLoader?: never };
export function createNotFoundView(
	def: AdapterNotFoundViewOptions<EffectUiRouteComponent<never>>,
): object {
	return defineAdapterNotFoundView(def, routeComponent);
}
