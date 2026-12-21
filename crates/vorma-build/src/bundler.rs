//! Rolldown browser bundling, static public asset resolution, and per-route chunk projection.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::anyhow;
use primitives_rs::fs::WriteMode;
use rolldown::{
	Bundler, BundlerOptions, BundlerTransformOptions, ChunkFilenamesOutputOption,
	ExperimentalOptions, InlineConstConfig, InlineConstMode, InlineConstOption, InputItem,
	IsExternal, OptimizationOption, OutputFormat, Platform, RawMinifyOptions, SourceMapType,
};
use rolldown_common::{
	AssetFilenamesOutputOption, BundleMode, Either, JsxOptions, ModuleType, Output, OutputChunk,
	RawCompressOptions, RawMangleOptions, RawMinifyOptionsDetailed, ResolveOptions,
	RollupRenderedChunk, ScanMode, side_effects::HookSideEffects,
};
use rolldown_error::{DiagnosticOptions, EventKind};
use rolldown_plugin::{
	HookAugmentChunkHashReturn, HookLoadArgs, HookLoadOutput, HookLoadReturn, HookResolveIdArgs,
	HookResolveIdOutput, HookResolveIdReturn, HookTransformArgs, HookTransformReturn, HookUsage,
	Plugin, PluginContext, PluginHookMeta, PluginOrder, SharedLoadPluginContext,
	SharedTransformPluginContext,
};

use crate::config::{ClientConfig, JsxMode, ProdSourcemapMode, RefreshRenderer, UiAdapter};
use crate::contract::{
	ASSET_FILENAME_TEMPLATE, ASSET_MODULE_FILE_NAME, AUTOMATIC_JSX_RUNTIME,
	CHUNK_FILENAME_TEMPLATE, CLASSIC_JSX_RUNTIME, CLIENT_ENTRY_CHUNK_NAME,
	CLIENT_INTERNAL_MODULE_SPECIFIER, CORE_OPERATIONS, CUSTOM_CLIENT_FACTORY_EXPORT_NAME,
	ClientModuleMetadata, DEV_DEFINE, EFFECT_UI_ADAPTER_MODULE_SPECIFIER,
	EFFECT_UI_INTERNAL_MODULE_SPECIFIER, EFFECT_UI_OPERATIONS, GENERATED_ASSET_PREFIX,
	GENERATED_CLIENT_MODULE_PLUGIN_NAME, GENERATED_TYPES_MODULE_SPECIFIER, ImmediatePackMetadata,
	MODE_DEFINE, NODE_ENV_DEFINE, PACK_CHUNK_NAME_PREFIX, PACK_ROUTES_EXPORT_NAME,
	PACK_VIEWS_EXPORT_NAME, PROD_DEFINE, PUBLIC_ASSET_SPECIFIER_PREFIX, PUBLIC_ASSETS_PLUGIN_NAME,
	REACT_INTERNAL_MODULE_SPECIFIER, REACT_JSX_IMPORT_SOURCE, REACT_OPERATIONS,
	REACT_UI_ADAPTER_MODULE_SPECIFIER, RESOLVE_CONDITION_DEVELOPMENT, RESOLVE_CONDITION_PRODUCTION,
	RuntimeMode, SOURCEMAP_FILENAME_TEMPLATE, SOURCEMAP_HASH_PLUGIN_NAME,
	UI_ADAPTER_MODULE_SPECIFIER, VIEW_CHUNK_NAME_PREFIX, VIEW_PATTERN_PROP_NAME,
	VIRTUAL_PUBLIC_PREFIX,
};
use crate::css::{CssBuildTracker, VormaCssPlugin, css_module_path, static_chunk_imports};
use crate::declaration_contract::DeclarationContractFile;
use crate::error::BuildError;
use crate::metadata::PublishedOutputFile;
use crate::public_assets::{StaticPublicAssetProjection, to_published_file_url};
use crate::publication::write_file_atomically;
use crate::tsgen::{ModuleImport, asset_module_path};
use std::collections::btree_map::Entry;

#[derive(Clone, Debug)]
struct GeneratedModulePath {
	lexical: PathBuf,
	canonical: PathBuf,
}

impl GeneratedModulePath {
	fn new(lexical: PathBuf) -> Self {
		let canonical = std::fs::canonicalize(&lexical).unwrap_or_else(|_| lexical.clone());
		Self { lexical, canonical }
	}

	fn matches(&self, candidate: &Path) -> bool {
		candidate == self.lexical
			|| candidate == self.canonical
			|| std::fs::canonicalize(candidate).is_ok_and(|resolved| resolved == self.canonical)
	}
}

/// Rolldown plugin resolving `vorma:asset/<key>` imports from the generated asset
/// module into side-effect-free URL modules, while rejecting raw `@public/` and
/// direct `vorma:asset/` imports from application modules.
#[derive(Debug)]
struct VormaPublicAssetPlugin {
	public_assets: Arc<StaticPublicAssetProjection>,
	asset_module: GeneratedModulePath,
}

impl Plugin for VormaPublicAssetPlugin {
	fn name(&self) -> Cow<'static, str> {
		Cow::Borrowed(PUBLIC_ASSETS_PLUGIN_NAME)
	}

	fn register_hook_usage(&self) -> HookUsage {
		HookUsage::ResolveId | HookUsage::Load
	}

	async fn resolve_id(
		&self,
		_ctx: &PluginContext,
		args: &HookResolveIdArgs<'_>,
	) -> HookResolveIdReturn {
		if args.specifier.starts_with(PUBLIC_ASSET_SPECIFIER_PREFIX) {
			return Err(anyhow!(
				"{:?} imports are supported only in CSS; import static public assets by name from {ASSET_MODULE_FILE_NAME} instead",
				args.specifier
			));
		}
		if let Some(key) = args.specifier.strip_prefix(GENERATED_ASSET_PREFIX) {
			let imported_from_generated_asset_module = args
				.importer
				.is_some_and(|importer| self.asset_module.matches(Path::new(importer)));
			if !imported_from_generated_asset_module {
				return Err(anyhow!(
					"direct {:?} imports are reserved for {ASSET_MODULE_FILE_NAME}; import static public assets by name from {ASSET_MODULE_FILE_NAME} instead",
					args.specifier
				));
			}
			if !self.public_assets.urls_by_key.contains_key(key) {
				return Err(anyhow!(
					"unknown static public asset imported as {:?}; check files under static_public_assets.src_dir",
					args.specifier
				));
			}
			return Ok(Some(HookResolveIdOutput {
				id: format!("{VIRTUAL_PUBLIC_PREFIX}{key}").into(),
				side_effects: Some(HookSideEffects::False),
				..Default::default()
			}));
		}
		Ok(None)
	}

	async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
		if let Some(key) = args.id.strip_prefix(VIRTUAL_PUBLIC_PREFIX) {
			let url =
				self.public_assets.urls_by_key.get(key).ok_or_else(|| {
					anyhow!("missing static public asset key during load: {key:?}")
				})?;
			let code = format!("export default {};\n", serde_json::to_string(url)?);
			return Ok(Some(HookLoadOutput {
				code: code.into(),
				side_effects: Some(HookSideEffects::False),
				module_type: Some(ModuleType::Js),
				..Default::default()
			}));
		}
		Ok(None)
	}
}

