//! Atomic file writes, build locking, and production staging promotion.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;

use primitives_rs::fs::{
	CreateDirOptions, Dir, Durability, FileMoveSource, Permissions, RelativePath, WriteMode,
	WriteOptions,
};
use primitives_rs::processes::local_locks::{ExistingLockPermissions, LockOptions, ProcessLock};

use crate::contract::{
	ASSET_INVENTORY_FORMATS, BUILD_METADATA_FILE_NAME, BUILD_PUBLIC_DIR_NAME,
	BUILD_SOURCEMAPS_DIR_NAME, RuntimeMode,
};
use crate::error::BuildError;
use crate::metadata::{
	ServerBuildMetadata, serialize_metadata_pretty, validate_published_file_name,
};

fn publication_error(err: impl std::fmt::Display) -> BuildError {
	BuildError::Publication(err.to_string())
}

/// Creates any missing parent directories and writes `bytes` to `path` atomically.
pub(crate) fn write_file_atomically(
	path: &Path,
	bytes: &[u8],
	mode: WriteMode,
	make_err: fn(String) -> BuildError,
) -> Result<(), BuildError> {
	let parent = path
		.parent()
		.filter(|p| !p.as_os_str().is_empty())
		.unwrap_or_else(|| Path::new("."));
	fs::create_dir_all(parent).map_err(|err| BuildError::io(parent, err))?;
	let file_name = path
		.file_name()
		.ok_or_else(|| make_err(format!("path must name a file: {}", path.display())))?;
	let dir = Dir::open(parent).map_err(|err| make_err(err.to_string()))?;
	let rel = RelativePath::new(file_name).map_err(|err| make_err(err.to_string()))?;
	dir.write_file_atomically(
		&rel,
		bytes,
		WriteOptions {
			permissions: Permissions::PlatformDefault,
			mode,
			durability: Durability::None,
		},
	)
	.map_err(|err| {
		make_err(format!(
			"could not atomically write {}: {err}",
			path.display()
		))
	})?;
	Ok(())
}

pub(crate) fn lock_output(dist: &Path, name: &str) -> Result<ProcessLock, BuildError> {
	let dir = Dir::open(dist).map_err(|err| BuildError::io(dist, err))?;
	ProcessLock::try_acquire(
		&dir,
		&RelativePath::new(name).map_err(publication_error)?,
		LockOptions {
			permissions: Permissions::PlatformDefault,
			existing_permissions: ExistingLockPermissions::AllowAny,
		},
	)
	.map_err(|err| {
		BuildError::Publication(format!(
			"could not lock {}: {err}",
			dist.join(name).display()
		))
	})
}

/// Computes BLAKE3 digests for every staged public file listed in `metadata`.
pub(crate) fn hash_staged_public_files(
	stage: &Path,
	metadata: &ServerBuildMetadata,
) -> Result<BTreeMap<String, blake3::Hash>, BuildError> {
	let assets_path = RelativePath::new(BUILD_PUBLIC_DIR_NAME).expect("literal directory name");
	let stage_dir = Dir::open(stage).map_err(publication_error)?;
	let source = stage_dir
		.open_dir(&assets_path)
		.map_err(publication_error)?;
	let mut digests = BTreeMap::new();
	for name in &metadata.static_public_asset_file_names {
		let path = RelativePath::new(name).map_err(publication_error)?;
		let mut file = source.open_file(&path).map_err(publication_error)?;
		let hash = blake3::Hasher::new()
			.update_reader(&mut file)
			.map_err(publication_error)?
			.finalize();
		digests.insert(name.clone(), hash);
	}
	Ok(digests)
}

