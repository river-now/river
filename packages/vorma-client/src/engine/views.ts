import type * as Effect from "effect/Effect";
import type * as Option from "effect/Option";
import type * as Scope from "effect/Scope";
import { CLIENT_SYMBOL_KEYS, PATTERN_PROTOCOL } from "../protocol/contract.ts";
import type { VormaClient } from "./coordinator.ts";
import type { AppContract, RuntimeApp } from "./generated-types.ts";
import type {
	ClientServices,
	NotFoundViewPattern,
	NotFoundViewServerOutput,
	PatternMatch,
	ErrorViewPattern,
	ErrorViewDeclaredErrorOf,
	ViewClientOutputPropOf,
	LayerDataState,
	ViewTransitionModeOf,
	ViewInputOf,
	ViewPattern,
	ViewServerOutputPattern,
	ViewServerOutputOf,
	ViewServerOutputPropOf,
} from "./generated-types.ts";
import type { RetainResourceFn } from "./resources.ts";
import type {
	CommitReason,
	PageError,
	PageState,
	PatternMatchSummary,
	PreparedRoute,
} from "./types.ts";

/**
 * Return `CancelPageCommit` from `beforeLeave`, `beforePageCommit`, or
 * `commitPageFn` to cancel a page commit. The page swap does not happen, and
 * the operation succeeds with `{ kind: "cancelled" }`.
 */
export const CancelPageCommit: unique symbol = Symbol(
	CLIENT_SYMBOL_KEYS.cancelPageCommit,
);

/** Type of the `CancelPageCommit` sentinel symbol. */
export type CancelPageCommit = typeof CancelPageCommit;

type ClientLoaderRoute<App extends AppContract> = {
	/** The destination URL. */
	readonly href: string;
	/** The destination history state, or undefined when absent. */
	readonly historyState: unknown;
	/** Matches from the root through the parent, excluding this position. */
	readonly ancestors: ReadonlyArray<PatternMatchSummary>;
	/**
	 * All client loaders for this preparation share one result. A local
	 * transition can resolve it without a request. Otherwise it waits for
	 * the page response, independently of client loaders and rendering.
	 */
	readonly preparedRoute: Effect.Effect<PreparedRoute>;
	/** Read a server output by pattern. Absent positions return Option.none(). */
	readonly getServerOutput: <Target extends ViewServerOutputPattern<App>>(
		pattern: Target,
	) => Effect.Effect<Option.Option<ViewServerOutputOf<App, Target>>>;
	/** The client loader and its mounted view share one hold per resource and key. */
	readonly retainResource: RetainResourceFn<App>;
};

/**
 * Context passed to a view's `clientLoader`.
 *
 * A client loader can start alongside server loaders when Vorma knows the
 * position and its ancestors. A resident pack can establish this on a first
 * visit. A learned route can establish it on an exact revisit or for new
 * parameter values when the server guarantees the same positions.
 *
 * The server can still reject the parameters, deny access, or redirect.
 * When a page request runs, await `serverOutput` before work that requires
 * the server to confirm this position. A local transition can skip the
 * request. Interruption cannot undo a request that the client loader sent.
 *
 * An immediate transition keeps the mounted pack shell and its ancestors,
 * including their server and client loader outputs and resources. With
 * coherence enabled, Vorma verifies the shell with the server and replaces
 * the whole chain when its server data requires a fresh read. Without
 * coherence, `getServerOutput` reads the mounted snapshot for these positions.
 * Within the pack, a local sibling change
 * can keep a settled layout's server output while running its client loader
 * for the new destination. Use `forceServerPreparation` or revalidation to
 * refresh the whole page.
 *
 * The client loader runs inside the route layer's Effect `Scope`. Committed
 * frames and route-cache entries retain it independently. After unmount, the
 * frame releases its holds child first. Layers can close independently and
 * their asynchronous finalizers can overlap. Retain each shared dependency
 * from every layer that needs it. Superseding a navigation interrupts its
 * preparation work.
 */
export type ClientLoaderCtx<
	App extends AppContract,
	Pattern extends ViewPattern<App> = ViewPattern<App>,
