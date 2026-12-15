//! Version 2 stores an object with `body` and `authentication_tag` fields.
//! The authenticated body has fields in this order: `version`, `vault_id`,
//! `encrypted_master_key`, and `entries`. Its compact Serde JSON representation
//! uses sorted entry names. Names, format metadata, and ciphertext are public;
//! all binary fields use canonical unpadded Base64URL. The outer JSON may use
//! arbitrary whitespace and field ordering, but duplicate fields are rejected.
//!
//! A 32-byte random vault identity binds the password-encrypted key and individual
//! values. One random 32-byte master key supplies a purpose-bound keyset, with
//! separate child keysets for value encryption and complete-record authentication.
//! The record MAC covers the compact body as one framed field. A password change
//! generates a new master key, encrypts every value again under keys derived from
//! it, and replaces the password-encrypted key and MAC. It retains the vault identity.

use super::{
	EnvironmentVariableName, Key32, Keyset, SecretBytes, VaultError, VaultLimits,
	VaultPasswordOptions, validate_value,
};
use crate::contract::{
	AUTHENTICATION_CHILD_PURPOSE, ENCRYPTION_CHILD_PURPOSE, KEYSET_PURPOSE,
	MASTER_KEY_CONTEXT_PURPOSE, RECORD_FORMAT_VERSION, VALUE_CONTEXT_PURPOSE,
};
use primitives_rs::crypto::{
	self as crypto,
	encrypted_value::EncryptedValue,
	hash, mac,
	password_derivation::Input,
	password_encrypted_key::{PasswordDecryptInput, PasswordEncryptInput, PasswordEncryptedKey},
};
use primitives_rs::encoding::binary_to_text::{ByteEncoding, DecodeOptions};
use primitives_rs::random::secure_bytes::generate_random_byte_array;
use primitives_rs::serialization::json::{self as json, JsonFormat, JsonLimits, SerializeOptions};
use serde::{
	Deserialize, Deserializer, Serialize,
	de::{MapAccess, Visitor},
};
use std::{collections::BTreeMap, fmt, sync::Arc};

