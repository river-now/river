//! Typed key-addressed document handle backed by `paranoid_kv`.

use std::error::Error as StdError;
use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;

use crate::db::{Database, Read, Write};
use crate::error::{ParanoidError, TaskError};
use crate::installation::context::RuntimeContext;
use crate::kv::Ttl;
use crate::kv::document::schema::{DocumentScope, DocumentWriter};
use crate::kv::document::state::{
	DocumentConditionalWriteResult, DocumentLiveMutationCurrent, DocumentLiveOrInitMutationResult,
	DocumentLiveOrInitValue, DocumentManyObservation, DocumentManyReadEntry,
	DocumentManyReadRequest, DocumentManyReadResult, DocumentManySetRequest,
	DocumentManyWriteResult, DocumentMutation, DocumentMutationCurrent, DocumentMutationOutcome,
	DocumentMutationResult, DocumentRead, DocumentSlotRequest, DocumentSlotResult,
};
use crate::kv::entries::{Entries, LockedWrite, MetadataOp, MissingKeyPolicy, StoredEntry};
use crate::kv::raw::model::types::{
	ConditionalRawWriteResult, RawSlotResult, RecordDeleteBatchRequest, RecordDeleteBatchResult,
	RecordKeyEntry, RecordKeySelection, RecordLiveCount, RecordPageOutcome, RecordPageRequest,
	RecordSelectionDeleteRequest, RecordSelectionDeleteResult,
};
use crate::kv::{RecordChange, RecordRevision, RecordSnapshot, RevisionOutcome};
use crate::records::{
	RecordHeaderObservation, RecordIdentity, RecordKey, RecordMetadata, StateTimestampMicros,
};

pub(crate) mod schema;
pub(crate) mod state;

/// Cheap, owned, `Clone` handle for key-addressed typed documents in one [`DocumentScope`] backed
/// by `paranoid_kv`.
pub struct PgDocument<T, C, Mode = DocumentWriter> {
	entries: Entries,
	scope: DocumentScope<T, C, Mode>,
}

impl<T, C, Mode: Copy> Clone for PgDocument<T, C, Mode> {
	fn clone(&self) -> Self {
		Self {
			entries: self.entries.clone(),
			scope: self.scope.clone(),
		}
	}
}

impl<T, C, Mode> fmt::Debug for PgDocument<T, C, Mode> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgDocument")
			.field("schema_identifier", &self.scope.schema_identifier())
			.finish_non_exhaustive()
	}
}

impl<T, C, Mode> PgDocument<T, C, Mode> {
	pub(crate) fn new(ctx: Arc<RuntimeContext>, scope: DocumentScope<T, C, Mode>) -> Self {
		let entries = Entries::document(ctx, scope.namespace().clone());
		Self { entries, scope }
	}

	/// Returns this handle's [`DocumentScope`].
	pub fn scope(&self) -> &DocumentScope<T, C, Mode> {
		&self.scope
	}

	// -----------------------------------------------------------------------
	// Codec-free reads
	// -----------------------------------------------------------------------

