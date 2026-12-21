/**
 * `@vorma/client/testing` provides renderer-neutral in-memory test helpers
 * (`createMemoryHost` and `createVormaTestClient`) that execute the real
 * `@vorma/client` engine against a zero-DOM in-memory `NavigationHost`.
 * Use inspectClient and observeClientInspections with any mounted client for
 * opt-in redacted inspection without adding a renderer, global hook, or transport.
 * Applications importing this entry must declare `effect` 4.2.1 or later.
 */
import * as Clock from "effect/Clock";
import * as Context from "effect/Context";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import * as Atom from "effect/reactivity/Atom";
import * as AtomRegistry from "effect/reactivity/AtomRegistry";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import * as Stream from "effect/Stream";
import {
	captureFetchTransport,
	createJoinableScope,
} from "primitives-ts/__internal";
import type { JoinableScope } from "primitives-ts/__internal";
import { reserveClientRegistry, writeCoreState } from "../engine/atoms.ts";
import { awaitReady } from "../engine/boot-metadata.ts";
import { admitBootstrap } from "../engine/boot.ts";
import {
	createClientCtx,
	createManagedClientFromCtx,
} from "../engine/client.ts";
import { VormaClient, VormaInternalCtx } from "../engine/coordinator.ts";
import type {
	CommittedFrame,
	CoreState,
	RouteEntry,
} from "../engine/core-state.ts";
import { INITIAL_CORE_STATE } from "../engine/core-state.ts";
import type { ClientCtx } from "../engine/ctx.ts";
import { registerClientService } from "../engine/ctx.ts";
import type {
	ApiEndpointStreamOptions,
	StreamEndpointOperation,
} from "../engine/endpoint-stream.ts";
import { createClientStreamOperations } from "../engine/endpoints.ts";
import { NavError } from "../engine/errors.ts";
import type { ApiEndpointError } from "../engine/errors.ts";
import { publishEvent, reportFailure } from "../engine/events.ts";
import type { AppContract, RuntimeApp } from "../engine/generated-types.ts";
import type {
	AnyApiEndpointCall,
	StreamApiEndpointCall,
	AnyPatternMatch,
	NavTarget,
} from "../engine/generated-types.ts";
import { checkHistoryDelta } from "../engine/host.ts";
import {
	createLayerResources,
	retainLayerResources,
} from "../engine/layer-resources.ts";
import { createLinkIntent } from "../engine/link-intent.ts";
import { startNav } from "../engine/nav.ts";
import { resolveResidentView } from "../engine/prepare.ts";
import { createRouteCacheWrite, holdPrefetch } from "../engine/route-cache.ts";
import {
	addSyncFinalizer,
	checkScopeClosed,
	runCleanup,
} from "../engine/runtime.ts";
import {
	getCoreState,
	notifyObserver,
	publishLifecycle,
} from "../engine/state.ts";
import { readDestination } from "../engine/targets.ts";
import { installClientEvent } from "../engine/transitions.ts";
import type {
	ActiveApiEndpointCall,
	ApiEndpointSuccess,
	BuildSkew,
	ClientEvent,
	CommitReason,
	InvalidateClientDataOptions,
	RevalidationOptions,
	NavOptions,
	NavResult,
	PageError,
	PendingNav,
	RevalidationState,
	VormaClientService,
} from "../engine/types.ts";
import { createUiAdapterHost } from "../engine/ui-adapter-api.ts";
import type { VormaUiAdapterHost } from "../engine/ui-adapter-api.ts";
import { syncUrlOnCtx } from "../engine/url-sync.ts";
import type { RendererNeutralViewDef } from "../engine/views.ts";
import {
	DEFAULT_BASE_HREF,
	TRANSITION_MODE_PROTOCOL,
} from "../protocol/contract.ts";
import type { RouteRecord } from "../protocol/wire.ts";
import {
	MEMORY_CLIENT_CONTRACT,
	MEMORY_ROOT_PATH,
	TEST_BUILD_ID,
} from "./contract.ts";
export { MEMORY_CLIENT_CONTRACT } from "./contract.ts";
import {
	buildMemoryPageResponse,
	createMemoryHost,
	createMemoryHostWithTransport,
} from "./memory-host.ts";
import type {
	MemoryEndpointHandler,
	MemoryEndpointReply,
	MemoryHost,
	MemoryHostOptions,
	MemoryRouteHandler,
	MemoryRoutePayload,
	MemoryScrollAndFocusCall,
	MemoryStylesheetMode,
	MemoryWireRoute,
} from "./memory-host.ts";

export {
	inspectClient,
	observeClientInspections,
	type ClientInspection,
	type ClientInspectionOverflow,
	type PageInspection,
	type FailureInspection,
	type LoaderInspection,
	type LayerInspection,
} from "./inspection.ts";

export {
	buildMemoryPageResponse,
	createMemoryHost,
	type MemoryEndpointHandler,
	type MemoryEndpointReply,
	type MemoryHost,
	type MemoryHostOptions,
	type MemoryRouteHandler,
	type MemoryRoutePayload,
	type MemoryScrollAndFocusCall,
	type MemoryStylesheetMode,
	type MemoryWireRoute,
};

/**
 * A successful blocking layer. Include an output key to declare a settled
 * loader, even if its result is undefined. Omit the key to declare no loader.
 * A seed retains resident views and their navigation guards without running
 * their loaders. To exercise a loader, navigate to a memory host route or pack.
 */
