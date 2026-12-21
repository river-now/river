import type * as Clock from "effect/Clock";
import type * as Effect from "effect/Effect";
import type * as Exit from "effect/Exit";
import type * as Layer from "effect/Layer";
import type * as Option from "effect/Option";
import type * as AtomRegistry from "effect/reactivity/AtomRegistry";
import type * as Result from "effect/Result";
import type * as Schedule from "effect/Schedule";
import type * as Scope from "effect/Scope";
import type * as Stream from "effect/Stream";
import type { FailureSource, RedirectStatus } from "../protocol/contract.ts";
import type { VormaClient } from "./coordinator.ts";
import type { StreamEndpointOperation } from "./endpoint-stream.ts";
import type {
	ApiEndpointError,
	AssetPreloadError,
	ClientBootError,
	InvalidTargetError,
	NavError,
	PrefetchError,
	RevalidationError,
} from "./errors.ts";
import type { AppContract, RuntimeApp } from "./generated-types.ts";
import type {
	AnyApiEndpointCall,
	AnyPatternMatch,
	ApiEndpointOutputOf,
	LayerDataState,
	MutationApiEndpointCall,
	NavTarget,
	PageError,
	PagePattern,
	PageTarget,
	QueryApiEndpointCall,
	CheckedApiEndpointCall,
	ApiEndpointSelector,
	TransitionMode,
} from "./generated-types.ts";
import type { NavigationHost } from "./host.ts";
import type { WatchProjection } from "./projection.ts";
import type { BeforeLeaveFn, CancelPageCommit } from "./views.ts";

/*
Public Effect-first result, state, event, service, and option types for
`@vorma/client`.
*/

declare const API_ENDPOINT_CALL_ID: unique symbol;

/** An opaque identity that Vorma assigns to one endpoint call. */
export type ApiEndpointCallId = string & {
	readonly [API_ENDPOINT_CALL_ID]: true;
};

// Pages and errors

export type { LayerDataState, PageError, TransitionMode };

/** Event that caused the committed page state to be produced. */
export type CommitReason = "boot" | "nav" | "popstate" | "revalidation";

/** The committed page. */
export type PageState<App extends AppContract> = {
	/** Canonical URL of the committed page. */
	readonly href: string;
	/** Stable cross-browser key identifying this history entry, or `undefined` when unavailable. */
	readonly historyEntryKey: string | undefined;
	/** History state of the committed entry, or `undefined` when the entry has none. */
	readonly historyState: unknown;
	/** Matched views from the root down, ending before any failed position. */
	readonly matches: ReadonlyArray<AnyPatternMatch<App>>;
	/** Active page error if the page failed at a view position, or `undefined` on success. */
	readonly error: PageError | undefined;
	/** Reason this page state was committed. */
	readonly commitReason: CommitReason;
};

/** A page's identity without its data, as client loaders receive it. */
export type PatternMatchSummary = {
	/** Route pattern of the matched view position. */
	readonly pattern: string;
	/** Decoded named path parameters for this position. */
	readonly params: Readonly<Record<string, string>>;
	/** Decoded splat path segments for this position. */
	readonly splatValues: ReadonlyArray<string>;
	/** Decoded route and search input for this position. */
	readonly input: unknown;
};

/**
 * The route from a page response or local preparation. Client loader and
 * render failures do not change this result.
 */
export type PreparedRoute =
	/** Vorma prepared the whole route, including a dedicated not-found view when applicable. */
	| {
			readonly kind: "complete";
			/** All matches from the root through the leaf. */
			readonly matches: ReadonlyArray<PatternMatchSummary>;
	  }
	/** The server reported a failure at a route position. */
	| {
			readonly kind: "failed";
			/** Matches from the root up to but excluding the failed position. This array can be empty. */
			readonly prefix: ReadonlyArray<PatternMatchSummary>;
	  };

// Navigation, prefetch, and revalidation success outcomes

/** Trigger that initiated a client navigation. */
export type NavSource = "navigate" | "popstate" | "redirect";

