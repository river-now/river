//! Production build orchestration, standalone TypeScript generation (`gen`),
//! and atomic staging/promotion.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use crate::bundler::{BundleClientInput, ClientBundleOutput, bundle_client};
use crate::config::{ResolvedLayout, VormaBuildConfig, resolve_path};
use crate::contract::{
	BUILD_METADATA_FILE_NAME, BUILD_PUBLIC_DIR_NAME, PROD_LOCK_FILE_NAME, PROD_STAGING_DIR_PREFIX,
	RuntimeMode, STAGING_DIR_NAME, VERIFY_BUILD_DIR_ARG_PLACEHOLDER,
};
use crate::css::bundle_critical_css;
use crate::declaration_contract::{DeclarationContractFile, load_contract};
use crate::error::BuildError;
use crate::metadata::{
	AssembleMetadataInput, DevMetadataExtras, ServerBuildMetadata, assemble_metadata,
	compute_css_link_replacements, write_metadata_atomically,
};
use crate::process::{run_pre_build_hooks, run_supervised_command, substitute_or_append_arg};
use crate::public_assets::{
	collect_and_publish_static_public_assets, scan_static_public_assets_for_gen,
};
use crate::publication::{
	hash_staged_public_files, lock_output, promote_staged_build, prune_obsolete_dev_public_files,
};
use crate::tsgen::{
	ambient_types_path, render_ambient_types, render_generated_types,
	write_generated_types_atomically,
};

/// Summary returned after a successful production or development build pass.
#[derive(Clone, Debug)]
pub struct BuildSummary {
	/// Build ID written into `metadata.json`.
	pub client_build_id: String,
	/// Declarations hash read from the Rust server contract.
	pub declarations_hash: String,
	/// Final build directory containing `metadata.json` and `public/`.
	pub build_dir: PathBuf,
	/// Path to the written `vorma.gen.ts` file.
	pub ts_gen_out_file: PathBuf,
	/// Number of client view route patterns recorded in `metadata.json`.
	pub view_count: usize,
	/// Number of published files under `<build_dir>/public/`.
	pub published_file_count: usize,
	/// Elapsed wall-clock duration in milliseconds.
	pub duration_millis: u64,
}

/// Summary returned after a successful standalone [`generate`] pass.
#[derive(Clone, Debug)]
pub struct GenSummary {
	/// Declarations hash read from the Rust server contract.
	pub declarations_hash: String,
	/// Path to the written `vorma.gen.ts` file.
	pub ts_gen_out_file: PathBuf,
	/// Path to the sibling `vorma.gen.ambient.d.ts` file.
	pub ambient_types_out_file: PathBuf,
	/// Number of client view route patterns declared in the generated types.
	pub view_count: usize,
	/// Number of static public asset keys discovered under `static_public_assets.src_dir`.
	pub asset_count: usize,
	/// Elapsed wall-clock duration in milliseconds.
	pub duration_millis: u64,
}

/// Controls whether a development rebuild keeps the prior `client_build_id`
/// when only plain CSS bundle URLs changed so in-place `<link>` swaps do not
/// trigger build-skew reloads on subsequent client navigations.
pub(crate) enum DevMetadataReuse<'a> {
	NewBuildId,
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
	pub(crate) summary: BuildSummary,
	pub(crate) metadata: ServerBuildMetadata,
	pub(crate) watched_files: BTreeSet<PathBuf>,
	pub(crate) critical_css_sources: BTreeSet<PathBuf>,
	pub(crate) css_link_replacements: Option<Vec<(String, String)>>,
}

struct RemoveDirIfEmpty(PathBuf);

impl Drop for RemoveDirIfEmpty {
	fn drop(&mut self) {
		let _ = fs::remove_dir(&self.0);
	}
}

/// Removes abandoned `prod-*` staging directories left under `.vorma-staging/`
/// by crashed or `SIGKILL`ed builds. Callers must hold [`PROD_LOCK_FILE_NAME`].
fn sweep_abandoned_prod_staging_dirs(staging_parent: &Path) -> Result<(), BuildError> {
	let entries = match fs::read_dir(staging_parent) {
		Ok(entries) => entries,
		Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
		Err(err) => return Err(BuildError::io(staging_parent, err)),
	};
	for entry in entries {
		let entry = entry.map_err(|err| BuildError::io(staging_parent, err))?;
		let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
			continue;
		};
		if !name.starts_with(PROD_STAGING_DIR_PREFIX) {
			continue;
		}
		let path = entry.path();
		let file_type = entry
			.file_type()
			.map_err(|err| BuildError::io(&path, err))?;
		if file_type.is_dir() {
			fs::remove_dir_all(&path).map_err(|err| BuildError::io(&path, err))?;
		} else {
			fs::remove_file(&path).map_err(|err| BuildError::io(&path, err))?;
		}
	}
	let _ = fs::remove_dir(staging_parent);
	Ok(())
}

