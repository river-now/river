//! Offline SQLite database staging, journal/WAL validation, recovery, and publication.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::ControlFlow;
use std::path::Path;
use std::time::{Duration, Instant};

use cap_fs_ext::MetadataExt;
use rusqlite::OptionalExtension;
use rusqlite::config::DbConfig;
use rusqlite::limits::Limit;

use super::{
	BackupOutcome, OfflineRecoveryError, OfflineRecoveryOptions, OfflineRecoveryPaths,
	OfflineRecoveryProgress, StagingDir, create_private_staged_file, has_companion,
	open_staged_sqlite_connection, prepare_destination, publish_staged_file,
};
use crate::contract::{
	SQLITE_CHECK_OK, SQLITE_FORMAT_HEADER, SQLITE_HOT_JOURNAL_MAGIC, SQLITE_IN_MEMORY_PATH,
	SQLITE_JOURNAL_MODE_DELETE, SQLITE_JOURNAL_SUFFIX, SQLITE_PRAGMA_INTEGRITY_CHECK,
	SQLITE_PRAGMA_JOURNAL_MODE, SQLITE_PRAGMA_PAGE_COUNT, SQLITE_PRAGMA_PAGE_SIZE,
	SQLITE_PRAGMA_SYNCHRONOUS, SQLITE_PRAGMA_USER_VERSION, SQLITE_SHM_SUFFIX,
	SQLITE_STAGED_RECOVERED_FILE_NAME, SQLITE_SYNCHRONOUS_EXTRA, SQLITE_WAL_MAGIC_BE,
	SQLITE_WAL_MAGIC_LE, SQLITE_WAL_SUFFIX,
};
use crate::fs::{Dir, RelativePath, WriteError, WriteMode, WriteOptions};

