import type { ComponentType } from "react";
import type { AppContract, RuntimeApp } from "../engine/generated-types.ts";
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
import { useLinkState, useTheme, useUrlSync, useVormaClient } from "./hooks.ts";
import type { UseUrlSyncOptions } from "./hooks.ts";
import { Link } from "./link.tsx";
import type { LinkProps } from "./link.tsx";
import { createVormaClient } from "./runtime.tsx";
import type { DefaultLinkProps, VormaClientOptions } from "./runtime.tsx";

export type { UiAdapterBindings } from "./bindings.ts";
export {
	Link,
	createVormaClient,
	useLinkState,
	useTheme,
	useUrlSync,
	useVormaClient,
};

export type {
	ChildErrorProps,
	DefaultErrorProps,
	ErrorViewProps,
	DefaultLinkProps,
	LinkProps,
	UseUrlSyncOptions,
	VormaClientOptions,
};

/**
 * Props for a React route component. Omit `ClientOutput` when there is no
 * client loader. Specify the loader's success type, including `undefined` or
 * `never`, when it exists. Inline components infer this from `createView`.
 */
export type ViewProps<
	App extends AppContract,
	Pattern extends ViewPattern<App> = ViewPattern<App>,
	ClientOutput = NoClientLoader,
> = GenericViewProps<App, Pattern, ClientOutput, ComponentType>;

/** Options accepted by `@vorma/client/react`'s `createView`. */
export type ViewOptions<
	App extends AppContract,
	Pattern extends ViewPattern<App> = ViewPattern<App>,
> = GenericViewOptions<App, Pattern> & {
	/** Renders descendant failures in the outlet after closer error components fail or are absent. */
	readonly childErrorComponent?: ComponentType<ChildErrorProps>;
};

/** Exports a route's error component from its independent module. */
export function createErrorView<
	const Pattern extends ErrorViewPattern<RuntimeApp>,
>(def: {
	readonly pattern: Pattern;
	readonly component: ComponentType<
		ErrorViewProps<RuntimeApp, NoInfer<Pattern>>
	>;
}) {
	return defineErrorView(def);
}

/**
 * A React view definition read by `vorma-build` and `@vorma/client`.
 *
 * @vormaViewDef The build identifies view definitions through this declaration.
 */
export type ViewDef<
	App extends AppContract,
	Pattern extends ViewPattern<App>,
	ClientOutput,
> = GenericViewDef<
	App,
	Pattern,
	ClientOutput,
	ComponentType<never>,
	ComponentType<ChildErrorProps>
>;

/**
 * Defines the React view for one route pattern.
 *
 * Generated types shape `props.serverOutput` and `props.clientOutput`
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
		readonly component?: ComponentType<
			ViewProps<RuntimeApp, Pattern, NoInfer<ClientOutput>>
		>;
	},
): ViewDef<RuntimeApp, Pattern, ClientOutput> & {
	readonly clientLoader: ClientLoaderFn<RuntimeApp, Pattern, ClientOutput>;
};
export function createView<const Pattern extends ViewPattern<RuntimeApp>>(
	def: ViewOptions<RuntimeApp, Pattern> & {
		readonly clientLoader?: never;
		readonly component?: ComponentType<ViewProps<RuntimeApp, Pattern>>;
	},
): ViewDef<RuntimeApp, Pattern, undefined> & { readonly clientLoader?: never };
export function createView(def: AdapterViewOptions): object {
	return defineAdapterView(def);
}

/** Props passed to a React dedicated not-found view component. */
export type NotFoundViewProps<
	App extends AppContract,
	ClientOutput = undefined,
> = GenericNotFoundViewProps<App, ClientOutput, ComponentType>;

/** Options accepted by `@vorma/client/react`'s `createNotFoundView`. */
export type NotFoundViewOptions<App extends AppContract> =
	GenericNotFoundViewOptions<App>;

/** A React dedicated not-found view definition read by `vorma-build` and `@vorma/client`. */
export type NotFoundViewDef<
	App extends AppContract,
	ClientOutput = undefined,
> = GenericNotFoundViewDef<App, ClientOutput, ComponentType<never>>;

/** Defines the dedicated in-layout React not-found view. */
export function createNotFoundView<ClientOutput>(
	def: NotFoundViewOptions<RuntimeApp> & {
		readonly clientLoader: NotFoundClientLoaderFn<RuntimeApp, ClientOutput>;
		readonly component?: ComponentType<
			NotFoundViewProps<RuntimeApp, NoInfer<ClientOutput>>
		>;
	},
): NotFoundViewDef<RuntimeApp, ClientOutput> & {
	readonly clientLoader: NotFoundClientLoaderFn<RuntimeApp, ClientOutput>;
};
export function createNotFoundView(
	def: NotFoundViewOptions<RuntimeApp> & {
		readonly clientLoader?: never;
		readonly component?: ComponentType<
			NotFoundViewProps<RuntimeApp, undefined>
		>;
	},
): NotFoundViewDef<RuntimeApp, undefined> & { readonly clientLoader?: never };
export function createNotFoundView(def: AdapterNotFoundViewOptions): object {
	return defineAdapterNotFoundView(def);
}
