//! Authenticated encrypted byte collections.

use primitives_rs::crypto::encryption::EncryptError;

use primitives_rs::secret_bytes::SecretBytes;

use crate::db::{Database, LockingTx, Read, Write};
use crate::error::{ParanoidError, TaskError};
use crate::kv::entries::MissingKeyPolicy;
use crate::kv::raw::model::encryption::{
	DecryptedRawLiveMutationCurrent, DecryptedRawLiveOrInitMutationResult,
	DecryptedRawMutationCurrent, DecryptedRawMutationResult, DecryptedRawValue,
	EncryptedRawMutation, RecordEncryption,
};
use crate::kv::raw::model::types::{
	ConditionalRecordWriteResult, RawLiveOrInitValue, RecordObservation, RecordSlotRequest,
	RecordSlotResult, RecordWriteResult,
};
use crate::kv::raw::plan_raw_mutation;
use crate::kv::{AtomicMutation, StateTimestampMicros, Ttl};
use crate::kv::{RecordChange, RecordRevision, RecordSnapshot, RevisionOutcome};
use crate::kv::{
	RecordManyObservation, RecordManyReadEntry, RecordManyReadRequest, RecordManyReadResult,
	RecordManySetRequest, RecordManyWriteResult, RecordPageOutcome, RecordPageRequest,
	RecordValuePageEntry,
};
use crate::records::RecordKey;

use crate::kv::PgEncryptedRaw;

