//! Shared protocol constants, filename validation, and wire types for Vorma crates.

/// Format version of the declaration contract exported by `vorma` and read by `vorma-build`.
pub const CONTRACT_FORMAT_VERSION: u32 = 15;
/// Maximum declaration JSON size accepted by the build and inspection tools.
pub const MAX_DECLARATION_BYTES: usize = 64 * 1024 * 1024;
/// Preserve room for outer declarations within JSON's nesting limit.
pub(crate) const MAX_TYPE_DEPTH: usize = 28;
/// Bound recursive normalization by expression visits and the size of their names and literals.
pub(crate) const MAX_RECURSIVE_TYPE_WORK: usize = 8 * 1024 * 1024;

/// A typed event's application data.
pub const STREAM_EVENT_DATA: &str = "data";
/// A declared failure after the HTTP response has started.
pub const STREAM_EVENT_ERROR: &str = "declared-error";
/// Successful completion. EOF without this event is a transport failure.
pub const STREAM_EVENT_END: &str = "end";

/// Separates the public scope from its sequence in a projection cursor.
pub const PROJECTION_CURSOR_SEPARATOR: char = '.';

/// Public projection and the exact stream position reflected by it.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, primitives_rs::tsgen::TsGen)]
pub struct ProjectionSnapshot<Projection> {
	/// Only data authorized for this principal.
	pub projection: Projection,
	/// Pass this opaque cursor back only with the corresponding projection.
	pub cursor: String,
}

/// Server events for a resumable public projection. The SSE ID accompanies
/// each frame and identifies the result of applying that frame.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, primitives_rs::tsgen::TsGen)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ProjectionFrame<Projection, Update> {
	/// Replace the entire projection, including any previously visible fields.
	Snapshot {
		/// Complete authorized value.
		projection: Projection,
	},
	/// Apply a single contiguous update.
	Update {
		/// The only cursor to which the update applies.
		after: String,
		/// Authorized incremental output.
		update: Update,
	},
	/// The resumed projection is authorized and already current.
	Current,
	/// Discard the old value before reading its replacement.
	Reset,
}

/// Vorma withholds protected results. The client receives an HTTP status
/// or, after a projection starts, this failure classification. Report private
/// causes through server diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, primitives_rs::tsgen::TsGen)]
#[serde(rename_all = "camelCase")]
pub enum AccessFailure {
	/// The caller needs to authenticate.
	Unauthenticated,
	/// The caller lacks permission.
	Denied,
	/// Conceal whether the resource exists.
	NotFound,
	/// The server could not establish access.
	Unavailable,
}

/// A terminal failure clears the active projection. A lost transport may
/// reconnect, but the client must never retry a denial as a disconnect.
#[derive(serde::Serialize, primitives_rs::tsgen::TsGen)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ProjectionFailure<E> {
	/// Vorma could not establish continuing access.
	Access {
		/// The failed check's public classification.
		failure: AccessFailure,
	},
	/// The application's reader rejected this operation.
	Application {
		/// The reader's public error.
		error: E,
	},
}

/// Default encoded frame bound, including fields and delimiters.
pub const DEFAULT_STREAM_FRAME_SIZE: usize = 1 << 20;
/// Encoded byte length of the terminal success event, including delimiters.
pub const MIN_STREAM_FRAME_SIZE: usize = 23;

/// Format version of `metadata.json` written by `vorma-build` and read by `vorma`.
pub const BUILD_METADATA_FORMAT_VERSION: u32 = 5;

/// The generated module that exposes one application's typed API.
pub const CLIENT_MODULE_FILE_NAME: &str = "vorma.gen.app.ts";

/// Application-specific URL exports for static public assets.
pub const ASSET_MODULE_FILE_NAME: &str = "vorma.gen.assets.ts";

/// Type-only checks for the application entry and all declared view exports.
pub const CHECK_MODULE_FILE_NAME: &str = "vorma.gen.check.ts";

/// Standalone client for an API-only application.
pub const API_MODULE_FILE_NAME: &str = "vorma.gen.api.ts";

/// Generated files excluded from source tooling and example publication.
pub const GENERATED_MODULE_FILE_NAMES: &[&str] = &[
	CLIENT_MODULE_FILE_NAME,
	ASSET_MODULE_FILE_NAME,
	CHECK_MODULE_FILE_NAME,
	API_MODULE_FILE_NAME,
];

/// Cargo supplies the package root to procedural macros and their expansions.
pub const CARGO_MANIFEST_DIR_ENV: &str = "CARGO_MANIFEST_DIR";

/// Direct service testing exchange between the CLI and a dedicated test binary.
pub const TEST_SERVICE_ARG: &str = "--vorma-test-service";
/// Exact format expected at both ends of a test-service exchange.
pub const TEST_SERVICE_FORMAT_VERSION: u32 = 1;
/// Maximum size of a test batch encoded as JSON, including whitespace.
pub const MAX_TEST_BATCH_BYTES: usize = 64 * 1024 * 1024;
/// Maximum size of a test report encoded as JSON, including whitespace.
pub const MAX_TEST_REPORT_BYTES: usize = 64 * 1024 * 1024;
/// Test-service request file in a private temporary directory.
pub const TEST_BATCH_FILE: &str = "batch.json";
/// Test-service report file in a private temporary directory.
pub const TEST_REPORT_FILE: &str = "report.json";

/// CLI subcommand that generates the application's TypeScript modules.
pub const CLI_TSGEN_SUBCOMMAND: &str = "tsgen";

/// CLI subcommand that runs a production build and promotes it into `<dist_dir>/prod`.
pub const CLI_BUILD_SUBCOMMAND: &str = "build";

/// CLI subcommand that runs the development build and server supervisor.
pub const CLI_DEV_SUBCOMMAND: &str = "dev";

/// Default build output directory when `dist_dir` is omitted from `vorma.toml`.
pub const DEFAULT_DIST_DIR: &str = "dist";

/// Line prefix written to stdout when `vorma dev` is ready to accept connections.
pub const DEV_READY_STDOUT_PREFIX: &str = "Vorma development: ";

/// Environment variable that `vorma dev` sets to the configured build output directory.
/// Its presence identifies a process started by `vorma dev`.
pub const DEV_DIST_DIR_ENV_VAR: &str = "__VORMA_DEV_DIST_DIR";

/// Environment variable that `vorma dev` sets to the selected TCP port.
pub const DEV_SERVER_PORT_ENV_VAR: &str = "PORT";

/// Default CLI flag that requests a server binary to export its declaration contract JSON.
pub const EXPORT_CONTRACT_ARG: &str = "--export-contract";

/// CLI request to verify the staged build against the running server declarations.
pub const VERIFY_BUILD_ARG: &str = "--verify-build";

/// Preferred development port when none was configured.
pub const DEFAULT_DEV_PORT: u16 = 8080;

/// Prefix of a dynamic segment in Vorma's route patterns, such as `/users/:user_id`.
pub const DYNAMIC_PARAM_PREFIX: char = ':';

/// Complete splat segment in Vorma's route patterns, such as `/files/*`.
pub const SPLAT_SEGMENT: char = '*';