> = ClientLoaderRoute<App> & {
	/** Route pattern of this view position. */
	readonly pattern: Pattern;
	/** Decoded named path parameters for this view position. */
	readonly params: PatternMatch<App, Pattern>["params"];
	/** Decoded splat path segments for this view position. */
	readonly splatValues: ReadonlyArray<string>;
	/** Decoded search and route input for this view position. */
	readonly input: ViewInputOf<App, Pattern>;
	/**
	 * Resolves with this position's output, or undefined for a local route
	 * without a server loader. If preparation excludes this position, the
	 * effect stays pending until Vorma interrupts the client loader.
	 */
	readonly serverOutput: Effect.Effect<ViewServerOutputOf<App, Pattern>>;
};

/**
 * Prepares a view's client output. Vorma can run the loader repeatedly,
 * including for prefetches that never commit and for revalidation. Avoid
 * unconditional writes. A mutation can trigger another run, and
 * `skipAutoRevalidate` does not prevent other runs.
 */
export type ClientLoaderFn<
	App extends AppContract,
	Pattern extends ViewPattern<App> = ViewPattern<App>,
	ClientOutput = unknown,
	R = Scope.Scope | VormaClient | ClientServices<App>,
> = (
	ctx: ClientLoaderCtx<App, Pattern>,
) => Effect.Effect<ClientOutput, unknown, R>;

/** Context passed to a `beforeLeave` pre-flight navigation guard. */
export type BeforeLeaveCtx<App extends AppContract> = {
	/** Whether the leave was triggered by programmatic navigation or browser history traversal. */
	readonly reason: "nav" | "popstate";
	/** Committed page state before leaving. */
	readonly current: PageState<App>;
	/** Destination URL that the navigation targets. */
	readonly destinationHref: string;
};

/**
 * Pre-flight guard invoked before server preparation starts for a navigation
 * or history traversal. Only views above a page error can guard departure.
 * Succeeding with `CancelPageCommit` cancels the navigation without sending
 * a network request.
 */
export type BeforeLeaveFn<
	App extends AppContract,
	R = VormaClient | ClientServices<App>,
> = (
	ctx: BeforeLeaveCtx<App>,
) => Effect.Effect<void | CancelPageCommit, unknown, R>;

/** Context passed to a `beforePageCommit` transition hook. */
export type BeforePageCommitCtx<App extends AppContract> = {
	/** Cause of the pending page commit. */
	readonly reason: Exclude<CommitReason, "boot">;
	/**
	 * The view is in the current page only, the next page only, or both.
	 * A failed view and its descendants are absent from that page.
	 */
	readonly presence: "leaving" | "arriving" | "staying";
	/** Page state committed before this transition. */
	readonly current: PageState<App>;
	/** Prepared page state that will commit if the hook does not cancel. */
	readonly next: PageState<App>;
};

/**
 * Hook invoked before a page commit for each view in the current or next page
 * that defines `beforePageCommit`. Succeeding with `CancelPageCommit` cancels
 * the commit and restores browser history for a cancelled traversal.
 */
export type BeforePageCommitFn<
	App extends AppContract,
	R = VormaClient | ClientServices<App>,
> = (
	ctx: BeforePageCommitCtx<App>,
) => Effect.Effect<void | CancelPageCommit, unknown, R>;

const VIEW_MARKER: unique symbol = Symbol(CLIENT_SYMBOL_KEYS.view);

/** Type-level brand matching objects stamped at runtime by `brandRendererNeutralView`. */
export type BrandedView = {
	readonly [VIEW_MARKER]: true;
};

type ViewRetention = {
	/**
	 * Vorma can reuse this layer for this many milliseconds per destination
	 * (path and query). Revisits keep the original expiration time. A blocking
	 * revisit can skip the server request while every matched layer is fresh.
	 * Immediate transitions check each entering layer independently.
	 * If the clock fails, Vorma reports the failure and skips timed reuse
	 * whenever it cannot verify freshness. Prepared outputs still render.
	 * A kept prefetch is available for one navigation even after this time.
	 * That navigation keeps the original expiration time for later revisits.
	 *
	 * Client loaders can read the full href, history state, and all matched
	 * server outputs. A change to any of these inputs can require a new run.
	 * Local updates to the mounted page do not run client loaders. Use a declared
	 * resource to share work across sibling destinations.
	 */
	readonly staleTimeMillis?: number;
	/**
	 * On immediate routes, set this duration above `staleTimeMillis` to
	 * display stale results with `revalidating: true` during a refresh.
	 * Both durations start at preparation. Expiration releases the cache's
	 * hold. Mounted views keep their resources until they unmount.
	 */
	readonly retainTimeMillis?: number;
};