/** Successful outcome of a client navigation attempt. */
export type NavResult =
	/** The destination page committed and replaced the active page. */
	| {
			readonly kind: "committed";
			/** Canonical URL of the committed destination page. */
			readonly href: string;
	  }
	/** The destination matched the active page without requiring a commit. */
	| {
			readonly kind: "unchanged";
			/** Canonical URL of the unchanged page. */
			readonly href: string;
	  }
	/** A newer navigation replaced this navigation before it committed. */
	| { readonly kind: "superseded" }
	/** A transition hook, `commitPageFn` or explicit invalidation without a fresh read cancelled the commit. */
	| { readonly kind: "cancelled" }
	/** Another origin, a refused build, or a response that is not Vorma's triggered a full document navigation. */
	| {
			readonly kind: "document-nav";
			/** Target URL handed off to browser document navigation. */
			readonly href: string;
	  };

/** Successful outcome of a route prefetch attempt. */
export type PrefetchResult =
	/** The route data and modules are prepared and ready in the prefetch cache. */
	| { readonly kind: "ready" }
	/** The target is already the committed page or the page being navigated to. */
	| { readonly kind: "not-needed" }
	/** Interruption, revalidation, or invalidation retired this prefetch. */
	| { readonly kind: "superseded" }
	/** An active navigation adopted this in-flight prefetch. */
	| { readonly kind: "taken-by-nav" };

/** Category describing why a page or query revalidation failed. */
export type RevalidationFailureReason = "page" | "query" | "build-skew";

/** Successful outcome of a page or query revalidation attempt. */
export type RevalidationResult =
	/** Revalidation completed and refreshed active data. */
	| { readonly kind: "revalidated" }
	/** The refresh stopped before all selected reads completed. This includes
	 * a cancelled commit, invalidation or document departure. If the browser
	 * accepted departure during Back or Forward, page refreshes stay cancelled
	 * until a navigation settles the entry. Independent queries can still run. */
	| { readonly kind: "cancelled" };

// Endpoint call success outcomes

type ApiEndpointSuccessCommon = {
	/** Opaque identifier assigned to this API endpoint call. */
	readonly callId: ApiEndpointCallId;
	/** HTTP status code returned by the server. */
	readonly status: number;
	/** HTTP response headers returned by the server. */
	readonly headers: Headers;
};

/** Successful result of a query API endpoint call. */
export type QueryEndpointSuccess<
	App extends AppContract,
	Call extends ApiEndpointSelector & { readonly kind: "query" } =
		QueryApiEndpointCall<App>,
> = ApiEndpointSuccessCommon & {
	readonly kind: "success";
	/** Decoded output payload returned by the query endpoint. */
	readonly output: ApiEndpointOutputOf<App, Call>;
};

/** Successful result of a mutation API endpoint call. */
export type MutationEndpointSuccess<
	App extends AppContract,
	Call extends ApiEndpointSelector & { readonly kind: "mutation" } =
		MutationApiEndpointCall<App>,
> =
	/** The mutation completed and returned an output payload. */
	| (ApiEndpointSuccessCommon & {
			readonly kind: "success";
			/** Decoded output payload returned by the mutation endpoint. */
			readonly output: ApiEndpointOutputOf<App, Call>;
			/** Present when the mutation scheduled post-dispatch revalidation. */
			readonly revalidation: Option.Option<
				Effect.Effect<RevalidationResult, RevalidationError>
			>;
	  })
	/** The mutation completed with a redirect directive to another page. */
	| {
			readonly kind: "redirect";
			/** Opaque identifier assigned to this mutation call. */
			readonly callId: ApiEndpointCallId;
			/** Destination URL returned by the redirect response. */
			readonly href: string;
			/** HTTP redirect status code returned by the server, when present. */
			readonly redirectStatus: RedirectStatus | undefined;
			/** Effect that executes the client navigation to `href`. */
			readonly nav: Effect.Effect<NavResult, NavError>;
			/** Present when the mutation scheduled post-dispatch revalidation. */
			readonly revalidation: Option.Option<
				Effect.Effect<RevalidationResult, RevalidationError>
			>;
	  };

/** Successful result type for an API endpoint call, narrowed by query versus mutation. */
export type ApiEndpointSuccess<
	App extends AppContract,
	Call extends ApiEndpointSelector = AnyApiEndpointCall<App>,
> = Call extends ApiEndpointSelector & { readonly kind: "mutation" }
	? MutationEndpointSuccess<App, Call>
	: Call extends ApiEndpointSelector & { readonly kind: "query" }
		? QueryEndpointSuccess<App, Call>
		: never;

