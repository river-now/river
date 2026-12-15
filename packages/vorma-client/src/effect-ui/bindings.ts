import type * as Option from "effect/Option";
import type * as AtomRegistry from "effect/reactivity/AtomRegistry";
import type * as Result from "effect/Result";
import type * as Schema from "effect/Schema";
import type * as Command from "effect/ui/Command";
import type * as Component from "effect/ui/Component";
import type * as Subscription from "effect/ui/Subscription";
import type * as UiAtom from "effect/ui/UiAtom";
import type * as View from "effect/ui/View";
import type { AppContract } from "../engine/generated-types.ts";
import type {
	AnyApiEndpointCall,
	AnyPatternMatch,
	NavTarget,
	NotFoundViewPattern,
	RejectUndeclaredOptions,
	ErrorViewPattern,
	ViewPattern,
	VormaClient,
	InvalidTargetError,
	ApiEndpointError,
	LinkState,
	ApiEndpointSuccess,
	ClientState,
	NavOptions,
	PageState,
	VormaClientDefinition,
	ClientLoaderFn,
	NotFoundClientLoaderFn,
	NoClientLoader,
} from "../engine/public-client.ts";
import type { BrandedErrorView } from "../engine/views.ts";
import type { EFFECT_UI_CONTRACT } from "./contract.ts";
import type { errorComponent } from "./read-only.ts";
import type {
	VormaCallApiEndpoint,
	ErrorViewProps,
	DefaultErrorProps,
	EffectUiErrorComponent,
	EffectUiRouteComponent,
	LinkProps,
	LinkStateSelection,
	NotFoundViewDef,
	NotFoundViewOptions,
	NotFoundViewProps,
	UrlSyncSubscriptionOptions,
	ViewDef,
	ViewOptions,
	ViewProps,
	VormaClientOptions,
} from "./runtime-api.ts";
import type * as Runtime from "./runtime-api.ts";

type CommandService = {
	readonly prototype: unknown;
	readonly key: string;
	readonly layer: unknown;
	readonly success: Schema.Top;
	readonly error: Schema.Top;
};

type AppCommand<
	Service extends CommandService,
	Args,
	Success extends Schema.Top = Service["success"],
	Failure extends Schema.Top = Service["error"],
> = Command.Service<
	Service["prototype"],
	Service["key"],
	Args,
	Success,
	false,
	Failure
> & { readonly layer: Service["layer"] };

type TargetCommand<Service extends CommandService, Target> = AppCommand<
	Service,
	{ readonly target: Target }
>;