/**
 * Single generic view definition shared by first-party and custom renderer
 * UI adapters. `Component` is the component type of the application's renderer.
 *
 * @vormaViewDef The build identifies view definitions through this declaration.
 */
export type ViewDef<
	App extends AppContract,
	Pattern extends ViewPattern<App> = ViewPattern<App>,
	ClientOutput = unknown,
	Component = unknown,
	ChildErrorComponent = Component,
> = ViewRetention &
	BrandedView & {
		/** Route pattern matched by this view definition. */
		readonly pattern: Pattern;
		/** Absent for a pass-through view, which renders only its `Outlet`. */
		readonly component?: Component;
		/** Renders a descendant failure when no closer error component handles it. */
		readonly childErrorComponent?: ChildErrorComponent;
		/** Vorma runs the loader during page preparation. When the page commits,
		 * the view receives the exact result, including its object identity. */
		readonly clientLoader?: (
			ctx: never,
		) => Effect.Effect<ClientOutput, unknown, any>;
		/** Optional pre-flight guard run before leaving a committed page that contains this view. */
		readonly beforeLeave?: BeforeLeaveFn<App, any>;
		/** Optional hook run before committing a page transition involving this view. */
		readonly beforePageCommit?: BeforePageCommitFn<App, any>;
	};

/** A layout can handle errors from any descendant route. */
export type ChildErrorProps = {
	/** Narrow the declared error payload before using it. */
	readonly error: PageError<unknown>;
};

/** Options accepted by a UI adapter's `createView`. */
export type ViewOptions<
	App extends AppContract,
	Pattern extends ViewPattern<App> = ViewPattern<App>,
> = ViewRetention & {
	/** Route pattern matched by this view. */
	readonly pattern: Pattern;
	/** Optional pre-flight guard run before leaving a committed page that contains this view. */
	readonly beforeLeave?: BeforeLeaveFn<App>;
	/** Optional hook run before committing a page transition involving this view. */
	readonly beforePageCommit?: BeforePageCommitFn<App>;
};

declare const noClientLoader: unique symbol;

/** Omitted loader in a view declaration, distinct from a loader returning `undefined` or `never`. */
export type NoClientLoader = typeof noClientLoader;

// A definition cannot read its own generated loader without circular inference.
// Only the exact sentinel means absent. Both any and never are valid outputs.
type OmitsClientLoader<Output> = 0 extends 1 & Output
	? false
	: [Output] extends [never]
		? false
		: [Output] extends [NoClientLoader]
			? true
			: false;

type DeclaredClientOutput<
	App extends AppContract,
	Pattern extends ViewPattern<App>,
	Output,
> =
	OmitsClientLoader<Output> extends true
		? undefined
		: ViewTransitionModeOf<App, Pattern> extends "immediate"
			? LayerDataState<Output>
			: Output;

/** Component props while defining a view. Use `NoClientLoader` for a view without one. */
export type ViewProps<
	App extends AppContract,
	Pattern extends ViewPattern<App>,
	ClientOutput,
	Outlet,
> = Pattern extends string
	? Omit<RendererNeutralViewProps<App, Pattern, Outlet>, "clientOutput"> & {
			/** The declaration's loader output, wrapped for immediate transitions. */
			readonly clientOutput: DeclaredClientOutput<
				App,
				Pattern,
				ClientOutput
			>;
		}
	: never;

/** An error component receives its own route's typed failure. */
export type ErrorViewProps<
	App extends AppContract,
	Pattern extends ErrorViewPattern<App>,
> = {
	/** The first failure at this route position. */
	readonly error: PageError<ErrorViewDeclaredErrorOf<App, Pattern>>;
};

/** The default error component handles errors from any route. */
export type DefaultErrorProps<App extends AppContract> = ErrorViewProps<
	App,
	ErrorViewPattern<App>
>;

const ERROR_VIEW_MARKER: unique symbol = Symbol(CLIENT_SYMBOL_KEYS.errorView);

/** Type-level brand matching objects stamped at runtime by `defineErrorView`. */
export type BrandedErrorView = {
	readonly [ERROR_VIEW_MARKER]: true;
};

/** A route's error component, created with `defineErrorView` or its adapter's factory. */
export type RendererNeutralErrorViewDef<
	Pattern extends string = string,
	Component extends NonNullable<unknown> = NonNullable<unknown>,
> = BrandedErrorView & {
	/** Route pattern that identifies this error view. */
	readonly pattern: Pattern;
	/** Component that renders the error at this route. */
	readonly component: Component;
};

