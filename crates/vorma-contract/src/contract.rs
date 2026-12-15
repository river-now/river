//! Shared protocol constants, filename validation, and wire types for Vorma crates.

/// Format version of the declaration contract exported by `vorma` and read by `vorma-build`.
pub const CONTRACT_FORMAT_VERSION: u32 = 6;

/// Format version of `metadata.json` written by `vorma-build` and read by `vorma`.
pub const BUILD_METADATA_FORMAT_VERSION: u32 = 3;

/// The generated module that exposes one application's typed API.
pub const CLIENT_MODULE_FILE_NAME: &str = "vorma.gen.ts";

/// Application-specific URL exports for static public assets.
pub const ASSET_MODULE_FILE_NAME: &str = "vorma.gen.assets.ts";

/// CLI subcommand that generates `vorma.gen.ts` and `vorma.gen.assets.ts`.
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

/// Serde JSON accepts 127 nested containers. The enclosing query object uses one.
pub const MAX_JSON_FIELD_DEPTH: usize = 126;

/// Value of a [`TRANSPORT_QUERY_KEYS`] key that requests the page's answer
/// without naming a build.
pub const UNNAMED_BUILD_QUERY_VALUE: &str = "_";

/// HTTP header carrying the client or server build identifier.
pub const CLIENT_BUILD_ID_HEADER_NAME: &str = "x-vorma-client-build-id";

/// HTTP response header carrying the server declarations hash.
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

/// Default `Cache-Control` header value for dynamic Vorma responses (views,
/// navigation payloads, and API endpoints) when the handler does not set one.
pub const VIEW_CACHE_CONTROL: &str = "private, max-age=0, must-revalidate, no-cache";

/// `Cache-Control` header value for content-hashed static assets in both
/// development and production.
pub const IMMUTABLE_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

/// `Cache-Control` header value disabling caching for non-cacheable framework responses.
pub const NO_STORE_CACHE_CONTROL: &str = "no-store";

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

/// Global `Symbol.for(...)` registry key on `globalThis` holding registered Vorma host hooks
/// (`loadStyledModule`, `onDevRevalidate`, `onDevCssLinks`).
pub const HOST_HOOKS_SYMBOL_KEY: &str = "@vorma/client/hostHooks";

/// Global `Symbol.for(...)` registry key on a `<link>` element holding the pending lazy stylesheet promise.
pub const LAZY_STYLESHEET_SYMBOL_KEY: &str = "@vorma/client/lazyStylesheet";

/// Global `Symbol.for(...)` registry key on a `<link>` element holding the callback that applies a prepared stylesheet.
pub const APPLY_PREPARED_STYLESHEET_SYMBOL_KEY: &str = "@vorma/client/applyPreparedStylesheet";

/// Browser `window` event name dispatched by `vorma dev` to trigger client revalidation.
pub const DEV_REVALIDATE_EVENT: &str = "vorma:revalidate";

/// Browser `window` event name dispatched by `vorma dev` after swapping plain stylesheet `<link>`
/// elements so that the client retires cached route outputs referencing pre-edit CSS URLs.
pub const DEV_CSS_LINKS_EVENT: &str = "vorma:css-links";

/// Module specifier imported by generated `vorma.gen.ts` files.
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
/// Optional export of compiled GET patterns that compete with pack members.
pub const PACK_GET_ENDPOINTS_EXPORT_NAME: &str = "getEndpoints";
/// Method of API endpoints that compete with view requests.
pub const VIEW_REQUEST_METHOD: &str = "GET";

/// Wire and generated-type value for blocking navigation transitions.
pub const TRANSITION_MODE_BLOCKING: &str = "blocking";

/// Wire and generated-type value for immediate navigation transitions.
pub const TRANSITION_MODE_IMMEDIATE: &str = "immediate";

/// The asset server strips this prefix from the raw request path. A browser
/// must preserve the prefix and resolve it against the document's origin.
pub fn is_valid_asset_path_prefix(prefix: &str) -> bool {
	prefix.starts_with('/')
		&& !prefix.starts_with("//")
		&& prefix.ends_with('/')
		&& prefix.split('/').all(|segment| {
			segment.is_empty()
				|| (segment.bytes().all(|byte| {
					byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@%".contains(&byte)
				}) && crate::decode_path_segment(segment).is_ok())
		})
}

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

