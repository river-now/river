//! Explicit configuration types and declarative `vorma.toml` loading for `vorma-build`.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rolldown_plugin::__inner::SharedPluginable;
use serde::Deserialize;

pub use crate::contract::DEFAULT_ASSET_URL_PREFIX;
use crate::contract::{
	BUILD_METADATA_FILE_NAME, BUILD_PUBLIC_DIR_NAME, DEFAULT_DEV_PORT, DEFAULT_DIST_DIR,
	DEV_BUILD_DIR_NAME, DEV_DIST_DIR_ENV_VAR, DEV_SERVER_PORT_ENV_VAR, DeclarationContract,
	EXPORT_CONTRACT_ARG, PROD_BUILD_DIR_NAME, RuntimeMode,
};
use crate::error::BuildError;

/// How `vorma-build` obtains the server application's declaration contract.
#[derive(Clone, Debug)]
pub enum ContractSource {
	/// Typed declaration contract produced directly in-process via
	/// `vorma::App::export_contract`.
	Inline(DeclarationContract),
	/// Compile the Cargo target in an isolated output directory. The same
	/// executable exports declarations and verifies the staged production build.
	Cargo(ServerConfig),
	/// Executable and arguments executed without a shell from `root_dir`.
	///
	/// If any element equals `"{vorma_contract_file}"`, `vorma-build` replaces that
	/// element with the temporary contract output path; otherwise `vorma-build`
	/// appends the temporary contract output path as the final argument.
	ServerCommand(Vec<String>),
}

/// How Rolldown's native OXC transformer compiles JSX in client source files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JsxMode {
	/// Automatic JSX runtime with `react/jsx-runtime` (and `react/jsx-dev-runtime` in dev).
	React,
	/// Automatic JSX runtime with an optional custom module import source.
	Automatic {
		/// Module import source for the automatic JSX runtime (for example `"preact"`).
		import_source: Option<String>,
	},
	/// Classic JSX runtime with optional custom pragma and fragment factory expressions.
	Classic {
		/// Pragma factory expression for the classic JSX runtime.
		pragma: Option<String>,
		/// Fragment factory expression for the classic JSX runtime.
		pragma_frag: Option<String>,
	},
	/// Disable JSX compilation for plain TypeScript client modules.
	None,
}

/// Production source map emission strategy for client JavaScript bundles.
///
/// Development builds always emit external `.js.map` files alongside chunks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProdSourcemapMode {
	/// Omit source maps in production (default).
	#[default]
	None,
	/// Emit external `.js.map` files alongside production chunks.
	File,
	/// Embed source maps inline as data URLs in production chunks.
	Inline,
	/// Emit external `.js.map` files into `dist/prod/sourcemaps/` without `sourceMappingURL`
	/// comments in production chunks.
	Hidden,
}

/// Static public asset source directory and published URL prefix.
#[derive(Clone, Debug)]
pub struct StaticPublicAssetsConfig {
	/// Optional directory of additional files to publish alongside the client
	/// bundles. Relative paths resolve against [`VormaBuildConfig::root_dir`].
	/// Keep build outputs outside this directory. Import URLs by name from
	/// `vorma.gen.assets.ts`, e.g. `import { "logo.svg" as logo } from "./vorma.gen.assets.ts"`.
	pub src_dir: Option<PathBuf>,
	/// Local absolute path or canonical HTTPS URL (HTTP for loopback only).
	/// End with a slash and percent-encode spaces and Unicode. For example,
	/// `"https://cdn.example.com/releases/"` serves scripts, chunks, CSS, and
	/// static assets from that origin. Serve the public directory under that
	/// path with anonymous CORS enabled. Vorma's asset layer does this
	/// automatically, including for a separate local asset server during dev.
	pub asset_base_url: String,
}

impl StaticPublicAssetsConfig {
	/// Creates a static public assets configuration for `src_dir` using
	/// [`DEFAULT_ASSET_URL_PREFIX`] (`"/_vorma/"`).
	pub fn new(src_dir: impl Into<PathBuf>) -> Self {
		Self {
			src_dir: Some(src_dir.into()),
			..Self::default()
		}
	}
}

impl Default for StaticPublicAssetsConfig {
	fn default() -> Self {
		Self {
			src_dir: None,
			asset_base_url: DEFAULT_ASSET_URL_PREFIX.to_owned(),
		}
	}
}

/// Generic external command hook executed before bundling (and re-run on watched
/// changes during `dev`).
///
/// Use this escape hatch for external tools such as `@tailwindcss/cli`, icon
/// spriters, or code generators without coupling `vorma-build` to any specific tool.
#[derive(Clone, Debug)]
pub struct CommandHook {
	/// Executable and arguments run directly without a shell.
	pub cmd: Vec<String>,
	/// Optional working directory (defaults to [`VormaBuildConfig::root_dir`]).
	pub cwd: Option<PathBuf>,
	/// Extra environment variables supplied to the command.
	pub env: BTreeMap<String, String>,
	/// Files or directories that re-trigger this hook during `dev`.
	pub watch_paths: Vec<PathBuf>,
}

/// UI adapter for the application's generated TypeScript API.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UiAdapter {
	/// Include React bindings and enable React JSX by default.
	React,
	/// Include Effect UI bindings without JSX by default.
	EffectUi,
	/// Generate the renderer-neutral API for a custom UI adapter.
	Custom,
}

