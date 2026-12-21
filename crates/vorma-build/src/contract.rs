//! Build-time protocol, CLI, filename, and virtual-module constants for `vorma-build`.

use std::sync::LazyLock;
pub use vorma_contract::contract::*;

pub(crate) const NODE_ENV_DEFINE: &str = "process.env.NODE_ENV";
pub(crate) const MODE_DEFINE: &str = "import.meta.env.MODE";
pub(crate) const DEV_DEFINE: &str = "import.meta.env.DEV";
pub(crate) const PROD_DEFINE: &str = "import.meta.env.PROD";
/// Rolldown replaces this expression with the server's theme opt-in.
pub(crate) const THEME_DEFINE: &str = "import.meta.vormaTheme";

/// In these metadata formats, the dev and production asset inventory identifies every
/// public file that the builder may replace or remove. Review file ownership
/// separately from runtime compatibility when adding a format.
pub(crate) const ASSET_INVENTORY_FORMATS: std::ops::RangeInclusive<u32> = 1..=5;
const _: () = assert!(*ASSET_INVENTORY_FORMATS.end() == BUILD_METADATA_FORMAT_VERSION);

/// A publisher needs the file ownership contract of an existing build, never
/// its browser URL scheme, module layout, or loader schema. Runtime readers
/// must still validate the complete current `BuildMetadataDocument`.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BuildAssetInventory {
	pub(crate) format_version: u32,
	pub(crate) runtime_mode: RuntimeMode,
	pub(crate) client_build_id: String,
	pub(crate) declarations_hash: String,
	pub(crate) static_public_asset_file_names: Vec<String>,
}

/// Placeholder token in [`crate::ContractSource::ServerCommand`] replaced with the
/// temporary contract file path. When absent, `vorma-build` appends the path as the final argument.
pub const CONTRACT_FILE_ARG_PLACEHOLDER: &str = "{vorma_contract_file}";

/// Placeholder token in [`crate::VormaBuildConfig::verify_server_cmd`] replaced with
/// the staged build directory path. When absent, `vorma-build` appends the path as the final argument.
pub const VERIFY_BUILD_DIR_ARG_PLACEHOLDER: &str = "{vorma_build_dir}";

/// Sibling non-public output directory storing hidden production client sourcemaps
/// (`ProdSourcemapMode::Hidden`).
pub const BUILD_SOURCEMAPS_DIR_NAME: &str = "sourcemaps";

/// Maximum number of concurrent loopback dev SSE client connections.
pub const MAX_DEV_SSE_CONNECTIONS: usize = 64;

pub(crate) const HTTP_OK: u16 = 200;
pub(crate) const HTTP_UNAUTHORIZED: u16 = 401;
pub(crate) const HTTP_FORBIDDEN: u16 = 403;

/// Messages sent to connected development browsers.
#[derive(Clone, Debug, serde::Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub(crate) enum DevEvent {
	Rebuilding,
	Reload,
	Revalidate,
	Css,
	CssLinks { replacements: Vec<(String, String)> },
	Error { msg: String },
	Ready,
}

pub(crate) mod dev_http {
	use super::DEV_SNAPSHOT_EVENT;

	pub(crate) const HTTP_PREFIX: &str = "http://";
	pub(crate) const IPV4_LOOPBACK_HOST: &str = "127.0.0.1";
	pub(crate) const IPV6_LOOPBACK_HOST: &str = "[::1]";
	pub(crate) const LOCALHOST: &str = "localhost";
	pub(crate) const GET: &str = "GET";
	pub(crate) const HOST: &str = "Host";
	pub(crate) const ORIGIN: &str = "Origin";
	pub(crate) const LINE_END: &str = "\r\n";
	pub(crate) const HEADER_END: &[u8] = b"\r\n\r\n";
	pub(crate) const BAD_REQUEST: &[u8] =
		b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
	pub(crate) const FORBIDDEN: &[u8] =
		b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
	pub(crate) const NOT_FOUND: &[u8] =
		b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
	pub(crate) const METHOD_NOT_ALLOWED: &[u8] = b"HTTP/1.1 405 Method Not Allowed\r\nAllow: GET\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
	pub(crate) const HEADERS_TOO_LARGE: &[u8] = b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
	pub(crate) const UNAVAILABLE: &[u8] =
		b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
	pub(crate) const EVENT_STREAM_OK: &str = "HTTP/1.1 200 OK";
	pub(crate) const EVENT_STREAM_CONTENT_TYPE: &str = "Content-Type: text/event-stream";
	pub(crate) const NO_SNIFF: &str = "X-Content-Type-Options: nosniff";
	pub(crate) const ALLOW_ORIGIN: &str = "Access-Control-Allow-Origin";
	pub(crate) const KEEPALIVE: &[u8] = b": keepalive\n\n";

