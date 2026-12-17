import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Result from "effect/Result";
import type {
	CancelTraversalResult,
	HostBootstrapData,
	HostDocumentLoad,
	HostDocumentPlan,
	HostEventHandlers,
	HostHistoryEntry,
	HostPointerModality,
	HostResidentImmediatePack,
	HostScrollPosition,
	HostScrollTarget,
	HostStylesheetSet,
	HostUnsettledTraversal,
	BrowserNavigationHost,
} from "../engine/host.ts";
import { checkHistoryDelta } from "../engine/host.ts";
import { stripTransportKeys } from "../engine/read-page.ts";
import { readDestination } from "../engine/targets.ts";
import type { PendingNav, TransitionMode } from "../engine/types.ts";
import type { RendererNeutralViewDef } from "../engine/views.ts";
import {
	DEFAULT_BASE_HREF,
	HTTP_PROTOCOL,
	PATTERN_PROTOCOL,
} from "../protocol/contract.ts";
import type {
	AssetPreloadPayload,
	BootstrapPayload,
	DocumentAttrs,
	ErrorViewAssets,
	HeadItem,
	ImmediatePack,
	PageServerFailure,
	RouteRecord,
} from "../protocol/wire.ts";
import { createRandomId } from "../random-id.ts";

/*
Pure in-memory `NavigationHost` implementation with zero browser globals.
Models history stack push/replace/traversal/rollback (preserving forward
entries on cancelled traversal), virtual head/documentAttrs/stylesheets,
scroll memory, focus events, seeded bootstrap data, configurable fetch and
module loading, and deterministic focus/dev/bfcache triggers.
*/

const DEFAULT_MEMORY_BUILD_ID = "memory-host";
export const MEMORY_API_VERSION = "memory-api";
/** Simulated protocol and data identities of a default in-memory server. */
export const MEMORY_CLIENT_CONTRACT = {
	apiVersion: MEMORY_API_VERSION,
	protocolVersion: HTTP_PROTOCOL.version,
	contractVersion: "memory-pages",
} as const;
export const MEMORY_RUNTIME_VERSION = "memory-runtime";

/** Wire route entry accepted by `MemoryRoutePayload`. */
export type MemoryWireRoute = {
	/** Opaque server proof for this route's exact loader inputs and output. Requires page-level `coherence`. */
	readonly coherenceToken?: string;
	/** Reuse the mounted output at this position. Echo the submitted `coherenceToken` and inputs, and omit `serverOutput`. */
	readonly unchanged?: true;
	/** Route pattern string (for example, `"/"` or `"/items/:id"`). */
	readonly pattern: string;
	/** Decoded dynamic path parameters for this position. */
	readonly params?: Readonly<Record<string, string>>;
	/** Decoded trailing splat path segments for this position. */
	readonly splatValues?: ReadonlyArray<string>;
	/** View module import URL, or `null` when this position has no client view module. */
	readonly importUrl?: string | null;
	/** Static styles in this view’s cascade order. */
	readonly cssBundles?: ReadonlyArray<string>;
	/** Server loader output serialized into the wire route record. */
	readonly serverOutput?: unknown;
	/** Server-parsed search input serialized into the wire route record. */
	readonly searchInput?: unknown;
	/** The browser parses these fields from the live URL during reconciliation. */
	readonly clientOnlySearchShape?: RouteRecord["clientOnlySearchShape"];
	/** Server search contract used to prestart learned client loaders. */
	readonly searchShape?: RouteRecord["searchShape"];
	/** Assets of the independently loaded error component for this route. */
	readonly errorView?: ErrorViewAssets;
	/** Route transition mode; defaults to `"blocking"`. */
	readonly transitionMode?: TransitionMode;
	/** Whether this route declares a server loader on the server. */
	readonly hasServerLoader?: boolean;
};

/** Declarative navigation payload returned by a `MemoryRouteHandler`. */
export type MemoryRoutePayload = {
	/** Supply `{}` to enable conditional reuse. Set `livePath` to the same-origin subscription path to also enable live invalidation. */
	readonly coherence?: BootstrapPayload["coherence"];
	/** Ordered matched route records from outermost layout to leaf view. */
	readonly routes: ReadonlyArray<MemoryWireRoute>;
	/** Layout-scoped immediate transition packs returned with this navigation payload. */
	readonly immediatePacks?: ReadonlyArray<ImmediatePack>;
	/** Managed head items for the page. */
	readonly head?: ReadonlyArray<HeadItem>;
	/** Managed `html`, `head`, and `body` document attributes. */
	readonly documentAttrs?: Partial<DocumentAttrs>;
	/** Static JavaScript module dependency URLs to preload. */
	readonly deps?: ReadonlyArray<string>;
	/** Optional server failure envelope at a failing route position. */
	readonly failure?: {
		/** Assets of the error component at the failing position. */
		readonly errorView?: ErrorViewAssets;
	} & (
		| {
				/** Zero-based index of the failing route position. */
				readonly index: number;
				/** HTTP failure status code (`400`–`599`). */
				readonly status: number;
				/** Public declared error value returned by the server loader. */
				readonly declaredError: unknown;
		  }
		| {
				/** Zero-based index of the failing route position. */
				readonly index: number;
				/** HTTP failure status code (`400`–`599`). */
				readonly status: number;
				/** Public rejection envelope returned by the server. */
				readonly rejection: {
					/** Public rejection message visible to the client. */
					readonly clientMsg: string;
				};
		  }
		| {
				/** Zero-based index of the failing route position. */
				readonly index: number;
				/** HTTP failure status code (`400`–`599`). */
				readonly status: number;
		  }
	);
	/** HTTP response status, inferred from the failure or not-found view when omitted. */
	readonly status?: number;
	/** Optional extra HTTP headers merged onto the synthesized response. */
	readonly headers?: HeadersInit;
};

