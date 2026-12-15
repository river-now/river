use super::{
	LocalEnvVault, VaultEditSession, VaultError, VaultLimits,
	record::{AuthenticatedVault, CheckedVault, RawStoredVault, json_limits},
};
use crate::contract::{IGNORE_CONTENT, IGNORE_FILE, LOCK_FILE, VAULT_FILE};
use primitives_rs::fs::{
	CreateDirOptions, Dir, Durability, PermissionChangeOptions, Permissions, RelativePath,
	UnixMode, WriteError, WriteMode, WriteOptions,
};
use primitives_rs::io::bounded_reads::{ReadError, ReadOptions};
use primitives_rs::processes::local_locks::{ExistingLockPermissions, LockOptions, ProcessLock};
use primitives_rs::serialization::json::{self as json, JsonFormat, SerializeOptions};
use std::io;

const PERMISSION_OPTIONS: PermissionChangeOptions = PermissionChangeOptions { synchronize: true };

const fn write_options(mode: WriteMode) -> WriteOptions {
	WriteOptions {
		permissions: Permissions::Unix(UnixMode::OWNER_READ_WRITE),
		mode,
		durability: Durability::FileAndDir,
	}
}

impl LocalEnvVault {
	pub(super) fn open_dir(&self) -> Result<Dir, VaultError> {
		let dir = self
			.root_dir
			.open_dir(&self.relative_vault_path)
			.map_err(map_missing)?;
		dir.verify_owner_only_permissions()?;
		Ok(dir)
	}
	pub(super) fn lock_existing_dir(&self) -> Result<(Dir, ProcessLock), VaultError> {
		let dir = self.open_dir()?;
		// Verify that a valid, owner-only vault file exists before touching the lock file
		// so editing a missing, hard-linked, or permission-drifted vault never creates or
		// mutates `vault.lock`.
		dir.verify_file_owner_only_permissions(&relative_path(VAULT_FILE))
			.map_err(map_missing)?;
		let lock = ProcessLock::try_acquire(
			&dir,
			&relative_path(LOCK_FILE),
			LockOptions {
				permissions: Permissions::Unix(UnixMode::OWNER_READ_WRITE),
				existing_permissions: ExistingLockPermissions::RequireOwnerOnly,
			},
		)?;
		Ok((dir, lock))
	}
	pub(super) fn create_and_lock_dir(&self) -> Result<(Dir, ProcessLock), VaultError> {
		match self.root_dir.open_dir(&self.relative_vault_path) {
			Ok(existing_dir) => {
				if existing_dir.has_entry(&relative_path(VAULT_FILE))? {
					return Err(VaultError::VaultAlreadyExists);
				}
			}
			Err(error) if error.kind() == io::ErrorKind::NotFound => {}
			Err(error) => return Err(error.into()),
		}
		let dir = self.root_dir.create_dir_all(
			&self.relative_vault_path,
			CreateDirOptions {
				permissions: Permissions::Unix(UnixMode::OWNER_ALL),
				synchronize: true,
			},
		)?;
		dir.restrict_permissions_to_owner(PERMISSION_OPTIONS)?;
		match dir.restrict_file_permissions_to_owner(&relative_path(LOCK_FILE), PERMISSION_OPTIONS)
		{
			Ok(()) => {}
			Err(error) if error.kind() == io::ErrorKind::NotFound => {}
			Err(error) => return Err(error.into()),
		}
		let lock = ProcessLock::try_acquire(
			&dir,
			&relative_path(LOCK_FILE),
			LockOptions {
				permissions: Permissions::Unix(UnixMode::OWNER_READ_WRITE),
				existing_permissions: ExistingLockPermissions::RequireOwnerOnly,
			},
		)?;
		if dir.has_entry(&relative_path(VAULT_FILE))? {
			return Err(VaultError::VaultAlreadyExists);
		}
		ensure_ignore_file(&dir)?;
		Ok((dir, lock))
	}
	pub(super) fn read_record(&self, dir: &Dir) -> Result<CheckedVault, VaultError> {
		let path = relative_path(VAULT_FILE);
		let bytes = dir
			.read_secret_file(
				&path,
				ReadOptions {
					max_size: self.limits.max_file_size,
				},
			)
			.map_err(|error| match error {
				ReadError::Io(error) if error.kind() == io::ErrorKind::NotFound => {
					VaultError::MissingVault
				}
				other => VaultError::Read(other),
			})?;
		let record: RawStoredVault =
			json::deserialize_slice(bytes.expose_secret(), json_limits(self.limits))?;
		record.into_checked(&self.password_options, self.limits)
	}
	/// Writes the first record only if no vault file exists at publication.
	pub(super) fn publish_new_record(
		&self,
		dir: &Dir,
		record: &RawStoredVault,
	) -> Result<(), VaultError> {
		match write_record(dir, record, self.limits, WriteMode::CreateNew) {
			Err(VaultError::Write(WriteError::BeforePublication(error)))
				if error.kind() == io::ErrorKind::AlreadyExists =>
			{
				Err(VaultError::VaultAlreadyExists)
			}
			result => result,
		}
	}
}
impl VaultEditSession<'_> {
	pub(super) fn publish_record(&mut self, record: AuthenticatedVault) -> Result<(), VaultError> {
		match write_record(
			&self.dir,
			record.record(),
			self.vault.limits,
			WriteMode::Always,
		) {
			Ok(()) => {
				self.record = record;
				Ok(())
			}
			Err(error @ VaultError::Write(WriteError::PublishedButNotDurable(_))) => {
				self.record = record;
				Err(error)
			}
			Err(error) => Err(error),
		}
	}
}
fn write_record(
	dir: &Dir,
	record: &RawStoredVault,
	limits: VaultLimits,
	mode: WriteMode,
) -> Result<(), VaultError> {
	let bytes = json::serialize_to_vec(
		record,
		SerializeOptions {
			limits: json_limits(limits),
			format: JsonFormat::Pretty { indent: "\t" },
		},
	)?;
	dir.write_file_atomically(&relative_path(VAULT_FILE), &bytes, write_options(mode))?;
	Ok(())
}
/// Writes the ignore file only when no entry with its name exists. Existing
/// regular files, links, directories, and unreadable entries stay unchanged.
fn ensure_ignore_file(dir: &Dir) -> Result<(), VaultError> {
	let path = relative_path(IGNORE_FILE);
	match dir.write_file_atomically(&path, IGNORE_CONTENT, write_options(WriteMode::CreateNew)) {
		Ok(_) => Ok(()),
		Err(WriteError::BeforePublication(error))
			if error.kind() == io::ErrorKind::AlreadyExists =>
		{
			Ok(())
		}
		Err(error) => Err(error.into()),
	}
}
fn relative_path(name: &str) -> RelativePath {
	RelativePath::new(name).expect("vault file names are fixed relative paths")
}
fn map_missing(error: io::Error) -> VaultError {
	if error.kind() == io::ErrorKind::NotFound {
		VaultError::MissingVault
	} else {
		VaultError::Io(error)
	}
}