	pub(crate) fn origin(port: u16) -> String {
		format!("{HTTP_PREFIX}{IPV4_LOOPBACK_HOST}:{port}")
	}

	pub(crate) fn event_stream_head(origin: &str) -> String {
		format!(
			"{EVENT_STREAM_OK}\r\n{EVENT_STREAM_CONTENT_TYPE}; charset=utf-8\r\n{NO_SNIFF}\r\n\
			Cache-Control: no-cache, no-transform\r\nConnection: keep-alive\r\n\
			{ALLOW_ORIGIN}: {origin}\r\nVary: {ORIGIN}\r\n\r\n: connected\n\n"
		)
	}

	pub(crate) fn snapshot(revision: u64, json: &str) -> String {
		format!("event: {DEV_SNAPSHOT_EVENT}\nid: {revision}\ndata: {json}\n\n")
	}

	pub(crate) fn update(revision: u64, json: &str) -> String {
		format!("id: {revision}\ndata: {json}\n\n")
	}

	pub(crate) fn reset(json: &str) -> String {
		format!("id:\ndata: {json}\n\n")
	}
}

/// Print a declaration contract to standard output.
pub const CLI_INSPECT_SUBCOMMAND: &str = "inspect";
/// Input declaration file, never executed.
pub const CLI_CONTRACT_FILE_ARG: &str = "--contract";
/// Explicitly execute a trusted server's export command.
pub const CLI_RUN_EXPORTER_ARG: &str = "--run-exporter";
/// Run a dedicated application-provided request test service.
pub const CLI_REQUEST_SUBCOMMAND: &str = "request";
/// Explicitly execute a dedicated request test binary.
pub const CLI_TEST_BINARY_ARG: &str = "--test-binary";
/// Typed batch input file.
pub const CLI_BATCH_ARG: &str = "--batch";
/// Compare two recorded typed batch reports without executing an application.
pub const CLI_COMPARE_SUBCOMMAND: &str = "compare";
/// Temporary declaration exchange file.
pub const CONTRACT_FILE: &str = "contract.json";

/// Select the application's configuration file.
pub const CLI_CONFIG_ARG: &str = "--config";
/// Generate only the endpoint contract.
pub const CLI_API_ARG: &str = "--api";
/// Print the command reference.
pub const CLI_HELP_ARG: &str = "--help";
/// Print the installed version.
pub const CLI_VERSION_ARG: &str = "--version";
/// Default manifest beside the application configuration.
pub const CARGO_MANIFEST_FILE: &str = "Cargo.toml";

/// Digests of the hidden source maps owned by a build.
pub const MAP_INVENTORY_FILE: &str = ".vorma-maps.json";
pub(crate) const DEV_STAGING_DIR_PREFIX: &str = "dev-";
pub(crate) const DEV_SERVER_OUTPUT_PREFIX: &str = ".vorma-server-";
pub(crate) const CARGO_TARGET_DIR_ARG: &str = "--target-dir";
/// Cargo's output directory for final artifacts.
pub const CARGO_TARGET_DIR_ENV: &str = "CARGO_TARGET_DIR";
/// Cargo's directory for intermediate artifacts.
pub const CARGO_BUILD_DIR_ENV: &str = "CARGO_BUILD_BUILD_DIR";
pub(crate) const DEV_PUBLISH_LOCK_FILE: &str = ".vorma-dev-publish.lock";
pub(crate) const PROD_PUBLISH_LOCK_FILE: &str = ".vorma-prod-publish.lock";

/// Lock file name protecting production builds under `dist_dir`.
pub const PROD_LOCK_FILE_NAME: &str = ".vorma-prod.lock";

/// Lock file name protecting development builds under `dist_dir`.
pub const DEV_LOCK_FILE_NAME: &str = ".vorma-dev.lock";

/// Temporary staging directory name inside `dist_dir` during production builds.
pub const STAGING_DIR_NAME: &str = ".vorma-staging";

/// Temporary directory prefix for staged production builds under [`STAGING_DIR_NAME`].
pub const PROD_STAGING_DIR_PREFIX: &str = "prod-";

/// First line written to every Vorma-generated TypeScript file.
pub const GENERATED_SOURCE_HEADER: &str = "// Code generated by Vorma. DO NOT EDIT.";

/// Configuration filename relative to the selected project directory.
pub const BUILD_CONFIG_FILE: &str = "vorma.toml";

/// Private import specifier prefix for the generated asset module.
pub const GENERATED_ASSET_PREFIX: &str = "vorma:asset/";

/// File extension identifying plain CSS stylesheets.
pub const CSS_FILE_SUFFIX: &str = ".css";