// Reactive state snapshots

/**
 * A server reported a different build or refused the request for build skew.
 * Page responses from another build invalidate cached routes and server packs.
 * Endpoint requests use the API contract and protocol versions separately.
 */
export type BuildSkew = {
	/** Build identifier embedded in this running browser client. */
	readonly clientBuildId: string;
	/** The server build ID, or undefined if the response omitted it. */
	readonly serverBuildId: string | undefined;
	/** URL of the request that encountered build skew. */
	readonly requestedHref: string;
	/** Kind of page request that encountered build skew. */
	readonly requestKind: PageRequestKind;
	/** HTTP status code of the response. */
	readonly status: number;
};

/** Requests that negotiate the page build, including asset-only reads. */
export type PageRequestKind =
	| "nav"
	| "prefetch"
	| "asset-preload"
	| "revalidation";

/** Kind of HTTP request that Vorma issues to the server. */
export type RequestKind =
	| PageRequestKind
	| "live-invalidation"
	| "query"
	| "mutation";

/** Snapshot of an in-flight navigation. */
export type PendingNav = {
	/** Destination URL of the pending navigation. */
	readonly href: string;
	/** Trigger that initiated the pending navigation. */
	readonly source: NavSource;
	/** True when this navigation is excluded from triggering the work indicator. */
	readonly skipWorkIndicator: boolean;
};

/** Reactive navigation state snapshot. */
export type NavState = {
	/** Pending navigation, or `Option.none()` when idle. */
	readonly pending: Option.Option<PendingNav>;
	/** Exit of the most recently completed navigation, or `Option.none()` before any navigation settles. */
	readonly lastResult: Option.Option<Exit.Exit<NavResult, NavError>>;
};

/** Reactive revalidation lifecycle state snapshot. */
export type RevalidationState = {
	/** Exit of the most recently settled revalidation, or `Option.none()` before any revalidation finishes. */
	readonly lastResult: Option.Option<
		Exit.Exit<RevalidationResult, RevalidationError>
	>;
} & (
	| {
			/** No revalidation is scheduled, running, or waiting for retry. */
			readonly phase: "idle";
	  }
	/** A debounced revalidation is queued to run shortly. */
	| {
			readonly phase: "scheduled";
			/** True when the scheduled revalidation is excluded from the work indicator. */
			readonly skipWorkIndicator: boolean;
	  }
	/** A revalidation request is actively running. */
	| {
			readonly phase: "running";
			/** True when the running revalidation is excluded from the work indicator. */
			readonly skipWorkIndicator: boolean;
	  }
	/** A suspended demand awaits another trigger after failure or cancellation. */
	| {
			readonly phase: "suspended";
			/** True when the suspended revalidation is excluded from the work indicator. */
			readonly skipWorkIndicator: boolean;
	  }
);

/** Snapshot of an in-flight API endpoint call. */
export type ActiveApiEndpointCall = {
	/** Opaque identifier assigned to this active call. */
	readonly callId: ApiEndpointCallId;
	/** Whether this call targets a query or mutation endpoint. */
	readonly kind: "query" | "mutation";
	/** HTTP method of the endpoint call. */
	readonly method: string;
	/** Route pattern of the target endpoint. */
	readonly pattern: string;
	/** Request URL once the request is built, or `undefined` while preparing. */
	readonly href: string | undefined;
	/** Lifecycle phase of the call (`preparing` before dispatch, `sent` while awaiting a response). */
	readonly phase: "preparing" | "sent";
	/** True when this call is excluded from triggering the work indicator. */
	readonly skipWorkIndicator: boolean;
};

/** Reactive snapshot of background client work and the global work indicator. */
export type WorkState = {
	/** Active route prefetches identified by destination URL. */
	readonly prefetches: ReadonlyArray<{ readonly href: string }>;
	/** Active query and mutation endpoint calls. */
	readonly apiEndpointCalls: ReadonlyArray<ActiveApiEndpointCall>;
	/** True while the global work indicator is active after its timing rules apply. */
	readonly workIndicatorActive: boolean;
};

