//! Consistent SQLite snapshots and offline recovery with atomic, create-only file publication.
//!
//! This module is available on Unix and Windows. [`super::Connection::backup_to_file`] uses
//! SQLite's online backup API to copy a pinned read snapshot, including committed
//! WAL data. [`recover_offline_to_file`] copies an offline database and any
//! sibling `-journal` or `-wal` files into a private temporary dir, replays
//! recovery there without modifying the source, and verifies `PRAGMA integrity_check`.
//! In both operations, the published output is a standalone database in
//! rollback-journal mode, and only a completed database is published.
//! Both operations require the destination filesystem and [`crate::fs::WriteMode::CreateNew`]
//! to support atomic rename without replacement. On Windows, the filesystem backend
//! returns [`std::io::ErrorKind::Unsupported`] for this publication mode.
//! Applications must not rename or unlink an open database or its journal files.
//! Both operations reject existing destination companions before staging and
//! again before publication. Only the destination name can be reserved atomically.
//! Exclude concurrent changes to its journal, WAL and shared memory paths.
//!
//! A backup or recovered copy contains database pages, including any recoverable
//! deleted content that SQLite retains in those pages. Neither operation encrypts
//! the database, copies external files, or establishes an application-level
//! backup retention policy.
//!
//! [`super::Connection::backup_to_file`] requires a readable SQLite snapshot. A read-only
//! source with a hot rollback journal fails in [`super::Connection::backup_to_file`]
//! because recovery requires writes. Online backup does not bypass recovery or
//! fall back to raw file copying. When a source database and its companion
//! journals form an offline snapshot with all handles closed and no attached database,
//! call [`recover_offline_to_file`] explicitly to recover a standalone copy
//! without modifying the source files.
//!
//! ```no_run
//! use primitives_rs::db::sqlite::{Connection, backup::BackupOptions};
//! use primitives_rs::fs::{Durability, Permissions, UnixMode};
//! use std::{ops::ControlFlow, time::Duration};
//! # fn example(db: &mut Connection) -> Result<(), Box<dyn std::error::Error>> {
//! let completed = db.backup_to_file("./snapshots/backup-001.db", BackupOptions {
//!     pages_per_step: 128.try_into()?, max_size: 512 * 1024 * 1024,
//!     timeout: Duration::from_secs(60),
//!     permissions: Permissions::Unix(UnixMode::OWNER_READ_WRITE),
//!     durability: Durability::FileAndDir,
//! }, |_| ControlFlow::Continue(()))?;
//! println!("Saved {} bytes", completed.size);
//! # Ok(())
//! # }
//! ```

mod offline_recovery;
mod snapshot;

use std::ffi::{OsStr, OsString};
use std::io;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::Duration;

use cap_fs_ext::MetadataExt;
use rusqlite::OpenFlags;

use super::TransactionError;
use crate::contract::{
	SQLITE_BACKUP_TEMP_DIR_PREFIX, SQLITE_JOURNAL_SUFFIX, SQLITE_SHM_SUFFIX, SQLITE_WAL_SUFFIX,
};
use crate::fs::{
	Dir, Durability, FileMoveSource, Permissions, RelativePath, WriteError, WriteMode, WriteOptions,
};

pub use offline_recovery::recover_offline_to_file;

/// Resource and publication settings for one database backup.
#[derive(Clone, Copy, Debug)]
pub struct BackupOptions {
	/// Maximum pages per SQLite backup step. The value must fit in `i32`.
	pub pages_per_step: NonZeroU32,
	/// Maximum snapshot size in bytes, checked before page copying starts.
	pub max_size: u64,
	/// Cooperative duration limit, checked between steps and before publication.
	/// A SQLite call, filesystem call, or application callback can exceed this time.
	pub timeout: Duration,
	/// Permissions for the published database. Private staging protects partial data.
	pub permissions: Permissions,
	/// Synchronization required before successful return.
	pub durability: Durability,
}

/// Progress within one pinned source snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BackupProgress {
	/// Number of source pages copied into the temporary database.
	pub copied_pages: u32,
	/// Total source pages in this snapshot.
	pub total_pages: u32,
}

/// A completed database backup or offline recovery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BackupOutcome {
	/// Number of pages in the published database.
	pub pages: u32,
	/// Size of the published database in bytes.
	pub size: u64,
}