/// Replaces the generated `vorma.gen.app.ts` module during bundling with a pure
/// static ESM re-export facade so that:
/// - `ServerTypes` route and API declarations never enter client-visible sourcemaps,
/// - Rolldown can elide the facade and tree-shake unused operations directly, and
/// - edits to unrelated routes do not change the shared runtime chunk hash.
#[derive(Debug)]
struct VormaGeneratedClientModulePlugin {
	client_module: GeneratedModulePath,
	facade_code: Arc<str>,
}

fn render_generated_client_runtime_facade(
	ui_adapter: UiAdapter,
	contract: &DeclarationContractFile,
) -> Result<String, BuildError> {
	let core_ops = CORE_OPERATIONS.join(", ");
	let mut code = format!(
		"export * from \"{GENERATED_TYPES_MODULE_SPECIFIER}\";\nexport {{ {core_ops} }} from \"{CLIENT_INTERNAL_MODULE_SPECIFIER}\";\n"
	);
	match ui_adapter {
		UiAdapter::React => {
			let react_ops = REACT_OPERATIONS.join(", ");
			code.push_str(&format!(
				"export * from \"{REACT_UI_ADAPTER_MODULE_SPECIFIER}\";\nexport {{ {react_ops} }} from \"{REACT_INTERNAL_MODULE_SPECIFIER}\";\n"
			));
		}
		UiAdapter::EffectUi => {
			let effect_ui_ops = EFFECT_UI_OPERATIONS.join(", ");
			code.push_str(&format!(
				"export * from \"{EFFECT_UI_ADAPTER_MODULE_SPECIFIER}\";\nexport {{ {effect_ui_ops} }} from \"{EFFECT_UI_INTERNAL_MODULE_SPECIFIER}\";\n"
			));
		}
		UiAdapter::Custom => {}
	}
	let (name, source) = match ui_adapter {
		UiAdapter::React => (
			crate::contract::CLIENT_FACTORY_EXPORT_NAME,
			REACT_INTERNAL_MODULE_SPECIFIER,
		),
		UiAdapter::EffectUi => (
			crate::contract::CLIENT_FACTORY_EXPORT_NAME,
			EFFECT_UI_INTERNAL_MODULE_SPECIFIER,
		),
		UiAdapter::Custom => (
			CUSTOM_CLIENT_FACTORY_EXPORT_NAME,
			UI_ADAPTER_MODULE_SPECIFIER,
		),
	};
	let versions = contract
		.contract
		.client_contract()
		.map_err(|error| BuildError::Contract(error.to_string()))?;
	code.push_str(&crate::tsgen::render_client_contract(&versions));
	code.push_str(&crate::tsgen::render_endpoint_bindings(
		&contract.contract,
		&versions,
		crate::tsgen::EndpointModule::BrowserFacade,
	));
	let arguments = match ui_adapter {
		UiAdapter::React | UiAdapter::EffectUi => "clientContract, input",
		UiAdapter::Custom => {
			"{ clientContract, uiAdapter: input.uiAdapter, options: input.options, scheduleTask: input.scheduleTask }"
		}
	};
	code.push_str(&format!("\nimport {{ {name} as $create }} from \"{source}\";\nexport const {name} = input => $create({arguments});\n"));
	Ok(code)
}

impl Plugin for VormaGeneratedClientModulePlugin {
	fn name(&self) -> Cow<'static, str> {
		Cow::Borrowed(GENERATED_CLIENT_MODULE_PLUGIN_NAME)
	}

	fn register_hook_usage(&self) -> HookUsage {
		HookUsage::Load
	}

	async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
		if self.client_module.matches(Path::new(args.id)) {
			return Ok(Some(HookLoadOutput {
				code: self.facade_code.as_ref().into(),
				// This synthetic module includes every endpoint before tree shaking.
				// Map only the application modules that import its bindings.
				map: Some(Default::default()),
				side_effects: Some(HookSideEffects::False),
				module_type: Some(ModuleType::Js),
			}));
		}
		Ok(None)
	}
}

/// Folds each module's pre-transform source digest into its emitted chunk hash
/// when client-visible sourcemaps (`File` or `Inline`) are enabled.
///
/// Rolldown computes chunk `[hash]` values before appending `//# sourceMappingURL=`,
/// so edits that change only TypeScript types, comments, or line numbers would
/// otherwise change the emitted chunk bytes (via an updated sourcemap URL or
/// inline map) without changing the immutable chunk filename.
#[derive(Debug)]
struct VormaSourcemapHashPlugin {
	client_module: GeneratedModulePath,
	inline: bool,
	source_hashes: Arc<Mutex<BTreeMap<String, [u8; 32]>>>,
	refresh: Option<Arc<Mutex<RefreshPass>>>,
}

// Keep identities for the last *published* set of module digests. Reverting
// an edit must load fresh ESM instances, but restarting the scanner or running
// user plugins must not change the URLs of unaffected chunks. Both fresh and
// incremental builds hash the same inputs before Rolldown links import URLs.
pub(crate) type ModuleRevisions = Arc<BTreeMap<[u8; 32], u64>>;