/// Callback that maps each server-declared view, error-view, or not-found view
/// file path to the file bundled for this client build.
#[derive(Clone)]
pub struct ViewFileMapFn {
	mapping: ViewMapping,
}

#[derive(Clone)]
enum ViewMapping {
	Application(Arc<dyn Fn(&Path) -> PathBuf + Send + Sync>),
	Extension(String),
}

impl ViewFileMapFn {
	/// Wraps a path-mapping function or closure for [`ClientConfig::map_view_file_fn`].
	pub fn new(map_fn: impl Fn(&Path) -> PathBuf + Send + Sync + 'static) -> Self {
		Self {
			mapping: ViewMapping::Application(Arc::new(map_fn)),
		}
	}

	/// Applies this mapper to a server-declared client view path.
	pub fn map(&self, path: &Path) -> PathBuf {
		match &self.mapping {
			ViewMapping::Application(map_fn) => map_fn(path),
			ViewMapping::Extension(extension) => path.with_extension(extension),
		}
	}
}

impl fmt::Debug for ViewFileMapFn {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str("ViewFileMapFn(..)")
	}
}

/// Client bundling, JSX, CSS, and generated TypeScript configuration.
#[derive(Clone, Debug)]
pub struct ClientConfig {
	/// Browser entry module (for example `"client/main.tsx"`).
	pub entry_file: PathBuf,
	/// Vorma writes the generated client, assets, and type checks beside the entry.
	/// Include the generated directory in the application's TypeScript project.
	/// Choose another directory for read-only sources or for clients that share
	/// an entry directory. Each application needs its own generated files.
	pub tsgen_out_dir: Option<PathBuf>,
	/// Selects the typed UI adapter exports and the default JSX transform.
	pub ui_adapter: UiAdapter,
	/// Optional critical CSS entrypoint bundled and inlined into `<head>`.
	pub critical_css_file: Option<PathBuf>,
	/// Optional explicit client view mapping (`pattern -> file path`) merged
	/// with any `client_view_file` paths declared in the Rust contract.
	///
	/// Explicit entries override contract entries for the same pattern, which
	/// allows one shared Rust server to build multiple renderer clients.
	pub client_views: BTreeMap<String, PathBuf>,
	/// Maps each server-declared view, error, and not-found file on every
	/// build. Explicit per-pattern [`Self::client_views`] entries take
	/// precedence for page views.
	pub map_view_file_fn: Option<ViewFileMapFn>,
	/// Native OXC JSX mode (`React`, `Automatic`, `Classic`, or `None`).
	pub jsx_mode: Option<JsxMode>,
	/// Production source map emission mode. Development builds always emit external `.js.map`
	/// files regardless of this setting.
	pub prod_sourcemap_mode: ProdSourcemapMode,
	/// Optional ES/browser target string for OXC lowering (for example `"es2022"`).
	pub js_target: Option<String>,
	/// Compile-time constant replacements passed to Rolldown's `define`.
	pub compile_time_defines: BTreeMap<String, String>,
	/// Module specifiers that the browser host will resolve at runtime.
	/// Vorma fails the build when Rolldown reports an unresolved import.
	/// List intentional externals here or resolve them with a plugin.
	pub external_modules: Vec<String>,
	/// Optional additional Rust Rolldown plugins for advanced build customization.
	/// Output hooks can inspect the shared stylesheet loader. Vorma rejects changes
	/// to its name or bytes because rendered chunks import it by content hash.
	pub extra_rolldown_plugins: Vec<SharedPluginable>,
}

/// Action triggered by a matching [`DevOnChangeRule`] in development mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DevAction {
	/// Ask connected browsers to revalidate active route loader data without a full reload.
	RevalidateClientData,
	/// Ask connected browsers to perform a full document reload.
	HardBrowserReload,
	/// Run Cargo and start the application with the resulting executable.
	RebuildServer,
	/// Restart the existing executable without recompiling it.
	RestartServer,
}

/// File watch rule mapping glob patterns to one or more [`DevAction`] values.
#[derive(Clone, Debug)]
pub struct DevOnChangeRule {
	/// Glob patterns relative to [`VormaBuildConfig::root_dir`]. A leading `'!'`
	/// excludes matching files from earlier patterns in the same rule.
	pub triggers: Vec<String>,
	/// Actions requested when a matching file changes.
	pub actions: Vec<DevAction>,
}