/// File extension identifying CSS Module stylesheets.
pub const CSS_MODULE_FILE_SUFFIX: &str = ".module.css";

pub(crate) const JS_FILE_SUFFIX: &str = ".js";

/// Filename prefix for the emitted shared dynamic-import stylesheet loader.
pub const LAZY_STYLES_FILE_PREFIX: &str = "lazy-styles-";

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LazyStyleConfig {
	link_element: &'static str,
	module_preload_rel: &'static str,
	stylesheet_rel: &'static str,
	stylesheet_selector: String,
	cross_origin: &'static str,
	host_hooks_key: &'static str,
	css_handoff_key: &'static str,
	lazy_prop_key: &'static str,
	apply_prop_key: &'static str,
	preload_attr: &'static str,
	bundle_attr: &'static str,
	persistent_attr: &'static str,
}

fn lazy_stylesheet_loader_body() -> &'static str {
	static BODY: LazyLock<String> = LazyLock::new(|| {
		let config = LazyStyleConfig {
			link_element: LINK_ELEMENT,
			module_preload_rel: MODULE_PRELOAD_REL,
			stylesheet_rel: STYLESHEET_REL,
			stylesheet_selector: format!(r#"{LINK_ELEMENT}[{REL_ATTR}~="{STYLESHEET_REL}"]"#),
			cross_origin: ASSET_CROSS_ORIGIN_MODE,
			host_hooks_key: HOST_HOOKS_SYMBOL_KEY,
			css_handoff_key: DEV_CSS_HANDOFF_SYMBOL_KEY,
			lazy_prop_key: LAZY_STYLESHEET_SYMBOL_KEY,
			apply_prop_key: APPLY_PREPARED_STYLESHEET_SYMBOL_KEY,
			preload_attr: CSS_PRELOAD_ATTR,
			bundle_attr: CSS_BUNDLE_ATTR,
			persistent_attr: CSS_PERSISTENT_ATTR,
		};
		let config_json =
			serde_json::to_string(&config).expect("lazy stylesheet config serializes");
		let loader = include_str!("lazy-stylesheet.js")
			.strip_prefix("export default ")
			.expect("lazy stylesheet loader exports its function")
			.trim_end()
			.replace('\n', "\n\t");
		format!(
			"(specifier, baseUrl, paths, importModuleFn) {{\n\
			\tconst load = {loader};\n\
			\tconst config = {config_json};\n\
			\treturn load(config, specifier, baseUrl, paths, importModuleFn);\n\
			}}\n"
		)
	});
	&BODY
}

pub(crate) fn lazy_stylesheet_loader_module() -> &'static str {
	static MODULE: LazyLock<String> = LazyLock::new(|| {
		format!(
			"/** Fetches a dynamic module and its styles together. The module evaluates after the styles settle. */\nexport default function loadStyledModule{}",
			lazy_stylesheet_loader_body()
		)
	});
	&MODULE
}

pub(crate) fn lazy_stylesheet_loader_file_name() -> &'static str {
	static FILE_NAME: LazyLock<String> = LazyLock::new(|| {
		let hash = blake3::hash(lazy_stylesheet_loader_module().as_bytes()).to_hex();
		format!(
			"{LAZY_STYLES_FILE_PREFIX}{}{JS_FILE_SUFFIX}",
			&hash.as_str()[..12]
		)
	});
	&FILE_NAME
}

pub(crate) fn inline_lazy_stylesheet_loader(name: &str) -> String {
	format!("function {name}{}", lazy_stylesheet_loader_body())
}

/// Virtual module ID prefix for side-effect plain CSS files.
pub const VIRTUAL_CSS_PREFIX: &str = "\0vorma-css:";

/// Virtual module ID prefix for CSS Module files.
pub const VIRTUAL_CSS_MOD_PREFIX: &str = "\0vorma-css-mod:";

/// Query separator between a canonical CSS path and its per-importer hash.
pub const VIRTUAL_CSS_FROM_QUERY: &str = "?from=";

/// Virtual module ID prefix for `vorma:asset/<key>` static asset imports.
pub const VIRTUAL_PUBLIC_PREFIX: &str = "\0vorma-public:";

/// File name prefix for immediate transition pack modules.
pub const PACK_CHUNK_NAME_PREFIX: &str = "pack-";

/// Rolldown plugin name for Vorma's CSS compiler plugin.
pub const CSS_PLUGIN_NAME: &str = "vorma-css";

/// Rolldown plugin name for Vorma's static public asset resolver plugin.
pub const PUBLIC_ASSETS_PLUGIN_NAME: &str = "vorma-public-assets";

/// Rolldown plugin name for Vorma's generated client module runtime facade plugin.
pub const GENERATED_CLIENT_MODULE_PLUGIN_NAME: &str = "vorma-generated-client-module";

