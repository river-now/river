//! Build metadata (`metadata.json`) assembly, `clientBuildId` hashing, and atomic publication.

use std::collections::{BTreeMap, BTreeSet};

use primitives_rs::fs::{Dir, Durability, Permissions, RelativePath, WriteMode, WriteOptions};
use serde::Serialize;

use crate::contract::{BUILD_METADATA_FILE_NAME, BUILD_PUBLIC_DIR_NAME};
use crate::contract::{
	BUILD_METADATA_FORMAT_VERSION, BuildMetadataDocument, ClientModuleMetadata, DevCspMetadata,
	ImmediatePackMetadata, RuntimeMode, is_valid_published_file_name,
};
use crate::declaration_contract::DeclarationContractFile;
use crate::error::BuildError;
use crate::public_assets::StaticPublicAssetProjection;

pub(crate) type ServerBuildMetadata = BuildMetadataDocument;

/// One published file under `<build_dir>/public/`.
#[derive(Clone, Debug)]
pub(crate) struct PublishedOutputFile {
	pub(crate) file_name: String,
	pub(crate) url: String,
	pub(crate) hash_hex: String,
}

/// Optional development HTML and CSP fields injected into `dist/dev/metadata.json`.
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct DevMetadataExtras {
	pub(crate) revision: u64,
	pub(crate) dev_head_html: Option<String>,
	pub(crate) dev_body_html: Option<String>,
	pub(crate) dev_csp: Option<DevCspMetadata>,
}

/// Typed input hashed to compute `clientBuildId`.
///
/// Field declaration order is fixed alphabetically so the hash does not depend
/// on `serde_json/preserve_order` feature unification across workspace crates.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BuildIdInput<'a> {
	client_entry: &'a ClientModuleMetadata,
	client_views: &'a BTreeMap<String, ClientModuleMetadata>,
	critical_css: &'a str,
	declarations_hash: &'a str,
	#[serde(skip_serializing_if = "Option::is_none")]
	dev: Option<&'a DevMetadataExtras>,
	#[serde(skip_serializing_if = "BTreeMap::is_empty")]
	error_views: &'a BTreeMap<String, ClientModuleMetadata>,
	files: &'a [(&'a str, &'a str)],
	#[serde(skip_serializing_if = "BTreeMap::is_empty")]
	immediate_packs: &'a BTreeMap<String, ImmediatePackMetadata>,
	#[serde(skip_serializing_if = "Option::is_none")]
	not_found_view: Option<&'a ClientModuleMetadata>,
	runtime_mode: RuntimeMode,
	serve_prefix: &'a str,
	version: u32,
}

/// Inputs for [`assemble_metadata`].
pub(crate) struct AssembleMetadataInput<'a> {
	pub(crate) mode: RuntimeMode,
	pub(crate) asset_base_url: &'a str,
	pub(crate) contract: &'a DeclarationContractFile,
	pub(crate) public_assets: &'a StaticPublicAssetProjection,
	pub(crate) emitted_files: &'a [PublishedOutputFile],
	pub(crate) critical_css: String,
	pub(crate) client_entry: ClientModuleMetadata,
	pub(crate) client_views: BTreeMap<String, ClientModuleMetadata>,
	pub(crate) error_views: BTreeMap<String, ClientModuleMetadata>,
	pub(crate) not_found_view: Option<ClientModuleMetadata>,
	pub(crate) immediate_packs: BTreeMap<String, ImmediatePackMetadata>,
	pub(crate) dev_extras: DevMetadataExtras,
}

