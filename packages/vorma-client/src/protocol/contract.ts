/*
Canonical protocol, DOM, header, query-key, and browser-state names for
`@vorma/client`. Shared server/build names match
`crates/vorma-contract/src/contract.rs` and `crates/vorma-contract/src/lib.rs`.
*/

const HTTP_METHOD_POST = "POST";
const PROTOCOL_VERSION_HEADER = "x-vorma-protocol-version";
const API_VERSION_HEADER = "x-vorma-api-version";
const CONTRACT_VERSION_HEADER = "x-vorma-contract-version";
const RUNTIME_VERSION_HEADER = "x-vorma-runtime-version";
const CLIENT_BUILD_ID_HEADER = "x-vorma-client-build-id";
const CONTENT_TYPE_HEADER = "content-type";

/** Request and response vocabulary shared by the browser and the server. */
export const HTTP_PROTOCOL = {
	version: "5",
	requiresServerRead: "requiresServerRead",
	prohibitsReuse: "prohibitsReuse",
	absentApiVersion: "absent",
	unversioned: "unversioned",
	postMethod: HTTP_METHOD_POST,
	maxEndpointRedirects: 20,
	responseKind: { json: "json", stream: "event-stream" },
	cachePolicy: {
		publicReuse: "publicReuse",
		noStore: "noStore",
	},
	conditionalHeaders: ["if-none-match", "if-modified-since"],
	coherence: {
		fields: {
			page: "coherence",
			livePath: "livePath",
			token: "coherenceToken",
			unchanged: "unchanged",
		},
		maxTokenBytes: 4096,
		maxHeaderTokens: 32,
		maxHeaderBytes: 6144,
		live: {
			path: "/.vorma/coherence",
			method: HTTP_METHOD_POST,
			header: "live",
			maxTokens: 128,
			maxBytes: 262144,
			maxFrameBytes: 4096,
			invalidate: "invalidate",
			reset: "reset",
		},
	},
	fetch: {
		cache: {
			default: "default",
			revalidate: "no-cache",
			reload: "reload",
		},
		redirect: { error: "error", manual: "manual" },
		opaqueRedirect: "opaqueredirect",
	},
	bundledRuntime: "bundled",
	eventStream: {
		data: "data",
		projection: {
			cursorPattern: /^([1-9][0-9]{0,38})\.(0|[1-9][0-9]{0,18})$/u,
			kind: "kind",
			value: "projection",
			after: "after",
			snapshot: "snapshot",
			update: "update",
			current: "current",
			reset: "reset",
		},
		error: "declared-error",
		end: "end",
		defaultFrameSize: 1_048_576,
		minFrameSize: 23,
	},
	/** The query keys of Vorma's page transport, which applications cannot use as search parameters. */
	queryKeys: {
		viewPayload: "vorma-json",
		assetPreload: "vorma-assets",
	},
	unnamedBuildQueryValue: "_",
	headerFlagValue: "1",
	mediaTypes: {
		json: "application/json",
		jsonSuffix: "+json",
		html: "text/html",
		text: "text/plain",
	},
	redirectStatuses: [302, 303, 307, 308] as const,
	requestHeaders: {
		coherence: "x-vorma-coherence",
		accept: "accept",
		contentType: CONTENT_TYPE_HEADER,
		clientBuildId: CLIENT_BUILD_ID_HEADER,
		contractVersion: CONTRACT_VERSION_HEADER,
		runtimeVersion: RUNTIME_VERSION_HEADER,
		apiVersion: API_VERSION_HEADER,
		protocolVersion: PROTOCOL_VERSION_HEADER,
		clientAcceptsRedirect: "x-vorma-accepts-client-redirect",
	},
	responseHeaders: {
		cacheControl: "cache-control",
		etag: "etag",
		lastModified: "last-modified",
		vary: "vary",
		coherenceToken: "x-vorma-coherence-token",
		invalidated: "x-vorma-invalidated",
		contentType: CONTENT_TYPE_HEADER,
		clientBuildId: CLIENT_BUILD_ID_HEADER,
		contractVersion: CONTRACT_VERSION_HEADER,
		runtimeVersion: RUNTIME_VERSION_HEADER,
		apiVersion: API_VERSION_HEADER,
		protocolVersion: PROTOCOL_VERSION_HEADER,

		apiRedirectVersion: "x-vorma-api-redirect-version",
		apiVersionRejected: "x-vorma-api-version-rejected",
		buildSkew: "x-vorma-build-skew",
		clientRedirect: "x-vorma-redirect",
		clientRedirectStatus: "x-vorma-redirect-status",
		/** Marks an endpoint success without a body, because the endpoint declares no output. */
		noOutput: "x-vorma-no-output",
	},
} as const;