pub(crate) fn promote_staged_build(
	stage: &Path,
	target: &Path,
	metadata: &ServerBuildMetadata,
	expected_public_hashes: &BTreeMap<String, blake3::Hash>,
) -> Result<(), BuildError> {
	let manifest_path = RelativePath::new(BUILD_METADATA_FILE_NAME).expect("literal file name");
	let assets_path = RelativePath::new(BUILD_PUBLIC_DIR_NAME).expect("literal directory name");
	let stage_dir = Dir::open(stage).map_err(publication_error)?;
	let source = stage_dir
		.open_dir(&assets_path)
		.map_err(publication_error)?;
	let names: BTreeSet<_> = metadata
		.static_public_asset_file_names
		.iter()
		.cloned()
		.collect();

	// The verifier can inspect the staging directory. Only the verified manifest and its exact
	// file bytes may be published.
	let mut staged_manifest = Vec::new();
	stage_dir
		.open_file(&manifest_path)
		.map_err(publication_error)?
		.read_to_end(&mut staged_manifest)
		.map_err(publication_error)?;
	let expected_manifest = serialize_metadata_pretty(metadata)?;
	if staged_manifest != expected_manifest.as_bytes() {
		return Err(publication_error(
			"staged metadata differs from the build output",
		));
	}
	let mut staged_names = BTreeSet::new();
	collect_staged_names(
		&stage.join(BUILD_PUBLIC_DIR_NAME),
		Path::new(""),
		&mut staged_names,
	)?;
	if staged_names != names {
		return Err(publication_error(
			"staged public files differ from the build manifest",
		));
	}
	if expected_public_hashes.len() != names.len() {
		return Err(publication_error(
			"expected public file digest inventory differs from the build manifest",
		));
	}
	for name in &names {
		let Some(expected_hash) = expected_public_hashes.get(name) else {
			return Err(publication_error(format!(
				"missing expected digest for staged public file {name}"
			)));
		};
		let path = RelativePath::new(name).map_err(publication_error)?;
		let mut staged = source.open_file(&path).map_err(publication_error)?;
		let actual_hash = blake3::Hasher::new()
			.update_reader(&mut staged)
			.map_err(publication_error)?
			.finalize();
		if actual_hash != *expected_hash {
			return Err(publication_error(format!(
				"staged public file {name} differs from the build output"
			)));
		}
	}

	match fs::symlink_metadata(target) {
		Err(err) if err.kind() == ErrorKind::NotFound => {
			return fs::rename(stage, target).map_err(|err| BuildError::io(target, err));
		}
		Ok(entry) if entry.is_dir() => {}
		Ok(_) => {
			return Err(publication_error(format!(
				"expected a build directory at {}",
				target.display()
			)));
		}
		Err(err) => return Err(BuildError::io(target, err)),
	}
	let target_dir = Dir::open(target).map_err(publication_error)?;
	let mut owned = BTreeSet::new();
	match target_dir.open_file(&manifest_path) {
		Ok(file) => {
			let old: ServerBuildMetadata =
				serde_json::from_reader(file).map_err(publication_error)?;
			if !ASSET_INVENTORY_FORMATS.contains(&old.format_version)
				|| old.runtime_mode != RuntimeMode::Prod
				|| old.client_build_id.is_empty()
			{
				return Err(publication_error(
					"destination metadata does not identify a Vorma production build",
				));
			}
			owned.extend(old.static_public_asset_file_names);
			for name in &owned {
				validate_published_file_name(name)?;
			}
		}
		Err(err) if err.kind() == ErrorKind::NotFound => {
			if fs::read_dir(target)
				.map_err(publication_error)?
				.next()
				.is_some()
			{
				return Err(publication_error(format!(
					"nonempty directory {} has no Vorma manifest",
					target.display()
				)));
			}
			drop(target_dir);
			fs::remove_dir(target).map_err(|err| BuildError::io(target, err))?;
			return fs::rename(stage, target).map_err(|err| BuildError::io(target, err));
		}
		Err(err) => return Err(BuildError::io(target.join(BUILD_METADATA_FILE_NAME), err)),
	}
	// Validate every unowned destination conflict before mutating `target/public`.
	let mut already_present = BTreeSet::new();
	match target_dir.open_dir(&assets_path) {
		Ok(existing_destination) => {
			for name in &names {
				if owned.contains(name) {
					continue;
				}
				let path = RelativePath::new(name).map_err(publication_error)?;
				match existing_destination.open_file(&path) {
					Ok(mut existing) => {
						let mut staged = source.open_file(&path).map_err(publication_error)?;
						if blake3::Hasher::new()
							.update_reader(&mut existing)
							.map_err(publication_error)?
							.finalize()
							!= blake3::Hasher::new()
								.update_reader(&mut staged)
								.map_err(publication_error)?
								.finalize()
						{
							return Err(publication_error(format!(
								"refusing to overwrite an unowned file: {name}"
							)));
						}
						already_present.insert(name.clone());
					}
					Err(err) if err.kind() == ErrorKind::NotFound => {}
					Err(err) => return Err(publication_error(err)),
				}
			}
		}
		Err(err) if err.kind() == ErrorKind::NotFound => {}
		Err(err) => return Err(publication_error(err)),
	}

	let dirs = CreateDirOptions {
		permissions: Permissions::PlatformDefault,
		synchronize: false,
	};
	let destination = target_dir
		.create_dir_all(&assets_path, dirs)
		.map_err(publication_error)?;
	let write = WriteOptions {
		permissions: Permissions::PlatformDefault,
		mode: WriteMode::IfChanged,
		durability: Durability::None,
	};
	let move_into_public = |name: &String| -> Result<(), BuildError> {
		if already_present.contains(name) {
			return Ok(());
		}
		let path = RelativePath::new(name).map_err(publication_error)?;
		if let Some(parent) = path
			.as_path()
			.parent()
			.filter(|p| !p.as_os_str().is_empty())
		{
			destination
				.create_dir_all(&RelativePath::new(parent).map_err(publication_error)?, dirs)
				.map_err(publication_error)?;
		}
		destination
			.move_file_atomically(
				&path,
				FileMoveSource {
					dir: &source,
					path: &path,
				},
				write,
			)
			.map_err(publication_error)?;
		Ok(())
	};

	// Move content-hashed assets first so the live manifest's files remain untouched if a move fails.
	for name in &metadata.static_public_asset_file_names {
		move_into_public(name)?;
	}
	target_dir
		.move_file_atomically(
			&manifest_path,
			FileMoveSource {
				dir: &stage_dir,
				path: &manifest_path,
			},
			write,
		)
		.map_err(publication_error)?;
	let public_root = target.join(BUILD_PUBLIC_DIR_NAME);
	for name in owned.difference(&names) {
		let path = RelativePath::new(name).map_err(publication_error)?;
		if let Err(err) = destination.remove_file(&path)
			&& err.kind() != ErrorKind::NotFound
		{
			return Err(publication_error(format!(
				"published build {}, but could not remove obsolete asset {name}: {err}",
				metadata.client_build_id
			)));
		}
		prune_empty_ancestors(&public_root, path.as_path());
	}
	sync_hidden_sourcemaps_dir(
		&stage.join(BUILD_SOURCEMAPS_DIR_NAME),
		&target.join(BUILD_SOURCEMAPS_DIR_NAME),
	)?;
	Ok(())
}

