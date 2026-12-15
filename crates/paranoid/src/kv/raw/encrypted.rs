//! Authenticated-encryption view over [`PgRaw`].

use std::fmt;
use std::num::NonZeroU32;

use primitives_rs::crypto::encryption::EncryptError;
use primitives_rs::crypto::keysets::Keyset;
use primitives_rs::secret_bytes::SecretBytes;

use crate::db::{Database, Read, Write};
use crate::error::{ParanoidError, TaskError};
use crate::kv::entries::MissingKeyPolicy;
use crate::kv::raw::model::encryption::{
	DecryptedRawLiveMutationCurrent, DecryptedRawLiveOrInitMutationResult,
	DecryptedRawMutationCurrent, DecryptedRawMutationResult, DecryptedRawObservation,
	DecryptedRawValue, EncryptedRawMutation, PublishedItemEncryption,
};
use crate::kv::raw::model::types::{
	ConditionalRawWriteResult, RawLiveOrInitValue, RawSlotResult, RawSlotSelectionRequest,
	RawWriteResult,
};
use crate::kv::raw::{PgRaw, plan_raw_mutation};
use crate::kv::{AtomicMutation, KeyLifetime, StateTimestampMicros, Ttl};
use crate::kv::{RecordChange, RecordRevision, RecordSnapshot, RevisionOutcome};
use crate::records::{RecordHeaderObservation, RecordKey};

/// Authenticated-encryption view over a [`PgRaw`] handle using a caller-supplied [`Keyset`].
///
/// Every value is authenticated with associated data containing the domain header
/// `paranoid.kv.raw.v1\0`, the handle's Raw domain (core Raw or named application Raw namespace),
/// and the length-prefixed bytes of any [`RecordKey`] (including empty, NUL, and non-UTF-8 keys).
#[derive(Clone)]
pub struct PgEncryptedRaw<'k> {
	raw: PgRaw,
	keyset: &'k Keyset,
}

impl<'k> PgEncryptedRaw<'k> {
	pub(crate) fn new(raw: PgRaw, keyset: &'k Keyset) -> Self {
		Self { raw, keyset }
	}

	/// Returns the underlying [`PgRaw`] handle.
	pub fn raw(&self) -> &PgRaw {
		&self.raw
	}