impl PgEncryptedRaw {
	fn encryption(&self, key: &RecordKey) -> Result<RecordEncryption<'_>, ParanoidError> {
		RecordEncryption::raw(
			&self.kind.0,
			self.entries.ctx.installation_id,
			self.entries.native_collection(),
			key,
		)
	}

	/// Reads a live value for a later conditional write without retaining a lock.
	/// Revisions require V2 storage and completed backfill for core raw records.
	pub async fn get_with_revision(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<Option<RecordSnapshot<DecryptedRawValue>>, ParanoidError> {
		let pending = self.entries.pending_read();
		pending.finish(
			self.entries
				.snapshot(database, key, |entry| {
					let plaintext = self.encryption(key)?.decrypt(&entry.body)?;
					Ok(DecryptedRawValue::new(plaintext, entry.metadata))
				})
				.await,
		)
	}

	/// Reads and decrypts one live record's plaintext, returning `None` when absent or expired.
	pub async fn get_bytes(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<Option<SecretBytes>, ParanoidError> {
		let pending = self.entries.pending_read();
		let envelope = self
			.entries
			.get(database, key)
			.await?
			.map(|entry| entry.body);
		pending.finish(
			envelope
				.map(|bytes| {
					self.encryption(key)?
						.decrypt(&bytes)
						.map_err(ParanoidError::from)
				})
				.transpose(),
		)
	}

	/// Reads and decrypts one live record together with its metadata and database clock reading.
	pub async fn get_bytes_observation(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<RecordObservation<DecryptedRawValue>, ParanoidError> {
		let pending = self.entries.pending_read();
		let (value, observed_at) = self.entries.observe(database, key).await?;
		let decrypted = value.map(|row| self.decrypt_entry(key, row)).transpose()?;
		pending.finish(Ok(crate::kv::RecordObservation::new(
			decrypted,
			observed_at,
		)))
	}

	/// Reads one encrypted record and locks its row `FOR SHARE` until the transaction ends or
	/// rolls back past the read. This blocks updates and deletes. A missing row cannot be locked.
	pub async fn get_bytes_observation_with_lock(
		&self,
		tx: impl LockingTx<'_>,
		key: &RecordKey,
	) -> Result<RecordObservation<DecryptedRawValue>, ParanoidError> {
		let (entry, observed_at) = self.entries.observe_for_share(tx, key).await?;
		let value = entry.map(|row| self.decrypt_entry(key, row)).transpose()?;
		Ok(crate::kv::RecordObservation::new(value, observed_at))
	}

	fn decrypt_entry(
		&self,
		key: &RecordKey,
		row: crate::kv::entries::StoredEntry,
	) -> Result<DecryptedRawValue, ParanoidError> {
		Ok(DecryptedRawValue::new(
			self.encryption(key)?.decrypt(&row.body)?,
			row.metadata,
		))
	}

	/// Authenticates the whole result before returning any plaintext to the caller.
	pub async fn get_many(
		&self,
		database: impl Database<Read>,
		request: &RecordManyReadRequest,
	) -> Result<RecordManyReadResult<DecryptedRawValue>, ParanoidError> {
		let pending = self.entries.pending_read();
		let _work = self.entries.ctx.lifecycle.enter_database_work(&database)?;
		if request.is_empty() {
			return pending.finish(Ok(RecordManyReadResult::Empty));
		}
		let (rows, observed_at) = self.entries.get_many(database, request.keys()).await?;
		let mut entries = Vec::with_capacity(rows.len());
		for (key, row) in request.keys().iter().zip(rows) {
			let value = row
				.map(|entry| self.decrypt_entry(key, entry))
				.transpose()?;
			entries.push(RecordManyReadEntry::new(key.clone(), value));
		}
		pending.finish(Ok(RecordManyReadResult::Observed(
			RecordManyObservation::new(entries, observed_at),
		)))
	}

	/// Encrypts all values before the first write and stores them at one database time.
	pub async fn set_many(
		&self,
		database: impl Database<Write>,
		request: RecordManySetRequest<&[u8]>,
	) -> Result<RecordManyWriteResult, ParanoidError> {
		let _work = self.entries.ctx.lifecycle.enter_database_work(&database)?;
		if request.is_empty() {
			return Ok(RecordManyWriteResult::Empty);
		}
		let (keys, values, ttl) = request.into_parts();
		let mut bodies = Vec::with_capacity(keys.len());
		for (key, value) in keys.iter().zip(values) {
			bodies.push(self.encryption(key)?.encrypt(value)?);
		}
		let outcome = self
			.entries
			.set_many(database, &keys, None, &bodies, ttl)
			.await?;
		Ok(RecordManyWriteResult::Written {
			count: keys.len(),
			outcome,
		})
	}

	/// Authenticates every returned record. The byte limit covers keys and ciphertext.
	pub async fn read_page(
		&self,
		database: impl Database<Read>,
		request: &RecordPageRequest,
	) -> Result<RecordPageOutcome<RecordValuePageEntry<DecryptedRawValue>>, ParanoidError> {
		let pending = self.entries.pending_read();
		pending.finish(
			self.entries
				.read_values(database, request, |key, entry| {
					let value = self.decrypt_entry(&key, entry)?;
					Ok(RecordValuePageEntry { key, value })
				})
				.await,
		)
	}

	/// Applies a change to the revision's key only if it remains live and unchanged.
	/// A conflict leaves other writes in the caller's transaction intact.
	pub async fn apply_if_current(
		&self,
		database: impl Database<Write>,
		revision: &RecordRevision<DecryptedRawValue>,
		change: RecordChange<&[u8]>,
	) -> Result<RevisionOutcome<DecryptedRawValue>, ParanoidError> {
		self.entries
			.apply_if_current(database, revision, change, |value| {
				Ok((None, self.encryption(revision.key())?.encrypt(value)?))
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
	) -> Result<RecordWriteResult, ParanoidError> {
		let envelope = self.encryption(key)?.encrypt(plaintext)?;
		self.entries.set(database, key, None, &envelope, ttl).await
	}

	/// Encrypts `plaintext` for `key` and stores it only when `key` is absent or expired.
	pub async fn set_bytes_if_absent(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		plaintext: &[u8],
		ttl: Ttl,
	) -> Result<ConditionalRecordWriteResult, ParanoidError> {
		let envelope = self.encryption(key)?.encrypt(plaintext)?;
		self.entries
			.set_if_absent(database, key, None, &envelope, ttl)
			.await
	}

	/// Reserves the first available candidate in byte order and encrypts the plaintext once for that key.
	pub async fn acquire_slot(
		&self,
		database: impl Database<Write>,
		request: RecordSlotRequest<&[u8]>,
	) -> Result<RecordSlotResult, ParanoidError> {
		let (selection, plaintext) = request.into_parts();
		self.entries
			.acquire_slot(database, &selection, |key| {
				let encryption = self.encryption(key)?;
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
		let encryption = self.encryption(key)?;
		self.entries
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
		let encryption = self.encryption(key)?;
		self.entries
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
		let encryption = self.encryption(key)?;
		self.entries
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

fn encode_encrypted_mutation(
	encryption: &RecordEncryption<'_>,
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