/// Generates `vorma.gen.ts` and its sibling `vorma.gen.ambient.d.ts` without
/// hashing/copying public assets or bundling browser chunks.
pub async fn generate(config: &VormaBuildConfig) -> Result<GenSummary, BuildError> {
	let started = Instant::now();
	let layout = config.resolve_layout(RuntimeMode::Prod)?;

	run_pre_build_hooks(&config.pre_build_hooks, &layout.root_dir).await?;
	layout.verify_entry_file_exists()?;
	let contract = load_contract(&config.contract, &layout.root_dir, &BTreeMap::new()).await?;
	let view_files = resolve_client_view_files(config, &layout, &contract)?;
	let not_found_view_file = resolve_not_found_view_file(&layout, &contract)?;
	resolve_error_view_files(&layout, &contract)?;
	let public_assets = match &layout.static_public_assets_src_dir {
		Some(src) => scan_static_public_assets_for_gen(src, &layout.root_dir)?,
		None => Default::default(),
	};

	let generated_types = render_generated_types(
		&contract,
		Some(&layout.entry_file),
		&view_files,
		not_found_view_file.as_deref(),
		&public_assets,
		&layout.ts_gen_out_file,
	)?;
	write_generated_types_atomically(&layout.ts_gen_out_file, &generated_types)?;
	let ambient_path = ambient_types_path(&layout.ts_gen_out_file);
	let ambient_types = render_ambient_types(&public_assets);
	write_generated_types_atomically(&ambient_path, &ambient_types)?;

	Ok(GenSummary {
		declarations_hash: contract.declarations_hash,
		ts_gen_out_file: layout.ts_gen_out_file,
		ambient_types_out_file: ambient_path,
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
	verify_staged_dir: F,
) -> Result<BuildSummary, BuildError>
where
	F: FnOnce(PathBuf) -> Fut,
	Fut: Future<Output = Result<(), BuildError>>,
{
	let started = Instant::now();
	let layout = config.resolve_layout(RuntimeMode::Prod)?;

	fs::create_dir_all(&layout.dist_dir).map_err(|err| BuildError::io(&layout.dist_dir, err))?;
	let _lock = lock_output(&layout.dist_dir, PROD_LOCK_FILE_NAME)?;
	let staging_parent = layout.dist_dir.join(STAGING_DIR_NAME);
	sweep_abandoned_prod_staging_dirs(&staging_parent)?;
	run_pre_build_hooks(&config.pre_build_hooks, &layout.root_dir).await?;
	layout.verify_client_inputs_exist()?;
	let contract = load_contract(&config.contract, &layout.root_dir, &BTreeMap::new()).await?;

	fs::create_dir_all(&staging_parent).map_err(|err| BuildError::io(&staging_parent, err))?;
	let _cleanup_staging_parent = RemoveDirIfEmpty(staging_parent.clone());
	let stage = tempfile::Builder::new()
		.prefix(PROD_STAGING_DIR_PREFIX)
		.tempdir_in(&staging_parent)
		.map_err(|err| BuildError::io(&staging_parent, err))?;
	let stage_path = stage.path().join("build");
	let stage_dir = stage_path.as_path();

	let mut pass = run_build_into_dir(BuildPassInput {
		config,
		layout: &layout,
		contract: &contract,
		mode: RuntimeMode::Prod,
		target_build_dir: stage_dir,
		dev_extras: DevMetadataExtras::default(),
		metadata_reuse: DevMetadataReuse::NewBuildId,
		started,
	})
	.await?;

	let expected_public_hashes = hash_staged_public_files(stage_dir, &pass.metadata)?;

	verify_staged_dir(stage_dir.to_owned()).await?;

	if let Some(verify_cmd) = &config.verify_server_cmd {
		let resolved_cmd = substitute_or_append_arg(
			verify_cmd,
			VERIFY_BUILD_DIR_ARG_PLACEHOLDER,
			&stage_dir.to_string_lossy(),
		);
		run_supervised_command(&resolved_cmd, &layout.root_dir, &BTreeMap::new()).await?;
	}

	promote_staged_build(
		stage_dir,
		&layout.build_dir,
		&pass.metadata,
		&expected_public_hashes,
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
	let target_sourcemaps_dir = target_build_dir.join(crate::contract::BUILD_SOURCEMAPS_DIR_NAME);
	let target_metadata_path = target_build_dir.join(BUILD_METADATA_FILE_NAME);
	let view_files = resolve_client_view_files(config, layout, contract)?;
	let not_found_view_file = resolve_not_found_view_file(layout, contract)?;

	let public_assets = Arc::new(match &layout.static_public_assets_src_dir {
		Some(src) => collect_and_publish_static_public_assets(
			src,
			&layout.root_dir,
			&target_public_dir,
			&layout.serve_url_path_prefix,
		)?,
		None => {
			fs::create_dir_all(&target_public_dir)
				.map_err(|err| BuildError::io(&target_public_dir, err))?;
			Default::default()
		}
	});

	let generated_types = render_generated_types(
		contract,
		Some(&layout.entry_file),
		&view_files,
		not_found_view_file.as_deref(),
		&public_assets,
		&layout.ts_gen_out_file,
	)?;
	write_generated_types_atomically(&layout.ts_gen_out_file, &generated_types)?;
	let ambient_path = ambient_types_path(&layout.ts_gen_out_file);
	let ambient_types = render_ambient_types(&public_assets);
	write_generated_types_atomically(&ambient_path, &ambient_types)?;

	let minify = mode == RuntimeMode::Prod;
	let (critical_css, critical_sources) = bundle_critical_css(
		layout.critical_css_file.as_deref(),
		minify,
		&public_assets.urls_by_key,
	)?;

	let ClientBundleOutput {
		client_entry,
		client_views,
		error_views,
		not_found_view,
		immediate_packs,
		emitted_files,
		watched_files,
	} = bundle_client(BundleClientInput {
		root_dir: &layout.root_dir,
		out_public_dir: &target_public_dir,
		out_sourcemaps_dir: &target_sourcemaps_dir,
		serve_url_path_prefix: &layout.serve_url_path_prefix,
		entry_file: &layout.entry_file,
		contract,
		view_files_by_pattern: &view_files,
		error_files_by_pattern: &resolve_error_view_files(layout, contract)?,
		not_found_view_file: not_found_view_file.as_deref(),
		client: &config.client,
		public_assets: &public_assets,
		mode,
	})
	.await?;
	let keeps_hidden_sourcemaps = mode == RuntimeMode::Prod
		&& config.client.prod_sourcemap == crate::config::ProdSourcemapMode::Hidden;
	if !keeps_hidden_sourcemaps && target_sourcemaps_dir.exists() {
		fs::remove_dir_all(&target_sourcemaps_dir)
			.map_err(|err| BuildError::io(&target_sourcemaps_dir, err))?;
	}

	let mut metadata = assemble_metadata(AssembleMetadataInput {
		mode,
		serve_url_path_prefix: &layout.serve_url_path_prefix,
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
	let css_link_replacements = match metadata_reuse {
		DevMetadataReuse::NewBuildId => None,
		DevMetadataReuse::PreserveIfPlainCssOnly(previous) => {
			let replacements = compute_css_link_replacements(previous, &metadata);
			if replacements.is_some() {
				metadata.client_build_id = previous.client_build_id.clone();
			}
			replacements
		}
	};
	write_metadata_atomically(&target_metadata_path, &target_public_dir, &metadata)?;
	if mode == RuntimeMode::Dev {
		prune_obsolete_dev_public_files(&target_public_dir, &metadata)?;
	}

	let summary = BuildSummary {
		client_build_id: metadata.client_build_id.clone(),
		declarations_hash: metadata.declarations_hash.clone(),
		build_dir: target_build_dir.to_path_buf(),
		ts_gen_out_file: layout.ts_gen_out_file.clone(),
		view_count: metadata.client_views.len(),
		published_file_count: metadata.static_public_asset_file_names.len(),
		duration_millis: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
	};

	Ok(BuildPassOutput {
		summary,
		metadata,
		watched_files,
		critical_css_sources: critical_sources,
		css_link_replacements,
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
		.view_loaders
		.iter()
		.map(|loader| (&loader.pattern, loader.client_view_file.as_deref()))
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
			.map(PathBuf::as_path)
			.or_else(|| declared_file.map(Path::new))
		{
			merged.insert(pattern.clone(), resolve_path(&layout.root_dir, file));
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
	crate::declaration_contract::validate_views(&contract.contract, &merged)?;
	Ok(merged)
}

fn resolve_error_view_files(
	layout: &ResolvedLayout,
	contract: &DeclarationContractFile,
) -> Result<BTreeMap<String, PathBuf>, BuildError> {
	contract
		.contract
		.error_views
		.iter()
		.map(|(pattern, file)| {
			let path = resolve_path(&layout.root_dir, Path::new(file));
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
	let resolved = resolve_path(&layout.root_dir, Path::new(file));
	if !resolved.is_file() {
		return Err(BuildError::InvalidConfig(format!(
			"not-found client view file does not exist: {}",
			resolved.display()
		)));
	}
	Ok(Some(resolved))
}
