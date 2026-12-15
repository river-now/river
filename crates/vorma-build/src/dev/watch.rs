//! Native filesystem notifications wake the development build. Snapshots coalesce editor saves and reconcile missed events.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use notify::Watcher;
use primitives_rs::fs::{Dir, DirIdentity, RelativePath};

use crate::config::{ResolvedLayout, VormaBuildConfig, resolve_path};
use crate::contract::IGNORED_WATCH_DIR_NAMES;
use crate::error::BuildError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FileStamp {
	pub(super) canonical_path: PathBuf,
	pub(super) len: u64,
	pub(super) modified: Option<SystemTime>,
	pub(super) content: Result<blake3::Hash, io::ErrorKind>,
}

fn fingerprint(path: &Path) -> io::Result<blake3::Hash> {
	let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
	let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
	let name = RelativePath::new(name)
		.map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
	let file = Dir::open(parent)?.open_file(&name)?;
	Ok(blake3::Hasher::new().update_reader(file)?.finalize())
}

fn has_single_link(meta: &fs::Metadata) -> bool {
	#[cfg(unix)]
	{
		use std::os::unix::fs::MetadataExt;
		meta.nlink() == 1
	}
	#[cfg(not(unix))]
	{
		let _ = meta;
		false
	}
}

fn read_file_stamp(
	path: &Path,
	previous: Option<&FileStamp>,
	changes: &ChangeHints,
) -> Option<FileStamp> {
	let meta = fs::metadata(path).ok()?;
	if !meta.is_file() {
		return None;
	}
	let canonical_path = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
	let len = meta.len();
	let modified = meta.modified().ok();
	let content = match previous {
		Some(previous)
			if previous.canonical_path == canonical_path
				&& previous.len == len
				&& matches!(
					(previous.modified, modified),
					(Some(prev), Some(current_stamp)) if prev == current_stamp
				)
				&& has_single_link(&meta)
				&& previous.content.is_ok()
				&& !changes.affects(&canonical_path) =>
		{
			previous.content
		}
		_ => match fingerprint(&canonical_path) {
			Ok(hash) => Ok(hash),
			Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
			Err(error) => Err(error.kind()),
		},
	};
	Some(FileStamp {
		canonical_path,
		len,
		modified,
		content,
	})
}

enum ChangeHints {
	Paths(BTreeSet<PathBuf>),
	Rescan,
}

impl Default for ChangeHints {
	fn default() -> Self {
		Self::Paths(BTreeSet::new())
	}
}

impl ChangeHints {
	fn affects(&self, path: &Path) -> bool {
		match self {
			Self::Paths(paths) => path.ancestors().any(|ancestor| paths.contains(ancestor)),
			Self::Rescan => true,
		}
	}
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct WatchActivity {
	pub(super) source_changed: bool,
	pub(super) output_changed: bool,
}

#[derive(Default)]
struct ChangeQueue {
	hints: ChangeHints,
	source_dirty: bool,
	output_dirty: bool,
	path_limit: usize,
}

impl ChangeQueue {
	fn record_rescan(&mut self) {
		self.hints = ChangeHints::Rescan;
		self.source_dirty = true;
		self.output_dirty = true;
	}

	fn record_source_paths(&mut self, canonical_paths: Vec<PathBuf>) {
		if canonical_paths.is_empty() {
			return;
		}
		self.source_dirty = true;
		if let ChangeHints::Paths(paths) = &mut self.hints {
			// Bound pending paths by the number of watched entries. A burst beyond that
			// bound requires one full comparison and no further path storage.
			for path in canonical_paths {
				paths.insert(path);
				if paths.len() > self.path_limit {
					self.hints = ChangeHints::Rescan;
					break;
				}
			}
		}
	}
}

pub(super) struct DevWatcher {
	watcher: notify::RecommendedWatcher,
	dirs: BTreeMap<PathBuf, DirIdentity>,
	files: BTreeMap<PathBuf, FileStamp>,
	ignored: Arc<Mutex<Option<IgnoredWatchPaths>>>,
	changes: tokio::sync::watch::Receiver<ChangeQueue>,
	signal: tokio::sync::watch::Sender<ChangeQueue>,
	initialized: bool,
}

pub(super) struct WatchSets<'a> {
	pub(super) server_sources: &'a BTreeSet<PathBuf>,
	pub(super) fallback_server_roots: &'a BTreeSet<PathBuf>,
	pub(super) client_watched: &'a BTreeSet<PathBuf>,
	pub(super) critical_css_sources: &'a BTreeSet<PathBuf>,
}

