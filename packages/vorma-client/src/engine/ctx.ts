import type * as Deferred from "effect/Deferred";
import type * as Effect from "effect/Effect";
import type * as Exit from "effect/Exit";
import type * as AtomRegistry from "effect/reactivity/AtomRegistry";
import type * as Scope from "effect/Scope";
import type { ActivityTracker } from "primitives-ts/async-work/activity-indicator";
import type { ClientContract, RouteRecord } from "../protocol/wire.ts";
import type { ClientCache } from "./client-cache.ts";
import type { ClientLoaderRegistry } from "./client-loaders.ts";
import type { CommittedFrame, CoreState } from "./core-state.ts";
import type {
	NavError,
	QueryEndpointError,
	RevalidationError,
} from "./errors.ts";
import type { createClientEvents } from "./events.ts";
import type { AppContract, RuntimeApp } from "./generated-types.ts";
import type {
	HostHistoryEntry,
	HostScrollPosition,
	HostUnsettledTraversal,
	NavigationHost,
} from "./host.ts";
import type { ImmediatePackRegistry } from "./immediate-packs.ts";
import type { Preparation } from "./prepare.ts";
import type { ClientGeneration } from "./resources.ts";
import type { RouteCacheStore } from "./route-cache.ts";
import type { ClientRuntime, ClientTimerHandle } from "./runtime.ts";
import type {
	SharedClientOptions,
	NavResult,
	QueryEndpointSuccess,
	RevalidationResult,
	VormaClientService,
} from "./types.ts";

type ClientBinding = {
	readonly ctx: ClientCtx;
	readonly reportNavFailureFn: (error: NavError) => void;
};

// A registry can be reused after disposal. The service retains its own
// lifecycle even before application services have finished assembling.
const clientBindings = new WeakMap<object, ClientBinding>();

export function registerClientService<App extends AppContract>(
	client: VormaClientService<App>,
	binding: ClientBinding,
): void {
	clientBindings.set(client, binding);
}

export function getClientBinding<App extends AppContract>(
	client: VormaClientService<App>,
): ClientBinding | undefined {
	return clientBindings.get(client);
}

/** `UiAdapter.mountRoot` returns a teardown function that can finish synchronously or asynchronously. */
export type MountRootTeardown = () =>
	| void
	| Promise<void>
	| Effect.Effect<void, unknown>;

/** Commit confirmation returned by `UiAdapter.awaitCommit`. */
export type FrameCommitAck = void | Promise<void> | Effect.Effect<void>;

/** What the core needs from a UI adapter. */
export type RendererBinding<MountTarget = any> = {
	/** Registers renderer resources in the mount scope and may return a teardown function. */
	readonly mountRoot: (
		target: MountTarget,
		scope: Scope.Scope,
	) => MountRootTeardown | undefined;
	/**
	 * Called after the root mounts and after subsequent frame publications.
	 * Returning `undefined` confirms synchronously; returning a
	 * `Promise<void>` or `Effect.Effect<void>` holds departing output scopes
	 * open until the renderer confirms presentation and unmount.
	 */
	readonly awaitCommit?: (frame: CommittedFrame) => FrameCommitAck;
};

export type RendererOwnership =
	| { readonly kind: "unmounted" }
	| { readonly kind: "mounting" }
	| { readonly kind: "acquired"; readonly scope: Scope.Closeable }
	| {
			readonly kind: "closing";
			readonly root: Deferred.Deferred<Scope.Closeable>;
	  }
	| { readonly kind: "closed" };

export type BootMetadata = ClientContract & {
	readonly runtimeVersion: string;
	readonly clientBuildId: string;
};

export type RevalidationExit = Exit.Exit<RevalidationResult, RevalidationError>;
export type NavExit = Exit.Exit<NavResult, NavError>;

export type RevalidationWaiter = (exit: RevalidationExit) => void;

export type FreshnessDemand = {
	readonly afterSequence: number;
	readonly skipWorkIndicator: boolean;
	readonly queryReads: ReadonlySet<symbol>;
	readonly page:
		| { readonly kind: "awaiting" }
		| { readonly kind: "read"; readonly sequence: number };
	readonly waiters: ReadonlyArray<RevalidationWaiter>;
};

/**
 * What executes a running freshness attempt: the independent revalidation
 * runner reading the committed page, or an active navigation settling the
 * demand when its destination commits.
 */
export type AttemptExecutor = "revalidation" | "navigation";

