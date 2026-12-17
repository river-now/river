/**
 * `@vorma/client/testing` provides renderer-neutral in-memory test helpers
 * (`createMemoryHost` and `createVormaTestClient`) that execute the real
 * `@vorma/client` engine against a zero-DOM in-memory `NavigationHost`.
 * Use inspectClient and observeClientInspections with any mounted client for
 * opt-in redacted inspection without adding a renderer, global hook or transport.
 * Applications importing this entry must declare `effect` 4.2.1 or later.
 */
import type * as Clock from "effect/Clock";
import * as Context from "effect/Context";
import * as Effect from "effect/Effect";
import type * as Exit from "effect/Exit";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import * as Atom from "effect/reactivity/Atom";
import * as AtomRegistry from "effect/reactivity/AtomRegistry";
import * as Result from "effect/Result";
import * as Stream from "effect/Stream";
import { applicationContextsAtom, coreStateAtom } from "../engine/atoms.ts";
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
import type { ApiEndpointError } from "../engine/errors.ts";
import {
	AssetPreloadError,
	NavError,
	PrefetchError,
} from "../engine/errors.ts";
import { publishEvent } from "../engine/events.ts";
import type { AppContract, RuntimeApp } from "../engine/generated-types.ts";
import type {
	AnyApiEndpointCall,
	StreamApiEndpointCall,
	AnyPatternMatch,
	NavTarget,
	RawTarget,
} from "../engine/generated-types.ts";
import { checkHistoryDelta, EMPTY_HOST_STYLESHEETS } from "../engine/host.ts";
import {
	createLayerResources,
	retainLayerResources,
} from "../engine/layer-resources.ts";
import { createLinkIntent } from "../engine/link-intent.ts";
import { startNav } from "../engine/nav.ts";
import { holdPrefetch } from "../engine/route-cache.ts";
import { getCoreState, writeCoreState } from "../engine/state.ts";
import { readDestination, resolveTargetHref } from "../engine/targets.ts";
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
import { DEFAULT_BASE_HREF } from "../protocol/contract.ts";
import type {
	BootstrapPayload,
	DocumentAttrs,
	RouteRecord,
} from "../protocol/wire.ts";
import {
	MEMORY_CLIENT_CONTRACT,
	MEMORY_RUNTIME_VERSION,
} from "./memory-host.ts";
export { MEMORY_CLIENT_CONTRACT } from "./memory-host.ts";
import { buildMemoryPageResponse, createMemoryHost } from "./memory-host.ts";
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

const TEST_BUILD_ID = "vorma-test";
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
 * To drive an immediate layer through its pending and settled states use a
 * MemoryHost route or pack with the corresponding loader declarations.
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
	/** In-flight prefetch destinations; defaults to `[]`. */
	readonly prefetches?: ReadonlyArray<{ readonly href: string }>;
	/** Active in-flight API endpoint calls; defaults to `[]`. */
	readonly apiEndpointCalls?: ReadonlyArray<ActiveApiEndpointCall>;
	/** Whether the global work indicator is active. Defaults to `false`. */
	readonly workIndicatorActive?: boolean;
	/** Active build skew state, if any. */
	readonly buildSkew?: BuildSkew;
};

/** Optional operation overrides supplied to `createVormaTestClient`. */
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

/** Options accepted by `createVormaTestClient`. */
export type VormaTestClientOptions<App extends AppContract> = {
	/** Initial client state seeded into the real engine at boot. */
	readonly state?: VormaTestStateSeed;
	/** Optional operation overrides layered over the real `VormaClientService`. */
	readonly handlers?: VormaTestClientHandlers<App>;
	/** Optional pre-created `MemoryHost`; creates a fresh `createMemoryHost` when omitted. */
	readonly memoryHost?: MemoryHost<unknown>;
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
	/** Optional existing `AtomRegistry` to populate; creates a fresh isolated registry when omitted. */
	readonly registry?: AtomRegistry.AtomRegistry;
	/** Optional extra Effect services merged into the test client's assembled service context. */
	readonly services?: Context.Context<never>;
	/** Optional Effect `Clock` injected into the real client runtime. */
	readonly clock?: Clock.Clock;
};

