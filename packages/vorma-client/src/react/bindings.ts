import type * as Result from "effect/Result";
import type { ComponentType, ReactElement } from "react";
import type { AppContract } from "../engine/generated-types.ts";
import type {
	NavTarget,
	PagePattern,
	ErrorViewPattern,
	ViewPattern,
	InvalidTargetError,
	LinkState,
	LinkStateRules,
	VormaClientDefinition,
	VormaClientService,
	ClientLoaderFn,
	NotFoundClientLoaderFn,
} from "../engine/public-client.ts";
import type { BrandedErrorView } from "../engine/views.ts";
import type {
	ErrorViewProps,
	LinkProps,
	UseUrlSyncOptions,
	VormaClientOptions,
	ViewProps,
	ViewOptions,
	ViewDef,
	NotFoundViewProps,
	NotFoundViewOptions,
	NotFoundViewDef,
} from "./runtime-api.ts";

/** Public operations specialized to one generated client contract. */
export type UiAdapterBindings<App extends AppContract> = {
	/** Defines an error component for a route and its declared failures. */
	readonly createErrorView: {
		<const Pattern extends ErrorViewPattern<App>>(def: {
			readonly pattern: Pattern;
			readonly component: ComponentType<
				ErrorViewProps<App, NoInfer<Pattern>>
			>;
		}): {
			readonly pattern: Pattern;
			readonly component: ComponentType<ErrorViewProps<App, Pattern>>;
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
				readonly component?: ComponentType<
					ViewProps<App, Pattern, NoInfer<ClientOutput>>
				>;
			},
		): ViewDef<App, Pattern, ClientOutput> & {
			readonly clientLoader: ClientLoaderFn<App, Pattern, ClientOutput>;
		};
		<const Pattern extends ViewPattern<App>>(
			def: ViewOptions<App, Pattern> & {
				readonly clientLoader?: never;
				readonly component?: ComponentType<ViewProps<App, Pattern>>;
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
				readonly component?: ComponentType<
					NotFoundViewProps<App, NoInfer<ClientOutput>>
				>;
			},
		): NotFoundViewDef<App, ClientOutput> & {
			readonly clientLoader: NotFoundClientLoaderFn<App, ClientOutput>;
		};
		(
			def: NotFoundViewOptions<App> & {
				readonly clientLoader?: never;
				readonly component?: ComponentType<
					NotFoundViewProps<App, undefined>
				>;
			},
		): NotFoundViewDef<App, undefined> & { readonly clientLoader?: never };
	};
	/** Renders a link with typed route parameters and navigation state. */
	readonly Link: {
		<const Pattern extends PagePattern<App> = never>(
			props: LinkProps<App, Pattern>,
		): ReactElement;
	};
	/** Defines a browser client and its scoped Effect services. */
	readonly createVormaClient: {
		<Services = never, ServicesError = never>(
			options: VormaClientOptions<App, Services, ServicesError>,
		): VormaClientDefinition<App, Services, ServicesError>;
	};
	/** Tracks selection and navigation state for a link. */
	readonly useLinkState: {
		<const Pattern extends PagePattern<App> = never>(
			target: NavTarget<App, Pattern>,
			rules?: LinkStateRules,
		): Result.Result<LinkState, InvalidTargetError>;
	};
	/** Synchronizes state with the URL for a route pattern. */
	readonly useUrlSync: {
		<const Pattern extends PagePattern<App>>(
			options: UseUrlSyncOptions<App, Pattern>,
		): void;
	};
	/** Returns the mounted client from the React context. */
	readonly useVormaClient: { (): VormaClientService<App> };
};