/// Cargo target for declaration export, staged verification, or development.
#[derive(Clone, Debug)]
pub struct ServerConfig {
	/// Path to the application server's `Cargo.toml`, resolved relative to `root_dir`.
	pub cargo_manifest_file: PathBuf,
	/// Name of the Cargo binary target to build and run.
	pub cargo_bin: String,
	/// Extra arguments passed to `cargo build`. Vorma gives each build a private
	/// output directory inside the selected target directory and reuses Cargo's
	/// configured intermediate build directory.
	pub cargo_args: Vec<String>,
	/// Extra arguments passed to the compiled server executable when serving HTTP traffic.
	pub bin_args: Vec<String>,
	/// Arguments passed to the compiled server executable to export its
	/// declaration contract file (for example `["--export-contract"]`).
	///
	/// `vorma-build` replaces `"{vorma_contract_file}"` if present or appends the
	/// temporary contract file path as the final argument.
	pub export_contract_args: Vec<String>,
	/// First local TCP port probed when selecting a free port for the server.
	/// The runner passes the selected port to the application in `PORT`.
	pub preferred_port: u16,
	/// Extra environment variables passed to the development server process.
	///
	/// Must not set `PORT` or `__VORMA_DEV_DIST_DIR`; `vorma dev` manages both
	/// variables itself and rejects configurations that specify them here.
	pub env: BTreeMap<String, String>,
}
impl ServerConfig {
	pub(crate) fn validate(&self) -> Result<(), BuildError> {
		if self.cargo_bin.is_empty() {
			return Err(BuildError::InvalidConfig(
				"server.cargo_bin must not be empty".to_owned(),
			));
		}
		if self.cargo_manifest_file.as_os_str().is_empty() {
			return Err(BuildError::InvalidConfig(
				"server.cargo_manifest_file must not be empty".to_owned(),
			));
		}
		if self.env.contains_key(DEV_SERVER_PORT_ENV_VAR) {
			return Err(BuildError::InvalidConfig(format!(
				"server.env must not set {DEV_SERVER_PORT_ENV_VAR}; vorma dev sets {DEV_SERVER_PORT_ENV_VAR} from server.preferred_port"
			)));
		}
		if self.env.contains_key(DEV_DIST_DIR_ENV_VAR) {
			return Err(BuildError::InvalidConfig(format!(
				"server.env must not set {DEV_DIST_DIR_ENV_VAR}; vorma dev sets {DEV_DIST_DIR_ENV_VAR} from dist_dir"
			)));
		}
		Ok(())
	}
}

/// Development orchestration settings used by [`crate::dev`].
#[derive(Clone, Debug)]
pub struct DevConfig {
	/// When this file changes, the runner rereads all TOML settings. It keeps
	/// the Rust view mapper and Rolldown plugins. The running development
	/// server supplies the contract. Use None for in-memory configuration.
	pub config_file: Option<PathBuf>,
	/// Re-evaluate changed view modules and their dependencies. Enable only
	/// when this cannot repeat persistent effects outside component lifetimes.
	/// React requires JSX transformation and the react-refresh development
	/// dependency. Custom adapters require full reloads. Compatible
	/// React and Effect UI components retain state. Incompatible components
	/// remount. Changes to the application entry or boot contract reload.
	pub live_view_updates: bool,
	/// Rust server compilation and supervision settings.
	pub server: ServerConfig,
	/// Optional extra file-change rules for non-Rust, non-client assets read at runtime.
	pub on_change: Vec<DevOnChangeRule>,
}

/// Top-level explicit configuration for `vorma-build`.
#[derive(Clone, Debug)]
pub struct VormaBuildConfig {
	/// The build resolves relative paths against this existing directory.
	pub root_dir: PathBuf,
	/// Directory containing `prod/` and `dev/` build outputs.
	pub dist_dir: PathBuf,
	/// Static public asset source directory and published URL prefix.
	pub static_public_assets: StaticPublicAssetsConfig,
	/// How the build reads the Rust application's declaration contract.
	pub contract: ContractSource,
	/// Optional server command executed to verify the staged production build
	/// before promoting it into `<dist_dir>/prod`.
	///
	/// `vorma-build` replaces `"{vorma_build_dir}"` if present or appends the staged
	/// build directory path as the final argument.
	pub verify_server_cmd: Option<Vec<String>>,
	/// Client entry, views, JSX, CSS, and TypeScript generation settings.
	pub client: ClientConfig,
	/// Generic external command hooks executed before each build.
	pub pre_build_hooks: Vec<CommandHook>,
	/// Development server and watch settings (required only for [`crate::dev`]).
	pub dev: Option<DevConfig>,
}

/// The adapters that have a state-preserving development runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefreshRenderer {
	React,
	EffectUi,
}

/// Validated asset layout and development settings derived from [`VormaBuildConfig`].
#[derive(Clone, Debug)]
pub(crate) struct ResolvedLayout {
	pub(crate) refresh_renderer: Option<RefreshRenderer>,
	pub(crate) root_dir: PathBuf,
	pub(crate) dist_dir: PathBuf,
	pub(crate) build_dir: PathBuf,
	pub(crate) public_dir: PathBuf,
	pub(crate) metadata_path: PathBuf,
	pub(crate) static_public_assets_src_dir: Option<PathBuf>,
	pub(crate) asset_base_url: String,
	pub(crate) entry_file: PathBuf,
	pub(crate) client_module_out_file: PathBuf,
	pub(crate) critical_css_file: Option<PathBuf>,
	pub(crate) dev_config_file: Option<PathBuf>,
}

impl ClientConfig {
	/// An explicit transform supports custom JSX runtimes independently of the UI adapter.
	pub fn resolved_jsx_mode(&self) -> &JsxMode {
		self.jsx_mode.as_ref().unwrap_or(match self.ui_adapter {
			UiAdapter::React => &JsxMode::React,
			UiAdapter::EffectUi | UiAdapter::Custom => &JsxMode::None,
		})
	}
}

impl VormaBuildConfig {
	/// Reads the standard configuration in the selected directory without searching ancestors.
	pub fn from_dir(dir: impl AsRef<Path>) -> Result<Self, BuildError> {
		let dir = dir.as_ref();
		if dir.as_os_str().is_empty() {
			return Err(BuildError::InvalidConfig(
				"Vorma configuration directory path must not be empty".to_owned(),
			));
		}
		Self::from_toml_file(dir.join(crate::contract::BUILD_CONFIG_FILE))
	}

