//! Authenticated encryption and domain-bound associated data for Raw KV values.
//!
//! Associated data encodes the domain header (`paranoid.kv.raw.v1\0`), a scope tag distinguishing
//! core Raw from named application Raw namespaces, the length-prefixed application storage
//! identity and namespace bytes for named namespaces, and the length-prefixed bytes of any
//! [`RecordKey`], including non-UTF-8 sequences and empty keys.

use std::fmt;

use primitives_rs::crypto::{
	encryption::{
		DecryptError, DecryptInput, EncryptError, EncryptInput, MAX_ASSOCIATED_DATA_LEN, decrypt,
		encrypt,
	},
	keysets::Keyset,
};
use primitives_rs::secret_bytes::SecretBytes;

use crate::ParanoidError;
use crate::contract::constants as c;
use crate::kv::{AtomicMutationOutcome, RawLiveOrInitValue, StateTimestampMicros, Ttl};
use crate::records::{RecordKey, RecordMetadata, RecordNamespace};

/// Logical namespace addressed by a [`PgRaw`](crate::kv::PgRaw) or
/// [`PgEncryptedRaw`](crate::kv::PgEncryptedRaw) handle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Namespace {
	/// The installation's core Raw keyspace.
	Core,
	/// An application-named Raw keyspace isolated by its [`RecordNamespace`].
	Named(RecordNamespace),
}

impl Namespace {
	/// Returns whether this namespace is [`Namespace::Core`].
	pub fn is_core(&self) -> bool {
		matches!(self, Self::Core)
	}

	/// Returns the application namespace for [`Namespace::Named`], or `None` for
	/// [`Namespace::Core`].
	pub fn record_namespace(&self) -> Option<&RecordNamespace> {
		match self {
			Self::Core => None,
			Self::Named(namespace) => Some(namespace),
		}
	}

	/// Builds the byte-exact associated data binding `self` and `key`.
	pub(crate) fn item_associated_data(&self, key: &RecordKey) -> Result<Vec<u8>, ParanoidError> {
		let key_bytes = key.as_bytes();
		let domain_len = match self {
			Self::Core => 1,
			Self::Named(namespace) => {
				1 + 4 + c::APP_STORAGE_IDENTITY.len() + 4 + namespace.as_bytes().len()
			}
		};
		let len = (c::RAW_KV_ITEM_ASSOCIATED_DATA_HEADER.len() + domain_len + 4)
			.saturating_add(key_bytes.len());
		if len > MAX_ASSOCIATED_DATA_LEN {
			return Err(ParanoidError::invalid_input(
				"record_identity",
				"encrypted record identity exceeds the associated data limit",
			));
		}
		let mut out = Vec::with_capacity(len);
		out.extend_from_slice(c::RAW_KV_ITEM_ASSOCIATED_DATA_HEADER);
		match self {
			Self::Core => out.push(c::RAW_KV_CORE_SCOPE_TAG),
			Self::Named(namespace) => {
				out.push(c::RAW_KV_APP_SCOPE_TAG);
				append_u32_length_prefixed(&mut out, c::APP_STORAGE_IDENTITY);
				append_u32_length_prefixed(&mut out, namespace.as_bytes());
			}
		}
		append_u32_length_prefixed(&mut out, key_bytes);
		Ok(out)
	}
}

fn append_u32_length_prefixed(out: &mut Vec<u8>, bytes: &[u8]) {
	let len = u32::try_from(bytes.len()).expect("associated data field length fits in u32");
	out.extend_from_slice(&len.to_be_bytes());
	out.extend_from_slice(bytes);
}

/// Encryptor and decryptor bound to one Raw namespace and one key.
pub(crate) struct PublishedItemEncryption<'a> {
	keyset: &'a Keyset,
	associated_data: Vec<u8>,
}

impl<'a> PublishedItemEncryption<'a> {
	pub(crate) fn new(
		keyset: &'a Keyset,
		namespace: &Namespace,
		key: &RecordKey,
	) -> Result<Self, ParanoidError> {
		Ok(Self {
			keyset,
			associated_data: namespace.item_associated_data(key)?,
		})
	}

	pub(crate) fn encrypt(&self, plaintext: &[u8]) -> Result<Vec<u8>, EncryptError> {
		encrypt(
			self.keyset,
			EncryptInput {
				plaintext,
				associated_data: &self.associated_data,
			},
		)
	}