/// Copies an offline SQLite database and any sibling `-journal` or `-wal` files
/// into a private staging dir, replays recovery there, verifies `PRAGMA integrity_check`,
/// and atomically publishes a standalone rollback-journal database at `paths.destination`.
///
/// The source database and its companion journals must form a stable offline
/// snapshot with all SQLite handles closed and no multi-database transaction
/// across attached files. On Unix, closing another file descriptor for a database
/// can release SQLite's process-wide locks. This function verifies that the
/// source files' identities, byte lengths,
/// and modification timestamps remain unchanged across the staging copy, and it
/// leaves the source database and its companion files unmodified.
/// Rollback journals with a possible super-journal footer are rejected before
/// SQLite opens the staged database, including footers with invalid checksums.
/// Journal and WAL size declarations are checked before replay. SQLite validates
/// their remaining structure and checksums during recovery.
///
/// The source and destination parent dirs must exist and exclude hostile path
/// changes: the staging dir is created in the destination parent dir, and SQLite
/// opens the staged database by path. The function confirms that the staging
/// path still names its staging dir immediately before SQLite opens it.
///
/// Symbolic links in the final path component of the source database, its
/// `-journal`, `-wal`, or `-shm` companions, or the destination are rejected.
/// The destination must not name the source database or one of those companions
/// in the source dir; names are compared without regard to letter case.
/// Any existing destination entry is rejected before staging and at publication.
/// The progress callback runs before copying starts and after each bounded copy
/// chunk; returning `ControlFlow::Break(())` cancels before publication.
///
/// ```no_run
/// use primitives_rs::db::sqlite::backup::{
///     OfflineRecoveryOptions, OfflineRecoveryPaths, recover_offline_to_file,
/// };
/// use primitives_rs::fs::{Durability, Permissions, UnixMode};
/// use std::{ops::ControlFlow, path::Path, time::Duration};
/// # fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let completed = recover_offline_to_file(
///     OfflineRecoveryPaths {
///         source: Path::new("./crashed/app.db"),
///         destination: Path::new("./recovered/app.db"),
///     },
///     OfflineRecoveryOptions {
///         max_size: 512 * 1024 * 1024,
///         timeout: Duration::from_secs(60),
///         permissions: Permissions::Unix(UnixMode::OWNER_READ_WRITE),
///         durability: Durability::FileAndDir,
///     },
///     |_| ControlFlow::Continue(()),
/// )?;
/// println!("Recovered {} pages ({} bytes)", completed.pages, completed.size);
/// # Ok(())
/// # }
/// ```
pub fn recover_offline_to_file(
	paths: OfflineRecoveryPaths<'_>,
	options: OfflineRecoveryOptions,
	mut progress_fn: impl FnMut(OfflineRecoveryProgress) -> ControlFlow<()>,
) -> Result<BackupOutcome, OfflineRecoveryError> {
	if paths.source.as_os_str().is_empty()
		|| paths.source == Path::new(SQLITE_IN_MEMORY_PATH)
		|| paths.destination.as_os_str().is_empty()
		|| paths.destination == Path::new(SQLITE_IN_MEMORY_PATH)
	{
		return Err(OfflineRecoveryError::NonPersistentPath);
	}
	WriteOptions {
		permissions: options.permissions,
		mode: WriteMode::CreateNew,
		durability: options.durability,
	}
	.check_supported()
	.map_err(WriteError::from)?;
	let started = Instant::now();
	let source_path = super::super::resolve_database_path(paths.source)?;
	let source_parent = &source_path.parent;
	let source_file_name = source_path.file_name.as_os_str();

	let source_name = RelativePath::new(source_file_name).map_err(io::Error::other)?;
	let journal_name = companion_relative_path(source_file_name, SQLITE_JOURNAL_SUFFIX)?;
	let wal_name = companion_relative_path(source_file_name, SQLITE_WAL_SUFFIX)?;
	let shm_name = companion_relative_path(source_file_name, SQLITE_SHM_SUFFIX)?;

	let source_dir = Dir::open(source_parent)?;
	let destination = prepare_destination(
		paths.destination,
		&source_dir,
		source_file_name,
		"SQLite recovery",
	)?;

	match source_dir.inner.symlink_metadata(shm_name.as_path()) {
		Ok(metadata) if metadata.is_file() => {}
		Ok(_) => return Err(crate::fs::invalid_entry().into()),
		Err(error) if error.kind() == io::ErrorKind::NotFound => {}
		Err(error) => return Err(error.into()),
	}

	let staged_journal_name = format!("{SQLITE_STAGED_RECOVERED_FILE_NAME}{SQLITE_JOURNAL_SUFFIX}");
	let staged_wal_name = format!("{SQLITE_STAGED_RECOVERED_FILE_NAME}{SQLITE_WAL_SUFFIX}");
	let mut main_source =
		open_required_source_file(&source_dir, &source_name, SQLITE_STAGED_RECOVERED_FILE_NAME)?;
	let mut journal_source =
		open_optional_source_file(&source_dir, &journal_name, &staged_journal_name)?;
	let mut wal_source = open_optional_source_file(&source_dir, &wal_name, &staged_wal_name)?;

	let journal_len = journal_source.as_ref().map_or(0, |entry| entry.stamp.len);
	let wal_len = wal_source.as_ref().map_or(0, |entry| entry.stamp.len);
	let total_bytes = main_source
		.stamp
		.len
		.checked_add(journal_len)
		.and_then(|sum| sum.checked_add(wal_len))
		.ok_or(OfflineRecoveryError::SizeLimitExceeded {
			max_size: options.max_size,
		})?;
	if options.max_size < 512 || total_bytes > options.max_size {
		return Err(OfflineRecoveryError::SizeLimitExceeded {
			max_size: options.max_size,
		});
	}

	if started.elapsed() >= options.timeout {
		return Err(OfflineRecoveryError::TimedOut);
	}
	if progress_fn(OfflineRecoveryProgress {
		copied_bytes: 0,
		total_bytes,
	})
	.is_break()
	{
		return Err(OfflineRecoveryError::Cancelled);
	}
	if started.elapsed() >= options.timeout {
		return Err(OfflineRecoveryError::TimedOut);
	}

	let staging = StagingDir::create_in(&destination.parent_path)?;
	let mut copied_bytes = 0u64;
	for entry in [
		Some(&mut main_source),
		journal_source.as_mut(),
		wal_source.as_mut(),
	]
	.into_iter()
	.flatten()
	{
		stage_source_file(
			&staging.dir,
			entry,
			&started,
			options.timeout,
			total_bytes,
			&mut copied_bytes,
			&mut progress_fn,
		)?;
	}
	if copied_bytes != total_bytes {
		return Err(OfflineRecoveryError::SourceModified);
	}

	verify_source_file_unchanged(&source_dir, &source_name, Some(&main_source))?;
	verify_source_file_unchanged(&source_dir, &journal_name, journal_source.as_ref())?;
	verify_source_file_unchanged(&source_dir, &wal_name, wal_source.as_ref())?;
	drop(main_source);
	drop(journal_source);
	drop(wal_source);

	if started.elapsed() >= options.timeout {
		return Err(OfflineRecoveryError::TimedOut);
	}

	check_recovery_input(
		&staging.dir,
		&staged_journal_name,
		&staged_wal_name,
		options.max_size,
		started,
		options.timeout,
	)?;
	// SQLite opens the staged database by path, so the path must still name the
	// staging dir that this function filled and checked.
	staging.verify_unchanged("SQLite recovery")?;

	let staged_db_path = staging
		.temporary
		.path()
		.join(SQLITE_STAGED_RECOVERED_FILE_NAME);
	let mut output = open_staged_sqlite_connection(&staged_db_path)?;
	output.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
	output.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
	// SQLite caps a larger value at its compile-time maximum.
	let length_limit = i32::try_from(options.max_size).unwrap_or(i32::MAX);
	output.set_limit(Limit::SQLITE_LIMIT_LENGTH, length_limit)?;
	output.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, length_limit)?;
	let timeout = options.timeout;
	output.progress_handler(1000, Some(move || started.elapsed() >= timeout))?;
	let recovered = (|| -> Result<u32, OfflineRecoveryError> {
		output.busy_timeout(Duration::ZERO)?;
		output.pragma_update(None, SQLITE_PRAGMA_SYNCHRONOUS, SQLITE_SYNCHRONOUS_EXTRA)?;
		#[cfg(target_vendor = "apple")]
		output.pragma_update(None, crate::contract::SQLITE_PRAGMA_FULLFSYNC, true)?;

		// Reading sqlite_schema acquires a shared lock on the staged pager, which
		// replays a hot rollback journal or recovers the WAL before mode conversion.
		output
			.query_row("SELECT 1 FROM main.sqlite_schema LIMIT 1", [], |row| {
				row.get::<_, i64>(0)
			})
			.optional()?;
		check_recovered_size(&output, options.max_size)?;
		let mode: String = output.pragma_update_and_check(
			None,
			SQLITE_PRAGMA_JOURNAL_MODE,
			SQLITE_JOURNAL_MODE_DELETE,
			|row| row.get(0),
		)?;
		if mode != SQLITE_JOURNAL_MODE_DELETE {
			return Err(OfflineRecoveryError::Sqlite(rusqlite::Error::InvalidQuery));
		}
		let initial_pages: u32 =
			output.pragma_query_value(None, SQLITE_PRAGMA_PAGE_COUNT, |row| row.get(0))?;
		if initial_pages == 0 {
			let page_size =
				output.pragma_query_value(None, SQLITE_PRAGMA_PAGE_SIZE, |row| row.get(0))?;
			check_page_bound(1, page_size, options.max_size)?;
			let user_version: i32 =
				output.pragma_query_value(None, SQLITE_PRAGMA_USER_VERSION, |row| row.get(0))?;
			output.pragma_update(None, SQLITE_PRAGMA_USER_VERSION, user_version)?;
		}
		let integrity: String =
			output.pragma_query_value(None, SQLITE_PRAGMA_INTEGRITY_CHECK, |row| row.get(0))?;
		if integrity != SQLITE_CHECK_OK {
			return Err(OfflineRecoveryError::IntegrityCheckFailed { detail: integrity });
		}
		let pages: u32 =
			output.pragma_query_value(None, SQLITE_PRAGMA_PAGE_COUNT, |row| row.get(0))?;
		check_recovered_size(&output, options.max_size)?;
		Ok(pages)
	})();
	output.progress_handler(0, None::<fn() -> bool>)?;
	let recovered = recovered.map_err(|error| match error {
		// The progress handler interrupts SQLite only after the deadline.
		OfflineRecoveryError::Sqlite(rusqlite::Error::SqliteFailure(failure, _))
			if failure.code == rusqlite::ErrorCode::OperationInterrupted =>
		{
			OfflineRecoveryError::TimedOut
		}
		error => error,
	})?;
	output
		.close()
		.map_err(|(_, error)| OfflineRecoveryError::Sqlite(error))?;

	if has_companion(&staging.dir, SQLITE_STAGED_RECOVERED_FILE_NAME)? {
		return Err(OfflineRecoveryError::UnconsumedCompanion);
	}

	let staged_name =
		RelativePath::new(SQLITE_STAGED_RECOVERED_FILE_NAME).map_err(io::Error::other)?;
	let size = staging
		.dir
		.inner
		.symlink_metadata(staged_name.as_path())?
		.len();
	if size > options.max_size {
		return Err(OfflineRecoveryError::SizeLimitExceeded {
			max_size: options.max_size,
		});
	}
	if started.elapsed() >= options.timeout {
		return Err(OfflineRecoveryError::TimedOut);
	}

	publish_staged_file(
		&destination,
		&staging.dir,
		&staged_name,
		options.permissions,
		options.durability,
	)?;
	Ok(BackupOutcome {
		pages: recovered,
		size,
	})
}