#[derive(Debug, Default)]
struct RefreshPass {
	revision: u64,
	previous: ModuleRevisions,
	current: BTreeMap<[u8; 32], u64>,
}

impl Plugin for VormaSourcemapHashPlugin {
	fn name(&self) -> Cow<'static, str> {
		Cow::Borrowed(SOURCEMAP_HASH_PLUGIN_NAME)
	}

	fn register_hook_usage(&self) -> HookUsage {
		HookUsage::Transform | HookUsage::AugmentChunkHash
	}

	fn transform_meta(&self) -> Option<PluginHookMeta> {
		Some(PluginHookMeta {
			order: Some(PluginOrder::Pre),
		})
	}

	async fn transform(
		&self,
		_ctx: SharedTransformPluginContext,
		args: &HookTransformArgs<'_>,
	) -> HookTransformReturn {
		// The emitted code already identifies the selected operations. The
		// generated module has no original source in the map to hash.
		let path = Path::new(args.id);
		if path == self.client_module.lexical || path == self.client_module.canonical {
			return Ok(None);
		}
		let hash = *blake3::hash(args.code.as_bytes()).as_bytes();
		self.source_hashes
			.lock()
			.expect("sourcemap source hash lock is not poisoned")
			.insert(args.id.to_owned(), hash);
		Ok(None)
	}

	async fn augment_chunk_hash(
		&self,
		_ctx: &PluginContext,
		chunk: Arc<RollupRenderedChunk>,
	) -> HookAugmentChunkHashReturn {
		let hashes = self
			.source_hashes
			.lock()
			.expect("sourcemap source hash lock is not poisoned");
		let mut module_ids: Vec<&str> = chunk.modules.keys.iter().map(|id| id.as_str()).collect();
		module_ids.sort_unstable();
		let mut hasher = blake3::Hasher::new();
		hasher.update(&[u8::from(self.inline)]);
		for id in module_ids {
			if let Some(digest) = hashes.get(id) {
				hasher.update(&(id.len() as u64).to_le_bytes());
				hasher.update(id.as_bytes());
				hasher.update(digest);
			}
		}
		drop(hashes);
		if let Some(refresh) = &self.refresh
			&& chunk.name.as_str() != CLIENT_ENTRY_CHUNK_NAME
		{
			// Include the linked code so that transforms and changes to shared
			// module boundaries also receive distinct identities on undo.
			for module in &chunk.modules.values {
				if let Some(code) = module.code() {
					hasher.update(&(code.len() as u64).to_le_bytes());
					hasher.update(code.as_bytes());
				}
			}
			let digest = *hasher.finalize().as_bytes();
			let mut pass = refresh.lock().expect("refresh revision lock");
			let revision = pass.previous.get(&digest).copied().unwrap_or(pass.revision);
			pass.current.insert(digest, revision);
			hasher.update(&revision.to_le_bytes());
		}
		Ok(Some(hasher.finalize().to_hex().to_string()))
	}
}

/// Reused only by the dev watcher with unchanged configuration, hooks, and
/// application declarations. Plugin state and the graph move as a unit.
pub(crate) struct DevGraph {
	// Other tasks may borrow a published pass for its watch lists. Only the
	// next builder takes ownership of Rolldown's Send-only plugin storage.
	bundler: Mutex<Bundler>,
	tracker: Arc<Mutex<CssBuildTracker>>,
	refresh: Option<Arc<Mutex<RefreshPass>>>,
	entry_ids: BTreeSet<String>,
	declarations_hash: String,
	urls: Arc<StaticPublicAssetProjection>,
}

/// Complete output of one Rolldown + LightningCSS client bundle pass.
pub(crate) struct ClientBundleOutput {
	pub(crate) graph: Option<DevGraph>,
	pub(crate) module_revisions: ModuleRevisions,
	pub(crate) client_entry: ClientModuleMetadata,
	pub(crate) client_views: BTreeMap<String, ClientModuleMetadata>,
	pub(crate) error_views: BTreeMap<String, ClientModuleMetadata>,
	pub(crate) not_found_view: Option<ClientModuleMetadata>,
	pub(crate) immediate_packs: BTreeMap<String, ImmediatePackMetadata>,
	pub(crate) emitted_files: Vec<PublishedOutputFile>,
	pub(crate) watched_files: BTreeSet<PathBuf>,
}

fn rolldown_path(path: &Path) -> Result<&str, BuildError> {
	path.to_str().ok_or_else(|| {
		BuildError::InvalidConfig(format!("Rolldown requires a UTF-8 path, got {path:?}"))
	})
}