// Retain tuple positions so two exports with the same pattern and brand
// cannot collapse into one type. Index once even for a large shared module.
type ViewExportPositions<Items extends ReadonlyArray<unknown>, Brand> = {
	readonly [
		Position in keyof Items &
			`${number}` as Items[Position] extends Brand & {
			readonly pattern: infer Pattern extends string;
		}
			? Pattern
			: never
	]: Position;
};

type UniquePosition<Position, All = Position> = Position extends unknown
	? [All] extends [Position]
		? Position
		: never
	: never;

type SelectedItem<
	Items extends ReadonlyArray<unknown>,
	Pattern extends string,
	Positions,
> = number extends Items["length"]
	? never
	: Pattern extends keyof Positions
		? [UniquePosition<Positions[Pattern]>] extends [never]
			? never
			: Items[Positions[Pattern] & keyof Items]
		: never;

/** A generated check and its loader inference must select the same single export. */
export type SelectViewExport<
	Definition,
	Pattern extends string,
	Brand,
	Selected = [Definition] extends [ReadonlyArray<unknown>]
		? SelectedItem<
				Definition,
				Pattern,
				ViewExportPositions<Definition, Brand>
			>
		: Definition,
> = 0 extends 1 & Selected
	? never
	: [Selected] extends [Brand & { readonly pattern: Pattern }]
		? Selected
		: never;

/** Defines an error module independently of a route's successful view. */
export function defineErrorView<
	const Pattern extends ErrorViewPattern<RuntimeApp>,
	Component extends NonNullable<unknown>,
>(def: {
	readonly pattern: Pattern;
	readonly component: Component;
}): RendererNeutralErrorViewDef<Pattern, Component> {
	const { pattern, component } = def;
	return Object.freeze({
		pattern,
		component,
		[ERROR_VIEW_MARKER]: true as const,
	});
}

export function checkErrorView(
	value: unknown,
): value is RendererNeutralErrorViewDef {
	return (
		typeof value === "object" &&
		value !== null &&
		Object.hasOwn(value, ERROR_VIEW_MARKER) &&
		"component" in value &&
		value.component != null
	);
}

type ViewFields<
	Component,
	ChildErrorComponent,
	LoaderCtx,
	LeaveCtx,
	CommitCtx,
	Pattern extends string = string,
> = ViewRetention & {
	/** Route pattern matched by this view definition. */
	readonly pattern: Pattern;
	/** Absent for a pass-through view, which renders only its `Outlet`. */
	readonly component?: Component;
	/** Renders a descendant failure when no closer error component handles it. */
	readonly childErrorComponent?: ChildErrorComponent;
	/** Optional client loader executed during page preparation for this view position. */
	readonly clientLoader?: (
		ctx: LoaderCtx,
	) => Effect.Effect<unknown, unknown, any>;
	/** Optional pre-flight guard run before leaving a committed page that contains this view. */
	readonly beforeLeave?: (
		ctx: LeaveCtx,
	) => Effect.Effect<void | CancelPageCommit, unknown, any>;
	/** Optional hook run before committing a page transition involving this view. */
	readonly beforePageCommit?: (
		ctx: CommitCtx,
	) => Effect.Effect<void | CancelPageCommit, unknown, any>;
};

/** Unbranded options for a custom adapter's `brandRendererNeutralView` call. */
export type RendererNeutralViewOptions<
	Component = unknown,
	ChildErrorComponent = Component,
	App extends AppContract = RuntimeApp,
	Pattern extends ViewPattern<App> = ViewPattern<App>,
> = ViewFields<
	Component,
	ChildErrorComponent,
	ClientLoaderCtx<App, NoInfer<Pattern>>,
	BeforeLeaveCtx<App>,
	BeforePageCommitCtx<App>,
	Pattern
>;

/**
 * Hosts store branded definitions for many routes. Only the engine can
 * supply the application and route context required to invoke their hooks.
 */
export type RendererNeutralViewDef<
	Component = unknown,
	ChildErrorComponent = Component,
> = BrandedView & AdapterViewOptions<Component, ChildErrorComponent>;

/** Once selected for the matching route the engine supplies its runtime context. */
export type RuntimeViewDef = BrandedView & RendererNeutralViewOptions;

export type AdapterViewOptions<
	Component = unknown,
	ChildErrorComponent = Component,