impl DevWatcher {
	pub(super) fn new() -> Result<Self, BuildError> {
		let (signal, changes) = tokio::sync::watch::channel(ChangeQueue::default());
		let ignored: Arc<Mutex<Option<IgnoredWatchPaths>>> = Arc::new(Mutex::new(None));
		let tx = signal.clone();
		let callback_ignored = Arc::clone(&ignored);
		let watcher =
			notify::recommended_watcher(move |event: notify::Result<notify::Event>| match event {
				Ok(event)
					if event.need_rescan()
						|| !matches!(event.kind, notify::EventKind::Access(_)) =>
				{
					let need_rescan = event.need_rescan() || event.paths.is_empty();
					if need_rescan {
						tx.send_modify(ChangeQueue::record_rescan);
						return;
					}
					let ignored_snapshot = callback_ignored
						.lock()
						.expect("watcher ignored paths lock")
						.clone();
					let mut source_paths = Vec::new();
					let mut saw_output = false;
					for path in event.paths {
						let resolved = canonicalize_with_existing_ancestor(&path);
						if let Some(ignored_paths) = ignored_snapshot.as_ref() {
							if ignored_paths.is_output_path(&resolved) {
								saw_output = true;
								continue;
							}
							if ignored_paths.is_ignored_dir_entry(&resolved) {
								continue;
							}
						}
						source_paths.push(resolved);
					}
					if source_paths.is_empty() && !saw_output {
						return;
					}
					tx.send_modify(|changes| {
						changes.record_source_paths(source_paths);
						if saw_output {
							changes.output_dirty = true;
						}
					});
				}
				Err(err) => {
					eprintln!("[vorma dev] file watcher warning: {err}; reconciling via snapshot");
					tx.send_modify(ChangeQueue::record_rescan);
				}
				_ => {}
			})
			.map_err(|err| BuildError::Dev(err.to_string()))?;
		Ok(Self {
			watcher,
			dirs: BTreeMap::new(),
			files: BTreeMap::new(),
			ignored,
			changes,
			signal,
			initialized: false,
		})
	}

	pub(super) fn rescan(&self) {
		self.signal.send_modify(|changes| {
			changes.hints = ChangeHints::Rescan;
			changes.source_dirty = true;
		});
	}

	pub(super) fn mark_seen(&mut self) {
		let _ = self.changes.borrow_and_update();
	}

	pub(super) async fn changed(&mut self) -> Result<WatchActivity, BuildError> {
		self.changes
			.changed()
			.await
			.map_err(|err| BuildError::Dev(err.to_string()))?;
		let _ = self.changes.borrow_and_update();
		let mut activity = WatchActivity::default();
		self.signal.send_if_modified(|pending| {
			activity.source_changed = pending.source_dirty;
			activity.output_changed = pending.output_dirty;
			pending.source_dirty = false;
			pending.output_dirty = false;
			false
		});
		Ok(activity)
	}

	pub(super) fn snapshot(
		&mut self,
		config: &VormaBuildConfig,
		layout: &ResolvedLayout,
		sets: &WatchSets<'_>,
	) -> Result<BTreeMap<PathBuf, FileStamp>, BuildError> {
		let ignored = IgnoredWatchPaths::from_layout(layout);
		*self.ignored.lock().expect("watcher ignored paths lock") = Some(ignored.clone());
		let mut files = BTreeSet::new();
		let dirs = collect_watched_entries(config, layout, sets, &ignored, &mut files)?;
		let dir_count = dirs.len();
		let added_source_dir = self.update_watched_dirs(dirs, &ignored)?;
		let mut changes = ChangeHints::default();
		self.signal.send_if_modified(|pending| {
			pending.path_limit = files.len().saturating_add(dir_count);
			changes = std::mem::take(&mut pending.hints);
			false
		});
		if self.initialized && added_source_dir {
			self.rescan();
		}
		self.initialized = true;
		self.files = files
			.into_iter()
			.filter_map(|path| {
				let stamp = read_file_stamp(&path, self.files.get(&path), &changes)?;
				Some((path, stamp))
			})
			.collect();
		Ok(self.files.clone())
	}

