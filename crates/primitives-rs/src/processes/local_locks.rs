//! Cooperative local process locks with persistent files and diagnostic records.
//!
//! On Unix and Windows, acquisition attempts an exclusive OS file lock once and
//! returns [`LockError::Contended`] if another handle holds that lock.
//! The acquiring process releases the lock when it drops its last guard,
//! even during a concurrent child spawn. After a fork, a child must acquire
//! its own locks. Inherited guards fail validation and dropping them cannot
//! unlock the parent's handles.
//!
//! Process suspension retains ownership. If the owner exits without running
//! destructors or the OS rejects an explicit unlock, the lock can persist
//! until the last open handle closes, including handles inherited by children.
//!
//! Every [`ProcessLock`] participant must use the same dedicated lock file. This module never
//! deletes or atomically replaces that file: replacement would let participants
//! lock different files at the same path. Applications must keep the lock file and
//! its ancestor directories stable throughout every participant's lifetime. The
//! directory must not permit hostile modifications. [`ProcessLock`] refuses symbolic
//! links, multiple hard links, special files, and observed identity changes.
//!
//! The OS lock determines ownership. The file's PID record can be stale, partial,
//! or unreadable, so diagnostic data must never authorize lock recovery or process
//! termination. Acquisition repairs recognized incomplete records after obtaining
//! the OS lock and refuses unrelated contents. Empty files and exact record
//! prefixes are recognized, so the path must be dedicated to this protocol.
//!
//! These operations use synchronous filesystem calls without waiting for lock
//! availability. Applications choose whether and when to retry contention. Use
//! local filesystems with reliable OS locks; this protocol provides no distributed
//! lease or protection against uncooperative writers. Supported platforms are
//! Linux, FreeBSD, Apple platforms, and Windows. Other Unix platforms return
//! [`LockError::UnsupportedPlatform`] before opening or creating a file.
//!
//! ```no_run
//! use primitives_rs::fs::{Dir, Permissions, RelativePath, UnixMode};
//! use primitives_rs::processes::local_locks::{ExistingLockPermissions, LockOptions, ProcessLock};
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let dir = Dir::open("./application-state")?;
//! let path = RelativePath::new("update.lock")?;
//! let guard = ProcessLock::try_acquire(&dir, &path, LockOptions {
//!     permissions: Permissions::Unix(UnixMode::OWNER_READ_WRITE),
//!     existing_permissions: ExistingLockPermissions::RequireOwnerOnly,
//! })?;
//! // Perform the application's coordinated work while retaining the guard.
//! drop(guard);
//! # Ok(())
//! # }
//! ```

use std::ffi::OsStr;
use std::fmt;
use std::fs::{File, TryLockError};
use std::io::{self, Seek, Write};
use std::path::Path;
use std::sync::Arc;

use cap_fs_ext::{FollowSymlinks, MetadataExt, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::fs::{Dir as CapDir, Metadata, OpenOptions};

use crate::contract::PROCESS_LOCK_RECORD_PREFIX as RECORD_PREFIX;
use crate::fs::{
	Dir, DirIdentity, Permissions, RelativePath, apply_permissions, clear_nonblocking,
	path_does_not_resolve,
};
use crate::io::bounded_reads::{ReadError, ReadOptions, read_to_end};

// A u32 PID needs at most ten decimal digits followed by one newline.
const MAX_RECORD_SIZE: usize = RECORD_PREFIX.len() + 11;

#[cfg(unix)]
pub(crate) mod internal_hooks {
	use std::fs::File;

	use super::{Dir, LockError, LockOptions, RelativePath, open_lock_file};

	/// Opens a lock file inside the parent of `path` without taking the OS lock.
	pub fn open_lock_file_in_parent(
		dir: &Dir,
		path: &RelativePath,
		policy: LockOptions,
	) -> Result<File, LockError> {
		let (parent, name) = dir.open_parent_dir(path)?;
		open_lock_file(&parent, name, policy)
	}

	/// Verifies that `path` under `dir` still refers to the opened lock `file`.
	pub fn validate_lock_path(
		dir: &Dir,
		path: &RelativePath,
		file: &File,
	) -> Result<(), LockError> {
		super::validate_lock_path(dir, path, file, super::ExistingLockPermissions::AllowAny)
	}
}

/// Ownership and permission verification policy for an existing lock file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExistingLockPermissions {
	/// Accepts any existing singly linked regular lock file without checking
	/// ownership or Unix mode bits.
	AllowAny,
	/// Requires an existing lock file to belong to the effective user and carry
	/// no group, other, or special permission bits (`mode & 0o7077 == 0`) on
	/// Unix, failing closed without modifying permissions or contents.
	/// Returns `Unsupported` on non-Unix platforms.
	RequireOwnerOnly,
}