/** Declarative route handler for `createMemoryHost({ routes })`. */
export type MemoryRouteHandler =
	| MemoryRoutePayload
	| Response
	| ((
			url: URL,
			request: Request,
	  ) =>
			| MemoryRoutePayload
			| Response
			| Promise<MemoryRoutePayload | Response>);

/** Declarative endpoint response returned by a `MemoryEndpointHandler`. */
export type MemoryEndpointReply =
	| Response
	| {
			/** HTTP status code; defaults to `200`. */
			readonly status?: number;
			/** Optional extra HTTP headers merged onto the synthesized response. */
			readonly headers?: HeadersInit;
			/** JSON-serializable endpoint output payload. */
			readonly output?: unknown;
			/** Sets Vorma's no-output header and omits the response body when true. */
			readonly noOutput?: boolean;
	  };

/** Declarative API endpoint handler for `createMemoryHost({ endpoints })`. */
export type MemoryEndpointHandler =
	| MemoryEndpointReply
	| ((
			url: URL,
			request: Request,
	  ) => MemoryEndpointReply | Promise<MemoryEndpointReply>);

/** Stylesheet loading simulation mode for `createMemoryHost`. */
export type MemoryStylesheetMode =
	| "immediate-success"
	| "immediate-failure"
	| "manual";

/** Options accepted by `createMemoryHost`. */
export type MemoryHostOptions<MountTarget = unknown> = {
	/** Initial URL (absolute or relative to `origin`); defaults to `"http://localhost/"`. */
	readonly initialHref?: string;
	/** Base origin for relative `initialHref`; defaults to `"http://localhost"`. */
	readonly origin?: string;
	/** Initial history entry user state. */
	readonly historyState?: unknown;
	/** Initial history entry key; generated automatically if omitted. */
	readonly historyEntryKey?: string;
	/** Build identifier used in default bootstrap payloads and synthetic responses. */
	readonly clientBuildId?: string;
	/** Enables dev-mode hooks in the default bootstrap payload when true. */
	readonly devMode?: boolean;
	/** Explicit bootstrap payload or raw `HostBootstrapData` override. */
	readonly bootstrap?: BootstrapPayload | HostBootstrapData;
	/** Initial managed head items already present at boot. */
	readonly initialHead?: ReadonlyArray<HeadItem>;
	/** Initial managed stylesheet bundle identifiers already active at boot. */
	readonly initialStylesheets?: ReadonlyArray<string>;
	/** Initial document attributes already applied at boot. */
	readonly initialDocumentAttrs?: Partial<DocumentAttrs>;
	/** Mount target returned by `resolveMountTarget`; defaults to an opaque token object. */
	readonly mountTarget?: MountTarget;
	/** When set, `resolveMountTarget` fails with this error (for testing missing mount targets). */
	readonly failMountTarget?: {
		readonly msg: string;
		readonly cause: unknown;
	};
	/** Custom HTTP fetch handler; overrides `routes` and `endpoints` when provided. */
	readonly fetchFn?: (request: Request) => Promise<Response>;
	/** Declarative page payload handlers keyed by pathname+search, pathname, or `"*"`. */
	readonly routes?: Readonly<Record<string, MemoryRouteHandler>>;
	/** Declarative API endpoint handlers keyed by `"METHOD /path"`, `"/path"`, or `"*"`. */
	readonly endpoints?: Readonly<Record<string, MemoryEndpointHandler>>;
	/** In-memory dynamic module map keyed by module URL. */
	readonly modules?: Readonly<Record<string, unknown>>;
	/** Custom dynamic module loader; consulted when `modules` does not contain `url`. */
	readonly loadModuleFn?: (url: string) => Promise<unknown>;
	/** Resident views resolved synchronously before dynamic module loading. */
	readonly views?: ReadonlyArray<RendererNeutralViewDef>;
	/** Host-supplied resident immediate packs for bundled local transitions. */
	readonly residentImmediatePacks?: ReadonlyArray<HostResidentImmediatePack>;
	/** Default stylesheet settlement mode; defaults to `"immediate-success"`. */
	readonly stylesheetMode?: MemoryStylesheetMode;
	/** Per-bundle stylesheet settlement mode overrides. */
	readonly stylesheetOutcomes?: Readonly<
		Record<string, "success" | "failure" | "manual">
	>;
};