export type VormaTestPageMatch = {
	/** Authored route pattern string (for example, `"/"` or `"/rooms/:room_id"`). */
	readonly pattern: string;
	/** Decoded named route parameters; defaults to `{}`. */
	readonly params?: Readonly<Record<string, string>>;
	/** Decoded splat path segments; defaults to `[]`. */
	readonly splatValues?: ReadonlyArray<string>;
	/** Decoded search input for this view position. */
	readonly input?: unknown;
	/** Server loader output for this view position. */
	readonly serverOutput?: unknown;
	/** Client loader output for this view position. */
	readonly clientOutput?: unknown;
};

/** Initial or updated client state values seeded into a test client's `AtomRegistry`. */
export type VormaTestStateSeed = {
	/** Absolute URL or origin-relative path of the committed page; defaults to `"/"`. */
	readonly href?: string;
	/** Base origin used to resolve relative `href` values; defaults to `"http://localhost"`. */
	readonly origin?: string;
	/** Cross-browser history entry key recorded on the committed page entry. */
	readonly historyEntryKey?: string | undefined;
	/** History state attached to the committed page entry. */
	readonly historyState?: unknown;
	/** Successful positions in order. A page error follows the last successful position. */
	readonly matches?: ReadonlyArray<VormaTestPageMatch>;
	/** Active page error on the committed frame, if any. */
	readonly error?: PageError;
	/** Commit reason recorded on the page state; defaults to `"boot"`. */
	readonly commitReason?: CommitReason;
	/** Active pending navigation state, if any. */
	readonly nav?: PendingNav;
	/** Most recent settled navigation exit, if any. */
	readonly lastNavResult?: Exit.Exit<NavResult, NavError>;
	/** Current revalidation slice; defaults to idle with no last result. */
	readonly revalidation?: RevalidationState;
	/** Whether displayed data still needs a full refresh after a possible write. */
	readonly hasDeferredMutationRefresh?: boolean;
	/** In-flight prefetch destinations; defaults to `[]`. */
	readonly prefetches?: ReadonlyArray<{ readonly href: string }>;
	/** Active in-flight API endpoint calls; defaults to `[]`. */
	readonly apiEndpointCalls?: ReadonlyArray<ActiveApiEndpointCall>;
	/** Whether the global work indicator is active. Defaults to `false`. */
	readonly workIndicatorActive?: boolean;
	/** Active build skew state, if any. */
	readonly buildSkew?: BuildSkew;
};

/** The test client invokes overrides during its active session. Ending the
 * session or cancelling the operation interrupts pending override work. */
export type VormaTestClientHandlers<App extends AppContract> = {
	/** Overrides `client.navigate`; when omitted, the real navigation engine runs against `memoryHost`. */
	readonly navigateFn?: VormaClientService<App>["navigate"];
	/** Overrides `client.traverseHistory`; when omitted, the real engine traverses `memoryHost` history. */
	readonly traverseHistoryFn?: VormaClientService<App>["traverseHistory"];
	/** Overrides `client.prefetch`; when omitted, the real engine prefetches via `memoryHost`. */
	readonly prefetchFn?: VormaClientService<App>["prefetch"];
	/** Overrides `client.preloadAssets`; when omitted, the real engine preloads assets via `memoryHost`. */
	readonly preloadAssetsFn?: VormaClientService<App>["preloadAssets"];
	/** Overrides each stream subscription. The default uses memoryHost.fetch. */
	readonly streamApiEndpointFn?: StreamEndpointOperation<App>;
	/** Overrides `client.callApiEndpoint`; when omitted, the real engine calls `memoryHost.fetch`. */
	readonly callApiEndpointFn?: (
		call: AnyApiEndpointCall<App>,
	) => Effect.Effect<ApiEndpointSuccess<App>, ApiEndpointError<App>>;
	/** Overrides `client.revalidate`; when omitted, the real revalidation engine runs against `memoryHost`. */
	readonly revalidateFn?: VormaClientService<App>["revalidate"];
	/** Overrides `client.invalidateClientData`; when omitted, the real invalidation engine runs. */
	readonly invalidateClientDataFn?: VormaClientService<App>["invalidateClientData"];
};

type HostInputs = {
	/** Custom HTTP fetch handler forwarded to the internal `MemoryHost`. */
	readonly fetchFn?: (request: Request) => Promise<Response>;
	/** Declarative page payload handlers forwarded to the internal `MemoryHost`. */
	readonly routes?: Readonly<Record<string, MemoryRouteHandler>>;
	/** Declarative API endpoint handlers forwarded to the internal `MemoryHost`. */
	readonly endpoints?: Readonly<Record<string, MemoryEndpointHandler>>;
	/** In-memory dynamic view module map forwarded to the internal `MemoryHost`. */
	readonly modules?: Readonly<Record<string, unknown>>;
	/** Resident views forwarded to the internal `MemoryHost`. */
	readonly views?: ReadonlyArray<RendererNeutralViewDef>;
};

type TestHostOptions =
	| (HostInputs & {
			/** Omit the host to create a new one from these inputs. */
			readonly memoryHost?: never;
	  })
	| ({
			/** Use an existing host with its own transport and route configuration. */
			readonly memoryHost: MemoryHost<unknown>;
	  } & {
			readonly [Key in keyof HostInputs]?: never;
	  });

/** Supply a memory host or configure a new one with the host input fields. */
export type VormaTestClientOptions<App extends AppContract> =
	TestHostOptions & {
		/** An explicit seed sets the initial page and state, even on a supplied host.
		 * Omit it to use the host's bootstrap and history. Both test client
		 * constructors require synchronous startup. For asynchronous startup,
		 * supply a memory host to the application and run its boot Effect. */
		readonly state?: VormaTestStateSeed;
		/** Optional operation overrides layered over the real `VormaClientService`. */
		readonly handlers?: VormaTestClientHandlers<App>;
		/** A client needs exclusive use of its registry until its session ends.
		 * A borrowed registry retains application atoms and their previous values
		 * across mounts. Omit this option to create an isolated registry. */
		readonly registry?: AtomRegistry.AtomRegistry;
		/** Optional extra Effect services merged into the test client's assembled service context. */
		readonly services?: Context.Context<never>;
		/** The client runtime, host, and layer use this clock in preference to
		 * any clock in `services`. */
		readonly clock?: Clock.Clock;
	};

