//! Atomic file writes, build locking, and production staging promotion.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use primitives_rs::fs::{
	CreateDirOptions, Dir, DirEntryKind, DirIdentity, DirMoveSource, Durability, FileMoveSource,
	Permissions, RelativePath, WriteMode, WriteOptions,
};
use primitives_rs::processes::local_locks::{ExistingLockPermissions, LockOptions, ProcessLock};

use crate::contract::{
	ASSET_INVENTORY_FORMATS, BUILD_METADATA_FILE_NAME, BUILD_PUBLIC_DIR_NAME,
	BUILD_SOURCEMAPS_DIR_NAME, BuildAssetInventory, DEV_PUBLISH_LOCK_FILE, MAP_INVENTORY_FILE,
	PROD_PUBLISH_LOCK_FILE, RuntimeMode,
};
use crate::error::BuildError;
use crate::metadata::{
	ServerBuildMetadata, serialize_metadata_pretty, validate_published_file_name,
};

/// A cleanup guard must never follow a replaced output root into a different
/// writer's staging directory. A successful initial promotion moves the stage.
pub(crate) struct BuildStage {
	parent: Dir,
	path: PathBuf,
	name: RelativePath,
	identity: DirIdentity,
}

impl BuildStage {
	pub(crate) fn new(root: &Path, prefix: &str) -> Result<Self, BuildError> {
		let parent = Dir::open(root).map_err(publication_error)?;
		let stage = tempfile::Builder::new()
			.prefix(prefix)
			.tempdir_in(root)
			.map_err(publication_error)?;
		let name = RelativePath::new(stage.path().file_name().expect("stage name"))
			.map_err(publication_error)?;
		let identity = parent
			.open_dir(&name)
			.and_then(|dir| dir.identity())
			.map_err(publication_error)?;
		Ok(Self {
			parent,
			path: stage.keep(),
			name,
			identity,
		})
	}

	pub(crate) fn path(&self) -> &Path {
		&self.path
	}
}

impl Drop for BuildStage {
	fn drop(&mut self) {
		if self
			.parent
			.open_dir(&self.name)
			.and_then(|dir| dir.identity())
			.is_ok_and(|identity| identity == self.identity)
		{
			let _ = self.parent.remove_dir_all(&self.name);
		}
	}
}

fn publication_error(err: impl std::fmt::Display) -> BuildError {
	BuildError::Publication(err.to_string())
}