/// Creation and existing-file verification policy for a dedicated lock file.
#[derive(Clone, Copy, Debug)]
pub struct LockOptions {
	/// Permissions for a new file. Existing files retain their permissions.
	/// Every participant needs read and write access to the file.
	pub permissions: Permissions,
	/// Ownership and permission checks enforced on an existing lock file before
	/// locking or writing.
	pub existing_permissions: ExistingLockPermissions,
}

/// A failure to acquire or validate a local process lock.
#[derive(Debug)]
pub enum LockError {
	/// Another open handle held the OS lock when acquisition was attempted.
	Contended {
		/// A PID read from a complete diagnostic record, when available. This
		/// value can be stale even while another process holds the OS lock.
		/// Windows can deny a competing reader access to the locked file, in
		/// which case this field is `None`.
		recorded_process_id: Option<u32>,
	},
	/// The entry is not a regular file or has multiple hard links.
	InvalidFile,
	/// The file contains unrelated, malformed, or oversized data.
	InvalidRecord,
	/// A previously observed file or directory disappeared or was replaced,
	/// or a component of its path no longer resolves.
	PathChanged,
	/// The guard was inherited from another process and cannot authorize work here.
	InheritedGuard,
	/// This platform does not provide the supported handle-owned lock semantics.
	UnsupportedPlatform,
	/// Opening, inspecting, locking, or writing the file failed.
	Io(io::Error),
}

impl fmt::Display for LockError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Contended {
				recorded_process_id: Some(pid),
			} => write!(f, "process lock is held; diagnostic record names PID {pid}"),
			Self::Contended {
				recorded_process_id: None,
			} => f.write_str("process lock is held; no complete owner record is available"),
			Self::InvalidFile => f.write_str("process lock requires a singly linked regular file"),
			Self::InvalidRecord => f.write_str("process lock file contains an unrecognized record"),
			Self::PathChanged => {
				f.write_str("process lock path no longer names the observed file or directory")
			}
			Self::InheritedGuard => f.write_str("process lock belongs to another process"),
			Self::UnsupportedPlatform => {
				f.write_str("handle-owned process locks are unsupported on this platform")
			}
			Self::Io(source) => write!(f, "process lock I/O failed: {source}"),
		}
	}
}

impl std::error::Error for LockError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Io(source) => Some(source),
			_ => None,
		}
	}
}

impl From<io::Error> for LockError {
	fn from(source: io::Error) -> Self {
		Self::Io(source)
	}
}

#[derive(Debug)]
struct ExclusiveLock {
	file: File,
	acquiring_process_id: u32,
}

impl ExclusiveLock {
	fn try_acquire(
		mut file: File,
		read_recorded_process_id_fn: impl FnOnce(&mut File) -> Option<u32>,
	) -> Result<Self, LockError> {
		match file.try_lock() {
			Ok(()) => Ok(Self {
				file,
				acquiring_process_id: std::process::id(),
			}),
			Err(TryLockError::WouldBlock) => Err(LockError::Contended {
				recorded_process_id: read_recorded_process_id_fn(&mut file),
			}),
			Err(TryLockError::Error(error)) => Err(error.into()),
		}
	}

	fn validate_owner(&self) -> Result<(), LockError> {
		if self.acquiring_process_id != std::process::id() {
			return Err(LockError::InheritedGuard);
		}
		Ok(())
	}
}

impl Drop for ExclusiveLock {
	fn drop(&mut self) {
		// A concurrent fork can keep the open file description alive until exec.
		// Only its original owner may unlock it. Closing remains the OS backstop.
		if self.validate_owner().is_ok() {
			let _ = self.file.unlock();
		}
	}
}