/** A navigation that the client accepted for execution. */
export type VormaTestNavCall<App extends AppContract> = {
	/** The original `navigate` argument or the target and options from `syncUrl`. */
	readonly target: NavTarget<App> & NavOptions;
	/** The href that the client resolved before accepting the request. */
	readonly href: string;
};

/** A prefetch requested through `client.prefetch` or a link. */
export type VormaTestPrefetchCall<App extends AppContract> = {
	/** The original `prefetch` target or the resolved link target. */
	readonly target: NavTarget<App>;
	/** Encoded href resolved from `target`. */
	readonly href: string;
};

/** Recorded `client.preloadAssets` invocation. */
export type VormaTestAssetPreloadCall<App extends AppContract> = {
	/** Raw navigation target passed to `client.preloadAssets`. */
	readonly target: NavTarget<App>;
	/** Encoded href resolved from `target`. */
	readonly href: string;
};

/** Recorded renderer failure reported to the test UI adapter host. */
export type VormaTestRenderFailure = {
	/** Frame revision that failed to render. */
	readonly revision: number;
	/** Zero-based route position index that failed to render. */
	readonly positionIndex: number;
	/** Matched route pattern at `positionIndex`, if any. */
	readonly pattern: string | undefined;
	/** Underlying thrown render error. */
	readonly cause: unknown;
};

/** The test client records operations when the active session accepts them,
 * before it reads the override. Later failure or cancellation keeps the entry.
 * The client records each projection connection attempt as a subscription. */
export type VormaTestCalls<App extends AppContract> = {
	/** Vorma records a navigation from `navigate` or `syncUrl` when it
	 * accepts the request for execution, before it reads the override. A
	 * request that another navigation supersedes before acceptance has no
	 * entry. A later cancellation or failure keeps the entry. */
	readonly navigations: ReadonlyArray<VormaTestNavCall<App>>;
	/** Valid nonzero history deltas from `traverseHistory`, `goBackInHistory`, and `goForwardInHistory`. */
	readonly historyTraversals: ReadonlyArray<number>;
	/** Prefetch requests from `client.prefetch` and link intent with their resolved hrefs. */
	readonly prefetches: ReadonlyArray<VormaTestPrefetchCall<App>>;
	/** Recorded `client.preloadAssets` invocations with their resolved hrefs. */
	readonly assetPreloads: ReadonlyArray<VormaTestAssetPreloadCall<App>>;
	/** Recorded stream subscriptions, including the cursor and frame limit. */
	readonly apiEndpointStreams: ReadonlyArray<{
		readonly call: StreamApiEndpointCall<App>;
		readonly options: ApiEndpointStreamOptions | undefined;
	}>;
	/** Recorded `client.callApiEndpoint` calls. */
	readonly apiEndpointCalls: ReadonlyArray<AnyApiEndpointCall<App>>;
	/** Recorded `client.revalidate` option payloads. */
	readonly revalidations: ReadonlyArray<RevalidationOptions | undefined>;
	/** Recorded `client.invalidateClientData` option payloads. */
	readonly invalidations: ReadonlyArray<
		InvalidateClientDataOptions | undefined
	>;
	/** Recorded unhandled navigation failures reported through the client's `"nav"` failure channel. */
	readonly navFailures: ReadonlyArray<NavError>;
	/** Recorded link target or interaction failures reported to the UI adapter host. */
	readonly linkFailures: ReadonlyArray<unknown>;
	/** Recorded renderer failures reported to the UI adapter host. */
	readonly renderFailures: ReadonlyArray<VormaTestRenderFailure>;
};

/** Controllable in-memory Vorma test client running the real `@vorma/client` engine over `MemoryHost`. */
export type VormaTestClient<App extends AppContract> = {
	/** The client uses `registry` and `memoryHost` and records the operations listed in `calls`. */
	readonly client: VormaClientService<App>;
	/** The supplied registry or a registry that the client created for this test. */
	readonly registry: AtomRegistry.AtomRegistry;
	/** Real `VormaUiAdapterHost` wired to `client` and `registry` for React, Effect UI, and custom UI adapters. */
	readonly host: VormaUiAdapterHost;
	/** Underlying zero-DOM `MemoryHost` powering the real client engine. */
	readonly memoryHost: MemoryHost<unknown>;
	/** Effect `Layer` providing `VormaClient`, `AtomRegistry`, and any `options.services` from this test client. */
	readonly layer: Layer.Layer<VormaClient | AtomRegistry.AtomRegistry>;
	/** Live arrays of calls and failures recorded by this test client. */
	readonly calls: VormaTestCalls<App>;
	/** Replaces the committed page and state slices in the real client engine and advances the frame revision. */
	readonly setState: (state: VormaTestStateSeed) => void;
	/** Updates the current seeded state slices in the real client engine and advances the frame revision. */
	readonly updateState: (
		updateFn: (current: VormaTestStateSeed) => VormaTestStateSeed,
	) => void;
	/** Emits a `ClientEvent` on `client.events` for testing event subscribers. */
	readonly emitEvent: (
		event: Exclude<ClientEvent, { kind: "events-missed" }>,
	) => void;
	/** Clears all recorded entries in `calls`. */
	readonly clearCalls: () => void;
	/** Starts cleanup immediately. Use `disposeEffect` to wait for asynchronous finalizers. */
	readonly dispose: () => void;
	/** Ends the test session and waits for all cleanup, including any cleanup
	 * that `dispose` or `endSession` already started. Run this from the owner
	 * of the client, outside the client's own finalizers. */
	readonly disposeEffect: () => Effect.Effect<void>;
};

