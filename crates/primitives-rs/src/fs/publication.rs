use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Seek, Write};

use crate::io::cooperative::IoOperation;

use cap_fs_ext::MetadataExt;
use cap_std::fs::{Dir as CapDir, File, OpenOptions};

use super::dir::{FileSync, apply_cap_permissions, open_regular_file, sync_dir};
use super::{
	Dir, Durability, FileMoveSource, Permissions, RelativePath, WriteError, WriteFromReaderOptions,
	WriteMode, WriteOptions, WriteOutcome,
};

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
mod exchange;

impl Dir {
	/// Check whether this directory can publish a new file at `path` before
	/// starting work with external effects. This checks that the destination
	/// is absent and uses an empty temporary sibling to test permissions and
	/// atomic no-replace rename support on this filesystem.
	///
	/// The check does not reserve the destination. Publish with
	/// [`WriteMode::CreateNew`] and handle competing writers and I/O failures.
	pub fn check_new_file_publication(
		&self,
		path: &RelativePath,
		permissions: Permissions,
	) -> io::Result<()> {
		permissions.check_supported()?;
		WriteMode::CreateNew.check_supported()?;
		let (parent, name) = self.open_parent_dir(path)?;
		inspect_write_destination(&parent, name, WriteMode::CreateNew)?;
		let mut probe = TemporaryFile::create(&parent, permissions)?;
		probe.apply_permissions(permissions)?;
		if !path_matches_open_file(&parent, &probe.entry.name, &probe.file, permissions)? {
			return Err(super::invalid_entry());
		}
		let renamed_probe = temporary_file_name()?;
		rename_file_no_replace(&parent, &probe.entry.name, &parent, &renamed_probe)?;
		probe.entry.name = renamed_probe;
		drop(probe.file);
		parent.remove_file(&probe.entry.name)?;
		probe.entry.remove_on_drop = false;
		Ok(())
	}

	/// Publishes complete bytes by renaming a newly created sibling file.
	///
	/// Parent directories must exist. Replacement destinations must be regular files
	/// with one hard link. Replacement does not preserve ownership, ACLs, or other
	/// metadata from the previous file. `PlatformDefault` uses ordinary creation
	/// permissions; an explicit Unix mode is applied before any publication.
	/// Unix temporary files start with mode `0600`, subject to the process umask;
	/// inherited ACLs are not removed. `PlatformDefault` uses a separate empty file
	/// to determine the ordinary creation mode without exposing input contents or
	/// changing the process umask.
	///
	/// `IfChanged` compares bounded chunks without allocating another file-sized
	/// buffer. An equal file is synchronized if requested, but its contents, inode,
	/// permissions, and modification time remain unchanged. An explicit permission
	/// mismatch requires replacement even when bytes match.
	///
	/// `CreateNew` atomically refuses every existing destination, including links
	/// and directories. An existing destination returns `BeforePublication` with
	/// `AlreadyExists`; its contents, permissions, and durability are not checked.
	/// Concurrent create-only writers cannot overwrite each other's published file.
	/// Native no-replace rename support is required; an unsupported platform or
	/// filesystem returns `Unsupported` without using a non-atomic substitute.
	///
	/// Other writers can replace the name after a comparison or publication. Use
	/// external coordination for compound updates. The containing dir must
	/// not be writable by a hostile actor who could replace temporary names.
	pub fn write_file_atomically(
		&self,
		path: &RelativePath,
		bytes: &[u8],
		options: WriteOptions,
	) -> Result<WriteOutcome, WriteError> {
		options.check_supported()?;
		let (parent, name) = self.open_parent_dir(path)?;
		let existing = inspect_write_destination(&parent, name, options.mode)?;
		let bytes_len = u64::try_from(bytes.len()).expect("slice length fits in u64");
		if options.mode == WriteMode::IfChanged
			&& let Some(metadata) = existing
			&& metadata.len() == bytes_len
			&& permissions_match(&metadata, options.permissions)
			&& let Some(mut file) = open_existing_for_if_changed(&parent, name, options.durability)?
			&& file_contents_match(&mut file, bytes)?
			&& path_matches_open_file(&parent, name, &file, options.permissions)?
		{
			if options.durability != Durability::None {
				file.sync_all()?;
			}
			if options.durability == Durability::FileAndDir {
				sync_dir(&parent)?;
			}
			return Ok(WriteOutcome::Unchanged);
		}

		publish_file(&parent, name, options, |file| file.write_all(bytes))
	}