/// Assembles and validates `ServerBuildMetadata`, checking every output filename
/// and computing a deterministic BLAKE3 `clientBuildId`.
pub(crate) fn assemble_metadata(
	input: AssembleMetadataInput<'_>,
) -> Result<ServerBuildMetadata, BuildError> {
	let AssembleMetadataInput {
		mode,
		asset_base_url,
		contract,
		public_assets,
		emitted_files,
		critical_css,
		client_entry,
		client_views,
		error_views,
		not_found_view,
		immediate_packs,
		dev_extras,
	} = input;
	let mut files_by_name: BTreeMap<String, PublishedOutputFile> = BTreeMap::new();
	let mut seen_urls: BTreeSet<String> = BTreeSet::new();

	let all_outputs = public_assets
		.assets
		.iter()
		.map(|asset| PublishedOutputFile {
			file_name: asset.file_name.clone(),
			url: asset.url.clone(),
			hash_hex: asset.hash_hex.clone(),
		})
		.chain(emitted_files.iter().cloned());

	for output in all_outputs {
		validate_published_file_name(&output.file_name)?;
		if let Some(existing) = files_by_name.get(&output.file_name) {
			if existing.hash_hex != output.hash_hex || existing.url != output.url {
				return Err(BuildError::Publication(format!(
					"conflicting published artifact for file {:?}",
					output.file_name
				)));
			}
			continue;
		}
		if !seen_urls.insert(output.url.clone()) {
			return Err(BuildError::Publication(format!(
				"conflicting published URL {:?}",
				output.url
			)));
		}
		files_by_name.insert(output.file_name.clone(), output);
	}

	let runtime_mode = mode;

	let file_fingerprints: Vec<(&str, &str)> = files_by_name
		.values()
		.map(|file| (file.url.as_str(), file.hash_hex.as_str()))
		.collect();

	let id_payload = BuildIdInput {
		client_entry: &client_entry,
		client_views: &client_views,
		error_views: &error_views,
		critical_css: &critical_css,
		declarations_hash: &contract.declarations_hash,
		// Each live dev runner has its own event listener and injects that origin into its document.
		dev: (mode == RuntimeMode::Dev).then_some(&dev_extras),
		files: &file_fingerprints,
		immediate_packs: &immediate_packs,
		not_found_view: not_found_view.as_ref(),
		runtime_mode,
		serve_prefix: asset_base_url,
		version: BUILD_METADATA_FORMAT_VERSION,
	};
	let id_bytes = serde_json::to_vec(&id_payload).map_err(|err| {
		BuildError::Publication(format!("failed to serialize build ID input: {err}"))
	})?;
	let client_build_id = blake3::hash(&id_bytes).to_hex().as_str()[..24].to_owned();

	Ok(ServerBuildMetadata {
		format_version: BUILD_METADATA_FORMAT_VERSION,
		client_build_id,
		declarations_hash: contract.declarations_hash.clone(),
		runtime_mode,
		asset_base_url: asset_base_url.to_owned(),
		static_public_asset_file_names: files_by_name.keys().cloned().collect(),
		required_public_assets: contract.contract.required_public_assets.clone(),
		static_public_asset_urls: public_assets.urls_by_key.clone(),
		critical_css,
		dev_head_html: dev_extras.dev_head_html,
		dev_body_html: dev_extras.dev_body_html,
		dev_csp: dev_extras.dev_csp,
		client_entry,
		client_views,
		error_views,
		not_found_view,
		immediate_packs,
	})
}

/// Serializes `metadata.json` in canonical pretty-printed form with a trailing newline.
pub(crate) fn serialize_metadata_pretty(
	metadata: &ServerBuildMetadata,
) -> Result<String, BuildError> {
	let mut json = serde_json::to_string_pretty(metadata).map_err(|err| {
		BuildError::Publication(format!("failed to serialize metadata.json: {err}"))
	})?;
	json.push('\n');
	Ok(json)
}

/// Revalidation loads new views and their own shared dependencies. The
/// entry (including its dependencies), styles, error views and immediate
/// packs can outlive a page commit and require a document reload.
pub(crate) fn only_view_modules_changed(
	before: &ServerBuildMetadata,
	after: &ServerBuildMetadata,
) -> bool {
	if before.runtime_mode != RuntimeMode::Dev
		|| after.runtime_mode != RuntimeMode::Dev
		|| before.declarations_hash != after.declarations_hash
		|| before.client_entry != after.client_entry
		|| before.static_public_asset_urls != after.static_public_asset_urls
		|| before.critical_css != after.critical_css
		|| before.immediate_packs != after.immediate_packs
		|| before.error_views != after.error_views
		|| before.not_found_view != after.not_found_view
		|| before.client_views.len() != after.client_views.len()
		|| before.client_views == after.client_views
	{
		return false;
	}

	// Content-addressed importers must change with their dependencies.
	// A replaced module must disappear from *all* owners, including packs
	// or views retained outside the current route. Otherwise a singleton
	// could survive under two identities in the same document.
	let live_urls: BTreeSet<_> = std::iter::once(&after.client_entry)
		.chain(after.client_views.values())
		.chain(after.error_views.values())
		.chain(&after.not_found_view)
		.flat_map(|module| std::iter::once(&module.import_url).chain(&module.dep_urls))
		.chain(
			after
				.immediate_packs
				.values()
				.flat_map(|pack| std::iter::once(&pack.import_url).chain(&pack.dep_urls)),
		)
		.collect();
	before.client_views.iter().all(|(pattern, old)| {
		let Some(new) = after.client_views.get(pattern) else {
			return false;
		};
		if old.import_url == new.import_url {
			return old == new;
		}
		if old.css_bundle_urls != new.css_bundle_urls || live_urls.contains(&old.import_url) {
			return false;
		}
		let next_deps = new.dep_urls.iter().collect::<BTreeSet<_>>();
		old.dep_urls
			.iter()
			.all(|url| next_deps.contains(url) || !live_urls.contains(url))
	})
}