> = ViewFields<Component, ChildErrorComponent, never, never, never>;
export type AdapterNotFoundViewOptions<Component = unknown> = Omit<
	AdapterViewOptions<Component>,
	"pattern" | "childErrorComponent" | "retainTimeMillis"
>;

/** Capture declared hooks once, including inherited and non-enumerable ones. */
function captureViewBehavior(options: AdapterNotFoundViewOptions) {
	const { beforeLeave, beforePageCommit, clientLoader, staleTimeMillis } =
		options;
	return {
		...(beforeLeave === undefined ? {} : { beforeLeave }),
		...(beforePageCommit === undefined ? {} : { beforePageCommit }),
		...(clientLoader === undefined ? {} : { clientLoader }),
		...(staleTimeMillis === undefined ? {} : { staleTimeMillis }),
	};
}

/** Capture a custom renderer's declared view options. An annotated hook can
 * supply the application contract. The declared pattern determines the loader's route. */
export function brandRendererNeutralView<
	const Def extends { readonly pattern: string },
	App extends AppContract = RuntimeApp,
	const Pattern extends ViewPattern<App> = ViewPattern<App>,
>(
	def: Def & RendererNeutralViewOptions<unknown, unknown, App, Pattern>,
): Readonly<Pick<Def, keyof Def & keyof RendererNeutralViewOptions>> &
	BrandedView;
export function brandRendererNeutralView(
	def: AdapterViewOptions,
): RendererNeutralViewDef {
	return defineAdapterView(def);
}

export function defineAdapterView<Component, ChildErrorComponent>(
	def: AdapterViewOptions<Component, ChildErrorComponent>,
	adapter?: {
		readonly componentFn: (component: Component) => unknown;
		readonly childErrorComponentFn: (
			component: ChildErrorComponent,
		) => unknown;
	},
): RendererNeutralViewDef {
	const { pattern, retainTimeMillis, component, childErrorComponent } = def;
	return Object.freeze({
		[VIEW_MARKER]: true,
		pattern,
		...captureViewBehavior(def),
		...(retainTimeMillis === undefined ? {} : { retainTimeMillis }),
		...(component === undefined
			? {}
			: {
					component:
						adapter === undefined
							? component
							: adapter.componentFn(component),
				}),
		...(childErrorComponent === undefined
			? {}
			: {
					childErrorComponent:
						adapter === undefined
							? childErrorComponent
							: adapter.childErrorComponentFn(
									childErrorComponent,
								),
				}),
	});
}

export function defineAdapterNotFoundView<Component>(
	def: AdapterNotFoundViewOptions<Component>,
	componentFn?: (component: Component) => unknown,
): RendererNeutralViewDef {
	const { component } = def;
	return Object.freeze({
		[VIEW_MARKER]: true,
		pattern: PATTERN_PROTOCOL.notFoundPattern,
		...captureViewBehavior(def),
		...(component === undefined
			? {}
			: {
					component:
						componentFn === undefined
							? component
							: componentFn(component),
				}),
	});
}

/** Returns whether `value` was branded as a view definition by `brandRendererNeutralView`. */
export function checkRendererNeutralView(
	value: unknown,
): value is RuntimeViewDef {
	return (
		typeof value === "object" &&
		value !== null &&
		Object.hasOwn(value, VIEW_MARKER)
	);
}

/** Context passed to a dedicated not-found view's `clientLoader`. */
export type NotFoundClientLoaderCtx<App extends AppContract> =
	ClientLoaderRoute<App> & {
		/** Reserved wire identity of the not-found view. */
		readonly pattern: NotFoundViewPattern;
		/** Empty dynamic params record. */
		readonly params: Readonly<Record<never, string>>;
		/** Empty splat segments array. */
		readonly splatValues: ReadonlyArray<string>;
		/** Always `undefined` because the not-found view takes no declared search input. */
		readonly input: undefined;
		/** Succeeds with the not-found server loader output, or `undefined` when client-only. */
		readonly serverOutput: Effect.Effect<NotFoundViewServerOutput<App>>;
	};

/** Prepares the not-found view with the same repeatable execution as `ClientLoaderFn`, including speculative prefetch. */
export type NotFoundClientLoaderFn<
	App extends AppContract,
	ClientOutput = unknown,
	R = Scope.Scope | VormaClient | ClientServices<App>,
> = (
	ctx: NotFoundClientLoaderCtx<App>,
) => Effect.Effect<ClientOutput, unknown, R>;