fn check_recovery_input(
	dir: &Dir,
	staged_journal_name: &str,
	staged_wal_name: &str,
	max_size: u64,
	started: Instant,
	timeout: Duration,
) -> Result<(), OfflineRecoveryError> {
	let mut db = dir.open_file(
		&RelativePath::new(SQLITE_STAGED_RECOVERED_FILE_NAME).map_err(io::Error::other)?,
	)?;
	// A crash before the first commit can leave an empty or unfinished header.
	// SQLite may repair that header from a hot journal. Bound legacy journals
	// without a page-size field by the maximum supported page size in that case.
	let mut header = [0u8; 100];
	let header_len = db.metadata()?.len().min(header.len() as u64) as usize;
	db.read_exact(&mut header[..header_len])?;
	let header_page_size = if header_len == header.len() && &header[..16] == SQLITE_FORMAT_HEADER {
		let encoded_page_size = u16::from_be_bytes([header[16], header[17]]);
		let candidate = if encoded_page_size == 1 {
			65536
		} else {
			u32::from(encoded_page_size)
		};
		check_page_size(candidate).ok().map(|()| candidate)
	} else {
		None
	};
	if let Some(page_size) = header_page_size {
		check_page_bound(read_u32(&header[28..32]), page_size, max_size)?;
	}
	let page_size = header_page_size.unwrap_or(65536);

	if let Some(mut journal) = open_staged_companion(dir, staged_journal_name)? {
		let size = journal.metadata()?.len();
		if size >= 16 {
			let mut footer = [0u8; 16];
			journal.seek(SeekFrom::End(-16))?;
			journal.read_exact(&mut footer)?;
			let name_len = u64::from(read_u32(&footer[..4]));
			// SQLite can follow this footer before validating the journal header.
			// Reject possible references without interpreting paths or checksums.
			if footer[8..] == SQLITE_HOT_JOURNAL_MAGIC && name_len > 0 && name_len <= size - 16 {
				return Err(OfflineRecoveryError::ExternalJournalReference);
			}
		}
		if size >= 28 {
			let mut header = [0u8; 28];
			journal.rewind()?;
			journal.read_exact(&mut header)?;
			if header[..8] == SQLITE_HOT_JOURNAL_MAGIC {
				let journal_page_size = read_u32(&header[24..28]);
				let page_size = if journal_page_size == 0 {
					page_size
				} else {
					journal_page_size
				};
				check_page_size(page_size)?;
				// Hot rollback truncates to the first header's original page count
				// and ignores record page numbers beyond that count.
				check_page_bound(read_u32(&header[16..20]), page_size, max_size)?;
			}
		}
	}
	if let Some(mut wal) = open_staged_companion(dir, staged_wal_name)? {
		// SQLite writes a valid database header before it writes a WAL, and it
		// cannot change the page size of a database in WAL mode. SQLite therefore
		// never pairs a WAL with an invalid database header or a different page size.
		let Some(database_page_size) = header_page_size else {
			return Err(io::Error::new(
				io::ErrorKind::InvalidData,
				"SQLite WAL requires a database with a valid header",
			)
			.into());
		};
		let size = wal.metadata()?.len();
		if size >= 32 {
			let mut header = [0u8; 32];
			wal.read_exact(&mut header)?;
			if matches!(
				read_u32(&header[..4]),
				SQLITE_WAL_MAGIC_LE | SQLITE_WAL_MAGIC_BE
			) {
				let page_size = read_u32(&header[8..12]);
				check_page_size(page_size)?;
				if page_size != database_page_size {
					return Err(io::Error::new(
						io::ErrorKind::InvalidData,
						"SQLite WAL page size differs from the database page size",
					)
					.into());
				}
				let stride = 24 + u64::from(page_size);
				let mut offset = 32;
				while size - offset >= stride {
					if started.elapsed() >= timeout {
						return Err(OfflineRecoveryError::TimedOut);
					}
					let mut frame = [0u8; 24];
					wal.seek(SeekFrom::Start(offset))?;
					wal.read_exact(&mut frame)?;
					// Bound every complete frame, including stale or uncommitted
					// frames, before SQLite can rebuild an index or checkpoint.
					check_page_bound(read_u32(&frame[..4]), page_size, max_size)?;
					check_page_bound(read_u32(&frame[4..8]), page_size, max_size)?;
					offset += stride;
				}
			}
		}
	}
	Ok(())
}