	/// Loads the standard configuration with a contract supplied by the application.
	pub fn from_dir_with_contract(
		dir: impl AsRef<Path>,
		contract: ContractSource,
	) -> Result<Self, BuildError> {
		let dir = dir.as_ref();
		if dir.as_os_str().is_empty() {
			return Err(BuildError::InvalidConfig(
				"Vorma configuration directory path must not be empty".to_owned(),
			));
		}
		Self::from_toml_file_with_contract(dir.join(crate::contract::BUILD_CONFIG_FILE), contract)
	}

	/// Replaces [`VormaBuildConfig::contract`] with an in-process typed
	/// declaration contract (for example from `vorma::App::export_contract`).
	pub fn with_inline_contract(mut self, contract: DeclarationContract) -> Self {
		self.contract = ContractSource::Inline(contract);
		self
	}

	/// Parses declarative `vorma.toml` text using `default_root_dir` as the base
	/// directory unless the TOML document specifies `root_dir`.
	pub fn from_toml_str(
		toml_str: &str,
		default_root_dir: impl Into<PathBuf>,
	) -> Result<Self, BuildError> {
		Self::from_toml_str_inner(toml_str, default_root_dir.into(), None)
	}

	/// Reads and parses a declarative `vorma.toml` file from disk, resolving
	/// relative paths against the directory that contains the TOML file unless
	/// the file overrides `root_dir`.
	pub fn from_toml_file(path: impl AsRef<Path>) -> Result<Self, BuildError> {
		Self::from_toml_file_inner(path.as_ref(), None)
	}

	/// Reads and parses a declarative `vorma.toml` file from disk and attaches
	/// an explicit [`ContractSource`] (such as `ContractSource::Inline`
	/// linked directly from the application's Rust route declarations).
	pub fn from_toml_file_with_contract(
		path: impl AsRef<Path>,
		contract: ContractSource,
	) -> Result<Self, BuildError> {
		Self::from_toml_file_inner(path.as_ref(), Some(contract))
	}

	fn from_toml_file_inner(
		path: &Path,
		override_contract: Option<ContractSource>,
	) -> Result<Self, BuildError> {
		let raw = fs::read_to_string(path).map_err(|err| BuildError::io(path, err))?;
		let base_dir = path
			.parent()
			.filter(|parent| !parent.as_os_str().is_empty())
			.unwrap_or_else(|| Path::new("."))
			.to_path_buf();
		let mut config = Self::from_toml_str_inner(&raw, base_dir, override_contract).map_err(
			|err| match err {
				BuildError::InvalidConfig(msg) => {
					BuildError::InvalidConfig(format!("{}: {msg}", path.display()))
				}
				other => other,
			},
		)?;
		if let Some(dev) = &mut config.dev {
			dev.config_file =
				Some(std::path::absolute(path).map_err(|err| BuildError::io(path, err))?);
		}
		Ok(config)
	}

	fn from_toml_str_inner(
		toml_str: &str,
		default_root_dir: PathBuf,
		override_contract: Option<ContractSource>,
	) -> Result<Self, BuildError> {
		let (doc, root_dir, contract, server) =
			TomlConfigDoc::parse(toml_str, default_root_dir, override_contract)?;
		let client = doc
			.client
			.ok_or_else(|| BuildError::InvalidConfig("browser commands require [client]".into()))?;
		let map_view_file_fn = client
			.view_extension
			.map(|extension| {
				if extension.is_empty() || !extension.bytes().all(|b| b.is_ascii_alphanumeric()) {
					return Err(BuildError::InvalidConfig(
						"client.view_extension requires a file extension without a dot".into(),
					));
				}
				Ok(ViewFileMapFn {
					mapping: ViewMapping::Extension(extension),
				})
			})
			.transpose()?;
		let jsx_mode = client.jsx_mode.map(|mode| match mode {
			TomlJsx::Short(TomlShortJsx::React) => JsxMode::React,
			TomlJsx::Short(TomlShortJsx::None) => JsxMode::None,
			TomlJsx::Custom(TomlCustomJsx::Automatic { import_source }) => {
				JsxMode::Automatic { import_source }
			}
			TomlJsx::Custom(TomlCustomJsx::Classic {
				pragma,
				pragma_frag,
			}) => JsxMode::Classic {
				pragma,
				pragma_frag,
			},
		});
		let prod_sourcemap_mode = client.prod_sourcemap_mode.unwrap_or_default();
		if doc.dev.is_some() && server.is_none() {
			return Err(BuildError::InvalidConfig(
				"[dev] requires a [server] Cargo target".into(),
			));
		}
		let dev_doc = doc.dev.unwrap_or_default();
		let dev = server.map(|server| DevConfig {
			config_file: None,
			live_view_updates: dev_doc.live_view_updates,
			server,
			on_change: dev_doc
				.on_change
				.into_iter()
				.map(|rule| DevOnChangeRule {
					triggers: rule.triggers,
					actions: rule.actions,
				})
				.collect(),
		});

		Ok(Self {
			root_dir,
			dist_dir: doc
				.dist_dir
				.unwrap_or_else(|| PathBuf::from(DEFAULT_DIST_DIR)),
			static_public_assets: StaticPublicAssetsConfig {
				src_dir: doc.static_public_assets.src_dir,
				asset_base_url: doc
					.static_public_assets
					.asset_base_url
					.unwrap_or_else(|| DEFAULT_ASSET_URL_PREFIX.to_owned()),
			},
			contract,
			verify_server_cmd: doc.verify_server_cmd,
			client: ClientConfig {
				entry_file: client.entry_file,
				tsgen_out_dir: client.tsgen_out_dir,
				ui_adapter: client.ui_adapter,
				critical_css_file: client.critical_css_file,
				client_views: client.client_views,
				map_view_file_fn,
				jsx_mode,
				prod_sourcemap_mode,
				js_target: client.js_target,
				compile_time_defines: client.compile_time_defines,
				external_modules: client.external_modules,
				extra_rolldown_plugins: Vec::new(),
			},
			pre_build_hooks: doc
				.pre_build_hooks
				.into_iter()
				.map(|hook| CommandHook {
					cmd: hook.cmd,
					cwd: hook.cwd,
					env: hook.env,
					watch_paths: hook.watch_paths,
				})
				.collect(),
			dev,
		})
	}