/** Default base URL for relative links outside an active host. */
export const DEFAULT_BASE_HREF = "http://localhost/";

export const URL_SCHEMES = {
	http: "http:",
	https: "https:",
	mailto: "mailto:",
	tel: "tel:",
} as const;

/** The server reserves one container for the enclosing query object. */
export const MAX_JSON_FIELD_DEPTH = 126;

/** Numeric type and array constraints in search declarations. */
export const SEARCH_PROTOCOL = {
	integer: "integer",
	integerString: "integer-string",
	float32: "float32",
	fixedArray: "fixed-array",
	integerWidths: [8, 16, 32, 64, 128],
	maxArrayLength: 0xffff_ffff,
} as const;

export const QUERY_CACHE_FAILURE_SOURCE = "query-cache";
export const ROUTE_CACHE_FAILURE_SOURCE = "route-cache";

/** Subsystem that reported an unhandled or observational client failure. */
export type FailureSource =
	| typeof QUERY_CACHE_FAILURE_SOURCE
	| typeof ROUTE_CACHE_FAILURE_SOURCE
	| "live-invalidation"
	| "theme"
	| "boot"
	| "nav"
	| "revalidation"
	| "client-loader"
	| "error-view"
	| "client-output-cleanup"
	| "pattern-matching"
	| "immediate-pack"
	| "render"
	| "link"
	| "listener";

/** Automatic reports identify the subsystem without disclosing the cause. */
export function reportedFailureMessage(source: FailureSource) {
	return `Vorma reported a failure (${source}).`;
}

export const THEME_FAILURE_MESSAGES = {
	install: "Theme installation failed.",
	storage: "Theme preference storage failed.",
} as const;

export function invalidImmediateViewMessage(pattern: string) {
	return `Invalid view for ${JSON.stringify(pattern)}.`;
}

/** A fixed deployment diagnostic safe to publish without any underlying failure data. */
export const BUILD_REFUSAL_MSG = "The server refused this build.";

/** The query keys of Vorma's page transport. */
export const TRANSPORT_QUERY_KEYS: ReadonlyArray<string> = Object.values(
	HTTP_PROTOCOL.queryKeys,
);

/** Browser events that end a pending scroll restoration because the user or other code took over. */
export const SCROLL_RESTORATION_STOP_EVENTS = {
	keydown: "keydown",
	pointerdown: "pointerdown",
	touchstart: "touchstart",
	wheel: "wheel",
} as const;

/** These events can change the scroll range without resizing the document's root elements. */
export const SCROLL_RESTORATION_LAYOUT_EVENTS = {
	resize: "resize",
	load: "load",
	loadedmetadata: "loadedmetadata",
	transitionend: "transitionend",
	animationend: "animationend",
} as const;

/** Font substitution can reflow text without a DOM mutation. */
export const FONT_LOADING_DONE_EVENT = "loadingdone";

/** The browser event that reports a change to the window's scroll position. */
export const SCROLL_EVENT = "scroll";

/** Pointer devices with distinct gesture handling for navigation and scrolling. */
export const POINTER_TYPES = {
	mouse: "mouse",
	pen: "pen",
	touch: "touch",
} as const;

/** WebKit documents a 350 ms double-tap window. Allow time for a later
 * click task but bound speculation even when the browser sends no click.
 * https://webkit.org/blog/5610/more-responsive-tapping-on-ios/ */
export const TOUCH_PREFETCH_GRACE_MILLIS = 500;