/// Complete final segment that identifies a view pattern's index, such as `/_index`.
pub const INDEX_SEGMENT: &str = "_index";

/// Reserved wire identity for an application's dedicated in-layout not-found view.
///
/// Every normal Vorma route pattern starts with `/`, so this identifier is
/// disjoint from every route pattern and never enters `ViewPattern` or route
/// matching.
pub const NOT_FOUND_VIEW_PATTERN: &str = "not-found";

/// Build subdirectory under `dist_dir` that `vorma build` writes.
pub const PROD_BUILD_DIR_NAME: &str = "prod";

/// Build subdirectory under `dist_dir` that `vorma dev` writes.
pub const DEV_BUILD_DIR_NAME: &str = "dev";

/// Metadata filename written inside a build directory.
pub const BUILD_METADATA_FILE_NAME: &str = "metadata.json";

/// Public asset subdirectory inside a build directory.
pub const BUILD_PUBLIC_DIR_NAME: &str = "public";

/// Default URL path prefix under which immutable hashed build outputs are served.
pub const DEFAULT_ASSET_URL_PREFIX: &str = "/_vorma/";

/// Development readiness probe path answered by `vorma` with HTTP 200 and its build ID.
pub const DEV_READINESS_PATH: &str = "/.vorma/healthz";

/// Development readiness response header identifying the event server.
pub const DEV_EVENTS_ORIGIN_HEADER: &str = "x-vorma-dev-events-origin";

/// Development critical CSS stylesheet path served by `vorma` for live CSS reloads.
pub const DEV_CRITICAL_CSS_PATH: &str = "/.vorma/critical.css";

/// Development browser control ES module path served by `vorma`.
pub const DEV_CLIENT_SCRIPT_PATH: &str = "/.vorma/dev-client.js";

/// Development rebuild overlay stylesheet path served by `vorma`.
pub const DEV_OVERLAY_CSS_PATH: &str = "/.vorma/dev-overlay.css";

/// Loopback SSE path served by `vorma dev` for browser live updates.
pub const DEV_EVENTS_PATH: &str = "/.vorma/events";

/// A new SSE connection receives the latest development state under this event name.
pub const DEV_SNAPSHOT_EVENT: &str = "snapshot";

pub(crate) const DEV_OVERLAY_ALERT_ROLE: &str = "alert";
pub(crate) const DEV_OVERLAY_STATUS_ROLE: &str = "status";

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DevBrowserBindings {
	overlay_element: &'static str,
	alert_role: &'static str,
	status_role: &'static str,
	link_element: &'static str,
	stylesheet_rel: &'static str,
	rel_attr: &'static str,
	href_attr: &'static str,
	media_attr: &'static str,
	stylesheet_error: &'static str,
	rebuilding_label: &'static str,
	build_error_label: &'static str,
	readiness_method: &'static str,
	readiness_cache: &'static str,
	readiness_redirect: &'static str,
}

pub(crate) const DEV_BROWSER_BINDINGS: DevBrowserBindings = DevBrowserBindings {
	overlay_element: "div",
	alert_role: DEV_OVERLAY_ALERT_ROLE,
	status_role: DEV_OVERLAY_STATUS_ROLE,
	link_element: LINK_ELEMENT,
	stylesheet_rel: STYLESHEET_REL,
	rel_attr: REL_ATTR,
	href_attr: HREF_ATTR,
	media_attr: "media",
	stylesheet_error: "Stylesheet update failed.",
	rebuilding_label: "Rebuilding…",
	build_error_label: "[vorma dev] Build error",
	readiness_method: HEAD_REQUEST_METHOD,
	readiness_cache: NO_STORE_CACHE_CONTROL,
	readiness_redirect: "error",
};

/// SSE event `kind` sent while `vorma dev` is rebuilding.
pub const DEV_EVENT_REBUILDING: &str = "rebuilding";

/// SSE event `kind` requesting a full browser reload.
pub const DEV_EVENT_RELOAD: &str = "reload";

/// SSE event `kind` requesting in-place client loader revalidation.
pub const DEV_EVENT_REVALIDATE: &str = "revalidate";

/// SSE event `kind` requesting an in-place critical CSS swap.
pub const DEV_EVENT_CSS: &str = "css";

/// SSE event `kind` requesting in-place stylesheet `<link>` swaps.
pub const DEV_EVENT_CSS_LINKS: &str = "css-links";

/// SSE event `kind` reporting a development build or server error.
pub const DEV_EVENT_ERROR: &str = "error";

/// SSE event `kind` reporting that the development server is ready.
pub const DEV_EVENT_READY: &str = "ready";

/// Query parameter key through which the browser requests a navigation payload and names its build.
pub const VIEW_PAYLOAD_QUERY_KEY: &str = "vorma-json";

/// Query parameter key through which the browser requests the assets that a
/// page discloses for preloading and names its build.
pub const ASSET_PRELOAD_QUERY_KEY: &str = "vorma-assets";

/// The query parameter keys of Vorma's page transport. Vorma reserves them
/// from application search parameters and removes them from the URI that
/// handlers see.
pub const TRANSPORT_QUERY_KEYS: [&str; 2] = [VIEW_PAYLOAD_QUERY_KEY, ASSET_PRELOAD_QUERY_KEY];

/// Number of nested containers accepted by Serde JSON.
pub const MAX_JSON_DEPTH: usize = 127;
/// The enclosing query object uses one level.
pub const MAX_JSON_FIELD_DEPTH: usize = MAX_JSON_DEPTH - 1;

/// Value of a [`TRANSPORT_QUERY_KEYS`] key that requests the page's answer
/// without naming a build.
pub const UNNAMED_BUILD_QUERY_VALUE: &str = "_";

/// HTTP header carrying the client or server build identifier.
pub const CLIENT_BUILD_ID_HEADER_NAME: &str = "x-vorma-client-build-id";

/// Version of Vorma's request, response, and redirect encodings.
pub const PROTOCOL_VERSION: &str = "5";

/// Version of a GET endpoint selected by a typed endpoint redirect.
pub const API_REDIRECT_VERSION_HEADER_NAME: &str = "x-vorma-api-redirect-version";
/// No application endpoint owns the requested method and path.
pub const ABSENT_API_VERSION: &str = "absent";
pub(crate) const PAGE_DOMAIN: &str = "vorma.page.v1";
pub(crate) const ENDPOINT_DOMAIN: &str = "vorma.endpoint.v1";
pub(crate) const REPLY_DOMAIN: &str = "vorma.reply.v1";
pub(crate) const SUBSCRIPTION_DOMAIN: &str = "vorma.subscription.v1";
pub(crate) const SUBSCRIPTION_METHOD: &str = "POST";