/** Recorded focus/scroll application performed by the engine on `MemoryHost`. */
export type MemoryScrollAndFocusCall = {
	/** Requested scroll coordinates or fragment hash target. */
	readonly target: HostScrollTarget;
	/** Whether post-navigation accessible focus movement was requested. */
	readonly moveFocus: boolean;
};

/** Inspectable, deterministic in-memory `NavigationHost` for pure-Node testing. */
export type MemoryHost<MountTarget = unknown> =
	BrowserNavigationHost<MountTarget> & {
		/** Snapshot of the in-memory history stack and current active index. */
		readonly getHistorySnapshot: () => {
			readonly entries: ReadonlyArray<HostHistoryEntry>;
			readonly index: number;
		};
		/** Current virtual managed head items. */
		readonly getHead: () => ReadonlyArray<HeadItem>;
		/** Current virtual document attributes (`html`, `head`, `body`). */
		readonly getDocumentAttrs: () => DocumentAttrs;
		/** Currently active managed stylesheet bundle identifiers. */
		readonly getActiveStylesheets: () => ReadonlyArray<string>;
		/** Stylesheet bundles that settled with simulated load failure (without failing navigation). */
		readonly getFailedStylesheets: () => ReadonlyArray<string>;
		/** Stylesheet bundles currently waiting for manual settlement via `settleStylesheet`. */
		readonly getPendingStylesheets: () => ReadonlyArray<string>;
		/** Resolves a manual-mode stylesheet preparation with `"success"` or `"failure"`. */
		readonly settleStylesheet: (
			bundle: string,
			outcome?: "success" | "failure",
		) => void;
		/** Module URLs requested via `preloadModules`. */
		readonly getPreloadedModules: () => ReadonlyArray<string>;
		/** Assets that asset preloads started downloading, in call order. */
		readonly getAssetPreloads: () => ReadonlyArray<AssetPreloadPayload>;
		/** Full document loads requested via `leaveDocument` or `reloadDocument`. */
		readonly getDocumentLoads: () => ReadonlyArray<HostDocumentLoad>;
		/** Recorded `applyScrollAndFocus` calls in chronological order. */
		readonly getScrollAndFocusCalls: () => ReadonlyArray<MemoryScrollAndFocusCall>;
		/** Saved scroll positions keyed by history entry key. */
		readonly getSavedScrolls: () => ReadonlyMap<string, HostScrollPosition>;
		/** Updates the virtual viewport scroll offset read by `readScrollPosition`. */
		readonly setScrollPosition: (position: HostScrollPosition) => void;
		/** Reports whether host runtime hooks are currently registered. */
		readonly checkRuntimeHooksRegistered: () => boolean;
		/** Reports whether host event listeners are currently attached. */
		readonly checkListenersAttached: () => boolean;
		/** Replaces the current history entry metadata in place without firing traversal. */
		readonly setCurrentEntry: (input: {
			readonly href: string;
			readonly userState?: unknown;
			readonly entryKey?: string;
		}) => void;
		/** Appends an external history entry and fires `onTraversal` synchronously. */
		readonly pushExternalHistoryEntry: (input: {
			readonly href: string;
			readonly userState?: unknown;
			readonly entryKey?: string;
		}) => void;
		/** Moves history by a nonzero signed 32-bit delta and fires `onTraversal` synchronously when in bounds. */
		readonly traverse: (delta: number) => Result.Result<void, RangeError>;
		/** Fires a host focus/visibility revalidation signal. */
		readonly triggerFocusRevalidate: () => void;
		/** Fires the registered dev-mode revalidation hook (no-op when not in dev mode). */
		readonly triggerDevRevalidate: () => void;
		/** Fires the registered dev-mode CSS link swap hook (no-op when not in dev mode). */
		readonly triggerDevCssLinks: (
			replacements?: ReadonlyArray<readonly [string, string]>,
		) => void;
		/** Fires a host `pagehide` signal so the client persists current scroll position. */
		readonly triggerPageHide: () => void;
		/** Fires a persisted back-forward cache restoration signal. */
		readonly triggerPageShowPersisted: (href?: string) => void;
		/** Updates host pointer modality and notifies the attached client. */
		readonly setPointerModality: (modality: HostPointerModality) => void;
		/** Triggers any active touch-cancel guard registered by link intent. */
		readonly triggerTouchCancel: () => void;
	};

function mergeDocumentAttrs(
	partial: Partial<DocumentAttrs> | undefined,
): DocumentAttrs {
	return {
		html: { ...partial?.html },
		head: { ...partial?.head },
		body: { ...partial?.body },
	};
}

function checkHostBootstrapData(
	value: BootstrapPayload | HostBootstrapData,
): value is HostBootstrapData {
	return (
		"kind" in value &&
		(value.kind === "parsed" ||
			value.kind === "raw-json" ||
			value.kind === "missing")
	);
}

function resolveOrigin(options?: {
	readonly initialHref?: string;
	readonly origin?: string;
}): string {
	if (options?.origin !== undefined) {
		return new URL(options.origin).origin;
	}
	if (
		options?.initialHref !== undefined &&
		URL.canParse(options.initialHref)
	) {
		return new URL(options.initialHref).origin;
	}
	return new URL(DEFAULT_BASE_HREF).origin;
}