	pub(crate) fn reload_dev_file(&self, file: &Path) -> Result<Self, BuildError> {
		let mut next = match &self.contract {
			ContractSource::Cargo(_) => Self::from_toml_file(file)?,
			other => Self::from_toml_file_with_contract(file, other.clone())?,
		};
		if matches!(
			&self.client.map_view_file_fn,
			Some(ViewFileMapFn {
				mapping: ViewMapping::Application(_)
			})
		) {
			next.client.map_view_file_fn = self.client.map_view_file_fn.clone();
		}
		next.client
			.extra_rolldown_plugins
			.clone_from(&self.client.extra_rolldown_plugins);
		Ok(next)
	}

	/// Resolves and validates configured paths for the given [`RuntimeMode`].
	///
	/// Pure path resolution does not require `entry_file` or `critical_css_file`
	/// to exist on disk so that `pre_build_hooks` can generate them first. Callers
	/// verify existence via [`ResolvedLayout::verify_entry_file_exists`] or
	/// [`ResolvedLayout::verify_client_inputs_exist`] after hooks run.
	pub(crate) fn resolve_layout(&self, mode: RuntimeMode) -> Result<ResolvedLayout, BuildError> {
		if self.root_dir.as_os_str().is_empty() {
			return Err(BuildError::InvalidConfig(
				"root_dir must not be empty".to_owned(),
			));
		}
		for (name, path) in [
			("dist_dir", Some(&self.dist_dir)),
			(
				"static_public_assets.src_dir",
				self.static_public_assets.src_dir.as_ref(),
			),
			("client.entry_file", Some(&self.client.entry_file)),
			("client.tsgen_out_dir", self.client.tsgen_out_dir.as_ref()),
			(
				"client.critical_css_file",
				self.client.critical_css_file.as_ref(),
			),
		] {
			if path.is_some_and(|path| path.as_os_str().is_empty()) {
				return Err(BuildError::InvalidConfig(format!(
					"{name} must not be empty"
				)));
			}
		}
		let root_dir = fs::canonicalize(&self.root_dir)
			.map_err(|error| BuildError::io(&self.root_dir, error))?;
		if !fs::metadata(&root_dir)
			.map_err(|error| BuildError::io(&root_dir, error))?
			.is_dir()
		{
			return Err(BuildError::InvalidConfig(format!(
				"root_dir must be a directory: {}",
				root_dir.display()
			)));
		}
		let resolve_path_fn = |path: &Path| normalize_lexical_path(&root_dir.join(path));
		let dist_dir = resolve_path_fn(&self.dist_dir);
		let static_src = self
			.static_public_assets
			.src_dir
			.as_deref()
			.map(resolve_path_fn);
		let entry_file = resolve_path_fn(&self.client.entry_file);
		let tsgen_out_dir = match &self.client.tsgen_out_dir {
			Some(dir) => resolve_path_fn(dir),
			None => entry_file
				.parent()
				.ok_or_else(|| {
					BuildError::InvalidConfig("client.entry_file must name a file".into())
				})?
				.to_owned(),
		};
		let client_module_out_file = tsgen_out_dir.join(crate::contract::CLIENT_MODULE_FILE_NAME);
		let critical_css_file = self
			.client
			.critical_css_file
			.as_deref()
			.map(resolve_path_fn);

		let prefix = &self.static_public_assets.asset_base_url;
		if crate::contract::AssetBase::parse(prefix).is_none() {
			return Err(BuildError::InvalidConfig(String::from(
				"static_public_assets.asset_base_url requires an absolute path or canonical HTTPS URL (loopback HTTP allowed) ending with a slash, with no dot segments, query, credentials, or fragment",
			)));
		}

		for (pattern, path) in &self.client.client_views {
			if path.as_os_str().is_empty() {
				return Err(BuildError::InvalidConfig(format!(
					"client.client_views path for {pattern:?} must not be empty"
				)));
			}
		}
		let check_command = |name: &str, cmd: &[String]| {
			if cmd.first().is_none_or(String::is_empty) {
				return Err(BuildError::InvalidConfig(format!(
					"{name} must contain a non-empty executable"
				)));
			}
			Ok(())
		};
		if let ContractSource::Cargo(server) = &self.contract {
			server.validate()?;
		}
		if let ContractSource::ServerCommand(cmd) = &self.contract {
			check_command("contract.server_cmd", cmd)?;
		}
		if let Some(cmd) = &self.verify_server_cmd {
			check_command("verify_server_cmd", cmd)?;
		}
		for hook in &self.pre_build_hooks {
			check_command("pre_build_hooks command", &hook.cmd)?;
			if hook
				.watch_paths
				.iter()
				.any(|path| path.as_os_str().is_empty())
			{
				return Err(BuildError::InvalidConfig(
					"pre_build_hooks watch_paths must not contain an empty path".to_owned(),
				));
			}
			if hook
				.cwd
				.as_ref()
				.is_some_and(|path| path.as_os_str().is_empty())
			{
				return Err(BuildError::InvalidConfig(
					"pre_build_hooks cwd must not be empty".to_owned(),
				));
			}
		}
		if let Some(dev) = &self.dev {
			dev.server.validate()?;
			for rule in &dev.on_change {
				if rule.actions.is_empty() {
					return Err(BuildError::InvalidConfig(
						"dev.on_change rule must declare at least one action".to_owned(),
					));
				}
				if rule.triggers.is_empty() {
					return Err(BuildError::InvalidConfig(
						"dev.on_change rule must declare at least one trigger pattern".to_owned(),
					));
				}
				let mut has_positive = false;
				for trigger in &rule.triggers {
					if trigger.is_empty() || trigger == "!" || trigger == "/" {
						return Err(BuildError::InvalidConfig(format!(
							"invalid dev.on_change trigger pattern: {trigger:?}"
						)));
					}
					if !trigger.starts_with('!') {
						has_positive = true;
					}
				}
				if !has_positive {
					return Err(BuildError::InvalidConfig(
						"dev.on_change rule must contain at least one non-exclusion trigger pattern"
							.to_owned(),
					));
				}
			}
		}

		let dev_config_file = if let Some(dev) = &self.dev {
			if let Some(config_file) = &dev.config_file {
				if config_file.as_os_str().is_empty() {
					return Err(BuildError::InvalidConfig(
						"dev.config_file must not be empty".to_owned(),
					));
				}
				Some(resolve_path_fn(config_file))
			} else {
				None
			}
		} else {
			None
		};

		let build_dir_name = match mode {
			RuntimeMode::Prod => PROD_BUILD_DIR_NAME,
			RuntimeMode::Dev => DEV_BUILD_DIR_NAME,
		};
		let build_dir = dist_dir.join(build_dir_name);
		let public_dir = build_dir.join(BUILD_PUBLIC_DIR_NAME);
		let metadata_path = build_dir.join(BUILD_METADATA_FILE_NAME);

		let refresh_renderer =
			if mode == RuntimeMode::Dev
				&& self.dev.as_ref().is_some_and(|dev| dev.live_view_updates)
			{
				match (self.client.ui_adapter, self.client.resolved_jsx_mode()) {
					(UiAdapter::React, JsxMode::None) => return Err(BuildError::InvalidConfig(
						"live_view_updates requires JSX transformation for React hook signatures"
							.into(),
					)),
					(UiAdapter::React, _) => Some(RefreshRenderer::React),
					(UiAdapter::EffectUi, _) => Some(RefreshRenderer::EffectUi),
					(UiAdapter::Custom, _) => {
						return Err(BuildError::InvalidConfig(
							"live_view_updates requires an adapter with a refresh runtime".into(),
						));
					}
				}
			} else {
				None
			};
		let layout = ResolvedLayout {
			refresh_renderer,
			root_dir,
			dist_dir,
			build_dir,
			public_dir,
			metadata_path,
			static_public_assets_src_dir: static_src,
			asset_base_url: prefix.clone(),
			entry_file,
			client_module_out_file,
			critical_css_file,
			dev_config_file,
		};
		layout.verify_separation()?;
		Ok(layout)
	}
}

