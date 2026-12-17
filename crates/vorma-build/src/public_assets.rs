//! Static public asset discovery and single-pass BLAKE3 content hashing.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use primitives_rs::fs::WriteMode;

use crate::config::AssetBoundary;
use crate::error::BuildError;
use crate::publication::write_file_atomically;

/// Maximum file name byte length accepted by common filesystems.
const MAX_FILE_NAME_BYTES: usize = 255;

/// One hashed and published static public asset.
#[derive(Clone, Debug)]
pub(crate) struct StaticPublicAsset {
	/// Exact POSIX path relative to `static_public_assets.src_dir` with no leading slash.
	pub(crate) source_key: String,
	/// Published file name inside `<build_dir>/public/`.
	pub(crate) file_name: String,
	/// Published percent-encoded URL path under `asset_base_url`.
	pub(crate) url: String,
	/// Full 64-character lowercase hex BLAKE3 digest of the published bytes.
	pub(crate) hash_hex: String,
}

/// All published static public assets for one build (or scanned keys for `tsgen`).
#[derive(Clone, Debug, Default)]
pub(crate) struct StaticPublicAssetProjection {
	pub(crate) assets: Vec<StaticPublicAsset>,
	/// Map from logical source key (for example `"icons/logo.svg"`) to published URL.
	pub(crate) urls_by_key: BTreeMap<String, String>,
}

use crate::contract::{is_forbidden_public_asset_name, is_ignored_public_asset_name};

impl StaticPublicAssetProjection {
	pub(crate) fn verify_references(
		&self,
		required: &BTreeMap<String, String>,
	) -> Result<(), BuildError> {
		if required.is_empty() {
			return Ok(());
		}
		let inventory: BTreeMap<&str, &str> = self
			.assets
			.iter()
			.map(|asset| (asset.source_key.as_str(), asset.hash_hex.as_str()))
			.collect();
		for (name, digest) in required {
			match inventory.get(name.as_str()) {
				Some(found) if *found == digest => {}
				Some(_) => {
					return Err(BuildError::Contract(format!(
						"Rust asset {name:?} differs from the configured browser file"
					)));
				}
				None => {
					return Err(BuildError::Contract(format!(
						"Rust asset {name:?} is absent from the browser inventory"
					)));
				}
			}
		}
		Ok(())
	}
}

/// Scans asset keys, hashing only compiler-checked references during `tsgen`.
pub(crate) fn scan_static_public_assets_for_tsgen(
	src_dir: &Path,
	boundary: &AssetBoundary,
	required: &BTreeMap<String, String>,
) -> Result<StaticPublicAssetProjection, BuildError> {
	let files = collect_source_files(src_dir, boundary)?;
	let mut projection = StaticPublicAssetProjection::default();

	for (source_path, read_path) in &files {
		let source_key = source_key_for(src_dir, source_path)?;
		let hash_hex = if required.contains_key(&source_key) {
			crate::contract::public_asset_digest(
				&fs::read(read_path).map_err(|error| BuildError::io(source_path, error))?,
			)
		} else {
			String::new()
		};
		projection.assets.push(StaticPublicAsset {
			source_key,
			file_name: String::new(),
			url: String::new(),
			hash_hex,
		});
	}

	Ok(projection)
}

/// Collects, hashes once, and publishes static public assets from `src_dir`
/// into `dest_public_dir`.
pub(crate) fn collect_and_publish_static_public_assets(
	src_dir: &Path,
	boundary: &AssetBoundary,
	dest_public_dir: &Path,
	asset_base_url: &str,
) -> Result<StaticPublicAssetProjection, BuildError> {
	fs::create_dir_all(dest_public_dir).map_err(|err| BuildError::io(dest_public_dir, err))?;
	let files = collect_source_files(src_dir, boundary)?;

	let mut projection = StaticPublicAssetProjection::default();

	for (source_path, read_path) in &files {
		let source_key = source_key_for(src_dir, source_path)?;

		// Read and hash bytes once before writing output files.
		let bytes = fs::read(read_path).map_err(|err| BuildError::io(source_path, err))?;
		let content_hash = blake3::hash(&bytes);
		let hash_hex = content_hash.to_hex().to_string();

		// Mix logical source key and content digest for a unique 12-char suffix.
		let mut id_hasher = blake3::Hasher::new();
		id_hasher.update(source_key.as_bytes());
		id_hasher.update(&[0u8]);
		id_hasher.update(content_hash.as_bytes());
		let id_hex = id_hasher.finalize().to_hex();
		let suffix = &id_hex.as_str()[..12];

		let file_name = build_published_file_name(&source_key, suffix, source_path)?;
		let dest_path = dest_public_dir.join(&file_name);
		write_file_atomically(
			&dest_path,
			&bytes,
			WriteMode::IfChanged,
			BuildError::Publication,
		)?;

		let url = to_published_file_url(asset_base_url, &file_name);
		projection
			.urls_by_key
			.insert(source_key.clone(), url.clone());
		projection.assets.push(StaticPublicAsset {
			source_key,
			file_name,
			url,
			hash_hex,
		});
	}

	Ok(projection)
}

