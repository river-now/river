//! Production build orchestration, standalone TypeScript generation (`tsgen`),
//! and atomic staging/promotion.

use primitives_rs::fs::{Dir, DirEntryKind, RelativePath};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::bundler::{
	BundleClientInput, ClientBundleOutput, DevGraph, ModuleRevisions, bundle_client,
};
use crate::config::{ResolvedLayout, VormaBuildConfig, normalize_lexical_path};
use crate::contract::{
	BUILD_PUBLIC_DIR_NAME, PROD_LOCK_FILE_NAME, PROD_STAGING_DIR_PREFIX, RuntimeMode,
	STAGING_DIR_NAME, VERIFY_BUILD_DIR_ARG_PLACEHOLDER,
};
use crate::css::bundle_critical_css;
use crate::declaration_contract::{DeclarationContractFile, load_contract};
use crate::error::BuildError;
use crate::metadata::{
	AssembleMetadataInput, DevMetadataExtras, ServerBuildMetadata, assemble_metadata,
	compute_css_link_replacements, write_metadata_atomically,
};
use crate::process::{run_pre_build_hooks, run_supervised_command, substitute_or_append_path};
use crate::public_assets::{
	collect_and_publish_static_public_assets, scan_static_public_assets_for_tsgen,
};
use crate::publication::{hash_staged_public_files, lock_output, publish_build};
use crate::tsgen::{GeneratedTypesInput, render_generated_types, write_generated_modules};

/// Summary returned after a successful production or development build pass.
#[derive(Clone, Debug)]
pub struct BuildSummary {
	/// Build ID written into `metadata.json`.
	pub client_build_id: String,
	/// Declarations hash read from the Rust server contract.
	pub declarations_hash: String,
	/// Final build directory containing `metadata.json` and `public/`.
	pub build_dir: PathBuf,
	/// Path to the written `vorma.gen.app.ts` file.
	pub client_module_out_file: PathBuf,
	/// Path to the sibling `vorma.gen.assets.ts` file.
	pub asset_module_out_file: PathBuf,
	/// Path to the sibling type-only checks. Include this file in the TypeScript project.
	pub check_module_out_file: PathBuf,
	/// Number of client view route patterns recorded in `metadata.json`.
	pub view_count: usize,
	/// Number of published files under `<build_dir>/public/`.
	pub published_file_count: usize,
	/// Elapsed wall-clock duration in milliseconds.
	pub duration_millis: u64,
}