/** Browser events used to distinguish link navigation and prefetch gestures. */
export const LINK_INTERACTION_EVENTS = {
	click: "click",
	pointerDown: SCROLL_RESTORATION_STOP_EVENTS.pointerdown,
	pointerUp: "pointerup",
	keyDown: SCROLL_RESTORATION_STOP_EVENTS.keydown,
	dragStart: "dragstart",
	pointerEnter: "pointerenter",
	pointerLeave: "pointerleave",
	focus: "focus",
	blur: "blur",
	touchStart: SCROLL_RESTORATION_STOP_EVENTS.touchstart,
	touchEnd: "touchend",
	pointerCancel: "pointercancel",
	touchCancel: "touchcancel",
} as const;

/** Browser asset requests use automatic or low priority. */
export const ASSET_REQUEST_PRIORITY = { auto: "auto", low: "low" } as const;
export type AssetRequestPriority =
	(typeof ASSET_REQUEST_PRIORITY)[keyof typeof ASSET_REQUEST_PRIORITY];

const TARGET_ATTR = "target";
const STYLE = "style";

/** Reserved markup names shared by the server's document and browser reconciliation. */
export const DOCUMENT_PROTOCOL = {
	selfTarget: "_self",
	topFragment: "top",
	baseTargetSelector: `base[${TARGET_ATTR}]`,
	elements: {
		a: "a",
		link: "link",
		template: "template",
		div: "div",
		style: STYLE,
	},
	styleDestination: STYLE,
	programmaticFocusIndex: "-1",
	manualScrollRestoration: "manual",
	visibility: { visible: "visible" },
	assetCrossOrigin: "anonymous",
	linkRelations: {
		modulePreload: "modulepreload",
		stylesheet: "stylesheet",
		preload: "preload",
	},
	elementIds: {
		root: "vorma-root",
		data: "vorma-data-json",
		criticalCss: "vorma-critical-css",
	},
	attrs: {
		href: "href",
		download: "download",
		rel: "rel",
		style: STYLE,
		tabIndex: "tabindex",
		media: "media",
		content: "content",
		target: TARGET_ATTR,
		ariaCurrent: "aria-current",
		/** Vorma manages the individual class names of `html`, `head`, and `body`. */
		class: "class",
		cssBundle: "data-vorma-css-bundle",
		cssPersistent: "data-vorma-css-persistent",
		/** Marks a managed stylesheet that a preparation loaded and that does not apply until a commit applies it. */
		cssPreload: "data-vorma-css-preload",
		linkActiveExact: "data-vorma-active-exact",
		linkActiveAncestor: "data-vorma-active-ancestor",
		linkPendingExact: "data-vorma-pending-exact",
		linkPendingAncestor: "data-vorma-pending-ancestor",
	},
	ariaCurrentValues: {
		true: "true",
		false: "false",
		page: "page",
		step: "step",
		location: "location",
		date: "date",
		time: "time",
	},
	/** A media query that matches no medium, so that a loaded stylesheet does not apply before commit. */
	unappliedMedia: "not all",
	headMarkers: {
		/** The `name` of each `<meta>` element that begins a managed head region. */
		name: "vorma-head",
		/** The `content` of the marker that begins each managed head region. */
		regions: {
			items: "items",
			assets: "assets",
		},
	},
	/**
	 * The data of the comments that bound one raw HTML head item, each followed
	 * by the item's key: `<!--vorma-raw:KEY-->` before the item's nodes and
	 * `<!--/vorma-raw:KEY-->` after them.
	 */
	rawHtmlMarkers: {
		start: "vorma-raw:",
		end: "/vorma-raw:",
	},
} as const;

export const MODULE_PRELOAD_SELECTOR = `${DOCUMENT_PROTOCOL.elements.link}[${DOCUMENT_PROTOCOL.attrs.rel}="${DOCUMENT_PROTOCOL.linkRelations.modulePreload}"]`;
export const HEAD_MARKER_SELECTOR = `meta[name="${DOCUMENT_PROTOCOL.headMarkers.name}"]`;