	/// Returns whether `key` holds a live document without reading or decoding its body.
	pub async fn exists(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<bool, ParanoidError> {
		self.entries.exists(database, key).await
	}

	/// Reads a document's metadata and the database clock without reading or decoding its body.
	pub async fn get_header(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<RecordHeaderObservation, ParanoidError> {
		self.entries.get_header(database, key).await
	}

	/// Counts live documents matching `selection` in one statement without decoding bodies.
	pub async fn count_live(
		&self,
		database: impl Database<Read>,
		selection: &RecordKeySelection,
	) -> Result<RecordLiveCount, ParanoidError> {
		self.entries.count_live(database, selection).await
	}

	/// Reads one page of document keys and metadata (without bodies) in bytewise key order. An empty page may have a continuation.
	pub async fn read_key_page(
		&self,
		database: impl Database<Read>,
		request: &RecordPageRequest,
	) -> Result<RecordPageOutcome<RecordKeyEntry>, ParanoidError> {
		self.entries.read_key_page(database, request).await
	}

	fn record_identity(&self, key: &RecordKey) -> RecordIdentity {
		RecordIdentity::new(self.scope.namespace().clone(), key.clone())
	}
}

impl<T, C> PgDocument<T, C> {
	/// Deletes `key` (whether live or expired) and returns whether a stored row was removed.
	pub async fn delete(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<bool, ParanoidError> {
		self.entries.delete(database, key).await
	}

	/// Updates `updated_at` on a live document without changing its stored body, schema version,
	/// or expiration.
	pub async fn touch(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<RecordMetadata, ParanoidError> {
		self.entries
			.update_metadata(database, key, MetadataOp::Touch)
			.await
	}

	/// Replaces a live document's expiration with `ttl` counted from PostgreSQL's database clock.
	pub async fn set_ttl(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		ttl: Ttl,
	) -> Result<RecordMetadata, ParanoidError> {
		self.entries
			.update_metadata(database, key, MetadataOp::SetTtl(ttl))
			.await
	}

	/// Marks a live document expired at PostgreSQL's database clock while keeping its stored row
	/// until cleanup or deletion removes it.
	pub async fn expire(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<RecordMetadata, ParanoidError> {
		self.entries
			.update_metadata(database, key, MetadataOp::Expire)
			.await
	}

	/// Examines up to the requested number of expired rows. A zero count
	/// can mean that all examined rows were locked. Use the installation
	/// cleanup cursor to continue past locked windows.
	pub async fn cleanup_expired(
		&self,
		database: impl Database<Write>,
		limit: NonZeroU32,
	) -> Result<u64, ParanoidError> {
		self.entries.cleanup_expired(database, limit).await
	}

	/// Examines one bounded window. Follow the next request even when the
	/// batch deletes nothing.
	pub async fn delete_batch(
		&self,
		database: impl Database<Write>,
		request: &RecordDeleteBatchRequest,
	) -> Result<RecordDeleteBatchResult, ParanoidError> {
		self.entries.delete_batch(database, request).await
	}

	/// Scans forward in one transaction. Locks accumulate until the transaction
	/// ends. Concurrent inserts behind the cursor can survive the scan.
	pub async fn delete_selection(
		&self,
		database: impl Database<Write>,
		request: &RecordSelectionDeleteRequest,
	) -> Result<RecordSelectionDeleteResult, ParanoidError> {
		self.entries.delete_selection(database, request).await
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
		self.entries
			.snapshot(database, key, |entry| self.decode_stored(key, None, entry))
			.await
	}

	/// Reads and decodes one live document, or returns `None` when absent or expired.
	pub async fn get(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<Option<DocumentRead<T>>, ParanoidError> {
		let stored = self.entries.get(database, key).await?;
		stored
			.map(|entry| self.decode_stored(key, None, entry))
			.transpose()
	}

	/// Reads and decodes every requested document in one set-based statement, returning entries in
	/// caller request order. An empty request performs no database work.
	pub async fn get_many(
		&self,
		database: impl Database<Read>,
		request: &DocumentManyReadRequest,
	) -> Result<DocumentManyReadResult<T>, ParanoidError> {
		if !self.entries.ctx.lifecycle.is_running() {
			return Err(ParanoidError::runtime_stopped());
		}
		if request.is_empty() {
			return Ok(DocumentManyReadResult::Empty);
		}
		let (rows, observed_at) = self.entries.get_many(database, request.keys()).await?;
		let mut entries = Vec::with_capacity(rows.len());
		for (index, (key, opt)) in request.keys().iter().cloned().zip(rows).enumerate() {
			let doc = opt
				.map(|entry| self.decode_stored(&key, Some(index), entry))
				.transpose()?;
			entries.push(DocumentManyReadEntry::new(key, doc));
		}
		Ok(DocumentManyReadResult::Observed(
			DocumentManyObservation::new(entries, observed_at),
		))
	}

	fn decode_stored(
		&self,
		key: &RecordKey,
		input_index: Option<usize>,
		entry: StoredEntry,
	) -> Result<DocumentRead<T>, ParanoidError> {
		let schema_version = entry.schema_version.ok_or_else(|| {
			ParanoidError::corrupt_record(
				Some(self.record_identity(key)),
				"document row missing schema_version",
			)
		})?;
		let version = u32::try_from(schema_version).map_err(|_| {
			ParanoidError::corrupt_record(
				Some(self.record_identity(key)),
				format!("document row has non-positive schema_version {schema_version}"),
			)
		})?;
		let value = self
			.scope
			.schema()
			.decode(version, &entry.body)
			.map_err(|error| {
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
		value: T,
		ttl: Ttl,
	) -> Result<DocumentMutationOutcome, ParanoidError> {
		let (schema_version, body) = self.encode_value(key, None, &value)?;
		let written = self
			.entries
			.set(database, key, Some(schema_version), &body, ttl)
			.await?;
		Ok(DocumentMutationOutcome::Written {
			metadata: written.metadata(),
		})
	}

	/// Encodes, round-trip validates, and stores `value` only when `key` is absent or expired at
	/// PostgreSQL's database clock. When a live document already exists, Paranoid returns
	/// [`DocumentConditionalWriteResult::Existing`] without decoding the existing row.
	pub async fn set_if_absent(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		value: T,
		ttl: Ttl,
	) -> Result<DocumentConditionalWriteResult, ParanoidError> {
		let (schema_version, body) = self.encode_value(key, None, &value)?;
		let result = self
			.entries
			.set_if_absent(database, key, Some(schema_version), &body, ttl)
			.await?;
		Ok(match result {
			ConditionalRawWriteResult::Created(written) => {
				DocumentConditionalWriteResult::Created {
					metadata: written.metadata(),
				}
			}
			ConditionalRawWriteResult::Existing { observed_at } => {
				DocumentConditionalWriteResult::Existing { observed_at }
			}
		})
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
				let mutation = decide_mutation_fn(DocumentMutationCurrent {
					live_document: live_doc.as_ref(),
					observed_at,
				})
				.map_err(TaskError::callback)?;
				let (previous_live_value, live_meta) = match live_doc {
					Some(read) => (Some(read.value), Some(read.metadata)),
					None => (None, None),
				};
				let (write_op, outcome) =
					self.plan_document_mutation(key, live_meta, observed_at, mutation)?;
				Ok((
					write_op,
					DocumentMutationResult {
						previous_live_value,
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
		request: DocumentManySetRequest<T>,
	) -> Result<DocumentManyWriteResult, ParanoidError> {
		if !self.entries.ctx.lifecycle.is_running() {
			return Err(ParanoidError::runtime_stopped());
		}
		if request.is_empty() {
			return Ok(DocumentManyWriteResult::Empty);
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
		Ok(DocumentManyWriteResult::Written {
			count,
			metadata: written.metadata(),
		})
	}

	/// Reserves the first available candidate in byte order and encodes the document once for that key.
	pub async fn acquire_slot(
		&self,
		database: impl Database<Write>,
		request: DocumentSlotRequest<'_, T>,
	) -> Result<DocumentSlotResult, ParanoidError> {
		let selection = request.selection();
		let value = request.value();
		let result = self
			.entries
			.acquire_slot(database, selection, |selected_key| {
				let (schema_version, body) =
					self.encode_value(selected_key, selection.input_index(selected_key), value)?;
				Ok((Some(schema_version), body))
			})
			.await?;
		Ok(match result {
			RawSlotResult::Empty => DocumentSlotResult::Empty,
			RawSlotResult::Unavailable { observed_at } => {
				DocumentSlotResult::Unavailable { observed_at }
			}
			RawSlotResult::Acquired { key, outcome } => DocumentSlotResult::Written {
				key,
				metadata: outcome.metadata(),
			},
		})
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
		self.scope.encode(value).map_err(|error| {
			ParanoidError::codec(error, Some(self.record_identity(key)), input_index, None)
		})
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