/// Bundles `entry_file`, every unique view file in `view_files_by_pattern`,
/// any dedicated `not_found_view_file`, and every declared `immediate_pack`
/// into `out_public_dir` with Rolldown and LightningCSS.
pub(crate) async fn bundle_client(
	input: BundleClientInput<'_>,
	previous: Option<(DevGraph, &[PathBuf])>,
) -> Result<ClientBundleOutput, BuildError> {
	let minify = input.mode == RuntimeMode::Prod;
	// User plugins may require writeBundle, or keep state without an
	// invalidation contract. Always invoke their complete write lifecycle.
	let incremental = !minify && input.client.extra_rolldown_plugins.is_empty();

	let mut unique_view_files: BTreeMap<PathBuf, String> = BTreeMap::new();
	let mut pattern_to_entry_name: BTreeMap<String, String> = BTreeMap::new();

	let entry_canonical = std::fs::canonicalize(input.entry_file)
		.map_err(|err| BuildError::io(input.entry_file, err))?;
	// A shared file keeps its identity when a different route starts using it.
	let mut view_entry = |canonical: PathBuf| -> Result<String, BuildError> {
		let name = match unique_view_files.entry(canonical) {
			Entry::Occupied(entry) => entry.into_mut(),
			Entry::Vacant(entry) => {
				let specifier = ModuleImport {
					importer: &entry_canonical,
					target: entry.key(),
				}
				.relative_specifier()?;
				let digest = blake3::hash(specifier.as_bytes()).to_hex();
				entry.insert(format!("{VIEW_CHUNK_NAME_PREFIX}{}", &digest[..24]))
			}
		};
		Ok(name.clone())
	};
	let mut error_entries = BTreeMap::new();
	for (files, entries) in [
		(input.view_files_by_pattern, &mut pattern_to_entry_name),
		(input.error_files_by_pattern, &mut error_entries),
	] {
		for (pattern, file_path) in files {
			let canonical = std::fs::canonicalize(file_path).map_err(|err| {
				BuildError::InvalidConfig(format!(
					"client view file for pattern {pattern:?} does not exist at {}: {err}",
					file_path.display()
				))
			})?;
			let entry_name = view_entry(canonical)?;
			entries.insert(pattern.clone(), entry_name);
		}
	}

	let not_found_entry = match input.not_found_view_file {
		Some(file_path) => {
			let canonical = std::fs::canonicalize(file_path).map_err(|err| {
				BuildError::InvalidConfig(format!(
					"not-found client view file does not exist at {}: {err}",
					file_path.display()
				))
			})?;
			let entry_name = view_entry(canonical)?;
			Some(entry_name)
		}
		None => None,
	};

	let entry_module_id = rolldown_path(&entry_canonical)?.to_owned();
	let output_dir = rolldown_path(input.out_public_dir)?;

	let mut inputs = Vec::with_capacity(1 + unique_view_files.len());
	inputs.push(InputItem {
		name: Some(CLIENT_ENTRY_CHUNK_NAME.to_owned()),
		import: entry_module_id.clone(),
	});
	for (file_path, entry_name) in &unique_view_files {
		inputs.push(InputItem {
			name: Some(entry_name.clone()),
			import: rolldown_path(file_path)?.to_owned(),
		});
	}
	let mut transform = build_transform_options(input.client, input.mode);
	if input.refresh_renderer == Some(RefreshRenderer::React) {
		let Some(Either::Right(jsx)) = &mut transform.jsx else {
			unreachable!("validated React refresh has JSX transformation");
		};
		// OXC emits these expressions directly. Using the module's metadata
		// keeps both hooks outside every lexical scope in application code.
		jsx.refresh = Some(Either::Right(rolldown_common::ReactRefreshOptions {
			refresh_reg: Some(format!(
				"import.meta.{}",
				crate::contract::REACT_REFRESH_REG
			)),
			refresh_sig: Some(format!(
				"import.meta.{}",
				crate::contract::REACT_REFRESH_SIG
			)),
			emit_full_signatures: None,
		}));
		// An inline prelude would run *after* shared imports of the entry.
		// This independent first import installs the renderer hook before
		// even entry-owned components or React DOM can initialize.
		inputs.push(InputItem {
			name: Some(crate::contract::REFRESH_CHUNK_NAME.into()),
			import: crate::contract::REFRESH_RUNTIME_ID.into(),
		});
	}
	let resolve_condition = match input.mode {
		RuntimeMode::Prod => RESOLVE_CONDITION_PRODUCTION,
		RuntimeMode::Dev => RESOLVE_CONDITION_DEVELOPMENT,
	};
	let mode_name = serde_json::to_string(resolve_condition).expect("the runtime mode serializes");
	let is_dev = input.mode == RuntimeMode::Dev;
	let mut merged_define: BTreeMap<String, String> = BTreeMap::from([
		(NODE_ENV_DEFINE.to_owned(), mode_name.clone()),
		(MODE_DEFINE.to_owned(), mode_name),
		(DEV_DEFINE.to_owned(), is_dev.to_string()),
		(PROD_DEFINE.to_owned(), (!is_dev).to_string()),
	]);
	for (key, value) in &input.client.compile_time_defines {
		merged_define.insert(key.clone(), value.clone());
	}
	if merged_define
		.insert(
			crate::contract::THEME_DEFINE.to_owned(),
			input.contract.contract.theme_enabled.to_string(),
		)
		.is_some()
	{
		return Err(BuildError::InvalidConfig(format!(
			"Vorma reserves {} for the theme declaration",
			crate::contract::THEME_DEFINE
		)));
	}
	if merged_define
		.insert(
			crate::contract::LIVE_VIEWS_DEFINE.to_owned(),
			input.refresh_renderer.is_some().to_string(),
		)
		.is_some()
	{
		return Err(BuildError::InvalidConfig(format!(
			"Vorma reserves {} for development refresh",
			crate::contract::LIVE_VIEWS_DEFINE
		)));
	}
	let define = Some(merged_define.into_iter().collect());
	let external = (!input.client.external_modules.is_empty())
		.then(|| IsExternal::from(input.client.external_modules.clone()));
	let sourcemap = match input.mode {
		RuntimeMode::Dev => Some(SourceMapType::File),
		RuntimeMode::Prod => match input.client.prod_sourcemap_mode {
			ProdSourcemapMode::None => None,
			ProdSourcemapMode::File => Some(SourceMapType::File),
			ProdSourcemapMode::Inline => Some(SourceMapType::Inline),
			ProdSourcemapMode::Hidden => Some(SourceMapType::Hidden),
		},
	};

	let minify_options = if minify {
		// Match `oxc_minifier`'s release-mode pass ceiling explicitly (`11` passes
		// after iteration `0`) so that debug-profile build binaries do not panic on
		// `oxc_minifier`'s `iteration > 10` debug assertion when `max_iterations`
		// is `None`.
		RawMinifyOptions::Object(RawMinifyOptionsDetailed {
			mangle: Some(RawMangleOptions::default()),
			mangle_properties: None,
			compress: Some(RawCompressOptions {
				max_iterations: Some(11),
				..RawCompressOptions::default()
			}),
			remove_whitespace: true,
			ascii_only: false,
		})
	} else {
		RawMinifyOptions::Bool(false)
	};

	let client_module = GeneratedModulePath::new(input.client_module_out_file.to_path_buf());
	let asset_module = GeneratedModulePath::new(asset_module_path(input.client_module_out_file));

	let entry_ids = inputs
		.iter()
		.map(|item| item.import.clone())
		.collect::<BTreeSet<_>>();
	let reused = previous.and_then(|(graph, edits)| {
		if !incremental
			|| input.contract.declarations_hash != graph.declarations_hash
			|| entry_ids != graph.entry_ids
			|| input.public_assets.urls_by_key != graph.urls.urls_by_key
		{
			return None;
		}
		let invalidated = graph
			.tracker
			.lock()
			.expect("CSS tracker lock is not poisoned")
			.invalidate(edits)?;
		Some((graph, invalidated))
	});
	let (mut bundler, css_tracker, refresh, invalidated) =
		if let Some((graph, invalidated)) = reused {
			(
				graph
					.bundler
					.into_inner()
					.expect("exclusive graph was never shared"),
				graph.tracker,
				graph.refresh,
				Some(invalidated),
			)
		} else {
			let css_tracker = Arc::new(Mutex::new(CssBuildTracker::default()));
			let options = BundlerOptions {
				experimental: incremental.then(|| ExperimentalOptions {
					incremental_build: Some(true),
					..Default::default()
				}),
				input: Some(inputs),
				cwd: Some(input.root_dir.to_path_buf()),
				dir: Some(output_dir.to_owned()),
				platform: Some(Platform::Browser),
				format: Some(OutputFormat::Esm),
				resolve: Some(ResolveOptions {
					condition_names: Some(vec![resolve_condition.to_owned()]),
					..Default::default()
				}),
				entry_filenames: Some(ChunkFilenamesOutputOption::String(
					CHUNK_FILENAME_TEMPLATE.to_owned(),
				)),
				chunk_filenames: Some(ChunkFilenamesOutputOption::String(
					CHUNK_FILENAME_TEMPLATE.to_owned(),
				)),
				asset_filenames: Some(AssetFilenamesOutputOption::String(
					ASSET_FILENAME_TEMPLATE.to_owned(),
				)),
				sourcemap_filenames: Some(ChunkFilenamesOutputOption::String(
					SOURCEMAP_FILENAME_TEMPLATE.to_owned(),
				)),
				sourcemap,
				define,
				external,
				minify: Some(minify_options),
				optimization: Some(OptimizationOption {
					// Inline asset URLs across re-exports to avoid extra shared chunks.
					inline_const: Some(InlineConstOption::Config(InlineConstConfig {
						mode: Some(InlineConstMode::All),
						pass: 3,
					})),
					..Default::default()
				}),
				transform: Some(transform),
				..Default::default()
			};

			let mut plugins = Vec::with_capacity(5 + input.client.extra_rolldown_plugins.len());
			plugins.push(VormaGeneratedClientModulePlugin::new_shared(
				VormaGeneratedClientModulePlugin {
					client_module: client_module.clone(),
					facade_code: Arc::from(render_generated_client_runtime_facade(
						input.client.ui_adapter,
						input.contract,
					)?),
				},
			));
			plugins.push(VormaPublicAssetPlugin::new_shared(VormaPublicAssetPlugin {
				public_assets: Arc::clone(input.public_assets),
				asset_module: asset_module.clone(),
			}));
			plugins.push(VormaCssPlugin::new_shared(VormaCssPlugin {
				public_assets: Arc::clone(input.public_assets),
				asset_base_url: input.asset_base_url.to_owned(),
				minify,
				tracker: Arc::clone(&css_tracker),
			}));
			let refresh = input
				.refresh_renderer
				.map(|_| Arc::new(Mutex::new(RefreshPass::default())));
			if matches!(sourcemap, Some(SourceMapType::File | SourceMapType::Inline)) {
				plugins.push(VormaSourcemapHashPlugin::new_shared(
					VormaSourcemapHashPlugin {
						inline: matches!(sourcemap, Some(SourceMapType::Inline)),
						refresh: refresh.clone(),
						client_module: client_module.clone(),
						source_hashes: Default::default(),
					},
				));
			}
			if let Some(renderer) = input.refresh_renderer {
				plugins.push(crate::refresh::RefreshPlugin::new_shared(
					crate::refresh::RefreshPlugin {
						entry: entry_module_id.clone(),
						renderer,
					},
				));
			}
			plugins.extend(input.client.extra_rolldown_plugins.iter().cloned());
			let bundler = Bundler::with_plugins(options, plugins)
				.map_err(|errs| BuildError::Bundle(format!("{errs:?}")))?;
			(bundler, css_tracker, refresh, None)
		};
	if let Some(refresh) = &refresh {
		let mut pass = refresh.lock().expect("refresh revision lock");
		pass.revision = input.dev_revision;
		pass.previous = Arc::clone(&input.previous_revisions);
	}
	let (bundle_mode, scan_mode) = match &invalidated {
		Some(changes) => (
			BundleMode::IncrementalBuild,
			ScanMode::Partial(changes.ids.iter().map(|id| id.as_str().into()).collect()),
		),
		None if incremental => (BundleMode::IncrementalFullBuild, ScanMode::Full),
		None => (BundleMode::FullBuild, ScanMode::Full),
	};
	let result = bundler
		.with_cached_bundle_experimental(bundle_mode, async |bundle| {
			let mut scan = bundle.scan_modules(scan_mode).await?;
			// Rolldown otherwise writes unresolved bare imports as externals and
			// runs application output hooks before returning these diagnostics.
			let unresolved: Vec<_> = scan
				.warnings
				.extract_if(.., |diagnostic| {
					matches!(diagnostic.kind(), EventKind::UnresolvedImport)
				})
				.collect();
			if !unresolved.is_empty() {
				return Err(unresolved.into());
			}
			if incremental {
				// A partial scan omits resolver warnings. A changed import graph,
				// including a newly required external, needs a fresh full scan.
				{
					let mut tracker = css_tracker
						.lock()
						.expect("CSS tracker lock is not poisoned");
					if invalidated
						.as_ref()
						.is_some_and(|edits| edits.changed_edges(&tracker))
					{
						return Ok(None);
					}
					let changed = tracker.update_required_externals(&scan.module_table);
					if invalidated.is_some() && changed {
						return Ok(None);
					}
				}
				bundle.bundle_generate(scan).await.map(Some)
			} else {
				bundle.bundle_write(scan).await.map(Some)
			}
		})
		.await;
	let bundle_output = match result {
		Ok(Some(output)) => output,
		Ok(None) | Err(_) if invalidated.is_some() => {
			drop(bundler);
			return Box::pin(bundle_client(input, None)).await;
		}
		Ok(None) => unreachable!("only a partial scan can request a full scan"),
		Err(errors) => {
			let options = DiagnosticOptions {
				cwd: input.root_dir.to_path_buf(),
			};
			let message = errors
				.iter()
				.map(|error| {
					// Wrapped plugin errors supply their message during rendering.
					if matches!(error.kind(), EventKind::PluginError) {
						error.to_diagnostic_with(&options).to_string()
					} else {
						error.to_message_with(&options)
					}
				})
				.collect::<Vec<_>>()
				.join("\n");
			return Err(BuildError::Bundle(message));
		}
	};
	if incremental {
		// Each pass has an independent stage. A retained bundler must never
		// write into the location supplied by an earlier publication.
		for asset in &bundle_output.assets {
			let (name, bytes) = match asset {
				Output::Chunk(chunk) => (chunk.filename.as_str(), chunk.code.as_bytes()),
				Output::Asset(file) => (file.filename.as_str(), file.source.as_bytes()),
			};
			write_file_atomically(
				&input.out_public_dir.join(name),
				bytes,
				WriteMode::IfChanged,
				BuildError::Publication,
			)?;
		}
	}

	let tracker = css_tracker
		.lock()
		.expect("CSS tracker lock is not poisoned");
	if !input.client.extra_rolldown_plugins.is_empty()
		&& let Some(loader) = &tracker.lazy_loader
	{
		loader.verify_output(&bundle_output.assets, input.out_public_dir)?;
	}
	let mut chunks: Vec<Arc<OutputChunk>> = Vec::new();
	let mut emitted_files: Vec<PublishedOutputFile> = Vec::new();
	let is_hidden_sourcemap = matches!(sourcemap, Some(SourceMapType::Hidden));
	let mut hidden_sourcemaps: BTreeSet<String> = BTreeSet::new();
	let mut expected_public_sourcemaps: BTreeSet<String> = BTreeSet::new();
	for asset in &bundle_output.assets {
		if let Output::Chunk(chunk) = asset
			&& let Some(map_filename) = &chunk.sourcemap_filename
		{
			if is_hidden_sourcemap {
				hidden_sourcemaps.insert(map_filename.clone());
			} else if matches!(sourcemap, Some(SourceMapType::File)) {
				expected_public_sourcemaps.insert(map_filename.clone());
			}
		}
	}

	for asset in bundle_output.assets {
		match asset {
			Output::Chunk(chunk) => {
				let file_name = chunk.filename.to_string();
				let url = to_published_file_url(input.asset_base_url, &file_name);
				let hash_hex = blake3::hash(chunk.code.as_bytes()).to_hex().to_string();
				emitted_files.push(PublishedOutputFile {
					file_name: file_name.clone(),
					url,
					hash_hex,
				});
				if let Some(map_filename) = &chunk.sourcemap_filename
					&& is_hidden_sourcemap
				{
					move_hidden_sourcemap(&input, map_filename)?;
				}
				chunks.push(chunk);
			}
			Output::Asset(file) => {
				let file_name = file.filename.to_string();
				if hidden_sourcemaps.contains(&file_name) {
					continue;
				}
				expected_public_sourcemaps.remove(&file_name);
				let url = to_published_file_url(input.asset_base_url, &file_name);
				let hash_hex = blake3::hash(file.source.as_bytes()).to_hex().to_string();
				emitted_files.push(PublishedOutputFile {
					file_name,
					url,
					hash_hex,
				});
			}
		}
	}
	if let Some(missing_map) = expected_public_sourcemaps.into_iter().next() {
		return Err(BuildError::Bundle(format!(
			"Rolldown did not emit expected sourcemap asset {missing_map:?}"
		)));
	}

	let mut watched_files = tracker.watched_files.clone();
	for generated in [client_module, asset_module] {
		watched_files.remove(&generated.lexical);
		watched_files.remove(&generated.canonical);
	}

	let chunks_by_filename: BTreeMap<String, Arc<OutputChunk>> = chunks
		.iter()
		.map(|chunk| (chunk.filename.to_string(), Arc::clone(chunk)))
		.collect();

	let mut entry_modules_by_name: BTreeMap<String, ClientModuleMetadata> = BTreeMap::new();
	for chunk in &chunks {
		if !chunk.is_entry {
			continue;
		}
		let module_meta =
			project_entry_chunk(chunk, &chunks_by_filename, &tracker, input.asset_base_url);
		entry_modules_by_name.insert(chunk.name.to_string(), module_meta);
	}

	let client_entry = entry_modules_by_name
		.remove(CLIENT_ENTRY_CHUNK_NAME)
		.ok_or_else(|| BuildError::Bundle("Rolldown did not emit client entry chunk".to_owned()))?;

	let mut client_views = BTreeMap::new();
	for (pattern, entry_name) in &pattern_to_entry_name {
		let module_meta = entry_modules_by_name
			.get(entry_name)
			.ok_or_else(|| {
				BuildError::Bundle(format!(
					"Rolldown did not emit entry chunk {entry_name:?} for route pattern {pattern:?}"
				))
			})?
			.clone();
		client_views.insert(pattern.clone(), module_meta);
	}

	let not_found_view = match not_found_entry {
		Some(entry_name) => {
			let module_meta = entry_modules_by_name
				.get(&entry_name)
				.ok_or_else(|| {
					BuildError::Bundle(format!(
						"Rolldown did not emit entry chunk {entry_name:?} for not-found view"
					))
				})?
				.clone();
			Some(module_meta)
		}
		None => None,
	};

	let mut error_views = BTreeMap::new();
	for (pattern, name) in error_entries {
		let module = entry_modules_by_name
			.get(&name)
			.ok_or_else(|| {
				BuildError::Bundle(format!(
					"Rolldown did not emit the error view for {pattern:?}"
				))
			})?
			.clone();
		error_views.insert(pattern, module);
	}
	let immediate_packs = emit_immediate_packs(
		&input,
		vorma_contract::packs::PackStyleSources {
			views: &client_views,
			error_views: &error_views,
		},
		&mut emitted_files,
	)?;
	let css_files: BTreeMap<_, _> = chunks
		.iter()
		.flat_map(|chunk| chunk.modules.keys.iter())
		.filter_map(|id| css_module_path(id.as_str()).and_then(|path| tracker.compiled.get(path)))
		.map(|artifact| (&artifact.file_name, artifact))
		.collect();
	for (file_name, artifact) in css_files {
		write_file_atomically(
			&input.out_public_dir.join(file_name),
			artifact.code.as_bytes(),
			WriteMode::IfChanged,
			BuildError::Publication,
		)?;
		emitted_files.push(PublishedOutputFile {
			file_name: file_name.clone(),
			url: artifact.url.clone(),
			hash_hex: artifact.hash_hex.clone(),
		});
	}

	drop(tracker);
	let module_revisions = refresh
		.as_ref()
		.map(|refresh| {
			let pass = std::mem::take(&mut *refresh.lock().expect("refresh revision lock"));
			Arc::new(pass.current)
		})
		.unwrap_or_default();
	Ok(ClientBundleOutput {
		module_revisions,
		graph: incremental.then(|| DevGraph {
			bundler: Mutex::new(bundler),
			tracker: css_tracker,
			refresh,
			entry_ids,
			declarations_hash: input.contract.declarations_hash.clone(),
			urls: Arc::clone(input.public_assets),
		}),
		client_entry,
		client_views,
		error_views,
		not_found_view,
		immediate_packs,
		emitted_files,
		watched_files,
	})
}