pub(crate) struct AssetBoundary {
	pub(crate) root_dir: PathBuf,
	pub(crate) dist_dir: PathBuf,
	pub(crate) client_module_out_file: PathBuf,
	pub(crate) asset_module_out_file: PathBuf,
	pub(crate) check_module_out_file: PathBuf,
	pub(crate) critical_css_file: Option<PathBuf>,
}

impl AssetBoundary {
	pub(crate) fn verify_asset_path(&self, src: &Path) -> Result<(), BuildError> {
		if self.dist_dir.starts_with(src) || src.starts_with(&self.dist_dir) {
			return Err(BuildError::InvalidConfig(format!(
				"static_public_assets.src_dir ({}) overlaps Vorma build outputs in dist_dir ({})",
				src.display(),
				self.dist_dir.display()
			)));
		}
		for (name, path) in [
			(
				"generated client module in client.tsgen_out_dir",
				Some(&self.client_module_out_file),
			),
			(
				"generated asset module in client.tsgen_out_dir",
				Some(&self.asset_module_out_file),
			),
			(
				"generated type checks in client.tsgen_out_dir",
				Some(&self.check_module_out_file),
			),
			("client.critical_css_file", self.critical_css_file.as_ref()),
		] {
			if let Some(path) = path
				&& path.starts_with(src)
			{
				return Err(BuildError::InvalidConfig(format!(
					"{name} at {} must not be inside static_public_assets.src_dir ({})",
					path.display(),
					src.display()
				)));
			}
		}
		Ok(())
	}
}

impl ResolvedLayout {
	pub(crate) fn resolve_path(&self, path: &Path) -> PathBuf {
		normalize_lexical_path(&self.root_dir.join(path))
	}

