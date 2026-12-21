import type * as Context from "effect/Context";
import type * as Effect from "effect/Effect";
import type * as Option from "effect/Option";
import type * as AsyncResult from "effect/reactivity/AsyncResult";
import type * as Atom from "effect/reactivity/Atom";
import type * as AtomRegistry from "effect/reactivity/AtomRegistry";
import type * as Result from "effect/Result";
import type { StreamEndpointOperation } from "./engine/endpoint-stream.ts";
import type {
	AppContract,
	CheckedApiEndpointCall,
	ApiEndpointSelector,
} from "./engine/generated-types.ts";
import type { WatchProjection } from "./engine/projection.ts";
import type {
	ClientServices,
	NavTarget,
	PagePattern,
	PatternMatch,
	ViewPattern,
	VormaClient,
	AssetPreloadError,
	ClientUnavailableError,
	InvalidTargetError,
	NavError,
	PrefetchError,
	ApiEndpointError,
	QueryEndpointError,
	LinkState,
	LinkStateRules,
	ApiEndpointSuccess,
	ClientState,
	NavOptions,
	NavResult,
	PageState,
	PrefetchResult,
	QueryAtomOptions,
	QueryEndpointSuccess,
	SyncUrlOptions,
	VormaClientService,
} from "./engine/public-client.ts";

/** Public operations specialized to one generated client contract. */
export type ClientBindings<App extends AppContract> = {
	/** Latest client state in the active atom registry. */
	readonly clientStateAtom: Atom.Atom<Option.Option<ClientState<App>>>;
	/** Tracks selection and navigation state for a link. */
	readonly getLinkStateAtom: {
		<const Pattern extends PagePattern<App> = never>(
			target: NavTarget<App, Pattern>,
			rules?: LinkStateRules,
		): Result.Result<Atom.Atom<LinkState>, InvalidTargetError>;
	};
	/** Tracks the current page match for a route pattern. */
	readonly getPatternMatchAtom: {
		<Pattern extends ViewPattern<App>>(
			pattern: Pattern,
		): Atom.Atom<Option.Option<PatternMatch<App, Pattern>>>;
	};
	/** Latest committed page state in the active atom registry. */
	readonly pageStateAtom: Atom.Atom<Option.Option<PageState<App>>>;
	/** Consume one event stream, with no automatic reconnection. */
	readonly streamApiEndpoint: StreamEndpointOperation<App, VormaClient>;
	/** Follow an authorized projection from a snapshot or from the stream itself. */
	readonly watchProjection: WatchProjection<App, VormaClient>;
	/** Calls a declared query or mutation and returns its typed response. */
	readonly callApiEndpoint: {
		<const Call extends ApiEndpointSelector>(
			call: CheckedApiEndpointCall<App, Call>,
		): Effect.Effect<
			ApiEndpointSuccess<App, Call>,
			ApiEndpointError<App, Call>,
			VormaClient
		>;
	};
	/** Atom runtime with the application's client services. */
	readonly clientRuntime: Atom.AtomRuntime<
		VormaClient | AtomRegistry.AtomRegistry | ClientServices<App>,
		ClientUnavailableError
	>;
	/** Navigates to a page target or href. */
	readonly navigate: {
		<const Pattern extends PagePattern<App> = never>(
			target: NavTarget<App, Pattern> & NavOptions,
		): Effect.Effect<NavResult, NavError, VormaClient>;
	};
	/** Prepares page data and code without committing a navigation. */
	readonly prefetch: {
		<const Pattern extends PagePattern<App> = never>(
			target: NavTarget<App, Pattern>,
		): Effect.Effect<PrefetchResult, PrefetchError, VormaClient>;
	};
	/** Downloads matched assets without running server or client loaders. */
	readonly preloadAssets: {
		<const Pattern extends PagePattern<App> = never>(
			target: NavTarget<App, Pattern>,
		): Effect.Effect<void, AssetPreloadError, VormaClient>;
	};
	/** Synchronizes application state with the current URL. */
	readonly syncUrl: {
		<E, R>(
			options: SyncUrlOptions<App, E, R>,
		): Effect.Effect<void, E | NavError, R | VormaClient>;
	};
	/** Builds an href from a typed target. */
	readonly toHref: {
		<const Pattern extends PagePattern<App> = never>(
			target: NavTarget<App, Pattern>,
		): Result.Result<string, InvalidTargetError>;
	};
	/** Returns the current selection and navigation state for a link. */
	readonly getLinkState: {
		<const Pattern extends PagePattern<App> = never>(
			state: ClientState<App>,
			target: NavTarget<App, Pattern>,
			rules?: LinkStateRules,
		): LinkState;
	};
	/** Returns the current page match for a route pattern, if present. */
	readonly getPatternMatch: {
		<Pattern extends ViewPattern<App>>(
			state: ClientState<App>,
			pattern: Pattern,
		): Option.Option<PatternMatch<App, Pattern>>;
	};
	/** Creates a reactive query. */
	readonly createQueryAtom: {
		<const Call extends ApiEndpointSelector & { readonly kind: "query" }>(
			input:
				| CheckedApiEndpointCall<App, Call>
				| Atom.Atom<Option.Option<CheckedApiEndpointCall<App, Call>>>,
			options?: QueryAtomOptions,
		): Atom.Atom<
			AsyncResult.AsyncResult<
				QueryEndpointSuccess<App, Call>,
				QueryEndpointError<App, Call> | ClientUnavailableError
			>
		>;
	};
	/** Effect service for the mounted client. */
	readonly VormaClient: Context.Service<VormaClient, VormaClientService<App>>;
};