/** Public operations specialized to one generated client contract. */
export type UiAdapterBindings<App extends AppContract> = {
	/** Command service for navigation to an application target. */
	readonly VormaNavigate: TargetCommand<
		typeof Runtime.VormaNavigate,
		NavTarget<App> & NavOptions
	>;
	/** Command service for application page prefetches. */
	readonly VormaPrefetch: TargetCommand<
		typeof Runtime.VormaPrefetch,
		NavTarget<App>
	>;
	/** Command service for application asset preloads. */
	readonly VormaPreloadAssets: TargetCommand<
		typeof Runtime.VormaPreloadAssets,
		NavTarget<App>
	>;
	/** Command service for the application's declared endpoints. */
	readonly VormaCallApiEndpoint: AppCommand<
		typeof Runtime.VormaCallApiEndpoint,
		{ readonly call: AnyApiEndpointCall<App> },
		Schema.Codec<ApiEndpointSuccess<App>, unknown>,
		Schema.Codec<ApiEndpointError<App>, unknown>
	>;
	/** Defines an error component for a route and its declared failures. */
	readonly createErrorView: {
		<const Pattern extends ErrorViewPattern<App>>(def: {
			readonly pattern: Pattern;
			readonly component: EffectUiErrorComponent<
				ErrorViewProps<App, NoInfer<Pattern>>
			>;
		}): {
			readonly pattern: Pattern;
			readonly component: ReturnType<
				typeof errorComponent<ErrorViewProps<App, Pattern>>
			>;
		} & BrandedErrorView;
	};
	/** Defines a route view and its optional client loader. */
	readonly createView: {
		<const Pattern extends ViewPattern<App>, ClientOutput>(
			def: ViewOptions<App, Pattern> & {
				readonly clientLoader: ClientLoaderFn<
					App,
					Pattern,
					ClientOutput
				>;
				readonly component?: EffectUiRouteComponent<
					ViewProps<App, Pattern, ClientOutput>
				>;
			},
		): ViewDef<App, Pattern, ClientOutput> & {
			readonly clientLoader: ClientLoaderFn<App, Pattern, ClientOutput>;
		};
		<const Pattern extends ViewPattern<App>>(
			def: ViewOptions<App, Pattern> & {
				readonly clientLoader?: never;
				readonly component?: EffectUiRouteComponent<
					ViewProps<App, Pattern>
				>;
			},
		): ViewDef<App, Pattern, undefined> & { readonly clientLoader?: never };
	};
	/** Defines the application's in-layout not-found view. */
	readonly createNotFoundView: {
		<ClientOutput>(
			def: NotFoundViewOptions<App> & {
				readonly clientLoader: NotFoundClientLoaderFn<
					App,
					ClientOutput
				>;
				readonly component?: EffectUiRouteComponent<
					NotFoundViewProps<App, ClientOutput>
				>;
			},
		): NotFoundViewDef<App, ClientOutput> & {
			readonly clientLoader: NotFoundClientLoaderFn<App, ClientOutput>;
		};
		(
			def: NotFoundViewOptions<App> & {
				readonly clientLoader?: never;
				readonly component?: EffectUiRouteComponent<
					NotFoundViewProps<App, undefined>
				>;
			},
		): NotFoundViewDef<App, undefined> & { readonly clientLoader?: never };
	};
	/** Shared atoms for link selection and navigation state. */
	readonly VormaLinkState: UiAtom.Family<
		typeof EFFECT_UI_CONTRACT.sharedKeyNames.linkState,
		LinkStateSelection<App>,
		Result.Result<LinkState, InvalidTargetError>
	>;
	/** Shared atoms for the current page's route matches. */
	readonly VormaPatternMatch: UiAtom.Family<
		typeof EFFECT_UI_CONTRACT.sharedKeyNames.patternMatch,
		ViewPattern<App> | NotFoundViewPattern,
		Option.Option<AnyPatternMatch<App>>
	>;
	/** Creates a command for a declared query or mutation. */
	readonly callApiEndpointCommand: {
		<const Call extends AnyApiEndpointCall<App>>(
			call: Call & RejectUndeclaredOptions<App, Call>,
		): Command.Unmatched<
			ApiEndpointSuccess<App, Call>,
			ApiEndpointError<App, Call>,
			VormaCallApiEndpoint,
			"Effect"
		>;
	};
	/** Returns the error props schema for a route. */
	readonly errorViewPropsSchema: {
		<const Pattern extends ErrorViewPattern<App>>(
			pattern: Pattern,
		): Schema.Codec<ErrorViewProps<App, Pattern>, unknown>;
	};
	/** Subscribes to selected client state changes. */
	readonly clientStateSubscription: {
		<Selected, Msg>(options: {
			readonly name?: string;
			readonly key?: Subscription.Deps;
			readonly selectFn: (state: ClientState<App>) => Selected;
			readonly toMsgFn: (selected: Selected) => Msg;
		}): Subscription.Subscription<Msg, AtomRegistry.AtomRegistry>;
	};
	/** Defines a browser client and its scoped Effect services. */
	readonly createVormaClient: {
		<Services = never, ServicesError = never>(
			options: VormaClientOptions<App, Services, ServicesError>,
		): VormaClientDefinition<App, Services, ServicesError>;
	};
	/** Returns the application error component's props schema. */
	readonly defaultErrorPropsSchema: {
		(): Schema.Codec<DefaultErrorProps<App>, unknown>;
	};
	/** Creates a command to navigate to a typed target. */
	readonly navigateCommand: {
		(
			target: NavTarget<App> & NavOptions,
		): ReturnType<typeof Runtime.navigateCommand>;
	};
	/** Returns the not-found component's props schema. */
	readonly notFoundViewPropsSchema: {
		<ClientOutput = undefined>(
			clientLoaderFn?: NotFoundClientLoaderFn<App, ClientOutput>,
		): Schema.Codec<NotFoundViewProps<App, ClientOutput>, unknown>;
	};
	/** Creates a command to prepare a page without navigating. */
	readonly prefetchCommand: {
		(target: NavTarget<App>): ReturnType<typeof Runtime.prefetchCommand>;
	};
	/** Creates a command to download matched assets. */
	readonly preloadAssetsCommand: {
		(
			target: NavTarget<App>,
		): ReturnType<typeof Runtime.preloadAssetsCommand>;
	};
	/** Synchronizes a subscription's state with a route URL. */
	readonly urlSyncSubscription: {
		<const Pattern extends ViewPattern<App>, Msg = never>(
			options: UrlSyncSubscriptionOptions<App, Pattern, Msg>,
		): Subscription.Subscription<Msg, VormaClient>;
	};
	/** Returns a route component's props schema. */
	readonly viewPropsSchema: {
		<const Pattern extends ViewPattern<App>, ClientOutput = NoClientLoader>(
			pattern: Pattern,
			clientLoaderFn?: ClientLoaderFn<
				App,
				NoInfer<Pattern>,
				ClientOutput
			>,
		): Schema.Codec<ViewProps<App, Pattern, ClientOutput>, unknown>;
	};
	/** Renders a link with typed route parameters and navigation state. */
	readonly Link: Component.Headless<
		LinkProps<App>,
		never,
		{
			anchor: View.Part<"a", [], never>;
			href: string | undefined;
			state: LinkState;
		},
		AtomRegistry.AtomRegistry,
		never,
		never,
		never,
		never,
		never,
		{},
		never,
		{}
	>;
	/** Shared atom for the mounted client's state. */
	readonly VormaClientState: UiAtom.Shared<
		typeof EFFECT_UI_CONTRACT.sharedKeyNames.clientState,
		Option.Option<ClientState<App>>
	>;
	/** Shared atom for the committed page. */
	readonly VormaPageState: UiAtom.Shared<
		typeof EFFECT_UI_CONTRACT.sharedKeyNames.pageState,
		Option.Option<PageState<App>>
	>;
};
