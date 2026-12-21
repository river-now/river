//! Typed key-addressed document handle backed by `paranoid_kv`.

use std::error::Error as StdError;
use std::fmt;

use std::sync::Arc;

use crate::db::{Database, LockingTx, Read, Write};
use crate::error::{ParanoidError, TaskError};

use crate::kv::RecordValuePageEntry;
use crate::kv::Ttl;
use crate::kv::document::schema::{DocumentCodec, DocumentWriter};
use crate::kv::document::state::{
	DocumentLiveMutationCurrent, DocumentLiveOrInitMutationResult, DocumentLiveOrInitValue,
	DocumentMutation, DocumentMutationCurrent, DocumentMutationOutcome, DocumentMutationResult,
	DocumentRead,
};
use crate::kv::entries::{Entries, LockedWrite, MissingKeyPolicy, StoredEntry};
use crate::kv::raw::model::encryption::RecordEncryption;
use crate::kv::raw::model::types::{
	ConditionalRecordWriteResult, RecordPageOutcome, RecordPageRequest, RecordSlotResult,
};
use crate::kv::{RecordChange, RecordRevision, RecordSnapshot, RevisionOutcome};
use crate::kv::{
	RecordManyObservation, RecordManyReadEntry, RecordManyReadRequest, RecordManyReadResult,
	RecordManySetRequest, RecordManyWriteResult, RecordObservation, RecordSlotRequest,
	RecordWriteResult,
};
use crate::records::{RecordIdentity, RecordKey, RecordMetadata, StateTimestampMicros};
use primitives_rs::crypto::keysets::Keyset;
use primitives_rs::secret_bytes::SecretBytes;

pub(crate) mod lookup;
pub(super) mod representation;
pub(crate) mod schema;
pub(crate) mod state;

/// Cheap, owned, `Clone` handle for key-addressed typed documents in one [`DocumentCodec`] backed
/// by `paranoid_kv`.
pub struct PgDocument<T, C, Mode = DocumentWriter> {
	entries: Entries,
	keyset: Option<Arc<Keyset>>,
	codec: DocumentCodec<T, C, Mode>,
}

impl<T, C, Mode: Copy> Clone for PgDocument<T, C, Mode> {
	fn clone(&self) -> Self {
		Self {
			entries: self.entries.clone(),
			keyset: self.keyset.clone(),
			codec: self.codec.clone(),
		}
	}
}

impl<T, C, Mode> fmt::Debug for PgDocument<T, C, Mode> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgDocument")
			.field("schema_identifier", &self.codec.schema_identifier())
			.finish_non_exhaustive()
	}
}

impl<T, C, Mode> PgDocument<T, C, Mode> {
	pub(super) fn new(
		entries: Entries,
		codec: DocumentCodec<T, C, Mode>,
		keyset: Option<Arc<Keyset>>,
	) -> Self {
		Self {
			entries,
			codec,
			keyset,
		}
	}

	/// Returns the namespace containing these documents.
	pub fn namespace(&self) -> &crate::kv::RecordNamespace {
		self.entries.namespace()
	}

	/// Returns this handle's [`DocumentCodec`].
	pub fn codec(&self) -> &DocumentCodec<T, C, Mode> {
		&self.codec
	}

	fn record_identity(&self, key: &RecordKey) -> RecordIdentity {
		RecordIdentity::new(self.namespace().clone(), key.clone())
	}
}