/// Prior mounted tokens, or the marker identifying a live subscription.
pub const COHERENCE_HEADER: &str = "x-vorma-coherence";
/// A successful tracked query's opaque read proof.
pub const COHERENCE_TOKEN_HEADER: &str = "x-vorma-coherence-token";
/// Indices of stale entries in the submitted mutation watch set.
pub const INVALIDATED_HEADER: &str = "x-vorma-invalidated";
/// Request marker for a live subscription.
pub const COHERENCE_LIVE: &str = "live";
/// Default POST endpoint for a client's live subscription.
pub const COHERENCE_PATH: &str = "/.vorma/coherence";
/// The subscription's matching indices became stale.
pub const COHERENCE_INVALIDATE_EVENT: &str = "invalidate";
/// All active state must be revalidated.
pub const COHERENCE_RESET_EVENT: &str = "reset";
/// Maximum encoded bytes per token (unpadded Base64url).
pub const MAX_COHERENCE_TOKEN_BYTES: usize = 4096;
/// Maximum bytes of mounted token JSON in one request header.
pub const MAX_COHERENCE_HEADER_BYTES: usize = 6144;
/// Maximum mounted tokens in a navigation or mutation request.
pub const MAX_COHERENCE_HEADER_TOKENS: usize = 32;
/// Maximum JSON bytes in a live subscription request.
pub const MAX_COHERENCE_LIVE_BYTES: usize = 262144;
/// Maximum number of tokens in a live subscription.
pub const MAX_COHERENCE_LIVE_TOKENS: usize = 128;
/// Key derivation domain for browser read proofs.
pub const COHERENCE_PROOF_PURPOSE: &str = "vorma.read-proof.v1";
/// Version of the private, sealed payload.
pub const COHERENCE_PROOF_VERSION: u8 = 3;

/// Separates validators for application revisions from body-derived ETags.
pub const ENDPOINT_ETAG_CONTEXT: &str = "vorma.endpoint-etag.v3";

/// Private payload of a purpose-bound, encrypted read proof.
#[doc(hidden)]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoherenceProof {
	/// Schema version of the sealed payload.
	pub version: u8,
	/// Identifies the service instance that holds the local read set.
	pub instance: String,
	/// Loader inputs or query classification covered by the proof.
	pub target: CoherenceTarget,
	/// Inputs for a fresh access check and the scope of the original result.
	pub access: CoherenceAccess,
	/// Issue time in Unix microseconds on the service clock.
	pub issued_micros: u64,
	/// Exclusive deadline in Unix microseconds on the service clock.
	pub expires_micros: u64,
	/// Independent exclusive deadline in microseconds on the source clock.
	pub source_expiry_micros: Option<i64>,
	/// Encoded dependencies of the loader and its middleware.
	pub keys: Vec<String>,
	/// Encoded snapshot evidence for validation outside the local cache.
	pub checkpoint: Option<String>,
}

/// Sealed evidence for checking a result against a current grant.
#[doc(hidden)]
#[derive(Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub enum CoherenceAccess {
	/// The declaration permits any caller.
	Public,
	/// The application must authorize the same resource and visibility.
	Protected {
		/// Encoded application resource. An empty value denotes a request policy.
		resource: String,
		/// Ordered visibility scopes of the policy and its prerequisites.
		visibility: Vec<String>,
	},
}

/// The operation covered by a read proof.
#[doc(hidden)]
#[derive(Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub enum CoherenceTarget {
	/// The server can confirm reuse only for identical loader inputs.
	View {
		/// Declared route pattern.
		pattern: String,
		/// Decoded route parameter names and values.
		params: Vec<(String, String)>,
		/// Decoded path segments matched by the splat.
		splat: Vec<String>,
		/// Serialized server search input, when declared.
		search: Option<String>,
	},
	/// The client can watch a query result. The server always runs the query.
	Query {
		/// Selected endpoint contract, bound to the proof without changing the shared proof scope.
		version: String,
		/// Digest of the selected request URI and query body.
		representation: String,
	},
}

/// Header carrying the Vorma wire protocol version.
pub const PROTOCOL_VERSION_HEADER_NAME: &str = "x-vorma-protocol-version";

/// Header carrying the API endpoint contract version on typed API calls.
/// A single Accept field selects JSON or an event stream. Only JSON also
/// permits omission or the browser's default media range.
pub const API_VERSION_HEADER_NAME: &str = "x-vorma-api-version";

/// Header marking a request rejected before middleware or endpoint execution.
pub const API_VERSION_REJECTED_HEADER_NAME: &str = "x-vorma-api-version-rejected";

/// Running browser module graph or bundled host identity.
pub const RUNTIME_VERSION_HEADER_NAME: &str = "x-vorma-runtime-version";
/// A host with all views and error modules built into its own application.
pub const BUNDLED_RUNTIME: &str = "bundled";

/// HTTP header carrying the page data contract version.
pub const CONTRACT_VERSION_HEADER_NAME: &str = "x-vorma-contract-version";

/// HTTP response header marking a build-skew response.
pub const BUILD_SKEW_HEADER_NAME: &str = "x-vorma-build-skew";

/// HTTP response header carrying a client-handled redirect destination.
pub const CLIENT_REDIRECT_HEADER_NAME: &str = "x-vorma-redirect";

/// HTTP response header carrying the HTTP status code of a client-handled redirect.
pub const CLIENT_REDIRECT_STATUS_HEADER_NAME: &str = "x-vorma-redirect-status";

/// HTTP response header marking an endpoint success that declares no output body.
pub const NO_OUTPUT_HEADER_NAME: &str = "x-vorma-no-output";

/// HTTP request header indicating that the browser client accepts Vorma redirect responses.
pub const ACCEPTS_CLIENT_REDIRECT_HEADER_NAME: &str = "x-vorma-accepts-client-redirect";

/// Flag value used by boolean Vorma protocol HTTP headers (such as build skew, no-output, and client redirect acceptance).
pub const HEADER_FLAG_VALUE: &str = "1";

/// HTTP policy for reusable dynamic responses without an explicit freshness policy.
pub const VIEW_CACHE_CONTROL: &str = "private, max-age=0, must-revalidate, no-cache";

/// `Cache-Control` header value for content-hashed static assets in both
/// development and production.
pub const IMMUTABLE_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

/// `Cache-Control` header value disabling caching for non-cacheable framework responses.
pub const NO_STORE_CACHE_CONTROL: &str = "no-store";

/// Default Accept field synthesized by Fetch when the caller omits it.
pub const ANY_MEDIA_RANGE: &str = "*/*";

/// Bare JSON media type for script elements and client requests.
pub const JSON_MEDIA_TYPE: &str = "application/json";

/// `Content-Type` header value for UTF-8 JSON framework responses.
pub const JSON_CONTENT_TYPE: &str = "application/json; charset=utf-8";

/// `Content-Type` header value for UTF-8 HTML documents.
pub const HTML_CONTENT_TYPE: &str = "text/html; charset=utf-8";

/// `Content-Type` header value for UTF-8 plain-text framework responses.
pub const TEXT_CONTENT_TYPE: &str = "text/plain; charset=utf-8";

/// `Content-Type` header value for UTF-8 CSS stylesheets.
pub const CSS_CONTENT_TYPE: &str = "text/css; charset=utf-8";

/// `Content-Type` header value for UTF-8 JavaScript modules.
pub const JAVASCRIPT_CONTENT_TYPE: &str = "text/javascript; charset=utf-8";

/// `Content-Type` header value for files without a registered media type.
pub const UNKNOWN_CONTENT_TYPE: &str = "application/octet-stream";

