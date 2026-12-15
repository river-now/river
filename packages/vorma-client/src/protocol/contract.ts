/*
Canonical protocol, DOM, header, query-key, and browser-state names for
`@vorma/client`. Shared server/build names match
`crates/vorma-contract/src/contract.rs` and `crates/vorma-contract/src/lib.rs`.
*/

const CLIENT_BUILD_ID_HEADER = "x-vorma-client-build-id";
const CONTENT_TYPE_HEADER = "content-type";

/** Request and response vocabulary shared by the browser and the server. */
export const HTTP_PROTOCOL = {
	/** The query keys of Vorma's page transport, which applications cannot use as search parameters. */
	queryKeys: {
		viewPayload: "vorma-json",
		assetPreload: "vorma-assets",
	},
	unnamedBuildQueryValue: "_",
	headerFlagValue: "1",
	mediaTypes: {
		json: "application/json",
		html: "text/html",
		text: "text/plain",
	},
	redirectStatuses: [302, 303, 307, 308] as const,
	requestHeaders: {
		accept: "accept",
		contentType: CONTENT_TYPE_HEADER,
		clientBuildId: CLIENT_BUILD_ID_HEADER,
		clientAcceptsRedirect: "x-vorma-accepts-client-redirect",
	},
	responseHeaders: {
		contentType: CONTENT_TYPE_HEADER,
		clientBuildId: CLIENT_BUILD_ID_HEADER,
		contractVersion: "x-vorma-contract-version",
		buildSkew: "x-vorma-build-skew",
		clientRedirect: "x-vorma-redirect",
		clientRedirectStatus: "x-vorma-redirect-status",
		/** Marks an endpoint success without a body, because the endpoint declares no output. */
		noOutput: "x-vorma-no-output",
	},
} as const;

/** The server reserves one container for the enclosing query object. */
export const MAX_JSON_FIELD_DEPTH = 126;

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

/** Reserved markup names shared by the server's document and browser reconciliation. */
export const DOCUMENT_PROTOCOL = {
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
		page: "page",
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

/** Global `Symbol.for(...)` registry key for optional hooks registered by an active `NavigationHost`. */
export const HOST_HOOKS_SYMBOL_KEY = "@vorma/client/hostHooks";

/** Global symbol under which an active `NavigationHost` registers lazy stylesheet and dev-mode hooks on `globalThis`. */
export const HOST_HOOKS_SYMBOL = Symbol.for(HOST_HOOKS_SYMBOL_KEY);

/** Global `Symbol.for(...)` registry keys shared between `vorma-build`'s lazy stylesheet loader and `@vorma/client`. */
export const STYLESHEET_LINK_SYMBOL_KEYS = {
	lazyStylesheet: "@vorma/client/lazyStylesheet",
	applyPreparedStylesheet: "@vorma/client/applyPreparedStylesheet",
} as const;

/** Global symbols attached to managed `<link>` elements to coordinate lazy imports and prepared stylesheets without enumerable string expandos. */
export const STYLESHEET_LINK_SYMBOLS = {
	lazyStylesheet: Symbol.for(STYLESHEET_LINK_SYMBOL_KEYS.lazyStylesheet),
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
	getEndpointsExportName: "getEndpoints",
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

export const DOM_EVENT_PAGESHOW = "pageshow";

export const DOM_EVENT_STORAGE = "storage";

export const THEME_CONFIG_ATTR = "data-vorma-theme";
export const THEME_META_LIGHT_ATTR = "data-vorma-theme-light";
export const THEME_META_DARK_ATTR = "data-vorma-theme-dark";
export const THEME_META_SELECTOR = `meta[name][${THEME_META_LIGHT_ATTR}][${THEME_META_DARK_ATTR}]`;