const IDLE_REVALIDATION: RevalidationState = {
	phase: "idle",
	lastResult: Option.none(),
};

// Read each application property once, including inherited getters. A present
// output with value undefined still declares a loader.
function captureSeed(seed: VormaTestStateSeed, previous?: VormaTestStateSeed) {
	const { matches } = seed;
	return {
		href: seed.href,
		origin: seed.origin,
		historyEntryKey: seed.historyEntryKey,
		historyState: seed.historyState,
		matches:
			previous !== undefined && matches === previous.matches
				? undefined
				: (matches ?? []).map((match) => {
						return {
							pattern: match.pattern,
							params: match.params ?? {},
							splatValues: match.splatValues ?? [],
							input: match.input,
							...("serverOutput" in match
								? { serverOutput: match.serverOutput }
								: {}),
							...("clientOutput" in match
								? { clientOutput: match.clientOutput }
								: {}),
						};
					}),
		error: seed.error,
		commitReason: seed.commitReason,
		nav: seed.nav,
		lastNavResult: seed.lastNavResult,
		revalidation: seed.revalidation,
		hasDeferredMutationRefresh: seed.hasDeferredMutationRefresh,
		prefetches: seed.prefetches,
		apiEndpointCalls: seed.apiEndpointCalls,
		workIndicatorActive: seed.workIndicatorActive,
		buildSkew: seed.buildSkew,
	} satisfies {
		readonly [Key in keyof VormaTestStateSeed]-?:
			| VormaTestStateSeed[Key]
			| undefined;
	};
}

function resolveTestOrigin(seed: ReturnType<typeof captureSeed>): string {
	if (seed.origin !== undefined) {
		return new URL(seed.origin).origin;
	}
	if (seed.href !== undefined && URL.canParse(seed.href)) {
		return new URL(seed.href).origin;
	}
	return new URL(DEFAULT_BASE_HREF).origin;
}

function toBootstrapRoutes(
	matches: ReadonlyArray<VormaTestPageMatch>,
): ReadonlyArray<RouteRecord> {
	return matches.map((entry) => {
		return {
			pattern: entry.pattern,
			params: entry.params ?? {},
			splatValues: entry.splatValues ?? [],
			searchShape: undefined,
			searchInput:
				entry.input === undefined
					? { kind: "absent" }
					: { kind: "present", value: entry.input },
			clientOnlySearchShape: undefined,
			moduleUrl: null,
			transitionMode: TRANSITION_MODE_PROTOCOL.blocking,
			hasServerLoader: Object.hasOwn(entry, "serverOutput"),
			serverOutput: Object.hasOwn(entry, "serverOutput")
				? { kind: "present", value: entry.serverOutput }
				: { kind: "absent" },
		};
	});
}

function toRouteEntries(
	ctx: ClientCtx,
	matches: ReadonlyArray<VormaTestPageMatch>,
	records: ReadonlyArray<RouteRecord>,
): ReadonlyArray<RouteEntry> {
	const views = records.map((record) =>
		Result.getOrThrow(resolveResidentView(ctx, record)),
	);
	return matches.map((entry, index) => {
		return {
			match: {
				pattern: entry.pattern,
				params: entry.params ?? {},
				splatValues: entry.splatValues ?? [],
				input: entry.input,
				serverOutput: entry.serverOutput,
				clientOutput: entry.clientOutput,
			} as AnyPatternMatch<RuntimeApp>,
			view: views[index],
			hasClientLoader: Object.hasOwn(entry, "clientOutput"),
			layerResources: createLayerResources({
				owner: ctx.generation,
				onCleanupErrorFn: (cause) =>
					reportFailure(ctx, "client-output-cleanup", cause),
			}),
		};
	});
}

function readSeedFromCtx(
	ctx: ClientCtx,
	fallbackOrigin: string,
): VormaTestStateSeed {
	const core = getCoreState(ctx);
	const frame = core.frame;
	return {
		href: frame?.href ?? ctx.host.getCurrentHref(),
		origin:
			frame !== undefined ? new URL(frame.href).origin : fallbackOrigin,
		historyEntryKey: frame?.entryKey,
		historyState: frame?.historyState,
		matches:
			frame?.entries.map((entry, index) => {
				return {
					pattern: entry.match.pattern,
					params: entry.match.params,
					splatValues: entry.match.splatValues,
					input: entry.match.input,
					...(frame.records[index]!.hasServerLoader
						? { serverOutput: entry.match.serverOutput }
						: {}),
					...(entry.hasClientLoader
						? { clientOutput: entry.match.clientOutput }
						: {}),
				};
			}) ?? [],
		...(frame?.error?.error === undefined
			? {}
			: { error: frame.error.error }),
		...(frame?.commitReason === undefined
			? {}
			: { commitReason: frame.commitReason }),
		...(core.nav === undefined ? {} : { nav: core.nav }),
		...(core.lastNavResult === undefined
			? {}
			: { lastNavResult: core.lastNavResult }),
		revalidation: core.revalidation,
		hasDeferredMutationRefresh: core.hasDeferredMutationRefresh,
		prefetches: core.prefetches,
		apiEndpointCalls: core.apiEndpointCalls,
		workIndicatorActive: core.workIndicatorActive,
		...(core.buildSkew === undefined ? {} : { buildSkew: core.buildSkew }),
	};
}