fn collect_source_files(
	src_dir: &Path,
	boundary: &AssetBoundary,
) -> Result<Vec<(PathBuf, PathBuf)>, BuildError> {
	if !src_dir.exists() {
		return Err(BuildError::StaticPublicAsset {
			path: src_dir.to_path_buf(),
			message: "static public assets source directory does not exist".to_owned(),
		});
	}
	let canonical_src_root =
		fs::canonicalize(src_dir).map_err(|err| BuildError::io(src_dir, err))?;
	if !canonical_src_root.is_dir() {
		return Err(BuildError::StaticPublicAsset {
			path: src_dir.to_path_buf(),
			message: "static public assets source path is not a directory".to_owned(),
		});
	}
	boundary.verify_asset_path(&canonical_src_root)?;
	let mut files: Vec<(PathBuf, PathBuf)> = Vec::new();
	let mut ancestors = BTreeSet::new();
	ancestors.insert(canonical_src_root.clone());
	walk_public_dir(
		src_dir,
		&canonical_src_root,
		boundary,
		&mut ancestors,
		&mut files,
	)?;
	files.sort_by(|left, right| left.0.cmp(&right.0));
	Ok(files)
}

fn source_key_for(src_dir: &Path, source_path: &Path) -> Result<String, BuildError> {
	let relative_path =
		source_path
			.strip_prefix(src_dir)
			.map_err(|_| BuildError::StaticPublicAsset {
				path: source_path.to_path_buf(),
				message: "asset path escaped source directory".to_owned(),
			})?;
	path_to_posix(relative_path)
}

fn path_has_forbidden_public_asset_component(path: &Path) -> bool {
	path.components().any(|component| {
		matches!(
			component,
			std::path::Component::Normal(part)
				if part.to_str().is_some_and(is_forbidden_public_asset_name)
		)
	})
}

