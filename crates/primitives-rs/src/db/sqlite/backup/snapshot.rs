//! Online SQLite snapshot backup via the SQLite backup API.

use std::io;
use std::ops::ControlFlow;
use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::OptionalExtension;
use rusqlite::backup::{Backup, StepResult};

use super::super::{
	BeginError, Connection, ConnectionOwnership, FailureCompletion, FailureOutcome,
	TransactionError,
};
use super::{
	BackupCopyError, BackupError, BackupOptions, BackupOutcome, BackupProgress, StagingDir,
	create_private_staged_file, has_companion, open_staged_sqlite_connection, prepare_destination,
	publish_staged_file,
};
use crate::contract::{
	SQLITE_IN_MEMORY_PATH, SQLITE_JOURNAL_MODE_DELETE, SQLITE_PRAGMA_JOURNAL_MODE,
	SQLITE_PRAGMA_PAGE_COUNT, SQLITE_PRAGMA_PAGE_SIZE, SQLITE_PRAGMA_SYNCHRONOUS,
	SQLITE_STAGED_BACKUP_FILE_NAME, SQLITE_SYNCHRONOUS_EXTRA,
};
use crate::fs::{Dir, RelativePath, WriteError, WriteMode, WriteOptions};

impl Connection {
	/// Copies one read snapshot to a new database file without replacing an existing
	/// destination. Parent directories must exist and exclude hostile path changes.
	/// The destination must not name this database or its `-journal`, `-wal`, or
	/// `-shm` companion in the database's dir; names are compared without regard
	/// to letter case.
	///
	/// The snapshot starts with the first source read. WAL writers can commit while
	/// copying proceeds; those later commits do not enter this backup. Rollback-journal
	/// writers may wait for the read transaction. A held WAL snapshot can delay WAL
	/// reclamation until copying finishes.
	///
	/// The callback runs before copying and after every step, including the final
	/// step. `Break(())` cancels without publishing. The timeout is cooperative;
	/// the connection's busy timeout still applies during snapshot acquisition.
	/// The operation performs no application callback replay or unbounded lock retry.
	///
	/// A private temporary dir protects partial output. After copying and closing
	/// the database, publication atomically refuses any existing destination. The
	/// complete file requires no WAL or journal companion. A failure or panic before
	/// publication removes temporary output through RAII; process termination can
	/// leave a private temporary dir, but cannot publish a partial destination.
	pub fn backup_to_file(
		&mut self,
		destination: impl AsRef<Path>,
		options: BackupOptions,
		mut progress_fn: impl FnMut(BackupProgress) -> ControlFlow<()>,
	) -> Result<BackupOutcome, BackupError> {
		let pages_per_step = i32::try_from(options.pages_per_step.get())
			.map_err(|_| BackupError::InvalidPageStep)?;
		let write_options = WriteOptions {
			permissions: options.permissions,
			mode: WriteMode::CreateNew,
			durability: options.durability,
		};
		write_options.check_supported().map_err(WriteError::from)?;
		let source_path = match &self.ownership {
			ConnectionOwnership::Open(open) => open.path.clone(),
			ConnectionOwnership::Discarded => {
				return Err(BackupError::Snapshot(TransactionError::Begin {
					source: BeginError::ConnectionDiscarded,
					completion: FailureCompletion {
						outcome: FailureOutcome::NotStarted,
						cleanup_error: None,
					},
				}));
			}
		};
		let destination_input = destination.as_ref();
		if destination_input.as_os_str().is_empty()
			|| destination_input == Path::new(SQLITE_IN_MEMORY_PATH)
		{
			return Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				"SQLite backup destination must name a persistent file",
			)
			.into());
		}
		let started = Instant::now();
		let source_dir = Dir::open(&source_path.parent)?;
		let destination = prepare_destination(
			destination_input,
			&source_dir,
			&source_path.file_name,
			"SQLite backup",
		)?;
		let staging = StagingDir::create_in(&destination.parent_path)?;
		drop(create_private_staged_file(
			&staging.dir,
			SQLITE_STAGED_BACKUP_FILE_NAME,
		)?);
		staging.verify_unchanged("SQLite backup")?;

		let staged_db_path = staging
			.temporary
			.path()
			.join(SQLITE_STAGED_BACKUP_FILE_NAME);
		let mut output = open_staged_sqlite_connection(&staged_db_path)?;
		output.busy_timeout(Duration::ZERO)?;
		#[cfg(target_vendor = "apple")]
		output.pragma_update(None, crate::contract::SQLITE_PRAGMA_FULLFSYNC, true)?;
		output.pragma_update(None, SQLITE_PRAGMA_SYNCHRONOUS, SQLITE_SYNCHRONOUS_EXTRA)?;
		output.pragma_update(None, SQLITE_PRAGMA_JOURNAL_MODE, SQLITE_JOURNAL_MODE_DELETE)?;

		self.read(|tx| {
			// BEGIN DEFERRED alone does not pin a snapshot. This schema read starts
			// the read transaction before the page count and first backup step.
			tx.owner
				.raw()
				.query_row("SELECT 1 FROM main.sqlite_schema LIMIT 1", [], |row| {
					row.get::<_, i64>(0)
				})
				.optional()?;
			let (page_count, page_size): (u32, u32) = tx.owner.with_library_control(|db| {
				Ok((
					db.pragma_query_value(None, SQLITE_PRAGMA_PAGE_COUNT, |row| row.get(0))?,
					db.pragma_query_value(None, SQLITE_PRAGMA_PAGE_SIZE, |row| row.get(0))?,
				))
			})?;
			// SQLite materializes one schema page when it backs up an empty database.
			let page_count = page_count.max(1);
			let size = u64::from(page_count) * u64::from(page_size);
			if size > options.max_size {
				return Err(BackupCopyError::SizeLimitExceeded {
					max_size: options.max_size,
				});
			}
			if started.elapsed() >= options.timeout {
				return Err(BackupCopyError::TimedOut);
			}
			let mut progress = BackupProgress {
				copied_pages: 0,
				total_pages: page_count,
			};
			if progress_fn(progress).is_break() {
				return Err(BackupCopyError::Cancelled);
			}
			let backup = Backup::new(tx.owner.raw(), &mut output)?;
			loop {
				if started.elapsed() >= options.timeout {
					return Err(BackupCopyError::TimedOut);
				}
				let state = backup.step(pages_per_step)?;
				let done = match state {
					StepResult::Done => true,
					StepResult::More => false,
					StepResult::Busy | StepResult::Locked => return Err(BackupCopyError::Busy),
					_ => return Err(BackupCopyError::UnexpectedState),
				};
				let current = backup.progress();
				progress.copied_pages = if done {
					page_count
				} else {
					current.pagecount.saturating_sub(current.remaining).max(0) as u32
				};
				if progress_fn(progress).is_break() {
					return Err(BackupCopyError::Cancelled);
				}
				if done {
					break;
				}
			}
			Ok(())
		})
		.map_err(BackupError::Snapshot)?;

		// The copied header can describe WAL mode. Complete the journal-mode
		// transition before closing so that the published file is self-contained.
		let mode: String = output.pragma_update_and_check(
			None,
			SQLITE_PRAGMA_JOURNAL_MODE,
			SQLITE_JOURNAL_MODE_DELETE,
			|row| row.get(0),
		)?;
		if mode != SQLITE_JOURNAL_MODE_DELETE {
			return Err(BackupError::Sqlite(rusqlite::Error::InvalidQuery));
		}
		let pages: u32 =
			output.pragma_query_value(None, SQLITE_PRAGMA_PAGE_COUNT, |row| row.get(0))?;
		output
			.close()
			.map_err(|(_, error)| BackupError::Sqlite(error))?;

		if has_companion(&staging.dir, SQLITE_STAGED_BACKUP_FILE_NAME)? {
			return Err(io::Error::other("SQLite backup left an unconsumed companion file").into());
		}
		let staged_name =
			RelativePath::new(SQLITE_STAGED_BACKUP_FILE_NAME).map_err(io::Error::other)?;
		let size = staging
			.dir
			.inner
			.symlink_metadata(staged_name.as_path())?
			.len();
		if size > options.max_size {
			return Err(io::Error::new(
				io::ErrorKind::InvalidData,
				"SQLite backup output exceeded max_size",
			)
			.into());
		}
		if started.elapsed() >= options.timeout {
			return Err(BackupError::TimedOut);
		}
		publish_staged_file(
			&destination,
			&staging.dir,
			&staged_name,
			options.permissions,
			options.durability,
		)?;
		Ok(BackupOutcome { pages, size })
	}
}
