//! Explicit configuration types and declarative `vorma.toml` loading for `vorma-build`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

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
	pub src_dir: Option<PathBuf>,
	/// Absolute URL path for local assets, such as `"/static/"`. Start with
	/// one slash, end with a slash, and percent-encode spaces and Unicode text.
	pub serve_url_path_prefix: String,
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
			serve_url_path_prefix: DEFAULT_ASSET_URL_PREFIX.to_owned(),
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

/// Client bundling, JSX, CSS, and generated TypeScript configuration.
#[derive(Clone, Debug)]
pub struct ClientConfig {
	/// Browser entry module (for example `"client/main.tsx"`).
	pub entry_file: PathBuf,
	/// Destination path for generated TypeScript contracts (for example
	/// `"client/vorma.gen.ts"`). Must not lie inside `dist_dir` or
	/// `static_public_assets.src_dir`.
	pub ts_gen_out_file: PathBuf,
	/// Optional critical CSS entrypoint bundled and inlined into `<head>`.
	pub critical_css_file: Option<PathBuf>,
	/// Optional explicit client view mapping (`pattern -> file path`) merged
	/// with any `client_view_file` paths declared in the Rust contract.
	///
	/// Explicit entries override contract entries for the same pattern, which
	/// allows one shared Rust server to build multiple renderer clients.
	pub client_views: BTreeMap<String, PathBuf>,
	/// Native OXC JSX mode (`React`, `Automatic`, `Classic`, or `None`).
	pub jsx: JsxMode,
	/// Production source map emission mode. Development builds always emit external `.js.map`
	/// files regardless of this setting.
	pub prod_sourcemap: ProdSourcemapMode,
	/// Optional ES/browser target string for OXC lowering (for example `"es2022"`).
	pub target: Option<String>,
	/// Compile-time constant replacements passed to Rolldown's `define`.
	pub define: BTreeMap<String, String>,
	/// Module specifiers treated as external by Rolldown.
	pub external: Vec<String>,
	/// Optional additional Rust Rolldown plugins for advanced build customization.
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
	/// Rebuild and restart the application's Rust server process.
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

/// Development server compilation and supervision settings.
#[derive(Clone, Debug)]
pub struct DevServerConfig {
	/// Path to the application server's `Cargo.toml`, resolved relative to `root_dir`.
	pub cargo_manifest_file: PathBuf,
	/// Name of the Cargo binary target to build and run.
	pub cargo_bin: String,
	/// Extra arguments passed to `cargo build`.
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

/// Development orchestration settings used by [`crate::dev`].
#[derive(Clone, Debug)]
pub struct DevConfig {
	/// Rust server compilation and supervision settings.
	pub server: DevServerConfig,
	/// Optional extra file-change rules for non-Rust, non-client assets read at runtime.
	pub on_change: Vec<DevOnChangeRule>,
}

/// Top-level explicit configuration for `vorma-build`.
#[derive(Clone, Debug)]
pub struct VormaBuildConfig {
	/// Base directory against which every relative path in this configuration resolves.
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

/// Validated absolute paths derived from [`VormaBuildConfig`].
#[derive(Clone, Debug)]
pub(crate) struct ResolvedLayout {
	pub(crate) root_dir: PathBuf,
	pub(crate) dist_dir: PathBuf,
	pub(crate) build_dir: PathBuf,
	pub(crate) public_dir: PathBuf,
	pub(crate) metadata_path: PathBuf,
	pub(crate) static_public_assets_src_dir: Option<PathBuf>,
	pub(crate) serve_url_path_prefix: String,
	pub(crate) entry_file: PathBuf,
	pub(crate) ts_gen_out_file: PathBuf,
	pub(crate) critical_css_file: Option<PathBuf>,
}

impl VormaBuildConfig {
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
		Self::from_toml_str_inner(&raw, base_dir, override_contract)
	}