/** Point-in-time aggregate snapshot of all Vorma client state. */
export type ClientState<App extends AppContract> = {
	/** Committed page state. */
	readonly page: PageState<App>;
	/** Pending navigation, or `undefined` when no navigation is in flight. */
	readonly nav: PendingNav | undefined;
	/** Exit of the most recently settled navigation, or `undefined` before any navigation finishes. */
	readonly lastNavResult: Exit.Exit<NavResult, NavError> | undefined;
	/** Active revalidation lifecycle state. */
	readonly revalidation: RevalidationState;
	/** A mutation deferred background reads. A successful full revalidation
	 * that starts after the last such mutation clears this flag. */
	readonly hasDeferredMutationRefresh: boolean;
	/** Active route prefetches identified by destination URL. */
	readonly prefetches: ReadonlyArray<{ readonly href: string }>;
	/** Active query and mutation endpoint calls. */
	readonly apiEndpointCalls: ReadonlyArray<ActiveApiEndpointCall>;
	/** State of the global work indicator after its timing rules apply. */
	readonly workIndicator: { readonly active: boolean };
	/** The latest build mismatch, or `undefined` if the client has observed none. */
	readonly buildSkew: BuildSkew | undefined;
};

/** Diagnostic fields from an endpoint call, without payloads, headers, or executable effects. */
export type ApiEndpointSettlement =
	| {
			/** The endpoint returned a successful response. */
			readonly outcome: "success";
			/** HTTP response status. */
			readonly status: number;
	  }
	| {
			/** The mutation returned a redirect. */
			readonly outcome: "redirect";
			/** Redirect status when the server supplied it. */
			readonly status: RedirectStatus | undefined;
	  }
	| {
			/** The call failed with a typed error. */
			readonly outcome: "failure";
			/** Tag of the typed endpoint error. */
			readonly errorTag: ApiEndpointError<RuntimeApp>["_tag"];
			/** HTTP status when the endpoint error includes one. */
			readonly status: number | undefined;
	  }
	| {
			/** Vorma stopped waiting for the call before it returned a result. */
			readonly outcome: "interrupted";
	  };

/** Event emitted on `VormaClientService.events`. */
export type ClientEvent =
	/** A possible write retired cached results. Call revalidate to refresh the displayed data. */
	| (Pick<ActiveApiEndpointCall, "method" | "pattern"> & {
			readonly kind: "mutation-refresh-deferred";
	  })
	/** The subscriber missed events. The next event is the oldest one still available. */
	| {
			readonly kind: "events-missed";
			/** Number of events that this subscriber missed. */
			readonly count: number;
	  }
	/** An API endpoint call finished. The direct caller receives the full result. */
	| (Pick<ActiveApiEndpointCall, "callId" | "method" | "pattern" | "phase"> &
			ApiEndpointSettlement & {
				readonly kind: "api-endpoint-call-settled";
			})
	/** A client subsystem reported a failure for observability. */
	| {
			readonly kind: "failure-reported";
			/** Subsystem that reported the failure. */
			readonly source: FailureSource;
			/** Full failure for explicit subscribers. Treat as private application data. */
			readonly cause: unknown;
	  };

// Options

/** Context passed to `PrepareRequestFn` before Vorma dispatches a request. */
export type PrepareRequestCtx = {
	/** A copy of the outgoing request. You can edit its headers in place. */
	readonly request: Request;
	/** Kind of Vorma request being prepared. */
	readonly requestKind: RequestKind;
	/** Endpoint call identifier for query or mutation requests, or `undefined` for page and live invalidation requests. */
	readonly callId: ApiEndpointCallId | undefined;
};

/**
 * Return a prepared request, for example with an authorization header.
 * Preserve the method, Vorma headers, Accept and Last-Event-ID, including
 * their absence. Page and asset requests must keep Vorma's query keys and
 * values. Requests carrying coherence proofs must stay on the same origin.
 * Preserve cache-only and no-store restrictions. For endpoints and live
 * subscriptions, also preserve the server URL and content type. Vorma
 * sends the original payload with the prepared headers and options.
 */
export type PrepareRequestFn<R = never> = (
	ctx: PrepareRequestCtx,
) => Effect.Effect<Request, unknown, R>;

/** Context passed to `CommitPageFn` when committing a prepared page transition. */
export type CommitPageCtx<App extends AppContract> = {
	/** Cause of the pending page commit. */
	readonly reason: Exclude<CommitReason, "boot">;
	/** Page state committed before this transition. */
	readonly current: PageState<App>;
	/** Prepared page state that will commit when `commit()` is called. */
	readonly next: PageState<App>;
	/** Writes history, applies the document, and swaps the page, synchronously. */
	readonly commit: () => void;
};