/// An exclusive OS lock on a persistent local file.
///
/// Clones share one private handle. The last guard dropped in the acquiring
/// process releases the lock and leaves the file in place.
#[derive(Clone, Debug)]
#[must_use = "retain the guard throughout the coordinated operation"]
pub struct ProcessLock {
	lock: Arc<ExclusiveLock>,
	existing_permissions: ExistingLockPermissions,
}

impl ProcessLock {
	/// Attempts acquisition once through an open directory and a parsed relative path.
	///
	/// Parent directories must exist. A new lock file receives the requested
	/// permissions; an existing file retains its permissions. Record writes occur
	/// only after locking and validating the file. A failure closes the acquired
	/// handle and may leave an empty or partial record that a later holder can repair.
	/// Records are diagnostic and are not synchronized to persistent storage.
	pub fn try_acquire(
		dir: &Dir,
		path: &RelativePath,
		options: LockOptions,
	) -> Result<Self, LockError> {
		ensure_supported_platform()?;
		options.permissions.check_supported()?;
		if options.existing_permissions == ExistingLockPermissions::RequireOwnerOnly {
			#[cfg(not(unix))]
			return Err(LockError::Io(io::Error::new(
				io::ErrorKind::Unsupported,
				"owner-private lock checks are unavailable on this platform",
			)));
			#[cfg(unix)]
			match options.permissions {
				Permissions::Unix(mode) if mode.bits() & 0o7077 == 0 => {}
				Permissions::PlatformDefault | Permissions::Unix(_) => {
					return Err(LockError::Io(io::Error::new(
						io::ErrorKind::InvalidInput,
						"RequireOwnerOnly requires explicit owner-only Unix creation permissions",
					)));
				}
			}
		}
		let (parent, name) = dir.open_parent_dir(path)?;
		let file = open_lock_file(&parent, name, options)?;
		validate_lock_path(dir, path, &file, options.existing_permissions)?;
		let mut lock = ExclusiveLock::try_acquire(file, |file| {
			read_record(file)
				.ok()
				.and_then(|record| parse_process_id(&record))
		})?;
		validate_lock_path(dir, path, &lock.file, options.existing_permissions)?;
		let record = read_record(&mut lock.file)?;
		if !is_complete_or_partial_record(&record) {
			return Err(LockError::InvalidRecord);
		}
		let mut serialized = Vec::with_capacity(MAX_RECORD_SIZE);
		serialized.extend_from_slice(RECORD_PREFIX);
		writeln!(&mut serialized, "{}", lock.acquiring_process_id)
			.expect("writing a PID into a Vec does not fail");
		lock.file.set_len(0)?;
		lock.file.rewind()?;
		lock.file.write_all(&serialized)?;
		validate_lock_path(dir, path, &lock.file, options.existing_permissions)?;
		Ok(Self {
			lock: Arc::new(lock),
			existing_permissions: options.existing_permissions,
		})
	}

	/// Checks that this process owns the guard and the entry still names the locked file.
	/// The check does not prevent a subsequent rename. Coordinate writes
	/// through the same open directory and keep external writers out.
	pub fn validate_at(&self, dir: &Dir, path: &RelativePath) -> Result<(), LockError> {
		self.lock.validate_owner()?;
		validate_lock_path(dir, path, &self.lock.file, self.existing_permissions)
	}
}

/// An exclusive OS lock on an existing directory. Dropping the guard
/// in the acquiring process releases the lock.
///
/// Acquisition and validation follow links in the supplied trusted path.
/// Aliases resolving to the same directory refer to the same lock.
///
/// On Unix the lock applies to the directory descriptor. On Windows it
/// applies to a dedicated named data stream on the directory. Windows
/// requires a local filesystem that supports named streams and permission
/// to create and open the stream. The empty stream persists across uses.
/// Participants must keep the stream intact while any holder can use it.
#[derive(Debug)]
#[must_use = "retain the guard throughout the coordinated operation"]
pub struct DirLock {
	dir: Dir,
	identity: DirIdentity,
	lock: ExclusiveLock,
}

#[cfg(unix)]
fn open_dir_lock(path: &Path) -> io::Result<File> {
	use rustix::fs::{Mode, OFlags, open};
	// Linux rejects flock on the O_PATH descriptor that cap_std may use.
	Ok(File::from(open(
		path,
		OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
		Mode::empty(),
	)?))
}