	fn from_toml_str_inner(
		toml_str: &str,
		default_root_dir: PathBuf,
		override_contract: Option<ContractSource>,
	) -> Result<Self, BuildError> {
		let doc: TomlConfigDoc = toml::from_str(toml_str).map_err(|err| {
			BuildError::InvalidConfig(format!("failed to parse vorma.toml: {err}"))
		})?;
		let root_dir = match doc.root_dir {
			Some(dir) => resolve_path(&default_root_dir, &dir),
			None => default_root_dir,
		};
		let contract = match override_contract {
			Some(source) => source,
			None => {
				let Some(contract_doc) = doc.contract else {
					return Err(BuildError::InvalidConfig(
						"vorma.toml must define [contract] with server_cmd unless a ContractSource is supplied in Rust"
							.to_owned(),
					));
				};
				ContractSource::ServerCommand(contract_doc.server_cmd)
			}
		};
		let jsx = match doc.client.jsx {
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
		};
		let prod_sourcemap = doc.client.prod_sourcemap.unwrap_or_default();
		let dev = doc.dev.map(|dev_doc| DevConfig {
			server: DevServerConfig {
				cargo_manifest_file: dev_doc.server.cargo_manifest_file,
				cargo_bin: dev_doc.server.cargo_bin,
				cargo_args: dev_doc.server.cargo_args,
				bin_args: dev_doc.server.bin_args,
				export_contract_args: dev_doc
					.server
					.export_contract_args
					.unwrap_or_else(|| vec![EXPORT_CONTRACT_ARG.to_owned()]),
				preferred_port: dev_doc.server.preferred_port.unwrap_or(DEFAULT_DEV_PORT),
				env: dev_doc.server.env,
			},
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
				serve_url_path_prefix: doc
					.static_public_assets
					.serve_url_path_prefix
					.unwrap_or_else(|| DEFAULT_ASSET_URL_PREFIX.to_owned()),
			},
			contract,
			verify_server_cmd: doc.verify_server_cmd,
			client: ClientConfig {
				entry_file: doc.client.entry_file,
				ts_gen_out_file: doc.client.ts_gen_out_file,
				critical_css_file: doc.client.critical_css_file,
				client_views: doc.client.client_views,
				jsx,
				prod_sourcemap,
				target: doc.client.target,
				define: doc.client.define,
				external: doc.client.external,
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

	/// Resolves and validates configured paths for the given [`RuntimeMode`].
	///
	/// Pure path resolution does not require `entry_file` or `critical_css_file`
	/// to exist on disk yet so `pre_build_hooks` can generate them first; callers
	/// verify existence via [`ResolvedLayout::verify_entry_file_exists`] or
	/// [`ResolvedLayout::verify_client_inputs_exist`] after hooks run.
	pub(crate) fn resolve_layout(&self, mode: RuntimeMode) -> Result<ResolvedLayout, BuildError> {
		if self.root_dir.as_os_str().is_empty() {
			return Err(BuildError::InvalidConfig(
				"root_dir must not be empty".to_owned(),
			));
		}
		let raw_root_dir = if self.root_dir.is_absolute() {
			self.root_dir.clone()
		} else {
			std::env::current_dir()
				.map_err(|err| BuildError::io(".", err))?
				.join(&self.root_dir)
		};
		let root_dir = fs::canonicalize(&raw_root_dir)
			.unwrap_or_else(|_| normalize_lexical_path(&raw_root_dir));
		let dist_dir = resolve_path(&root_dir, &self.dist_dir);
		let static_src = match self.static_public_assets.src_dir.as_deref() {
			Some(path) if path.as_os_str().is_empty() => {
				return Err(BuildError::InvalidConfig(
					"static_public_assets.src_dir must not be empty".to_owned(),
				));
			}
			path => path.map(|path| resolve_path(&root_dir, path)),
		};
		let entry_file = resolve_path(&root_dir, &self.client.entry_file);
		let ts_gen_out_file = resolve_path(&root_dir, &self.client.ts_gen_out_file);
		let critical_css_file = self
			.client
			.critical_css_file
			.as_ref()
			.map(|path| resolve_path(&root_dir, path));

		let prefix = &self.static_public_assets.serve_url_path_prefix;
		if !crate::contract::is_valid_asset_path_prefix(prefix) {
			return Err(BuildError::InvalidConfig(format!(
				"static_public_assets.serve_url_path_prefix must be an absolute percent-encoded path with a single leading slash, a trailing slash and no dot segments, got {prefix:?}"
			)));
		}

		if is_path_inside_dir(&ts_gen_out_file, &dist_dir) {
			return Err(BuildError::InvalidConfig(format!(
				"client.ts_gen_out_file ({}) must not be inside dist_dir ({})",
				ts_gen_out_file.display(),
				dist_dir.display()
			)));
		}
		if let Some(dir) = &static_src
			&& is_path_inside_dir(&ts_gen_out_file, dir)
		{
			return Err(BuildError::InvalidConfig(format!(
				"client.ts_gen_out_file ({}) must not be inside static_public_assets.src_dir ({})",
				ts_gen_out_file.display(),
				dir.display()
			)));
		}
		if let Some(critical) = &critical_css_file
			&& let Some(dir) = &static_src
			&& is_path_inside_dir(critical, dir)
		{
			return Err(BuildError::InvalidConfig(format!(
				"client.critical_css_file ({}) must not be inside static_public_assets.src_dir ({})",
				critical.display(),
				dir.display()
			)));
		}
		for hook in &self.pre_build_hooks {
			if hook.cmd.is_empty() || hook.cmd[0].is_empty() {
				return Err(BuildError::InvalidConfig(
					"pre_build_hooks command must contain a non-empty executable".to_owned(),
				));
			}
		}
		if let Some(dev) = &self.dev {
			if dev.server.env.contains_key(DEV_SERVER_PORT_ENV_VAR) {
				return Err(BuildError::InvalidConfig(format!(
					"dev.server.env must not set {DEV_SERVER_PORT_ENV_VAR}; vorma dev sets {DEV_SERVER_PORT_ENV_VAR} from dev.server.preferred_port"
				)));
			}
			if dev.server.env.contains_key(DEV_DIST_DIR_ENV_VAR) {
				return Err(BuildError::InvalidConfig(format!(
					"dev.server.env must not set {DEV_DIST_DIR_ENV_VAR}; vorma dev sets {DEV_DIST_DIR_ENV_VAR} from dist_dir"
				)));
			}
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

		let build_dir_name = match mode {
			RuntimeMode::Prod => PROD_BUILD_DIR_NAME,
			RuntimeMode::Dev => DEV_BUILD_DIR_NAME,
		};
		let build_dir = dist_dir.join(build_dir_name);
		let public_dir = build_dir.join(BUILD_PUBLIC_DIR_NAME);
		let metadata_path = build_dir.join(BUILD_METADATA_FILE_NAME);

		Ok(ResolvedLayout {
			root_dir,
			dist_dir,
			build_dir,
			public_dir,
			metadata_path,
			static_public_assets_src_dir: static_src,
			serve_url_path_prefix: prefix.clone(),
			entry_file,
			ts_gen_out_file,
			critical_css_file,
		})
	}
}

impl ResolvedLayout {
	pub(crate) fn verify_entry_file_exists(&self) -> Result<(), BuildError> {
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

pub(crate) fn resolve_path(root: &Path, path: &Path) -> PathBuf {
	let joined = if path.is_absolute() {
		path.to_path_buf()
	} else {
		root.join(path)
	};
	normalize_lexical_path(&joined)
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

fn is_path_inside_dir(path: &Path, dir: &Path) -> bool {
	if normalize_lexical_path(path).starts_with(normalize_lexical_path(dir)) {
		return true;
	}
	if let (Ok(canon_path), Ok(canon_dir)) = (fs::canonicalize(path), fs::canonicalize(dir)) {
		return canon_path.starts_with(canon_dir);
	}
	false
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlConfigDoc {
	root_dir: Option<PathBuf>,
	dist_dir: Option<PathBuf>,
	#[serde(default)]
	static_public_assets: TomlStaticPublicAssets,
	contract: Option<TomlContract>,
	verify_server_cmd: Option<Vec<String>>,
	client: TomlClient,
	#[serde(default)]
	pre_build_hooks: Vec<TomlCommandHook>,
	dev: Option<TomlDev>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlStaticPublicAssets {
	src_dir: Option<PathBuf>,
	serve_url_path_prefix: Option<String>,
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
	entry_file: PathBuf,
	ts_gen_out_file: PathBuf,
	critical_css_file: Option<PathBuf>,
	#[serde(default)]
	client_views: BTreeMap<String, PathBuf>,
	jsx: TomlJsx,
	prod_sourcemap: Option<ProdSourcemapMode>,
	target: Option<String>,
	#[serde(default)]
	define: BTreeMap<String, String>,
	#[serde(default)]
	external: Vec<String>,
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
struct TomlDev {
	server: TomlDevServer,
	#[serde(default)]
	on_change: Vec<TomlDevOnChangeRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlDevServer {
	cargo_manifest_file: PathBuf,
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