/// Refuse links beneath the configured output directory before writing or pruning files.
pub(crate) fn prepare_output_dir(dist: &Path, path: &Path) -> Result<(), BuildError> {
	let relative = path.strip_prefix(dist).map_err(publication_error)?;
	let dir = Dir::open(dist).map_err(|err| BuildError::io(dist, err))?;
	dir.create_dir_all(
		&RelativePath::new(relative).map_err(publication_error)?,
		CreateDirOptions {
			permissions: Permissions::PlatformDefault,
			synchronize: false,
		},
	)
	.map_err(|err| BuildError::io(path, err))?;
	Ok(())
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

pub(crate) fn validate_output_lock(
	lock: &ProcessLock,
	dist: &Path,
	name: &str,
) -> Result<Dir, BuildError> {
	let dir = Dir::open(dist).map_err(publication_error)?;
	lock.validate_at(&dir, &RelativePath::new(name).map_err(publication_error)?)
		.map_err(publication_error)?;
	Ok(dir)
}

pub(crate) fn lock_output(dist: &Path, name: &str) -> Result<ProcessLock, BuildError> {
	let dir = Dir::open(dist).map_err(|err| BuildError::io(dist, err))?;
	lock_in_dir(&dir, dist, name)
}

fn lock_in_dir(dir: &Dir, dist: &Path, name: &str) -> Result<ProcessLock, BuildError> {
	ProcessLock::try_acquire(
		dir,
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

/// The mode lock covers the build. A second mode-specific lock serializes
/// publication if a writer replaces the mode lock while a build is running,
/// without coupling development and production builds in the same `dist/` root.
pub(crate) struct PublicationLock<'a> {
	pub(crate) parent: Dir,
	dist: &'a Path,
	mode_lock: &'a ProcessLock,
	mode_file: &'static str,
	publish_file: &'static str,
	publication: ProcessLock,
}

impl<'a> PublicationLock<'a> {
	pub(crate) fn acquire(
		mode_lock: &'a ProcessLock,
		dist: &'a Path,
		mode: RuntimeMode,
	) -> Result<Self, BuildError> {
		let (mode_file, publish_file) = match mode {
			RuntimeMode::Dev => (crate::contract::DEV_LOCK_FILE_NAME, DEV_PUBLISH_LOCK_FILE),
			RuntimeMode::Prod => (crate::contract::PROD_LOCK_FILE_NAME, PROD_PUBLISH_LOCK_FILE),
		};
		let parent = validate_output_lock(mode_lock, dist, mode_file)?;
		let publication = lock_in_dir(&parent, dist, publish_file)?;
		Ok(Self {
			parent,
			dist,
			mode_lock,
			mode_file,
			publish_file,
			publication,
		})
	}

	pub(crate) fn validate(&self) -> Result<(), BuildError> {
		let current = validate_output_lock(self.mode_lock, self.dist, self.mode_file)?;
		if current.identity().map_err(publication_error)?
			!= self.parent.identity().map_err(publication_error)?
		{
			return Err(publication_error(
				"the build output directory changed during publication",
			));
		}
		self.publication
			.validate_at(
				&current,
				&RelativePath::new(self.publish_file).expect("publication lock file"),
			)
			.map_err(publication_error)
	}
}

pub(crate) fn publish_build(
	lock: &ProcessLock,
	stage: &Path,
	target: &Path,
	metadata: &ServerBuildMetadata,
	expected_public_hashes: &BTreeMap<String, blake3::Hash>,
	new_maps: Option<&MapInventory>,
) -> Result<(), BuildError> {
	let dist = target.parent().expect("resolved build directory");
	let publication = PublicationLock::acquire(lock, dist, metadata.runtime_mode)?;
	let parent = &publication.parent;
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
	verify_staged_file(
		&stage_dir,
		&manifest_path,
		serialize_metadata_pretty(metadata)?.as_bytes(),
		"metadata",
	)?;
	let mut staged_names = BTreeSet::new();
	collect_staged_names(&source, Path::new(""), &mut staged_names)?;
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

	verify_staged_maps(&stage_dir, new_maps)?;
	publication.validate()?;
	let target_name = RelativePath::new(target.file_name().expect("build directory name"))
		.map_err(publication_error)?;
	let move_stage = || {
		let stage_parent =
			Dir::open(stage.parent().expect("staging parent")).map_err(publication_error)?;
		let stage_name = RelativePath::new(stage.file_name().expect("staging directory name"))
			.map_err(publication_error)?;
		parent
			.move_dir(
				&target_name,
				DirMoveSource {
					dir: &stage_parent,
					path: &stage_name,
				},
			)
			.map_err(|err| BuildError::io(target, err))
	};
	let target_dir = match parent.open_dir(&target_name) {
		Err(err) if err.kind() == ErrorKind::NotFound => return move_stage(),
		Ok(dir) => dir,
		Err(err) => {
			return Err(publication_error(format!(
				"expected a build directory at {}: {err}",
				target.display()
			)));
		}
	};
	let mut owned = BTreeSet::new();
	match target_dir.open_file(&manifest_path) {
		Ok(file) => {
			let old: BuildAssetInventory = serde_json::from_reader(file).map_err(|error| {
				publication_error(format!(
					"cannot establish Vorma asset ownership in {}: {error}",
					target.display()
				))
			})?;
			if !ASSET_INVENTORY_FORMATS.contains(&old.format_version)
				|| old.runtime_mode != metadata.runtime_mode
				|| old.client_build_id.is_empty()
				|| !old
					.client_build_id
					.bytes()
					.all(|byte| byte.is_ascii_graphic())
				|| blake3::Hash::from_hex(&old.declarations_hash).is_err()
			{
				return Err(publication_error(
					"destination metadata does not identify a Vorma build in the selected mode",
				));
			}
			for name in old.static_public_asset_file_names {
				validate_published_file_name(&name)?;
				if !owned.insert(name) {
					return Err(publication_error("duplicate file in Vorma asset inventory"));
				}
			}
		}
		Err(err) if err.kind() == ErrorKind::NotFound => {
			// Development recovery checks each existing file against the staged bytes below.
			if metadata.runtime_mode == RuntimeMode::Prod {
				if target_dir
					.read_dir()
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
				parent.remove_dir(&target_name).map_err(publication_error)?;
				return move_stage();
			}
		}
		Err(err) => return Err(BuildError::io(target.join(BUILD_METADATA_FILE_NAME), err)),
	}
	let maps = RelativePath::new(BUILD_SOURCEMAPS_DIR_NAME).expect("map directory name");
	let old_maps = owned_destination_maps(&target_dir)?;
	// Validate every unowned destination conflict before mutating `target/public`.
	let mut already_present = BTreeSet::new();
	match target_dir.open_dir(&assets_path) {
		Ok(existing_destination) => {
			for name in &owned {
				let path = RelativePath::new(name).map_err(publication_error)?;
				if let Err(err) = existing_destination.open_file(&path)
					&& err.kind() != ErrorKind::NotFound
				{
					return Err(publication_error(format!(
						"invalid published file {name}: {err}"
					)));
				}
			}
			for name in names.difference(&owned) {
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

	publication.validate()?;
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
	if let Some(new_maps) = new_maps {
		let source_maps = stage_dir.open_dir(&maps).map_err(publication_error)?;
		let target_maps = target_dir
			.create_dir_all(&maps, dirs)
			.map_err(publication_error)?;
		// Record both generations before moving any maps. If interrupted, the
		// next build can distinguish leftover maps from unrelated files.
		let mut inventory = old_maps.clone().unwrap_or_default();
		inventory.extend(new_maps.clone());
		write_inventory(&target_maps, &inventory)?;
		for name in new_maps.keys() {
			let path = RelativePath::new(name).map_err(publication_error)?;
			target_maps
				.move_file_atomically(
					&path,
					FileMoveSource {
						dir: &source_maps,
						path: &path,
					},
					write,
				)
				.map_err(publication_error)?;
		}
	}
	publication.validate()?;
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
	let cleanup = || -> Result<(), BuildError> {
		for name in owned.difference(&names) {
			let path = RelativePath::new(name).map_err(publication_error)?;
			if let Err(err) = destination.remove_file(&path)
				&& err.kind() != ErrorKind::NotFound
			{
				return Err(publication_error(format!(
					"removing obsolete asset {name}: {err}"
				)));
			}
			for ancestor in path
				.as_path()
				.ancestors()
				.skip(1)
				.take_while(|p| !p.as_os_str().is_empty())
			{
				if destination
					.remove_dir(&RelativePath::new(ancestor).map_err(publication_error)?)
					.is_err()
				{
					break;
				}
			}
		}
		if let Some(previous) = old_maps {
			let dir = target_dir.open_dir(&maps).map_err(publication_error)?;
			for name in previous.keys() {
				if new_maps.is_some_and(|current| current.contains_key(name)) {
					continue;
				}
				let path = RelativePath::new(name).map_err(publication_error)?;
				if let Err(err) = dir.remove_file(&path)
					&& err.kind() != ErrorKind::NotFound
				{
					return Err(publication_error(err));
				}
			}
			if let Some(current) = new_maps {
				write_inventory(&dir, current)?;
			} else {
				dir.remove_file(&RelativePath::new(MAP_INVENTORY_FILE).expect("map inventory"))
					.map_err(publication_error)?;
				target_dir.remove_dir(&maps).map_err(publication_error)?;
			}
		}
		Ok(())
	};
	cleanup().map_err(|err| BuildError::PublishedWithCleanupFailure {
		client_build_id: metadata.client_build_id.clone(),
		message: err.to_string(),
	})
}

pub(crate) type MapInventory = BTreeMap<String, String>;

fn verify_staged_file(
	dir: &Dir,
	path: &RelativePath,
	expected: &[u8],
	label: &str,
) -> Result<(), BuildError> {
	let mut actual = Vec::new();
	dir.open_file(path)
		.map_err(publication_error)?
		.take(expected.len() as u64 + 1)
		.read_to_end(&mut actual)
		.map_err(publication_error)?;
	if actual != expected {
		return Err(publication_error(format!(
			"staged {label} differs from the build output"
		)));
	}
	Ok(())
}

fn write_inventory(dir: &Dir, maps: &MapInventory) -> Result<(), BuildError> {
	dir.write_file_atomically(
		&RelativePath::new(MAP_INVENTORY_FILE).expect("map inventory"),
		&serde_json::to_vec(maps).map_err(publication_error)?,
		WriteOptions {
			permissions: Permissions::PlatformDefault,
			mode: WriteMode::IfChanged,
			durability: Durability::None,
		},
	)
	.map_err(publication_error)?;
	Ok(())
}

fn map_digests(dir: &Dir) -> Result<MapInventory, BuildError> {
	let mut files = MapInventory::new();
	for entry in dir.read_dir().map_err(publication_error)? {
		let entry = entry.map_err(publication_error)?;
		let name = entry
			.file_name()
			.into_string()
			.map_err(|_| publication_error("invalid source map filename"))?;
		if name == MAP_INVENTORY_FILE {
			continue;
		}
		let mut file = dir
			.open_file(&entry.relative_path().map_err(publication_error)?)
			.map_err(publication_error)?;
		let hash = blake3::Hasher::new()
			.update_reader(&mut file)
			.map_err(publication_error)?
			.finalize();
		files.insert(name, hash.to_string());
	}
	Ok(files)
}

pub(crate) fn record_staged_maps(stage: &Path) -> Result<MapInventory, BuildError> {
	let dir = Dir::open(stage)
		.map_err(publication_error)?
		.open_dir(&RelativePath::new(BUILD_SOURCEMAPS_DIR_NAME).expect("map directory"))
		.map_err(publication_error)?;
	let expected = map_digests(&dir)?;
	write_inventory(&dir, &expected)?;
	Ok(expected)
}

fn verify_staged_maps(stage: &Dir, expected: Option<&MapInventory>) -> Result<(), BuildError> {
	let maps = RelativePath::new(BUILD_SOURCEMAPS_DIR_NAME).expect("map directory");
	match (stage.open_dir(&maps), expected) {
		(Err(error), None) if error.kind() == ErrorKind::NotFound => Ok(()),
		(Err(error), _) => Err(publication_error(error)),
		(Ok(dir), Some(expected)) if map_digests(&dir)? == *expected => verify_staged_file(
			&dir,
			&RelativePath::new(MAP_INVENTORY_FILE).expect("map inventory"),
			&serde_json::to_vec(expected).map_err(publication_error)?,
			"hidden source map inventory",
		),
		_ => Err(publication_error(
			"staged hidden source maps differ from the build output",
		)),
	}
}

// The destination inventory covers both generations during publication.
// Interrupted moves can leave a subset on disk. Every present file must
// still have the recorded digest before we can replace or remove it.
fn owned_destination_maps(build: &Dir) -> Result<Option<MapInventory>, BuildError> {
	let dir = match build
		.open_dir(&RelativePath::new(BUILD_SOURCEMAPS_DIR_NAME).expect("map directory"))
	{
		Ok(dir) => dir,
		Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
		Err(err) => return Err(publication_error(err)),
	};
	let file = dir
		.open_file(&RelativePath::new(MAP_INVENTORY_FILE).expect("map inventory"))
		.map_err(|err| {
			publication_error(format!(
				"cannot establish ownership of hidden source maps: {err}"
			))
		})?;
	let known: MapInventory = serde_json::from_reader(file).map_err(publication_error)?;
	let present = map_digests(&dir)?;
	for (name, digest) in &present {
		if known.get(name) != Some(digest) {
			return Err(publication_error(format!(
				"unowned or modified file in hidden source maps: {name}"
			)));
		}
	}
	Ok(Some(present))
}

fn collect_staged_names(
	root: &Dir,
	dir: &Path,
	out: &mut BTreeSet<String>,
) -> Result<(), BuildError> {
	for entry in root.read_dir().map_err(publication_error)? {
		let entry = entry.map_err(publication_error)?;
		let path = dir.join(entry.file_name());
		let kind = entry.kind().map_err(publication_error)?;
		if kind == DirEntryKind::Dir {
			let child = root
				.open_dir(&entry.relative_path().map_err(publication_error)?)
				.map_err(publication_error)?;
			collect_staged_names(&child, &path, out)?;
		} else if kind == DirEntryKind::File {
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