#[cfg(windows)]
fn open_dir_lock(path: &Path) -> io::Result<File> {
	// A stream belongs to the directory across renames and path aliases.
	// Resolve trailing separators and dot components before appending its name.
	let mut stream = std::fs::canonicalize(path)?.into_os_string();
	stream.push(crate::contract::DIR_LOCK_STREAM_SUFFIX);
	std::fs::OpenOptions::new()
		.read(true)
		.write(true)
		.create(true)
		.truncate(false)
		.open(stream)
}

impl DirLock {
	/// Attempts a non-blocking exclusive lock without creating directory entries.
	pub fn try_acquire(path: &Path) -> Result<Self, LockError> {
		ensure_supported_platform()?;
		let dir = Dir::open(path)?;
		let identity = dir.identity()?;
		let lock_file = open_dir_lock(path).map_err(|error| {
			classify_open_error(
				error,
				DirIdentity::read(path).map(|current| current == identity),
			)
		})?;
		let lock_meta = Metadata::from_file(&lock_file)?;
		if identity.parts() != file_identity(&lock_meta) {
			return Err(LockError::PathChanged);
		}
		let guard = Self {
			dir,
			identity,
			lock: ExclusiveLock::try_acquire(lock_file, |_| None)?,
		};
		guard.validate_at(path)?;
		Ok(guard)
	}

	/// Returns the open locked directory after checking that this process owns
	/// the guard and that `path` still resolves to the locked directory.
	pub fn validate_at(&self, path: &Path) -> Result<&Dir, LockError> {
		self.lock.validate_owner()?;
		let observed = DirIdentity::read(path).map_err(recheck_path_error)?;
		if observed != self.identity {
			return Err(LockError::PathChanged);
		}
		Ok(&self.dir)
	}
}

fn ensure_supported_platform() -> Result<(), LockError> {
	if cfg!(any(
		windows,
		target_os = "linux",
		target_os = "freebsd",
		target_vendor = "apple"
	)) {
		Ok(())
	} else {
		Err(LockError::UnsupportedPlatform)
	}
}

// Only use after the path has been observed. An initially missing parent
// is an ordinary lookup error.
fn recheck_path_error(error: io::Error) -> LockError {
	if path_does_not_resolve(&error) {
		LockError::PathChanged
	} else {
		LockError::Io(error)
	}
}

// Opening a replacement can fail before we get a handle to compare. Preserve
// the open error unless we have evidence that the observed entry changed.
fn classify_open_error(error: io::Error, still_matches: io::Result<bool>) -> LockError {
	match still_matches {
		Ok(false) => LockError::PathChanged,
		Err(lookup_error) if path_does_not_resolve(&lookup_error) => LockError::PathChanged,
		_ => recheck_path_error(error),
	}
}

fn file_identity(metadata: &Metadata) -> (u64, u64) {
	(metadata.dev(), metadata.ino())
}

fn lock_file_options() -> OpenOptions {
	let mut options = OpenOptions::new();
	options
		.read(true)
		.write(true)
		.follow(FollowSymlinks::No)
		.nonblock(true);
	options
}

fn open_lock_file(parent: &CapDir, name: &OsStr, policy: LockOptions) -> Result<File, LockError> {
	let mut options = lock_file_options();
	options.create_new(true);
	#[cfg(unix)]
	if let Permissions::Unix(mode) = policy.permissions {
		use cap_std::fs::OpenOptionsExt;
		options.mode(mode.bits());
	}
	let file = match parent.open_with(name, &options) {
		Ok(file) => {
			let file = file.into_std();
			clear_nonblocking(&file)?;
			apply_permissions(&file, policy.permissions)?;
			file
		}
		Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
			let observed = parent.symlink_metadata(name).map_err(recheck_path_error)?;
			open_existing_lock_file(parent, name, &observed, policy.existing_permissions)?
		}
		// On Unix the open parent may have been unlinked. Windows pins the
		// parent and can reject a reserved device name as an initial NotFound.
		#[cfg(unix)]
		Err(error) => return Err(recheck_path_error(error)),
		#[cfg(not(unix))]
		Err(error) => return Err(LockError::Io(error)),
	};
	Ok(file)
}