/** Generic definition of the dedicated not-found view. */
export type NotFoundViewDef<
	App extends AppContract,
	ClientOutput = unknown,
	Component = unknown,
> = BrandedView & {
	/** Reserved wire identity of the dedicated not-found view. */
	readonly pattern: NotFoundViewPattern;
	/** Component rendered for the dedicated not-found view. */
	readonly component?: Component;
	/** Optional client loader executed during page preparation for the not-found view. */
	readonly clientLoader?: (
		ctx: never,
	) => Effect.Effect<ClientOutput, unknown, any>;
	/** Optional pre-flight guard run before leaving a committed not-found page. */
	readonly beforeLeave?: BeforeLeaveFn<App, any>;
	/** Optional hook run before committing a page transition involving the not-found view. */
	readonly beforePageCommit?: BeforePageCommitFn<App, any>;
	/** Optional duration in milliseconds to retain a not-found page result for reuse. */
	readonly staleTimeMillis?: number;
};

/** Options accepted by a UI adapter's `createNotFoundView`. */
export type NotFoundViewOptions<App extends AppContract> = {
	/** Optional pre-flight guard run before leaving a committed not-found page. */
	readonly beforeLeave?: BeforeLeaveFn<App>;
	/** Optional hook run before committing a page transition involving the not-found view. */
	readonly beforePageCommit?: BeforePageCommitFn<App>;
	/** Optional duration in milliseconds to retain a not-found page result for reuse. */
	readonly staleTimeMillis?: number;
};

/** Props passed to a dedicated not-found view component. */
export type NotFoundViewProps<App extends AppContract, ClientOutput, Outlet> = {
	/** Reserved wire identity of the dedicated not-found view. */
	readonly pattern: NotFoundViewPattern;
	/** Empty dynamic params record. */
	readonly params: Readonly<Record<never, string>>;
	/** Empty splat segments array. */
	readonly splatValues: ReadonlyArray<string>;
	/** Always `undefined` because the not-found view takes no declared search input. */
	readonly input: undefined;
	/** Output returned by the not-found server loader, or `undefined` when client-only. */
	readonly serverOutput: NotFoundViewServerOutput<App>;
	/** Value returned by the not-found view's `clientLoader`, or `undefined` when absent. */
	readonly clientOutput: ClientOutput;
	/** Route-scoped Effect `Scope` owned by this mounted layer; closes strictly after unmount. */
	readonly scope: Scope.Scope;
	/** Ref-counted keyed resource helper shared between this layer's `clientLoader` and mounted view. */
	readonly retainResource: RetainResourceFn<App>;
	/** Renderer-specific outlet element or component. */
	readonly Outlet: Outlet;
};

/** The data that a view's component reads. */
export type RendererNeutralViewProps<
	App extends AppContract,
	Pattern extends ViewPattern<App>,
	Outlet,
> = Pattern extends string
	? {
			/** Route pattern of this view position. */
			readonly pattern: Pattern;
			/** Decoded named path parameters for this view position. */
			readonly params: PatternMatch<App, Pattern>["params"];
			/** Decoded splat path segments for this view position. */
			readonly splatValues: ReadonlyArray<string>;
			/** Decoded search and route input for this view position. */
			readonly input: ViewInputOf<App, Pattern>;
			/**
			 * Output returned by this view position's server loader: a ready value on
			 * `"blocking"` routes, a `LayerDataState` on `"immediate"` routes that have
			 * a server loader, or `undefined` on client-only routes.
			 */
			readonly serverOutput: ViewServerOutputPropOf<App, Pattern>;
			/**
			 * Output returned by this view position's `clientLoader`: a ready value on
			 * `"blocking"` routes, a `LayerDataState` on `"immediate"` routes, or
			 * `undefined` when the view defines no `clientLoader`.
			 */
			readonly clientOutput: ViewClientOutputPropOf<App, Pattern>;
			/**
			 * Route-scoped Effect `Scope` owned by this mounted layer, provided to every
			 * mounted view regardless of whether it defines a `clientLoader`. Stays open
			 * while the layer remains mounted or retained in the route cache. The
			 * frame releases its holds child first after unmount. Asynchronous
			 * cleanup can overlap across layers.
			 */
			readonly scope: Scope.Scope;
			/** The client loader and mounted view share one hold per declaration and key within a client generation. */
			readonly retainResource: RetainResourceFn<App>;
			/** Renderer-specific outlet element or component that renders the matched child view. */
			readonly Outlet: Outlet;
		}
	: never;