export type FreshnessAttempt =
	| { readonly phase: "idle" }
	| {
			readonly phase: "running";
			readonly executor: AttemptExecutor;
			readonly coveredSequence: number;
			readonly renewal: "original" | "renewed";
			readonly waiters: ReadonlyArray<RevalidationWaiter>;
	  }
	| {
			readonly phase: "awaiting-queries";
			readonly waiters: ReadonlyArray<RevalidationWaiter>;
	  }
	| { readonly phase: "failed"; readonly coveredSequence: number };

export type FreshnessFacts = {
	readonly state:
		| { readonly kind: "idle" }
		| {
				readonly kind: "outstanding";
				readonly demand: FreshnessDemand;
				readonly attempt: FreshnessAttempt;
		  };
};

export type NavIntent = {
	readonly syncOwner?: symbol | undefined;
	/** The absolute destination, including its hash. */
	readonly href: string;
	readonly historyState: unknown;
	readonly scrollToTop: boolean | undefined;
	readonly scrollToHash: boolean | undefined;
	readonly skipWorkIndicator: boolean;
	readonly forceServerPreparation?: boolean | undefined;
};

export type CandidateRole =
	| { readonly kind: "push"; readonly source: "navigate" | "redirect" }
	| { readonly kind: "replace"; readonly source: "navigate" | "redirect" }
	| {
			readonly kind: "traversal";
			readonly departed: HostHistoryEntry;
			readonly arrived: HostHistoryEntry;
			readonly restoreScroll: HostScrollPosition | undefined;
	  }
	| {
			readonly kind: "redirected-traversal";
			readonly departed: HostHistoryEntry;
			readonly arrived: HostHistoryEntry;
	  };

type CandidateCompletion =
	| {
			readonly kind: "pending";
			waiter: Deferred.Deferred<NavResult, NavError> | undefined;
	  }
	| {
			readonly kind: "accepted";
			readonly exit: NavExit;
			waiter: Deferred.Deferred<NavResult, NavError> | undefined;
	  }
	| { readonly kind: "ended"; readonly exit: NavExit };

type PreparationOwnership =
	| { readonly kind: "vacant" }
	| { readonly kind: "owned"; readonly preparation: Preparation };

/** One navigation attempt in flight. At most one navigation candidate occupies the slot. */
export type Candidate = {
	readonly scope: Scope.Closeable;
	role: CandidateRole;
	intent: NavIntent;
	readonly generation: ClientGeneration;
	/** Preserves an uncommitted host traversal when a push or replace navigation supersedes it before commit. */
	unsettledTraversal: HostUnsettledTraversal | undefined;
	preparation: PreparationOwnership;
	completion: CandidateCompletion;
};

/** An active revalidation run managed independently from `navMachine`. */
export type ActiveRevalidation = {
	readonly scope: Scope.Closeable;
	readonly generation: ClientGeneration;
	readonly skipWorkIndicator: boolean;
	readonly href: string;
	readonly historyState: unknown;
};

/** Platform-neutral core navigation slot state machine. */
export type NavMachine =
	| { readonly kind: "idle" }
	| { readonly kind: "running"; readonly candidate: Candidate }
	| { readonly kind: "disposed" };

export type CachedQueryAnswer = {
	readonly coherenceToken: string | undefined;
	readonly pattern: string;
	readonly exit: Exit.Exit<
		QueryEndpointSuccess<RuntimeApp>,
		QueryEndpointError<RuntimeApp>
	>;
	readonly settledAtMillis: number;
};

/** In-flight query fetch shared across mounted `createQueryAtom` instances with the same cache key. */
export type SharedQueryFetch = {
	readonly pattern: string;
	readonly listeners: Set<{
		readonly cache: boolean;
		readonly receive: (
			exit: Exit.Exit<
				QueryEndpointSuccess<RuntimeApp>,
				QueryEndpointError<RuntimeApp>
			>,
			coherenceToken: string | undefined,
		) => void;
	}>;
	readonly includeWork: () => void;
	readonly cancel: () => void;
};

/** Mounted `createQueryAtom` handle registered on `ctx.activeQueries`. */
export type ActiveQueryHandle = {
	readonly identity: object;
	readonly readCoherenceToken: () => string | undefined;
	readonly retireProof: () => void;
	readonly pattern: string;
	readonly clear: () => void;
	readonly invalidate: () => void;
	readonly awaitRefresh: () => Effect.Effect<RevalidationExit>;
	readonly stop: () => void;
};