/// Source and destination filesystem paths for [`recover_offline_to_file`].
#[derive(Clone, Copy, Debug)]
pub struct OfflineRecoveryPaths<'a> {
	/// Path to the offline source database file. Any sibling `-journal` or `-wal`
	/// companion in the same dir is staged alongside it.
	pub source: &'a Path,
	/// Path where the recovered standalone database file will be published.
	pub destination: &'a Path,
}

/// Resource and publication settings for [`recover_offline_to_file`].
#[derive(Clone, Copy, Debug)]
pub struct OfflineRecoveryOptions {
	/// Maximum combined byte size of the source database and companion journals,
	/// and maximum recovered database size. Each bound applies independently.
	/// SQLite's temporary journal and shared-memory overhead is outside these bounds.
	/// During recovery and verification, SQLite also limits each string, BLOB, row,
	/// and SQL statement to this size or to SQLite's compile-time maximum of
	/// 1,000,000,000 bytes, whichever is smaller. That limit bounds each value that
	/// an expression in the source schema computes, such as a `CHECK` constraint
	/// that `PRAGMA integrity_check` evaluates.
	pub max_size: u64,
	/// Cooperative duration limit, checked between copy chunks, during SQLite VM
	/// execution, and before publication. Filesystem calls and pager recovery can
	/// exceed this duration before control returns to a checkpoint.
	pub timeout: Duration,
	/// Permissions for the published database. Private staging protects partial data.
	pub permissions: Permissions,
	/// Synchronization required before successful return.
	pub durability: Durability,
}

/// Byte progress while staging source files for [`recover_offline_to_file`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OfflineRecoveryProgress {
	/// Number of source bytes copied into the private staging dir so far.
	pub copied_bytes: u64,
	/// Total bytes across the source database and any present `-journal` or `-wal` files.
	pub total_bytes: u64,
}