fn open_staged_companion(dir: &Dir, name: &str) -> io::Result<Option<std::fs::File>> {
	match dir.open_file(&RelativePath::new(name).map_err(io::Error::other)?) {
		Ok(file) => Ok(Some(file)),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
		Err(error) => Err(error),
	}
}

fn read_u32(bytes: &[u8]) -> u32 {
	u32::from_be_bytes(bytes.try_into().expect("fixed SQLite header field"))
}

fn check_page_size(size: u32) -> io::Result<()> {
	if (512..=65536).contains(&size) && size.is_power_of_two() {
		Ok(())
	} else {
		Err(io::Error::new(
			io::ErrorKind::InvalidData,
			"invalid SQLite page size",
		))
	}
}

fn check_page_bound(pages: u32, page_size: u32, max_size: u64) -> Result<(), OfflineRecoveryError> {
	if u64::from(pages) * u64::from(page_size) > max_size {
		Err(OfflineRecoveryError::SizeLimitExceeded { max_size })
	} else {
		Ok(())
	}
}

fn check_recovered_size(
	db: &rusqlite::Connection,
	max_size: u64,
) -> Result<(), OfflineRecoveryError> {
	let pages: u32 = db.pragma_query_value(None, SQLITE_PRAGMA_PAGE_COUNT, |row| row.get(0))?;
	let page_size: u32 = db.pragma_query_value(None, SQLITE_PRAGMA_PAGE_SIZE, |row| row.get(0))?;
	check_page_bound(pages, page_size, max_size)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SourceFileStamp {
	dev: u64,
	ino: u64,
	len: u64,
	modified: cap_std::time::SystemTime,
}

impl SourceFileStamp {
	fn from_metadata(metadata: &cap_std::fs::Metadata) -> io::Result<Self> {
		Ok(Self {
			dev: metadata.dev(),
			ino: metadata.ino(),
			len: metadata.len(),
			modified: metadata.modified()?,
		})
	}
}

struct OpenSourceFile<'a> {
	file: std::fs::File,
	stamp: SourceFileStamp,
	staged_name: &'a str,
}

