//! Local encrypted environment values, application-defined profiles, and atomic edits.
//!
//! This crate targets Unix (`#[cfg(unix)]`). Applications choose a trusted root directory,
//! a relative vault directory, profiles, password costs, and resource limits.
//! Filesystem calls and password derivation are synchronous; async applications
//! can move a complete operation to their blocking executor. Once started, such
//! an operation is not cancelled by dropping its executor future.
//!
//! A password protects a random data key through Primitives' `PasswordEncryptedKey`.
//! Individual values use Primitives' hedged encryption protocol, and a separate
//! derived keyset authenticates the complete record. A password change generates a
//! new data key, encrypts every stored value again with keys derived from it, and
//! protects the new data key with the new password. An earlier copy of the vault
//! file and its password therefore neither decrypt values in the current file nor
//! authenticate changes to it. Variable names and format metadata are readable
//! without unlocking the vault.
//!
//! Passwords are bytes. The vault uses them as given, without Unicode
//! normalization, so the same visible text in another normalization form is a
//! different password. [`VaultPasswordOptions::min_password_len`] applies to
//! creation and password changes.
//!
//! Each profile selects stored environment variable names. Values are shared by
//! name across profiles. Reads decrypt only selected values after authenticating
//! the complete record. [`LocalEnvVault::check_profile_completeness`] checks presence
//! without a password; it does not authenticate ciphertext.
//!
//! [`VaultEditSession`] holds the writer lock until dropped. Each write first
//! verifies that the configured path beneath the open root still names the
//! locked directory, the current process owns the guard, and the lock entry
//! still names the locked file. If the directory or lock has moved, the
//! session returns [`VaultError::Lock`]. It rechecks owner-only access to
//! the directory, lock, and any record being replaced. Each mutation saves
//! one complete file atomically and synchronizes the file and its directory.
//! Readers see complete snapshots and do not block on an interactive editor.
//! Vault creation publishes the first file only if no file exists at that moment.
//! Vault creation requires both process locks and create-only publication,
//! available together on Linux and Apple platforms. Editing an existing vault
//! also works on FreeBSD. Creation applies mode `0700` to the vault directory and
//! `0600` to its files, while read and edit operations verify effective-user
//! ownership and owner-only permissions and fail closed on drift without modifying
//! permissions. A check cannot prevent a subsequent rename. Applications must
//! keep the vault directory and persistent lock entry stable while cooperating
//! processes use them. File authentication cannot detect
//! restoration of a complete previously valid file.
//!
//! Vault creation writes a `.gitignore` file that contains `*` in the vault
//! directory when no entry with that name exists, so that Git does not track the
//! vault file, its lock file, or the ignore file. An existing `.gitignore` entry
//! is left unchanged.
//!
//! The `local-env-vault-cli` feature adds `VaultCmdRunner`. It provides
//! `configure`, `check PROFILE`, and `run PROFILE -- COMMAND [ARG ...]`.
//!
//! ```no_run
//! use labs_rs::local_env_vault::{LocalEnvVault, VaultOptions, VaultProfile,
//!     VaultLimits, VaultPasswordOptions, EnvironmentVariableName};
//! use primitives_rs::fs::{Dir, RelativePath};
//! use primitives_rs::crypto::password_derivation::{
//!     Argon2idCosts, BalloonCosts, Costs, Profile, ResourceLimits,
//! };
//!
//! # fn example(root: &std::path::Path, password: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
//! let vault = LocalEnvVault::new(VaultOptions {
//!     root_dir: Dir::open(root)?,
//!     relative_vault_path: RelativePath::new(".local_env_vault")?,
//!     profiles: vec![VaultProfile::new("app", ["DATABASE_URL"])?],
//!     password_options: VaultPasswordOptions {
//!         profile: Profile::new(Costs {
//!             argon2id: Argon2idCosts { memory_kib: 65536, iterations: 3, lanes: 4 },
//!             balloon: BalloonCosts { space_blocks: 16384, time_rounds: 3 },
//!         })?,
//!         limits: ResourceLimits {
//!             max_argon2id_memory_kib: 65536,
//!             max_argon2id_iterations: 3,
//!             max_argon2id_lanes: 4,
//!             max_balloon_space_blocks: 16384,
//!             max_balloon_time_rounds: 3,
//!             max_password_len: 1024,
//!         },
//!         min_password_len: 12,
//!     },
//!     limits: VaultLimits { max_file_size: 4 * 1024 * 1024,
//!         max_value_size: 64 * 1024, max_entry_count: 256 },
//! })?;
//! let mut editor = vault.create(password)?;
//! editor.set_value(&EnvironmentVariableName::new("DATABASE_URL")?, b"example value")?;
//! drop(editor);
//! let environment = vault.decrypt_profile("app", password)?;
//! // Supply these secret values to the application's launcher without logging them.
//! # let _ = environment;
//! # Ok(()) }
//! ```