	/// Publishes a bounded reader's complete input through a temporary sibling file.
	///
	/// The reader is consumed once, from its current position through EOF, without
	/// seeking. Fixed-size zeroizing buffers bound library memory use. At the size
	/// limit, one extra byte is read to distinguish EOF from overflow; that byte is
	/// consumed but never written. An overflow reports `BeforePublication` with
	/// `InvalidData`. Interrupted reads are retried. Other reader errors are preserved.
	///
	/// `IfChanged` stores the complete input in the temporary file before comparing
	/// bounded chunks against the destination. Equal contents and requested
	/// permissions preserve the destination's inode and modification time. The
	/// temporary file requires disk space up to `max_size`, even for equal input.
	/// `CreateNew` rejects a destination observed before reading without consuming
	/// the reader and atomically rejects a competing destination at publication.
	///
	/// On Unix, temporary files start with mode `0600`, subject to the process
	/// umask; inherited ACLs are not removed.
	/// Requested publication permissions are applied after the input is complete.
	/// `PlatformDefault` preserves the mode that ordinary creation would select.
	/// Other platforms use their ordinary inherited creation permissions.
	/// Before-publication failures preserve the destination; temporary-file removal
	/// is attempted on errors and unwinding. A dir synchronization failure after
	/// rename reports `PublishedButNotDurable`, as in [`Self::write_file_atomically`].
	/// That method's path, link, metadata, and concurrent-writer rules also apply.
	///
	/// An optional `operation` reports cumulative source consumption and checks
	/// cancellation between reads and writes, during comparison, and before rename.
	/// Each source read is at most 8192 bytes. Comparison reads do not add progress.
	/// Accepted cancellation reports `IoControl(IoControlError::Cancelled)` and
	/// preserves the destination. Publication and cancellation use one atomic state
	/// transition immediately before rename. After that transition, cancellation
	/// returns `TooLate`; the write reports its actual publication result, including
	/// `PublishedButNotDurable` if the subsequent dir synchronization fails.
	/// A syscall or progress callback already in progress must return before the
	/// writer can act on cancellation. Callback errors prevent publication, and
	/// their `Interrupted` kind is not retried. Callback panics unwind normally;
	/// temporary-file cleanup is attempted during unwinding.
	///
	/// ```no_run
	/// use primitives_rs::fs::{Dir, RelativePath, WriteFromReaderOptions, WriteOptions,
	///     WriteMode, Permissions, Durability};
	/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
	/// let dir = Dir::open("media")?;
	/// let mut input = std::fs::File::open("incoming.bin")?;
	/// dir.write_file_from_reader_atomically(
	///     &RelativePath::new("asset.bin")?, &mut input,
	///     WriteFromReaderOptions {
	///         max_size: 10 * 1024 * 1024 * 1024, operation: None,
	///         file: WriteOptions { mode: WriteMode::CreateNew,
	///             permissions: Permissions::PlatformDefault,
	///             durability: Durability::FileAndDir },
	///     },
	/// )?;
	/// # Ok(())
	/// # }
	/// ```
	pub fn write_file_from_reader_atomically<R: Read + ?Sized>(
		&self,
		path: &RelativePath,
		reader: &mut R,
		mut options: WriteFromReaderOptions<'_>,
	) -> Result<WriteOutcome, WriteError> {
		let policy = options.file;
		let mut operation = options.operation.take();
		check_cancellation(operation.as_ref())?;
		policy.check_supported()?;
		let (parent, name) = self.open_parent_dir(path)?;
		inspect_write_destination(&parent, name, policy.mode)?;
		let mut temporary = TemporaryFile::create(&parent, policy.permissions)?;
		copy_bounded(
			reader,
			&mut temporary.file,
			options.max_size,
			operation.as_mut(),
		)?;
		check_cancellation(operation.as_ref())?;
		if policy.mode == WriteMode::IfChanged
			&& let Some(metadata) = inspect_destination(&parent, name)?
			&& metadata.len() == temporary.file.metadata()?.len()
			&& permissions_match(&metadata, policy.permissions)
			&& let Some(mut existing) =
				open_existing_for_if_changed(&parent, name, policy.durability)?
		{
			temporary.file.rewind()?;
			if stream_contents_match(
				&mut temporary.file,
				&mut existing,
				metadata.len(),
				operation.as_ref(),
			)? && path_matches_open_file(&parent, name, &existing, policy.permissions)?
			{
				check_cancellation(operation.as_ref())?;
				if policy.durability != Durability::None {
					existing.sync_all()?;
				}
				if policy.durability == Durability::FileAndDir {
					sync_dir(&parent)?;
				}
				if let Some(operation) = operation {
					operation.finish_cancellable_work()?;
				}
				return Ok(WriteOutcome::Unchanged);
			}
		}
		temporary.publish(name, policy, operation)
	}