export type ClientCtx = {
	/**
	 * Immediately starts a replace navigation triggered by a server redirect
	 * and returns an Effect that awaits its outcome.
	 */
	readonly startRedirectNav: (input: {
		readonly href: string;
		readonly skipWorkIndicator: boolean;
		readonly read: "shared" | "own";
	}) => Effect.Effect<NavResult, NavError>;
	readonly clientContract: ClientContract;
	/** A newly served graph cancels work bound to the old graph, preserving user navigation intent. */
	readonly replacePendingPageReads: () => void;
	readonly restartPendingNav: () => void;
	readonly invalidatedRecords: WeakSet<RouteRecord>;
	/** Even records decoded after invalidation belong to the read that produced them. */
	firstReusableSequence: number;
	readonly syncLiveInvalidation: () => void;
	readonly host: NavigationHost<any>;
	readonly options: SharedClientOptions<RuntimeApp, any, any, any>;
	readonly renderer: RendererBinding;
	/** Effect v4 structured concurrency runtime owned by this client. */
	readonly runtime: ClientRuntime;
	/** The application's lifetime `Scope`. */
	readonly scope: Scope.Closeable;
	/** Full invalidation replaces this identity before interrupting old work. */
	generation: ClientGeneration;
	releaseFrameOutputs: () => void;
	/** Highest frame revision confirmed as rendered by the active UI adapter. */
	acknowledgedRevision: number;
	/** Synchronous commit confirmation callbacks indexed by target frame revision. */
	readonly frameCommitWaiters: Map<
		number,
		Set<(outcome: "confirmed" | "disposed") => void>
	>;
	/** Departing output release closures still waiting for commit confirmation, drained on disposal after unmount. */
	readonly unreleasedDepartingOutputs: Map<number, () => void>;
	/** Per-application `AtomRegistry` holding `coreStateAtom`, projections, and app atoms. */
	readonly registry: AtomRegistry.AtomRegistry;
	/** Authoritative mirror of `coreStateAtom` readable even after `registry.dispose()`. */
	coreState: CoreState;
	readonly clientEvents: ReturnType<typeof createClientEvents>;
	/** Called whenever a navigation of any source starts so that URL synchronization can cancel a pending target. */
	readonly navStartListeners: Set<(syncOwner?: symbol) => void>;
	readonly clientLoaderRegistry: ClientLoaderRegistry;
	/** Unified route cache storing in-flight prefetches, retained destinations, and per-layer freshness/SWR entries. */
	readonly routeCache: RouteCacheStore;
	/** Immediate packs supplied by the server and host. */
	readonly immediatePacks: ImmediatePackRegistry;
	readonly queryCache: ClientCache<CachedQueryAnswer>;
	/** In-flight query fetches shared across concurrent `createQueryAtom` mounts. */
	readonly sharedQueryFetches: Map<string, SharedQueryFetch>;
	/** Per-client application work tracker backed by `primitives-ts/async-work/activity-indicator`. */
	readonly applicationActivity: ActivityTracker;
	/** Debounce timer owned by `revalidation.ts`. */
	readonly revalidationDebounce: ClientTimerHandle;
	/** Per-client pointer modality. */
	pointerModality: "touch" | "other";
	/** Per-client deduplication of recorded revalidation exits. */
	readonly recordedRevalidationExits: WeakSet<RevalidationExit>;
	bootMetadata:
		| {
				readonly kind: "unread";
				readonly deferred: Deferred.Deferred<boolean>;
		  }
		| { readonly kind: "read"; readonly metadata: BootMetadata }
		| { readonly kind: "unavailable" };
	/** Completes true once boot finishes cleanly, or false on boot failure or disposal. */
	readonly bootSettled: Deferred.Deferred<boolean>;
	lastSequence: number;
	frameRevision: number;
	scrollApplication:
		| { readonly kind: "unavailable" }
		| { readonly kind: "pending"; readonly revision: number }
		| { readonly kind: "applied"; readonly revision: number };
	navMachine: NavMachine;
	activeRevalidation: ActiveRevalidation | undefined;
	/** Tracks background reconciliation for the committed immediate frame, if any. */
	activeImmediateReconciliation:
		| {
				readonly scope: Scope.Closeable;
				readonly releaseHiddenWork: (frame: CommittedFrame) => void;
		  }
		| undefined;
	freshness: FreshnessFacts;
	rendererOwnership: RendererOwnership;
	/** Mounted `createQueryAtom` handles refreshed on revalidation or invalidation. */
	readonly activeQueries: Set<ActiveQueryHandle>;
	/** The endpoint calls that are unfinished, by supersede key. */
	readonly runsBySupersedeKey: Map<string, EndpointRun>;
	readonly endpointRuns: Set<EndpointRun>;
};

export type EndpointInterruption =
	| "superseded"
	| "caller-interrupted"
	| "generation-retired"
	| "disposed";

export type EndpointRun = {
	readonly interrupt: (
		cause: EndpointInterruption,
		options?: { readonly deferSettle?: boolean },
	) => (() => void) | undefined;
	readonly endsWithGeneration: boolean;
};