use primitives_rs::crypto::{Key32, keysets::Keyset, password_derivation};
use primitives_rs::fs::{Dir, RelativePath};
use primitives_rs::secret_bytes::SecretBytes;
use std::collections::{BTreeMap, BTreeSet};

#[cfg(feature = "local-env-vault-cli")]
mod command;
mod error;
mod record;
mod storage;
#[cfg(feature = "local-env-vault-cli")]
pub use command::{
	CmdEnvironmentInheritance, PromptStyle, VaultCmdOptions, VaultCmdOutcome, VaultCmdRunner,
};
pub use error::VaultError;
use record::AuthenticatedVault;
use storage::{LockedVaultDir, VaultLocation};

/// A portable environment variable name: `[A-Za-z_][A-Za-z0-9_]*`.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct EnvironmentVariableName(String);
impl EnvironmentVariableName {
	/// Parses a nonempty ASCII name without including invalid input in errors.
	pub fn new(name: impl Into<String>) -> Result<Self, VaultError> {
		let name = name.into();
		if name.is_empty()
			|| !name.bytes().enumerate().all(|(index, byte)| {
				byte == b'_' || byte.is_ascii_alphabetic() || (index != 0 && byte.is_ascii_digit())
			}) {
			return Err(VaultError::InvalidName);
		}
		Ok(Self(name))
	}
	/// Returns the parsed environment variable name.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}

/// A named set of required vault variables, supplied by the application.
#[derive(Clone, Debug)]
pub struct VaultProfile {
	name: String,
	required_variable_names: BTreeSet<EnvironmentVariableName>,
}
impl VaultProfile {
	/// Parses a profile and its nonempty variable inventory.
	/// Profile names use `[A-Za-z0-9_][A-Za-z0-9_-]*`; duplicate variables collapse.
	pub fn new<I, S>(
		name: impl Into<String>,
		required_variable_names: I,
	) -> Result<Self, VaultError>
	where
		I: IntoIterator<Item = S>,
		S: Into<String>,
	{
		let name = name.into();
		if name.is_empty()
			|| !name.bytes().enumerate().all(|(index, byte)| {
				byte.is_ascii_alphanumeric() || byte == b'_' || (index != 0 && byte == b'-')
			}) {
			return Err(VaultError::InvalidName);
		}
		let required_variable_names = required_variable_names
			.into_iter()
			.map(EnvironmentVariableName::new)
			.collect::<Result<BTreeSet<_>, _>>()?;
		if required_variable_names.is_empty() {
			return Err(VaultError::InvalidConfig(
				"a profile must require at least one variable",
			));
		}
		Ok(Self {
			name,
			required_variable_names,
		})
	}
	/// Returns the application-supplied profile name.
	pub fn name(&self) -> &str {
		&self.name
	}
	/// Returns the required variable names in sorted order.
	pub fn required_variable_names(&self) -> &BTreeSet<EnvironmentVariableName> {
		&self.required_variable_names
	}
}

/// Explicit storage bounds, applied to both incoming records and new writes.
#[derive(Clone, Copy, Debug)]
pub struct VaultLimits {
	/// Maximum complete JSON file size in bytes.
	pub max_file_size: usize,
	/// Maximum plaintext size of one UTF-8 environment value in bytes.
	pub max_value_size: usize,
	/// Maximum number of stored variables, including unused entries.
	pub max_entry_count: usize,
}

/// Password costs and length policy for new records, and independent ceilings for
/// records read from disk.
#[derive(Clone, Debug)]
pub struct VaultPasswordOptions {
	/// Hedged password-derivation costs for creation and password changes.
	pub profile: password_derivation::Profile,
	/// Resource ceilings applied before password derivation.
	pub limits: password_derivation::ResourceLimits,
	/// Minimum length in bytes of a password for creation or a password change.
	/// It must be from 1 through `limits.max_password_len`. Opening an existing
	/// vault does not check it.
	pub min_password_len: usize,
}
impl VaultPasswordOptions {
	fn check_new_password(&self, password: &[u8]) -> Result<(), VaultError> {
		if password.len() < self.min_password_len {
			return Err(VaultError::PasswordTooShort);
		}
		if password.len() > self.limits.max_password_len {
			return Err(VaultError::PasswordTooLong);
		}
		Ok(())
	}
}

/// Explicit application configuration for one vault.
pub struct VaultOptions {
	/// An already-opened trusted root; later ambient path changes do not redirect it.
	pub root_dir: Dir,
	/// A relative directory used exclusively for vault storage.
	pub relative_vault_path: RelativePath,
	/// The application's supported profiles.
	pub profiles: Vec<VaultProfile>,
	/// Password creation costs and accepted resource bounds.
	pub password_options: VaultPasswordOptions,
	/// Bounds for records and decrypted values.
	pub limits: VaultLimits,
}

/// Application-owned vault configuration. Construction performs no filesystem writes.
pub struct LocalEnvVault {
	location: VaultLocation,
	profiles: BTreeMap<String, VaultProfile>,
	required_variable_names: BTreeSet<EnvironmentVariableName>,
	password_options: VaultPasswordOptions,
	limits: VaultLimits,
}

/// Presence information from a structurally valid, unauthenticated record.
#[derive(Clone, Debug)]
pub struct ProfileCompleteness {
	/// Required variables with stored entries.
	pub stored_variable_names: Vec<EnvironmentVariableName>,
	/// Required variables without stored entries.
	pub missing_variable_names: Vec<EnvironmentVariableName>,
}

/// Decrypted values for one profile, with the complete managed-name inventory.
/// Values are zeroized on drop. No `Debug` representation exposes their contents.
pub struct ProfileEnvironment {
	values: BTreeMap<EnvironmentVariableName, SecretBytes>,
	managed_variable_names: BTreeSet<EnvironmentVariableName>,
}
impl ProfileEnvironment {
	/// Returns the selected profile's decrypted values for a custom launcher.
	pub fn values(&self) -> &BTreeMap<EnvironmentVariableName, SecretBytes> {
		&self.values
	}
	/// Returns configured and stored names that a launcher should remove before injection.
	pub fn managed_variable_names(&self) -> &BTreeSet<EnvironmentVariableName> {
		&self.managed_variable_names
	}
}

/// Owns an authenticated vault snapshot and its writer lock.
/// Every mutation persists immediately; dropping this value releases the lock.
pub struct VaultEditSession<'a> {
	vault: &'a LocalEnvVault,
	locked_dir: LockedVaultDir<'a>,
	record: AuthenticatedVault,
}