/// Offline recovery failed. Only `Publication(PublishedButNotDurable(_))` means
/// that a recovered database was published; every other variant published no
/// destination and left the source files unchanged.
#[derive(Debug, thiserror::Error)]
pub enum OfflineRecoveryError {
	/// A source or destination path was empty or named `:memory:`.
	#[error("SQLite offline recovery requires filesystem paths")]
	NonPersistentPath,
	/// Reading the source, staging the copy, or checking paths failed.
	#[error("SQLite offline recovery I/O failed: {0}")]
	Io(#[from] std::io::Error),
	/// The source database or a companion journal changed while being copied.
	#[error("SQLite offline recovery observed a concurrent source modification")]
	SourceModified,
	/// A rollback journal contains a possible external super-journal reference.
	/// Recovery across attached databases is unsupported.
	#[error("SQLite offline recovery rejects external super-journal references")]
	ExternalJournalReference,
	/// The source files or recovered database exceeded the configured byte bound.
	#[error("SQLite offline recovery exceeds its byte limit of {max_size}")]
	SizeLimitExceeded {
		/// Configured maximum byte size.
		max_size: u64,
	},
	/// The progress callback requested cancellation.
	#[error("SQLite offline recovery was cancelled")]
	Cancelled,
	/// The cooperative duration budget expired before publication.
	#[error("SQLite offline recovery timed out")]
	TimedOut,
	/// Opening, replaying, converting, or closing the staged database failed.
	#[error("SQLite offline recovery database operation failed: {0}")]
	Sqlite(#[from] rusqlite::Error),
	/// `PRAGMA integrity_check` reported corruption in the recovered database.
	#[error("SQLite offline recovery integrity check failed: {detail}")]
	IntegrityCheckFailed {
		/// Diagnostic row returned by `PRAGMA integrity_check`.
		detail: String,
	},
	/// A staged journal or WAL file remained after recovery and mode conversion.
	#[error("SQLite offline recovery left an unconsumed companion file")]
	UnconsumedCompanion,
	/// Publishing the recovered file failed. This error retains publication status.
	#[error("SQLite offline recovery publication failed: {0}")]
	Publication(#[from] WriteError),
}

/// A backup failed. Only `Publication(PublishedButNotDurable(_))` means that a
/// complete database was published; every other variant published no destination.
#[derive(Debug, thiserror::Error)]
pub enum BackupError {
	/// The configured page step exceeds SQLite's signed integer range.
	#[error("SQLite backup page step exceeds i32::MAX")]
	InvalidPageStep,
	/// Source snapshot acquisition, copying, or transaction completion failed.
	#[error("SQLite backup snapshot failed: {0}")]
	Snapshot(#[source] TransactionError<BackupCopyError>),
	/// Creating, closing, or inspecting the private output failed.
	#[error("SQLite backup staging failed: {0}")]
	Io(#[from] std::io::Error),
	/// Configuring or closing the destination database failed.
	#[error("SQLite backup destination failed: {0}")]
	Sqlite(#[from] rusqlite::Error),
	/// The time budget expired after copying and before publication.
	#[error("SQLite backup timed out before publication")]
	TimedOut,
	/// Publishing the complete file failed. This error retains publication status.
	#[error("SQLite backup publication failed: {0}")]
	Publication(#[from] WriteError),
}

/// A source snapshot could not be copied completely.
#[derive(Debug, thiserror::Error)]
pub enum BackupCopyError {
	/// SQLite rejected snapshot acquisition or a backup step.
	#[error("SQLite backup copy failed: {0}")]
	Sqlite(#[from] rusqlite::Error),
	/// The pinned snapshot exceeds the configured size bound.
	#[error("SQLite backup exceeds its byte limit of {max_size}")]
	SizeLimitExceeded {
		/// Configured maximum snapshot size in bytes.
		max_size: u64,
	},
	/// The progress callback requested cancellation.
	#[error("SQLite backup was cancelled")]
	Cancelled,
	/// The cooperative duration budget expired.
	#[error("SQLite backup timed out")]
	TimedOut,
	/// SQLite could not acquire a required lock. No automatic retry is performed.
	#[error("SQLite backup could not acquire a required lock")]
	Busy,
	/// SQLite returned an unrecognized backup state.
	#[error("SQLite backup returned an unsupported progress state")]
	UnexpectedState,
}

pub(super) struct PreparedDestination {
	pub(super) parent_path: PathBuf,
	pub(super) dir: Dir,
	pub(super) name: RelativePath,
}

pub(super) struct StagingDir {
	pub(super) temporary: tempfile::TempDir,
	pub(super) dir: Dir,
}

impl StagingDir {
	pub(super) fn create_in(parent_path: &Path) -> io::Result<Self> {
		let temporary = tempfile::Builder::new()
			.prefix(SQLITE_BACKUP_TEMP_DIR_PREFIX)
			.tempdir_in(parent_path)?;
		let dir = Dir::open(temporary.path())?;
		Ok(Self { temporary, dir })
	}

	pub(super) fn verify_unchanged(&self, label: &str) -> io::Result<()> {
		let staged_dir_meta = self.dir.inner.dir_metadata()?;
		let staged_path_meta = Dir::open(self.temporary.path())?.inner.dir_metadata()?;
		if staged_path_meta.dev() != staged_dir_meta.dev()
			|| staged_path_meta.ino() != staged_dir_meta.ino()
		{
			return Err(io::Error::other(format!(
				"{label} staging dir was replaced"
			)));
		}
		Ok(())
	}
}

pub(super) fn prepare_destination(
	destination_input: &Path,
	source_dir: &Dir,
	source_file_name: &OsStr,
	operation_label: &str,
) -> io::Result<PreparedDestination> {
	let destination = super::resolve_database_path(destination_input)?;
	let name = RelativePath::new(&destination.file_name).map_err(io::Error::other)?;
	let dir = Dir::open(&destination.parent)?;
	let source_dir_meta = source_dir.inner.dir_metadata()?;
	let destination_dir_meta = dir.inner.dir_metadata()?;
	if source_dir_meta.dev() == destination_dir_meta.dev()
		&& source_dir_meta.ino() == destination_dir_meta.ino()
		&& database_file_names(source_file_name)
			.iter()
			.any(|database_file_name| {
				file_names_match_ignoring_case(database_file_name, &destination.file_name)
			}) {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			format!(
				"{operation_label} destination conflicts with the source database or its companion paths"
			),
		));
	}
	match dir.inner.symlink_metadata(name.as_path()) {
		Ok(_) => {
			return Err(io::Error::new(
				io::ErrorKind::AlreadyExists,
				format!("{operation_label} destination already exists"),
			));
		}
		Err(error) if error.kind() == io::ErrorKind::NotFound => {}
		Err(error) => return Err(error),
	}
	let prepared = PreparedDestination {
		parent_path: destination.parent,
		dir,
		name,
	};
	prepared.check_companions()?;
	Ok(prepared)
}

impl PreparedDestination {
	fn check_companions(&self) -> io::Result<()> {
		if has_companion(&self.dir, self.name.as_path().as_os_str())? {
			return Err(io::Error::new(
				io::ErrorKind::AlreadyExists,
				"SQLite destination already has a companion file",
			));
		}
		Ok(())
	}
}

pub(super) fn create_private_staged_file(
	staged_dir: &Dir,
	name: &str,
) -> io::Result<cap_std::fs::File> {
	let mut open_options = cap_std::fs::OpenOptions::new();
	open_options.create_new(true).read(true).write(true);
	#[cfg(unix)]
	{
		use cap_std::fs::OpenOptionsExt;
		open_options.mode(0o600);
	}
	staged_dir.inner.open_with(name, &open_options)
}

pub(super) fn open_staged_sqlite_connection(path: &Path) -> rusqlite::Result<rusqlite::Connection> {
	rusqlite::Connection::open_with_flags(
		path,
		OpenFlags::SQLITE_OPEN_READ_WRITE
			| OpenFlags::SQLITE_OPEN_NO_MUTEX
			| OpenFlags::SQLITE_OPEN_NOFOLLOW,
	)
}

pub(super) fn has_companion(dir: &Dir, base_name: impl AsRef<OsStr>) -> io::Result<bool> {
	for companion in database_file_names(base_name.as_ref()).into_iter().skip(1) {
		match dir.inner.symlink_metadata(companion) {
			Err(error) if error.kind() == io::ErrorKind::NotFound => {}
			Ok(_) => return Ok(true),
			Err(error) => return Err(error),
		}
	}
	Ok(false)
}

pub(super) fn publish_staged_file(
	destination: &PreparedDestination,
	staged_dir: &Dir,
	staged_name: &RelativePath,
	permissions: Permissions,
	durability: Durability,
) -> Result<(), WriteError> {
	let permissions = resolve_publication_permissions(staged_dir, permissions)?;
	destination.check_companions()?;
	destination.dir.move_file_atomically(
		&destination.name,
		FileMoveSource {
			dir: staged_dir,
			path: staged_name,
		},
		WriteOptions {
			permissions,
			mode: WriteMode::CreateNew,
			durability,
		},
	)?;
	Ok(())
}

fn resolve_publication_permissions(
	staged_dir: &Dir,
	permissions: Permissions,
) -> io::Result<Permissions> {
	#[cfg(unix)]
	if matches!(permissions, Permissions::PlatformDefault) {
		let mode_bits = crate::fs::probe_platform_default_mode(&staged_dir.inner)?;
		let mode =
			crate::fs::UnixMode::new(mode_bits).expect("masked 9-bit Unix mode is always valid");
		return Ok(Permissions::Unix(mode));
	}
	let _ = staged_dir;
	Ok(permissions)
}

/// Returns the names of a database file and its `-journal`, `-wal`, and `-shm`
/// companions.
fn database_file_names(database_name: &OsStr) -> [OsString; 4] {
	[
		"",
		SQLITE_JOURNAL_SUFFIX,
		SQLITE_WAL_SUFFIX,
		SQLITE_SHM_SUFFIX,
	]
	.map(|suffix| {
		let mut name = database_name.to_os_string();
		name.push(suffix);
		name
	})
}

/// Reports whether two file names are equal when letter case is ignored. Each
/// character is mapped to uppercase and then to lowercase, so characters that
/// share an uppercase form compare equal. Names that are not valid Unicode are
/// compared with ASCII case folding.
fn file_names_match_ignoring_case(left: &OsStr, right: &OsStr) -> bool {
	match (left.to_str(), right.to_str()) {
		(Some(left), Some(right)) => fold_case(left).eq(fold_case(right)),
		_ => left.eq_ignore_ascii_case(right),
	}
}

fn fold_case(name: &str) -> impl Iterator<Item = char> + '_ {
	name.chars()
		.flat_map(char::to_uppercase)
		.flat_map(char::to_lowercase)
}