	/// Keep the pre-build baseline until the main loop classifies a newer edit.
	/// Cargo can discover files that were outside the previous watch set.
	/// A newly discovered dependency alone does not invalidate this build.
	pub(super) fn inputs_changed_during_build(
		&mut self,
		baseline: &BTreeMap<PathBuf, FileStamp>,
		config: &VormaBuildConfig,
		layout: &ResolvedLayout,
		sets: &WatchSets<'_>,
		client_dir_fallback: bool,
	) -> Result<bool, BuildError> {
		let after = self.snapshot(config, layout, sets)?;
		let mut changes = diff_snapshots(baseline, &after);
		changes.retain(|path| baseline.contains_key(path) || !sets.server_sources.contains(path));
		let dev = config
			.dev
			.as_ref()
			.expect("validated development configuration");
		let changed = super::classify_changes(
			&changes,
			config,
			dev,
			layout,
			sets,
			client_dir_fallback,
			false,
		);
		if changed.has_work() {
			self.rescan();
			return Ok(true);
		}
		Ok(false)
	}

	/// Updates directory watches after a build and seeds newly discovered tracked
	/// dependencies into `snapshot` without overwriting stamps of existing files
	/// so that edits made during a build remain visible on the next diff.
	pub(super) fn reconcile_post_build(
		&mut self,
		snapshot: &mut BTreeMap<PathBuf, FileStamp>,
		config: &VormaBuildConfig,
		layout: &ResolvedLayout,
		sets: &WatchSets<'_>,
	) -> Result<(), BuildError> {
		for (file, stamp) in self.snapshot(config, layout, sets)? {
			if sets.server_sources.contains(&file)
				|| sets.client_watched.contains(&file)
				|| sets.critical_css_sources.contains(&file)
				|| sets
					.fallback_server_roots
					.iter()
					.any(|root| file.starts_with(root))
			{
				snapshot.entry(file).or_insert(stamp);
			}
		}
		Ok(())
	}

	fn update_watched_dirs(
		&mut self,
		dirs: BTreeSet<PathBuf>,
		ignored: &IgnoredWatchPaths,
	) -> Result<bool, BuildError> {
		// Watch the closest existing canonical parent of each path so that missing
		// inputs wake on creation and aliased paths (such as `../server` vs `server`)
		// never register duplicate OS watch descriptors for the same directory.
		let dirs: BTreeSet<_> = dirs
			.iter()
			.filter_map(|p| {
				p.ancestors()
					.find(|ancestor| ancestor.is_dir())
					.map(|dir| fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned()))
			})
			.collect();
		let mut observed = BTreeMap::new();
		for dir in dirs {
			match DirIdentity::read(&dir) {
				Ok(identity) => {
					observed.insert(dir, identity);
				}
				Err(err) if err.kind() == io::ErrorKind::NotFound => self.rescan(),
				Err(err) => return Err(BuildError::io(&dir, err)),
			}
		}
		let mut dirs = observed;
		// A directory can keep its name but lose its native watch on replacement.
		for (dir, identity) in &self.dirs {
			if dirs.get(dir) != Some(identity)
				&& let Err(err) = self.watcher.unwatch(dir)
				&& dir.exists()
				&& !matches!(err.kind, notify::ErrorKind::WatchNotFound)
			{
				return Err(BuildError::Dev(err.to_string()));
			}
		}
		let mut added_source_dir = false;
		let mut missing = Vec::new();
		for (dir, identity) in &dirs {
			if self.dirs.get(dir) == Some(identity) {
				continue;
			}
			match self.watcher.watch(dir, notify::RecursiveMode::NonRecursive) {
				Ok(()) => {
					if !ignored.is_output_path(dir) {
						added_source_dir = true;
					}
				}
				Err(_) if !dir.is_dir() => {
					missing.push(dir.clone());
					if !ignored.is_output_path(dir) {
						self.rescan();
					}
				}
				Err(err) => {
					return Err(BuildError::Dev(format!(
						"could not watch {}: {err}",
						dir.display()
					)));
				}
			}
		}
		for dir in missing {
			dirs.remove(&dir);
		}
		self.dirs = dirs;
		Ok(added_source_dir)
	}
}