function applySeedToCtx(input: {
	readonly ctx: ClientCtx;
	readonly memoryHost: MemoryHost<unknown>;
	readonly readSeedFn: () => ReturnType<typeof captureSeed>;
	readonly advanceRevision: boolean;
}): void {
	const { ctx, memoryHost } = input;
	const previous = getCoreState(ctx);
	if (previous.lifecycle !== "ready") {
		return;
	}
	// Read the callback, seed, matches, and clock before reserving a revision.
	// Any of them can throw or synchronously install a newer frame.
	const seed = input.readSeedFn();
	const origin = resolveTestOrigin(seed);
	const resolvedUrl = new URL(seed.href ?? MEMORY_ROOT_PATH, origin);
	const previousFrame = previous.frame;
	const { matches } = seed;
	const records =
		matches === undefined
			? previousFrame.records
			: toBootstrapRoutes(matches);
	const error =
		seed.error === undefined
			? undefined
			: {
					positionIndex: records.length,
					pattern:
						"pattern" in seed.error
							? seed.error.pattern
							: undefined,
					error: seed.error,
				};
	const entries =
		matches === undefined
			? previousFrame.entries
			: toRouteEntries(ctx, matches, records);
	const preparedAtMillis = ctx.runtime.monotonicTimeMillis();
	if (getCoreState(ctx) !== previous) {
		return;
	}
	const owner = Symbol();
	const departure = previousFrame.revision;
	if (input.advanceRevision) {
		const reservation = installClientEvent(ctx, {
			kind: "presentation",
			event: {
				kind: "reserve",
				owner,
				source: {
					kind: "current",
					revision: departure,
					update: { kind: "data" },
				},
			},
		});
		if (reservation.kind !== "reserved") {
			throw new Error(
				"Cannot replace the test page during a host commit.",
			);
		}
	}
	const readSequence = installClientEvent(ctx, { kind: "sequence" });
	const cacheWrite = createRouteCacheWrite(
		readDestination(resolvedUrl),
		readSequence,
		{ kind: "retired" },
	);
	if (input.advanceRevision) {
		installClientEvent(ctx, {
			kind: "presentation",
			event: { kind: "write-history", owner },
		});
		installClientEvent(ctx, {
			kind: "presentation",
			event: { kind: "history-written", owner, departure },
		});
		const publication = installClientEvent(ctx, {
			kind: "publish",
			writer: cacheWrite.owner,
			event: {
				kind: "publish",
				owner,
				scroll: "none",
				releaseDeparting: undefined,
			},
			readSequence,
			routes: undefined,
			failed: seed.error !== undefined,
		});
		if (publication === undefined) {
			throw new Error(
				"Cannot replace the test page during a host commit.",
			);
		}
	}
	memoryHost.setCurrentEntry({
		href: resolvedUrl.href,
		userState: seed.historyState,
		...(seed.historyEntryKey === undefined
			? {}
			: { entryKey: seed.historyEntryKey }),
	});
	const entry = Result.getOrThrow(memoryHost.readHistoryEntry());
	const revision = ctx.decisions.presentation.visible;
	const destination = readDestination(resolvedUrl);
	if (
		seed.hasDeferredMutationRefresh &&
		ctx.decisions.deferredMutationRefresh === undefined
	) {
		installClientEvent(ctx, {
			kind: "invalidate",
			generation: "keep",
			records: { deferred: Symbol() },
		});
	} else if (
		!seed.hasDeferredMutationRefresh &&
		ctx.decisions.deferredMutationRefresh !== undefined
	) {
		installClientEvent(ctx, {
			kind: "full-refresh-complete",
			deferred: ctx.decisions.deferredMutationRefresh,
		});
	}
	const nextFrame: CommittedFrame = {
		releaseOutputs: retainLayerResources(entries),
		assetBuildId: previousFrame.assetBuildId,
		kind: "prepared",
		cacheWrite,
		revision,
		href: resolvedUrl.href,
		destination,
		clientLoaderLocation: {
			href: resolvedUrl.href,
			historyState: seed.historyState,
		},
		historyState: seed.historyState,
		historyStateRevision: entry.stateRevision,
		entries,
		error,
		head: previousFrame.head,
		documentAttrs: previousFrame.documentAttrs,
		stylesheets: previousFrame.stylesheets,
		readSequence,
		generation: ctx.generation,
		preparedAtMillis,
		records,
		serverFailure: undefined,
		immediatePacks: [],
		entryKey: entry.entryKey,
		entryPosition: entry.position,
		entryNavigationIndex: entry.navigationIndex,
		commitReason: seed.commitReason ?? "boot",
		clientOnlySearchShapes: [],
		scrollIntent: undefined,
	};
	const nextState: CoreState = {
		lifecycle: "ready",
		frame: nextFrame,
		nav: seed.nav,
		lastNavResult: seed.lastNavResult,
		revalidation: seed.revalidation ?? IDLE_REVALIDATION,
		hasDeferredMutationRefresh:
			ctx.decisions.deferredMutationRefresh !== undefined,
		prefetches: seed.prefetches ?? [],
		apiEndpointCalls: seed.apiEndpointCalls ?? [],
		workIndicatorActive: seed.workIndicatorActive ?? false,
		buildSkew: seed.buildSkew,
	};
	publishLifecycle(ctx, nextState);
	previousFrame.releaseOutputs();
}

/** Creates a test client that belongs to the enclosing scope. The client uses
 * the scope's clock unless the test supplies a clock in its options or services.
 * Closing the scope waits for client cleanup before it releases earlier resources. */