impl LocalEnvVault {
	/// Checks configuration without creating directories, files, or processes.
	pub fn new(options: VaultOptions) -> Result<Self, VaultError> {
		let password_options = &options.password_options;
		password_options
			.limits
			.check(&password_options.profile, 0)
			.map_err(|_| VaultError::PasswordPolicy)?;
		if password_options.min_password_len == 0
			|| password_options.min_password_len > password_options.limits.max_password_len
		{
			return Err(VaultError::InvalidConfig(
				"the minimum password length must be from 1 through the maximum password length",
			));
		}
		if options.limits.max_file_size == 0
			|| options.limits.max_entry_count == 0
			|| options.limits.max_value_size > primitives_rs::crypto::encryption::MAX_PLAINTEXT_LEN
		{
			return Err(VaultError::InvalidConfig("invalid vault storage bounds"));
		}
		let mut profiles = BTreeMap::new();
		for profile in options.profiles {
			if profiles.insert(profile.name.clone(), profile).is_some() {
				return Err(VaultError::InvalidConfig("profile names must be unique"));
			}
		}
		if profiles.is_empty() {
			return Err(VaultError::InvalidConfig(
				"at least one profile is required",
			));
		}
		let required_variable_names = profiles
			.values()
			.flat_map(|profile| profile.required_variable_names.iter().cloned())
			.collect::<BTreeSet<_>>();
		if required_variable_names.len() > options.limits.max_entry_count {
			return Err(VaultError::InvalidConfig(
				"required variables exceed the entry limit",
			));
		}
		Ok(Self {
			location: VaultLocation {
				root_dir: options.root_dir,
				relative_vault_path: options.relative_vault_path,
			},
			profiles,
			required_variable_names,
			password_options: options.password_options,
			limits: options.limits,
		})
	}
	/// Returns declared profiles in name order.
	pub fn profiles(&self) -> impl ExactSizeIterator<Item = &VaultProfile> {
		self.profiles.values()
	}
	/// Returns the union of the profiles' required variables.
	pub fn required_variable_names(&self) -> &BTreeSet<EnvironmentVariableName> {
		&self.required_variable_names
	}
	/// Checks required entry presence without deriving a key or authenticating ciphertext.
	pub fn check_profile_completeness(
		&self,
		profile_name: &str,
	) -> Result<ProfileCompleteness, VaultError> {
		let profile = self.profile(profile_name)?;
		let dir = self.open_dir()?;
		let record = self.read_record(&dir)?;
		Ok(profile_completeness(profile, |name| {
			record.contains_entry(name)
		}))
	}
	/// Creates an empty encrypted vault and returns an editor with the writer lock held.
	/// Existing files, including invalid vaults and files that appear during this
	/// operation, are never replaced by this operation.
	pub fn create(&self, password: &[u8]) -> Result<VaultEditSession<'_>, VaultError> {
		self.password_options.check_new_password(password)?;
		let locked_dir = self.create_and_lock_dir()?;
		let record =
			record::AuthenticatedVault::create(password, &self.password_options, self.limits)?;
		locked_dir.publish_new_record(record.record(), self.limits)?;
		Ok(VaultEditSession {
			vault: self,
			locked_dir,
			record,
		})
	}
	/// Locks and authenticates an existing vault before returning an editor.
	/// Returns `VaultError::MissingVault` without creating directories or lock files
	/// when no vault exists.
	pub fn edit(&self, password: &[u8]) -> Result<VaultEditSession<'_>, VaultError> {
		let locked_dir = self.lock_existing_dir()?;
		let record = self.read_record(locked_dir.validated_dir()?)?;
		self.edit_locked(locked_dir, record, password)
	}
	fn edit_locked<'a>(
		&'a self,
		locked_dir: LockedVaultDir<'a>,
		record: record::CheckedVault,
		password: &[u8],
	) -> Result<VaultEditSession<'a>, VaultError> {
		let record = record.unlock(password, &self.password_options, self.limits)?;
		locked_dir.validated_dir()?;
		Ok(VaultEditSession {
			vault: self,
			locked_dir,
			record,
		})
	}
	/// Authenticates one snapshot and decrypts only the selected profile's values.
	/// Missing required values fail before password derivation. No writer lock is held.
	pub fn decrypt_profile(
		&self,
		profile_name: &str,
		password: &[u8],
	) -> Result<ProfileEnvironment, VaultError> {
		let (profile, record) = self.read_profile_record(profile_name)?;
		self.decrypt_profile_record(profile, record, password)
	}
	fn profile(&self, name: &str) -> Result<&VaultProfile, VaultError> {
		self.profiles.get(name).ok_or(VaultError::UnknownProfile)
	}
	fn read_profile_record(
		&self,
		name: &str,
	) -> Result<(&VaultProfile, record::CheckedVault), VaultError> {
		let profile = self.profile(name)?;
		let record = self.read_record(&self.open_dir()?)?;
		if !profile_completeness(profile, |name| record.contains_entry(name))
			.missing_variable_names
			.is_empty()
		{
			return Err(VaultError::MissingValues);
		}
		Ok((profile, record))
	}
	fn decrypt_profile_record(
		&self,
		profile: &VaultProfile,
		record: record::CheckedVault,
		password: &[u8],
	) -> Result<ProfileEnvironment, VaultError> {
		let record = record.unlock(password, &self.password_options, self.limits)?;
		let mut values = BTreeMap::new();
		for name in &profile.required_variable_names {
			values.insert(name.clone(), record.decrypt_value(name, self.limits)?);
		}
		let mut managed_variable_names = self.required_variable_names.clone();
		for name in record.entry_names() {
			managed_variable_names.insert(name.clone());
		}
		Ok(ProfileEnvironment {
			values,
			managed_variable_names,
		})
	}
}

