//! Rolldown browser bundling, `@public/*` ESM asset resolution, and per-route chunk projection.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::anyhow;
use primitives_rs::fs::WriteMode;
use rolldown::{
	Bundler, BundlerOptions, BundlerTransformOptions, ChunkFilenamesOutputOption,
	InlineConstConfig, InlineConstMode, InlineConstOption, InputItem, IsExternal,
	OptimizationOption, OutputFormat, Platform, RawMinifyOptions, SourceMapType,
};
use rolldown_common::{
	AssetFilenamesOutputOption, Either, JsxOptions, ModuleType, Output, OutputChunk,
	RawCompressOptions, RawMangleOptions, RawMinifyOptionsDetailed, ResolveOptions,
	RollupRenderedChunk, side_effects::HookSideEffects,
};
use rolldown_plugin::{
	HookAugmentChunkHashReturn, HookLoadArgs, HookLoadOutput, HookLoadReturn, HookResolveIdArgs,
	HookResolveIdOutput, HookResolveIdReturn, HookTransformArgs, HookTransformReturn, HookUsage,
	Plugin, PluginContext, PluginHookMeta, PluginOrder, SharedLoadPluginContext,
	SharedTransformPluginContext,
};

use crate::config::{ClientConfig, JsxMode, ProdSourcemapMode};
use crate::contract::{
	CLIENT_ENTRY_CHUNK_NAME, ClientModuleMetadata, ImmediatePackMetadata,
	NOT_FOUND_VIEW_CHUNK_NAME, PACK_CHUNK_NAME_PREFIX, PACK_GET_ENDPOINTS_EXPORT_NAME,
	PACK_ROUTES_EXPORT_NAME, PACK_VIEWS_EXPORT_NAME, PUBLIC_ASSET_SPECIFIER_PREFIX,
	PUBLIC_ASSETS_PLUGIN_NAME, RESOLVE_CONDITION_DEVELOPMENT, RESOLVE_CONDITION_PRODUCTION,
	RuntimeMode, SOURCEMAP_HASH_PLUGIN_NAME, VIEW_PATTERN_PROP_NAME, VIRTUAL_PUBLIC_PREFIX,
};
use crate::css::{CssBuildTracker, VormaCssPlugin, css_module_path, static_chunk_imports};
use crate::declaration_contract::DeclarationContractFile;
use crate::error::BuildError;
use crate::metadata::PublishedOutputFile;
use crate::public_assets::{StaticPublicAssetProjection, to_published_file_url};
use crate::publication::write_file_atomically;

