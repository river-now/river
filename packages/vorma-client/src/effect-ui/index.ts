/**
 * `@vorma/client/effect-ui` provides the Effect UI adapter: mounting the root
 * outlet without Effect UI's router, nesting routes through `h.slots.outlet`,
 * sharing reactive Vorma state through `UiAtom`, providing the headless
 * navigation `Link`, and exposing Effect-native Commands and Subscriptions. Import the application API from `vorma.gen.app.ts`.
 * Applications must declare `effect` 4.2.1 or later.
 */
export { cssomStyle } from "./cssom.ts";
export {
	VormaBuildSkew,
	VormaTheme,
	VormaSetThemePreference,
	VormaCommandsLayer,
	VormaTraverseHistory,
	VormaEndSession,
	VormaInvalidateClientData,
	VormaNavState,
	VormaRevalidate,
	VormaRevalidationState,
	VormaWorkIndicatorActive,
	VormaWorkState,
	goBackInHistoryCommand,
	clientEventsSubscription,
	childErrorPropsSchema,
	goForwardInHistoryCommand,
	traverseHistoryCommand,
	endSessionCommand,
	invalidateClientDataCommand,
	revalidateCommand,
} from "./runtime-api.ts";
export type {
	VormaNavigate,
	VormaCallApiEndpoint,
	VormaPrefetch,
	VormaPreloadAssets,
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
} from "./runtime-api.ts";