	/// Reads a live value for a later conditional write without retaining a lock.
	/// Revisions require V2 storage and completed backfill for core raw records.
	pub async fn get_with_revision(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<Option<RecordSnapshot<DecryptedRawValue>>, ParanoidError> {
		self.raw
			.entries
			.snapshot(database, key, |entry| {
				let plaintext =
					PublishedItemEncryption::new(self.keyset, self.raw.namespace(), key)?
						.decrypt(&entry.body)?;
				Ok(DecryptedRawValue::new(plaintext, entry.metadata))
			})
			.await
	}

	/// Reads and decrypts one live record's plaintext, returning `None` when absent or expired.
	pub async fn get_bytes(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<Option<SecretBytes>, ParanoidError> {
		let envelope = self.raw.get_bytes(database, key).await?;
		envelope
			.map(|bytes| {
				PublishedItemEncryption::new(self.keyset, self.raw.namespace(), key)?
					.decrypt(&bytes)
					.map_err(ParanoidError::from)
			})
			.transpose()
	}

	/// Reads and decrypts one live record together with its metadata and database clock reading.
	pub async fn get_bytes_observation(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<DecryptedRawObservation, ParanoidError> {
		let observed = self.raw.get_bytes_observation(database, key).await?;
		let (value, observed_at) = observed.into_parts();
		let decrypted = value
			.map(|value| -> Result<_, ParanoidError> {
				let (envelope, metadata) = value.into_parts();
				let plaintext =
					PublishedItemEncryption::new(self.keyset, self.raw.namespace(), key)?
						.decrypt(&envelope)?;
				Ok(DecryptedRawValue::new(plaintext, metadata))
			})
			.transpose()?;
		Ok(DecryptedRawObservation::new(decrypted, observed_at))
	}

	/// Applies a change to the revision's key only if it remains live and unchanged.
	/// A conflict leaves other writes in the caller's transaction intact.
	pub async fn apply_if_current(
		&self,
		database: impl Database<Write>,
		revision: &RecordRevision<DecryptedRawValue>,
		change: RecordChange<&[u8]>,
	) -> Result<RevisionOutcome<DecryptedRawValue>, ParanoidError> {
		self.raw
			.entries
			.apply_if_current(database, revision, change, |value| {
				Ok((
					None,
					PublishedItemEncryption::new(
						self.keyset,
						self.raw.namespace(),
						revision.key(),
					)?
					.encrypt(value)?,
				))
			})
			.await
	}

	/// Encrypts `plaintext` for `key` and replaces or inserts the record.
	pub async fn set_bytes(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		plaintext: &[u8],
		ttl: Ttl,
	) -> Result<RawWriteResult, ParanoidError> {
		let envelope = PublishedItemEncryption::new(self.keyset, self.raw.namespace(), key)?
			.encrypt(plaintext)?;
		self.raw.set_bytes(database, key, envelope, ttl).await
	}

	/// Encrypts `plaintext` for `key` and stores it only when `key` is absent or expired.
	pub async fn set_bytes_if_absent(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		plaintext: &[u8],
		ttl: Ttl,
	) -> Result<ConditionalRawWriteResult, ParanoidError> {
		let envelope = PublishedItemEncryption::new(self.keyset, self.raw.namespace(), key)?
			.encrypt(plaintext)?;
		self.raw
			.set_bytes_if_absent(database, key, envelope, ttl)
			.await
	}

	/// Deletes `key` (live or expired) without decrypting it, returning whether a row existed.
	pub async fn delete(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<bool, ParanoidError> {
		self.raw.delete(database, key).await
	}

	/// Deletes `key` only when it currently holds a live record.
	pub async fn delete_live(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<(), ParanoidError> {
		self.raw.delete_live(database, key).await
	}

	/// Returns whether `key` currently holds a live record without reading or decrypting its body.
	pub async fn exists(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<bool, ParanoidError> {
		self.raw.exists(database, key).await
	}

	/// Reads the record's metadata and database clock without reading or decrypting its body.
	pub async fn get_header(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<RecordHeaderObservation, ParanoidError> {
		self.raw.get_header(database, key).await
	}

	/// Returns the live record's remaining lifetime, or `None` when absent or expired.
	pub async fn lifetime(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<Option<KeyLifetime>, ParanoidError> {
		self.raw.lifetime(database, key).await
	}

	/// Updates `updated_at` on a live record without changing its ciphertext or expiration.
	pub async fn touch(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<(), ParanoidError> {
		self.raw.touch(database, key).await
	}

	/// Replaces a live record's expiration with `ttl` counted from the database clock.
	pub async fn set_ttl(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		ttl: Ttl,
	) -> Result<(), ParanoidError> {
		self.raw.set_ttl(database, key, ttl).await
	}

	/// Marks a live record expired at the current database clock.
	pub async fn expire(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<(), ParanoidError> {
		self.raw.expire(database, key).await
	}

	/// Examines up to the requested number of expired rows. A zero count
	/// can mean that all examined rows were locked. Use the installation
	/// cleanup cursor to continue past locked windows.
	pub async fn cleanup_expired(
		&self,
		database: impl Database<Write>,
		limit: NonZeroU32,
	) -> Result<u64, ParanoidError> {
		self.raw.cleanup_expired(database, limit).await
	}

	/// Reserves the first available candidate in byte order and encrypts the plaintext once for that key.
	pub async fn acquire_slot(
		&self,
		database: impl Database<Write>,
		selection: RawSlotSelectionRequest,
		plaintext: &[u8],
	) -> Result<RawSlotResult, ParanoidError> {
		self.raw
			.entries
			.acquire_slot(database, &selection, |key| {
				let encryption =
					PublishedItemEncryption::new(self.keyset, self.raw.namespace(), key)?;
				Ok((None, encryption.encrypt(plaintext)?))
			})
			.await
	}

	/// Locks `key`, decrypts its live value (if any), runs `decide_mutation_fn` once, and applies
	/// the chosen [`EncryptedRawMutation`].
	pub async fn mutate<C>(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		decide_mutation_fn: impl for<'current> FnOnce(
			DecryptedRawMutationCurrent<'current>,
		) -> Result<EncryptedRawMutation, C>,
	) -> Result<DecryptedRawMutationResult, TaskError<C>> {
		let encryption = PublishedItemEncryption::new(self.keyset, self.raw.namespace(), key)?;
		self.raw
			.entries
			.run_mutation(database, key, MissingKeyPolicy::Reserve, |slot| {
				let observed_at = slot.observed_at;
				let previous = slot
					.live_row()
					.map(|row| encryption.decrypt(&row.body))
					.transpose()?;
				let decision = decide_mutation_fn(DecryptedRawMutationCurrent::new(
					previous.as_ref(),
					observed_at,
				))
				.map_err(TaskError::callback)?;
				let mapped = encode_encrypted_mutation(&encryption, decision, None)?;
				let (write_op, result) = plan_raw_mutation(slot, mapped)?;
				Ok((
					write_op,
					DecryptedRawMutationResult::new(previous, observed_at, result.outcome),
				))
			})
			.await
	}

	/// Locks `key`, decrypts its live value, and runs `decide_mutation_fn` once, failing when the
	/// key is absent or expired.
	pub async fn mutate_live<C>(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		decide_mutation_fn: impl for<'current> FnOnce(
			DecryptedRawLiveMutationCurrent<'current>,
		) -> Result<EncryptedRawMutation, C>,
	) -> Result<DecryptedRawMutationResult, TaskError<C>> {
		let encryption = PublishedItemEncryption::new(self.keyset, self.raw.namespace(), key)?;
		self.raw
			.entries
			.run_mutation(database, key, MissingKeyPolicy::Observe, |slot| {
				let observed_at = slot.observed_at;
				let live_body =
					slot.live_row()
						.map(|row| row.body.as_slice())
						.ok_or_else(|| {
							ParanoidError::not_found("raw KV record is absent or expired")
						})?;
				let value = encryption.decrypt(live_body)?;
				let decision =
					decide_mutation_fn(DecryptedRawLiveMutationCurrent::new(&value, observed_at))
						.map_err(TaskError::callback)?;
				let mapped = encode_encrypted_mutation(&encryption, decision, None)?;
				let (write_op, result) = plan_raw_mutation(slot, mapped)?;
				Ok((
					write_op,
					DecryptedRawMutationResult::new(Some(value), observed_at, result.outcome),
				))
			})
			.await
	}

	/// Locks `key`, decrypts its live value or runs `initialize_value_fn` when absent or expired,
	/// then runs `decide_mutation_fn` once and applies the chosen mutation.
	pub async fn mutate_live_or_init<C>(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		initialize_value_fn: impl FnOnce(StateTimestampMicros) -> Result<(Vec<u8>, Ttl), C>,
		decide_mutation_fn: impl for<'current> FnOnce(
			DecryptedRawLiveMutationCurrent<'current>,
		) -> Result<EncryptedRawMutation, C>,
	) -> Result<DecryptedRawLiveOrInitMutationResult, TaskError<C>> {
		let encryption = PublishedItemEncryption::new(self.keyset, self.raw.namespace(), key)?;
		self.raw
			.entries
			.run_mutation(database, key, MissingKeyPolicy::Reserve, |slot| {
				let observed_at = slot.observed_at;
				let (value_seen, init_ttl) = match slot.live_row() {
					Some(row) => {
						let plaintext = encryption.decrypt(&row.body)?;
						(RawLiveOrInitValue::Existing { value: plaintext }, None)
					}
					None => {
						let (value, ttl) =
							initialize_value_fn(observed_at).map_err(TaskError::callback)?;
						(
							RawLiveOrInitValue::Initialized {
								value: SecretBytes::from_vec(value),
							},
							Some(ttl),
						)
					}
				};
				let seen_ref = match &value_seen {
					RawLiveOrInitValue::Existing { value }
					| RawLiveOrInitValue::Initialized { value } => value,
				};
				let decision =
					decide_mutation_fn(DecryptedRawLiveMutationCurrent::new(seen_ref, observed_at))
						.map_err(TaskError::callback)?;
				let initialized = init_ttl.map(|ttl| (seen_ref, ttl));
				let mapped = encode_encrypted_mutation(&encryption, decision, initialized)?;
				let (write_op, result) = plan_raw_mutation(slot, mapped)?;
				Ok((
					write_op,
					DecryptedRawLiveOrInitMutationResult::new(
						value_seen,
						observed_at,
						result.outcome,
					),
				))
			})
			.await
	}
}

impl fmt::Debug for PgEncryptedRaw<'_> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgEncryptedRaw")
			.field("is_core", &self.raw.is_core())
			.finish_non_exhaustive()
	}
}

fn encode_encrypted_mutation(
	encryption: &PublishedItemEncryption<'_>,
	mutation: EncryptedRawMutation,
	initialized: Option<(&SecretBytes, Ttl)>,
) -> Result<AtomicMutation, EncryptError> {
	Ok(match mutation {
		EncryptedRawMutation::KeepExisting => match initialized {
			Some((initial, ttl)) => AtomicMutation::SetBytes {
				value: encryption.encrypt(initial.expose_secret())?,
				ttl,
			},
			None => AtomicMutation::KeepExisting,
		},
		EncryptedRawMutation::SetBytes { value, ttl } => {
			let plaintext = SecretBytes::from_vec(value);
			AtomicMutation::SetBytes {
				value: encryption.encrypt(plaintext.expose_secret())?,
				ttl,
			}
		}
		EncryptedRawMutation::SetBytesPreservingExpiration { value } => {
			let plaintext = SecretBytes::from_vec(value);
			let ciphertext = encryption.encrypt(plaintext.expose_secret())?;
			match initialized {
				Some((_, ttl)) => AtomicMutation::SetBytes {
					value: ciphertext,
					ttl,
				},
				None => AtomicMutation::SetBytesPreservingExpiration { value: ciphertext },
			}
		}
		EncryptedRawMutation::Delete => AtomicMutation::Delete,
	})
}