	/// Publishes an existing regular file by atomically moving its directory entry.
	///
	/// The source and destination must be on the same filesystem. Both parent dirs
	/// must exist and must exclude hostile name replacement. The caller must exclude
	/// concurrent source writes until this method returns. Source links, multiple
	/// hard links, and source/destination aliases are rejected.
	///
	/// Explicit permissions are applied to the source before publication; a failure
	/// can therefore leave changed source permissions. `PlatformDefault` preserves
	/// source permissions. `IfChanged` preserves both files when the destination
	/// already matches. Every other success removes the source name. Cross-filesystem
	/// moves fail without copying. `FileAndDir` synchronizes both parent dirs after
	/// publication; a synchronization failure reports `PublishedButNotDurable`.
	pub fn move_file_atomically(
		&self,
		destination: &RelativePath,
		source: FileMoveSource<'_>,
		options: WriteOptions,
	) -> Result<WriteOutcome, WriteError> {
		options.check_supported()?;
		let (source_parent, source_name) = source.dir.open_parent_dir(source.path)?;
		let mut file =
			open_regular_file(&source_parent, source_name, file_sync(options.durability))?;
		let source_metadata = file.metadata()?;
		if source_metadata.nlink() != 1 {
			return Err(super::invalid_entry().into());
		}
		let (parent, name) = self.open_parent_dir(destination)?;
		let parents = RenameParents::new([&parent, &source_parent])?;
		let existing = inspect_write_destination(&parent, name, options.mode)?;
		if let Some(metadata) = existing {
			if metadata.dev() == source_metadata.dev() && metadata.ino() == source_metadata.ino() {
				return Err(io::Error::new(
					io::ErrorKind::InvalidInput,
					"move source and destination refer to the same file",
				)
				.into());
			}
			if options.mode == WriteMode::IfChanged
				&& metadata.len() == source_metadata.len()
				&& permissions_match(&metadata, options.permissions)
				&& let Some(mut destination_file) =
					open_existing_for_if_changed(&parent, name, options.durability)?
				&& stream_contents_match(
					&mut file,
					&mut destination_file,
					source_metadata.len(),
					None,
				)?
				&& path_matches_open_file(&parent, name, &destination_file, options.permissions)?
				&& path_matches_open_file(
					&source_parent,
					source_name,
					&file,
					Permissions::PlatformDefault,
				)? {
				if options.durability != Durability::None {
					destination_file.sync_all()?;
				}
				if options.durability == Durability::FileAndDir {
					sync_dir(&parent)?;
				}
				return Ok(WriteOutcome::Unchanged);
			}
		}
		apply_cap_permissions(&file, options.permissions)?;
		if options.durability != Durability::None {
			file.sync_all()?;
		}
		if !path_matches_open_file(&source_parent, source_name, &file, options.permissions)? {
			return Err(super::invalid_entry().into());
		}
		drop(file);
		if options.mode == WriteMode::CreateNew {
			rename_file_no_replace(&source_parent, source_name, &parent, name)?;
		} else {
			inspect_destination(&parent, name)?;
			source_parent.rename(source_name, &parent, name)?;
		}
		if options.durability == Durability::FileAndDir {
			parents.sync().map_err(WriteError::PublishedButNotDurable)?;
		}
		Ok(WriteOutcome::Published)
	}