fn open_existing_lock_file(
	parent: &CapDir,
	name: &OsStr,
	observed: &Metadata,
	existing_permissions: ExistingLockPermissions,
) -> Result<File, LockError> {
	validate_file_metadata(observed, existing_permissions)?;
	let file = parent
		.open_with(name, &lock_file_options())
		.map_err(|error| {
			if error.kind() == io::ErrorKind::IsADirectory {
				return LockError::PathChanged;
			}
			let still_matches = parent
				.symlink_metadata(name)
				.map(|current| file_identity(&current) == file_identity(observed));
			classify_open_error(error, still_matches)
		})?
		.into_std();
	let opened = Metadata::from_file(&file)?;
	if file_identity(&opened) != file_identity(observed) {
		return Err(LockError::PathChanged);
	}
	validate_file_metadata(&opened, existing_permissions)?;
	clear_nonblocking(&file)?;
	Ok(file)
}

fn validate_file_metadata(
	metadata: &Metadata,
	existing_permissions: ExistingLockPermissions,
) -> Result<(), LockError> {
	if !metadata.is_file() || metadata.nlink() > 1 {
		return Err(LockError::InvalidFile);
	}
	if metadata.nlink() == 0 {
		return Err(LockError::PathChanged);
	}
	if existing_permissions == ExistingLockPermissions::RequireOwnerOnly {
		#[cfg(unix)]
		{
			use cap_std::fs::MetadataExt as CapUnixMetadataExt;
			if metadata.uid() != rustix::process::geteuid().as_raw()
				|| metadata.mode() & 0o7077 != 0
			{
				return Err(LockError::Io(io::Error::new(
					io::ErrorKind::PermissionDenied,
					"lock file must belong to the effective user and have only owner permissions",
				)));
			}
		}
		#[cfg(not(unix))]
		{
			return Err(LockError::Io(io::Error::new(
				io::ErrorKind::Unsupported,
				"owner-private lock checks are unavailable on this platform",
			)));
		}
	}
	Ok(())
}

fn validate_lock_path(
	dir: &Dir,
	path: &RelativePath,
	file: &File,
	existing_permissions: ExistingLockPermissions,
) -> Result<(), LockError> {
	let opened = Metadata::from_file(file)?;
	// Resolve from the root again to detect replacement of a parent directory.
	let (parent, name) = dir.open_parent_dir(path).map_err(recheck_path_error)?;
	let current = parent.symlink_metadata(name).map_err(recheck_path_error)?;
	if file_identity(&opened) != file_identity(&current) {
		return Err(LockError::PathChanged);
	}
	validate_file_metadata(&opened, existing_permissions)?;
	validate_file_metadata(&current, existing_permissions)
}

fn read_record(file: &mut File) -> Result<Vec<u8>, LockError> {
	if file.metadata()?.len() > MAX_RECORD_SIZE as u64 {
		return Err(LockError::InvalidRecord);
	}
	file.rewind()?;
	let mut bytes = Vec::new();
	read_to_end(
		file,
		&mut bytes,
		ReadOptions {
			max_size: MAX_RECORD_SIZE,
		},
	)
	.map_err(|error| match error {
		ReadError::Io(error) => LockError::Io(error),
		ReadError::LimitExceeded { .. } => LockError::InvalidRecord,
		ReadError::AllocationFailed => LockError::Io(io::Error::from(io::ErrorKind::OutOfMemory)),
	})?;
	Ok(bytes)
}

fn is_complete_or_partial_record(record: &[u8]) -> bool {
	RECORD_PREFIX.starts_with(record)
		|| record.strip_prefix(RECORD_PREFIX).is_some_and(|tail| {
			let digits = tail.strip_suffix(b"\n").unwrap_or(tail);
			parse_pid_digits(digits).is_some()
		})
}

fn parse_process_id(record: &[u8]) -> Option<u32> {
	parse_pid_digits(record.strip_prefix(RECORD_PREFIX)?.strip_suffix(b"\n")?)
}

fn parse_pid_digits(digits: &[u8]) -> Option<u32> {
	let text = std::str::from_utf8(digits).ok()?;
	let pid: std::num::NonZeroU32 = crate::encoding::decimal::parse_canonical_decimal(text).ok()?;
	Some(pid.get())
}