/** Global `Symbol.for(...)` registry key for optional hooks registered by an active `NavigationHost`. */
export const HOST_HOOKS_SYMBOL_KEY = "@vorma/client/hostHooks";

/** Browser hosts expose the module loader on `globalThis` and register development hooks on `document` under the same symbol. */
export const HOST_HOOKS_SYMBOL = Symbol.for(HOST_HOOKS_SYMBOL_KEY);

/** The development module resolves imports and hands CSS to each browser host. */
export const DEV_CSS_HANDOFF_SYMBOL_KEY = "@vorma/client/devCssHandoff";
export const DEV_CSS_HANDOFF_SYMBOL = Symbol.for(DEV_CSS_HANDOFF_SYMBOL_KEY);

/** Global `Symbol.for(...)` registry keys shared between `vorma-build`'s lazy stylesheet loader and `@vorma/client`. */
export const STYLESHEET_LINK_SYMBOL_KEYS = {
	lazyStylesheet: "@vorma/client/lazyStylesheet",
	requestedStylesheet: "@vorma/client/requestedStylesheet",
	applyPreparedStylesheet: "@vorma/client/applyPreparedStylesheet",
} as const;

/** Global symbols attached to managed `<link>` elements to coordinate lazy imports and prepared stylesheets without enumerable string expandos. */
export const STYLESHEET_LINK_SYMBOLS = {
	lazyStylesheet: Symbol.for(STYLESHEET_LINK_SYMBOL_KEYS.lazyStylesheet),
	requestedStylesheet: Symbol.for(
		STYLESHEET_LINK_SYMBOL_KEYS.requestedStylesheet,
	),
	applyPreparedStylesheet: Symbol.for(
		STYLESHEET_LINK_SYMBOL_KEYS.applyPreparedStylesheet,
	),
} as const;

/** Persistent names owned by the browser client. */
export const BROWSER_STATE_PROTOCOL = {
	historyStateFields: {
		userState: "vorma-user-state",
		entryKey: "vorma-entry-key",
		/** The identifier of the epoch of the entry's position. */
		entryEpoch: "vorma-entry-epoch",
		/** The index of the entry's position, which increases with each entry that Vorma pushes in the same epoch. */
		entryIndex: "vorma-entry-index",
	},
	/** Session storage key holding saved scroll positions by history entry key. */
	scrollStorageKey: "vorma-scroll",
} as const;

/**
The markers of Vorma's route pattern language: a segment that starts with the
dynamic param prefix names a param, a segment that is the splat segment takes
every remaining path segment, and a trailing index segment in a view pattern
names its parent path. The server's `vorma-contract` crate defines the same
markers.
*/
export const PATTERN_PROTOCOL = {
	dynamicParamPrefix: ":",
	splatSegment: "*",
	indexSegment: "_index",
	/** Reserved wire identity for an application's dedicated in-layout not-found view. */
	notFoundPattern: "not-found",
} as const;

/** Asset URL and virtual module specifier prefixes shared by the build and client. */
export const ASSET_PROTOCOL = {
	defaultUrlPrefix: "/_vorma/",
	publicAssetSpecifierPrefix: "@public/",
} as const;

/** Public package entrypoints of `@vorma/client`. */
export const PACKAGE_SPECIFIERS = {
	root: "@vorma/client",
	browser: "@vorma/client/browser",
	react: "@vorma/client/react",
	effectUi: "@vorma/client/effect-ui",
	uiAdapter: "@vorma/client/ui-adapter",
	protocol: "@vorma/client/protocol",
} as const;

/** The module that supplies the generated client API. */
export const GENERATED_TYPES_PROTOCOL = {
	moduleSpecifier: PACKAGE_SPECIFIERS.root,
} as const;

/** The development runner dispatches these browser events to refresh application data and retire stale CSS caches. */
export const DEV_CONTROLS_PROTOCOL = {
	revalidateEvent: "vorma:revalidate",
	cssLinksEvent: "vorma:css-links",
} as const;