	/// Atomically exchanges two existing regular files beneath this dir. Each
	/// file retains its identity, permissions and open handles. Both files must
	/// be readable, on the same filesystem, distinct and singly linked. This
	/// requires native exchange support on Linux, Android or Apple platforms.
	/// Unsupported platforms and filesystems return `Unsupported` without copying.
	///
	/// The exchange keeps both entries present at the instant of the swap. A
	/// concurrent atomic save can therefore appear at the opposite path. Inspect
	/// both files before discarding either. Callers must exclude hostile changes
	/// to the directories, in-place writes and changes to the kinds of entries.
	///
	/// `File` and `FileAndDir` synchronize both files before the exchange and
	/// any observed replacement afterwards. `FileAndDir` also synchronizes both
	/// parent dirs afterwards. [`WriteError::PublishedButNotDurable`] means the
	/// exchange occurred but synchronization failed. Do not blindly retry it.
	pub fn exchange_files_atomically(
		&self,
		paths: [&RelativePath; 2],
		durability: Durability,
	) -> Result<(), WriteError> {
		#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
		{
			exchange::FileExchange::prepare(self, paths, durability)?.publish()
		}
		#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
		{
			let _ = (paths, durability);
			Err(io::Error::new(
				io::ErrorKind::Unsupported,
				"atomic file exchange is unavailable on this platform",
			)
			.into())
		}
	}

	pub(super) fn copy_open_file_in_parent(
		parent: &CapDir,
		name: &OsStr,
		source: &mut std::fs::File,
		max_size: u64,
		options: WriteOptions,
	) -> Result<WriteOutcome, WriteError> {
		options.check_supported()?;
		let source_size = source.metadata()?.len();
		if source_size > max_size {
			return Err(copy_limit_error().into());
		}
		if let Some(metadata) = inspect_write_destination(parent, name, options.mode)?
			&& options.mode == WriteMode::IfChanged
			&& metadata.len() == source_size
			&& permissions_match(&metadata, options.permissions)
			&& let Some(mut existing) =
				open_existing_for_if_changed(parent, name, options.durability)?
		{
			if stream_contents_match(&mut existing, source, source_size, None)?
				&& path_matches_open_file(parent, name, &existing, options.permissions)?
			{
				if options.durability != Durability::None {
					existing.sync_all()?;
				}
				if options.durability == Durability::FileAndDir {
					sync_dir(parent)?;
				}
				return Ok(WriteOutcome::Unchanged);
			}
			source.rewind()?;
		}
		publish_file(parent, name, options, |file| {
			copy_bounded(source, file, max_size, None)
		})
	}
}

struct RenameParents<'a> {
	first: &'a CapDir,
	other: Option<&'a CapDir>,
}