/// Rolldown plugin name for Vorma's sourcemap chunk-hash plugin.
pub const SOURCEMAP_HASH_PLUGIN_NAME: &str = "vorma-sourcemap-hash";

/// JavaScript comment prefix that identifies a chunk's source map.
pub const SOURCEMAP_URL_COMMENT: &str = "//# sourceMappingURL=";

/// Rolldown entry chunk name for the browser entry module.
pub const CLIENT_ENTRY_CHUNK_NAME: &str = "entry";

/// Rolldown entry chunk prefix for client view modules.
pub const VIEW_CHUNK_NAME_PREFIX: &str = "view-";

/// Package export and import condition enabled during production browser builds.
pub const RESOLVE_CONDITION_PRODUCTION: &str = "production";

/// Package export and import condition enabled during development browser builds.
pub const RESOLVE_CONDITION_DEVELOPMENT: &str = "development";

pub(crate) const CHUNK_FILENAME_TEMPLATE: &str = "[name]-[hash].js";
pub(crate) const ASSET_FILENAME_TEMPLATE: &str = "[name]-[hash][extname]";
pub(crate) const SOURCEMAP_FILENAME_TEMPLATE: &str = "[name]-[hash].js.map";
pub(crate) const AUTOMATIC_JSX_RUNTIME: &str = "automatic";
pub(crate) const CLASSIC_JSX_RUNTIME: &str = "classic";
pub(crate) const REACT_JSX_IMPORT_SOURCE: &str = "react";

/// Named factory function imported from built-in Vorma UI adapters to create a client definition.
pub const CLIENT_FACTORY_EXPORT_NAME: &str = "createVormaClient";

/// Named factory function imported from `@vorma/client/ui-adapter` for custom UI adapters.
pub const CUSTOM_CLIENT_FACTORY_EXPORT_NAME: &str = "createClientDefinitionWithUiAdapter";

/// Exported type name of a Vorma client definition in `@vorma/client`.
pub const CLIENT_DEFINITION_TYPE_NAME: &str = "VormaClientDefinition";

/// Type-level services carrier property name on `VormaClientDefinition`.
pub const CLIENT_DEFINITION_SERVICES_PROP_NAME: &str = "_services";

/// ECMAScript default export binding name.
pub const DEFAULT_EXPORT_NAME: &str = "default";

/// Property name identifying a view's route pattern in view definitions.
pub const VIEW_PATTERN_PROP_NAME: &str = "pattern";

/// Property name identifying a view's client loader in generated types.
pub const VIEW_CLIENT_LOADER_PROP_NAME: &str = "clientLoader";

/// Internal runtime module specifier for `@vorma/client` core operations.
pub(crate) const CLIENT_INTERNAL_MODULE_SPECIFIER: &str = "@vorma/client/__internal";

/// The generated endpoint functions use this internal client operation.
pub const ENDPOINT_BINDING_EXPORT_NAME: &str = "bindEndpointCall";

/// Internal runtime module specifier for React UI adapter operations.
pub(crate) const REACT_INTERNAL_MODULE_SPECIFIER: &str = "@vorma/client/__internal/react";

/// Internal runtime module specifier for Effect UI adapter operations.
pub(crate) const EFFECT_UI_INTERNAL_MODULE_SPECIFIER: &str = "@vorma/client/__internal/effect-ui";

/// Public module specifier for custom UI adapter helpers.
pub(crate) const UI_ADAPTER_MODULE_SPECIFIER: &str = "@vorma/client/ui-adapter";

/// Directory names excluded from development file watching.
pub const IGNORED_WATCH_DIR_NAMES: &[&str] = &["node_modules", "target", ".git"];

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EndpointBinding<'a> {
	pub(crate) api_version: &'a str,
	pub(crate) kind: ApiEndpointKind,
	pub(crate) method: &'a str,
	pub(crate) pattern: &'a str,
	pub(crate) cache_policy: ResponseCachePolicy,
	pub(crate) response_kind: ApiEndpointResponseKind,
}