/// Parameters for [`bundle_client`].
pub(crate) struct BundleClientInput<'a> {
	pub(crate) root_dir: &'a Path,
	pub(crate) out_public_dir: &'a Path,
	pub(crate) out_sourcemaps_dir: &'a Path,
	pub(crate) asset_base_url: &'a str,
	pub(crate) entry_file: &'a Path,
	pub(crate) client_module_out_file: &'a Path,
	pub(crate) contract: &'a DeclarationContractFile,
	pub(crate) view_files_by_pattern: &'a BTreeMap<String, PathBuf>,
	pub(crate) error_files_by_pattern: &'a BTreeMap<String, PathBuf>,
	pub(crate) not_found_view_file: Option<&'a Path>,
	pub(crate) client: &'a ClientConfig,
	pub(crate) public_assets: &'a Arc<StaticPublicAssetProjection>,
	pub(crate) mode: RuntimeMode,
	pub(crate) dev_revision: u64,
	pub(crate) previous_revisions: ModuleRevisions,
	pub(crate) refresh_renderer: Option<RefreshRenderer>,
}

fn move_hidden_sourcemap(
	input: &BundleClientInput<'_>,
	map_filename: &str,
) -> Result<(), BuildError> {
	let source = input.out_public_dir.join(map_filename);
	let destination = input.out_sourcemaps_dir.join(map_filename);
	if let Some(parent) = destination.parent() {
		std::fs::create_dir_all(parent).map_err(|err| BuildError::io(parent, err))?;
	}
	if std::fs::rename(&source, &destination).is_err() {
		let bytes = std::fs::read(&source).map_err(|err| BuildError::io(&source, err))?;
		std::fs::write(&destination, &bytes).map_err(|err| BuildError::io(&destination, err))?;
		std::fs::remove_file(&source).map_err(|err| BuildError::io(&source, err))?;
	}
	Ok(())
}