fn canonicalize_with_existing_ancestor(path: &Path) -> PathBuf {
	if let Ok(canonical) = fs::canonicalize(path) {
		return canonical;
	}
	let mut suffix = Vec::new();
	let mut cursor = path;
	while let Some(name) = cursor.file_name() {
		suffix.push(name.to_os_string());
		let Some(parent) = cursor.parent() else {
			break;
		};
		if let Ok(mut canonical_parent) = fs::canonicalize(parent) {
			for part in suffix.into_iter().rev() {
				canonical_parent.push(part);
			}
			return canonical_parent;
		}
		cursor = parent;
	}
	path.to_path_buf()
}

#[derive(Clone)]
struct IgnoredWatchPaths {
	dist_dir: PathBuf,
	canonical_dist_dir: PathBuf,
	client_module_out_file: PathBuf,
	canonical_client_module_out_file: PathBuf,
	asset_module_out_file: PathBuf,
	canonical_asset_module_out_file: PathBuf,
}

impl IgnoredWatchPaths {
	fn from_layout(layout: &ResolvedLayout) -> Self {
		let asset_module_out_file = crate::tsgen::asset_module_path(&layout.client_module_out_file);
		Self {
			canonical_dist_dir: canonicalize_with_existing_ancestor(&layout.dist_dir),
			dist_dir: layout.dist_dir.clone(),
			canonical_client_module_out_file: canonicalize_with_existing_ancestor(
				&layout.client_module_out_file,
			),
			client_module_out_file: layout.client_module_out_file.clone(),
			canonical_asset_module_out_file: canonicalize_with_existing_ancestor(
				&asset_module_out_file,
			),
			asset_module_out_file,
		}
	}

	fn is_output_path(&self, path: &Path) -> bool {
		path.starts_with(&self.dist_dir)
			|| path.starts_with(&self.canonical_dist_dir)
			|| path == self.client_module_out_file
			|| path == self.canonical_client_module_out_file
			|| path == self.asset_module_out_file
			|| path == self.canonical_asset_module_out_file
	}

	fn is_ignored_dir_entry(&self, path: &Path) -> bool {
		path.file_name()
			.and_then(|s| s.to_str())
			.is_some_and(|name| IGNORED_WATCH_DIR_NAMES.contains(&name))
	}

	fn matches_lexical(&self, path: &Path) -> bool {
		self.is_output_path(path) || self.is_ignored_dir_entry(path)
	}

	fn is_ignored(&self, path: &Path) -> bool {
		if self.matches_lexical(path) {
			return true;
		}
		let should_canonicalize = path
			.file_name()
			.and_then(|s| s.to_str())
			.is_some_and(|name| {
				matches!(
					name,
					crate::contract::CLIENT_MODULE_FILE_NAME
						| crate::contract::ASSET_MODULE_FILE_NAME
				)
			})
			|| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_symlink());
		if should_canonicalize
			&& let Ok(canonical) = fs::canonicalize(path)
			&& canonical != path
		{
			return self.matches_lexical(&canonical);
		}
		false
	}
}

fn collect_watched_entries(
	config: &VormaBuildConfig,
	layout: &ResolvedLayout,
	sets: &WatchSets<'_>,
	ignored: &IgnoredWatchPaths,
	files: &mut BTreeSet<PathBuf>,
) -> Result<BTreeSet<PathBuf>, BuildError> {
	let mut dirs = BTreeSet::from([
		layout.dist_dir.clone(),
		layout.build_dir.clone(),
		layout.public_dir.clone(),
	]);
	if let Some(parent) = layout.client_module_out_file.parent() {
		dirs.insert(parent.to_owned());
	}
	if let Some(parent) = layout.dist_dir.parent() {
		dirs.insert(parent.to_owned());
	}
	for file in sets
		.server_sources
		.iter()
		.chain(sets.client_watched)
		.chain(sets.critical_css_sources)
		.chain(layout.critical_css_file.iter())
		.chain(layout.dev_config_file.iter())
	{
		if ignored.is_ignored(file) {
			continue;
		}
		if let Some(parent) = file.parent() {
			dirs.insert(parent.to_owned());
		}
		if let Ok(canonical) = fs::canonicalize(file)
			&& canonical != *file
			&& let Some(parent) = canonical.parent()
		{
			dirs.insert(parent.to_owned());
		}
		files.insert(file.clone());
	}
	let mut roots = vec![
		layout
			.entry_file
			.parent()
			.unwrap_or(&layout.root_dir)
			.to_owned(),
	];
	roots.extend(layout.static_public_assets_src_dir.iter().cloned());
	roots.extend(sets.fallback_server_roots.iter().cloned());
	for hook in &config.pre_build_hooks {
		roots.extend(
			hook.watch_paths
				.iter()
				.map(|path| resolve_path(&layout.root_dir, path)),
		);
	}
	if let Some(dev) = &config.dev {
		for rule in &dev.on_change {
			roots.extend(
				rule.triggers
					.iter()
					.filter(|pattern| !pattern.starts_with('!'))
					.map(|pattern| watch_root_for_pattern(&layout.root_dir, pattern)),
			);
		}
	}
	roots.sort();
	roots.dedup();
	for root in roots {
		if let Some(parent) = root.parent() {
			dirs.insert(parent.to_owned());
		}
		let mut ancestors = BTreeSet::new();
		scan(&root, ignored, &mut ancestors, files, &mut dirs)?;
	}
	Ok(dirs)
}