// Generate individual ES module exports so that the bundler can remove unused client features.
pub(crate) const API_BINDINGS: &str = r#"import type * as $Api from "@vorma/client/api";
import * as $ApiRuntime from "@vorma/client/__internal/api";
export * from "@vorma/client/api";
type $ApiContract = { readonly apiEndpoints: ServerTypes.$ApiEndpoints };
export type ApiEndpointIdentity = $Api.ApiEndpointIdentity<$ApiContract>;
export type StreamApiEndpointCall<Identity extends ApiEndpointIdentity = ApiEndpointIdentity> = $Api.StreamApiEndpointCall<$ApiContract, Identity>;
export type ApiEndpointCall<Identity extends ApiEndpointIdentity = ApiEndpointIdentity> = $Api.ApiEndpointCall<$ApiContract, Identity>;
export type ApiEndpointOutputOf<Call extends {method:string;pattern:string}> = $Api.ApiEndpointOutputOf<$ApiContract, Call>;
export type ApiEndpointDeclaredErrorOf<Call extends {method:string;pattern:string}> = $Api.ApiEndpointDeclaredErrorOf<$ApiContract, Call>;
export type ApiClient = $Api.ApiClient<$ApiContract>;
export const createApiClient = (options: $Api.ApiClientOptions) => $ApiRuntime.createApiClient<$ApiContract>(options);
"#;

pub(crate) const CORE_BINDINGS: &str = r#"import type * as $Core from "@vorma/client";
import * as $CoreRuntime from "@vorma/client/__internal";
export * from "@vorma/client";
export type VormaClient = $Core.VormaClient;
export type ApiEndpointIdentity = $Core.ApiEndpointIdentity<$App>;
export type StreamApiEndpointCall<Identity extends ApiEndpointIdentity = ApiEndpointIdentity> = $Core.StreamApiEndpointCall<$App, Identity>;
export type AnyApiEndpointCall<Identity extends ApiEndpointIdentity = ApiEndpointIdentity> = $Core.AnyApiEndpointCall<$App, Identity>;
export type AnyPatternMatch = $Core.AnyPatternMatch<$App>;
export type ApiEndpointContracts = $Core.ApiEndpointContracts<$App>;
export type ApiEndpointDeclaredErrorOf<Call extends { method: string; pattern: string }> = $Core.ApiEndpointDeclaredErrorOf<$App, Call>;
export type ApiEndpointOutputOf<Call extends { method: string; pattern: string }> = $Core.ApiEndpointOutputOf<$App, Call>;
export type ClientServices = $Core.ClientServices<$App>;
export type MutationApiEndpointCall<Identity extends ApiEndpointIdentity = ApiEndpointIdentity> = $Core.MutationApiEndpointCall<$App, Identity>;
export type PagePattern = $Core.PagePattern<$App>;
export type NavTarget<Pattern extends PagePattern = PagePattern> = $Core.NavTarget<$App, Pattern>;
export type NotFoundPatternMatch = $Core.NotFoundPatternMatch<$App>;
export type NotFoundViewClientOutput = $Core.NotFoundViewClientOutput<$App>;
export type NotFoundViewContract = $Core.NotFoundViewContract<$App>;
export type NotFoundViewDeclaredError = $Core.NotFoundViewDeclaredError<$App>;
export type NotFoundViewServerOutput = $Core.NotFoundViewServerOutput<$App>;
export type PageTarget<Pattern extends PagePattern = PagePattern> = $Core.PageTarget<$App, Pattern>;
export type PatternMatch<Pattern extends ViewPattern = ViewPattern> = $Core.PatternMatch<$App, Pattern>;
export type QueryApiEndpointCall<Identity extends ApiEndpointIdentity = ApiEndpointIdentity> = $Core.QueryApiEndpointCall<$App, Identity>;
export type StaticPublicAssetName = $Core.StaticPublicAssetName<$App>;
export type ErrorViewPattern = $Core.ErrorViewPattern<$App>;
export type ErrorViewDeclaredErrorOf<Pattern extends ErrorViewPattern> = $Core.ErrorViewDeclaredErrorOf<$App, Pattern>;
export type ViewClientOutputOf<Pattern extends ViewPattern> = $Core.ViewClientOutputOf<$App, Pattern>;
export type ViewClientOutputPropOf<Pattern extends ViewPattern> = $Core.ViewClientOutputPropOf<$App, Pattern>;
export type ViewContracts = $Core.ViewContracts<$App>;
export type ViewDeclaredErrorOf<Pattern extends ViewPattern> = $Core.ViewDeclaredErrorOf<$App, Pattern>;
export type ViewHasServerLoaderOf<Pattern extends ViewPattern> = $Core.ViewHasServerLoaderOf<$App, Pattern>;
export type ViewInputOf<Pattern extends ViewPattern> = $Core.ViewInputOf<$App, Pattern>;
export type ViewPattern = $Core.ViewPattern<$App>;
export type ViewSearchOf<Pattern extends ViewPattern> = $Core.ViewSearchOf<$App, Pattern>;
export type ViewServerOutputPattern = $Core.ViewServerOutputPattern<$App>;
export type ViewServerOutputOf<Pattern extends ViewPattern> = $Core.ViewServerOutputOf<$App, Pattern>;
export type ViewServerOutputPropOf<Pattern extends ViewPattern> = $Core.ViewServerOutputPropOf<$App, Pattern>;
export type ViewTransitionModeOf<Pattern extends ViewPattern> = $Core.ViewTransitionModeOf<$App, Pattern>;
export type ApiEndpointError<Call extends $CoreRuntime.ApiEndpointSelector> = $Core.ApiEndpointError<$App, Call>;
export type MutationEndpointError<Call extends $CoreRuntime.ApiEndpointSelector & {readonly kind:"mutation"}> = $Core.MutationEndpointError<$App, Call>;
export type QueryEndpointError<Call extends $CoreRuntime.ApiEndpointSelector & {readonly kind:"query"}> = $Core.QueryEndpointError<$App, Call>;
export type ApiEndpointSuccess<Call extends $CoreRuntime.ApiEndpointSelector> = $Core.ApiEndpointSuccess<$App, Call>;
export type ClientState = $Core.ClientState<$App>;
export type CommitPageCtx = $Core.CommitPageCtx<$App>;
export type CommitPageFn<R = never> = $Core.CommitPageFn<$App, R>;
export type SharedClientOptions<Services = never, ServicesError = never, MountTarget = unknown> = $Core.SharedClientOptions<$App, Services, ServicesError, MountTarget>;
export type MutationEndpointSuccess<Call extends $CoreRuntime.ApiEndpointSelector & {readonly kind:"mutation"}> = $Core.MutationEndpointSuccess<$App, Call>;
export type PageState = $Core.PageState<$App>;
export type QueryEndpointSuccess<Call extends $CoreRuntime.ApiEndpointSelector & {readonly kind:"query"}> = $Core.QueryEndpointSuccess<$App, Call>;
export type SyncUrlOptions<E = never, R = never> = $Core.SyncUrlOptions<$App, E, R>;
export type VormaClientDefinition<Services = never, ServicesError = never> = $Core.VormaClientDefinition<$App, Services, ServicesError>;
export type VormaClientService = $Core.VormaClientService<$App>;
export type RetainResourceFn = $Core.RetainResourceFn<$App>;
export type BeforeLeaveCtx = $Core.BeforeLeaveCtx<$App>;
export type BeforeLeaveFn<R = VormaClient | ClientServices> = $Core.BeforeLeaveFn<$App, R>;
export type BeforePageCommitCtx = $Core.BeforePageCommitCtx<$App>;
export type BeforePageCommitFn<R = VormaClient | ClientServices> = $Core.BeforePageCommitFn<$App, R>;
export type DefaultErrorProps = $Core.DefaultErrorProps<$App>;
export type ErrorViewProps<Pattern extends ErrorViewPattern> = $Core.ErrorViewProps<$App, Pattern>;
export type ClientLoaderCtx<Pattern extends ViewPattern = ViewPattern> = $Core.ClientLoaderCtx<$App, Pattern>;
export type ClientLoaderFn<Pattern extends ViewPattern = ViewPattern, ClientOutput = unknown, R = import("effect/Scope").Scope | VormaClient | ClientServices> = $Core.ClientLoaderFn<$App, Pattern, ClientOutput, R>;
export type NotFoundClientLoaderCtx = $Core.NotFoundClientLoaderCtx<$App>;
export type NotFoundClientLoaderFn<ClientOutput = unknown, R = import("effect/Scope").Scope | VormaClient | ClientServices> = $Core.NotFoundClientLoaderFn<$App, ClientOutput, R>;
export type RendererNeutralViewProps<Pattern extends ViewPattern, Outlet> = $Core.RendererNeutralViewProps<$App, Pattern, Outlet>;
type $CoreBindings = $CoreRuntime.ClientBindings<$App>;"#;