/// `Accept-Ranges` header value advertised on static public asset responses.
pub const ACCEPT_RANGES_BYTES: &str = "bytes";

/// `X-Content-Type-Options` header value emitted by default on Vorma responses.
pub const X_CONTENT_TYPE_OPTIONS_NOSNIFF: &str = "nosniff";

/// JSON response body returned on build-skew navigation and endpoint responses.
pub const BUILD_SKEW_BODY: &str = r#"{"ok":true}"#;

/// Plain-text response body returned by the development readiness probe.
pub const DEV_READINESS_BODY: &str = "ok";

/// Tracing span and report handler name for task middleware execution.
pub const SPAN_TASK_MIDDLEWARE: &str = "vorma.task_middleware";

/// Tracing span and report handler name for server view loader execution.
pub const SPAN_SERVER_VIEW_LOADER: &str = "vorma.server_view_loader";

/// Tracing span and report handler name for API endpoint execution.
pub const SPAN_API_ENDPOINT: &str = "vorma.api_endpoint";

/// Tracing span field name carrying the matched route pattern.
pub const SPAN_PATTERN_FIELD: &str = "vorma.pattern";

/// Element `id` of the application mount container in the initial HTML document.
pub const ROOT_ELEMENT_ID: &str = "vorma-root";

/// Element `id` of the JSON bootstrap script element in the initial HTML document.
pub const DATA_ELEMENT_ID: &str = "vorma-data-json";

/// The attribute that lists class names on HTML elements.
pub const HTML_CLASS_ATTR: &str = "class";

/// Link element shared by server markup and browser asset loaders.
pub const LINK_ELEMENT: &str = "link";
/// Link relationship attribute.
pub const REL_ATTR: &str = "rel";
/// Resource URL attribute of a link.
pub const HREF_ATTR: &str = "href";
/// Link relationship for a stylesheet.
pub const STYLESHEET_REL: &str = "stylesheet";
/// Link relationship for preloading an ES module.
pub const MODULE_PRELOAD_REL: &str = "modulepreload";

/// The document startup script carries the theme storage key and initial preference.
pub const THEME_CONFIG_ATTR: &str = "data-vorma-theme";
/// Light theme content for a named meta element.
pub const THEME_META_LIGHT_ATTR: &str = "data-vorma-theme-light";
/// Dark theme content for a named meta element.
pub const THEME_META_DARK_ATTR: &str = "data-vorma-theme-dark";
/// The default local storage key for Vorma's theme preference.
pub const THEME_STORAGE_KEY: &str = "vorma.theme";
/// The light preference and root class.
pub const THEME_PREFERENCE_LIGHT: &str = "light";
/// The dark preference and root class.
pub const THEME_PREFERENCE_DARK: &str = "dark";
/// The system preference and root class.
pub const THEME_PREFERENCE_SYSTEM: &str = "system";
/// Browser query for the system color scheme.
pub const THEME_DARK_MEDIA_QUERY: &str = "(prefers-color-scheme: dark)";

/// Element `id` of the inline critical CSS `<style>` element.
pub const CRITICAL_CSS_ELEMENT_ID: &str = "vorma-critical-css";

/// Element `id` of the development rebuild status overlay element.
pub const DEV_OVERLAY_ELEMENT_ID: &str = "vorma-rebuilding-overlay";

/// Element `id` of the JSON development configuration `<script>` element.
pub const DEV_CONFIG_ELEMENT_ID: &str = "vorma-dev-config";

/// Content-Security-Policy source token denying all sources for a directive.
pub const CSP_SOURCE_NONE: &str = "'none'";

/// Content-Security-Policy source token permitting same-origin sources for a directive.
pub const CSP_SOURCE_SELF: &str = "'self'";

/// Content-Security-Policy `default-src` directive name.
pub const CSP_DIRECTIVE_DEFAULT_SRC: &str = "default-src";

/// Content-Security-Policy `script-src` directive name.
pub const CSP_DIRECTIVE_SCRIPT_SRC: &str = "script-src";

/// Content-Security-Policy `style-src` directive name.
pub const CSP_DIRECTIVE_STYLE_SRC: &str = "style-src";

/// Content-Security-Policy `connect-src` directive name.
pub const CSP_DIRECTIVE_CONNECT_SRC: &str = "connect-src";

/// Content-Security-Policy `img-src` directive name.
pub const CSP_DIRECTIVE_IMG_SRC: &str = "img-src";

/// Content-Security-Policy `font-src` directive name.
pub const CSP_DIRECTIVE_FONT_SRC: &str = "font-src";

/// Content-Security-Policy `worker-src` directive name.
pub const CSP_DIRECTIVE_WORKER_SRC: &str = "worker-src";

/// Content-Security-Policy `base-uri` directive name.
pub const CSP_DIRECTIVE_BASE_URI: &str = "base-uri";

/// Content-Security-Policy `frame-ancestors` directive name.
pub const CSP_DIRECTIVE_FRAME_ANCESTORS: &str = "frame-ancestors";

/// Content-Security-Policy `form-action` directive name.
pub const CSP_DIRECTIVE_FORM_ACTION: &str = "form-action";

/// HTML attribute marking an active Vorma-managed stylesheet link element.
pub const CSS_BUNDLE_ATTR: &str = "data-vorma-css-bundle";
/// Entry styles and dynamic imports stay active across navigations.
pub const CSS_PERSISTENT_ATTR: &str = "data-vorma-css-persistent";

/// HTML attribute marking a preloaded Vorma stylesheet link element before commit.
pub const CSS_PRELOAD_ATTR: &str = "data-vorma-css-preload";

/// Media query used to load CSS without applying it before a commit.
pub const CSS_UNAPPLIED_MEDIA: &str = "not all";

/// Document hook for resolving dynamic imports and handing development CSS to each host.
pub const DEV_CSS_HANDOFF_SYMBOL_KEY: &str = "@vorma/client/devCssHandoff";

/// `name` attribute of `<meta>` elements that mark managed head regions.
pub const HEAD_MARKER_NAME: &str = "vorma-head";

/// `content` value of the head marker for the managed head items region.
pub const HEAD_REGION_ITEMS: &str = "items";

/// `content` value of the head marker for the assets region.
pub const HEAD_REGION_ASSETS: &str = "assets";

/// Opening HTML comment prefix that precedes a raw HTML head item key.
pub const RAW_HTML_MARKER_START: &str = "vorma-raw:";

/// Closing HTML comment prefix that precedes a raw HTML head item key.
pub const RAW_HTML_MARKER_END: &str = "/vorma-raw:";

/// Registry key for Vorma host hooks on `globalThis` and, during development, on `document`
/// (`loadStyledModule`, `onDevRevalidate`, `onDevCssLinks`, and `onDevCssImport`).
pub const HOST_HOOKS_SYMBOL_KEY: &str = "@vorma/client/hostHooks";

/// Global `Symbol.for(...)` key for a lazy stylesheet's readiness promise and replacement callback.
pub const LAZY_STYLESHEET_SYMBOL_KEY: &str = "@vorma/client/lazyStylesheet";