const ENCODING: ByteEncoding = ByteEncoding::Base64UrlUnpadded;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawStoredVault {
	pub body: RawVaultRecordBody,
	authentication_tag: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawVaultRecordBody {
	version: u32,
	vault_id: String,
	encrypted_master_key: String,
	#[serde(deserialize_with = "deserialize_unique_entries")]
	pub entries: BTreeMap<String, String>,
}

/// A structurally validated vault record with envelope fields, entry names,
/// master-key record, MAC tag, and encrypted entry envelopes all parsed
/// against the configured policy and limits.
pub(super) struct CheckedVault {
	record: RawStoredVault,
	key_record: PasswordEncryptedKey,
	authentication_tag: mac::Tag,
	entries: BTreeMap<EnvironmentVariableName, EncryptedValue>,
}

pub(super) struct VaultKeysets {
	encryption: Keyset,
	authentication: Keyset,
}

/// A record and the keys that verified or produced its authentication tag.
/// Values decrypt only with those keys, and each change produces another
/// authenticated record.
pub(super) struct AuthenticatedVault {
	record: RawStoredVault,
	entries: BTreeMap<EnvironmentVariableName, EncryptedValue>,
	keys: Arc<VaultKeysets>,
}

impl VaultKeysets {
	pub fn new(master_key: Key32) -> Result<Self, VaultError> {
		let root =
			crypto::keysets::derive_keyset_from_latest_first_keys([master_key], KEYSET_PURPOSE)
				.map_err(|_| VaultError::Crypto)?;
		Ok(Self {
			encryption: root
				.derive_child_keyset(ENCRYPTION_CHILD_PURPOSE)
				.map_err(|_| VaultError::Crypto)?,
			authentication: root
				.derive_child_keyset(AUTHENTICATION_CHILD_PURPOSE)
				.map_err(|_| VaultError::Crypto)?,
		})
	}
}

struct AuthenticatedBodyBuilder {
	version: u32,
	vault_id: String,
	encrypted_master_key: String,
	raw_entries: BTreeMap<String, String>,
	parsed_entries: BTreeMap<EnvironmentVariableName, EncryptedValue>,
}

impl AuthenticatedBodyBuilder {
	/// Creates an empty body with a new vault identity.
	pub fn create(
		master_key: &Key32,
		password: &[u8],
		options: &VaultPasswordOptions,
	) -> Result<Self, VaultError> {
		let id = generate_random_byte_array::<32>().map_err(|_| VaultError::Crypto)?;
		Self::new(ENCODING.encode(&id), master_key, password, options)
	}

	fn new(
		vault_id: String,
		master_key: &Key32,
		password: &[u8],
		options: &VaultPasswordOptions,
	) -> Result<Self, VaultError> {
		let key_record = encrypt_master_key(
			master_key,
			password,
			options,
			&key_context(RECORD_FORMAT_VERSION, &vault_id),
		)?;
		let encrypted_master_key = ENCODING.encode(key_record.as_bytes());
		Ok(Self {
			version: RECORD_FORMAT_VERSION,
			vault_id,
			encrypted_master_key,
			raw_entries: BTreeMap::new(),
			parsed_entries: BTreeMap::new(),
		})
	}

	fn from_authenticated(vault: &AuthenticatedVault) -> Self {
		Self {
			version: vault.record.body.version,
			vault_id: vault.record.body.vault_id.clone(),
			encrypted_master_key: vault.record.body.encrypted_master_key.clone(),
			raw_entries: vault.record.body.entries.clone(),
			parsed_entries: vault.entries.clone(),
		}
	}

	fn set_value(
		&mut self,
		keyset: &Keyset,
		name: &EnvironmentVariableName,
		plaintext: &[u8],
	) -> Result<(), VaultError> {
		let encrypted = EncryptedValue::encrypt_bytes(
			keyset,
			crypto::encryption::EncryptInput {
				plaintext,
				associated_data: value_context(self.version, &self.vault_id, name).as_ref(),
			},
		)
		.map_err(|_| VaultError::Crypto)?;
		let encoded = ENCODING.encode(encrypted.as_bytes());
		self.raw_entries.insert(name.as_str().to_owned(), encoded);
		self.parsed_entries.insert(name.clone(), encrypted);
		Ok(())
	}

	fn remove_values(&mut self, names: &[EnvironmentVariableName]) {
		for name in names {
			self.raw_entries.remove(name.as_str());
			self.parsed_entries.remove(name);
		}
	}

	pub fn authenticate(
		self,
		keys: Arc<VaultKeysets>,
		limits: VaultLimits,
	) -> Result<AuthenticatedVault, VaultError> {
		let body = RawVaultRecordBody {
			version: self.version,
			vault_id: self.vault_id,
			encrypted_master_key: self.encrypted_master_key,
			entries: self.raw_entries,
		};
		let body_bytes = body.body_bytes(limits)?;
		let tag = mac::authenticate_fields(&keys.authentication, &[&body_bytes]);
		let authentication_tag = ENCODING.encode(tag.as_bytes());
		Ok(AuthenticatedVault {
			record: RawStoredVault {
				body,
				authentication_tag,
			},
			entries: self.parsed_entries,
			keys,
		})
	}
}

impl RawVaultRecordBody {
	fn body_bytes(&self, limits: VaultLimits) -> Result<Vec<u8>, VaultError> {
		Ok(json::serialize_to_vec(
			self,
			SerializeOptions {
				limits: json_limits(limits),
				format: JsonFormat::Compact,
			},
		)?)
	}

	fn parse_key_record(&self) -> Result<PasswordEncryptedKey, VaultError> {
		let bytes = decode_array::<{ crypto::password_encrypted_key::RECORD_LEN }>(
			&self.encrypted_master_key,
		)?;
		PasswordEncryptedKey::parse(&bytes).map_err(|_| VaultError::InvalidRecord)
	}
}

impl RawStoredVault {
	pub fn into_checked(
		self,
		options: &VaultPasswordOptions,
		limits: VaultLimits,
	) -> Result<CheckedVault, VaultError> {
		if self.body.version != RECORD_FORMAT_VERSION
			|| self.body.entries.len() > limits.max_entry_count
		{
			return Err(VaultError::InvalidRecord);
		}
		decode_array::<32>(&self.body.vault_id)?;
		let authentication_tag = mac::Tag::from_array(decode_array(&self.authentication_tag)?);
		let key_record = self.body.parse_key_record()?;
		if key_record.requires_additional_secret() {
			return Err(VaultError::InvalidRecord);
		}
		options
			.limits
			.check(key_record.parameters().profile(), 0)
			.map_err(|_| VaultError::PasswordPolicy)?;
		let max_envelope_len =
			crypto::encryption::envelope_len_for_plaintext_len(limits.max_value_size)
				.ok_or(VaultError::InvalidRecord)?;
		let mut entries = BTreeMap::new();
		for (name, ciphertext) in &self.body.entries {
			let valid_name = EnvironmentVariableName::new(name.clone())
				.map_err(|_| VaultError::InvalidRecord)?;
			let envelope = parse_envelope(ciphertext, max_envelope_len)?;
			entries.insert(valid_name, envelope);
		}
		Ok(CheckedVault {
			record: self,
			key_record,
			authentication_tag,
			entries,
		})
	}
}

impl CheckedVault {
	pub fn contains_entry(&self, name: &EnvironmentVariableName) -> bool {
		self.entries.contains_key(name)
	}

	/// Decrypts the master key with `password` and verifies the record tag with
	/// keys derived from it before any value can be decrypted.
	pub fn unlock(
		self,
		password: &[u8],
		options: &VaultPasswordOptions,
		limits: VaultLimits,
	) -> Result<AuthenticatedVault, VaultError> {
		let context = key_context(self.record.body.version, &self.record.body.vault_id);
		let master_key = self.key_record.decrypt(PasswordDecryptInput {
			password: Input {
				password,
				additional_secret: None,
			},
			limits: options.limits,
			context: context.as_ref(),
		})?;
		let keys = VaultKeysets::new(master_key)?;
		let body = self.record.body.body_bytes(limits)?;
		mac::verify_fields(&keys.authentication, &[&body], &self.authentication_tag)
			.map_err(|_| VaultError::AuthenticationFailed)?;
		Ok(AuthenticatedVault {
			record: self.record,
			entries: self.entries,
			keys: Arc::new(keys),
		})
	}
}

impl AuthenticatedVault {
	/// Creates an empty authenticated vault with a new master key and identity.
	pub fn create(
		password: &[u8],
		options: &VaultPasswordOptions,
		limits: VaultLimits,
	) -> Result<Self, VaultError> {
		let master_key = Key32::generate().map_err(|_| VaultError::Crypto)?;
		let builder = AuthenticatedBodyBuilder::create(&master_key, password, options)?;
		let keys = VaultKeysets::new(master_key)?;
		builder.authenticate(Arc::new(keys), limits)
	}

	pub fn record(&self) -> &RawStoredVault {
		&self.record
	}

	pub fn contains_entry(&self, name: &EnvironmentVariableName) -> bool {
		self.entries.contains_key(name)
	}

	pub fn entry_names(&self) -> impl Iterator<Item = &EnvironmentVariableName> {
		self.entries.keys()
	}

	pub fn decrypt_value(
		&self,
		name: &EnvironmentVariableName,
		limits: VaultLimits,
	) -> Result<SecretBytes, VaultError> {
		let envelope = self.entries.get(name).ok_or(VaultError::MissingValues)?;
		let context = value_context(self.record.body.version, &self.record.body.vault_id, name);
		let value = envelope
			.decrypt_bytes(&self.keys.encryption, context.as_ref())
			.map_err(|_| VaultError::AuthenticationFailed)?
			.value;
		validate_value(value.expose_secret(), limits)?;
		Ok(value)
	}

	/// Returns a record that stores `plaintext` under `name` with the same keys.
	pub fn with_value(
		&self,
		name: &EnvironmentVariableName,
		plaintext: &[u8],
		limits: VaultLimits,
	) -> Result<Self, VaultError> {
		if !self.entries.contains_key(name) && self.entries.len() >= limits.max_entry_count {
			return Err(VaultError::EntryLimitExceeded);
		}
		let mut builder = AuthenticatedBodyBuilder::from_authenticated(self);
		builder.set_value(&self.keys.encryption, name, plaintext)?;
		builder.authenticate(Arc::clone(&self.keys), limits)
	}

	/// Returns a record without the entries for `names`, with the same keys.
	pub fn without_values(
		&self,
		names: &[EnvironmentVariableName],
		limits: VaultLimits,
	) -> Result<Self, VaultError> {
		let mut builder = AuthenticatedBodyBuilder::from_authenticated(self);
		builder.remove_values(names);
		builder.authenticate(Arc::clone(&self.keys), limits)
	}

	/// Returns a record with the same vault identity and values under a new master
	/// key, which `password` protects with the configured costs. Keys from this
	/// record neither decrypt values in nor authenticate the returned record.
	pub fn with_new_master_key(
		&self,
		password: &[u8],
		options: &VaultPasswordOptions,
		limits: VaultLimits,
	) -> Result<Self, VaultError> {
		// Decrypt and validate all existing entries before running password derivation.
		let mut decrypted_entries = Vec::with_capacity(self.entries.len());
		for name in self.entries.keys() {
			let value = self.decrypt_value(name, limits)?;
			decrypted_entries.push((name.clone(), value));
		}
		let master_key = Key32::generate().map_err(|_| VaultError::Crypto)?;
		let mut builder = AuthenticatedBodyBuilder::new(
			self.record.body.vault_id.clone(),
			&master_key,
			password,
			options,
		)?;
		let keys = VaultKeysets::new(master_key)?;
		for (name, value) in &decrypted_entries {
			builder.set_value(&keys.encryption, name, value.expose_secret())?;
		}
		builder.authenticate(Arc::new(keys), limits)
	}
}

fn key_context(version: u32, vault_id: &str) -> hash::Digest {
	hash::hash_fields(hash::Fields {
		purpose: MASTER_KEY_CONTEXT_PURPOSE,
		fields: &[&version.to_be_bytes(), vault_id.as_bytes()],
	})
}

fn value_context(version: u32, vault_id: &str, name: &EnvironmentVariableName) -> hash::Digest {
	hash::hash_fields(hash::Fields {
		purpose: VALUE_CONTEXT_PURPOSE,
		fields: &[
			&version.to_be_bytes(),
			vault_id.as_bytes(),
			name.as_str().as_bytes(),
		],
	})
}

fn encrypt_master_key(
	key: &Key32,
	password: &[u8],
	options: &VaultPasswordOptions,
	context: &hash::Digest,
) -> Result<PasswordEncryptedKey, VaultError> {
	Ok(PasswordEncryptedKey::encrypt(
		key,
		PasswordEncryptInput {
			password: Input {
				password,
				additional_secret: None,
			},
			profile: options.profile.clone(),
			limits: options.limits,
			context: context.as_ref(),
		},
	)?)
}

pub(super) fn json_limits(limits: VaultLimits) -> JsonLimits {
	JsonLimits {
		max_size: limits.max_file_size,
		max_depth: 4,
	}
}

fn decode_array<const N: usize>(text: &str) -> Result<[u8; N], VaultError> {
	let mut bytes = [0; N];
	if ENCODING
		.decode_into(text, &mut bytes)
		.map_err(|_| VaultError::InvalidRecord)?
		!= N
	{
		return Err(VaultError::InvalidRecord);
	}
	Ok(bytes)
}

fn parse_envelope(text: &str, max_decoded_size: usize) -> Result<EncryptedValue, VaultError> {
	let bytes = ENCODING
		.decode(text, DecodeOptions { max_decoded_size })
		.map_err(|_| VaultError::InvalidRecord)?;
	EncryptedValue::try_from(bytes).map_err(|_| VaultError::InvalidRecord)
}
fn deserialize_unique_entries<'de, D: Deserializer<'de>>(
	deserializer: D,
) -> Result<BTreeMap<String, String>, D::Error> {
	struct UniqueEntriesVisitor;
	impl<'de> Visitor<'de> for UniqueEntriesVisitor {
		type Value = BTreeMap<String, String>;
		fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
			formatter.write_str("an object with unique variable names")
		}
		fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
			let mut entries = BTreeMap::new();
			while let Some((name, value)) = map.next_entry::<String, String>()? {
				if entries.insert(name, value).is_some() {
					return Err(serde::de::Error::custom("duplicate vault entry"));
				}
			}
			Ok(entries)
		}
	}
	deserializer.deserialize_map(UniqueEntriesVisitor)
}