mod wire_types {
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
		/// Origin of the loopback development event stream (`connect-src`).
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
		/// Absolute, percent-encoded path for local asset requests. Individual
		/// module and asset URLs can refer to a separate origin.
		pub static_public_assets_serve_url_path_prefix: String,
		/// Relative filenames inside `public/` served under the asset prefix.
		pub static_public_asset_file_names: Vec<String>,
		/// Mapping from source asset key to published URL path.
		pub static_public_asset_urls: BTreeMap<String, String>,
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

	/// One TypeScript type expression and the named declarations that it references directly.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	pub struct TypeTextContract {
		/// Rendered TypeScript type expression.
		pub text: String,
		/// Directly referenced type declaration names.
		#[serde(default)]
		pub references: BTreeSet<String>,
	}

	/// One handler's TypeScript input, output, and declared error types.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	pub struct TypesContract {
		/// Input type, or `None` when the handler takes no input.
		pub input: Option<TypeTextContract>,
		/// Output type, or `None` when the handler produces no output.
		pub output: Option<TypeTextContract>,
		/// Declared error type, or `None` when the handler declares no error.
		pub error: Option<TypeTextContract>,
	}

	/// One named TypeScript declaration exported by the server's `TsGen` registry.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	pub struct TypeDeclarationContract {
		/// Declared TypeScript type name.
		pub name: String,
		/// Complete module-local `type` statement text.
		pub declaration: String,
		/// Directly referenced type declaration names.
		#[serde(default)]
		pub references: BTreeSet<String>,
	}

	/// One server view loader declaration in the declaration contract.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase")]
	pub struct ServerViewLoaderContract {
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
		/// Optional TypeScript type text for browser-only search input.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub client_only_search_type: Option<TypeTextContract>,
		/// Handler TypeScript input, output, and declared error types.
		pub types: TypesContract,
	}

	/// One client-only view declaration in the declaration contract.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase")]
	pub struct ClientViewContract {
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
		/// Optional TypeScript type text for browser-only search input.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub client_only_search_type: Option<TypeTextContract>,
	}

	/// Dedicated in-layout not-found view declaration in the declaration contract.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase")]
	pub struct NotFoundViewContract {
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
		/// Competing views included for routing alone.
		#[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
		pub server_views: BTreeSet<String>,
		/// Competing GET endpoints included for routing alone.
		#[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
		pub server_get_endpoints: BTreeSet<String>,
	}

	/// One API endpoint declaration in the declaration contract.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase")]
	pub struct ApiEndpointContract {
		/// Source location string for diagnostics.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub location: Option<String>,
		/// Whether this endpoint is a query or a mutation.
		pub api_endpoint_kind: ApiEndpointKind,
		/// Uppercase HTTP method name.
		pub method: String,
		/// API route pattern.
		pub pattern: String,
		/// Where the endpoint's input arrives.
		pub api_endpoint_input_kind: ApiEndpointInputKind,
		/// Optional URL search parameter shape for query endpoints.
		#[serde(default)]
		pub search_shape: Option<SearchShape>,
		/// Handler TypeScript input, output, and declared error types.
		pub types: TypesContract,
	}

	/// Declaration contract body hashed into `declarations_hash`.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase")]
	pub struct DeclarationContractBody {
		/// Whether the client bundle includes document theme management.
		pub theme_enabled: bool,
		/// Declaration contract format version.
		pub format_version: u32,
		/// Named TypeScript declarations referenced by handler types, sorted by name.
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

	impl DeclarationContractBody {
		/// Returns a copy of this contract body with all source `location`
		/// diagnostics cleared for canonical hashing.
		pub fn without_locations(&self) -> Self {
			Self {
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

	/// Complete declaration contract JSON document exchanged between `vorma` and `vorma-build`.
	#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
	#[serde(rename_all = "camelCase")]
	pub struct DeclarationContractFile {
		/// BLAKE3 hash of the canonical contract body without source locations.
		pub declarations_hash: String,
		/// Flattened contract body.
		#[serde(flatten)]
		pub contract: DeclarationContractBody,
	}

	/// Declaration contract exchanged between `vorma` and `vorma-build`.
	pub type DeclarationContract = DeclarationContractFile;
}

pub use wire_types::{
	ApiEndpointContract, ApiEndpointInputKind, ApiEndpointKind, BuildMetadataDocument,
	ClientModuleMetadata, ClientViewContract, DeclarationContract, DeclarationContractBody,
	DeclarationContractFile, DevCspMetadata, ImmediatePackContract, ImmediatePackMetadata,
	NotFoundViewContract, RuntimeMode, ServerViewLoaderContract, TransitionMode,
	TypeDeclarationContract, TypeTextContract, TypesContract,
};