impl VaultEditSession<'_> {
	/// Returns stored names without decrypting their values.
	pub fn stored_variable_names(&self) -> impl Iterator<Item = &str> {
		self.record
			.entry_names()
			.map(EnvironmentVariableName::as_str)
	}
	/// Reports stored and missing variables for a declared profile.
	pub fn check_profile_completeness(
		&self,
		name: &str,
	) -> Result<ProfileCompleteness, VaultError> {
		Ok(profile_completeness(self.vault.profile(name)?, |name| {
			self.record.contains_entry(name)
		}))
	}
	/// Encrypts and atomically saves one declared variable; empty values are valid.
	pub fn set_value(
		&mut self,
		name: &EnvironmentVariableName,
		value: &[u8],
	) -> Result<(), VaultError> {
		if !self.vault.required_variable_names.contains(name) {
			return Err(VaultError::UnknownVariable);
		}
		validate_value(value, self.vault.limits)?;
		let record = self.record.with_value(name, value, self.vault.limits)?;
		self.publish_record(record)
	}
	/// Lists stored variables that no declared profile requires.
	pub fn unused_variable_names(&self) -> Vec<EnvironmentVariableName> {
		self.record
			.entry_names()
			.filter(|name| !self.vault.required_variable_names.contains(*name))
			.cloned()
			.collect()
	}
	/// Explicitly removes all unused variables and returns their names.
	pub fn remove_unused_values(&mut self) -> Result<Vec<EnvironmentVariableName>, VaultError> {
		let unused = self.unused_variable_names();
		if !unused.is_empty() {
			let record = self.record.without_values(&unused, self.vault.limits)?;
			self.publish_record(record)?;
		}
		Ok(unused)
	}
	/// Generates a new data key, encrypts every stored value again with keys derived
	/// from it, and protects it with `password` and the configured costs. The
	/// complete replacement is one atomic write. Afterward, an earlier copy of the
	/// vault file and the earlier password neither decrypt values in the saved file
	/// nor authenticate changes to it.
	pub fn change_password(&mut self, password: &[u8]) -> Result<(), VaultError> {
		let options = &self.vault.password_options;
		options.check_new_password(password)?;
		let record = self
			.record
			.with_new_master_key(password, options, self.vault.limits)?;
		self.publish_record(record)
	}
}

fn profile_completeness(
	profile: &VaultProfile,
	has_entry_fn: impl Fn(&EnvironmentVariableName) -> bool,
) -> ProfileCompleteness {
	let (stored_variable_names, missing_variable_names) = profile
		.required_variable_names
		.iter()
		.cloned()
		.partition(|name| has_entry_fn(name));
	ProfileCompleteness {
		stored_variable_names,
		missing_variable_names,
	}
}
fn validate_value(value: &[u8], limits: VaultLimits) -> Result<(), VaultError> {
	if value.len() > limits.max_value_size
		|| value.contains(&0)
		|| std::str::from_utf8(value).is_err()
	{
		Err(VaultError::InvalidValue)
	} else {
		Ok(())
	}
}