/// Latest requested URL on a still-applied stylesheet, independent of its current loader.
pub const REQUESTED_STYLESHEET_SYMBOL_KEY: &str = "@vorma/client/requestedStylesheet";

/// Global `Symbol.for(...)` registry key on a `<link>` element holding the callback that applies a prepared stylesheet.
pub const APPLY_PREPARED_STYLESHEET_SYMBOL_KEY: &str = "@vorma/client/applyPreparedStylesheet";

/// Browser `window` event name dispatched by `vorma dev` to trigger client revalidation.
pub const DEV_REVALIDATE_EVENT: &str = "vorma:revalidate";

/// Browser `window` event name dispatched by `vorma dev` after swapping plain stylesheet `<link>`
/// elements so that the client retires cached route outputs referencing pre-edit CSS URLs.
pub const DEV_CSS_LINKS_EVENT: &str = "vorma:css-links";

/// Module specifier imported by generated `vorma.gen.app.ts` files.
pub const GENERATED_TYPES_MODULE_SPECIFIER: &str = "@vorma/client";

/// Module specifier for the first-party React UI adapter.
pub const REACT_UI_ADAPTER_MODULE_SPECIFIER: &str = "@vorma/client/react";

/// Module specifier for the first-party Effect UI adapter.
pub const EFFECT_UI_ADAPTER_MODULE_SPECIFIER: &str = "@vorma/client/effect-ui";

/// Build-time import and CSS `url(...)` specifier prefix for static public assets.
pub const PUBLIC_ASSET_SPECIFIER_PREFIX: &str = "@public/";

/// Named export exposed by every synthesized immediate transition pack module.
pub const PACK_VIEWS_EXPORT_NAME: &str = "views";
/// Named export for the local matcher data in a pack module.
pub const PACK_ROUTES_EXPORT_NAME: &str = "routes";
/// Method of API endpoints that compete with view requests.
pub const VIEW_REQUEST_METHOD: &str = "GET";
/// HEAD dispatches through the GET handler and cannot be selected independently.
pub const HEAD_REQUEST_METHOD: &str = "HEAD";
/// Methods that can identify independent endpoint handlers. HEAD follows GET.
pub const API_ENDPOINT_METHODS: &[&str] = &[
	VIEW_REQUEST_METHOD,
	SUBSCRIPTION_METHOD,
	"PUT",
	"PATCH",
	"DELETE",
	"OPTIONS",
];

/// Wire and generated-type value for blocking navigation transitions.
pub const TRANSITION_MODE_BLOCKING: &str = "blocking";

/// Wire and generated-type value for immediate navigation transitions.
pub const TRANSITION_MODE_IMMEDIATE: &str = "immediate";

/// Whether the browser serializes this HTTPS or loopback HTTP origin unchanged.
pub fn is_canonical_browser_origin(origin: &str) -> bool {
	use primitives_rs::http::cross_origin_protection::{OriginSchemePolicy, TrustedOrigin};
	TrustedOrigin::parse(origin).is_ok_and(|parsed| {
		OriginSchemePolicy::HttpsOrLoopbackHttp.allows(&parsed) && parsed.to_string() == origin
	})
}

/// Parsed browser asset base and corresponding public file server mount.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AssetBase<'a> {
	/// HTTP origin for CDN deployment, absent for document-relative origins.
	pub origin: Option<&'a str>,
	/// Absolute URL path, including its trailing slash.
	pub path: &'a str,
}