/**
 * Decides how each page commit happens. It must call `commit` or return
 * `CancelPageCommit` before it succeeds; otherwise the commit fails.
 */
export type CommitPageFn<App extends AppContract, R = never> = (
	ctx: CommitPageCtx<App>,
) => Effect.Effect<void | CancelPageCommit, unknown, R>;

/** Timing and filtering for the global work indicator. Durations must be finite numbers from 0 through 2,147,483,647 milliseconds. */
export type WorkIndicatorOptions = {
	/** The indicator starts after this much continuous work. Defaults to 12 milliseconds. */
	readonly startDelayMillis?: number;
	/** The indicator waits at least this long after work ends before stopping. Defaults to 12 milliseconds. */
	readonly stopDelayMillis?: number;
	/** Minimum time that the indicator stays active after it starts. Defaults to 0 milliseconds. */
	readonly minActiveMillis?: number;
	/** Excludes navigations from activating the work indicator when true. */
	readonly skipNavs?: boolean;
	/** Excludes revalidations from activating the work indicator when true. */
	readonly skipRevalidations?: boolean;
	/** Excludes API endpoint calls from activating the work indicator when true. */
	readonly skipApiEndpointCalls?: boolean;
};

/** Configuration for automatic page revalidation when the browser window regains focus. */
export type RevalidateOnWindowFocusOptions = {
	/**
	 * A window focus revalidates a page once this much time has passed since
	 * its server answer was first prepared. A local navigation uses the oldest
	 * loader output that it reuses, or its own preparation time if it reuses none.
	 * Must be finite and zero or more. Boot fails otherwise. A positive
	 * threshold requires a known elapsed time. If the clock fails, Vorma
	 * reports the failure and skips focus refresh until it can establish
	 * that age. Zero requires no clock reading.
	 */
	readonly focusRevalidateStaleMillis: number;
	/** Excludes window-focus revalidations from activating the work indicator when true. */
	readonly skipWorkIndicator?: boolean;
};

/** Options for a page and query revalidation. */
export type RevalidationOptions = {
	/** Excludes the revalidation from the work indicator. */
	readonly skipWorkIndicator?: boolean | undefined;
};

/** Options of a navigation. */
export type NavOptions = {
	/** Replaces the history entry instead of adding one. */
	readonly replace?: boolean | undefined;
	/** A URL hash still scrolls to its target when false. */
	readonly scrollToTop?: boolean | undefined;
	/** False disables hash scrolling independently of scrolling to the top. */
	readonly scrollToHash?: boolean | undefined;
	/** Must be structured-cloneable. Store metadata alongside binary data
	 * because cloning discards custom properties on buffers and their views.
	 * Repeating a push to the current URL keeps the existing entry when
	 * Vorma can verify identical state. Opaque values such as Blobs and Errors,
	 * and shared or resizable buffers, cannot establish equality across clones.
	 * In that case a push adds an entry and a restored clone is handled as an
	 * independent traversal. */
	readonly historyState?: unknown;
	/** Excludes this navigation from activating the work indicator when true. */
	readonly skipWorkIndicator?: boolean | undefined;
	/** Forces a server round trip even when only explicitly declared client-only query parameters changed. */
	readonly forceServerPreparation?: boolean | undefined;
};

/**
 * Without filters, Vorma invalidates page and query caches and prefetches
 * and starts a new generation for declared resources. Vorma interrupts pending
 * acquisitions. Old views keep existing holds until they unmount and cannot
 * acquire resources from the new generation. Use a client Effect service for
 * state that must survive full invalidation.
 *
 * Filtered invalidation refreshes only the selected data. If a pending
 * navigation matches, Vorma reads the page again before it can commit. Vorma
 * checks route patterns when the server identifies them. Filtered invalidation
 * and ordinary revalidation preserve the resource generation.
 *
 * After invalidation, later page and query GETs from this running client
 * revalidate HTTP cache entries, including for inactive destinations.
 * Each new client starts with the server's HTTP freshness policy. Require
 * revalidation or no storage for account-sensitive data across reloads.
 */