impl<T, C, Mode> PgDocument<T, C, Mode>
where
	C: StdError + Send + Sync + 'static,
{
	// -----------------------------------------------------------------------
	// Codec-backed point reads and writes
	// -----------------------------------------------------------------------

	/// Reads a live value for a later conditional write without retaining a lock.
	/// Document revisions become available at V2 cutover.
	pub async fn get_with_revision(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<Option<RecordSnapshot<DocumentRead<T>>>, ParanoidError> {
		let pending = self.entries.pending_read();
		pending.finish(
			self.entries
				.snapshot(database, key, |entry| self.decode_stored(key, None, entry))
				.await,
		)
	}

	/// Reads and decodes one live document, or returns `None` when absent or expired.
	pub async fn get(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<Option<DocumentRead<T>>, ParanoidError> {
		let pending = self.entries.pending_read();
		let stored = self.entries.get(database, key).await?;
		pending.finish(
			stored
				.map(|entry| self.decode_stored(key, None, entry))
				.transpose(),
		)
	}

	/// Reads a live document with the statement's database time, including on a miss.
	pub async fn get_observation(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<RecordObservation<DocumentRead<T>>, ParanoidError> {
		let pending = self.entries.pending_read();
		let (entry, observed_at) = self.entries.observe(database, key).await?;
		pending.finish(self.observation(key, entry, observed_at))
	}

	/// Reads one document and locks its row `FOR SHARE` until the transaction ends or rolls
	/// back past the read. This blocks updates and deletes. A missing row cannot be locked.
	pub async fn get_observation_with_lock(
		&self,
		tx: impl LockingTx<'_>,
		key: &RecordKey,
	) -> Result<RecordObservation<DocumentRead<T>>, ParanoidError> {
		let (entry, observed_at) = self.entries.observe_for_share(tx, key).await?;
		self.observation(key, entry, observed_at)
	}

	fn observation(
		&self,
		key: &RecordKey,
		entry: Option<StoredEntry>,
		observed_at: StateTimestampMicros,
	) -> Result<RecordObservation<DocumentRead<T>>, ParanoidError> {
		let live = entry
			.filter(|entry| entry.metadata.is_live_at(observed_at))
			.map(|entry| self.decode_stored(key, None, entry))
			.transpose()?;
		Ok(RecordObservation::new(live, observed_at))
	}

	/// Reads a page in bytewise key order. The byte limit covers stored keys and bodies.
	pub async fn read_page(
		&self,
		database: impl Database<Read>,
		request: &RecordPageRequest,
	) -> Result<RecordPageOutcome<RecordValuePageEntry<DocumentRead<T>>>, ParanoidError> {
		let pending = self.entries.pending_read();
		pending.finish(
			self.entries
				.read_values(database, request, |key, entry| {
					let value = self.decode_stored(&key, None, entry)?;
					Ok(RecordValuePageEntry { key, value })
				})
				.await,
		)
	}

	/// Reads and decodes every requested document in one set-based statement, returning entries in
	/// caller request order. An empty request performs no database work.
	pub async fn get_many(
		&self,
		database: impl Database<Read>,
		request: &RecordManyReadRequest,
	) -> Result<RecordManyReadResult<DocumentRead<T>>, ParanoidError> {
		let pending = self.entries.pending_read();
		let _work = self.entries.ctx.lifecycle.enter_database_work(&database)?;
		if request.is_empty() {
			return pending.finish(Ok(RecordManyReadResult::Empty));
		}
		let (rows, observed_at) = self.entries.get_many(database, request.keys()).await?;
		let mut entries = Vec::with_capacity(rows.len());
		for (index, (key, opt)) in request.keys().iter().cloned().zip(rows).enumerate() {
			let doc = opt
				.map(|entry| self.decode_stored(&key, Some(index), entry))
				.transpose()?;
			entries.push(RecordManyReadEntry::new(key, doc));
		}
		pending.finish(Ok(RecordManyReadResult::Observed(
			RecordManyObservation::new(entries, observed_at),
		)))
	}

	fn decode_stored(
		&self,
		key: &RecordKey,
		input_index: Option<usize>,
		entry: StoredEntry,
	) -> Result<DocumentRead<T>, ParanoidError> {
		let document = representation::Representation::parse(&self.entries, key, &entry)?;
		let version = document.version.cast_unsigned();
		let plaintext = document.open(&self.entries, key, self.keyset.as_deref())?;
		let body = plaintext
			.as_ref()
			.map_or(document.payload, SecretBytes::expose_secret);
		if document.identifier != self.codec.schema_identifier() {
			return Err(ParanoidError::codec(
				crate::kv::StateSchemaError::<C>::WrongSchema {
					expected: self.codec.schema_identifier(),
				},
				Some(self.record_identity(key)),
				input_index,
				None,
			));
		}
		let schema = self.codec.schema();
		if schema
			.capabilities()
			.representation(version)
			.is_some_and(|cap| {
				crate::records::state_schema::format_code(cap.format) != document.format
			}) {
			return Err(ParanoidError::corrupt_record(
				Some(self.record_identity(key)),
				"document format disagrees with the registered version",
			));
		}
		let value = self.codec.schema().decode(version, body).map_err(|error| {
			ParanoidError::codec(error, Some(self.record_identity(key)), input_index, None)
		})?;
		Ok(DocumentRead {
			schema_version: version,
			value,
			metadata: entry.metadata,
		})
	}
}

impl<T, C> PgDocument<T, C>
where
	C: StdError + Send + Sync + 'static,
{
	/// Applies a change to the revision's key only if it remains live and unchanged.
	/// A conflict leaves other writes in the caller's transaction intact.
	pub async fn apply_if_current(
		&self,
		database: impl Database<Write>,
		revision: &RecordRevision<DocumentRead<T>>,
		change: RecordChange<T>,
	) -> Result<RevisionOutcome<DocumentRead<T>>, ParanoidError> {
		self.entries
			.apply_if_current(database, revision, change, |value| {
				self.encode_value(revision.key(), None, &value)
					.map(|(version, body)| (Some(version), body))
			})
			.await
	}

	/// Encodes, round-trip validates, and stores `value` for `key` with expiration counted from
	/// PostgreSQL's database clock.
	pub async fn set(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		value: impl std::borrow::Borrow<T>,
		ttl: Ttl,
	) -> Result<RecordWriteResult, ParanoidError> {
		let (schema_version, body) = self.encode_value(key, None, value.borrow())?;
		self.entries
			.set(database, key, Some(schema_version), &body, ttl)
			.await
	}

	/// Encodes, round-trip validates, and stores `value` only when `key` is absent or expired at
	/// PostgreSQL's database clock. When a live document already exists, Paranoid returns
	/// [`ConditionalRecordWriteResult::Existing`] without decoding the existing row.
	pub async fn set_if_absent(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		value: impl std::borrow::Borrow<T>,
		ttl: Ttl,
	) -> Result<ConditionalRecordWriteResult, ParanoidError> {
		let (schema_version, body) = self.encode_value(key, None, value.borrow())?;
		self.entries
			.set_if_absent(database, key, Some(schema_version), &body, ttl)
			.await
	}

	// -----------------------------------------------------------------------
	// Atomic mutations
	// -----------------------------------------------------------------------

	/// Locks `key`, decodes any live document, runs `decide_mutation_fn` once, and applies the
	/// resulting [`DocumentMutation`].
	///
	/// For an existing native record, [`DocumentMutation::KeepExisting`] takes one
	/// locking SELECT after transaction admission. PostgreSQL can still write to the
	/// WAL when it locks the row. For a missing key, Paranoid reserves a temporary
	/// expired row to serialize concurrent mutations.
	pub async fn mutate<F>(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		decide_mutation_fn: impl for<'a> FnOnce(
			DocumentMutationCurrent<'a, T>,
		) -> Result<DocumentMutation<T>, F>,
	) -> Result<DocumentMutationResult<T>, TaskError<F>> {
		let (previous_live_value, outcome) = self
			.mutate_owned(database, key, |current| {
				let mutation = decide_mutation_fn(DocumentMutationCurrent {
					live_document: current.value(),
					observed_at: current.observed_at(),
				})?;
				Ok((mutation, current.into_parts().0.map(|read| read.value)))
			})
			.await?;
		Ok(DocumentMutationResult {
			previous_live_value,
			outcome,
		})
	}

	/// Passes ownership of the locked live document to the decision. The decision
	/// can reuse its buffers and return an application result alongside the write.
	pub async fn mutate_owned<F, R>(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		decide_fn: impl FnOnce(
			RecordObservation<DocumentRead<T>>,
		) -> Result<(DocumentMutation<T>, R), F>,
	) -> Result<(R, DocumentMutationOutcome), TaskError<F>> {
		self.entries
			.run_mutation(database, key, MissingKeyPolicy::Reserve, |slot| {
				let current = self.observation(key, slot.row, slot.observed_at)?;
				let metadata = current.value().map(|read| read.metadata);
				let (mutation, result) = decide_fn(current).map_err(TaskError::callback)?;
				let (write, outcome) =
					self.plan_document_mutation(key, metadata, slot.observed_at, mutation)?;
				Ok((write, (result, outcome)))
			})
			.await
	}

	/// Locks and changes a live document. Returns a not-found error without
	/// invoking the callback when the document is absent or expired.
	pub async fn mutate_live<F>(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		decide_fn: impl FnOnce(&DocumentRead<T>, StateTimestampMicros) -> Result<DocumentMutation<T>, F>,
	) -> Result<DocumentMutationResult<T>, TaskError<F>> {
		self.entries
			.run_mutation(database, key, MissingKeyPolicy::Observe, |slot| {
				let current = self
					.observation(key, slot.row, slot.observed_at)?
					.into_parts()
					.0
					.ok_or_else(|| ParanoidError::not_found("document is absent or expired"))?;
				let mutation =
					decide_fn(&current, slot.observed_at).map_err(TaskError::callback)?;
				let (write, outcome) = self.plan_document_mutation(
					key,
					Some(current.metadata),
					slot.observed_at,
					mutation,
				)?;
				Ok((
					write,
					DocumentMutationResult {
						previous_live_value: Some(current.value),
						outcome,
					},
				))
			})
			.await
	}

	/// Locks `key`, runs `initialize_value_fn` if no live document exists, then runs
	/// `decide_mutation_fn` once and applies the resulting [`DocumentMutation`].
	pub async fn mutate_live_or_init<F>(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		initialize_value_fn: impl FnOnce(StateTimestampMicros) -> Result<(T, Ttl), F>,
		decide_mutation_fn: impl for<'a> FnOnce(
			DocumentLiveMutationCurrent<'a, T>,
		) -> Result<DocumentMutation<T>, F>,
	) -> Result<DocumentLiveOrInitMutationResult<T>, TaskError<F>> {
		self.entries
			.run_mutation(database, key, MissingKeyPolicy::Reserve, |slot| {
				let observed_at = slot.observed_at;
				let live_doc = match slot.row {
					Some(entry) if entry.metadata.is_live_at(observed_at) => {
						let read = self.decode_stored(key, None, entry)?;
						Some(read)
					}
					_ => None,
				};
				match live_doc {
					Some(read) => {
						let mutation = decide_mutation_fn(DocumentLiveMutationCurrent {
							value: DocumentLiveOrInitValue::Existing {
								value: &read.value,
								metadata: read.metadata,
							},
							observed_at,
						})
						.map_err(TaskError::callback)?;
						let (write_op, outcome) = self.plan_document_mutation(
							key,
							Some(read.metadata),
							observed_at,
							mutation,
						)?;
						Ok((
							write_op,
							DocumentLiveOrInitMutationResult {
								value_seen: DocumentLiveOrInitValue::Existing {
									value: read.value,
									metadata: read.metadata,
								},
								outcome,
							},
						))
					}
					None => {
						let (init_value, init_ttl) =
							initialize_value_fn(observed_at).map_err(TaskError::callback)?;
						let decision = decide_mutation_fn(DocumentLiveMutationCurrent {
							value: DocumentLiveOrInitValue::Initialized { value: &init_value },
							observed_at,
						})
						.map_err(TaskError::callback)?;
						let (write_op, outcome) = match decision {
							DocumentMutation::KeepExisting => {
								self.plan_document_write(key, &init_value, init_ttl, observed_at)?
							}
							DocumentMutation::SetValuePreservingExpiration { value } => {
								self.plan_document_write(key, &value, init_ttl, observed_at)?
							}
							DocumentMutation::SetValue { value, ttl } => {
								self.plan_document_write(key, &value, ttl, observed_at)?
							}
							DocumentMutation::Delete => {
								(LockedWrite::Delete, DocumentMutationOutcome::Deleted)
							}
						};
						Ok((
							write_op,
							DocumentLiveOrInitMutationResult {
								value_seen: DocumentLiveOrInitValue::Initialized {
									value: init_value,
								},
								outcome,
							},
						))
					}
				}
			})
			.await
	}

	// -----------------------------------------------------------------------
	// Codec-backed batch and slot operations
	// -----------------------------------------------------------------------

	/// Encodes, round-trip validates, and stores every entry in one set-based statement sharing
	/// one database clock reading and TTL. An empty request performs no database work.
	pub async fn set_many(
		&self,
		database: impl Database<Write>,
		request: RecordManySetRequest<T>,
	) -> Result<RecordManyWriteResult, ParanoidError> {
		let _work = self.entries.ctx.lifecycle.enter_database_work(&database)?;
		if request.is_empty() {
			return Ok(RecordManyWriteResult::Empty);
		}
		let (keys, values, ttl) = request.into_parts();
		let mut bodies = Vec::with_capacity(keys.len());
		let mut schema_version = None;
		for (index, (key, value)) in keys.iter().zip(&values).enumerate() {
			let (item_schema_version, body) = self.encode_value(key, Some(index), value)?;
			schema_version = Some(item_schema_version);
			bodies.push(body);
		}
		let count = keys.len();
		let written = self
			.entries
			.set_many(database, &keys, schema_version, &bodies, ttl)
			.await?;
		Ok(RecordManyWriteResult::Written {
			count,
			outcome: written,
		})
	}

	/// Reserves the first available candidate in byte order and encodes the document once for that key.
	pub async fn acquire_slot(
		&self,
		database: impl Database<Write>,
		request: RecordSlotRequest<&T>,
	) -> Result<RecordSlotResult, ParanoidError> {
		let (selection, value) = request.into_parts();
		self.entries
			.acquire_slot(database, &selection, |selected_key| {
				let (version, body) =
					self.encode_value(selected_key, selection.input_index(selected_key), value)?;
				Ok((Some(version), body))
			})
			.await
	}

	// -----------------------------------------------------------------------
	// Internal codec helpers
	// -----------------------------------------------------------------------

	fn encode_value(
		&self,
		key: &RecordKey,
		input_index: Option<usize>,
		value: &T,
	) -> Result<(i32, Vec<u8>), ParanoidError> {
		let (version, body) = self.codec.encode(value).map_err(|error| {
			ParanoidError::codec(error, Some(self.record_identity(key)), input_index, None)
		})?;
		let format = self
			.codec
			.schema()
			.capabilities()
			.representation(version.cast_unsigned())
			.expect("validated writer")
			.format;
		let mut stored = representation::header(self.codec.schema_identifier(), format)?;
		if let Some(keyset) = &self.keyset {
			let cipher = RecordEncryption::document(
				keyset,
				self.entries.ctx.installation_id,
				self.entries.native_collection(),
				key,
				&stored,
				version,
			)?;
			stored.extend_from_slice(&cipher.encrypt(body.expose_secret())?);
		} else {
			stored.extend_from_slice(body.expose_secret());
		}
		Ok((version, stored))
	}

	fn plan_document_mutation(
		&self,
		key: &RecordKey,
		live_meta: Option<RecordMetadata>,
		observed_at: StateTimestampMicros,
		mutation: DocumentMutation<T>,
	) -> Result<(LockedWrite, DocumentMutationOutcome), ParanoidError> {
		match mutation {
			DocumentMutation::KeepExisting => {
				Ok((LockedWrite::KeepExisting, DocumentMutationOutcome::Kept))
			}
			DocumentMutation::Delete => Ok((LockedWrite::Delete, DocumentMutationOutcome::Deleted)),
			DocumentMutation::SetValue { value, ttl } => {
				self.plan_document_write(key, &value, ttl, observed_at)
			}
			DocumentMutation::SetValuePreservingExpiration { value } => {
				let Some(meta) = live_meta else {
					return Err(ParanoidError::not_found("document is absent or expired"));
				};
				let (schema_version, body) = self.encode_value(key, None, &value)?;
				let metadata = RecordMetadata {
					expires_at: meta.expires_at,
					updated_at: observed_at,
				};
				Ok((
					LockedWrite::Set {
						schema_version: Some(schema_version),
						body,
						metadata,
					},
					DocumentMutationOutcome::Written { metadata },
				))
			}
		}
	}

	fn plan_document_write(
		&self,
		key: &RecordKey,
		value: &T,
		ttl: Ttl,
		observed_at: StateTimestampMicros,
	) -> Result<(LockedWrite, DocumentMutationOutcome), ParanoidError> {
		let expires_at = ttl.expiration_at(observed_at).map_err(|_| {
			ParanoidError::overflow("document expiration exceeds the signed timestamp domain")
		})?;
		let (schema_version, body) = self.encode_value(key, None, value)?;
		let metadata = RecordMetadata {
			expires_at,
			updated_at: observed_at,
		};
		Ok((
			LockedWrite::Set {
				schema_version: Some(schema_version),
				body,
				metadata,
			},
			DocumentMutationOutcome::Written { metadata },
		))
	}
}