fn build_transform_options(client: &ClientConfig, mode: RuntimeMode) -> BundlerTransformOptions {
	let is_dev = mode == RuntimeMode::Dev;
	let jsx_mode = match client.resolved_jsx_mode() {
		JsxMode::React => Some(Either::Right(JsxOptions {
			runtime: Some(AUTOMATIC_JSX_RUNTIME.to_owned()),
			import_source: Some(REACT_JSX_IMPORT_SOURCE.to_owned()),
			development: Some(is_dev),
			..Default::default()
		})),
		JsxMode::Automatic { import_source } => Some(Either::Right(JsxOptions {
			runtime: Some(AUTOMATIC_JSX_RUNTIME.to_owned()),
			import_source: import_source.clone(),
			development: Some(is_dev),
			..Default::default()
		})),
		JsxMode::Classic {
			pragma,
			pragma_frag,
		} => Some(Either::Right(JsxOptions {
			runtime: Some(CLASSIC_JSX_RUNTIME.to_owned()),
			pragma: pragma.clone(),
			pragma_frag: pragma_frag.clone(),
			development: Some(is_dev),
			..Default::default()
		})),
		JsxMode::None => None,
	};
	BundlerTransformOptions {
		jsx: jsx_mode,
		target: client.js_target.clone().map(Either::Left),
		..Default::default()
	}
}