	// A hook can change a directory or symlink before generation. Check both the
	// configured path and its target because atomic writes replace the final link.
	fn verify_separation(&self) -> Result<(), BuildError> {
		let asset_module_out_file = crate::tsgen::asset_module_path(&self.client_module_out_file);
		let check_module_out_file = crate::tsgen::check_module_path(&self.client_module_out_file);
		for output in [
			&self.client_module_out_file,
			&asset_module_out_file,
			&check_module_out_file,
		] {
			match fs::symlink_metadata(output) {
				Ok(meta) if !meta.is_file() => {
					return Err(BuildError::InvalidConfig(format!(
						"generated output {} must be a regular file",
						output.display()
					)));
				}
				Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
					return Err(BuildError::io(output, err));
				}
				_ => {}
			}
		}
		if let Some(src) = &self.static_public_assets_src_dir {
			AssetBoundary {
				root_dir: self.root_dir.clone(),
				dist_dir: self.dist_dir.clone(),
				client_module_out_file: self.client_module_out_file.clone(),
				asset_module_out_file: asset_module_out_file.clone(),
				check_module_out_file: check_module_out_file.clone(),
				critical_css_file: self.critical_css_file.clone(),
			}
			.verify_asset_path(src)?;
		}
		let boundary = self.asset_boundary()?;
		for (label, lexical, resolved) in [
			(
				"generated client module",
				&self.client_module_out_file,
				&boundary.client_module_out_file,
			),
			(
				"generated type checks",
				&check_module_out_file,
				&boundary.check_module_out_file,
			),
			(
				"generated asset module",
				&asset_module_out_file,
				&boundary.asset_module_out_file,
			),
		] {
			if lexical.starts_with(&self.dist_dir) || resolved.starts_with(&boundary.dist_dir) {
				return Err(BuildError::InvalidConfig(format!(
					"{label} in client.tsgen_out_dir at {} must not be inside dist_dir ({})",
					lexical.display(),
					self.dist_dir.display()
				)));
			}
		}
		if let Some(src) = &self.static_public_assets_src_dir {
			boundary.verify_asset_path(&resolve_existing_prefix(src)?)?;
		}
		Ok(())
	}

	pub(crate) fn asset_boundary(&self) -> Result<AssetBoundary, BuildError> {
		let asset_module_out_file = crate::tsgen::asset_module_path(&self.client_module_out_file);
		Ok(AssetBoundary {
			root_dir: self.root_dir.clone(),
			dist_dir: resolve_existing_prefix(&self.dist_dir)?,
			client_module_out_file: resolve_existing_prefix(&self.client_module_out_file)?,
			asset_module_out_file: resolve_existing_prefix(&asset_module_out_file)?,
			check_module_out_file: resolve_existing_prefix(&crate::tsgen::check_module_path(
				&self.client_module_out_file,
			))?,
			critical_css_file: self
				.critical_css_file
				.as_deref()
				.map(resolve_existing_prefix)
				.transpose()?,
		})
	}

	pub(crate) fn verify_entry_file_exists(&self) -> Result<(), BuildError> {
		self.verify_separation()?;
		if !self.entry_file.is_file() {
			return Err(BuildError::InvalidConfig(format!(
				"client.entry_file does not exist: {}",
				self.entry_file.display()
			)));
		}
		Ok(())
	}

	pub(crate) fn verify_critical_css_exists(&self) -> Result<(), BuildError> {
		if let Some(critical) = &self.critical_css_file
			&& !critical.is_file()
		{
			return Err(BuildError::InvalidConfig(format!(
				"client.critical_css_file does not exist: {}",
				critical.display()
			)));
		}
		Ok(())
	}

	pub(crate) fn verify_client_inputs_exist(&self) -> Result<(), BuildError> {
		self.verify_entry_file_exists()?;
		self.verify_critical_css_exists()
	}
}

pub(crate) fn normalize_lexical_path(path: &Path) -> PathBuf {
	use std::path::Component;

	let mut normalized = PathBuf::new();
	for component in path.components() {
		match component {
			Component::CurDir => {}
			Component::ParentDir => match normalized.components().next_back() {
				Some(Component::Normal(_)) => {
					normalized.pop();
				}
				Some(Component::RootDir | Component::Prefix(_)) => {}
				Some(Component::ParentDir | Component::CurDir) | None => {
					normalized.push(component.as_os_str());
				}
			},
			other => normalized.push(other.as_os_str()),
		}
	}
	normalized
}