export type InvalidateClientDataOptions = {
	/** Specific destination hrefs for which cached blocking page entries and immediate layer entries are invalidated. */
	readonly destinations?: ReadonlyArray<string> | undefined;
	/** Route patterns for which cached blocking page entries and immediate per-layer SWR entries are invalidated. */
	readonly patterns?: ReadonlyArray<string> | undefined;
	/** Endpoint patterns for which cached query entries and active `createQueryAtom` queries are invalidated. */
	readonly endpoints?: ReadonlyArray<string> | undefined;
	/**
	 * Evicts matching data without starting page or query requests. Vorma
	 * cancels a matching pending navigation and discards late replies. Full
	 * invalidation also resets watched queries to idle. The mounted page
	 * stays visible until the application replaces it.
	 */
	readonly skipRevalidate?: boolean | undefined;
};

/** Options of `createQueryAtom`. */
export type QueryAtomOptions = {
	/**
	 * Vorma reuses a settled query answer for this many milliseconds before
	 * refetching. The default is 0. A finite delay must be nonnegative.
	 * Set the delay to `Infinity` to cache until explicit invalidation,
	 * revalidation, a generation change, disposal, or cache eviction.
	 * Only queries that explicitly allow public response reuse can share work
	 * or cache answers. A request preparation hook disables both.
	 */
	readonly staleTimeMillis?: number;
	/** By default, Vorma keeps a reusable answer while refreshing the same
	 * query within a session. The endpoint and response must allow reuse.
	 * A request preparation hook prevents reuse. Set this option to false
	 * to withhold the stale answer during refresh. */
	readonly staleWhileRevalidate?: boolean;
};

/** Options of `syncUrl`. */
export type SyncUrlOptions<App extends AppContract, E = never, R = never> = {
	/** Stream of page targets to synchronize into the browser URL. */
	readonly targets: Stream.Stream<PageTarget<App>, E, R>;
	/** The delay before URL updates must be finite and between 0 and 2,147,483,647 milliseconds. The default is 0. */
	readonly debounceMillis?: number;
	/** By default, Vorma replaces the current history entry. */
	readonly replace?: boolean;
	/** Set this option to true to scroll to the top. The default is false. */
	readonly scrollToTop?: boolean;
	/** Set this option to true to scroll to the fragment target. The default is false. */
	readonly scrollToHash?: boolean;
	/** Excludes URL-sync navigations from activating the work indicator when true. */
	readonly skipWorkIndicator?: boolean;
};

/** Options accepted by every UI adapter's `createVormaClient`. */
export type SharedClientOptions<
	App extends AppContract,
	Services = never,
	ServicesError = never,
	MountTarget = unknown,
> = {
	/**
	 * Application-level Effect services provided to client loaders, hooks, commands, and
	 * `clientRuntime`. The layer may require `VormaClient` and `AtomRegistry` at
	 * construction time.
	 */
	readonly services?: Layer.Layer<
		Services,
		ServicesError,
		VormaClient | AtomRegistry.AtomRegistry
	>;
	/** Optional background program forked into the client's `Scope` after boot commits. */
	readonly browserProgram?: Effect.Effect<
		unknown,
		unknown,
		VormaClient | AtomRegistry.AtomRegistry | NoInfer<Services>
	>;
	/**
	 * Transforms each outgoing request before Vorma sends it. Query atoms
	 * cannot share unprepared requests because the hook can change identity.
	 * When the application observes a change of account or loss of access,
	 * call `endSession()` to retire the client and remove its displayed data.
	 */
	readonly prepareRequestFn?: PrepareRequestFn<
		VormaClient | NoInfer<Services>
	>;
	/**
	 * Application-level pre-flight guard invoked before server preparation starts
	 * for a navigation or history traversal.
	 */
	readonly beforeLeaveFn?: BeforeLeaveFn<
		App,
		VormaClient | NoInfer<Services>
	>;
	/** Optional hook that wraps or customizes how each page commit executes. */
	readonly commitPageFn?: CommitPageFn<App, VormaClient | NoInfer<Services>>;
	/**
	 * Timing and filtering overrides for the global work indicator. When
	 * omitted, the work indicator runs with its default timings (12-millisecond
	 * start delay, 12-millisecond stop delay, and 0-millisecond minimum active
	 * duration) and includes navigations, revalidations, API endpoint calls,
	 * and `trackWork`.
	 */
	readonly workIndicator?: WorkIndicatorOptions;
	/** Optional configuration for revalidating stale pages when the host regains focus. */
	readonly revalidateOnWindowFocus?: RevalidateOnWindowFocusOptions;
	/** Optional retry schedule applied to failed automatic revalidation attempts. */
	readonly revalidationRetrySchedule?: Schedule.Schedule<
		unknown,
		RevalidationError,
		VormaClient | NoInfer<Services>
	>;
	/**
	 * Platform host backing history, transport, document presentation, and
	 * lifecycle signals. `@vorma/client/react` and `@vorma/client/effect-ui`
	 * instantiate `createBrowserHost(...)` automatically when omitted; pass an
	 * explicit host when running in Node tests (`createMemoryHost()`) or on a
	 * non-DOM desktop or mobile target (such as Expo, Electron, or GPUI).
	 */
	readonly host?: NavigationHost<MountTarget>;
	/** Optional explicit mount target forwarded to `NavigationHost.resolveMountTarget`. */
	readonly mountTarget?: MountTarget;
	/** Optional Effect Clock for deterministic tests. */
	readonly clock?: Clock.Clock;
	/**
	 * Optional module loader override; defaults to `host.loadModule`.
	 */
	readonly loadModuleFn?: (url: string) => Promise<unknown>;
};