/// Client operations imported by every generated application module.
pub const CORE_OPERATIONS: &[&str] = &[
	"clientStateAtom",
	"getLinkStateAtom",
	"getPatternMatchAtom",
	"pageStateAtom",
	"callApiEndpoint",
	"streamApiEndpoint",
	"watchProjection",
	"clientRuntime",
	"navigate",
	"prefetch",
	"preloadAssets",
	"syncUrl",
	"toHref",
	"getLinkState",
	"getPatternMatch",
	"createQueryAtom",
	"VormaClient",
];

pub(crate) const GENERATED_CLIENT_FACTORY: &str = r#"export const createVormaClient = ((options: Parameters<typeof $UiAdapterRuntime.createVormaClient>[1]) => $UiAdapterRuntime.createVormaClient(clientContract, options)) as unknown as $UiAdapterBindings["createVormaClient"];"#;

pub(crate) const REACT_BINDINGS: &str = r#"import type * as $UiAdapter from "@vorma/client/react";
import * as $UiAdapterRuntime from "@vorma/client/__internal/react";
export * from "@vorma/client/react";
export type LinkProps<Pattern extends PagePattern = PagePattern> = $UiAdapter.LinkProps<$App, Pattern>;
export type UseUrlSyncOptions<Pattern extends PagePattern = PagePattern> = $UiAdapter.UseUrlSyncOptions<$App, Pattern>;
export type VormaClientOptions<Services = never, ServicesError = never> = $UiAdapter.VormaClientOptions<$App, Services, ServicesError>;
export type ViewProps<Pattern extends ViewPattern = ViewPattern, ClientOutput = $Core.NoClientLoader> = $UiAdapter.ViewProps<$App, Pattern, ClientOutput>;
export type ViewOptions<Pattern extends ViewPattern = ViewPattern> = $UiAdapter.ViewOptions<$App, Pattern>;
export type ViewDef<Pattern extends ViewPattern, ClientOutput> = $UiAdapter.ViewDef<$App, Pattern, ClientOutput>;
export type NotFoundViewProps<ClientOutput = undefined> = $UiAdapter.NotFoundViewProps<$App, ClientOutput>;
export type NotFoundViewOptions = $UiAdapter.NotFoundViewOptions<$App>;
export type NotFoundViewDef<ClientOutput = undefined> = $UiAdapter.NotFoundViewDef<$App, ClientOutput>;
type $UiAdapterBindings = $UiAdapterRuntime.UiAdapterBindings<$App>;"#;