/** Effect service identifiers owned by `@vorma/client`. */
export const CLIENT_SERVICE_IDS = {
	vormaClient: "@vorma/client/VormaClient",
	clientCtx: "@vorma/client/internal/ClientCtx",
} as const;

/** Symbol descriptions owned by `@vorma/client`. */
export const CLIENT_SYMBOL_KEYS = {
	cancelPageCommit: "@vorma/client/CancelPageCommit",
	view: "@vorma/client/View",
	errorView: "@vorma/client/ErrorView",
} as const;

/** Module export contract for synthesized immediate transition pack bundles. */
export const IMMEDIATE_PACK_PROTOCOL = {
	viewsExportName: "views",
	routesExportName: "routes",
	pathGuards: "pathGuards",
	serverCheck: "serverCheck",
	styles: "styles",
	resolution: {
		local: "local",
		server: "server",
		strictSearch: "strictSearch",
	},
} as const;

/** Navigation transition mode wire and generated-type vocabulary. */
export const TRANSITION_MODE_PROTOCOL = {
	blocking: "blocking",
	immediate: "immediate",
} as const;

/**
 * Navigation transition mode declared for a route in Rust (`View::immediate`
 * opts into `"immediate"`; all other routes default to `"blocking"`).
 *
 * - `"blocking"`: waits for server loaders, `clientLoader`s, view modules, and
 *   managed stylesheets before committing, passing ready `serverOutput` and
 *   `clientOutput` values directly to views.
 * - `"immediate"`: can commit synchronously when the client can resolve the
 *   route locally and the view modules and stylesheets are ready. Views receive
 *   `LayerDataState` props that update as loaders finish.
 */
export type TransitionMode =
	(typeof TRANSITION_MODE_PROTOCOL)[keyof typeof TRANSITION_MODE_PROTOCOL];

/** HTTP redirect status code supported by Vorma's client redirect protocol. */
export type RedirectStatus = (typeof HTTP_PROTOCOL.redirectStatuses)[number];

/** Selects the light theme regardless of the system preference. */
export const THEME_PREFERENCE_LIGHT = "light";

/** Selects the dark theme regardless of the system preference. */
export const THEME_PREFERENCE_DARK = "dark";

/** Follows changes to the system color scheme. */
export const THEME_PREFERENCE_SYSTEM = "system";

/** The supported storage values in theme preference cycle order. */
export const THEME_PREFERENCES = /* @__PURE__ */ Object.freeze([
	THEME_PREFERENCE_LIGHT,
	THEME_PREFERENCE_DARK,
	THEME_PREFERENCE_SYSTEM,
] as const);

/** CSS media query for the system dark color scheme. */
export const THEME_DARK_MEDIA_QUERY = "(prefers-color-scheme: dark)";

export const DOM_EVENT_CHANGE = "change";

export const DOM_EVENT_POPSTATE = "popstate";
export const DOM_EVENT_PAGEHIDE = "pagehide";
export const DOM_EVENT_ERROR = "error";
export const DOM_EVENT_LOAD = SCROLL_RESTORATION_LAYOUT_EVENTS.load;
export const DOM_EVENT_PAGESHOW = "pageshow";

export const DOM_EVENT_STORAGE = "storage";

export const THEME_CONFIG_ATTR = "data-vorma-theme";
export const THEME_META_LIGHT_ATTR = "data-vorma-theme-light";
export const THEME_META_DARK_ATTR = "data-vorma-theme-dark";
export const THEME_SCRIPT_SELECTOR = `script[${THEME_CONFIG_ATTR}]`;
export const THEME_META_SELECTOR = `meta[name][${THEME_META_LIGHT_ATTR}][${THEME_META_DARK_ATTR}]`;

/** Compiled away for applications without opt-in live view updates. */
declare const VORMA_LIVE_VIEW_UPDATES: boolean;
export const LIVE_VIEWS =
	typeof VORMA_LIVE_VIEW_UPDATES !== "undefined" && VORMA_LIVE_VIEW_UPDATES;
export const REFRESH_COLLECTOR = "__vormaRefreshFamilies";
export const REFRESH_HOOK = "@vorma/client/refresh";
