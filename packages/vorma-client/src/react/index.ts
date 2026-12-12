/**
 * `@vorma/client/react` provides the React adapter: mounting the root outlet,
 * rendering views, error components, and links, exposing reactive client state
 * for React through `@effect/atom-react`, and binding React component types.
 * Import all renderer-neutral Vorma utilities and types from `@vorma/client`.
 * Applications must declare `effect` 4.2 or later, `@effect/atom-react` 4.2 or
 * later, `react` 19 or later, and the matching React types.
 */

import type { ComponentType } from "react";
import { brandRendererNeutralView, defineErrorView } from "../adapter/index.ts";
import type {
	ChildErrorProps,
	ErrorViewProps,
	ClientLoaderFn,
	NotFoundClientLoaderFn,
	NotFoundViewDef as GenericNotFoundViewDef,
	NotFoundViewOptions as GenericNotFoundViewOptions,
	NotFoundViewProps as GenericNotFoundViewProps,
	ViewDef as GenericViewDef,
	ViewOptions as GenericViewOptions,
	ViewProps as GenericViewProps,
} from "../adapter/index.ts";
import type { ErrorViewPattern, ViewPattern } from "../engine/public-client.ts";
import { PATTERN_PROTOCOL } from "../protocol/contract.ts";
import { useLinkState, useTheme, useUrlSync, useVormaClient } from "./hooks.ts";
import type { UseUrlSyncOptions } from "./hooks.ts";
import { Link } from "./link.tsx";
import type { LinkProps } from "./link.tsx";
import { createVormaClient } from "./runtime.tsx";
import type { DefaultLinkProps, VormaClientOptions } from "./runtime.tsx";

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
	DefaultLinkProps,
	LinkProps,
	UseUrlSyncOptions,
	VormaClientOptions,
};

/** Props passed to a React route view component for `Pattern` and its `ClientOutput`. */
export type ViewProps<
	Pattern extends ViewPattern,
	ClientOutput = undefined,
	HasClientLoader extends boolean = [ClientOutput] extends [undefined]
		? false
		: true,
> = GenericViewProps<Pattern, ClientOutput, ComponentType, HasClientLoader>;

/** Options accepted by `@vorma/client/react`'s `createView`. */
export type ViewOptions<Pattern extends ViewPattern> =
	GenericViewOptions<Pattern> & {
		/** Renders descendant failures in the outlet after closer error components fail or are absent. */
		readonly childErrorComponent?: ComponentType<ChildErrorProps>;
	};

/** Exports a route's error component from its independent module. */
export function createErrorView<const Pattern extends ErrorViewPattern>(def: {
	readonly pattern: Pattern;
	readonly component: ComponentType<ErrorViewProps<NoInfer<Pattern>>>;
}) {
	return defineErrorView(def);
}

/**
 * A React view definition read by `vorma-build` and `@vorma/client`.
 *
 * @vormaViewDef The build identifies view definitions through this declaration.
 */
export type ViewDef<Pattern extends ViewPattern, ClientOutput> = GenericViewDef<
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
		readonly component?: ComponentType<
			ViewProps<Pattern, NoInfer<ClientOutput>, true>
		>;
	},
): ViewDef<Pattern, ClientOutput>;
export function createView<const Pattern extends ViewPattern>(
	def: ViewOptions<Pattern> & {
		readonly clientLoader?: never;
		readonly component?: ComponentType<
			ViewProps<Pattern, undefined, false>
		>;
	},
): ViewDef<Pattern, undefined>;
export function createView(def: object): object {
	return brandRendererNeutralView(def);
}

/** Props passed to a React dedicated not-found view component. */
export type NotFoundViewProps<ClientOutput = undefined> =
	GenericNotFoundViewProps<ClientOutput, ComponentType>;

/** Options accepted by `@vorma/client/react`'s `createNotFoundView`. */
export type NotFoundViewOptions = GenericNotFoundViewOptions;

/** A React dedicated not-found view definition read by `vorma-build` and `@vorma/client`. */
export type NotFoundViewDef<ClientOutput = undefined> = GenericNotFoundViewDef<
	ClientOutput,
	ComponentType<never>
>;

/** Defines the dedicated in-layout React not-found view. */
export function createNotFoundView<ClientOutput>(
	def: NotFoundViewOptions & {
		readonly clientLoader: NotFoundClientLoaderFn<ClientOutput>;
		readonly component?: ComponentType<
			NotFoundViewProps<NoInfer<ClientOutput>>
		>;
	},
): NotFoundViewDef<ClientOutput>;
export function createNotFoundView(
	def: NotFoundViewOptions & {
		readonly clientLoader?: never;
		readonly component?: ComponentType<NotFoundViewProps<undefined>>;
	},
): NotFoundViewDef<undefined>;
export function createNotFoundView(def: object): object {
	return brandRendererNeutralView({
		...def,
		pattern: PATTERN_PROTOCOL.notFoundPattern,
	});
}

export type {} from "../index.ts";