fn companion_relative_path(base_name: &OsStr, suffix: &str) -> io::Result<RelativePath> {
	let mut full_name = OsString::from(base_name);
	full_name.push(suffix);
	RelativePath::new(full_name).map_err(io::Error::other)
}

fn open_required_source_file<'a>(
	source_dir: &Dir,
	path: &RelativePath,
	staged_name: &'a str,
) -> Result<OpenSourceFile<'a>, OfflineRecoveryError> {
	let path_metadata = source_dir.inner.symlink_metadata(path.as_path())?;
	open_verified_source_file(source_dir, path, staged_name, path_metadata, false)
}

fn open_optional_source_file<'a>(
	source_dir: &Dir,
	path: &RelativePath,
	staged_name: &'a str,
) -> Result<Option<OpenSourceFile<'a>>, OfflineRecoveryError> {
	let path_metadata = match source_dir.inner.symlink_metadata(path.as_path()) {
		Ok(metadata) => metadata,
		Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
		Err(error) => return Err(error.into()),
	};
	open_verified_source_file(source_dir, path, staged_name, path_metadata, true).map(Some)
}

fn open_verified_source_file<'a>(
	source_dir: &Dir,
	path: &RelativePath,
	staged_name: &'a str,
	path_metadata: cap_std::fs::Metadata,
	disappeared_is_modified: bool,
) -> Result<OpenSourceFile<'a>, OfflineRecoveryError> {
	if !path_metadata.is_file() {
		return Err(crate::fs::invalid_entry().into());
	}
	let file = match source_dir.open_file(path) {
		Ok(file) => file,
		Err(error) if disappeared_is_modified && error.kind() == io::ErrorKind::NotFound => {
			return Err(OfflineRecoveryError::SourceModified);
		}
		Err(error) => return Err(error.into()),
	};
	let handle_metadata = cap_std::fs::Metadata::from_file(&file)?;
	let stamp = SourceFileStamp::from_metadata(&path_metadata)?;
	if stamp != SourceFileStamp::from_metadata(&handle_metadata)? {
		return Err(OfflineRecoveryError::SourceModified);
	}
	Ok(OpenSourceFile {
		file,
		stamp,
		staged_name,
	})
}