fn walk_public_dir(
	dir: &Path,
	canonical_dir: &Path,
	boundary: &AssetBoundary,
	ancestors: &mut BTreeSet<PathBuf>,
	files: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<(), BuildError> {
	let mut entries: Vec<PathBuf> = fs::read_dir(dir)
		.map_err(|err| BuildError::io(dir, err))?
		.map(|entry| entry.map(|e| e.path()))
		.collect::<std::io::Result<_>>()
		.map_err(|err| BuildError::io(dir, err))?;
	entries.sort();

	for entry_path in entries {
		let Some(name) = entry_path.file_name().and_then(|s| s.to_str()) else {
			return Err(BuildError::StaticPublicAsset {
				path: entry_path,
				message: "static public asset file name must be valid UTF-8".to_owned(),
			});
		};
		if is_forbidden_public_asset_name(name) {
			return Err(BuildError::StaticPublicAsset {
				path: entry_path,
				message: "environment files (.env or .env.*) must not be placed inside static_public_assets.src_dir".to_owned(),
			});
		}
		if is_ignored_public_asset_name(name) {
			continue;
		}
		let link_meta =
			fs::symlink_metadata(&entry_path).map_err(|err| BuildError::io(&entry_path, err))?;
		if link_meta.is_file() {
			files.push((entry_path.clone(), entry_path));
			continue;
		}
		if link_meta.is_dir() {
			let child_canonical = canonical_dir.join(name);
			ancestors.insert(child_canonical.clone());
			walk_public_dir(&entry_path, &child_canonical, boundary, ancestors, files)?;
			ancestors.remove(&child_canonical);
			continue;
		}
		if !link_meta.is_symlink() {
			return Err(BuildError::StaticPublicAsset {
				path: entry_path,
				message: "static public assets must be regular files or directories".to_owned(),
			});
		}
		let canonical =
			fs::canonicalize(&entry_path).map_err(|err| BuildError::io(&entry_path, err))?;
		let Ok(relative_to_root) = canonical.strip_prefix(&boundary.root_dir) else {
			return Err(BuildError::StaticPublicAsset {
				path: entry_path,
				message:
					"symbolic links in static_public_assets.src_dir must resolve within root_dir"
						.to_owned(),
			});
		};
		if path_has_forbidden_public_asset_component(relative_to_root)
			|| canonical
				.file_name()
				.and_then(|s| s.to_str())
				.is_some_and(is_forbidden_public_asset_name)
		{
			return Err(BuildError::StaticPublicAsset {
				path: entry_path,
				message: "environment files (.env or .env.*) must not be exposed through static_public_assets.src_dir"
					.to_owned(),
			});
		}
		boundary.verify_asset_path(&canonical)?;
		let target_meta =
			fs::metadata(&canonical).map_err(|err| BuildError::io(&entry_path, err))?;
		if target_meta.is_file() {
			files.push((entry_path, canonical));
		} else if target_meta.is_dir() {
			if !ancestors.insert(canonical.clone()) {
				return Err(BuildError::StaticPublicAsset {
					path: entry_path,
					message:
						"static public asset directories must not contain symbolic-link cycles"
							.to_owned(),
				});
			}
			walk_public_dir(&entry_path, &canonical, boundary, ancestors, files)?;
			ancestors.remove(&canonical);
		} else {
			return Err(BuildError::StaticPublicAsset {
				path: entry_path,
				message: "static public assets must be regular files or directories".to_owned(),
			});
		}
	}
	Ok(())
}

fn path_to_posix(path: &Path) -> Result<String, BuildError> {
	let mut parts = Vec::new();
	for component in path.components() {
		let text = component
			.as_os_str()
			.to_str()
			.ok_or_else(|| BuildError::StaticPublicAsset {
				path: path.to_path_buf(),
				message: "static public asset path must be valid UTF-8".to_owned(),
			})?;
		parts.push(text);
	}
	Ok(parts.join("/"))
}

fn build_published_file_name(
	source_key: &str,
	suffix: &str,
	source_path: &Path,
) -> Result<String, BuildError> {
	let basename = source_key.rsplit('/').next().unwrap_or(source_key);
	let extension = match basename.rfind('.') {
		Some(dot) => &basename[dot..],
		None => "",
	};
	let stem = source_key[..source_key.len() - extension.len()].replace('/', "_");
	let raw = format!("{stem}-{suffix}{extension}");
	let mut sanitized = String::with_capacity(raw.len());
	for ch in raw.chars() {
		if is_unpublishable_file_name_char(ch) {
			sanitized.push('_');
		} else {
			sanitized.push(ch);
		}
	}
	let trimmed_len = sanitized.trim_end_matches(['.', ' ']).len();
	let trailing = sanitized.len() - trimmed_len;
	if trailing > 0 {
		sanitized.truncate(trimmed_len);
		for _ in 0..trailing {
			sanitized.push('_');
		}
	}
	if sanitized.len() > MAX_FILE_NAME_BYTES {
		return Err(BuildError::StaticPublicAsset {
			path: source_path.to_path_buf(),
			message: format!(
				"published file name for {source_key:?} is {} bytes, exceeding the {MAX_FILE_NAME_BYTES}-byte limit",
				sanitized.len()
			),
		});
	}
	Ok(sanitized)
}

fn is_unpublishable_file_name_char(ch: char) -> bool {
	let code = ch as u32;
	matches!(
		ch,
		'<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '#' | '*' | '[' | ']' | '%' | '^'
	) || code <= 0x1F
		|| (0x7F..=0x9F).contains(&code)
}

/// Joins `asset_base_url` and a POSIX relative `file_name` using RFC 3986
/// path-segment percent-encoding (matching JS `encodeURI` for path segments).
pub(crate) fn to_published_file_url(asset_base_url: &str, file_name: &str) -> String {
	let mut encoded = String::with_capacity(asset_base_url.len() + file_name.len());
	encoded.push_str(asset_base_url);
	for (index, segment) in file_name.split('/').enumerate() {
		if index > 0 {
			encoded.push('/');
		}
		for byte in segment.as_bytes() {
			if is_uri_unencoded_segment_byte(*byte) {
				encoded.push(*byte as char);
			} else {
				encoded.push('%');
				encoded.push(HEX_UPPER[(byte >> 4) as usize] as char);
				encoded.push(HEX_UPPER[(byte & 0x0F) as usize] as char);
			}
		}
	}
	encoded
}

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

fn is_uri_unencoded_segment_byte(b: u8) -> bool {
	b.is_ascii_alphanumeric()
		|| matches!(
			b,
			b'-' | b'_'
				| b'.'
				| b'!'
				| b'~'
				| b'*'
				| b'\''
				| b'('
				| b')'
				| b'@'
				| b'&'
				| b'='
				| b'+'
				| b'$'
				| b','
				| b';'
		)
}