export function createScopedVormaTestClient<App extends AppContract>(
	options?: VormaTestClientOptions<App>,
): Effect.Effect<VormaTestClient<App>, never, Scope.Scope> {
	return Effect.acquireRelease(
		Effect.map(Clock.Clock, (clock) => {
			return mountTestClient(options, clock);
		}),
		(client) => client.disposeEffect(),
	);
}

/**
 * Creates a controllable, zero-DOM Vorma test client backed by the real
 * `@vorma/client` engine, a real `AtomRegistry`, and `createMemoryHost()`.
 *
 * Use this helper to seed route matches, server/client outputs, endpoint
 * replies, and navigation handlers for isolated unit tests of components,
 * hooks, and Effect programs. For lower-level engine tests that control raw
 * wire payloads, history stacks, or immediate packs directly, use
 * `createMemoryHost()`. Dispose the client after the test, or use
 * `createScopedVormaTestClient` for automatic cleanup in an Effect scope.
 */
export function createVormaTestClient<App extends AppContract>(
	options?: VormaTestClientOptions<App>,
): VormaTestClient<App> {
	return mountTestClient(options);
}

function mountTestClient<App extends AppContract>(
	options?: VormaTestClientOptions<App>,
	scopeClock?: Clock.Clock,
): VormaTestClient<App> {
	// A borrowed registry can have subscribers from a previous test. Publish
	// its new frame and service ownership together so that a listener cannot see
	// the new frame through a disposed client during setup.
	const session = createJoinableScope();
	let created!: Result.Result<
		ReturnType<typeof createRuntimeTestClient>,
		unknown
	>;
	const publication = Result.try(() => {
		Atom.batch(() => {
			created = Result.try(() => {
				return createRuntimeTestClient(
					session,
					options as unknown as VormaTestClientOptions<RuntimeApp>,
					scopeClock,
				);
			});
			if (Result.isFailure(created)) {
				runCleanup(session.close(Exit.void));
			}
		});
	});
	if (Result.isFailure(created)) {
		throw created.failure;
	}
	// A subscriber can throw as the batch flushes after a successful mount.
	if (Result.isFailure(publication)) {
		reportFailure(created.success.ctx, "listener", publication.failure);
	}
	if (getCoreState(created.success.ctx).lifecycle === "disposed") {
		throw new Error("The test client was disposed during setup.");
	}
	return created.success.testClient as unknown as VormaTestClient<App>;
}