/// Summary returned after a successful standalone [`generate_typescript`] pass.
#[derive(Clone, Debug)]
pub struct TsgenSummary {
	/// Declarations hash read from the Rust server contract.
	pub declarations_hash: String,
	/// Path to the written `vorma.gen.app.ts` file.
	pub client_module_out_file: PathBuf,
	/// Path to the sibling `vorma.gen.assets.ts` file.
	pub asset_module_out_file: PathBuf,
	/// Path to the sibling type-only checks. Include this file in the TypeScript project.
	pub check_module_out_file: PathBuf,
	/// Number of client view route patterns declared in the generated types.
	pub view_count: usize,
	/// Number of static public asset keys discovered under `static_public_assets.src_dir`.
	pub asset_count: usize,
	/// Elapsed wall-clock duration in milliseconds.
	pub duration_millis: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LiveUpdate {
	Styles(Vec<(String, String)>),
	Views,
}

/// Keep the document's build ID only when it can adopt the new assets.
pub(crate) enum DevMetadataReuse<'a> {
	NewBuildId,
	PreserveIfOnlyViewsChanged(&'a ServerBuildMetadata),
	PreserveIfPlainCssOnly(&'a ServerBuildMetadata),
}

/// Inputs for [`run_build_into_dir`].
pub(crate) struct BuildPassInput<'a> {
	pub(crate) config: &'a VormaBuildConfig,
	pub(crate) layout: &'a ResolvedLayout,
	pub(crate) contract: &'a DeclarationContractFile,
	pub(crate) mode: RuntimeMode,
	pub(crate) target_build_dir: &'a Path,
	pub(crate) dev_extras: DevMetadataExtras,
	pub(crate) metadata_reuse: DevMetadataReuse<'a>,
	pub(crate) started: Instant,
}

/// Internal result of one build pass used by both [`build`] and [`crate::dev`].
pub(crate) struct BuildPassOutput {
	pub(crate) graph: Option<DevGraph>,
	pub(crate) module_revisions: ModuleRevisions,
	pub(crate) summary: BuildSummary,
	pub(crate) metadata: ServerBuildMetadata,
	pub(crate) watched_files: BTreeSet<PathBuf>,
	pub(crate) critical_css_sources: BTreeSet<PathBuf>,
	pub(crate) live_update: Option<LiveUpdate>,
}

struct StagingParent {
	dist: Dir,
	name: RelativePath,
}

impl Drop for StagingParent {
	fn drop(&mut self) {
		let _ = self.dist.remove_dir(&self.name);
	}
}

/// The production lock reserves the staging namespace across builds.
fn sweep_abandoned_prod_staging_dirs(staging: &Dir) -> Result<(), BuildError> {
	let failed =
		|err: std::io::Error| BuildError::Publication(format!("reading staging directory: {err}"));
	for entry in staging.read_dir().map_err(failed)? {
		let entry = entry.map_err(failed)?;
		if entry
			.file_name()
			.to_str()
			.is_some_and(|name| name.starts_with(PROD_STAGING_DIR_PREFIX))
			&& entry.kind().map_err(failed)? == DirEntryKind::Dir
		{
			let path = entry
				.relative_path()
				.map_err(|err| BuildError::Publication(err.to_string()))?;
			staging
				.remove_dir_all(&path)
				.map_err(|err| BuildError::io(path.as_path(), err))?;
		}
	}
	Ok(())
}

/// Everything needed to generate a typed API client. Both API-only and
/// full applications expose the same endpoint contract.
#[derive(Debug, Clone)]
pub struct ApiTypescriptConfig {
	/// Working directory for server commands and relative output paths.
	pub root_dir: PathBuf,
	/// Declarations exported by an ApiApp or App.
	pub contract: crate::ContractSource,
	/// Directory in which to write the generated API module.
	pub tsgen_out_dir: PathBuf,
}

/// The result of generating a standalone API client.
#[derive(Debug, Clone)]
pub struct ApiTypescriptSummary {
	/// Endpoint versions indexed by HTTP method, one space and the declared pattern.
	pub endpoint_versions: std::collections::BTreeMap<String, String>,
	/// Path to the generated standalone TypeScript client.
	pub api_module_out_file: PathBuf,
}

/// Generate an API client without an entry, UI adapter, browser build, or asset directory.
pub async fn generate_api_typescript(
	config: &ApiTypescriptConfig,
) -> Result<ApiTypescriptSummary, BuildError> {
	generate_api_typescript_until_cancelled(config, &CancellationToken::new()).await
}

pub(crate) async fn generate_api_typescript_until_cancelled(
	config: &ApiTypescriptConfig,
	cancel: &CancellationToken,
) -> Result<ApiTypescriptSummary, BuildError> {
	let root_dir =
		fs::canonicalize(&config.root_dir).map_err(|err| BuildError::io(&config.root_dir, err))?;
	if !root_dir.is_dir() || config.tsgen_out_dir.as_os_str().is_empty() {
		return Err(BuildError::InvalidConfig(
			"API generation requires a project directory and an output directory".into(),
		));
	}
	let contract = load_contract(&config.contract, &root_dir, cancel)
		.await?
		.declaration;
	let api_module_out_file = normalize_lexical_path(&root_dir.join(&config.tsgen_out_dir))
		.join(crate::contract::API_MODULE_FILE_NAME);
	let versions = contract
		.contract
		.client_contract()
		.map_err(|error| BuildError::Contract(error.to_string()))?;
	let source = crate::tsgen::render_api_typescript(&contract.contract, &versions)?;
	crate::tsgen::write_generated_types_atomically(&[(&api_module_out_file, &source)])?;
	Ok(ApiTypescriptSummary {
		endpoint_versions: versions.endpoint_versions,
		api_module_out_file,
	})
}

/// Generates client, asset, and export check modules without
/// copying public assets or bundling browser chunks. Compiler-referenced
/// assets are hashed to check agreement with Rust declarations.
pub async fn generate_typescript(config: &VormaBuildConfig) -> Result<TsgenSummary, BuildError> {
	generate_typescript_until_cancelled(config, &CancellationToken::new()).await
}

pub(crate) async fn generate_typescript_until_cancelled(
	config: &VormaBuildConfig,
	cancel: &CancellationToken,
) -> Result<TsgenSummary, BuildError> {
	let started = Instant::now();
	let layout = config.resolve_layout(RuntimeMode::Prod)?;

	run_pre_build_hooks(&config.pre_build_hooks, &layout.root_dir, cancel).await?;
	layout.verify_entry_file_exists()?;
	let contract = load_contract(&config.contract, &layout.root_dir, cancel)
		.await?
		.declaration;
	let view_files = resolve_client_view_files(config, &layout, &contract)?;
	let not_found_view_file = resolve_not_found_view_file(config, &layout, &contract)?;
	let error_files = resolve_error_view_files(config, &layout, &contract)?;
	let public_assets = match &layout.static_public_assets_src_dir {
		Some(src) => scan_static_public_assets_for_tsgen(
			src,
			&layout.asset_boundary()?,
			&contract.contract.required_public_assets,
		)?,
		None => Default::default(),
	};

	public_assets.verify_references(&contract.contract.required_public_assets)?;
	let generated_types = render_generated_types(GeneratedTypesInput {
		contract: &contract,
		client_entry_file: Some(&layout.entry_file),
		view_files_by_pattern: &view_files,
		error_view_files: &error_files,
		not_found_view_file: not_found_view_file.as_deref(),
		client_module_out_file: &layout.client_module_out_file,
		ui_adapter: config.client.ui_adapter,
	})?;
	let assets_path = write_generated_modules(
		&layout.client_module_out_file,
		generated_types,
		&public_assets,
	)?;

	Ok(TsgenSummary {
		declarations_hash: contract.declarations_hash,
		check_module_out_file: crate::tsgen::check_module_path(&layout.client_module_out_file),
		client_module_out_file: layout.client_module_out_file,
		asset_module_out_file: assets_path,
		view_count: view_files.len(),
		asset_count: public_assets.assets.len(),
		duration_millis: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
	})
}

/// Runs a complete production build, stages artifacts under `<dist_dir>/.vorma-staging`,
/// optionally runs `verify_server_cmd`, and publishes the build under `<dist_dir>/prod`.
/// Use a separate dist directory for each deployment. A build can remove files from the
/// preceding build in the same directory, and a running production app still uses those files.
pub async fn build(config: &VormaBuildConfig) -> Result<BuildSummary, BuildError> {
	build_with_verifier(config, |_stage_dir| async { Ok(()) }).await
}

/// Runs a complete production build with an explicit in-process async verifier
/// callback (for example `|stage_dir| async move { declare_app().verify_build_dir(&stage_dir).await... }`)
/// run against the staged build directory before publication under `<dist_dir>/prod`.
/// Use a separate dist directory for each deployment as required by [`build`].
pub async fn build_with_verifier<F, Fut>(
	config: &VormaBuildConfig,
	verify_staged_dir_fn: F,
) -> Result<BuildSummary, BuildError>
where
	F: FnOnce(PathBuf) -> Fut,
	Fut: Future<Output = Result<(), BuildError>>,
{
	build_with_verifier_until_cancelled(config, verify_staged_dir_fn, &CancellationToken::new())
		.await
}

pub(crate) async fn build_with_verifier_until_cancelled<F, Fut>(
	config: &VormaBuildConfig,
	verify_staged_dir_fn: F,
	cancel: &CancellationToken,
) -> Result<BuildSummary, BuildError>
where
	F: FnOnce(PathBuf) -> Fut,
	Fut: Future<Output = Result<(), BuildError>>,
{
	let started = Instant::now();
	let layout = config.resolve_layout(RuntimeMode::Prod)?;

	fs::create_dir_all(&layout.dist_dir).map_err(|err| BuildError::io(&layout.dist_dir, err))?;
	let lock = lock_output(&layout.dist_dir, PROD_LOCK_FILE_NAME)?;
	let staging_parent = layout.dist_dir.join(STAGING_DIR_NAME);
	crate::publication::prepare_output_dir(&layout.dist_dir, &staging_parent)?;
	let cleanup = StagingParent {
		dist: crate::publication::validate_output_lock(
			&lock,
			&layout.dist_dir,
			PROD_LOCK_FILE_NAME,
		)?,
		name: RelativePath::new(STAGING_DIR_NAME).expect("staging directory"),
	};
	let staging = cleanup
		.dist
		.open_dir(&cleanup.name)
		.map_err(|err| BuildError::io(&staging_parent, err))?;
	sweep_abandoned_prod_staging_dirs(&staging)?;
	run_pre_build_hooks(&config.pre_build_hooks, &layout.root_dir, cancel).await?;
	layout.verify_client_inputs_exist()?;
	let loaded = load_contract(&config.contract, &layout.root_dir, cancel).await?;
	let contract = &loaded.declaration;

	crate::publication::validate_output_lock(&lock, &layout.dist_dir, PROD_LOCK_FILE_NAME)?;
	let stage = crate::publication::BuildStage::new(&staging_parent, PROD_STAGING_DIR_PREFIX)?;
	let stage_path = stage.path().join("build");
	let stage_dir = stage_path.as_path();

	let mut pass = run_build_into_dir(BuildPassInput {
		config,
		layout: &layout,
		contract,
		mode: RuntimeMode::Prod,
		target_build_dir: stage_dir,
		dev_extras: DevMetadataExtras::default(),
		metadata_reuse: DevMetadataReuse::NewBuildId,
		started,
	})
	.await?;

	let expected_public_hashes = hash_staged_public_files(stage_dir, &pass.metadata)?;
	let expected_maps = (config.client.prod_sourcemap_mode
		== crate::config::ProdSourcemapMode::Hidden)
		.then(|| crate::publication::record_staged_maps(stage_dir))
		.transpose()?;

	verify_staged_dir_fn(stage_dir.to_owned()).await?;

	if let Some(verify_cmd) = &config.verify_server_cmd {
		let resolved_cmd =
			substitute_or_append_path(verify_cmd, VERIFY_BUILD_DIR_ARG_PLACEHOLDER, stage_dir);
		run_supervised_command(&resolved_cmd, &layout.root_dir, &BTreeMap::new(), cancel).await?;
	}

	loaded.verify_staged(stage_dir, &layout, cancel).await?;
	if cancel.is_cancelled() {
		return Err(BuildError::Interrupted);
	}
	publish_build(
		&lock,
		stage_dir,
		&layout.build_dir,
		&pass.metadata,
		&expected_public_hashes,
		expected_maps.as_ref(),
	)?;
	drop(stage);

	pass.summary.build_dir = layout.build_dir;
	pass.summary.duration_millis = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
	Ok(pass.summary)
}

/// Runs one build pass directly into `input.target_build_dir`.
pub(crate) async fn run_build_into_dir(
	input: BuildPassInput<'_>,
) -> Result<BuildPassOutput, BuildError> {
	run_incremental_build_into_dir(input, None, ModuleRevisions::default()).await
}

pub(crate) async fn run_incremental_build_into_dir(
	input: BuildPassInput<'_>,
	previous: Option<(DevGraph, &[PathBuf])>,
	previous_revisions: ModuleRevisions,
) -> Result<BuildPassOutput, BuildError> {
	let BuildPassInput {
		config,
		layout,
		contract,
		mode,
		target_build_dir,
		dev_extras,
		metadata_reuse,
		started,
	} = input;
	layout.verify_client_inputs_exist()?;
	let target_public_dir = target_build_dir.join(BUILD_PUBLIC_DIR_NAME);
	crate::publication::prepare_output_dir(&layout.dist_dir, &target_public_dir)?;
	let target_sourcemaps_dir = target_build_dir.join(crate::contract::BUILD_SOURCEMAPS_DIR_NAME);

	let view_files = resolve_client_view_files(config, layout, contract)?;
	let error_files = resolve_error_view_files(config, layout, contract)?;
	let not_found_view_file = resolve_not_found_view_file(config, layout, contract)?;

	let public_assets = Arc::new(match &layout.static_public_assets_src_dir {
		Some(src) => collect_and_publish_static_public_assets(
			src,
			&layout.asset_boundary()?,
			&target_public_dir,
			&layout.asset_base_url,
		)?,
		None => Default::default(),
	});

	public_assets.verify_references(&contract.contract.required_public_assets)?;
	let generated_types = render_generated_types(GeneratedTypesInput {
		contract,
		client_entry_file: Some(&layout.entry_file),
		view_files_by_pattern: &view_files,
		error_view_files: &error_files,
		not_found_view_file: not_found_view_file.as_deref(),
		client_module_out_file: &layout.client_module_out_file,
		ui_adapter: config.client.ui_adapter,
	})?;
	let assets_path = write_generated_modules(
		&layout.client_module_out_file,
		generated_types,
		&public_assets,
	)?;

	let minify = mode == RuntimeMode::Prod;
	let (critical_css, critical_sources) = bundle_critical_css(
		layout.critical_css_file.as_deref(),
		minify,
		&public_assets.urls_by_key,
	)?;

	let ClientBundleOutput {
		graph,
		module_revisions,
		client_entry,
		client_views,
		error_views,
		not_found_view,
		immediate_packs,
		emitted_files,
		watched_files,
	} = bundle_client(
		BundleClientInput {
			root_dir: &layout.root_dir,
			out_public_dir: &target_public_dir,
			out_sourcemaps_dir: &target_sourcemaps_dir,
			asset_base_url: &layout.asset_base_url,
			entry_file: &layout.entry_file,
			client_module_out_file: &layout.client_module_out_file,
			contract,
			view_files_by_pattern: &view_files,
			error_files_by_pattern: &error_files,
			not_found_view_file: not_found_view_file.as_deref(),
			client: &config.client,
			public_assets: &public_assets,
			mode,
			dev_revision: dev_extras.revision,
			previous_revisions,
			refresh_renderer: layout.refresh_renderer,
		},
		previous,
	)
	.await?;

	let mut metadata = assemble_metadata(AssembleMetadataInput {
		mode,
		asset_base_url: &layout.asset_base_url,
		contract,
		public_assets: &public_assets,
		emitted_files: &emitted_files,
		critical_css,
		client_entry,
		client_views,
		error_views,
		not_found_view,
		immediate_packs,
		dev_extras,
	})?;
	let live_update = match metadata_reuse {
		DevMetadataReuse::NewBuildId => None,
		DevMetadataReuse::PreserveIfPlainCssOnly(previous) => {
			let replacements = compute_css_link_replacements(previous, &metadata);
			if replacements.is_some() {
				metadata.client_build_id = previous.client_build_id.clone();
			}
			replacements.map(LiveUpdate::Styles)
		}
		DevMetadataReuse::PreserveIfOnlyViewsChanged(previous) => {
			crate::metadata::only_view_modules_changed(previous, &metadata).then(|| {
				metadata
					.client_build_id
					.clone_from(&previous.client_build_id);
				LiveUpdate::Views
			})
		}
	};
	write_metadata_atomically(
		&primitives_rs::fs::Dir::open(target_build_dir)
			.map_err(|err| BuildError::io(target_build_dir, err))?,
		&metadata,
	)?;

	let summary = BuildSummary {
		client_build_id: metadata.client_build_id.clone(),
		declarations_hash: metadata.declarations_hash.clone(),
		build_dir: target_build_dir.to_path_buf(),
		check_module_out_file: crate::tsgen::check_module_path(&layout.client_module_out_file),
		client_module_out_file: layout.client_module_out_file.clone(),
		asset_module_out_file: assets_path,
		view_count: metadata.client_views.len(),
		published_file_count: metadata.static_public_asset_file_names.len(),
		duration_millis: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
	};

	Ok(BuildPassOutput {
		graph,
		module_revisions,
		summary,
		metadata,
		watched_files,
		critical_css_sources: critical_sources,
		live_update,
	})
}

/// Combines client view file declarations from the Rust contract with explicit
/// overrides from [`crate::ClientConfig::client_views`].
pub(crate) fn resolve_client_view_files(
	config: &VormaBuildConfig,
	layout: &ResolvedLayout,
	contract: &DeclarationContractFile,
) -> Result<BTreeMap<String, PathBuf>, BuildError> {
	let mut merged = BTreeMap::new();
	for (pattern, declared_file) in contract
		.contract
		.server_view_loaders
		.iter()
		.map(|server_loader| {
			(
				&server_loader.pattern,
				server_loader.client_view_file.as_deref(),
			)
		})
		.chain(
			contract
				.contract
				.client_views
				.iter()
				.map(|view| (&view.pattern, Some(view.client_view_file.as_str()))),
		) {
		if let Some(file) = config
			.client
			.client_views
			.get(pattern)
			.cloned()
			.or_else(|| declared_file.map(|file| declared_view_path(config, file)))
		{
			merged.insert(pattern.clone(), layout.resolve_path(&file));
		}
	}
	if let Some(unknown) = config
		.client
		.client_views
		.keys()
		.find(|pattern| !merged.contains_key(*pattern))
	{
		return Err(BuildError::InvalidConfig(format!(
			"client view override for {unknown:?} requires a route declared by the server"
		)));
	}
	for (pattern, path) in &merged {
		if !path.is_file() {
			return Err(BuildError::InvalidConfig(format!(
				"client view file for pattern {pattern:?} does not exist: {}",
				path.display()
			)));
		}
	}
	contract
		.contract
		.validate_pack_modules(&merged)
		.map_err(BuildError::Contract)?;
	Ok(merged)
}

fn declared_view_path(config: &VormaBuildConfig, file: &str) -> PathBuf {
	config
		.client
		.map_view_file_fn
		.as_ref()
		.map_or_else(|| PathBuf::from(file), |map_fn| map_fn.map(Path::new(file)))
}

fn resolve_error_view_files(
	config: &VormaBuildConfig,
	layout: &ResolvedLayout,
	contract: &DeclarationContractFile,
) -> Result<BTreeMap<String, PathBuf>, BuildError> {
	contract
		.contract
		.error_views
		.iter()
		.map(|(pattern, file)| {
			let path = layout.resolve_path(&declared_view_path(config, file));
			if !path.is_file() {
				return Err(BuildError::InvalidConfig(format!(
					"error view file for pattern {pattern:?} does not exist: {}",
					path.display()
				)));
			}
			Ok((pattern.clone(), path))
		})
		.collect()
}

fn resolve_not_found_view_file(
	config: &VormaBuildConfig,
	layout: &ResolvedLayout,
	contract: &DeclarationContractFile,
) -> Result<Option<PathBuf>, BuildError> {
	let Some(file) = contract
		.contract
		.not_found_view
		.as_ref()
		.and_then(|view| view.client_view_file.as_deref())
	else {
		return Ok(None);
	};
	let resolved = layout.resolve_path(&declared_view_path(config, file));
	if !resolved.is_file() {
		return Err(BuildError::InvalidConfig(format!(
			"not-found client view file does not exist: {}",
			resolved.display()
		)));
	}
	Ok(Some(resolved))
}