pub(crate) const REACT_OPERATIONS: &[&str] = &[
	"createErrorView",
	"createView",
	"createNotFoundView",
	"Link",
	"useLinkState",
	"useUrlSync",
	"useVormaClient",
];

pub(crate) const EFFECT_UI_BINDINGS: &str = r#"import type * as $UiAdapter from "@vorma/client/effect-ui";
import * as $UiAdapterRuntime from "@vorma/client/__internal/effect-ui";
export * from "@vorma/client/effect-ui";
export type VormaNavigate = $UiAdapter.VormaNavigate;
export type VormaCallApiEndpoint = $UiAdapter.VormaCallApiEndpoint;
export type VormaPrefetch = $UiAdapter.VormaPrefetch;
export type VormaPreloadAssets = $UiAdapter.VormaPreloadAssets;
export type LinkProps<Pattern extends PagePattern = PagePattern> = $UiAdapter.LinkProps<$App, Pattern>;
export type LinkStateSelection = $UiAdapter.LinkStateSelection<$App>;
export type NotFoundViewDef<ClientOutput = undefined> = $UiAdapter.NotFoundViewDef<$App, ClientOutput>;
export type NotFoundViewOptions = $UiAdapter.NotFoundViewOptions<$App>;
export type NotFoundViewProps<ClientOutput = undefined> = $UiAdapter.NotFoundViewProps<$App, ClientOutput>;
export type UrlSyncSubscriptionOptions<Pattern extends PagePattern = PagePattern, Msg = never> = $UiAdapter.UrlSyncSubscriptionOptions<$App, Pattern, Msg>;
export type ViewDef<Pattern extends ViewPattern, ClientOutput> = $UiAdapter.ViewDef<$App, Pattern, ClientOutput>;
export type ViewOptions<Pattern extends ViewPattern = ViewPattern> = $UiAdapter.ViewOptions<$App, Pattern>;
export type ViewProps<Pattern extends ViewPattern = ViewPattern, ClientOutput = $Core.NoClientLoader> = $UiAdapter.ViewProps<$App, Pattern, ClientOutput>;
export type VormaClientOptions<Services = never, ServicesError = never> = $UiAdapter.VormaClientOptions<$App, Services, ServicesError>;
type $UiAdapterBindings = $UiAdapterRuntime.UiAdapterBindings<$App>;"#;

pub(crate) const EFFECT_UI_OPERATIONS: &[&str] = &[
	"VormaNavigate",
	"VormaCallApiEndpoint",
	"VormaPrefetch",
	"VormaPreloadAssets",
	"createErrorView",
	"createView",
	"createNotFoundView",
	"VormaLinkState",
	"VormaPatternMatch",
	"callApiEndpointCommand",
	"errorViewPropsSchema",
	"clientStateSubscription",
	"defaultErrorPropsSchema",
	"navigateCommand",
	"notFoundViewPropsSchema",
	"prefetchCommand",
	"preloadAssetsCommand",
	"urlSyncSubscription",
	"viewPropsSchema",
	"Link",
	"VormaClientState",
	"VormaPageState",
];