impl<'a> RenameParents<'a> {
	fn new([first, second]: [&'a CapDir; 2]) -> io::Result<Self> {
		let first_metadata = first.dir_metadata()?;
		let second_metadata = second.dir_metadata()?;
		if first_metadata.dev() != second_metadata.dev() {
			return Err(io::Error::new(
				io::ErrorKind::CrossesDevices,
				"rename paths are on different filesystems",
			));
		}
		Ok(Self {
			first,
			other: (first_metadata.ino() != second_metadata.ino()).then_some(second),
		})
	}

	fn sync(&self) -> io::Result<()> {
		let result = sync_dir(self.first);
		// After publication try both dirs even when the first sync failed.
		match self.other {
			Some(other) => result.and(sync_dir(other)),
			None => result,
		}
	}
}

fn open_existing_for_if_changed(
	parent: &CapDir,
	name: &OsStr,
	durability: Durability,
) -> io::Result<Option<File>> {
	match open_regular_file(parent, name, file_sync(durability)) {
		Ok(file) => Ok(Some(file)),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
		Err(error) => Err(error),
	}
}

/// Returns whether this module synchronizes a handle for `durability`.
fn file_sync(durability: Durability) -> FileSync {
	match durability {
		Durability::None => FileSync::NotRequired,
		Durability::File | Durability::FileAndDir => FileSync::Required,
	}
}

fn publish_file(
	parent: &CapDir,
	name: &OsStr,
	options: WriteOptions,
	write_fn: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<WriteOutcome, WriteError> {
	let mut temporary = TemporaryFile::create(parent, options.permissions)?;
	write_fn(&mut temporary.file)?;
	temporary.publish(name, options, None)
}

fn inspect_write_destination(
	parent: &CapDir,
	name: &OsStr,
	mode: WriteMode,
) -> io::Result<Option<cap_std::fs::Metadata>> {
	if mode != WriteMode::CreateNew {
		return inspect_destination(parent, name);
	}
	match parent.symlink_metadata(name) {
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
		Err(error) => Err(error),
		Ok(_) => Err(io::Error::new(
			io::ErrorKind::AlreadyExists,
			"atomic create-only destination already exists",
		)),
	}
}

#[cfg(any(
	target_os = "linux",
	target_os = "android",
	target_vendor = "apple",
	target_os = "redox"
))]
fn rename_file_no_replace(
	source_parent: &CapDir,
	source: &OsStr,
	destination_parent: &CapDir,
	destination: &OsStr,
) -> io::Result<()> {
	use rustix::fs::{RenameFlags, renameat_with};

	renameat_with(
		source_parent,
		source,
		destination_parent,
		destination,
		RenameFlags::NOREPLACE,
	)
	.map_err(native_rename_error)
}

#[cfg(any(
	target_os = "linux",
	target_os = "android",
	target_vendor = "apple",
	target_os = "redox"
))]
fn native_rename_error(error: rustix::io::Errno) -> io::Error {
	use rustix::io::Errno;
	match error {
		Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP => {}
		// Apple has separate errno values for ENOTSUP and EOPNOTSUPP.
		#[cfg(target_vendor = "apple")]
		Errno::NOTSUP => {}
		_ => return error.into(),
	}
	io::Error::new(io::ErrorKind::Unsupported, error)
}

#[cfg(not(any(
	target_os = "linux",
	target_os = "android",
	target_vendor = "apple",
	target_os = "redox"
)))]
fn rename_file_no_replace(_: &CapDir, _: &OsStr, _: &CapDir, _: &OsStr) -> io::Result<()> {
	Err(io::Error::new(
		io::ErrorKind::Unsupported,
		"atomic create-only publication is unavailable on this platform",
	))
}

fn inspect_destination(parent: &CapDir, name: &OsStr) -> io::Result<Option<cap_std::fs::Metadata>> {
	match parent.symlink_metadata(name) {
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
		Err(error) => Err(error),
		Ok(metadata) if metadata.is_file() && metadata.nlink() == 1 => Ok(Some(metadata)),
		// A concurrent replacement can unlink the inode while macOS obtains its
		// metadata. That inode no longer names a destination to inspect.
		Ok(metadata) if metadata.is_file() && metadata.nlink() == 0 => Ok(None),
		Ok(_) => Err(super::invalid_entry()),
	}
}

fn path_matches_open_file(
	parent: &CapDir,
	name: &OsStr,
	file: &File,
	permissions: Permissions,
) -> io::Result<bool> {
	let Some(current) = inspect_destination(parent, name)? else {
		return Ok(false);
	};
	let opened = file.metadata()?;
	Ok(current.dev() == opened.dev()
		&& current.ino() == opened.ino()
		&& opened.nlink() == 1
		&& permissions_match(&opened, permissions))
}