fn sync_hidden_sourcemaps_dir(stage_maps: &Path, target_maps: &Path) -> Result<(), BuildError> {
	if target_maps.exists() {
		fs::remove_dir_all(target_maps).map_err(|err| BuildError::io(target_maps, err))?;
	}
	if stage_maps.exists() {
		fs::rename(stage_maps, target_maps).map_err(|err| BuildError::io(target_maps, err))?;
	}
	Ok(())
}

fn prune_empty_ancestors(public_root: &Path, relative_file: &Path) {
	let mut cursor = relative_file.parent();
	while let Some(dir) = cursor.filter(|dir| !dir.as_os_str().is_empty()) {
		if fs::remove_dir(public_root.join(dir)).is_err() {
			break;
		}
		cursor = dir.parent();
	}
}

/// Removes files under a development `public/` directory that are no longer
/// listed in `metadata` and prunes subdirectories that become empty.
pub(crate) fn prune_obsolete_dev_public_files(
	public_root: &Path,
	metadata: &ServerBuildMetadata,
) -> Result<(), BuildError> {
	let keep: BTreeSet<&str> = metadata
		.static_public_asset_file_names
		.iter()
		.map(String::as_str)
		.collect();
	prune_unlisted_dev_entries(public_root, Path::new(""), &keep)?;
	Ok(())
}

fn prune_unlisted_dev_entries(
	public_root: &Path,
	rel_dir: &Path,
	keep: &BTreeSet<&str>,
) -> Result<bool, BuildError> {
	let dir_path = if rel_dir.as_os_str().is_empty() {
		public_root.to_path_buf()
	} else {
		public_root.join(rel_dir)
	};
	let entries = match fs::read_dir(&dir_path) {
		Ok(entries) => entries,
		Err(err) if err.kind() == ErrorKind::NotFound => return Ok(true),
		Err(err) => return Err(BuildError::io(&dir_path, err)),
	};
	let mut has_remaining = false;
	for entry in entries {
		let entry = entry.map_err(|err| BuildError::io(&dir_path, err))?;
		let full_path = entry.path();
		let rel_path = if rel_dir.as_os_str().is_empty() {
			std::path::PathBuf::from(entry.file_name())
		} else {
			rel_dir.join(entry.file_name())
		};
		let kind = entry
			.file_type()
			.map_err(|err| BuildError::io(&full_path, err))?;
		if kind.is_dir() {
			let child_empty = prune_unlisted_dev_entries(public_root, &rel_path, keep)?;
			if child_empty {
				if let Err(err) = fs::remove_dir(&full_path)
					&& err.kind() != ErrorKind::NotFound
				{
					return Err(BuildError::io(&full_path, err));
				}
			} else {
				has_remaining = true;
			}
		} else {
			let keep_file = rel_path.to_str().is_some_and(|raw| {
				let posix = raw.replace(std::path::MAIN_SEPARATOR, "/");
				keep.contains(posix.as_str())
			});
			if keep_file {
				has_remaining = true;
			} else if let Err(err) = fs::remove_file(&full_path)
				&& err.kind() != ErrorKind::NotFound
			{
				return Err(BuildError::io(&full_path, err));
			}
		}
	}
	Ok(!has_remaining)
}

fn collect_staged_names(
	root: &Path,
	dir: &Path,
	out: &mut BTreeSet<String>,
) -> Result<(), BuildError> {
	for entry in fs::read_dir(root.join(dir)).map_err(publication_error)? {
		let entry = entry.map_err(publication_error)?;
		let path = dir.join(entry.file_name());
		let kind = entry.file_type().map_err(publication_error)?;
		if kind.is_dir() {
			collect_staged_names(root, &path, out)?;
		} else if kind.is_file() {
			let name = path
				.to_str()
				.ok_or_else(|| publication_error("invalid staged file name"))?;
			out.insert(name.replace(std::path::MAIN_SEPARATOR, "/"));
		} else {
			return Err(publication_error(format!(
				"unexpected staged file type at {}",
				path.display()
			)));
		}
	}
	Ok(())
}