	pub(crate) fn decrypt(&self, envelope: &[u8]) -> Result<SecretBytes, DecryptError> {
		decrypt(
			self.keyset,
			DecryptInput {
				envelope,
				associated_data: &self.associated_data,
			},
		)
	}
}

/// A live record's decrypted value and metadata.
///
/// Dropping this value zeroes the plaintext buffer. Copies made by application code are not
/// zeroed automatically.
pub struct DecryptedRawValue {
	plaintext: SecretBytes,
	metadata: RecordMetadata,
}

impl DecryptedRawValue {
	pub(crate) fn new(plaintext: SecretBytes, metadata: RecordMetadata) -> Self {
		Self {
			plaintext,
			metadata,
		}
	}

	/// Returns the decrypted plaintext bytes.
	pub fn plaintext(&self) -> &SecretBytes {
		&self.plaintext
	}

	/// Returns the record's expiration and modification timestamps.
	pub fn metadata(&self) -> RecordMetadata {
		self.metadata
	}

	/// Consumes this value into its decrypted plaintext and metadata.
	pub fn into_parts(self) -> (SecretBytes, RecordMetadata) {
		(self.plaintext, self.metadata)
	}
}

impl fmt::Debug for DecryptedRawValue {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("DecryptedRawValue")
			.finish_non_exhaustive()
	}
}

/// Result of an encrypted Raw read: its decrypted live value, if any, and the database time of
/// the read.
pub struct DecryptedRawObservation {
	value: Option<DecryptedRawValue>,
	observed_at: StateTimestampMicros,
}

impl DecryptedRawObservation {
	pub(crate) fn new(value: Option<DecryptedRawValue>, observed_at: StateTimestampMicros) -> Self {
		Self { value, observed_at }
	}

	/// Returns the decrypted live value, or `None` when the record is absent or expired.
	pub fn value(&self) -> Option<&DecryptedRawValue> {
		self.value.as_ref()
	}

	/// Returns the database time of the read.
	pub fn observed_at(&self) -> StateTimestampMicros {
		self.observed_at
	}

	/// Consumes this observation into its optional value and database timestamp.
	pub fn into_parts(self) -> (Option<DecryptedRawValue>, StateTimestampMicros) {
		(self.value, self.observed_at)
	}
}

impl fmt::Debug for DecryptedRawObservation {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("DecryptedRawObservation")
			.finish_non_exhaustive()
	}
}

/// Mutation chosen by an encrypted Raw mutation callback.
///
/// Paranoid moves replacement bytes into a zeroizing buffer before encrypting them.
pub enum EncryptedRawMutation {
	/// Keep the record unchanged. After `mutate_live_or_init` initializes a value, Paranoid stores
	/// the initial value with the initial TTL.
	KeepExisting,
	/// Encrypt and store a replacement value with a TTL counted from the database clock.
	SetBytes {
		/// Replacement plaintext value.
		value: Vec<u8>,
		/// Replacement TTL.
		ttl: Ttl,
	},
	/// Encrypt and store a replacement value while preserving the record's current expiry. After
	/// `mutate_live_or_init` initializes a value, Paranoid uses the initial TTL. When the record
	/// is absent or expired, `mutate` fails with
	/// [`ParanoidErrorKind::NotFound`](crate::ParanoidErrorKind::NotFound).
	SetBytesPreservingExpiration {
		/// Replacement plaintext value.
		value: Vec<u8>,
	},
	/// Physically delete the record, including an expired stored row.
	Delete,
}

impl fmt::Debug for EncryptedRawMutation {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		let name = match self {
			Self::KeepExisting => "KeepExisting",
			Self::SetBytes { .. } => "SetBytes",
			Self::SetBytesPreservingExpiration { .. } => "SetBytesPreservingExpiration",
			Self::Delete => "Delete",
		};
		formatter.debug_struct(name).finish_non_exhaustive()
	}
}

/// Current decrypted value presented to an encrypted `mutate` decision.
pub struct DecryptedRawMutationCurrent<'a> {
	live_value: Option<&'a SecretBytes>,
	observed_at: StateTimestampMicros,
}

impl<'a> DecryptedRawMutationCurrent<'a> {
	pub(crate) fn new(
		live_value: Option<&'a SecretBytes>,
		observed_at: StateTimestampMicros,
	) -> Self {
		Self {
			live_value,
			observed_at,
		}
	}

