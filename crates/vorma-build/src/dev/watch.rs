//! Native filesystem notifications wake the development build. Snapshots coalesce editor saves and reconcile missed events.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use notify::Watcher;
use primitives_rs::fs::{Dir, RelativePath};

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
					(Some(prev), Some(curr)) if prev == curr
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

#[derive(Default)]
struct ChangeQueue {
	hints: ChangeHints,
	path_limit: usize,
}

impl ChangeQueue {
	fn record(&mut self, need_rescan: bool, canonical_paths: Vec<PathBuf>) {
		if need_rescan || canonical_paths.is_empty() {
			self.hints = ChangeHints::Rescan;
		} else if let ChangeHints::Paths(paths) = &mut self.hints {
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
	dirs: BTreeSet<PathBuf>,
	files: BTreeMap<PathBuf, FileStamp>,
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
		let tx = signal.clone();
		let watcher =
			notify::recommended_watcher(move |event: notify::Result<notify::Event>| match event {
				Ok(event)
					if event.need_rescan()
						|| !matches!(event.kind, notify::EventKind::Access(_)) =>
				{
					let need_rescan = event.need_rescan() || event.paths.is_empty();
					let canonical_paths = if need_rescan {
						Vec::new()
					} else {
						event
							.paths
							.into_iter()
							.map(|path| fs::canonicalize(&path).unwrap_or(path))
							.collect()
					};
					tx.send_modify(|changes| changes.record(need_rescan, canonical_paths));
				}
				Err(err) => {
					eprintln!("[vorma dev] file watcher warning: {err}; reconciling via snapshot");
					tx.send_modify(|changes| changes.hints = ChangeHints::Rescan);
				}
				_ => {}
			})
			.map_err(|err| BuildError::Dev(err.to_string()))?;
		Ok(Self {
			watcher,
			dirs: BTreeSet::new(),
			files: BTreeMap::new(),
			changes,
			signal,
			initialized: false,
		})
	}

	pub(super) fn rescan(&self) {
		self.signal
			.send_modify(|changes| changes.hints = ChangeHints::Rescan);
	}

	pub(super) fn mark_seen(&mut self) {
		let _ = self.changes.borrow_and_update();
	}

	pub(super) async fn changed(&mut self) -> Result<(), BuildError> {
		self.changes
			.changed()
			.await
			.map_err(|err| BuildError::Dev(err.to_string()))?;
		self.mark_seen();
		Ok(())
	}

	pub(super) fn snapshot(
		&mut self,
		config: &VormaBuildConfig,
		layout: &ResolvedLayout,
		sets: &WatchSets<'_>,
	) -> Result<BTreeMap<PathBuf, FileStamp>, BuildError> {
		let mut files = BTreeSet::new();
		let dirs = collect_watched_entries(config, layout, sets, &mut files)?;
		let dir_count = dirs.len();
		let added = self.update_watched_dirs(dirs)?;
		let mut changes = ChangeHints::default();
		self.signal.send_if_modified(|pending| {
			pending.path_limit = files.len().saturating_add(dir_count);
			changes = std::mem::take(&mut pending.hints);
			false
		});
		if self.initialized && added {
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

	fn update_watched_dirs(&mut self, dirs: BTreeSet<PathBuf>) -> Result<bool, BuildError> {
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
		let mut added = false;
		for dir in dirs.difference(&self.dirs) {
			self.watcher
				.watch(dir, notify::RecursiveMode::NonRecursive)
				.map_err(|err| {
					BuildError::Dev(format!("could not watch {}: {err}", dir.display()))
				})?;
			added = true;
		}
		for dir in self.dirs.difference(&dirs) {
			if let Err(err) = self.watcher.unwatch(dir)
				&& dir.exists()
				&& !matches!(err.kind, notify::ErrorKind::WatchNotFound)
			{
				return Err(BuildError::Dev(err.to_string()));
			}
		}
		self.dirs = dirs;
		Ok(added)
	}
}

fn collect_watched_entries(
	config: &VormaBuildConfig,
	layout: &ResolvedLayout,
	sets: &WatchSets<'_>,
	files: &mut BTreeSet<PathBuf>,
) -> Result<BTreeSet<PathBuf>, BuildError> {
	let mut dirs = BTreeSet::new();
	for file in sets
		.server_sources
		.iter()
		.chain(sets.client_watched)
		.chain(sets.critical_css_sources)
		.chain(layout.critical_css_file.iter())
	{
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
		scan(&root, layout, &mut ancestors, files, &mut dirs)?;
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
	layout: &ResolvedLayout,
	ancestors: &mut BTreeSet<PathBuf>,
	files: &mut BTreeSet<PathBuf>,
	dirs: &mut BTreeSet<PathBuf>,
) -> Result<(), BuildError> {
	if is_ignored_watch_path(path, layout) {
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
		for entry in fs::read_dir(path).map_err(|err| BuildError::io(path, err))? {
			let entry = entry.map_err(|err| BuildError::io(path, err))?;
			scan(&entry.path(), layout, ancestors, files, dirs)?;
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

fn is_ignored_watch_path(path: &Path, layout: &ResolvedLayout) -> bool {
	if path.starts_with(&layout.dist_dir)
		|| path == layout.ts_gen_out_file
		|| path == crate::tsgen::ambient_types_path(&layout.ts_gen_out_file)
	{
		return true;
	}
	if let Some(name) = path.file_name().and_then(|s| s.to_str())
		&& IGNORED_WATCH_DIR_NAMES.contains(&name)
	{
		return true;
	}
	false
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