fn project_entry_chunk(
	entry_chunk: &OutputChunk,
	chunks_by_filename: &BTreeMap<String, Arc<OutputChunk>>,
	tracker: &CssBuildTracker,
	asset_base_url: &str,
) -> ClientModuleMetadata {
	let entry_filename = entry_chunk.filename.as_str();
	let visited_order = static_chunk_imports(entry_filename, |file| {
		chunks_by_filename
			.get(file)
			.into_iter()
			.flat_map(|chunk| chunk.imports.iter().map(|id| id.as_str()))
	});
	let import_url = to_published_file_url(asset_base_url, entry_filename);
	let mut dep_urls = Vec::new();
	let mut included_modules = BTreeSet::new();

	for filename in visited_order {
		let Some(chunk) = chunks_by_filename.get(filename) else {
			continue;
		};
		if filename != entry_filename {
			dep_urls.push(to_published_file_url(asset_base_url, filename));
		}
		if let Some(loader) = &tracker.lazy_loader
			&& loader.importers.contains(&chunk.preliminary_filename)
			&& !dep_urls.contains(&loader.url)
		{
			dep_urls.push(loader.url.clone());
		}
		included_modules.extend(chunk.modules.keys.iter().map(|id| id.as_str()));
	}

	let stylesheets = tracker.entry_stylesheets(
		entry_chunk.facade_module_id.as_ref().map(|id| id.as_str()),
		&included_modules,
	);
	let css_bundle_urls = stylesheets.iter().map(|css| css.url.clone()).collect();

	ClientModuleMetadata {
		import_url,
		dep_urls,
		css_bundle_urls,
	}
}

