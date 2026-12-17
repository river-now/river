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
use primitives_rs::processes::local_locks::{
	ExistingLockPermissions, LockError, LockOptions, ProcessLock,
};
use primitives_rs::serialization::json::{self as json, JsonFormat, SerializeOptions};
use std::io;

const PERMISSION_OPTIONS: PermissionChangeOptions = PermissionChangeOptions { synchronize: true };

pub(super) struct VaultLocation {
	pub(super) root_dir: Dir,
	pub(super) relative_vault_path: RelativePath,
}

pub(super) struct LockedVaultDir<'a> {
	location: &'a VaultLocation,
	dir: Dir,
	lock: ProcessLock,
}

impl VaultLocation {
	fn validate_identity(&self, dir: &Dir) -> Result<(), VaultError> {
		if !dir.matches_at(&self.root_dir, &self.relative_vault_path)? {
			return Err(LockError::PathChanged.into());
		}
		Ok(())
	}

	fn validate_private_dir(&self, dir: &Dir) -> Result<(), VaultError> {
		self.validate_identity(dir)?;
		dir.verify_owner_only_permissions()?;
		Ok(())
	}
}

impl LocalEnvVault {
	pub(super) fn open_dir(&self) -> Result<Dir, VaultError> {
		let dir = self
			.location
			.root_dir
			.open_dir(&self.location.relative_vault_path)
			.map_err(map_missing)?;
		dir.verify_owner_only_permissions()?;
		Ok(dir)
	}
	pub(super) fn lock_existing_dir(&self) -> Result<LockedVaultDir<'_>, VaultError> {
		let dir = self.open_dir()?;
		// Verify that a valid, owner-only vault file exists before touching the lock file
		// so editing a missing, hard-linked, or permission-drifted vault never creates or
		// mutates `vault.lock`.
		dir.verify_file_owner_only_permissions(&relative_path(VAULT_FILE))
			.map_err(map_missing)?;
		LockedVaultDir::try_acquire(&self.location, dir)
	}
	pub(super) fn create_and_lock_dir(&self) -> Result<LockedVaultDir<'_>, VaultError> {
		let dir = self.location.root_dir.create_dir_all(
			&self.location.relative_vault_path,
			CreateDirOptions {
				permissions: Permissions::Unix(UnixMode::OWNER_ALL),
				synchronize: true,
			},
		)?;
		if dir.has_entry(&relative_path(VAULT_FILE))? {
			return Err(VaultError::VaultAlreadyExists);
		}
		self.location.validate_identity(&dir)?;
		dir.restrict_permissions_to_owner(PERMISSION_OPTIONS)?;
		match dir.restrict_file_permissions_to_owner(&relative_path(LOCK_FILE), PERMISSION_OPTIONS)
		{
			Ok(()) => {}
			Err(error) if error.kind() == io::ErrorKind::NotFound => {}
			Err(error) => return Err(error.into()),
		}
		let locked_dir = LockedVaultDir::try_acquire(&self.location, dir)?;
		if locked_dir
			.validated_dir()?
			.has_entry(&relative_path(VAULT_FILE))?
		{
			return Err(VaultError::VaultAlreadyExists);
		}
		locked_dir.ensure_ignore_file()?;
		Ok(locked_dir)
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
}

impl<'a> LockedVaultDir<'a> {
	fn try_acquire(location: &'a VaultLocation, dir: Dir) -> Result<Self, VaultError> {
		// Acquisition itself may create or update the diagnostic lock record.
		location.validate_private_dir(&dir)?;
		let lock = ProcessLock::try_acquire(
			&dir,
			&relative_path(LOCK_FILE),
			LockOptions {
				permissions: Permissions::Unix(UnixMode::OWNER_READ_WRITE),
				existing_permissions: ExistingLockPermissions::RequireOwnerOnly,
			},
		)?;
		Ok(Self {
			location,
			dir,
			lock,
		})
	}

	pub(super) fn validated_dir(&self) -> Result<&Dir, VaultError> {
		self.location.validate_private_dir(&self.dir)?;
		self.lock
			.validate_at(&self.dir, &relative_path(LOCK_FILE))?;
		Ok(&self.dir)
	}

	fn write_file(
		&self,
		path: &RelativePath,
		bytes: &[u8],
		mode: WriteMode,
	) -> Result<(), VaultError> {
		let dir = self.validated_dir()?;
		if mode != WriteMode::CreateNew {
			dir.verify_file_owner_only_permissions(path)
				.map_err(WriteError::BeforePublication)?;
		}
		dir.write_file_atomically(
			path,
			bytes,
			WriteOptions {
				permissions: Permissions::Unix(UnixMode::OWNER_READ_WRITE),
				mode,
				durability: Durability::FileAndDir,
			},
		)?;
		Ok(())
	}

	/// Writes the ignore file only when no entry with its name exists. Existing
	/// regular files, links, directories, and unreadable entries stay unchanged.
	fn ensure_ignore_file(&self) -> Result<(), VaultError> {
		match self.write_file(
			&relative_path(IGNORE_FILE),
			IGNORE_CONTENT,
			WriteMode::CreateNew,
		) {
			Err(VaultError::Write(WriteError::BeforePublication(error)))
				if error.kind() == io::ErrorKind::AlreadyExists =>
			{
				Ok(())
			}
			result => result,
		}
	}

	fn write_record(
		&self,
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
		self.write_file(&relative_path(VAULT_FILE), &bytes, mode)
	}

	/// Writes the first record only if no vault file exists at publication.
	pub(super) fn publish_new_record(
		&self,
		record: &RawStoredVault,
		limits: VaultLimits,
	) -> Result<(), VaultError> {
		match self.write_record(record, limits, WriteMode::CreateNew) {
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
		match self
			.locked_dir
			.write_record(record.record(), self.vault.limits, WriteMode::Always)
		{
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