fn permissions_match(metadata: &cap_std::fs::Metadata, permissions: Permissions) -> bool {
	#[cfg(unix)]
	if let Permissions::Unix(mode) = permissions {
		use cap_std::fs::PermissionsExt;
		return metadata.permissions().mode() & 0o7777 == mode.bits();
	}
	let _ = (metadata, permissions);
	true
}

fn file_contents_match(file: &mut File, expected: &[u8]) -> io::Result<bool> {
	let expected_len = u64::try_from(expected.len()).expect("slice length fits in u64");
	if file.metadata()?.len() != expected_len {
		return Ok(false);
	}
	let mut buffer = zeroize::Zeroizing::new([0u8; 8192]);
	let mut offset = 0;
	while offset < expected.len() {
		let count = buffer.len().min(expected.len() - offset);
		match file.read(&mut buffer[..count]) {
			Ok(0) => return Ok(false),
			Ok(read) => {
				if read > count {
					return Err(invalid_io_count(
						"reader returned more bytes than requested",
					));
				}
				if buffer[..read] != expected[offset..offset + read] {
					return Ok(false);
				}
				offset += read;
			}
			Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
			Err(error) => return Err(error),
		}
	}
	loop {
		match file.read(&mut buffer[..1]) {
			Ok(read) => {
				if read > 1 {
					return Err(invalid_io_count(
						"reader returned more bytes than requested",
					));
				}
				return Ok(read == 0);
			}
			Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
			Err(error) => return Err(error),
		}
	}
}

struct TemporaryFile<'a> {
	// Close the handle before the staged name is removed, including on Windows.
	file: File,
	entry: StagedEntry<'a>,
	platform_default_permissions: Option<cap_std::fs::Permissions>,
}

struct StagedEntry<'a> {
	parent: &'a CapDir,
	name: OsString,
	remove_on_drop: bool,
}

impl StagedEntry<'_> {
	fn rename_into(mut self, destination: &OsStr, mode: WriteMode) -> io::Result<()> {
		if mode == WriteMode::CreateNew {
			rename_file_no_replace(self.parent, &self.name, self.parent, destination)?;
		} else {
			self.parent.rename(&self.name, self.parent, destination)?;
		}
		self.remove_on_drop = false;
		Ok(())
	}
}

impl Drop for StagedEntry<'_> {
	fn drop(&mut self) {
		if self.remove_on_drop {
			let _ = self.parent.remove_file(&self.name);
		}
	}
}

#[cfg(unix)]
fn probe_platform_default_permissions(parent: &CapDir) -> io::Result<cap_std::fs::Permissions> {
	// An empty probe records the effective creation mode, including the umask,
	// without changing process-wide state. It never receives input contents:
	// chmod would not revoke a descriptor opened before a mode restriction.
	let mut options = OpenOptions::new();
	options.create_new(true).read(true).write(true);
	let probe = TemporaryFile::create_with_options(parent, &options, None)?;
	Ok(probe.file.metadata()?.permissions())
}

#[cfg(all(feature = "sqlite-backup", unix))]
pub(crate) fn probe_platform_default_mode(parent: &CapDir) -> io::Result<u32> {
	use cap_std::fs::PermissionsExt;
	Ok(probe_platform_default_permissions(parent)?.mode() & 0o777)
}

fn temporary_file_name() -> io::Result<OsString> {
	let mut random = [0u8; 16];
	crate::random::secure_bytes::fill_random_bytes(&mut random).map_err(io::Error::other)?;
	Ok(OsString::from(format!(
		"{}{:032x}{}",
		crate::contract::ATOMIC_WRITE_TEMP_FILE_PREFIX,
		u128::from_le_bytes(random),
		crate::contract::ATOMIC_WRITE_TEMP_FILE_SUFFIX,
	)))
}