pub(crate) const CUSTOM_BINDINGS: &str = r#"import * as $UiAdapter from "@vorma/client/ui-adapter";
export type UiAdapterDefinitionOptions<Services = never, ServicesError = never, MountTarget = unknown> = $UiAdapter.UiAdapterDefinitionOptions<$App, Services, ServicesError, MountTarget>;
export const createClientDefinitionWithUiAdapter = ((input: Omit<Parameters<typeof $UiAdapter.createClientDefinitionWithUiAdapter>[0], "clientContract">) => $UiAdapter.createClientDefinitionWithUiAdapter({ clientContract, uiAdapter: input.uiAdapter, options: input.options, scheduleTask: input.scheduleTask })) as unknown as <Services = never, ServicesError = never, MountTarget = unknown>(input: UiAdapterDefinitionOptions<Services, ServicesError, MountTarget>) => VormaClientDefinition<Services, ServicesError>;"#;

pub(crate) const REFRESH_PLUGIN_NAME: &str = "vorma-refresh";
pub(crate) const REFRESH_CHUNK_NAME: &str = "refresh";
pub(crate) const REFRESH_RUNTIME_ID: &str = "vorma:refresh-runtime";
pub(crate) const REACT_REFRESH_RUNTIME: &str = "react-refresh/runtime";
pub(crate) const REACT_REFRESH_BIND: &str = "__vormaBindReactRefresh";
pub(crate) const REACT_REFRESH_REG: &str = "__vormaRefreshReg";
pub(crate) const REACT_REFRESH_SIG: &str = "__vormaRefreshSig";
pub(crate) const REFRESH_BINDING_PREFIX: &str = "__vormaRefresh";
pub(crate) const EFFECT_COMPONENT_MODULE: &str = "effect/ui/Component";
pub(crate) const EFFECT_SWAP_SYMBOL: &str = "effect/ui/hot/swap";
pub(crate) const LIVE_VIEWS_DEFINE: &str = "VORMA_LIVE_VIEW_UPDATES";
/// Export connecting a committed application view to its development components.
pub const REFRESH_COLLECTOR: &str = "__vormaRefreshFamilies";
/// Symbol used by the renderer to accept live component updates.
pub const REFRESH_HOOK: &str = "@vorma/client/refresh";

pub(crate) fn react_refresh_script() -> String {
	format!(
		r#"
import Refresh from "{REACT_REFRESH_RUNTIME}";
Refresh.injectIntoGlobalHook(globalThis);
export function {REACT_REFRESH_BIND}(meta) {{
	meta.{REACT_REFRESH_SIG} = Refresh.createSignatureFunctionForTransform;
	// OXC markers keep the bindings live through linking. The collector
	// reads them directly and only a committed frame can register them.
	meta.{REACT_REFRESH_REG} = () => {{}};
}}
globalThis[Symbol.for("{REFRESH_HOOK}")] = {{
	commit(graph, views) {{
		for (const components of graph.values()) {{
			for (const [name, component] of components) {{
				Refresh.register(component, name);
			}}
		}}
		for (const view of views) {{
			Refresh.register(view.component, "view:" + view.pattern);
			Refresh.register(view.childErrorComponent, "error:" + view.pattern);
		}}
		Refresh.performReactRefresh();
	}}
}};
"#
	)
}

pub(crate) fn effect_refresh_script() -> String {
	format!(
		r#"
import {{ isComponent }} from "{EFFECT_COMPONENT_MODULE}";

// The public Effect UI swap contract takes the first (canonical) identities
// and the next definitions. It checks live models and children before mutation.
let canonical = new Map();
let latest = new Map();
globalThis[Symbol.for("{REFRESH_HOOK}")] = {{
	commit(graph, views) {{
		const current = new Map();
		const discovered = new Set();
		function consider(key, component) {{
			if (typeof component !== "function" || !isComponent(component) || discovered.has(component)) return;
			discovered.add(component);
			current.set(key, component);
		}}
		for (const components of graph.values()) {{
			for (const [name, component] of components) consider(name, component);
		}}
		for (const view of views) consider("view:" + view.pattern, view.component);
		const changes = [];
		const next = new Map(current);
		for (const [key, component] of current) {{
			if (!canonical.has(key)) continue;
			if (latest.get(key) === component) {{
				next.set(key, canonical.get(key));
			}} else {{
				changes.push(key);
			}}
		}}
		const swap = globalThis[Symbol.for("{EFFECT_SWAP_SYMBOL}")];
		if (changes.length > 0) {{
			const before = Object.fromEntries(canonical);
			const after = Object.fromEntries(current);
			if (swap?.(before, after, changes)) {{
				for (const key of changes) next.set(key, canonical.get(key));
			}} else {{
				for (const key of changes) {{
					if (swap?.(before, after, [key])) next.set(key, canonical.get(key));
					else console.warn("Effect UI declined an incompatible component refresh", key);
				}}
			}}
		}}
		canonical = next;
		latest = current;
	}}
}};
"#
	)
}
