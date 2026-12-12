import type * as Effect from "effect/Effect";
import type * as Option from "effect/Option";
import type * as Scope from "effect/Scope";
import { CLIENT_SYMBOL_KEYS } from "../protocol/contract.ts";
import type {
	ClientServices,
	NotFoundViewPattern,
	NotFoundViewServerOutput,
	OrUndefined,
	PatternMatch,
	ErrorViewPattern,
	ErrorViewDeclaredErrorOf,
	ViewClientOutputOf,
	ViewClientOutputPropOf,
	ViewInputOf,
	ViewPattern,
	ViewServerLoaderPattern,
	ViewServerOutputOf,
	ViewServerOutputPropOf,
} from "../protocol/generated-types.ts";
import type { VormaClient } from "./coordinator.ts";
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

type ClientLoaderRoute = {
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
	readonly getServerOutput: <Target extends ViewServerLoaderPattern>(
		pattern: Target,
	) => Effect.Effect<Option.Option<ViewServerOutputOf<Target>>>;
	/** The client loader and its mounted view share one hold per resource and key. */
	readonly retainResource: RetainResourceFn;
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
 * including their server and client loader outputs and resources. `getServerOutput` reads that
 * same snapshot for these positions. Within the pack, a local sibling change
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
export type ClientLoaderCtx<Pattern extends ViewPattern = ViewPattern> =
	ClientLoaderRoute & {
		/** Route pattern of this view position. */
		readonly pattern: Pattern;
		/** Decoded named path parameters for this view position. */
		readonly params: PatternMatch<Pattern>["params"];
		/** Decoded splat path segments for this view position. */
		readonly splatValues: ReadonlyArray<string>;
		/** Decoded search and route input for this view position. */
		readonly input: ViewInputOf<Pattern>;
		/**
		 * Resolves with this position's output, or undefined for a local route
		 * without a server loader. If preparation excludes this position, the
		 * effect stays pending until Vorma interrupts the client loader.
		 */
		readonly serverOutput: Effect.Effect<ViewServerOutputOf<Pattern>>;
	};

/** Effect-returning client loader function for a view position. */
export type ClientLoaderFn<
	Pattern extends ViewPattern = ViewPattern,
	ClientOutput = unknown,
	// oxlint-disable-next-line typescript/no-redundant-type-constituents -- ClientServices is augmented in generated app types.
	R = Scope.Scope | VormaClient | ClientServices,
> = (ctx: ClientLoaderCtx<Pattern>) => Effect.Effect<ClientOutput, unknown, R>;

/** Context passed to a `beforeLeave` pre-flight navigation guard. */
export type BeforeLeaveCtx = {
	/** Whether the leave was triggered by programmatic navigation or browser history traversal. */
	readonly reason: "nav" | "popstate";
	/** Committed page state before leaving. */
	readonly current: PageState;
	/** Destination URL that the navigation targets. */
	readonly destinationHref: string;
};

/**
 * Pre-flight guard invoked before server preparation starts for a navigation
 * or history traversal. Only views above a page error can guard departure.
 * Succeeding with `CancelPageCommit` cancels the navigation without sending
 * a network request.
 */
// oxlint-disable-next-line typescript/no-redundant-type-constituents -- ClientServices is augmented in generated app types.
export type BeforeLeaveFn<R = VormaClient | ClientServices> = (
	ctx: BeforeLeaveCtx,
) => Effect.Effect<void | CancelPageCommit, unknown, R>;

/** Context passed to a `beforePageCommit` transition hook. */
export type BeforePageCommitCtx = {
	/** Cause of the pending page commit. */
	readonly reason: Exclude<CommitReason, "boot">;
	/**
	 * The view is in the current page only, the next page only, or both.
	 * A failed view and its descendants are absent from that page.
	 */
	readonly presence: "leaving" | "arriving" | "staying";
	/** Page state committed before this transition. */
	readonly current: PageState;
	/** Prepared page state that will commit if the hook does not cancel. */
	readonly next: PageState;
};

/**
 * Hook invoked before a page commit for each view in the current or next page
 * that defines `beforePageCommit`. Succeeding with `CancelPageCommit` cancels
 * the commit and restores browser history for a cancelled traversal.
 */
// oxlint-disable-next-line typescript/no-redundant-type-constituents -- ClientServices is augmented in generated app types.
export type BeforePageCommitFn<R = VormaClient | ClientServices> = (
	ctx: BeforePageCommitCtx,
) => Effect.Effect<void | CancelPageCommit, unknown, R>;

const VIEW_MARKER: unique symbol = Symbol(CLIENT_SYMBOL_KEYS.view);

type ViewRetention = {
	/**
	 * Vorma can reuse this layer for this many milliseconds per destination
	 * (path and query). Revisits keep the original expiration time. A blocking
	 * revisit can skip the server request while every matched layer is fresh.
	 * Immediate transitions check each entering layer independently.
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
 * adapters. `Component` is the component type of the application's renderer.
 *
 * @vormaViewDef The build identifies view definitions through this declaration.
 */
export type ViewDef<
	Pattern extends ViewPattern = ViewPattern,
	ClientOutput = unknown,
	Component = unknown,
	ChildErrorComponent = Component,
> = ViewRetention & {
	/** Route pattern matched by this view definition. */
	readonly pattern: Pattern;
	/** Absent for a pass-through view, which renders only its `Outlet`. */
	readonly component?: Component;
	/** Renders a descendant failure when no closer error component handles it. */
	readonly childErrorComponent?: ChildErrorComponent;
	/** Optional client loader executed during page preparation for this view position. */
	readonly clientLoader?: (
		ctx: never,
	) => Effect.Effect<ClientOutput, unknown, any>;
	/** Optional pre-flight guard run before leaving a committed page that contains this view. */
	readonly beforeLeave?: BeforeLeaveFn<any>;
	/** Optional hook run before committing a page transition involving this view. */
	readonly beforePageCommit?: BeforePageCommitFn<any>;
};

/** A layout can handle errors from any descendant route. */
export type ChildErrorProps = {
	/** Narrow the declared error payload before using it. */
	readonly error: PageError<unknown>;
};

/** Options accepted by a renderer adapter's `createView`. */
export type ViewOptions<Pattern extends ViewPattern = ViewPattern> =
	ViewRetention & {
		/** Route pattern matched by this view. */
		readonly pattern: Pattern;
		/** Optional pre-flight guard run before leaving a committed page that contains this view. */
		readonly beforeLeave?: BeforeLeaveFn;
		/** Optional hook run before committing a page transition involving this view. */
		readonly beforePageCommit?: BeforePageCommitFn;
	};

/** What a view's component receives for `Pattern` and its own `ClientOutput`. */
export type ViewProps<
	Pattern extends ViewPattern,
	ClientOutput,
	Outlet,
	HasClientLoader extends boolean = [ClientOutput] extends [undefined]
		? false
		: true,
> = Omit<RendererNeutralViewProps<Pattern, Outlet>, "clientOutput"> & {
	/**
	 * Value returned by this view's `clientLoader`, wrapped in `LayerDataState`
	 * for `"immediate"` routes, or `undefined` when the view defines none.
	 */
	readonly clientOutput: ViewClientOutputPropOf<
		Pattern,
		ClientOutput,
		HasClientLoader
	>;
};

/** An error component receives its own route's typed failure. */
export type ErrorViewProps<Pattern extends ErrorViewPattern> = {
	/** The first failure at this route position. */
	readonly error: PageError<ErrorViewDeclaredErrorOf<Pattern>>;
};

const ERROR_VIEW_MARKER = Symbol(CLIENT_SYMBOL_KEYS.errorView);

/** Defines an error module independently of a route's successful view. */
export function defineErrorView<
	const Pattern extends ErrorViewPattern,
	Component,
>(def: { readonly pattern: Pattern; readonly component: Component }) {
	return Object.defineProperty(def, ERROR_VIEW_MARKER, { value: true });
}

export function checkErrorView(
	value: unknown,
): value is { readonly pattern: string; readonly component: unknown } {
	return (
		typeof value === "object" &&
		value !== null &&
		Object.hasOwn(value, ERROR_VIEW_MARKER) &&
		"component" in value &&
		value.component != null
	);
}

/**
 * A view as the core reads it. `Component` is the component type of the
 * application's renderer, which the core never inspects. A definition without
 * a component is a pass-through view.
 */
export type RendererNeutralViewDef<
	Component = unknown,
	ChildErrorComponent = Component,
> = ViewRetention & {
	/** Route pattern matched by this view definition. */
	readonly pattern: string;
	/** Absent for a pass-through view, which renders only its `Outlet`. */
	readonly component?: Component;
	/** Renders a descendant failure when no closer error component handles it. */
	readonly childErrorComponent?: ChildErrorComponent;
	/** Optional client loader executed during page preparation for this view position. */
	readonly clientLoader?: (
		ctx: ClientLoaderCtx,
	) => Effect.Effect<unknown, unknown, any>;
	/** Optional pre-flight guard run before leaving a committed page that contains this view. */
	readonly beforeLeave?: BeforeLeaveFn<any>;
	/** Optional hook run before committing a page transition involving this view. */
	readonly beforePageCommit?: BeforePageCommitFn<any>;
};

/** Marks a view definition so that a module's default export can be recognized as a view. */
export function brandRendererNeutralView<Def extends object>(def: Def): Def {
	Object.defineProperty(def, VIEW_MARKER, { value: true });
	return def;
}

/** Returns whether `value` was branded as a view definition by `brandRendererNeutralView`. */
export function checkRendererNeutralView(
	value: unknown,
): value is RendererNeutralViewDef {
	return (
		typeof value === "object" &&
		value !== null &&
		Object.hasOwn(value, VIEW_MARKER)
	);
}

/** Context passed to a dedicated not-found view's `clientLoader`. */
export type NotFoundClientLoaderCtx = ClientLoaderRoute & {
	/** Reserved wire identity of the not-found view. */
	readonly pattern: NotFoundViewPattern;
	/** Empty dynamic params record. */
	readonly params: Readonly<Record<never, string>>;
	/** Empty splat segments array. */
	readonly splatValues: ReadonlyArray<string>;
	/** Always `undefined` because the not-found view takes no declared search input. */
	readonly input: undefined;
	/** Succeeds with the not-found server loader output, or `undefined` when client-only. */
	readonly serverOutput: Effect.Effect<NotFoundViewServerOutput>;
};

/** Effect-returning client loader function for the dedicated not-found view. */
export type NotFoundClientLoaderFn<
	ClientOutput = unknown,
	// oxlint-disable-next-line typescript/no-redundant-type-constituents -- ClientServices is augmented in generated app types.
	R = Scope.Scope | VormaClient | ClientServices,
> = (ctx: NotFoundClientLoaderCtx) => Effect.Effect<ClientOutput, unknown, R>;

/** Generic definition of the dedicated not-found view. */
export type NotFoundViewDef<ClientOutput = unknown, Component = unknown> = {
	/** Reserved wire identity of the dedicated not-found view. */
	readonly pattern: NotFoundViewPattern;
	/** Component rendered for the dedicated not-found view. */
	readonly component?: Component;
	/** Optional client loader executed during page preparation for the not-found view. */
	readonly clientLoader?: (
		ctx: never,
	) => Effect.Effect<ClientOutput, unknown, any>;
	/** Optional pre-flight guard run before leaving a committed not-found page. */
	readonly beforeLeave?: BeforeLeaveFn<any>;
	/** Optional hook run before committing a page transition involving the not-found view. */
	readonly beforePageCommit?: BeforePageCommitFn<any>;
	/** Optional duration in milliseconds to retain a not-found page result for reuse. */
	readonly staleTimeMillis?: number;
};

/** Options accepted by a renderer adapter's `createNotFoundView`. */
export type NotFoundViewOptions = {
	/** Optional pre-flight guard run before leaving a committed not-found page. */
	readonly beforeLeave?: BeforeLeaveFn;
	/** Optional hook run before committing a page transition involving the not-found view. */
	readonly beforePageCommit?: BeforePageCommitFn;
	/** Optional duration in milliseconds to retain a not-found page result for reuse. */
	readonly staleTimeMillis?: number;
};

/** Props passed to a dedicated not-found view component. */
export type NotFoundViewProps<ClientOutput, Outlet> = {
	/** Reserved wire identity of the dedicated not-found view. */
	readonly pattern: NotFoundViewPattern;
	/** Empty dynamic params record. */
	readonly params: Readonly<Record<never, string>>;
	/** Empty splat segments array. */
	readonly splatValues: ReadonlyArray<string>;
	/** Always `undefined` because the not-found view takes no declared search input. */
	readonly input: undefined;
	/** Output returned by the not-found server loader, or `undefined` when client-only. */
	readonly serverOutput: NotFoundViewServerOutput;
	/** Value returned by the not-found view's `clientLoader`, or `undefined` when absent. */
	readonly clientOutput: ClientOutput;
	/** Route-scoped Effect `Scope` owned by this mounted layer; closes strictly after unmount. */
	readonly scope: Scope.Scope;
	/** Ref-counted keyed resource helper shared between this layer's `clientLoader` and mounted view. */
	readonly retainResource: RetainResourceFn;
	/** Renderer-specific outlet element or component. */
	readonly Outlet: Outlet;
};

/** The data that a view's component reads. */
export type RendererNeutralViewProps<Pattern extends ViewPattern, Outlet> = {
	/** Route pattern of this view position. */
	readonly pattern: Pattern;
	/** Decoded named path parameters for this view position. */
	readonly params: PatternMatch<Pattern>["params"];
	/** Decoded splat path segments for this view position. */
	readonly splatValues: ReadonlyArray<string>;
	/** Decoded search and route input for this view position. */
	readonly input: ViewInputOf<Pattern>;
	/**
	 * Output returned by this view position's server loader: a ready value on
	 * `"blocking"` routes, a `LayerDataState` on `"immediate"` routes that have
	 * a server loader, or `undefined` on client-only routes.
	 */
	readonly serverOutput: ViewServerOutputPropOf<Pattern>;
	/**
	 * Output returned by this view position's `clientLoader`: a ready value on
	 * `"blocking"` routes, a `LayerDataState` on `"immediate"` routes, or
	 * `undefined` when the view defines no `clientLoader`.
	 */
	readonly clientOutput: OrUndefined<ViewClientOutputOf<Pattern>>;
	/**
	 * Route-scoped Effect `Scope` owned by this mounted layer, provided to every
	 * mounted view regardless of whether it defines a `clientLoader`. Stays open
	 * while the layer remains mounted or retained in the route cache. The
	 * frame releases its holds child first after unmount. Asynchronous
	 * cleanup can overlap across layers.
	 */
	readonly scope: Scope.Scope;
	/** The client loader and mounted view share one hold per declaration and key within a client generation. */
	readonly retainResource: RetainResourceFn;
	/** Renderer-specific outlet element or component that renders the matched child view. */
	readonly Outlet: Outlet;
};
