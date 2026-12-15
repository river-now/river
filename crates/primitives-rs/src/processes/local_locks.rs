//! Cooperative local process locks with persistent files and diagnostic records.
//!
//! On Unix and Windows, acquisition attempts an exclusive OS file lock once and
//! returns [`LockError::Contended`] if another handle holds that lock. A
//! returned [`ProcessLock`] retains ownership until its last duplicate closes.
//! Process suspension does not release ownership. Process termination closes
//! its handles; inherited handles in other processes can retain ownership.
//!
//! Every participant must use the same dedicated lock file. This module never
//! deletes or atomically replaces that file: replacement would let participants
//! lock different files at the same path. Applications must keep the lock file and
//! its ancestor directories stable throughout every participant's lifetime. The
//! directory must not permit hostile modifications. Acquisition refuses symbolic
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

use cap_fs_ext::{FollowSymlinks, MetadataExt, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::fs::{Dir as CapDir, OpenOptions};

use crate::contract::PROCESS_LOCK_RECORD_PREFIX as RECORD_PREFIX;
use crate::fs::{
	Dir, DirIdentity, Permissions, RelativePath, apply_permissions, clear_nonblocking,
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

/// A failure to acquire a local process lock.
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
	/// The entry is not a regular file with exactly one hard link.
	InvalidFile,
	/// The file contains unrelated, malformed, or oversized data.
	InvalidRecord,
	/// The opened file no longer matches its directory entry.
	PathChanged,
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
				f.write_str("process lock file identity changed during acquisition")
			}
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

/// An acquired exclusive OS lock on a persistent local file.
///
/// Dropping a guard closes its handle without explicitly unlocking or removing
/// the file. All duplicated or inherited handles must close before ownership ends.
/// The file handle is private so that callers cannot unlock through a duplicate.
#[derive(Debug)]
#[must_use = "retain the guard throughout the coordinated operation"]
pub struct ProcessLock {
	file: File,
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
		let mut file = open_lock_file(&parent, name, options)?;
		validate_lock_path(dir, path, &file, options.existing_permissions)?;
		match file.try_lock() {
			Ok(()) => {}
			Err(TryLockError::WouldBlock) => {
				return Err(LockError::Contended {
					recorded_process_id: read_record(&mut file)
						.ok()
						.and_then(|record| parse_process_id(&record)),
				});
			}
			Err(TryLockError::Error(error)) => return Err(error.into()),
		}
		validate_lock_path(dir, path, &file, options.existing_permissions)?;
		let record = read_record(&mut file)?;
		if !is_complete_or_partial_record(&record) {
			return Err(LockError::InvalidRecord);
		}
		let mut serialized = Vec::with_capacity(MAX_RECORD_SIZE);
		serialized.extend_from_slice(RECORD_PREFIX);
		writeln!(&mut serialized, "{}", std::process::id())
			.expect("writing a PID into a Vec does not fail");
		file.set_len(0)?;
		file.rewind()?;
		file.write_all(&serialized)?;
		validate_lock_path(dir, path, &file, options.existing_permissions)?;
		Ok(Self {
			file,
			existing_permissions: options.existing_permissions,
		})
	}

	/// Checks that the supplied directory entry still names this locked file.
	/// The check does not prevent a subsequent rename. Coordinate writes
	/// through the same open directory and keep external writers out.
	pub fn validate_at(&self, dir: &Dir, path: &RelativePath) -> Result<(), LockError> {
		validate_lock_path(dir, path, &self.file, self.existing_permissions)
	}

	/// Duplicates this guard's handle to retain the same acquired lock.
	/// Dropping either guard leaves the lock held until every duplicate closes.
	pub fn try_clone(&self) -> io::Result<Self> {
		Ok(Self {
			file: self.file.try_clone()?,
			existing_permissions: self.existing_permissions,
		})
	}
}

/// An exclusive OS lock on an existing directory. The last open handle
/// retains ownership until it closes.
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
	_lock_file: File,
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
		let lock_file = open_dir_lock(path)?;
		let lock_meta = cap_std::fs::Metadata::from_file(&lock_file)?;
		if identity.parts() != (lock_meta.dev(), lock_meta.ino()) {
			return Err(LockError::PathChanged);
		}
		match lock_file.try_lock() {
			Ok(()) => {}
			Err(TryLockError::WouldBlock) => {
				return Err(LockError::Contended {
					recorded_process_id: None,
				});
			}
			Err(TryLockError::Error(error)) => return Err(error.into()),
		}
		let guard = Self {
			dir,
			identity,
			_lock_file: lock_file,
		};
		guard.validate_at(path)?;
		Ok(guard)
	}

	/// Returns the open locked dir handle so callers can perform coordinated
	/// operations relative to the locked dir identity.
	pub fn dir(&self) -> &Dir {
		&self.dir
	}

	/// Checks that `path` still resolves to this locked dir's identity.
	pub fn validate_at(&self, path: &Path) -> Result<(), LockError> {
		let observed = match DirIdentity::read(path) {
			Ok(observed) => observed,
			Err(error) if error.kind() == io::ErrorKind::NotFound => {
				return Err(LockError::PathChanged);
			}
			Err(error) => return Err(error.into()),
		};
		if observed != self.identity {
			return Err(LockError::PathChanged);
		}
		Ok(())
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

fn open_lock_file(parent: &CapDir, name: &OsStr, policy: LockOptions) -> Result<File, LockError> {
	let mut options = OpenOptions::new();
	options
		.read(true)
		.write(true)
		.create_new(true)
		.follow(FollowSymlinks::No)
		.nonblock(true);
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
			let metadata = match parent.symlink_metadata(name) {
				Ok(metadata) => metadata,
				Err(error) if error.kind() == io::ErrorKind::NotFound => {
					return Err(LockError::PathChanged);
				}
				Err(error) => return Err(error.into()),
			};
			validate_file_metadata(&metadata, policy.existing_permissions)?;
			options.create_new(false);
			let file = match parent.open_with(name, &options) {
				Ok(file) => file.into_std(),
				Err(error) if error.kind() == io::ErrorKind::NotFound => {
					return Err(LockError::PathChanged);
				}
				Err(error) => return Err(error.into()),
			};
			let opened = cap_std::fs::Metadata::from_file(&file)?;
			validate_file_metadata(&opened, policy.existing_permissions)?;
			clear_nonblocking(&file)?;
			file
		}
		Err(error) => return Err(error.into()),
	};
	Ok(file)
}

fn validate_file_metadata(
	metadata: &cap_std::fs::Metadata,
	existing_permissions: ExistingLockPermissions,
) -> Result<(), LockError> {
	if !metadata.is_file() || metadata.nlink() != 1 {
		return Err(LockError::InvalidFile);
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
	let opened = cap_std::fs::Metadata::from_file(file)?;
	validate_file_metadata(&opened, existing_permissions)?;
	// Resolve from the root again to detect replacement of a parent directory.
	let (parent, name) = dir.open_parent_dir(path)?;
	let current = match parent.symlink_metadata(name) {
		Err(error) if error.kind() == io::ErrorKind::NotFound => {
			return Err(LockError::PathChanged);
		}
		result => result?,
	};
	validate_file_metadata(&current, existing_permissions)?;
	if opened.dev() == current.dev() && opened.ino() == current.ino() {
		Ok(())
	} else {
		Err(LockError::PathChanged)
	}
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