/** Recorded `client.navigate` invocation. */
export type VormaTestNavCall<App extends AppContract> = {
	/** Raw navigation target and options passed to `client.navigate`. */
	readonly target: NavTarget<App> & NavOptions;
	/** Encoded href resolved from `target`. */
	readonly href: string;
};

/** Recorded `client.prefetch` invocation. */
export type VormaTestPrefetchCall<App extends AppContract> = {
	/** Raw navigation target passed to `client.prefetch`. */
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

/** Recorded calls and failures observed by a `VormaTestClient`. */
export type VormaTestCalls<App extends AppContract> = {
	/** Recorded `client.navigate` invocations with their resolved hrefs. */
	readonly navigations: ReadonlyArray<VormaTestNavCall<App>>;
	/** Recorded `client.traverseHistory`, `client.goBackInHistory`, and `client.goForwardInHistory` deltas. */
	readonly historyTraversals: ReadonlyArray<number>;
	/** Recorded `client.prefetch` invocations with their resolved hrefs. */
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
	/** Real `VormaClientService` instance wired to `registry` and `memoryHost`, recording all calls. */
	readonly client: VormaClientService<App>;
	/** Isolated `AtomRegistry` owned or populated by the real client engine. */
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
	/** Disposes the real client engine, cancels timers and fibers, and disposes `registry` when owned. */
	readonly dispose: () => void;
};

const EMPTY_DOCUMENT_ATTRS: DocumentAttrs = {
	html: {},
	head: {},
	body: {},
};

const IDLE_REVALIDATION: RevalidationState = {
	phase: "idle",
	lastResult: Option.none(),
};

function resolveTestOrigin(seed: VormaTestStateSeed): string {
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
			transitionMode: "blocking",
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
): ReadonlyArray<RouteEntry> {
	return matches.map((entry) => {
		return {
			match: {
				pattern: entry.pattern,
				params: entry.params ?? {},
				splatValues: entry.splatValues ?? [],
				input: entry.input,
				serverOutput: entry.serverOutput,
				clientOutput: entry.clientOutput,
			} as AnyPatternMatch<RuntimeApp>,
			view: undefined,
			hasClientLoader: Object.hasOwn(entry, "clientOutput"),
			layerResources: createLayerResources({
				owner: ctx.generation,
				onCleanupErrorFn: () => undefined,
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
		prefetches: core.prefetches,
		apiEndpointCalls: core.apiEndpointCalls,
		workIndicatorActive: core.workIndicatorActive,
		...(core.buildSkew === undefined ? {} : { buildSkew: core.buildSkew }),
	};
}

function applySeedToCtx(input: {
	readonly ctx: ClientCtx;
	readonly memoryHost: MemoryHost<unknown>;
	readonly seed: VormaTestStateSeed;
	readonly advanceRevision: boolean;
	readonly previousSeed?: VormaTestStateSeed;
}): void {
	const { ctx, memoryHost, seed } = input;
	if (getCoreState(ctx).lifecycle === "disposed") {
		return;
	}
	const origin = resolveTestOrigin(seed);
	const resolvedUrl = new URL(seed.href ?? "/", origin);
	memoryHost.setCurrentEntry({
		href: resolvedUrl.href,
		userState: seed.historyState,
		...(seed.historyEntryKey === undefined
			? {}
			: { entryKey: seed.historyEntryKey }),
	});
	const entry = Result.getOrUndefined(memoryHost.readHistoryEntry());
	const previous = getCoreState(ctx);
	const previousFrame = previous.frame;
	const entries =
		previousFrame !== undefined &&
		input.previousSeed !== undefined &&
		seed.matches === input.previousSeed.matches
			? previousFrame.entries
			: toRouteEntries(ctx, seed.matches ?? []);
	const revision = input.advanceRevision
		? ++ctx.frameRevision
		: (previousFrame?.revision ?? ++ctx.frameRevision);
	const destination = readDestination(resolvedUrl);
	const nextFrame: CommittedFrame = {
		assetBuildId: TEST_BUILD_ID,
		kind: "prepared",
		cacheWrite: { destination, state: { kind: "retired" } },
		revision,
		href: resolvedUrl.href,
		destination,
		clientLoaderLocation: {
			href: resolvedUrl.href,
			historyState: seed.historyState,
		},
		historyState: seed.historyState,
		entries,
		error:
			seed.error === undefined
				? undefined
				: {
						positionIndex: entries.length,
						pattern:
							"pattern" in seed.error
								? seed.error.pattern
								: undefined,
						error: seed.error,
					},
		head: previousFrame?.head ?? [],
		documentAttrs: previousFrame?.documentAttrs ?? EMPTY_DOCUMENT_ATTRS,
		stylesheets: previousFrame?.stylesheets ?? EMPTY_HOST_STYLESHEETS,
		readSequence: ++ctx.lastSequence,
		generation: ctx.generation,
		preparedAt: ctx.runtime.monotonicTimeMillis(),
		records:
			entries === previousFrame?.entries
				? previousFrame.records
				: toBootstrapRoutes(seed.matches ?? []),
		serverFailure: undefined,
		immediatePacks: [],
		entryKey: seed.historyEntryKey ?? entry?.entryKey,
		entryPosition: entry?.position,
		entryNavigationIndex: entry?.navigationIndex,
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
		prefetches: seed.prefetches ?? [],
		apiEndpointCalls: seed.apiEndpointCalls ?? [],
		workIndicatorActive: seed.workIndicatorActive ?? false,
		buildSkew: seed.buildSkew,
	};
	const releasePrevious = ctx.releaseFrameOutputs;
	ctx.releaseFrameOutputs = retainLayerResources(entries);
	writeCoreState(ctx, nextState);
	releasePrevious();
}

/**
 * Creates a controllable, zero-DOM Vorma test client backed by the real
 * `@vorma/client` engine, a real `AtomRegistry`, and `createMemoryHost()`.
 *
 * Use this helper to seed route matches, server/client outputs, endpoint
 * replies, and navigation handlers for isolated unit tests of components,
 * hooks, and Effect programs. For lower-level engine tests that control raw
 * wire payloads, history stacks, or immediate packs directly, use
 * `createMemoryHost()`.
 */
export function createVormaTestClient<App extends AppContract>(
	options?: VormaTestClientOptions<App>,
): VormaTestClient<App> {
	// A borrowed registry can have subscribers from a previous test. Publish
	// its new frame and service ownership together so a listener cannot see
	// the new frame through a disposed client during setup.
	let runtimeClient!: VormaTestClient<RuntimeApp>;
	Atom.batch(() => {
		runtimeClient = createRuntimeTestClient(
			options as unknown as VormaTestClientOptions<RuntimeApp>,
		);
	});
	return runtimeClient as unknown as VormaTestClient<App>;
}

function createRuntimeTestClient(
	options?: VormaTestClientOptions<RuntimeApp>,
): VormaTestClient<RuntimeApp> {
	const ownsRegistry = options?.registry === undefined;
	const registry = options?.registry ?? AtomRegistry.make();
	if (Option.isSome(registry.get(applicationContextsAtom))) {
		throw new Error("A Vorma client already owns this AtomRegistry.");
	}
	const handlers = options?.handlers ?? {};
	const initialSeed: VormaTestStateSeed = { ...options?.state };
	const initialOrigin = resolveTestOrigin(initialSeed);
	const initialUrl = new URL(initialSeed.href ?? "/", initialOrigin);

	const initialBootstrap: BootstrapPayload = {
		routes: toBootstrapRoutes(initialSeed.matches ?? []),
		guaranteedPrefixLength: 0,
		failure: undefined,
		immediatePacks: [],
		clientBuildId: TEST_BUILD_ID,
		...MEMORY_CLIENT_CONTRACT,
		runtimeVersion: MEMORY_RUNTIME_VERSION,
		destination: readDestination(initialUrl),
		documentAttrs: EMPTY_DOCUMENT_ATTRS,
		devMode: false,
	};
	const memoryHost =
		options?.memoryHost ??
		createMemoryHost({
			initialHref: initialUrl.href,
			origin: initialOrigin,
			historyState: initialSeed.historyState,
			...(initialSeed.historyEntryKey === undefined
				? {}
				: { historyEntryKey: initialSeed.historyEntryKey }),
			bootstrap: { kind: "parsed", payload: initialBootstrap },
			...(options?.fetchFn === undefined
				? {}
				: { fetchFn: options.fetchFn }),
			...(options?.routes === undefined
				? {}
				: { routes: options.routes }),
			...(options?.endpoints === undefined
				? {}
				: { endpoints: options.endpoints }),
			...(options?.modules === undefined
				? {}
				: { modules: options.modules }),
			...(options?.views === undefined ? {} : { views: options.views }),
		});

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

	let assembledServices: Context.Context<
		VormaClient | AtomRegistry.AtomRegistry
	> = Context.empty() as Context.Context<
		VormaClient | AtomRegistry.AtomRegistry
	>;

	const ctx = createClientCtx({
		clientContract: MEMORY_CLIENT_CONTRACT,
		host: memoryHost,
		registry,
		getServices: () => assembledServices as Context.Context<never>,
		options: {},
		renderer: { mountRoot: () => () => undefined },
		...(options?.clock === undefined ? {} : { clock: options.clock }),
	});
	const managed = createManagedClientFromCtx(ctx);
	Effect.runSync(managed.boot());

	const hasSeedOverlay =
		initialSeed.error !== undefined ||
		initialSeed.commitReason !== undefined ||
		initialSeed.nav !== undefined ||
		initialSeed.lastNavResult !== undefined ||
		initialSeed.revalidation !== undefined ||
		initialSeed.prefetches !== undefined ||
		initialSeed.apiEndpointCalls !== undefined ||
		initialSeed.workIndicatorActive !== undefined ||
		initialSeed.buildSkew !== undefined ||
		(initialSeed.matches?.some((match) =>
			Object.hasOwn(match, "clientOutput"),
		) ??
			false);
	if (hasSeedOverlay) {
		applySeedToCtx({
			ctx,
			memoryHost,
			seed: initialSeed,
			advanceRevision: false,
		});
	}

	const wrappedClient: VormaClientService<RuntimeApp> = {
		registry: managed.client.registry,
		toHref: managed.client.toHref,
		trackWork: managed.client.trackWork,
		events: managed.client.events,
		getState: managed.client.getState,
		navigate: (target) => {
			return Effect.suspend(() => {
				const resolved = resolveTargetHref(
					target as RawTarget,
					memoryHost.getCurrentHref(),
				);
				if (Result.isFailure(resolved)) {
					return Effect.fail(
						new NavError({
							stage: "target",
							msg: resolved.failure,
							cause: new Error(resolved.failure),
						}),
					);
				}
				navigations.push({ target, href: resolved.success });
				if (handlers.navigateFn !== undefined) {
					for (const listener of Array.from(ctx.navStartListeners)) {
						listener();
					}
					return handlers.navigateFn(target);
				}
				return managed.client.navigate(target);
			});
		},
		traverseHistory: (delta) => {
			return Effect.suspend(() => {
				if (!checkHistoryDelta(delta) || delta === 0) {
					return managed.client.traverseHistory(delta);
				}
				historyTraversals.push(delta);
				if (handlers.traverseHistoryFn !== undefined) {
					return handlers.traverseHistoryFn(delta);
				}
				return managed.client.traverseHistory(delta);
			});
		},
		goBackInHistory: () => wrappedClient.traverseHistory(-1),
		goForwardInHistory: () => wrappedClient.traverseHistory(1),
		prefetch: (target) => {
			return Effect.suspend(() => {
				const resolved = resolveTargetHref(
					target as RawTarget,
					memoryHost.getCurrentHref(),
				);
				if (Result.isFailure(resolved)) {
					return Effect.fail(
						new PrefetchError({
							reason: "invalid-target",
							msg: resolved.failure,
							cause: new Error(resolved.failure),
						}),
					);
				}
				prefetches.push({ target, href: resolved.success });
				if (handlers.prefetchFn !== undefined) {
					return handlers.prefetchFn(target);
				}
				return managed.client.prefetch(target);
			});
		},
		preloadAssets: (target) => {
			return Effect.suspend(() => {
				const resolved = resolveTargetHref(
					target as RawTarget,
					memoryHost.getCurrentHref(),
				);
				if (Result.isFailure(resolved)) {
					return Effect.fail(
						new AssetPreloadError({
							reason: "invalid-target",
							msg: resolved.failure,
							cause: new Error(resolved.failure),
						}),
					);
				}
				assetPreloads.push({ target, href: resolved.success });
				if (handlers.preloadAssetsFn !== undefined) {
					return handlers.preloadAssetsFn(target);
				}
				return managed.client.preloadAssets(target);
			});
		},
		streamApiEndpoint: (call, streamOptions) => {
			return Stream.suspend(() => {
				apiEndpointStreams.push({ call, options: streamOptions });
				return (
					handlers.streamApiEndpointFn ??
					managed.client.streamApiEndpoint
				)(call, streamOptions);
			});
		},
		callApiEndpoint: (call) => {
			return Effect.suspend(() => {
				const rawCall = call as AnyApiEndpointCall<RuntimeApp>;
				apiEndpointCalls.push(rawCall);
				if (handlers.callApiEndpointFn !== undefined) {
					return handlers.callApiEndpointFn(rawCall);
				}
				return managed.client.callApiEndpoint(call);
			}) as never;
		},
		revalidate: (revalidateOptions) => {
			return Effect.suspend(() => {
				revalidations.push(revalidateOptions);
				if (handlers.revalidateFn !== undefined) {
					return handlers.revalidateFn(revalidateOptions);
				}
				return managed.client.revalidate(revalidateOptions);
			});
		},
		invalidateClientData: (invalidationOptions) => {
			return Effect.suspend(() => {
				invalidations.push(invalidationOptions);
				if (handlers.invalidateClientDataFn !== undefined) {
					return handlers.invalidateClientDataFn(invalidationOptions);
				}
				return managed.client.invalidateClientData(invalidationOptions);
			});
		},
		syncUrl: (syncOptions) => {
			return syncUrlOnCtx(ctx, syncOptions, (navInput, meta) => {
				const navTarget = {
					...meta.target,
					replace: navInput.replace,
					scrollToTop: navInput.scrollToTop,
					scrollToHash: navInput.scrollToHash,
					skipWorkIndicator: navInput.skipWorkIndicator,
				} as NavTarget<RuntimeApp> & NavOptions;
				navigations.push({ target: navTarget, href: meta.rawHref });
				if (handlers.navigateFn !== undefined) {
					return handlers.navigateFn(navTarget);
				}
				return startNav(ctx, navInput);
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

	const baseServices = options?.services ?? Context.empty();
	assembledServices = Context.add(
		Context.add(
			Context.add(baseServices, VormaClient, wrappedClient),
			VormaInternalCtx,
			ctx,
		),
		AtomRegistry.AtomRegistry,
		registry,
	);
	registry.set(applicationContextsAtom, Option.some(assembledServices));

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
					if (handlers.prefetchFn !== undefined) {
						Effect.runFork(
							Effect.ignore(
								handlers.prefetchFn({ href: targetHref }),
							),
						);
						return () => undefined;
					}
					return holdPrefetch(ctx, url);
				},
			});
		},
	};

	const layer: Layer.Layer<VormaClient | AtomRegistry.AtomRegistry> =
		Layer.succeedContext(assembledServices);

	return {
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
				seed: next,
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
				seed: updateFn(current),
				previousSeed: current,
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
		dispose: () => {
			if (getCoreState(ctx).lifecycle === "disposed") {
				return;
			}
			Effect.runCallback(managed.disposeEffect(), {
				onExit: () => {
					registry.set(coreStateAtom, {
						...INITIAL_CORE_STATE,
						lifecycle: "disposed",
					});
					registry.set(applicationContextsAtom, Option.none());
					if (ownsRegistry) {
						registry.dispose();
					}
				},
			});
		},
	};
}