/** Runtime operations exposed by the `VormaClient` Effect service. */
export type VormaClientService<App extends AppContract> = {
	/** Shared Effect atom registry backing all reactive Vorma client state. */
	readonly registry: AtomRegistry.AtomRegistry;
	/** Navigates to a route or URL target with optional navigation behavior overrides. */
	readonly navigate: <const Pattern extends PagePattern<App> = never>(
		target: NavTarget<App, Pattern> & NavOptions,
	) => Effect.Effect<NavResult, NavError>;
	/** Moves browser history by a signed 32-bit integer delta. Zero does nothing. The operation returns without waiting for `popstate`. */
	readonly traverseHistory: (delta: number) => Effect.Effect<void, NavError>;
	/** Moves one entry back in browser history without awaiting `popstate`. */
	readonly goBackInHistory: () => Effect.Effect<void, NavError>;
	/** Moves one entry forward in browser history without awaiting `popstate`. */
	readonly goForwardInHistory: () => Effect.Effect<void, NavError>;
	/**
	 * Prefetches data and browser modules. This can run server and client loaders.
	 * The next matching navigation can take this preparation once, regardless
	 * of age, until another prefetch replaces it or Vorma invalidates it.
	 * Taking it does not extend any layer's freshness or retention deadline.
	 */
	readonly prefetch: <const Pattern extends PagePattern<App> = never>(
		target: NavTarget<App, Pattern>,
	) => Effect.Effect<PrefetchResult, PrefetchError>;
	/**
	 * Starts low-priority downloads without evaluating modules, applying
	 * stylesheets, or running server or client loaders. Unless the server calls
	 * `AppBuilder::enable_asset_preloading()`, the request completes without
	 * starting any downloads. When enabled, the server runs task
	 * middleware and checks strict search keys. The response can include
	 * public assets for a view that a server loader would reject.
	 * The operation completes when the downloads start. Caller
	 * interruption, client disposal, or global invalidation cancels the request.
	 */
	readonly preloadAssets: <const Pattern extends PagePattern<App> = never>(
		target: NavTarget<App, Pattern>,
	) => Effect.Effect<void, AssetPreloadError>;
	/** Encodes a typed navigation target into an href string without navigating. */
	readonly toHref: <const Pattern extends PagePattern<App> = never>(
		target: NavTarget<App, Pattern>,
	) => Result.Result<string, InvalidTargetError>;
	/**
	 * Executes a typed query or mutation. A successful mutation started after
	 * the first commit automatically revalidates unless `skipAutoRevalidate`
	 * is set. With coherence enabled, the server checks proofs for mounted
	 * routes and active queries. Vorma keeps results that the server confirms
	 * are current and refreshes the rest. After failure or cancellation,
	 * Vorma refreshes whenever the write may have committed, even without
	 * coherence. Fetch may send a mutation more than once without a redirect.
	 * A version refusal covers only the transmission that the server rejected.
	 * Operations that require at most one effect need server-side deduplication.
	 * A refresh can finish before a late commit. If the application later
	 * confirms the write, call `invalidateClientData` again. A status query
	 * alone never triggers a refresh.
	 *
	 * Vorma defers background refresh for mutations that start before the
	 * first commit, even if they finish after boot. Call `revalidate` after
	 * boot to refresh displayed data. `skipAutoRevalidate` also defers
	 * background refresh for mutations that start after the first commit.
	 * Vorma still evicts old results and restarts affected pending reads.
	 * Watch for `mutation-refresh-deferred` to refresh displayed data explicitly.
	 */
	readonly callApiEndpoint: <const Call extends ApiEndpointSelector>(
		call: CheckedApiEndpointCall<App, Call>,
	) => Effect.Effect<
		ApiEndpointSuccess<App, Call>,
		ApiEndpointError<App, Call>
	>;
	/**
	 * Pulls a declared stream until completion or cancellation. A mutation
	 * that starts before the first commit defers background refresh.
	 * Later mutations revalidate on completion and after any failure or
	 * cancellation after dispatch, including a direct version refusal.
	 * `skipAutoRevalidate` defers background refresh. Vorma still evicts old results and
	 * restarts affected pending reads.
	 */
	readonly streamApiEndpoint: StreamEndpointOperation<App>;
	/** Follow an authorized projection, reauthorizing on each reconnect. */
	readonly watchProjection: WatchProjection<App>;
	/** Revalidates the active page and subscribed queries. */
	readonly revalidate: (
		options?: RevalidationOptions,
	) => Effect.Effect<RevalidationResult, RevalidationError>;
	/** Permanently retire this client on an observed account change or loss
	 * of access. Remove the mounted page and retire active reads, subscriptions
	 * and cached results even when the next request fails. Start another
	 * session from a fresh document. Application code must signal the change
	 * in every affected tab and clear data that it keeps outside Vorma.
	 * This effect returns after the client withdraws its state and starts
	 * teardown. Finalizers can end their own session. The owning scope waits
	 * for the browser program, unmount, and resource cleanup before releasing
	 * application services, then waits for service cleanup to finish.
	 * Code that runs in the client scope can be interrupted by this call. */
	readonly endSession: () => Effect.Effect<void>;
	/** Refresh data within the same session. Use endSession for account changes. */
	readonly invalidateClientData: (
		options?: InvalidateClientDataOptions,
	) => Effect.Effect<RevalidationResult, RevalidationError>;
	/** Wraps an Effect so that it contributes to the global work indicator while running. */
	readonly trackWork: <A, E, R>(
		effect: Effect.Effect<A, E, R>,
	) => Effect.Effect<A, E, R>;
	/** Live observations of API endpoint settlements and reported failures.
	 * The shared buffer holds 64 events. Slow subscribers receive `events-missed`
	 * before delivery resumes. New subscribers receive no past events. */
	readonly events: Stream.Stream<ClientEvent>;
	/** Synchronizes the URL to a stream of page targets after boot. Disposal interrupts the subscription. */
	readonly syncUrl: <E, R>(
		options: SyncUrlOptions<App, E, R>,
	) => Effect.Effect<void, E | NavError, R>;
	/** Reads a point-in-time snapshot of all client state, or `Option.none()` before boot commits and after disposal. */
	readonly getState: Effect.Effect<Option.Option<ClientState<App>>>;
};

/**
 * Inert Vorma browser client definition created by a UI adapter's
 * `createVormaClient`. Launch `layer` (or acquire `boot` in a `Scope`) to boot
 * and run the client; closing the `Scope` disposes it cleanly.
 */
export type VormaClientDefinition<
	App extends AppContract,
	Services = never,
	ServicesError = never,
> = {
	/** Type-level carrier read by `vorma-build` to extract client `services` into `vorma.gen.app.ts`. */
	readonly _services?: () => Services;
	/** Scoped Effect `Layer` that boots the client and provides `VormaClient`, `AtomRegistry`, and `Services`. */
	readonly layer: Layer.Layer<
		VormaClient | AtomRegistry.AtomRegistry | Services,
		ClientBootError | ServicesError
	>;
	/** Scoped Effect that boots the client and returns `VormaClientService`. */
	readonly boot: Effect.Effect<
		VormaClientService<App>,
		ClientBootError | ServicesError,
		Scope.Scope
	>;
};