impl<'a> TemporaryFile<'a> {
	fn create(parent: &'a CapDir, permissions: Permissions) -> io::Result<Self> {
		#[cfg(not(unix))]
		let _ = permissions;
		let mut options = OpenOptions::new();
		options.create_new(true).read(true).write(true);
		#[cfg(not(unix))]
		let platform_default_permissions = None;
		#[cfg(unix)]
		let platform_default_permissions = {
			use cap_std::fs::OpenOptionsExt;
			let inherited = if matches!(permissions, Permissions::PlatformDefault) {
				Some(probe_platform_default_permissions(parent)?)
			} else {
				None
			};
			options.mode(0o600);
			inherited
		};
		Self::create_with_options(parent, &options, platform_default_permissions)
	}

	fn create_with_options(
		parent: &'a CapDir,
		options: &OpenOptions,
		platform_default_permissions: Option<cap_std::fs::Permissions>,
	) -> io::Result<Self> {
		for _ in 0..32 {
			let name = temporary_file_name()?;
			match parent.open_with(&name, options) {
				Ok(file) => {
					return Ok(Self {
						file,
						entry: StagedEntry {
							parent,
							name,
							remove_on_drop: true,
						},
						platform_default_permissions,
					});
				}
				Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
				Err(error) => return Err(error),
			}
		}
		Err(io::Error::new(
			io::ErrorKind::AlreadyExists,
			"temporary-file names collided on every attempt",
		))
	}

	fn apply_permissions(&mut self, permissions: Permissions) -> io::Result<()> {
		if let Some(inherited) = self.platform_default_permissions.take() {
			self.file.set_permissions(inherited)?;
		}
		apply_cap_permissions(&self.file, permissions)
	}

	fn publish(
		mut self,
		destination: &OsStr,
		options: WriteOptions,
		operation: Option<IoOperation<'_>>,
	) -> Result<WriteOutcome, WriteError> {
		check_cancellation(operation.as_ref())?;
		let parent = self.entry.parent;
		self.apply_permissions(options.permissions)?;
		check_cancellation(operation.as_ref())?;
		if options.durability != Durability::None {
			self.file.sync_all()?;
		}
		// Recheck names after writing so an observed link or special file cannot
		// be treated as an ordinary replacement destination.
		if options.mode != WriteMode::CreateNew {
			inspect_destination(parent, destination)?;
		}
		if !path_matches_open_file(parent, &self.entry.name, &self.file, options.permissions)? {
			return Err(super::invalid_entry().into());
		}
		if let Some(operation) = operation {
			operation.finish_cancellable_work()?;
		}
		drop(self.file);
		self.entry.rename_into(destination, options.mode)?;
		if options.durability == Durability::FileAndDir {
			sync_dir(parent).map_err(WriteError::PublishedButNotDurable)?;
		}
		Ok(WriteOutcome::Published)
	}
}

fn invalid_io_count(message: &'static str) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidData, message)
}

fn copy_limit_error() -> io::Error {
	io::Error::new(
		io::ErrorKind::InvalidData,
		"file copy exceeds its byte limit",
	)
}

fn read_retrying_interrupted(
	reader: &mut (impl Read + ?Sized),
	buffer: &mut [u8],
	operation: Option<&IoOperation<'_>>,
) -> io::Result<usize> {
	loop {
		check_cancellation(operation)?;
		match reader.read(buffer) {
			Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
			result => return result,
		}
	}
}