function serializeWireRoute(route: MemoryWireRoute): Record<string, unknown> {
	return { ...route, importUrl: route.importUrl ?? null };
}

function pageHeaders(
	contract: Pick<BootstrapPayload, "contractVersion" | "runtimeVersion">,
) {
	return {
		[HTTP_PROTOCOL.responseHeaders.protocolVersion]: HTTP_PROTOCOL.version,
		[HTTP_PROTOCOL.responseHeaders.contractVersion]:
			contract.contractVersion,
		[HTTP_PROTOCOL.responseHeaders.runtimeVersion]: contract.runtimeVersion,
	};
}

/** Builds a valid Vorma JSON page response matching the server navigation wire protocol. */
export function buildMemoryPageResponse(
	payload: MemoryRoutePayload,
	clientBuildId: string = DEFAULT_MEMORY_BUILD_ID,
	clientContract: Pick<
		BootstrapPayload,
		"contractVersion" | "runtimeVersion"
	> = { ...MEMORY_CLIENT_CONTRACT, runtimeVersion: MEMORY_RUNTIME_VERSION },
): Response {
	const headers = new Headers(payload.headers);
	for (const [name, value] of Object.entries(pageHeaders(clientContract))) {
		if (!headers.has(name)) {
			headers.set(name, value);
		}
	}
	if (!headers.has(HTTP_PROTOCOL.responseHeaders.contentType)) {
		headers.set(
			HTTP_PROTOCOL.responseHeaders.contentType,
			HTTP_PROTOCOL.mediaTypes.json,
		);
	}
	if (!headers.has(HTTP_PROTOCOL.responseHeaders.clientBuildId)) {
		headers.set(HTTP_PROTOCOL.responseHeaders.clientBuildId, clientBuildId);
	}
	const body: Record<string, unknown> = {
		coherence: payload.coherence,
		routes: payload.routes.map(serializeWireRoute),
		head: payload.head ?? [],
		documentAttrs: mergeDocumentAttrs(payload.documentAttrs),
		deps: payload.deps ?? [],
	};
	if (payload.failure !== undefined) {
		body["failure"] = payload.failure;
	}
	if (
		payload.immediatePacks !== undefined &&
		payload.immediatePacks.length > 0
	) {
		body["immediatePacks"] = payload.immediatePacks;
	}
	return new Response(JSON.stringify(body), {
		status:
			payload.status ??
			payload.failure?.status ??
			(payload.routes.at(-1)?.pattern === PATTERN_PROTOCOL.notFoundPattern
				? 404
				: 200),
		headers,
	});
}

function buildMemoryEndpointResponse(
	reply: MemoryEndpointReply,
	apiVersion: string,
): Response {
	if (reply instanceof Response) {
		return reply;
	}
	const headers = new Headers(reply.headers);
	if (!headers.has(HTTP_PROTOCOL.responseHeaders.apiVersion)) {
		headers.set(HTTP_PROTOCOL.responseHeaders.apiVersion, apiVersion);
	}
	if (!headers.has(HTTP_PROTOCOL.responseHeaders.protocolVersion)) {
		headers.set(
			HTTP_PROTOCOL.responseHeaders.protocolVersion,
			HTTP_PROTOCOL.version,
		);
	}
	if (reply.noOutput === true) {
		headers.set(
			HTTP_PROTOCOL.responseHeaders.noOutput,
			HTTP_PROTOCOL.headerFlagValue,
		);
		return new Response(null, { status: reply.status ?? 200, headers });
	}
	if (!headers.has(HTTP_PROTOCOL.responseHeaders.contentType)) {
		headers.set(
			HTTP_PROTOCOL.responseHeaders.contentType,
			HTTP_PROTOCOL.mediaTypes.json,
		);
	}
	return new Response(JSON.stringify(reply.output ?? null), {
		status: reply.status ?? 200,
		headers,
	});
}

function buildDefaultBootstrap(input: {
	readonly initialUrl: URL;
	readonly clientBuildId: string;
	readonly devMode: boolean;
	readonly documentAttrs: DocumentAttrs;
	readonly routes?: ReadonlyArray<RouteRecord>;
	readonly failure?: PageServerFailure;
}): BootstrapPayload {
	return {
		routes: input.routes ?? [],
		guaranteedPrefixLength: 0,
		failure: input.failure,
		immediatePacks: [],
		clientBuildId: input.clientBuildId,
		...MEMORY_CLIENT_CONTRACT,
		runtimeVersion: MEMORY_RUNTIME_VERSION,
		destination: readDestination(input.initialUrl),
		documentAttrs: input.documentAttrs,
		devMode: input.devMode,
	};
}

/**
 * Creates a pure in-memory `NavigationHost` with zero browser DOM dependencies
 * for testing the real `@vorma/client` engine in Node or custom environments.
 *
 * Use `createMemoryHost` directly with `createClientDefinitionWithUiAdapter` (or
 * as `options.host` on `@vorma/client/react` / `@vorma/client/effect-ui`) when
 * testing full navigation, history rollback, `immediate_pack` transitions,
 * stylesheets, and focus or dev triggers without browser globals. For simpler
 * seeded component and hook tests, see `createVormaTestClient`.
 */