	/// Returns the decrypted live value, or `None` when the record is absent or expired.
	pub fn live_value(&self) -> Option<&'a SecretBytes> {
		self.live_value
	}

	/// Returns the database timestamp observed after locking the record.
	pub fn observed_at(&self) -> StateTimestampMicros {
		self.observed_at
	}
}

impl fmt::Debug for DecryptedRawMutationCurrent<'_> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("DecryptedRawMutationCurrent")
			.finish_non_exhaustive()
	}
}

/// Current decrypted or initialized value presented to an encrypted `mutate_live` or
/// `mutate_live_or_init` decision.
pub struct DecryptedRawLiveMutationCurrent<'a> {
	live_value: &'a SecretBytes,
	observed_at: StateTimestampMicros,
}

impl<'a> DecryptedRawLiveMutationCurrent<'a> {
	pub(crate) fn new(live_value: &'a SecretBytes, observed_at: StateTimestampMicros) -> Self {
		Self {
			live_value,
			observed_at,
		}
	}

	/// Returns the decrypted live value or initialized value.
	pub fn live_value(&self) -> &'a SecretBytes {
		self.live_value
	}

	/// Returns the database timestamp observed after locking the record.
	pub fn observed_at(&self) -> StateTimestampMicros {
		self.observed_at
	}
}

impl fmt::Debug for DecryptedRawLiveMutationCurrent<'_> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("DecryptedRawLiveMutationCurrent")
			.finish_non_exhaustive()
	}
}

/// Result of an encrypted `mutate` or `mutate_live`.
pub struct DecryptedRawMutationResult {
	previous_live_value: Option<SecretBytes>,
	observed_at: StateTimestampMicros,
	outcome: AtomicMutationOutcome,
}

impl DecryptedRawMutationResult {
	pub(crate) fn new(
		previous_live_value: Option<SecretBytes>,
		observed_at: StateTimestampMicros,
		outcome: AtomicMutationOutcome,
	) -> Self {
		Self {
			previous_live_value,
			observed_at,
			outcome,
		}
	}

	/// Returns the decrypted live value observed before the mutation, if any.
	pub fn previous_live_value(&self) -> Option<&SecretBytes> {
		self.previous_live_value.as_ref()
	}

	/// Returns the database timestamp at which the decision ran.
	pub fn observed_at(&self) -> StateTimestampMicros {
		self.observed_at
	}

	/// Returns the mutation outcome.
	pub fn outcome(&self) -> &AtomicMutationOutcome {
		&self.outcome
	}

	/// Consumes this result into its previous value, timestamp, and outcome.
	pub fn into_parts(
		self,
	) -> (
		Option<SecretBytes>,
		StateTimestampMicros,
		AtomicMutationOutcome,
	) {
		(self.previous_live_value, self.observed_at, self.outcome)
	}
}

impl fmt::Debug for DecryptedRawMutationResult {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("DecryptedRawMutationResult")
			.finish_non_exhaustive()
	}
}

/// Result of an encrypted `mutate_live_or_init`.
pub struct DecryptedRawLiveOrInitMutationResult {
	value_seen: RawLiveOrInitValue<SecretBytes>,
	observed_at: StateTimestampMicros,
	outcome: AtomicMutationOutcome,
}

impl DecryptedRawLiveOrInitMutationResult {
	pub(crate) fn new(
		value_seen: RawLiveOrInitValue<SecretBytes>,
		observed_at: StateTimestampMicros,
		outcome: AtomicMutationOutcome,
	) -> Self {
		Self {
			value_seen,
			observed_at,
			outcome,
		}
	}

	/// Returns the decrypted live value or initialized value passed to the decision.
	pub fn value_seen(&self) -> &RawLiveOrInitValue<SecretBytes> {
		&self.value_seen
	}

	/// Returns the database timestamp at which the initializer and decision ran.
	pub fn observed_at(&self) -> StateTimestampMicros {
		self.observed_at
	}

	/// Returns the mutation outcome.
	pub fn outcome(&self) -> &AtomicMutationOutcome {
		&self.outcome
	}

	/// Consumes this result into its value seen, timestamp, and outcome.
	pub fn into_parts(
		self,
	) -> (
		RawLiveOrInitValue<SecretBytes>,
		StateTimestampMicros,
		AtomicMutationOutcome,
	) {
		(self.value_seen, self.observed_at, self.outcome)
	}
}

impl fmt::Debug for DecryptedRawLiveOrInitMutationResult {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("DecryptedRawLiveOrInitMutationResult")
			.finish_non_exhaustive()
	}
}