impl<'a> AssetBase<'a> {
	/// Accept an absolute path or the canonical HTTPS (loopback HTTP) URL
	/// spelling. Never let URL resolution change the origin, remove a segment,
	/// or reinterpret a credential, query, or fragment as part of the prefix.
	pub fn parse(base: &'a str) -> Option<Self> {
		let (origin, path) = if base.starts_with('/') {
			(None, base)
		} else {
			let (_, authority_and_path) = base.split_once("://")?;
			let (_, suffix) = authority_and_path.split_once('/')?;
			let (origin, path) = base.split_at(base.len() - suffix.len() - 1);
			if !is_canonical_browser_origin(origin) {
				return None;
			}
			(Some(origin), path)
		};
		if !path.ends_with('/') || path.contains("//") {
			return None;
		}
		for segment in path.split('/').filter(|part| !part.is_empty()) {
			if !segment
				.bytes()
				.all(|byte| byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@%".contains(&byte))
			{
				return None;
			}
			let decoded = crate::decode_path_segment(segment).ok()?;
			if decoded.contains(['/', '\\']) || decoded.chars().any(char::is_control) {
				return None;
			}
		}
		Some(Self { origin, path })
	}
}

/// macOS directory metadata is never a public asset.
pub fn is_ignored_public_asset_name(name: &str) -> bool {
	name.eq_ignore_ascii_case(".ds_store")
}

/// Environment files are forbidden anywhere in a public asset path.
pub fn is_forbidden_public_asset_name(name: &str) -> bool {
	let lower = name.to_ascii_lowercase();
	lower == ".env" || lower.starts_with(".env.")
}

/// Whether a public file's path component can appear in the inventory.
pub fn is_public_asset_component(name: &str) -> bool {
	!is_ignored_public_asset_name(name) && !is_forbidden_public_asset_name(name)
}

/// Digest stored in both compiler-checked declarations and browser inventories.
pub fn public_asset_digest(bytes: &[u8]) -> String {
	blake3::hash(bytes).to_hex().to_string()
}

/// Fetch cross-origin public assets without credentials.
pub const ASSET_CROSS_ORIGIN_MODE: &str = "anonymous";
/// HTML request mode attribute for public stylesheets.
pub const CROSS_ORIGIN_ATTR: &str = "crossorigin";
/// Cross-origin reads without credentials are safe only for public assets.
pub const PUBLIC_ASSET_ALLOW_ORIGIN: &str = "*";

/// Returns whether `file_name` is a valid slash-separated relative published asset path.
pub fn is_valid_published_file_name(file_name: &str) -> bool {
	!file_name.is_empty()
		&& file_name.split('/').all(|segment| {
			!segment.is_empty()
				&& segment != "."
				&& segment != ".."
				&& !segment.contains(['\\', ':', '\0'])
		})
}

/// Returns whether `id` is a valid non-empty immediate-pack identifier suitable for
/// published chunk filenames.
pub fn is_valid_immediate_pack_id(id: &str) -> bool {
	!id.is_empty()
		&& id
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub(crate) mod wire_types {
	use std::collections::{BTreeMap, BTreeSet};

	use serde::{Deserialize, Serialize};

	use crate::search::SearchShape;

	/// Navigation transition mode declared for a view route.
	///
	/// Both modes wait for managed stylesheets to load or fail before
	/// switching views. A stylesheet failure does not cancel navigation.
	#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "lowercase")]
	pub enum TransitionMode {
		/// Vorma waits for server loaders, client loaders, and view modules
		/// before committing the next route.
		///
		/// In TypeScript, blocking views receive ready `serverOutput` and
		/// `clientOutput` values directly. To skip the server round trip on a
		/// cached revisit, every view in the matched route chain must declare
		/// `staleTimeMillis` (Vorma uses the minimum window across the chain).
		#[default]
		Blocking,
		/// When the client can resolve and render the destination locally,
		/// Vorma can commit the route while server or client loaders are
		/// still running. The view receives updates as results arrive.
		///
		/// In TypeScript, immediate views receive `LayerDataState<T, E>`
		/// (`pending`, `ready` with `revalidating`, or `error` with `retryFn`)
		/// for each of `serverOutput` and `clientOutput` that has a corresponding
		/// server or client loader. A client-only
		/// immediate route can work offline when a resident pack resolves the
		/// destination locally. The server resolves declared exceptions,
		/// delegated members, and strict routes with unknown query keys.
		///
		/// During background reconciliation, a server redirect replaces the
		/// optimistic history entry. A terminal page failure renders at the
		/// failed position, a build mismatch triggers a document reload, and
		/// a superseding navigation interrupts the older background work.
		Immediate,
	}

	impl TransitionMode {
		/// Returns whether this mode is [`TransitionMode::Blocking`].
		pub fn is_blocking(&self) -> bool {
			*self == Self::Blocking
		}
	}

	/// Runtime mode recorded in `metadata.json`.
	#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "lowercase")]
	pub enum RuntimeMode {
		/// Minified production build.
		Prod,
		/// Live development build.
		Dev,
	}

	/// How the browser treats an endpoint call. After a successful mutation,
	/// Vorma refreshes the current page's data.
	#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "lowercase")]
	pub enum ApiEndpointKind {
		/// A call that reads.
		Query,
		/// A call that changes something.
		Mutation,
	}

	/// Which requests can reach an endpoint.
	#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase")]
	pub enum EndpointAdmission {
		/// Ordinary HTTP requests use the primary declaration.
		#[default]
		OrdinaryAndTyped,
		/// Reject requests without an exact typed contract before middleware runs.
		TypedOnly,
	}

	/// Response storage and client reuse requirements for server operations.
	#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase")]
	pub enum ResponseCachePolicy {
		/// All matching callers can share a result within the HTTP and client reuse windows.
		PublicReuse,
		/// Bypass HTTP and client query caches and prohibit response storage.
		#[default]
		NoStore,
	}

	/// Requirements shared by every version of an endpoint.
	#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase", deny_unknown_fields)]
	pub struct EndpointRequestPolicy {
		/// Which calls the server accepts.
		pub admission: EndpointAdmission,
		/// Which responses the client may reuse.
		pub cache: ResponseCachePolicy,
	}

	/// The response transport is independent of query or mutation semantics.
	#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "kebab-case")]
	pub enum ApiEndpointResponseKind {
		/// One JSON value or an empty response.
		Json,
		/// A stream of JSON values in server-sent events.
		EventStream,
	}

	/// Where an endpoint's input arrives.
	#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "kebab-case")]
	pub enum ApiEndpointInputKind {
		/// The endpoint reads no input and Vorma does not read the body.
		None,
		/// A `GET` endpoint reads the URL's search parameters.
		Search,
		/// The body is a JSON value.
		Json,
		/// The body is a form.
		FormData,
	}

	/// One browser module's metadata projection in `metadata.json`.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase")]
	pub struct ClientModuleMetadata {
		/// Published URL path of the module entry chunk.
		pub import_url: String,
		/// Published URL paths of static chunk dependencies to preload.
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		pub dep_urls: Vec<String>,
		/// Published URL paths of CSS bundles required by this module.
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		pub css_bundle_urls: Vec<String>,
	}

	/// Development-only Content-Security-Policy settings written to `metadata.json`.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase")]
	pub struct DevCspMetadata {
		/// Canonical HTTPS or loopback HTTP origin of the development event
		/// stream, used for `connect-src` and the readiness response.
		pub events_origin: String,
	}

	/// The assets of one immediate transition pack, keyed by pack ID in `metadata.json`.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase")]
	pub struct ImmediatePackMetadata {
		/// Published URL of the module that exports the pack’s views and local routes.
		pub import_url: String,
		/// Published URL paths of static chunk dependencies to preload for this pack.
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		pub dep_urls: Vec<String>,
		/// Styles to prepare for this pack. Each route defines its own cascade order.
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		pub css_bundle_urls: Vec<String>,
		/// Sparse mapping from sorted route positions to cascade-ordered style indices.
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		pub styles: Vec<crate::wire::PackStyles>,
	}

	/// Serialized representation of `metadata.json` shared by `vorma-build` and `vorma`.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase")]
	pub struct BuildMetadataDocument {
		/// Format version of this metadata document.
		pub format_version: u32,
		/// Deterministic identifier of the built client bundle set.
		pub client_build_id: String,
		/// BLAKE3 hash of the server declaration contract used for this build.
		pub declarations_hash: String,
		/// Whether this build targets production or development.
		pub runtime_mode: RuntimeMode,
		/// Canonical browser asset base, either an absolute path or a public
		/// origin followed by the asset server mount path.
		pub asset_base_url: String,
		/// Relative filenames inside `public/` served under the asset prefix.
		pub static_public_asset_file_names: Vec<String>,
		/// Mapping from source asset key to published URL path.
		pub static_public_asset_urls: BTreeMap<String, String>,
		/// Digests of compiler-checked Rust references verified during this build.
		pub required_public_assets: BTreeMap<String, String>,
		/// Compiled critical CSS text inlined into the document head.
		pub critical_css: String,
		/// Optional development HTML injected at the end of `<head>`.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub dev_head_html: Option<String>,
		/// Optional development HTML injected at the end of `<body>`.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub dev_body_html: Option<String>,
		/// Optional development CSP metadata.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub dev_csp: Option<DevCspMetadata>,
		/// Browser entry module metadata.
		pub client_entry: ClientModuleMetadata,
		/// View module metadata keyed by route pattern.
		pub client_views: BTreeMap<String, ClientModuleMetadata>,
		/// Independently loadable error modules keyed by route pattern.
		#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
		pub error_views: BTreeMap<String, ClientModuleMetadata>,
		/// Optional bundled module metadata for the declared not-found view.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub not_found_view: Option<ClientModuleMetadata>,
		/// Bundled immediate transition packs keyed by pack identifier.
		#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
		pub immediate_packs: BTreeMap<String, ImmediatePackMetadata>,
	}

	pub use primitives_rs::tsgen::{
		ExportedField as TypeFieldContract, ExportedTypeDef as TypeDeclarationContract,
		ExportedTypeRef as TypeExpressionContract, FieldPresence,
	};
	/// One handler's resolved input, output, and declared error types.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	pub struct TypesContract {
		/// Input type, or `None` when the handler takes no input.
		pub input: Option<TypeExpressionContract>,
		/// Output type, or `None` when the handler produces no output.
		pub output: Option<TypeExpressionContract>,
		/// Declared error type, or `None` when the handler declares no error.
		pub error: Option<TypeExpressionContract>,
	}

	/// One server view loader declaration in the declaration contract.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase", deny_unknown_fields)]
	pub struct ServerViewLoaderContract {
		/// Every navigation that reuses this output requires a fresh server check.
		pub requires_server_read: bool,
		/// Whether the matched route chain rejects unowned search parameters.
		pub reject_unknown_search_params: bool,
		/// Source location string for diagnostics.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub location: Option<String>,
		/// View route pattern.
		pub pattern: String,
		/// Optional client view source file path relative to the build root.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub client_view_file: Option<String>,
		/// Navigation transition mode declared for this view.
		#[serde(default, skip_serializing_if = "TransitionMode::is_blocking")]
		pub transition_mode: TransitionMode,
		/// Optional URL search parameter shape for server-parsed search input.
		#[serde(default)]
		pub search_shape: Option<SearchShape>,
		/// Optional URL search parameter shape for browser-only search input.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub client_only_search_shape: Option<SearchShape>,
		/// Optional type expression for browser-only search input.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub client_only_search_type: Option<TypeExpressionContract>,
		/// Handler input, output, and declared error types.
		pub types: TypesContract,
	}

	/// One client-only view declaration in the declaration contract.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase", deny_unknown_fields)]
	pub struct ClientViewContract {
		/// Whether the matched route chain rejects unowned search parameters.
		pub reject_unknown_search_params: bool,
		/// Source location string for diagnostics.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub location: Option<String>,
		/// View route pattern.
		pub pattern: String,
		/// Client view source file path relative to the build root.
		pub client_view_file: String,
		/// Navigation transition mode declared for this view.
		#[serde(default, skip_serializing_if = "TransitionMode::is_blocking")]
		pub transition_mode: TransitionMode,
		/// Optional URL search parameter shape for browser-only search input.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub client_only_search_shape: Option<SearchShape>,
		/// Optional type expression for browser-only search input.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub client_only_search_type: Option<TypeExpressionContract>,
	}

	/// Dedicated in-layout not-found view declaration in the declaration contract.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase", deny_unknown_fields)]
	pub struct NotFoundViewContract {
		/// Every navigation that reuses this output requires a fresh server check.
		pub requires_server_read: bool,
		/// Source location string for diagnostics.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub location: Option<String>,
		/// Optional client view source file path relative to the build root.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub client_view_file: Option<String>,
		/// Server loader output and declared error types, absent for a client-only not-found view.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub types: Option<TypesContract>,
	}

	/// One layout-scoped immediate transition pack in the declaration contract.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase")]
	pub struct ImmediatePackContract {
		/// Unique pack identifier.
		pub id: String,
		/// The client can use the pack while this layout remains mounted.
		pub shell_pattern: String,
		/// Each member's resolution policy includes any inherited search restrictions.
		pub routes: BTreeMap<String, crate::wire::PackResolution>,
		/// Bounded tests for paths where a competing view or endpoint might win.
		#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
		pub path_guards: BTreeMap<String, Vec<crate::wire::PackPathGuard>>,
		/// Destinations with overlapping GET middleware must always reconcile.
		#[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
		pub server_checks: BTreeSet<String>,
	}

	/// Shared meaning of endpoint results, including units, declared errors,
	/// and the interpretation of stream events and cursors. Vorma derives
	/// the response transport and wire shapes from the handlers.
	#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase", deny_unknown_fields)]
	pub struct ApiReplyContract {
		/// Stable, nonempty application identifier for this result.
		pub meaning: String,
		/// Change this whenever the shared result changes meaning or shape.
		pub revision: std::num::NonZeroU64,
	}

	impl ApiReplyContract {
		/// Identifies a shared reply independently of any operation's input revision.
		pub fn new(meaning: impl Into<String>, revision: std::num::NonZeroU64) -> Self {
			Self {
				meaning: meaning.into(),
				revision,
			}
		}
	}

	/// One API endpoint declaration in the declaration contract.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase", deny_unknown_fields)]
	pub struct ApiEndpointContract {
		/// Additional application semantics independent of the wire shape.
		pub semantic_revision: Option<std::num::NonZeroU64>,
		/// Shared reply semantics for ordinary and typed redirects. Typed
		/// redirects always require a contract. Ordinary redirects may omit it
		/// at both ends when the transport and result types match exactly.
		pub reply_contract: Option<ApiReplyContract>,
		/// Sorted GET query patterns permitted to answer this call.
		pub redirect_patterns: Vec<String>,
		/// Admission and cache requirements shared by all served versions.
		pub request_policy: EndpointRequestPolicy,
		/// Whether this GET endpoint rejects unowned search parameters.
		pub reject_unknown_search_params: bool,
		/// Source location string for diagnostics.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub location: Option<String>,
		/// Whether this endpoint is a query or a mutation.
		pub api_endpoint_kind: ApiEndpointKind,
		/// Whether the output type describes one result or each event in a stream.
		pub api_endpoint_response_kind: ApiEndpointResponseKind,
		/// Uppercase HTTP method name.
		pub method: String,
		/// API route pattern.
		pub pattern: String,
		/// Where the endpoint's input arrives.
		pub api_endpoint_input_kind: ApiEndpointInputKind,
		/// Optional URL search parameter shape for query endpoints.
		#[serde(default)]
		pub search_shape: Option<SearchShape>,
		/// Handler input, output, and declared error types.
		pub types: TypesContract,
	}

	/// Declaration contract body hashed into `declarations_hash`.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase")]
	pub struct DeclarationContractBody {
		/// Middleware filters in contribution order. The page identity includes
		/// the server checks that these filters require for pack members.
		pub middleware: Vec<MiddlewareContract>,
		/// Exact BLAKE3 digests of assets referenced by the Rust application.
		#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
		pub required_public_assets: BTreeMap<String, String>,
		/// Whether the client bundle includes document theme management.
		pub theme_enabled: bool,
		/// Declaration contract format version.
		pub format_version: u32,
		/// Resolved declarations referenced by handler types, sorted by name.
		#[serde(default)]
		pub type_declarations: Vec<TypeDeclarationContract>,
		/// Server view loader declarations sorted by pattern.
		#[serde(default)]
		pub server_view_loaders: Vec<ServerViewLoaderContract>,
		/// Client-only view declarations sorted by pattern.
		#[serde(default)]
		pub client_views: Vec<ClientViewContract>,
		/// Error module files keyed by route pattern.
		#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
		pub error_views: BTreeMap<String, String>,
		/// Optional dedicated in-layout not-found view declaration.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub not_found_view: Option<Box<NotFoundViewContract>>,
		/// Layout-scoped immediate transition pack declarations sorted by pack ID.
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		pub immediate_packs: Vec<ImmediatePackContract>,
		/// API endpoint declarations sorted by method and pattern.
		#[serde(default)]
		pub api_endpoints: Vec<ApiEndpointContract>,
	}

	/// Wire and data identities embedded into generated client factories.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
	#[serde(rename_all = "camelCase")]
	pub struct ClientContract {
		/// Vorma wire version.
		pub protocol_version: &'static str,
		/// Page routes and server loader types.
		pub contract_version: String,
		/// Reserved subscription operation. Never used by application endpoints.
		pub live_version: String,
		/// Versions keyed by HTTP method, one space and the authored pattern.
		/// A client imports only the endpoint bindings it uses.
		#[serde(skip)]
		pub endpoint_versions: BTreeMap<String, String>,
		/// Structural reply identities for checking server-only implementations.
		#[serde(skip)]
		pub reply_shapes: BTreeMap<ApiReplyContract, String>,
	}

	pub(crate) fn fingerprint(value: impl Serialize) -> String {
		let mut canonical = serde_json::to_value(value).expect("contract serializes");
		canonical.sort_all_objects();
		let bytes = serde_json::to_vec(&canonical).expect("canonical contract serializes");
		blake3::hash(&bytes).to_hex().to_string()
	}

	impl DeclarationContractBody {
		/// The build hash excludes source locations. It includes middleware
		/// filters when they require a request revision or prohibit response reuse.
		pub fn declarations_hash(&self) -> String {
			let mut identity = self.without_locations();
			identity
				.middleware
				.retain(MiddlewareContract::affects_request_contract);
			fingerprint(identity)
		}

		/// Named roots of every page data type, including browser-only search.
		pub fn page_type_roots(&self) -> BTreeSet<String> {
			self.page_types()
				.flat_map(TypeExpressionContract::referenced_names)
				.collect()
		}

		pub(crate) fn page_types(&self) -> impl Iterator<Item = &TypeExpressionContract> {
			self.server_view_loaders
				.iter()
				.map(|view| &view.types)
				.chain(
					self.not_found_view
						.iter()
						.filter_map(|view| view.types.as_ref()),
				)
				.flat_map(TypesContract::roots)
				.chain(
					self.server_view_loaders
						.iter()
						.filter_map(|view| view.client_only_search_type.as_ref()),
				)
				.chain(
					self.client_views
						.iter()
						.filter_map(|view| view.client_only_search_type.as_ref()),
				)
		}

		/// Names used in API inputs, outputs, and public failures.
		pub fn api_type_roots(&self) -> BTreeSet<String> {
			self.api_endpoints
				.iter()
				.flat_map(|endpoint| endpoint.types.roots())
				.flat_map(TypeExpressionContract::referenced_names)
				.collect()
		}

		/// The full transitive closure of the named types, including recursive ones,
		/// in stable order. The client generator and the version must see the same graph.
		pub fn reachable_type_declarations(
			&self,
			roots: &BTreeSet<String>,
		) -> Vec<&TypeDeclarationContract> {
			let declarations: BTreeMap<_, _> = self
				.type_declarations
				.iter()
				.map(|decl| (decl.name(), decl))
				.collect();
			let mut pending: Vec<_> = roots.iter().cloned().collect();
			let mut seen = BTreeSet::new();
			while let Some(name) = pending.pop() {
				if seen.insert(name.clone())
					&& let Some(declaration) = declarations.get(name.as_str())
				{
					pending.extend(declaration.type_ref().referenced_names());
				}
			}
			declarations
				.into_iter()
				.filter_map(|(name, declaration)| seen.contains(name).then_some(declaration))
				.collect()
		}

		/// Returns a copy of this contract body with all source `location`
		/// diagnostics cleared for canonical hashing.
		pub fn without_locations(&self) -> Self {
			Self {
				middleware: self.middleware.clone(),
				required_public_assets: self.required_public_assets.clone(),
				theme_enabled: self.theme_enabled,
				format_version: self.format_version,
				type_declarations: self.type_declarations.clone(),
				server_view_loaders: self
					.server_view_loaders
					.iter()
					.map(|server_loader| ServerViewLoaderContract {
						location: None,
						..server_loader.clone()
					})
					.collect(),
				error_views: self.error_views.clone(),
				client_views: self
					.client_views
					.iter()
					.map(|view| ClientViewContract {
						location: None,
						..view.clone()
					})
					.collect(),
				not_found_view: self.not_found_view.as_deref().map(|view| {
					Box::new(NotFoundViewContract {
						location: None,
						..view.clone()
					})
				}),
				immediate_packs: self.immediate_packs.clone(),
				api_endpoints: self
					.api_endpoints
					.iter()
					.map(|endpoint| ApiEndpointContract {
						location: None,
						..endpoint.clone()
					})
					.collect(),
			}
		}
	}

	/// Which request paths a middleware filter selects.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(tag = "kind", content = "pattern", rename_all = "camelCase")]
	pub enum MiddlewarePath {
		/// One flat route pattern, with ordinary splat semantics.
		Exact(String),
		/// A path and all of its descendants.
		Subtree(String),
	}

	/// Static filter declaration. The handler and captured state stay in the application.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase", deny_unknown_fields)]
	pub struct MiddlewareContract {
		/// Whether all matching callers may share responses from this middleware.
		pub allows_response_reuse: bool,
		/// The request contract enforced by these filters, if any.
		pub request_revision: Option<std::num::NonZeroU64>,
		/// None selects every method, an empty list selects none.
		pub methods: Option<Vec<String>>,
		/// None selects every path, an empty list selects none.
		pub paths: Option<Vec<MiddlewarePath>>,
		/// Whether unused filter entries are permitted by this declaration.
		pub allow_unused: bool,
	}

	/// Complete declaration contract JSON document exchanged between `vorma` and `vorma-build`.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase")]
	pub struct DeclarationContractFile {
		/// BLAKE3 hash from [`DeclarationContractBody::declarations_hash`].
		pub declarations_hash: String,
		/// Flattened contract body.
		#[serde(flatten)]
		pub contract: DeclarationContractBody,
	}

	/// Declaration contract exchanged between `vorma` and `vorma-build`.
	pub type DeclarationContract = DeclarationContractFile;
}

pub use wire_types::{
	ApiEndpointContract, ApiEndpointInputKind, ApiEndpointKind, ApiEndpointResponseKind,
	ApiReplyContract, BuildMetadataDocument, ClientContract, ClientModuleMetadata,
	ClientViewContract, DeclarationContract, DeclarationContractBody, DeclarationContractFile,
	DevCspMetadata, EndpointAdmission, EndpointRequestPolicy, FieldPresence, ImmediatePackContract,
	ImmediatePackMetadata, MiddlewareContract, MiddlewarePath, NotFoundViewContract,
	ResponseCachePolicy, RuntimeMode, ServerViewLoaderContract, TransitionMode,
	TypeDeclarationContract, TypeExpressionContract, TypeFieldContract, TypesContract,
};

/// Coherence settings for a delivered page.
pub const PAGE_COHERENCE_FIELD: &str = "coherence";
/// Live subscription path in a page's coherence settings.
pub const COHERENCE_LIVE_PATH_FIELD: &str = "livePath";
/// Successful positions of a delivered page.
pub const PAGE_ROUTES_FIELD: &str = "routes";
/// Opaque evidence attached to one delivered position.
pub const ROUTE_PROOF_FIELD: &str = "coherenceToken";
/// An authenticated result carried by the client.
pub const ROUTE_UNCHANGED_FIELD: &str = "unchanged";
/// Successful JSON loader output, including explicit null.
pub const ROUTE_SERVER_OUTPUT_FIELD: &str = "serverOutput";