/// Return the CSS link replacements that an open document can apply.
/// Require a stable script graph and stable style ordinals. The client
/// can then remap all references, including error views and pending packs.
pub(crate) fn compute_css_link_replacements(
	before: &ServerBuildMetadata,
	after: &ServerBuildMetadata,
) -> Option<Vec<(String, String)>> {
	if before.declarations_hash != after.declarations_hash
		|| before.error_views.len() != after.error_views.len()
		|| before.static_public_asset_urls != after.static_public_asset_urls
		|| before.critical_css != after.critical_css
		|| before.client_views.len() != after.client_views.len()
		|| before.immediate_packs.len() != after.immediate_packs.len()
	{
		return None;
	}
	let mut replacements: BTreeMap<String, String> = BTreeMap::new();
	if !collect_module_diff(&before.client_entry, &after.client_entry, &mut replacements) {
		return None;
	}
	for (pattern, old_module) in &before.client_views {
		let new_module = after.client_views.get(pattern)?;
		if !collect_module_diff(old_module, new_module, &mut replacements) {
			return None;
		}
	}
	for (pattern, old) in &before.error_views {
		if !collect_module_diff(old, after.error_views.get(pattern)?, &mut replacements) {
			return None;
		}
	}
	for (id, old) in &before.immediate_packs {
		let new = after.immediate_packs.get(id)?;
		if old.import_url != new.import_url
			|| old.dep_urls != new.dep_urls
			|| old.styles != new.styles
			|| !collect_style_diff(
				&old.css_bundle_urls,
				&new.css_bundle_urls,
				&mut replacements,
			) {
			return None;
		}
	}
	match (&before.not_found_view, &after.not_found_view) {
		(None, None) => {}
		(Some(old), Some(new)) if collect_module_diff(old, new, &mut replacements) => {}
		_ => return None,
	}
	let mut converged = BTreeSet::new();
	for (old, new) in &replacements {
		if old == new {
			continue;
		}
		if let Some(target) = replacements.get(new) {
			// Independent swaps keep the old link on failure. Moving it to
			// a different cascade position requires a fresh document.
			if target != new {
				return None;
			}
			// The browser must distinguish A→B with an existing B from
			// A→B with a new B, even before it knows a resident pack's URLs.
			converged.insert(new.clone());
		}
	}
	replacements.retain(|old, new| old != new || converged.contains(old));
	Some(replacements.into_iter().collect())
}

fn collect_module_diff(
	before: &ClientModuleMetadata,
	after: &ClientModuleMetadata,
	out: &mut BTreeMap<String, String>,
) -> bool {
	if before.import_url != after.import_url || before.dep_urls != after.dep_urls {
		return false;
	}
	collect_style_diff(&before.css_bundle_urls, &after.css_bundle_urls, out)
}
fn collect_style_diff(
	before: &[String],
	after: &[String],
	out: &mut BTreeMap<String, String>,
) -> bool {
	if before.len() != after.len() {
		return false;
	}
	for (old_url, new_url) in before.iter().zip(after.iter()) {
		match out.get(old_url) {
			Some(existing) if existing != new_url => return false,
			Some(_) => {}
			None => {
				out.insert(old_url.clone(), new_url.clone());
			}
		}
	}
	true
}

/// Writes `metadata.json` atomically after verifying that every listed file exists in `public_dir`.
pub(crate) fn write_metadata_atomically(
	build_dir: &Dir,
	metadata: &ServerBuildMetadata,
) -> Result<(), BuildError> {
	let public = build_dir
		.open_dir(&RelativePath::new(BUILD_PUBLIC_DIR_NAME).expect("public directory"))
		.map_err(|err| BuildError::Publication(err.to_string()))?;
	for name in &metadata.static_public_asset_file_names {
		let file =
			RelativePath::new(name).map_err(|err| BuildError::Publication(err.to_string()))?;
		public.open_file(&file).map_err(|err| {
			BuildError::Publication(format!("published artifact {name:?} is unavailable: {err}"))
		})?;
	}
	build_dir
		.write_file_atomically(
			&RelativePath::new(BUILD_METADATA_FILE_NAME).expect("metadata file"),
			serialize_metadata_pretty(metadata)?.as_bytes(),
			WriteOptions {
				permissions: Permissions::PlatformDefault,
				mode: WriteMode::Always,
				durability: Durability::None,
			},
		)
		.map_err(|err| BuildError::Publication(err.to_string()))?;
	Ok(())
}

pub(crate) fn validate_published_file_name(file_name: &str) -> Result<(), BuildError> {
	if !is_valid_published_file_name(file_name) {
		return Err(BuildError::Publication(format!(
			"published artifact name contains an invalid path segment: {file_name:?}"
		)));
	}
	Ok(())
}