/// A glob can match any descendant of its literal directory prefix.
fn watch_root_for_pattern(root: &Path, pattern: &str) -> PathBuf {
	let mut prefix = root.to_owned();
	for part in pattern.trim_start_matches("./").split('/') {
		if IGNORED_WATCH_DIR_NAMES.contains(&part) {
			prefix.push(part);
			break;
		}
		if part.is_empty()
			|| part == "."
			|| part == ".."
			|| !part.bytes().all(|byte| {
				byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b' ')
			}) {
			break;
		}
		prefix.push(part);
	}
	prefix
}

fn scan(
	path: &Path,
	ignored: &IgnoredWatchPaths,
	ancestors: &mut BTreeSet<PathBuf>,
	files: &mut BTreeSet<PathBuf>,
	dirs: &mut BTreeSet<PathBuf>,
) -> Result<(), BuildError> {
	if ignored.is_ignored(path) {
		return Ok(());
	}
	let meta = match fs::symlink_metadata(path) {
		Ok(meta) => meta,
		Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
		Err(err) => return Err(BuildError::io(path, err)),
	};
	let (target_meta, watch_dir, canonical_opt) = if meta.is_symlink() {
		let canonical = match fs::canonicalize(path) {
			Ok(canonical) => canonical,
			Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
			Err(err) => return Err(BuildError::io(path, err)),
		};
		let target_meta = match fs::metadata(&canonical) {
			Ok(meta) => meta,
			Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
			Err(err) => return Err(BuildError::io(path, err)),
		};
		(target_meta, canonical.clone(), Some(canonical))
	} else {
		(meta, path.to_owned(), None)
	};

	if target_meta.is_dir() {
		let canonical = canonical_opt
			.unwrap_or_else(|| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned()));
		if !ancestors.insert(canonical.clone()) {
			return Ok(());
		}
		dirs.insert(watch_dir);
		let entries = match fs::read_dir(path) {
			Ok(entries) => entries,
			Err(err) if err.kind() == io::ErrorKind::NotFound => {
				ancestors.remove(&canonical);
				return Ok(());
			}
			Err(err) => return Err(BuildError::io(path, err)),
		};
		for entry in entries {
			let entry = match entry {
				Ok(entry) => entry,
				Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
				Err(err) => return Err(BuildError::io(path, err)),
			};
			scan(&entry.path(), ignored, ancestors, files, dirs)?;
		}
		ancestors.remove(&canonical);
	} else if target_meta.is_file() {
		if let Some(canonical) = canonical_opt
			&& let Some(parent) = canonical.parent()
		{
			dirs.insert(parent.to_owned());
		}
		files.insert(path.to_owned());
	}
	Ok(())
}

pub(super) fn diff_snapshots(
	before: &BTreeMap<PathBuf, FileStamp>,
	after: &BTreeMap<PathBuf, FileStamp>,
) -> Vec<PathBuf> {
	let mut changed = Vec::new();
	for (path, stamp) in after {
		if before.get(path) != Some(stamp) {
			changed.push(path.clone());
		}
	}
	for path in before.keys() {
		if !after.contains_key(path) {
			changed.push(path.clone());
		}
	}
	changed
}