function createRuntimeTestClient(
	session: JoinableScope,
	options?: VormaTestClientOptions<RuntimeApp>,
	scopeClock?: Clock.Clock,
): { ctx: ClientCtx; testClient: VormaTestClient<RuntimeApp> } {
	const suppliedRegistry = options?.registry;
	const registry = suppliedRegistry ?? AtomRegistry.make();
	const registration = reserveClientRegistry(
		registry,
		suppliedRegistry === undefined ? "owned" : "borrowed",
	);
	let mounted: ClientCtx | undefined;
	const closeSession = session.close(Exit.void);
	// Reserve cleanup before reading the seed or calling the host. The client
	// finalizer registered later must finish before the registry is released.
	addSyncFinalizer(session.scope, () => {
		if (mounted === undefined) {
			registration.release();
			if (suppliedRegistry === undefined) {
				registry.dispose();
			}
			return;
		}
		notifyObserver(mounted, () => {
			Atom.batch(() => {
				writeCoreState(registry, {
					...INITIAL_CORE_STATE,
					lifecycle: "disposed",
				});
				registration.release();
			});
		});
		if (suppliedRegistry === undefined) {
			notifyObserver(mounted, () => registry.dispose());
		}
	});
	const handlers = options?.handlers ?? {};
	const {
		state,
		memoryHost: suppliedHost,
		routes,
		endpoints,
		modules,
		views,
	} = options ?? {};
	const transport = captureFetchTransport(options);
	if (
		suppliedHost !== undefined &&
		(transport !== undefined ||
			routes !== undefined ||
			endpoints !== undefined ||
			modules !== undefined ||
			views !== undefined)
	) {
		throw new TypeError(
			"A supplied memory host already defines its transport, routes, endpoints, modules, and views.",
		);
	}
	const initialSeed = captureSeed(state ?? {});
	const initialOrigin = resolveTestOrigin(initialSeed);
	const initialUrl = new URL(
		initialSeed.href ?? MEMORY_ROOT_PATH,
		initialOrigin,
	);

	const memoryHost =
		suppliedHost ??
		createMemoryHostWithTransport(
			{
				initialHref: initialUrl.href,
				origin: initialOrigin,
				historyState: initialSeed.historyState,
				...(initialSeed.historyEntryKey === undefined
					? {}
					: { historyEntryKey: initialSeed.historyEntryKey }),
				clientBuildId: TEST_BUILD_ID,
				...(routes === undefined ? {} : { routes }),
				...(endpoints === undefined ? {} : { endpoints }),
				...(modules === undefined ? {} : { modules }),
				...(views === undefined ? {} : { views }),
			},
			transport,
		);

	const navigations: Array<VormaTestNavCall<RuntimeApp>> = [];
	const historyTraversals: Array<number> = [];
	const prefetches: Array<VormaTestPrefetchCall<RuntimeApp>> = [];
	const assetPreloads: Array<VormaTestAssetPreloadCall<RuntimeApp>> = [];
	const apiEndpointStreams: Array<{
		call: StreamApiEndpointCall<RuntimeApp>;
		options: ApiEndpointStreamOptions | undefined;
	}> = [];
	const apiEndpointCalls: Array<AnyApiEndpointCall<RuntimeApp>> = [];
	const revalidations: Array<RevalidationOptions | undefined> = [];
	const invalidations: Array<InvalidateClientDataOptions | undefined> = [];
	const navFailures: Array<NavError> = [];
	const linkFailures: Array<unknown> = [];
	const renderFailures: Array<VormaTestRenderFailure> = [];

	const calls: VormaTestCalls<RuntimeApp> = {
		navigations,
		historyTraversals,
		prefetches,
		assetPreloads,
		apiEndpointCalls,
		apiEndpointStreams,
		revalidations,
		invalidations,
		navFailures,
		linkFailures,
		renderFailures,
	};

	const suppliedServices = options?.services ?? Context.empty();
	const services =
		scopeClock === undefined
			? suppliedServices
			: Context.merge(
					Context.make(Clock.Clock, scopeClock),
					suppliedServices,
				);
	const clock = options?.clock;
	const baseServices =
		clock === undefined
			? services
			: Context.add(services, Clock.Clock, clock);
	let assembledServices: Context.Context<
		VormaClient | AtomRegistry.AtomRegistry
	> = baseServices as Context.Context<
		VormaClient | AtomRegistry.AtomRegistry
	>;

	const ctx = createClientCtx({
		clientContract: MEMORY_CLIENT_CONTRACT,
		host: memoryHost,
		registry,
		getServices: () => assembledServices as Context.Context<never>,
		options: {},
		renderer: { mountRoot: () => () => undefined },
	});
	mounted = ctx;
	function sessionActive() {
		return ctx.decisions.lifecycle !== "disposed";
	}
	function whenReady<A, E>(operationFn: () => Effect.Effect<A, E>) {
		return Effect.flatMap(awaitReady(ctx), operationFn);
	}
	function activeHandler<
		Key extends keyof VormaTestClientHandlers<RuntimeApp>,
	>(key: Key) {
		if (!sessionActive()) {
			return undefined;
		}
		const handler = handlers[key];
		return sessionActive() ? handler : undefined;
	}
	function interceptNavigation(
		target: NavTarget<RuntimeApp> & NavOptions,
		href: string,
	) {
		navigations.push({ target, href });
		function dispatchError(cause: unknown) {
			return new NavError({
				stage: "request",
				msg: "The navigation override could not start.",
				cause,
			});
		}
		const selected = Result.try(() => activeHandler("navigateFn"));
		if (Result.isFailure(selected)) {
			return Effect.fail(dispatchError(selected.failure));
		}
		const navigateFn = selected.success;
		if (navigateFn === undefined) {
			return undefined;
		}
		return whenReady(() => {
			const operation = Result.try(() => navigateFn(target));
			return Result.isFailure(operation)
				? Effect.fail(dispatchError(operation.failure))
				: ctx.runtime.runTask(operation.success);
		});
	}
	const managed = createManagedClientFromCtx(ctx, closeSession, {
		navigate: interceptNavigation,
		prefetch: (target, href) => {
			if (ctx.decisions.lifecycle !== "ready") {
				return Effect.interrupt;
			}
			prefetches.push({ target, href });
			const prefetchFn = activeHandler("prefetchFn");
			return prefetchFn === undefined
				? undefined
				: ctx.runtime.runTask(prefetchFn(target));
		},
		preloadAssets: (target, href) => {
			if (ctx.decisions.lifecycle !== "ready") {
				return Effect.interrupt;
			}
			assetPreloads.push({ target, href });
			const preloadAssetsFn = activeHandler("preloadAssetsFn");
			return preloadAssetsFn === undefined
				? undefined
				: ctx.runtime.runTask(preloadAssetsFn(target));
		},
	});
	Effect.runSync(Scope.addFinalizer(session.scope, managed.disposeEffect()));

	const wrappedClient: VormaClientService<RuntimeApp> = {
		registry: managed.client.registry,
		toHref: managed.client.toHref,
		trackWork: managed.client.trackWork,
		events: managed.client.events,
		getState: managed.client.getState,
		navigate: managed.client.navigate,
		traverseHistory: (delta) => {
			return whenReady(() => {
				if (!checkHistoryDelta(delta) || delta === 0) {
					return managed.client.traverseHistory(delta);
				}
				historyTraversals.push(delta);
				const traverseHistoryFn = activeHandler("traverseHistoryFn");
				if (traverseHistoryFn !== undefined) {
					return ctx.runtime.runTask(traverseHistoryFn(delta));
				}
				return managed.client.traverseHistory(delta);
			});
		},
		goBackInHistory: () => wrappedClient.traverseHistory(-1),
		goForwardInHistory: () => wrappedClient.traverseHistory(1),
		prefetch: managed.client.prefetch,
		preloadAssets: managed.client.preloadAssets,
		// A resident loader can call endpoints before the first page commits.
		...createClientStreamOperations(ctx, (subscription, streamOptions) => {
			if (!sessionActive()) {
				return Stream.fromEffect(Effect.interrupt);
			}
			const call = subscription.call as StreamApiEndpointCall<RuntimeApp>;
			apiEndpointStreams.push({ call, options: streamOptions });
			return activeHandler("streamApiEndpointFn")?.(call, streamOptions);
		}),
		callApiEndpoint: (call) => {
			return Effect.suspend(() => {
				if (!sessionActive()) {
					return Effect.interrupt;
				}
				const rawCall = call as AnyApiEndpointCall<RuntimeApp>;
				apiEndpointCalls.push(rawCall);
				const callApiEndpointFn = activeHandler("callApiEndpointFn");
				if (callApiEndpointFn !== undefined) {
					return ctx.runtime.runTask(callApiEndpointFn(rawCall));
				}
				return managed.client.callApiEndpoint(call);
			}) as never;
		},
		revalidate: (revalidateOptions) => {
			return whenReady(() => {
				revalidations.push(revalidateOptions);
				const revalidateFn = activeHandler("revalidateFn");
				if (revalidateFn !== undefined) {
					return ctx.runtime.runTask(revalidateFn(revalidateOptions));
				}
				return managed.client.revalidate(revalidateOptions);
			});
		},
		endSession: managed.client.endSession,
		invalidateClientData: (invalidationOptions) => {
			return whenReady(() => {
				invalidations.push(invalidationOptions);
				const invalidateClientDataFn = activeHandler(
					"invalidateClientDataFn",
				);
				if (invalidateClientDataFn !== undefined) {
					return ctx.runtime.runTask(
						invalidateClientDataFn(invalidationOptions),
					);
				}
				return managed.client.invalidateClientData(invalidationOptions);
			});
		},
		syncUrl: (syncOptions) => {
			return syncUrlOnCtx(ctx, syncOptions, (navInput, meta) => {
				return startNav(ctx, {
					...navInput,
					interceptFn: () => {
						const navTarget = {
							...meta.target,
							replace: navInput.replace,
							scrollToTop: navInput.scrollToTop,
							scrollToHash: navInput.scrollToHash,
							skipWorkIndicator: navInput.skipWorkIndicator,
						} as NavTarget<RuntimeApp> & NavOptions;
						return interceptNavigation(navTarget, meta.href);
					},
				});
			});
		},
	};
	registerClientService(wrappedClient, {
		ctx,
		reportNavFailureFn: (error) => {
			navFailures.push(error);
			publishEvent(ctx, {
				kind: "failure-reported",
				source: "nav",
				cause: error,
			});
		},
	});

	assembledServices = Context.add(
		Context.add(
			Context.add(baseServices, VormaClient, wrappedClient),
			VormaInternalCtx,
			ctx,
		),
		AtomRegistry.AtomRegistry,
		registry,
	);
	registration.publish(assembledServices);

	// Resident loaders can request these services and read clientRuntime
	// while booting. Expose the same client that the test receives.
	if (state === undefined) {
		Effect.runSync(managed.boot());
	} else {
		// A seed describes settled layers. Admit the host's build and install
		// its listeners without starting loaders for a page that the seed replaces.
		const admitted = Effect.runSync(admitBootstrap(ctx));
		Effect.runSync(
			managed.boot({
				disposeFn: admitted.disposeFn,
				payload: {
					...admitted.payload,
					destination: readDestination(
						new URL(memoryHost.getCurrentHref()),
					),
					routes: [],
					failure: undefined,
					guaranteedPrefixLength: 0,
					immediatePacks: [],
				},
			}),
		);
		applySeedToCtx({
			ctx,
			memoryHost,
			readSeedFn: () => initialSeed,
			advanceRevision: false,
		});
	}

	const baseHost = createUiAdapterHost(
		ctx,
		wrappedClient,
		() => assembledServices,
	);
	const host: VormaUiAdapterHost = {
		...baseHost,
		reportRenderFailure: (failure) => {
			renderFailures.push(failure);
			baseHost.reportRenderFailure(failure);
		},
		reportLinkFailure: (cause) => {
			linkFailures.push(cause);
			publishEvent(ctx, {
				kind: "failure-reported",
				source: "link",
				cause,
			});
		},
		createLinkIntent: ({ getHref }) => {
			return createLinkIntent({
				ctx,
				getHref,
				holdPrefetchFn: (url) => {
					const targetHref = readDestination(url);
					prefetches.push({
						target: { href: targetHref },
						href: targetHref,
					});
					const prefetchFn = activeHandler("prefetchFn");
					if (prefetchFn !== undefined) {
						return ctx.runtime.runCallback(
							Effect.ignore(prefetchFn({ href: targetHref })),
						);
					}
					return holdPrefetch(ctx, url);
				},
			});
		},
	};

	const layer: Layer.Layer<VormaClient | AtomRegistry.AtomRegistry> =
		Layer.succeedContext(assembledServices);

	function dispose(): void {
		if (checkScopeClosed(session.scope)) {
			return;
		}
		runCleanup(closeSession, (cause) =>
			reportFailure(ctx, "client-output-cleanup", cause),
		);
	}

	const testClient: VormaTestClient<RuntimeApp> = {
		client: wrappedClient,
		registry,
		host,
		memoryHost,
		layer,
		calls,
		setState: (next) => {
			applySeedToCtx({
				ctx,
				memoryHost,
				readSeedFn: () => captureSeed(next),
				advanceRevision: true,
			});
		},
		updateState: (updateFn) => {
			if (getCoreState(ctx).lifecycle === "disposed") {
				return;
			}
			const current = readSeedFromCtx(ctx, initialOrigin);
			applySeedToCtx({
				ctx,
				memoryHost,
				readSeedFn: () => captureSeed(updateFn(current), current),
				advanceRevision: true,
			});
		},
		emitEvent: (event) => {
			publishEvent(ctx, event);
		},
		clearCalls: () => {
			navigations.length = 0;
			historyTraversals.length = 0;
			prefetches.length = 0;
			assetPreloads.length = 0;
			apiEndpointCalls.length = 0;
			apiEndpointStreams.length = 0;
			revalidations.length = 0;
			invalidations.length = 0;
			navFailures.length = 0;
			linkFailures.length = 0;
			renderFailures.length = 0;
		},
		dispose,
		disposeEffect: () =>
			Effect.andThen(Effect.sync(dispose), session.closed),
	};
	return { ctx, testClient };
}