/// Link the final view modules directly so that a pack uses the same module
/// instances and stylesheet URLs as a blocking navigation.
fn emit_immediate_packs(
	input: &BundleClientInput<'_>,
	sources: vorma_contract::packs::PackStyleSources<'_>,
	emitted: &mut Vec<PublishedOutputFile>,
) -> Result<BTreeMap<String, ImmediatePackMetadata>, BuildError> {
	use vorma_contract::wire::{CompiledPatternWire, ImmediatePackRouteWire};
	let body = &input.contract.contract;
	let mut result = BTreeMap::new();
	if body.immediate_packs.is_empty() {
		return Ok(result);
	}
	let declarations: BTreeMap<_, _> = body
		.server_view_loaders
		.iter()
		.map(|view| {
			(
				&view.pattern,
				(
					true,
					view.requires_server_read,
					view.search_shape.as_ref(),
					view.client_only_search_shape.as_ref(),
				),
			)
		})
		.chain(body.client_views.iter().map(|view| {
			(
				&view.pattern,
				(false, false, None, view.client_only_search_shape.as_ref()),
			)
		}))
		.collect();
	for pack in &body.immediate_packs {
		let mut imports = Vec::new();
		let mut routes = Vec::new();
		let mut dependencies = BTreeSet::new();
		let (css_bundle_urls, styles) = pack.stylesheet_mapping(sources);
		let vorma_contract::packs::PackStyleSources { views, error_views } = sources;
		for (pattern, &resolution) in &pack.routes {
			let (has_server_loader, requires_server_read, search_shape, client_only_search_shape) =
				declarations[pattern];
			let compiled = vorma_contract::compile_view_pattern(pattern)
				.map_err(|error| BuildError::Contract(error.to_string()))?;
			let target = compiled.as_pattern();
			let module = views.get(pattern);
			if let Some(module) = module {
				imports.push((pattern.as_str(), module.import_url.as_str()));
				dependencies.insert(module.import_url.clone());
				dependencies.extend(module.dep_urls.iter().cloned());
			}
			let error = error_views.get(pattern);
			let route = ImmediatePackRouteWire {
				requires_server_read,
				error_view: error.map(|module| vorma_contract::wire::ErrorViewWire {
					pattern,
					import_url: &module.import_url,
					css_bundles: &[],
				}),
				pattern,
				resolution,
				path_guards: pack.path_guards.get(pattern).map_or(&[], Vec::as_slice),
				server_check: pack.server_checks.contains(pattern),
				compiled_pattern: CompiledPatternWire {
					pattern: (pattern != target.as_str()).then_some(target.as_str()),
					segments: target.segments(),
				},
				has_server_loader,
				search_shape,
				client_only_search_shape,
			};
			routes.push(
				serde_json::to_string(&route)
					.map_err(|error| BuildError::Bundle(error.to_string()))?,
			);
		}
		let code = render_immediate_pack_module(&imports, &routes)?;
		let hash_hex = blake3::hash(code.as_bytes()).to_hex().to_string();
		let file_name = format!("{PACK_CHUNK_NAME_PREFIX}{}-{hash_hex}.js", pack.id);
		let import_url = to_published_file_url(input.asset_base_url, &file_name);
		write_file_atomically(
			&input.out_public_dir.join(&file_name),
			code.as_bytes(),
			WriteMode::IfChanged,
			BuildError::Publication,
		)?;
		emitted.push(PublishedOutputFile {
			file_name,
			url: import_url.clone(),
			hash_hex,
		});
		result.insert(
			pack.id.clone(),
			ImmediatePackMetadata {
				import_url,
				dep_urls: dependencies.into_iter().collect(),
				css_bundle_urls,
				styles,
			},
		);
	}
	Ok(result)
}

fn render_immediate_pack_module(
	entries: &[(&str, &str)],
	routes: &[String],
) -> Result<String, BuildError> {
	let mut unique_files: BTreeMap<&str, String> = BTreeMap::new();
	let mut code = String::new();
	for &(_, file_path) in entries {
		let next_index = unique_files.len();
		if !unique_files.contains_key(file_path) {
			let ident = format!("__vormaPackView{next_index}");
			let specifier = serde_json::to_string(file_path).map_err(|err| {
				BuildError::Bundle(format!("failed to encode immediate pack import: {err}"))
			})?;
			code.push_str(&format!("import {ident} from {specifier};\n"));
			unique_files.insert(file_path, ident);
		}
	}
	let pattern_prop = serde_json::to_string(VIEW_PATTERN_PROP_NAME).map_err(|err| {
		BuildError::Bundle(format!(
			"failed to encode view pattern property name: {err}"
		))
	})?;
	code.push_str(&format!(
		"function __vormaSelectPackView(exported, pattern) {{\n\
		\tif (Array.isArray(exported)) {{\n\
		\t\tconst found = exported.find((entry) => entry && entry[{pattern_prop}] === pattern);\n\
		\t\tif (!found) {{\n\
		\t\t\tthrow new Error(`Vorma immediate pack view module did not export pattern ${{pattern}}`);\n\
		\t\t}}\n\
		\t\treturn found;\n\
		\t}}\n\
		\treturn exported;\n\
		}}\n\
		export const {PACK_VIEWS_EXPORT_NAME} = {{\n"
	));
	for &(pattern, file_path) in entries {
		let ident = &unique_files[file_path];
		let pattern_json = serde_json::to_string(pattern).map_err(|err| {
			BuildError::Bundle(format!("failed to encode immediate pack pattern: {err}"))
		})?;
		code.push_str(&format!(
			"\t{pattern_json}: __vormaSelectPackView({ident}, {pattern_json}),\n"
		));
	}
	// JSON.parse preserves field names such as "__proto__" in search schemas.
	code.push_str("};\n");
	let data = serde_json::to_string(&format!("[{}]", routes.join(",")))
		.map_err(|error| BuildError::Bundle(error.to_string()))?;
	code.push_str(&format!(
		"export const {PACK_ROUTES_EXPORT_NAME}=JSON.parse({data});\n"
	));
	Ok(code)
}
