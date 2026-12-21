import type * as Deferred from "effect/Deferred";
import type * as Effect from "effect/Effect";
import type * as Exit from "effect/Exit";
import type * as AtomRegistry from "effect/reactivity/AtomRegistry";
import type * as Scope from "effect/Scope";
import type { ActivityTracker } from "primitives-ts/async-work/activity-indicator";
import type { ClientContract } from "../protocol/wire.ts";
import type { NavRead } from "./candidate-slot.ts";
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
	HostUnverifiedWrite,
	NavigationHost,
} from "./host.ts";
import type { ImmediatePackRegistry } from "./immediate-packs.ts";
import type { NavRecovery } from "./navigation-history.ts";
import type { Preparation } from "./prepare.ts";
import type { ClientGeneration } from "./resources.ts";
import type { ClientRuntime, ClientTimerHandle } from "./runtime.ts";
import type { ClientDecisions } from "./transitions.ts";
import type {
	SharedClientOptions,
	NavResult,
	PendingNav,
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
	readonly queryReads: ReadonlySet<Scope.Closeable> | "failed";
	readonly page:
		| { readonly kind: "awaiting" }
		| { readonly kind: "read"; readonly sequence: number };
	readonly waiters: ReadonlyArray<RevalidationWaiter>;
};

export type RefreshRun = {
	readonly generation: ClientGeneration;
	readonly skipWorkIndicator: boolean;
	readonly kind: "revalidation";
	readonly owner: symbol;
	readonly scope: Scope.Closeable;
	locationChanged: Deferred.Deferred<void>;
};

/**
 * What executes a running freshness attempt: the independent revalidation
 * runner reading the committed page, or an active navigation settling the
 * demand when its destination commits.
 */
export type AttemptExecutor = RefreshRun | { readonly kind: "navigation" };

export type FreshnessAttempt =
	| { readonly phase: "idle" }
	| { readonly phase: "debouncing"; readonly owner: ClientTimerHandle }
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
	| {
			readonly kind: "push" | "replace";
			readonly source: "navigate" | "redirect";
			readonly inherited?: HostUnsettledTraversal | undefined;
	  }
	| (HostUnsettledTraversal & {
			readonly kind: "written" | "redirected-write";
			readonly source: "navigate" | "redirect" | "popstate";
			readonly reason: "nav" | "popstate";
	  })
	| {
			readonly kind: "traversal";
			readonly departed: HostHistoryEntry;
			readonly arrived: HostHistoryEntry;
			readonly restoreScroll: HostScrollPosition | undefined;
	  }
	| (HostUnsettledTraversal & {
			readonly kind: "redirected-traversal";
	  });

type CandidateCompletion =
	| {
			readonly kind: "pending";
			waiter: Deferred.Deferred<NavResult, NavError> | undefined;
	  }
	| { readonly kind: "ended"; readonly exit: NavExit };

type PreparationOwnership =
	| { readonly kind: "vacant" }
	| { readonly kind: "owned"; readonly preparation: Preparation };

/** One navigation attempt in flight. At most one navigation candidate occupies the slot. */
export type Candidate = {
	readonly owner: symbol;
	readonly scope: Scope.Closeable;
	readonly generation: ClientGeneration;
	preparation: PreparationOwnership;
	completion: CandidateCompletion;
};

export type NavPlan = {
	readonly intent: NavIntent;
	readonly role: CandidateRole;
};

/** A movement remains owned while a direct write or a terminal recovery
 * calls into the host. A synchronous replacement can then inherit it. */
export type NavMachine =
	| { readonly kind: "idle" }
	| {
			/** The host could not restore or read the arrival. A new link
			 * must identify an unreadable arrival before it can inherit it. */
			readonly kind: "unrestored";
			readonly traversal:
				| HostUnsettledTraversal
				| HostUnverifiedWrite
				| undefined;
	  }
	| {
			/** The browser accepted departure during a traversal but may
			 * block unloading or restore the old document. The address is
			 * not the mounted entry. Only a navigation can settle it. */
			readonly kind: "handoff";
			readonly nav: PendingNav;
			readonly traversal: HostUnsettledTraversal;
	  }
	| {
			readonly kind: "running";
			readonly candidate: Candidate;
			readonly read: NavRead;
			readonly plan: NavPlan;
	  }
	| {
			readonly kind: "direct" | "departing";
			readonly owner: symbol;
			readonly plan: NavPlan;
	  }
	| {
			readonly kind: "settling";
			readonly owner: symbol;
			readonly plan: NavPlan;
			readonly recovery: NavRecovery;
	  };

export type CachedQueryAnswer = {
	readonly exit: Exit.Exit<
		QueryEndpointSuccess<RuntimeApp>,
		QueryEndpointError<RuntimeApp>
	>;
};

/** One invalidation owns the decision to refresh or idle a watched query. */
export type RetiredQuery = {
	readonly refresh: () => Effect.Effect<RevalidationExit>;
	readonly finishRetirement: () => void;
};

/** One mounted subscriber owns its delivery and retirement callbacks. */
export type ActiveQueryHandle = {
	readonly receive: (
		exit: CachedQueryAnswer["exit"],
		coherenceToken: string | undefined,
		allowReuse: boolean,
	) => void;
	readonly retirement: (sequence: number) => RetiredQuery;
	readonly withdraw: (reason: "disposed" | "refresh" | "idle") => void;
	readonly stop: () => void;
};

export type ClientCtx = {
	decisions: ClientDecisions;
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
	readonly syncLiveInvalidation: () => void;
	readonly host: NavigationHost<any>;
	readonly options: SharedClientOptions<RuntimeApp, any, any, any>;
	readonly renderer: RendererBinding;
	/** Effect v4 structured concurrency runtime owned by this client. */
	readonly runtime: ClientRuntime;
	/** The application's lifetime `Scope`. */
	readonly scope: Scope.Closeable;
	/** Full invalidation replaces this identity before interrupting old work. */
	readonly generation: ClientGeneration;
	/** Per-application `AtomRegistry` holding `coreStateAtom`, projections, and app atoms. */
	readonly registry: AtomRegistry.AtomRegistry;
	/** The last published client state remains readable after registry disposal. */
	coreState: CoreState;
	readonly clientEvents: ReturnType<typeof createClientEvents>;
	/** Called whenever a navigation of any source starts so that URL synchronization can cancel a pending target. */
	readonly navStartListeners: Set<(syncOwner?: symbol) => void>;
	/** Both a successful return and an unexpected traversal wake suspended handoffs. */
	nextHistoryArrival: Deferred.Deferred<void>;
	/** Synchronous renderers must receive the frame before confirmation. */
	readonly frameListeners: Set<(frame: CommittedFrame | undefined) => void>;
	readonly clientLoaderRegistry: ClientLoaderRegistry;
	/** Immediate packs supplied by the server and host. */
	readonly immediatePacks: ImmediatePackRegistry;
	/** Per-client application work tracker backed by `primitives-ts/async-work/activity-indicator`. */
	readonly applicationActivity: ActivityTracker;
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
	rendererOwnership: RendererOwnership;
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