fn resolve_existing_prefix(path: &Path) -> Result<PathBuf, BuildError> {
	for ancestor in path.ancestors() {
		match fs::symlink_metadata(ancestor) {
			Ok(_) => {
				let resolved =
					fs::canonicalize(ancestor).map_err(|err| BuildError::io(ancestor, err))?;
				let suffix = path
					.strip_prefix(ancestor)
					.expect("ancestor is a path prefix");
				return Ok(resolved.join(suffix));
			}
			Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
			Err(err) => return Err(BuildError::io(ancestor, err)),
		}
	}
	Err(BuildError::InvalidConfig(format!(
		"cannot resolve {}",
		path.display()
	)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlConfigDoc {
	server: Option<TomlServer>,
	api: Option<TomlApi>,
	root_dir: Option<PathBuf>,
	dist_dir: Option<PathBuf>,
	#[serde(default)]
	static_public_assets: TomlStaticPublicAssets,
	contract: Option<TomlContract>,
	verify_server_cmd: Option<Vec<String>>,
	client: Option<TomlClient>,
	#[serde(default)]
	pre_build_hooks: Vec<TomlCommandHook>,
	dev: Option<TomlDev>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlStaticPublicAssets {
	src_dir: Option<PathBuf>,
	asset_base_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlContract {
	server_cmd: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum TomlShortJsx {
	React,
	None,
}

#[derive(Deserialize)]
#[serde(tag = "runtime", rename_all = "kebab-case", deny_unknown_fields)]
enum TomlCustomJsx {
	Automatic {
		import_source: Option<String>,
	},
	Classic {
		pragma: Option<String>,
		pragma_frag: Option<String>,
	},
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TomlJsx {
	Short(TomlShortJsx),
	Custom(TomlCustomJsx),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlClient {
	view_extension: Option<String>,
	entry_file: PathBuf,
	tsgen_out_dir: Option<PathBuf>,
	ui_adapter: UiAdapter,
	critical_css_file: Option<PathBuf>,
	#[serde(default)]
	client_views: BTreeMap<String, PathBuf>,
	jsx_mode: Option<TomlJsx>,
	prod_sourcemap_mode: Option<ProdSourcemapMode>,
	js_target: Option<String>,
	#[serde(default)]
	compile_time_defines: BTreeMap<String, String>,
	#[serde(default)]
	external_modules: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlCommandHook {
	cmd: Vec<String>,
	cwd: Option<PathBuf>,
	#[serde(default)]
	env: BTreeMap<String, String>,
	#[serde(default)]
	watch_paths: Vec<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlApi {
	tsgen_out_dir: PathBuf,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlDev {
	#[serde(default)]
	live_view_updates: bool,
	#[serde(default)]
	on_change: Vec<TomlDevOnChangeRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlServer {
	cargo_manifest_file: Option<PathBuf>,
	cargo_bin: String,
	#[serde(default)]
	cargo_args: Vec<String>,
	#[serde(default)]
	bin_args: Vec<String>,
	export_contract_args: Option<Vec<String>>,
	preferred_port: Option<u16>,
	#[serde(default)]
	env: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlDevOnChangeRule {
	triggers: Vec<String>,
	actions: Vec<DevAction>,
}

impl TomlConfigDoc {
	fn parse(
		raw: &str,
		base: PathBuf,
		override_contract: Option<ContractSource>,
	) -> Result<(Self, PathBuf, ContractSource, Option<ServerConfig>), BuildError> {
		let mut doc: Self = toml::from_str(raw).map_err(|error| {
			BuildError::InvalidConfig(format!("failed to parse Vorma configuration: {error}"))
		})?;
		let root_dir = match doc.root_dir.take() {
			Some(path) if path.as_os_str().is_empty() => {
				return Err(BuildError::InvalidConfig(
					"root_dir must not be empty".into(),
				));
			}
			Some(path) => base.join(path),
			None => base,
		};
		let server = doc.server.take().map(|server| ServerConfig {
			cargo_manifest_file: server
				.cargo_manifest_file
				.unwrap_or_else(|| PathBuf::from(crate::contract::CARGO_MANIFEST_FILE)),
			cargo_bin: server.cargo_bin,
			cargo_args: server.cargo_args,
			bin_args: server.bin_args,
			export_contract_args: server
				.export_contract_args
				.unwrap_or_else(|| vec![EXPORT_CONTRACT_ARG.to_owned()]),
			preferred_port: server.preferred_port.unwrap_or(DEFAULT_DEV_PORT),
			env: server.env,
		});
		let contract = match (override_contract, server.as_ref(), doc.contract.take()) {
			(Some(source), _, _) => source,
			(None, Some(server), None) => ContractSource::Cargo(server.clone()),
			(None, None, Some(command)) => ContractSource::ServerCommand(command.server_cmd),
			(None, None, None) => {
				return Err(BuildError::InvalidConfig(
					"define the Cargo target in [server] or specify [contract] with server_cmd"
						.into(),
				));
			}
			(None, Some(_), Some(_)) => {
				return Err(BuildError::InvalidConfig(
					"choose either [server] or [contract] as the declaration source".into(),
				));
			}
		};
		Ok((doc, root_dir, contract, server))
	}
}

impl crate::ApiTypescriptConfig {
	/// Reads a standalone API generator configuration. With no browser
	/// client, set `api.tsgen_out_dir` beside the server declaration.
	pub fn from_toml_file(path: impl AsRef<Path>) -> Result<Self, BuildError> {
		let path = path.as_ref();
		let raw = fs::read_to_string(path).map_err(|error| BuildError::io(path, error))?;
		let base = path
			.parent()
			.filter(|parent| !parent.as_os_str().is_empty())
			.unwrap_or(Path::new("."))
			.to_path_buf();
		let (doc, root_dir, contract, _) = TomlConfigDoc::parse(&raw, base, None)?;
		let tsgen_out_dir = match (doc.api, doc.client) {
			(Some(api), _) => api.tsgen_out_dir,
			(None, Some(client)) => client.tsgen_out_dir.unwrap_or_else(|| {
				client
					.entry_file
					.parent()
					.filter(|parent| !parent.as_os_str().is_empty())
					.unwrap_or(Path::new("."))
					.to_path_buf()
			}),
			_ => {
				return Err(BuildError::InvalidConfig(
					"standalone API generation requires api.tsgen_out_dir".into(),
				));
			}
		};
		Ok(Self {
			root_dir,
			contract,
			tsgen_out_dir,
		})
	}
}