export function createMemoryHost<MountTarget = unknown>(
	options?: MemoryHostOptions<MountTarget>,
): MemoryHost<MountTarget> {
	const origin = resolveOrigin(options);
	const initialUrl = new URL(options?.initialHref ?? "/", origin);
	const bootstrap = options?.bootstrap;
	const initialPayload =
		bootstrap === undefined
			? undefined
			: checkHostBootstrapData(bootstrap)
				? bootstrap.kind === "parsed"
					? bootstrap.payload
					: undefined
				: bootstrap;
	const clientBuildId =
		options?.clientBuildId ??
		initialPayload?.clientBuildId ??
		DEFAULT_MEMORY_BUILD_ID;
	const pageContract = initialPayload ?? {
		...MEMORY_CLIENT_CONTRACT,
		runtimeVersion: MEMORY_RUNTIME_VERSION,
	};
	const apiVersion = initialPayload?.apiVersion ?? MEMORY_API_VERSION;
	const devMode = options?.devMode === true;
	const defaultTarget =
		options?.mountTarget !== undefined
			? options.mountTarget
			: ({ kind: "memory-mount-target" } as unknown as MountTarget);

	let epoch = createRandomId();
	let nextNavigationIndex = 1;
	let entries: Array<HostHistoryEntry> = [
		{
			href: initialUrl.href,
			userState: options?.historyState,
			entryKey: options?.historyEntryKey ?? createRandomId(),
			position: { epoch, index: 0 },
			navigationIndex: 0,
		},
	];
	let historyIndex = 0;

	let head: ReadonlyArray<HeadItem> = [...(options?.initialHead ?? [])];
	let documentAttrs: DocumentAttrs = mergeDocumentAttrs(
		options?.initialDocumentAttrs,
	);
	let activeStylesheets: ReadonlyArray<string> = [
		...(options?.initialStylesheets ?? []),
	];
	const failedStylesheets: Array<string> = [];
	const preloadedModules: Array<string> = [];
	const assetPreloads: Array<AssetPreloadPayload> = [];
	const documentLoads: Array<HostDocumentLoad> = [];
	const scrollAndFocusCalls: Array<MemoryScrollAndFocusCall> = [];
	const savedScrolls = new Map<string, HostScrollPosition>();
	let scrollPosition: HostScrollPosition = { x: 0, y: 0 };

	let leavingState:
		| {
				readonly nav: PendingNav;
				readonly unsettledTraversal: HostUnsettledTraversal;
		  }
		| undefined;

	let activeListeners: HostEventHandlers | undefined;
	let activeRuntimeHooks:
		| Parameters<
				BrowserNavigationHost<MountTarget>["attachRuntimeHooks"]
		  >[0]
		| undefined;
	const touchCancelGuards = new Set<() => void>();

	const pendingStylesheets = new Map<
		string,
		Map<HostStylesheetSet[number], Deferred.Deferred<void>>
	>();
	const failedHandles = new WeakSet<HostStylesheetSet[number]>();
	const viewsByPattern = new Map<string, RendererNeutralViewDef>();
	for (const view of options?.views ?? []) {
		viewsByPattern.set(view.pattern, view);
	}

	function currentEntry(): HostHistoryEntry {
		return entries[historyIndex]!;
	}

	function resolveStylesheetMode(
		bundle: string,
	): "success" | "failure" | "manual" {
		const specific = options?.stylesheetOutcomes?.[bundle];
		if (specific !== undefined) {
			return specific;
		}
		const mode = options?.stylesheetMode ?? "immediate-success";
		if (mode === "immediate-failure") {
			return "failure";
		}
		if (mode === "manual") {
			return "manual";
		}
		return "success";
	}

	function defaultFetch(request: Request): Promise<Response> {
		const url = new URL(request.url);
		const assets = url.searchParams.has(
			HTTP_PROTOCOL.queryKeys.assetPreload,
		);
		if (
			assets ||
			url.searchParams.has(HTTP_PROTOCOL.queryKeys.viewPayload)
		) {
			const cleanUrl = stripTransportKeys(url);
			const destination = readDestination(cleanUrl);
			const routeHandler = options?.routes?.[destination] ??
				options?.routes?.[cleanUrl.pathname] ??
				options?.routes?.["*"] ?? { routes: [] };
			if (routeHandler instanceof Response) {
				return Promise.resolve(routeHandler.clone());
			}
			const produced =
				typeof routeHandler === "function"
					? routeHandler(cleanUrl, request)
					: routeHandler;
			return Promise.resolve(produced).then((value) => {
				return value instanceof Response
					? value
					: assets
						? answerAssetPreload(value)
						: buildMemoryPageResponse(
								value,
								clientBuildId,
								pageContract,
							);
			});
		}
		const keyWithMethod = `${request.method.toUpperCase()} ${url.pathname}`;
		const endpointHandler =
			options?.endpoints?.[keyWithMethod] ??
			options?.endpoints?.[url.pathname] ??
			options?.endpoints?.["*"];
		if (endpointHandler === undefined) {
			return Promise.reject(
				new Error(
					`No memory host endpoint handler configured for ${keyWithMethod}.`,
				),
			);
		}
		if (endpointHandler instanceof Response) {
			return Promise.resolve(endpointHandler.clone());
		}
		const produced =
			typeof endpointHandler === "function"
				? endpointHandler(url, request)
				: endpointHandler;
		return Promise.resolve(produced).then((value) => {
			return buildMemoryEndpointResponse(value, apiVersion);
		});
	}

	/**
	 * Answers an asset preload request with the assets of the page that the
	 * route handler answers for its destination: each route's module, the
	 * page's static dependencies, and its stylesheets. A handler that answers
	 * with a `Response` answers the asset preload request with it too.
	 */
	function answerAssetPreload(value: MemoryRoutePayload): Response {
		const moduleUrls = [
			...value.routes.flatMap((route) => {
				return typeof route.importUrl === "string"
					? [route.importUrl]
					: [];
			}),
			...(value.deps ?? []),
		];
		return Response.json(
			{
				modules: [...new Set(moduleUrls)],
				cssBundles: [
					...new Set(
						value.routes.flatMap((route) => route.cssBundles ?? []),
					),
				],
			},
			{
				headers: {
					...pageHeaders(pageContract),
					[HTTP_PROTOCOL.responseHeaders.clientBuildId]:
						clientBuildId,
				},
			},
		);
	}

	function traverse(
		delta: number,
		delivery: "queued" | "synchronous",
	): Result.Result<void, RangeError> {
		if (!checkHistoryDelta(delta) || delta === 0) {
			return Result.fail(
				new RangeError(
					"A history move requires a nonzero signed 32-bit integer.",
				),
			);
		}
		const target = historyIndex + delta;
		if (target >= 0 && target < entries.length) {
			historyIndex = target;
			const listener = activeListeners;
			if (delivery === "queued") {
				queueMicrotask(() => {
					if (listener === activeListeners) {
						listener?.onTraversal();
					}
				});
			} else {
				listener?.onTraversal();
			}
		}
		return Result.succeed(undefined);
	}

	function findDepartedIndex(departed: HostHistoryEntry): number {
		if (departed.entryKey !== undefined) {
			const byKey = entries.findIndex(
				(entry) => entry.entryKey === departed.entryKey,
			);
			if (byKey !== -1) {
				return byKey;
			}
		}
		if (departed.navigationIndex !== undefined) {
			const byNav = entries.findIndex(
				(entry) => entry.navigationIndex === departed.navigationIndex,
			);
			if (byNav !== -1) {
				return byNav;
			}
		}
		if (departed.position !== undefined) {
			const pos = departed.position;
			const byPos = entries.findIndex((entry) => {
				return (
					entry.position?.epoch === pos.epoch &&
					entry.position.index === pos.index
				);
			});
			if (byPos !== -1) {
				return byPos;
			}
		}
		return -1;
	}

	return {
		resolveMountTarget: (override) => {
			if (override !== undefined) {
				return Result.succeed(override);
			}
			if (options?.failMountTarget !== undefined) {
				return Result.fail(options.failMountTarget);
			}
			return Result.succeed(defaultTarget);
		},

		readBootstrapData: (): HostBootstrapData => {
			if (options?.bootstrap !== undefined) {
				return checkHostBootstrapData(options.bootstrap)
					? options.bootstrap
					: { kind: "parsed", payload: options.bootstrap };
			}
			return {
				kind: "parsed",
				payload: buildDefaultBootstrap({
					initialUrl,
					clientBuildId,
					devMode,
					documentAttrs,
				}),
			};
		},

		getCurrentHref: () => currentEntry().href,

		readHistoryEntry: () => Result.succeed(currentEntry()),

		writeHistoryEntry: ({ href, historyState, historyEntry }) => {
			if (historyEntry.kind === "keep") {
				return Result.succeed(historyEntry.entry);
			}
			const current = currentEntry();
			if (historyEntry.kind === "boot") {
				epoch = createRandomId();
				const booted: HostHistoryEntry = {
					href: current.href,
					userState: current.userState,
					entryKey: current.entryKey ?? createRandomId(),
					position: { epoch, index: 0 },
					navigationIndex: current.navigationIndex ?? 0,
				};
				entries[historyIndex] = booted;
				return Result.succeed(booted);
			}
			if (historyEntry.kind === "adopt") {
				if (current.entryKey !== undefined) {
					return Result.succeed(current);
				}
				const adopted: HostHistoryEntry = {
					...current,
					entryKey: createRandomId(),
				};
				entries[historyIndex] = adopted;
				return Result.succeed(adopted);
			}
			const absoluteHref = new URL(href, current.href).href;
			if (historyEntry.placement === "push") {
				const nextPosIndex =
					current.position?.epoch === epoch
						? current.position.index + 1
						: historyIndex + 1;
				const pushed: HostHistoryEntry = {
					href: absoluteHref,
					userState: historyState,
					entryKey: createRandomId(),
					position: { epoch, index: nextPosIndex },
					navigationIndex: nextNavigationIndex++,
				};
				entries = [...entries.slice(0, historyIndex + 1), pushed];
				historyIndex = entries.length - 1;
				return Result.succeed(pushed);
			}
			const replaced: HostHistoryEntry = {
				href: absoluteHref,
				userState: historyState,
				entryKey: createRandomId(),
				position: current.position ?? { epoch, index: historyIndex },
				navigationIndex: current.navigationIndex,
			};
			entries[historyIndex] = replaced;
			return Result.succeed(replaced);
		},

		traverseHistory: (delta) => traverse(delta, "queued"),

		cancelTraversal: (traversal): CancelTraversalResult => {
			const departedIndex = findDepartedIndex(traversal.departed);
			if (departedIndex !== -1) {
				historyIndex = departedIndex;
				return { kind: "settled" };
			}
			epoch = createRandomId();
			const replaced: HostHistoryEntry = {
				href: traversal.departed.href,
				userState: traversal.departed.userState,
				entryKey: createRandomId(),
				position: { epoch, index: 0 },
				navigationIndex: currentEntry().navigationIndex,
			};
			entries[historyIndex] = replaced;
			return { kind: "replaced", entry: replaced };
		},

		leaveDocument: ({ load, pendingNav, unsettledTraversal }) => {
			documentLoads.push(load);
			if (pendingNav !== undefined && unsettledTraversal !== undefined) {
				leavingState = { nav: pendingNav, unsettledTraversal };
			}
			return Result.succeed(undefined);
		},

		reloadDocument: () => {
			documentLoads.push({ kind: "reload" });
			return Result.succeed(undefined);
		},

		clearPendingHostState: () => {
			leavingState = undefined;
		},

		checkReturningHistory: () => false,

		getLeavingNav: () => leavingState?.nav,

		getLeavingTraversal: () => leavingState?.unsettledTraversal,

		fetch: (request) => {
			return options?.fetchFn !== undefined
				? options.fetchFn(request)
				: defaultFetch(request);
		},

		loadModule: (url) => {
			if (
				options?.modules !== undefined &&
				Object.hasOwn(options.modules, url)
			) {
				return Promise.resolve(options.modules[url]);
			}
			if (options?.loadModuleFn !== undefined) {
				return options.loadModuleFn(url);
			}
			return Promise.reject(
				new Error(`No memory host module registered for ${url}.`),
			);
		},

		...(viewsByPattern.size === 0
			? {}
			: {
					resolveResidentView: ({ pattern }) =>
						viewsByPattern.get(pattern),
				}),
		...(options?.residentImmediatePacks === undefined
			? {}
			: { residentImmediatePacks: options.residentImmediatePacks }),

		readInitialHead: () => Result.succeed(head),

		readInitialStylesheets: () => {
			return activeStylesheets.map((bundle) => {
				return { bundle };
			});
		},

		prepareStylesheets: (bundles) => {
			const unique = [...new Set(bundles)];
			return Effect.gen(function* () {
				const waiters: Array<Effect.Effect<void>> = [];
				const stylesheets: HostStylesheetSet = unique.map((bundle) => {
					return { bundle };
				});
				for (const sheet of stylesheets) {
					const { bundle } = sheet;
					const mode = resolveStylesheetMode(bundle);
					if (mode === "failure") {
						failedHandles.add(sheet);
						failedStylesheets.push(bundle);
					} else if (mode === "manual") {
						const deferred = Deferred.makeUnsafe<void>();
						let bucket = pendingStylesheets.get(bundle);
						if (bucket === undefined) {
							bucket = new Map();
							pendingStylesheets.set(bundle, bucket);
						}
						bucket.set(sheet, deferred);
						yield* Effect.addFinalizer(() => {
							return Effect.sync(() => {
								const currentBucket =
									pendingStylesheets.get(bundle);
								if (currentBucket !== undefined) {
									currentBucket.delete(sheet);
									if (currentBucket.size === 0) {
										pendingStylesheets.delete(bundle);
									}
								}
							});
						});
						waiters.push(Deferred.await(deferred));
					}
				}

				const ready =
					waiters.length === 0
						? Effect.void
						: Effect.all(waiters, {
								concurrency: "unbounded",
								discard: true,
							});
				return { stylesheets, ready };
			});
		},

		preloadModules: (urls) => {
			for (const url of urls) {
				preloadedModules.push(url);
			}
		},

		preloadAssets: (assets) => {
			assetPreloads.push(assets);
		},

		planDocumentUpdate: ({
			head: nextHead,
			nextDocumentAttrs,
			stylesheets,
			stylesheetsOnly,
		}) => {
			const plan: HostDocumentPlan = {
				applyFn: () => {
					if (!stylesheetsOnly) {
						head = [...nextHead];
						documentAttrs = mergeDocumentAttrs(nextDocumentAttrs);
					}
					activeStylesheets = stylesheets
						.filter((sheet) => !failedHandles.has(sheet))
						.map((sheet) => sheet.bundle);
					return Result.succeed(undefined);
				},
			};
			return Result.succeed(plan);
		},

		applyDocumentUpdate: (plan) => plan.applyFn(),

		readScrollPosition: () => {
			return { ...scrollPosition };
		},

		rememberScroll: (key, position) => {
			savedScrolls.set(key, { ...position });
		},

		recallScroll: (key) => {
			const saved = savedScrolls.get(key);
			return saved === undefined ? undefined : { ...saved };
		},

		applyScrollAndFocus: ({ target, moveFocus }) => {
			scrollAndFocusCalls.push({ target, moveFocus });
			if ("x" in target) {
				scrollPosition = { x: target.x, y: target.y };
			} else if (target.scrollToTopIfMissing === true) {
				scrollPosition = { x: 0, y: 0 };
			}
			return Result.succeed(undefined);
		},

		attachRuntimeHooks: (hooks) => {
			return Effect.acquireRelease(
				Effect.sync(() => {
					activeRuntimeHooks = hooks;
					return hooks;
				}),
				(registered) => {
					return Effect.sync(() => {
						if (activeRuntimeHooks === registered) {
							activeRuntimeHooks = undefined;
						}
					});
				},
			).pipe(Effect.asVoid);
		},

		attachListeners: ({ handlers }) => {
			return Effect.acquireRelease(
				Effect.sync(() => {
					activeListeners = handlers;
					return handlers;
				}),
				(registered) => {
					return Effect.sync(() => {
						if (activeListeners === registered) {
							activeListeners = undefined;
						}
						leavingState = undefined;
					});
				},
			).pipe(Effect.asVoid);
		},

		attachTouchCancelGuard: (onCancelFn) => {
			touchCancelGuards.add(onCancelFn);
			return () => {
				touchCancelGuards.delete(onCancelFn);
			};
		},

		// Inspection & deterministic simulation API

		getHistorySnapshot: () => {
			return { entries: [...entries], index: historyIndex };
		},

		getHead: () => [...head],

		getDocumentAttrs: () => mergeDocumentAttrs(documentAttrs),

		getActiveStylesheets: () => [...activeStylesheets],

		getFailedStylesheets: () => [...failedStylesheets],

		getPendingStylesheets: () => [...pendingStylesheets.keys()],

		settleStylesheet: (bundle, outcome = "success") => {
			if (outcome === "failure") {
				failedStylesheets.push(bundle);
			}
			const bucket = pendingStylesheets.get(bundle);
			if (bucket === undefined) {
				return;
			}
			pendingStylesheets.delete(bundle);
			for (const [sheet, deferred] of bucket) {
				if (outcome === "failure") {
					failedHandles.add(sheet);
				}
				Deferred.doneUnsafe(deferred, Effect.void);
			}
		},

		getPreloadedModules: () => [...preloadedModules],

		getAssetPreloads: () => [...assetPreloads],

		getDocumentLoads: () => [...documentLoads],

		getScrollAndFocusCalls: () => [...scrollAndFocusCalls],

		getSavedScrolls: () => new Map(savedScrolls),

		setScrollPosition: (position) => {
			scrollPosition = { ...position };
		},

		checkRuntimeHooksRegistered: () => activeRuntimeHooks !== undefined,

		checkListenersAttached: () => activeListeners !== undefined,

		setCurrentEntry: ({ href, userState, entryKey }) => {
			const current = currentEntry();
			const absoluteHref = new URL(href, current.href).href;
			entries[historyIndex] = {
				...current,
				href: absoluteHref,
				userState,
				entryKey: entryKey ?? current.entryKey,
			};
		},

		pushExternalHistoryEntry: ({ href, userState, entryKey }) => {
			const current = currentEntry();
			const absoluteHref = new URL(href, current.href).href;
			const nextEntry: HostHistoryEntry = {
				href: absoluteHref,
				userState,
				entryKey: entryKey ?? createRandomId(),
				position: undefined,
				navigationIndex: nextNavigationIndex++,
			};
			entries = [...entries.slice(0, historyIndex + 1), nextEntry];
			historyIndex = entries.length - 1;
			activeListeners?.onTraversal();
		},

		traverse: (delta) => traverse(delta, "synchronous"),

		triggerFocusRevalidate: () => {
			activeListeners?.onFocusRevalidate();
		},

		triggerDevRevalidate: () => {
			if (activeRuntimeHooks?.devMode === true) {
				activeRuntimeHooks.onDevRevalidate();
			}
		},

		triggerDevCssLinks: (replacements) => {
			if (activeRuntimeHooks?.devMode === true) {
				const plan = activeRuntimeHooks.planDevCssUpdate(replacements);
				if (plan.kind === "ready") {
					plan.commitFn();
				} else {
					documentLoads.push({ kind: "reload" });
				}
			}
		},

		triggerPageHide: () => {
			activeListeners?.onPageHide();
		},

		triggerPageShowPersisted: (href) => {
			activeListeners?.onPageShowPersisted({
				currentHref:
					href === undefined
						? currentEntry().href
						: new URL(href, currentEntry().href).href,
			});
		},

		setPointerModality: (modality) => {
			activeListeners?.onPointerModalityChange(modality);
		},

		triggerTouchCancel: () => {
			for (const guard of Array.from(touchCancelGuards)) {
				guard();
			}
		},
	};
}