fn stage_source_file(
	staged_dir: &Dir,
	source: &mut OpenSourceFile<'_>,
	started: &Instant,
	timeout: Duration,
	total_bytes: u64,
	copied_bytes: &mut u64,
	progress_fn: &mut impl FnMut(OfflineRecoveryProgress) -> ControlFlow<()>,
) -> Result<(), OfflineRecoveryError> {
	let mut destination = create_private_staged_file(staged_dir, source.staged_name)?;
	let mut buffer = zeroize::Zeroizing::new([0u8; 8192]);
	let mut file_copied = 0u64;
	loop {
		if started.elapsed() >= timeout {
			return Err(OfflineRecoveryError::TimedOut);
		}
		let read = loop {
			match source.file.read(&mut buffer[..]) {
				Err(error) if error.kind() == io::ErrorKind::Interrupted => {
					if started.elapsed() >= timeout {
						return Err(OfflineRecoveryError::TimedOut);
					}
				}
				Ok(read) => break read,
				Err(error) => return Err(error.into()),
			}
		};
		if read == 0 {
			break;
		}
		file_copied = file_copied
			.checked_add(read as u64)
			.ok_or(OfflineRecoveryError::SourceModified)?;
		*copied_bytes = copied_bytes
			.checked_add(read as u64)
			.ok_or(OfflineRecoveryError::SourceModified)?;
		if file_copied > source.stamp.len || *copied_bytes > total_bytes {
			return Err(OfflineRecoveryError::SourceModified);
		}
		destination.write_all(&buffer[..read])?;
		if progress_fn(OfflineRecoveryProgress {
			copied_bytes: *copied_bytes,
			total_bytes,
		})
		.is_break()
		{
			return Err(OfflineRecoveryError::Cancelled);
		}
	}
	if file_copied != source.stamp.len {
		return Err(OfflineRecoveryError::SourceModified);
	}
	destination.flush()?;
	Ok(())
}

fn verify_source_file_unchanged(
	source_dir: &Dir,
	path: &RelativePath,
	expected: Option<&OpenSourceFile<'_>>,
) -> Result<(), OfflineRecoveryError> {
	match (expected, source_dir.inner.symlink_metadata(path.as_path())) {
		(None, Err(error)) if error.kind() == io::ErrorKind::NotFound => Ok(()),
		(None, Ok(_)) => Err(OfflineRecoveryError::SourceModified),
		(None, Err(error)) => Err(error.into()),
		(Some(source), Ok(path_metadata)) => {
			if !path_metadata.is_file() {
				return Err(OfflineRecoveryError::SourceModified);
			}
			let handle_metadata = cap_std::fs::Metadata::from_file(&source.file)?;
			if SourceFileStamp::from_metadata(&path_metadata)? != source.stamp
				|| SourceFileStamp::from_metadata(&handle_metadata)? != source.stamp
			{
				return Err(OfflineRecoveryError::SourceModified);
			}
			Ok(())
		}
		(Some(_), Err(error)) if error.kind() == io::ErrorKind::NotFound => {
			Err(OfflineRecoveryError::SourceModified)
		}
		(Some(_), Err(error)) => Err(error.into()),
	}
}