/// Rolldown plugin resolving `@public/<key>` ESM imports to side-effect-free
/// modules.
///
/// Multi-pass `inline_const` inlines `@public/<key>` string literals directly
/// into importing chunks with zero extra shared URL chunks, which also prevents
/// denied `@public/*` URLs from leaking through barrel-re-exported shared chunks.
#[derive(Debug)]
struct VormaPublicAssetPlugin {
	public_assets: Arc<StaticPublicAssetProjection>,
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
		if let Some(key) = args.specifier.strip_prefix(PUBLIC_ASSET_SPECIFIER_PREFIX) {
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

/// Folds each module's pre-transform source digest into its emitted chunk hash
/// when client-visible sourcemaps (`File` or `Inline`) are enabled.
///
/// Rolldown computes chunk `[hash]` values before appending `//# sourceMappingURL=`,
/// so edits that change only TypeScript types, comments, or line numbers would
/// otherwise change the emitted chunk bytes (via an updated sourcemap URL or
/// inline map) without changing the immutable chunk filename.
#[derive(Debug, Default)]
struct VormaSourcemapHashPlugin {
	source_hashes: Arc<Mutex<BTreeMap<String, [u8; 32]>>>,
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
		for id in module_ids {
			if let Some(digest) = hashes.get(id) {
				hasher.update(&(id.len() as u64).to_le_bytes());
				hasher.update(id.as_bytes());
				hasher.update(digest);
			}
		}
		Ok(Some(hasher.finalize().to_hex().to_string()))
	}
}

/// Complete output of one Rolldown + LightningCSS client bundle pass.
#[derive(Clone, Debug)]
pub(crate) struct ClientBundleOutput {
	pub(crate) client_entry: ClientModuleMetadata,
	pub(crate) client_views: BTreeMap<String, ClientModuleMetadata>,
	pub(crate) error_views: BTreeMap<String, ClientModuleMetadata>,
	pub(crate) not_found_view: Option<ClientModuleMetadata>,
	pub(crate) immediate_packs: BTreeMap<String, ImmediatePackMetadata>,
	pub(crate) emitted_files: Vec<PublishedOutputFile>,
	pub(crate) watched_files: BTreeSet<PathBuf>,
}

/// Bundles `entry_file`, every unique view file in `view_files_by_pattern`,
/// any dedicated `not_found_view_file`, and every declared `immediate_pack`
/// into `out_public_dir` with Rolldown and LightningCSS.
pub(crate) async fn bundle_client(
	input: BundleClientInput<'_>,
) -> Result<ClientBundleOutput, BuildError> {
	let minify = input.mode == RuntimeMode::Prod;
	let css_tracker = Arc::new(Mutex::new(CssBuildTracker::default()));

	let mut unique_view_files: BTreeMap<PathBuf, String> = BTreeMap::new();
	let mut pattern_to_entry_name: BTreeMap<String, String> = BTreeMap::new();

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
			let next_index = unique_view_files.len();
			let entry_name = unique_view_files
				.entry(canonical)
				.or_insert_with(|| format!("view-{next_index}"))
				.clone();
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
			let entry_name = unique_view_files
				.entry(canonical)
				.or_insert_with(|| NOT_FOUND_VIEW_CHUNK_NAME.to_owned())
				.clone();
			Some(entry_name)
		}
		None => None,
	};

	let entry_canonical = std::fs::canonicalize(input.entry_file)
		.map_err(|err| BuildError::io(input.entry_file, err))?;
	let entry_module_id = entry_canonical.to_string_lossy().into_owned();

	let mut inputs = Vec::with_capacity(1 + unique_view_files.len());
	inputs.push(InputItem {
		name: Some(CLIENT_ENTRY_CHUNK_NAME.to_owned()),
		import: entry_module_id.clone(),
	});
	for (file_path, entry_name) in &unique_view_files {
		inputs.push(InputItem {
			name: Some(entry_name.clone()),
			import: file_path.to_string_lossy().into_owned(),
		});
	}
	let transform = build_transform_options(input.client, input.mode);
	let mode_name = match input.mode {
		RuntimeMode::Prod => "\"production\"",
		RuntimeMode::Dev => "\"development\"",
	};
	let (dev_flag, prod_flag) = match input.mode {
		RuntimeMode::Prod => ("false", "true"),
		RuntimeMode::Dev => ("true", "false"),
	};
	let mut merged_define: BTreeMap<String, String> = BTreeMap::from([
		("process.env.NODE_ENV".to_owned(), mode_name.to_owned()),
		("import.meta.env.MODE".to_owned(), mode_name.to_owned()),
		("import.meta.env.DEV".to_owned(), dev_flag.to_owned()),
		("import.meta.env.PROD".to_owned(), prod_flag.to_owned()),
	]);
	for (key, value) in &input.client.define {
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
	let define = Some(merged_define.into_iter().collect());
	let external = (!input.client.external.is_empty())
		.then(|| IsExternal::from(input.client.external.clone()));
	let sourcemap = match input.mode {
		RuntimeMode::Dev => Some(SourceMapType::File),
		RuntimeMode::Prod => match input.client.prod_sourcemap {
			ProdSourcemapMode::None => None,
			ProdSourcemapMode::File => Some(SourceMapType::File),
			ProdSourcemapMode::Inline => Some(SourceMapType::Inline),
			ProdSourcemapMode::Hidden => Some(SourceMapType::Hidden),
		},
	};

	let resolve_condition = match input.mode {
		RuntimeMode::Prod => RESOLVE_CONDITION_PRODUCTION,
		RuntimeMode::Dev => RESOLVE_CONDITION_DEVELOPMENT,
	};

	let minify_options = if minify {
		// Match `oxc_minifier`'s release-mode pass ceiling explicitly (`11` passes
		// after iteration `0`) so debug-profile build binaries do not panic on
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

	let options = BundlerOptions {
		input: Some(inputs),
		cwd: Some(input.root_dir.to_path_buf()),
		dir: Some(input.out_public_dir.to_string_lossy().into_owned()),
		platform: Some(Platform::Browser),
		format: Some(OutputFormat::Esm),
		resolve: Some(ResolveOptions {
			condition_names: Some(vec![resolve_condition.to_owned()]),
			..Default::default()
		}),
		entry_filenames: Some(ChunkFilenamesOutputOption::String(
			"[name]-[hash].js".to_owned(),
		)),
		chunk_filenames: Some(ChunkFilenamesOutputOption::String(
			"[name]-[hash].js".to_owned(),
		)),
		asset_filenames: Some(AssetFilenamesOutputOption::String(
			"[name]-[hash][extname]".to_owned(),
		)),
		sourcemap_filenames: Some(ChunkFilenamesOutputOption::String(
			"[name]-[hash].js.map".to_owned(),
		)),
		sourcemap,
		define,
		external,
		minify: Some(minify_options),
		optimization: Some(OptimizationOption {
			// Inlining `@public/*` constants across re-exports prevents denied
			// public asset URLs from leaking through barrel-re-exported shared chunks.
			inline_const: Some(InlineConstOption::Config(InlineConstConfig {
				mode: Some(InlineConstMode::All),
				pass: 3,
			})),
			..Default::default()
		}),
		transform: Some(transform),
		..Default::default()
	};

	let mut plugins = Vec::with_capacity(4 + input.client.extra_rolldown_plugins.len());
	plugins.push(VormaPublicAssetPlugin::new_shared(VormaPublicAssetPlugin {
		public_assets: Arc::clone(input.public_assets),
	}));
	plugins.push(VormaCssPlugin::new_shared(VormaCssPlugin {
		public_assets: Arc::clone(input.public_assets),
		serve_url_path_prefix: input.serve_url_path_prefix.to_owned(),
		minify,
		tracker: Arc::clone(&css_tracker),
	}));
	if matches!(sourcemap, Some(SourceMapType::File | SourceMapType::Inline)) {
		plugins.push(VormaSourcemapHashPlugin::new_shared(
			VormaSourcemapHashPlugin::default(),
		));
	}
	plugins.extend(input.client.extra_rolldown_plugins.iter().cloned());
	let mut bundler = Bundler::with_plugins(options, plugins)
		.map_err(|errs| BuildError::Bundle(format!("{errs:?}")))?;
	let bundle_output = bundler
		.write()
		.await
		.map_err(|errs| BuildError::Bundle(format!("{errs:?}")))?;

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
			} else {
				expected_public_sourcemaps.insert(map_filename.clone());
			}
		}
	}

	for asset in bundle_output.assets {
		match asset {
			Output::Chunk(chunk) => {
				let file_name = chunk.filename.to_string();
				let url = to_published_file_url(input.serve_url_path_prefix, &file_name);
				let hash_hex = blake3::hash(chunk.code.as_bytes()).to_hex().to_string();
				emitted_files.push(PublishedOutputFile {
					file_name: file_name.clone(),
					url,
					hash_hex,
				});
				if let Some(map_filename) = &chunk.sourcemap_filename
					&& is_hidden_sourcemap
				{
					move_hidden_sourcemap(
						input.out_public_dir,
						input.out_sourcemaps_dir,
						map_filename,
					)?;
				}
				chunks.push(chunk);
			}
			Output::Asset(file) => {
				let file_name = file.filename.to_string();
				if hidden_sourcemaps.contains(&file_name) {
					continue;
				}
				expected_public_sourcemaps.remove(&file_name);
				let url = to_published_file_url(input.serve_url_path_prefix, &file_name);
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

	let tracker = css_tracker
		.lock()
		.expect("CSS tracker lock is not poisoned");
	let watched_files = tracker.watched_files.clone();

	let chunks_by_filename: BTreeMap<String, Arc<OutputChunk>> = chunks
		.iter()
		.map(|chunk| (chunk.filename.to_string(), Arc::clone(chunk)))
		.collect();

	let mut entry_modules_by_name: BTreeMap<String, ClientModuleMetadata> = BTreeMap::new();
	for chunk in &chunks {
		if !chunk.is_entry {
			continue;
		}
		let module_meta = project_entry_chunk(
			chunk,
			&chunks_by_filename,
			&tracker,
			input.serve_url_path_prefix,
		);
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
	let immediate_packs =
		emit_immediate_packs(&input, &client_views, &error_views, &mut emitted_files)?;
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

	Ok(ClientBundleOutput {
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
	pub(crate) serve_url_path_prefix: &'a str,
	pub(crate) entry_file: &'a Path,
	pub(crate) contract: &'a DeclarationContractFile,
	pub(crate) view_files_by_pattern: &'a BTreeMap<String, PathBuf>,
	pub(crate) error_files_by_pattern: &'a BTreeMap<String, PathBuf>,
	pub(crate) not_found_view_file: Option<&'a Path>,
	pub(crate) client: &'a ClientConfig,
	pub(crate) public_assets: &'a Arc<StaticPublicAssetProjection>,
	pub(crate) mode: RuntimeMode,
}

fn move_hidden_sourcemap(
	out_public_dir: &Path,
	out_sourcemaps_dir: &Path,
	map_filename: &str,
) -> Result<(), BuildError> {
	let source = out_public_dir.join(map_filename);
	let destination = out_sourcemaps_dir.join(map_filename);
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
	let jsx = match &client.jsx {
		JsxMode::React => Some(Either::Right(JsxOptions {
			runtime: Some("automatic".to_owned()),
			import_source: Some("react".to_owned()),
			development: Some(is_dev),
			..Default::default()
		})),
		JsxMode::Automatic { import_source } => Some(Either::Right(JsxOptions {
			runtime: Some("automatic".to_owned()),
			import_source: import_source.clone(),
			development: Some(is_dev),
			..Default::default()
		})),
		JsxMode::Classic {
			pragma,
			pragma_frag,
		} => Some(Either::Right(JsxOptions {
			runtime: Some("classic".to_owned()),
			pragma: pragma.clone(),
			pragma_frag: pragma_frag.clone(),
			development: Some(is_dev),
			..Default::default()
		})),
		JsxMode::None => None,
	};
	BundlerTransformOptions {
		jsx,
		target: client.target.clone().map(Either::Left),
		..Default::default()
	}
}

fn project_entry_chunk(
	entry_chunk: &OutputChunk,
	chunks_by_filename: &BTreeMap<String, Arc<OutputChunk>>,
	tracker: &CssBuildTracker,
	serve_url_path_prefix: &str,
) -> ClientModuleMetadata {
	let entry_filename = entry_chunk.filename.as_str();
	let visited_order = static_chunk_imports(entry_filename, |file| {
		chunks_by_filename
			.get(file)
			.into_iter()
			.flat_map(|chunk| chunk.imports.iter().map(|id| id.as_str()))
	});
	let import_url = to_published_file_url(serve_url_path_prefix, entry_filename);
	let mut dep_urls = Vec::new();
	let mut included_modules = BTreeSet::new();

	for filename in visited_order {
		let Some(chunk) = chunks_by_filename.get(filename) else {
			continue;
		};
		if filename != entry_filename {
			dep_urls.push(to_published_file_url(serve_url_path_prefix, filename));
		}
		if let Some((url, importers)) = &tracker.lazy_runtime
			&& importers.contains(&chunk.preliminary_filename)
			&& !dep_urls.contains(url)
		{
			dep_urls.push(url.clone());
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
	views: &BTreeMap<String, ClientModuleMetadata>,
	error_views: &BTreeMap<String, ClientModuleMetadata>,
	emitted: &mut Vec<PublishedOutputFile>,
) -> Result<BTreeMap<String, ImmediatePackMetadata>, BuildError> {
	use vorma_contract::wire::{
		CompiledPatternWire, ImmediatePackRouteWire, PackGetEndpointWire, PackResolution,
	};
	let body = &input.contract.contract;
	let mut result = BTreeMap::new();
	if body.immediate_packs.is_empty() {
		return Ok(result);
	}
	let declarations: BTreeMap<_, _> = body
		.view_loaders
		.iter()
		.map(|view| {
			(
				&view.pattern,
				(
					true,
					view.search_shape.as_ref(),
					view.client_only_search_shape.as_ref(),
				),
			)
		})
		.chain(body.client_views.iter().map(|view| {
			(
				&view.pattern,
				(false, None, view.client_only_search_shape.as_ref()),
			)
		}))
		.collect();
	for pack in &body.immediate_packs {
		let mut imports = Vec::new();
		let mut routes = Vec::new();
		let mut dependencies = BTreeSet::new();
		let mut styles = BTreeSet::new();
		let members = pack
			.routes
			.iter()
			.map(|(pattern, &resolution)| (pattern, Some(resolution)));
		let exceptions = pack.server_views.iter().map(|pattern| (pattern, None));
		for (pattern, member) in members.chain(exceptions) {
			let (has_server_loader, search_shape, client_only_search_shape) =
				member.map_or((false, None, None), |_| declarations[pattern]);
			let compiled = vorma_contract::compile_view_pattern(pattern)
				.map_err(|error| BuildError::Contract(error.to_string()))?;
			let target = compiled.as_pattern();
			let module = member.and_then(|_| views.get(pattern));
			if let Some(module) = module {
				imports.push((pattern.as_str(), module.import_url.as_str()));
				dependencies.insert(module.import_url.clone());
				dependencies.extend(module.dep_urls.iter().cloned());
				styles.extend(module.css_bundle_urls.iter().cloned());
			}
			let route = ImmediatePackRouteWire {
				error_view: member
					.and_then(|_| error_views.get(pattern))
					.map(|module| vorma_contract::wire::ErrorViewWire::new(pattern, module)),
				pattern,
				resolution: member.unwrap_or(PackResolution::Server),
				compiled_pattern: CompiledPatternWire {
					pattern: (pattern != target.as_str()).then_some(target.as_str()),
					segments: target.segments(),
				},
				has_server_loader,
				search_shape,
				client_only_search_shape,
				css_bundles: module.map_or(&[], |view| view.css_bundle_urls.as_slice()),
			};
			routes.push(
				serde_json::to_string(&route)
					.map_err(|error| BuildError::Bundle(error.to_string()))?,
			);
		}
		let mut gets = Vec::new();
		for pattern in &pack.server_get_endpoints {
			let compiled =
				vorma_contract::compile_api_pattern(pattern).map_err(BuildError::Contract)?;
			let target = compiled.as_pattern();
			gets.push(
				serde_json::to_string(&PackGetEndpointWire {
					pattern: target.as_str(),
					segments: target.segments(),
					has_trailing_slash: target.has_trailing_slash(),
				})
				.map_err(|err| BuildError::Bundle(err.to_string()))?,
			);
		}
		let code = render_immediate_pack_module(&imports, &routes, &gets)?;
		let hash_hex = blake3::hash(code.as_bytes()).to_hex().to_string();
		let file_name = format!("{PACK_CHUNK_NAME_PREFIX}{}-{hash_hex}.js", pack.id);
		let import_url = to_published_file_url(input.serve_url_path_prefix, &file_name);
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
				css_bundle_urls: styles.into_iter().collect(),
			},
		);
	}
	Ok(result)
}

fn render_immediate_pack_module(
	entries: &[(&str, &str)],
	routes: &[String],
	gets: &[String],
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
	for (name, records) in [
		(PACK_ROUTES_EXPORT_NAME, routes),
		(PACK_GET_ENDPOINTS_EXPORT_NAME, gets),
	] {
		if records.is_empty() {
			continue;
		}
		let data = serde_json::to_string(&format!("[{}]", records.join(",")))
			.map_err(|error| BuildError::Bundle(error.to_string()))?;
		code.push_str(&format!("export const {name}=JSON.parse({data});\n"));
	}
	Ok(code)
}