fn copy_bounded(
	source: &mut (impl Read + ?Sized),
	destination: &mut impl Write,
	max_size: u64,
	mut operation: Option<&mut IoOperation<'_>>,
) -> io::Result<()> {
	let mut buffer = zeroize::Zeroizing::new([0u8; 8192]);
	let mut remaining = max_size;
	while remaining != 0 {
		let buffer_len = u64::try_from(buffer.len()).expect("buffer size fits in u64");
		let limit = usize::try_from(remaining.min(buffer_len)).expect("chunk size fits in usize");
		let count = read_source(source, &mut buffer[..limit], operation.as_deref_mut())?;
		if count == 0 {
			return Ok(());
		}
		if count > limit {
			return Err(invalid_io_count(
				"reader returned more bytes than requested",
			));
		}
		write_chunk(destination, &buffer[..count], operation.as_deref())?;
		let count_u64 = u64::try_from(count).expect("read count fits in u64");
		remaining = remaining
			.checked_sub(count_u64)
			.ok_or_else(|| invalid_io_count("reader returned more bytes than requested"))?;
	}
	let probe = read_source(source, &mut buffer[..1], operation)?;
	if probe > 1 {
		return Err(invalid_io_count(
			"reader returned more bytes than requested",
		));
	}
	if probe != 0 {
		return Err(copy_limit_error());
	}
	Ok(())
}

fn stream_contents_match(
	first: &mut impl Read,
	second: &mut impl Read,
	size: u64,
	operation: Option<&IoOperation<'_>>,
) -> io::Result<bool> {
	let mut left = zeroize::Zeroizing::new([0u8; 8192]);
	let mut right = zeroize::Zeroizing::new([0u8; 8192]);
	let mut remaining = size;
	while remaining != 0 {
		let left_len = u64::try_from(left.len()).expect("buffer size fits in u64");
		let count = usize::try_from(remaining.min(left_len)).expect("chunk size fits in usize");
		match read_exact_checked(first, &mut left[..count], operation)
			.and_then(|()| read_exact_checked(second, &mut right[..count], operation))
		{
			Ok(()) => {}
			Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
			Err(error) => return Err(error),
		}
		if left[..count] != right[..count] {
			return Ok(false);
		}
		let count_u64 = u64::try_from(count).expect("chunk size fits in u64");
		remaining = remaining
			.checked_sub(count_u64)
			.expect("chunk size does not exceed remaining bytes");
	}
	let first_extra = read_retrying_interrupted(first, &mut left[..1], operation)?;
	if first_extra > 1 {
		return Err(invalid_io_count(
			"reader returned more bytes than requested",
		));
	}
	if first_extra != 0 {
		return Ok(false);
	}
	let second_extra = read_retrying_interrupted(second, &mut right[..1], operation)?;
	if second_extra > 1 {
		return Err(invalid_io_count(
			"reader returned more bytes than requested",
		));
	}
	Ok(second_extra == 0)
}

fn check_cancellation(operation: Option<&IoOperation<'_>>) -> io::Result<()> {
	if let Some(operation) = operation {
		operation.check_cancellation().map_err(io::Error::other)?;
	}
	Ok(())
}

fn read_source(
	reader: &mut (impl Read + ?Sized),
	buffer: &mut [u8],
	mut operation: Option<&mut IoOperation<'_>>,
) -> io::Result<usize> {
	loop {
		let result = match operation.as_deref_mut() {
			Some(operation) => operation.read(reader, buffer),
			None => reader.read(buffer),
		};
		match result {
			Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
			result => return result,
		}
	}
}

fn write_chunk(
	writer: &mut impl Write,
	mut bytes: &[u8],
	operation: Option<&IoOperation<'_>>,
) -> io::Result<()> {
	while !bytes.is_empty() {
		check_cancellation(operation)?;
		match writer.write(bytes) {
			Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
			Ok(count) => {
				if count > bytes.len() {
					return Err(invalid_io_count("writer reported more bytes than supplied"));
				}
				bytes = &bytes[count..];
			}
			Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
			Err(error) => return Err(error),
		}
	}
	Ok(())
}

fn read_exact_checked(
	reader: &mut impl Read,
	mut buffer: &mut [u8],
	operation: Option<&IoOperation<'_>>,
) -> io::Result<()> {
	while !buffer.is_empty() {
		let count = read_retrying_interrupted(reader, buffer, operation)?;
		if count == 0 {
			return Err(io::ErrorKind::UnexpectedEof.into());
		}
		if count > buffer.len() {
			return Err(invalid_io_count(
				"reader returned more bytes than requested",
			));
		}
		buffer = &mut buffer[count..];
	}
	Ok(())
}
