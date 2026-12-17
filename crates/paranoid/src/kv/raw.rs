//! Raw byte key-value handle backed by `paranoid_kv`.

use crate::db::{Database, Read, Tx, Write};
use crate::error::{ParanoidError, TaskError};

use crate::kv::entries::{LockedEntry, LockedWrite, MissingKeyPolicy};

use crate::kv::raw::model::types::{
	ConditionalRecordWriteResult, ObservedRawValue, RawLiveOrInitMutationResult,
	RawLiveOrInitValue, RecordManyObservation, RecordManyReadEntry, RecordManyReadRequest,
	RecordManyReadResult, RecordManySetRequest, RecordManyWriteResult, RecordObservation,
	RecordPageOutcome, RecordPageRequest, RecordSlotRequest, RecordSlotResult,
	RecordValuePageEntry, RecordWriteResult,
};
use crate::kv::{
	AtomicLiveMutationCurrent, AtomicMutation, AtomicMutationCurrent, AtomicMutationOutcome,
	AtomicMutationResult, Ttl,
};
use crate::kv::{RecordChange, RecordRevision, RecordSnapshot, RevisionOutcome};
use crate::records::{RecordKey, RecordMetadata, StateTimestampMicros};

pub(crate) mod encrypted;
pub(crate) mod model;

use crate::kv::PgRaw;

impl PgRaw {
	// -----------------------------------------------------------------------
	// Point reads
	// -----------------------------------------------------------------------

	/// Reads a live value for a later conditional write without retaining a lock.
	/// Revisions require V2 storage and completed backfill for core raw records.
	pub async fn get_with_revision(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<Option<RecordSnapshot<ObservedRawValue>>, ParanoidError> {
		let pending = self.entries.pending_read();
		pending.finish(
			self.entries
				.snapshot(database, key, |entry| {
					Ok(ObservedRawValue::new(entry.body, entry.metadata))
				})
				.await,
		)
	}

	/// Reads one record's live bytes, or returns `None` when the key is absent or expired.
	pub async fn get_bytes(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<Option<Vec<u8>>, ParanoidError> {
		let pending = self.entries.pending_read();
		pending.finish(
			self.entries
				.get(database, key)
				.await
				.map(|opt| opt.map(|entry| entry.body)),
		)
	}

	/// Reads one record's live value, metadata, and the statement's database clock reading.
	pub async fn get_bytes_observation(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<RecordObservation<ObservedRawValue>, ParanoidError> {
		let pending = self.entries.pending_read();
		pending.finish(
			self.entries
				.observe(database, key)
				.await
				.map(|(opt, observed_at)| {
					RecordObservation::new(
						opt.map(|entry| ObservedRawValue::new(entry.body, entry.metadata)),
						observed_at,
					)
				}),
		)
	}

	/// Reads one record while retaining a PostgreSQL `FOR SHARE` row lock until the transaction
	/// ends, blocking concurrent updates and deletes while permitting concurrent shared reads.
	pub async fn get_bytes_observation_with_lock(
		&self,
		tx: &mut Tx<'_, Write>,
		key: &RecordKey,
	) -> Result<RecordObservation<ObservedRawValue>, ParanoidError> {
		self.entries
			.observe_for_share(tx, key)
			.await
			.map(|(opt, observed_at)| {
				RecordObservation::new(
					opt.map(|entry| ObservedRawValue::new(entry.body, entry.metadata)),
					observed_at,
				)
			})
	}

	// -----------------------------------------------------------------------
	// Point writes and metadata updates
	// -----------------------------------------------------------------------

	/// Applies a change to the revision's key only if it remains live and unchanged.
	/// A conflict leaves other writes in the caller's transaction intact.
	pub async fn apply_if_current(
		&self,
		database: impl Database<Write>,
		revision: &RecordRevision<ObservedRawValue>,
		change: RecordChange<Vec<u8>>,
	) -> Result<RevisionOutcome<ObservedRawValue>, ParanoidError> {
		self.entries
			.apply_if_current(database, revision, change, |value| Ok((None, value)))
			.await
	}

	/// Replaces or inserts `value` for `key` with expiration computed from the database clock.
	pub async fn set_bytes(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		value: Vec<u8>,
		ttl: Ttl,
	) -> Result<RecordWriteResult, ParanoidError> {
		self.entries.set(database, key, None, &value, ttl).await
	}

	/// Inserts `value` only when `key` is absent or expired at the database clock.
	pub async fn set_bytes_if_absent(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		value: Vec<u8>,
		ttl: Ttl,
	) -> Result<ConditionalRecordWriteResult, ParanoidError> {
		self.entries
			.set_if_absent(database, key, None, &value, ttl)
			.await
	}

	// -----------------------------------------------------------------------
	// Atomic mutations
	// -----------------------------------------------------------------------

	/// Locks `key`, runs `decide_mutation_fn` once with its live bytes (if any), and applies the
	/// resulting [`AtomicMutation`].
	///
	/// For an existing native record, [`AtomicMutation::KeepExisting`] takes one
	/// locking SELECT after transaction admission. PostgreSQL can still write to the
	/// WAL when it locks the row. For a missing key, Paranoid reserves a temporary
	/// expired row to serialize concurrent mutations.
	pub async fn mutate<C>(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		decide_mutation_fn: impl for<'current> FnOnce(
			AtomicMutationCurrent<'current>,
		) -> Result<AtomicMutation, C>,
	) -> Result<AtomicMutationResult, TaskError<C>> {
		self.entries
			.run_mutation(database, key, MissingKeyPolicy::Reserve, |slot| {
				let mutation = decide_mutation_fn(AtomicMutationCurrent::new(
					slot.live_row().map(|row| row.body.as_slice()),
					slot.observed_at,
				))
				.map_err(TaskError::callback)?;
				plan_raw_mutation(slot, mutation).map_err(TaskError::from)
			})
			.await
	}

	/// Locks `key` and runs `decide_mutation_fn` once on its live bytes, failing with
	/// [`ParanoidErrorKind::NotFound`](crate::ParanoidErrorKind::NotFound) when absent or expired.
	pub async fn mutate_live<C>(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		decide_mutation_fn: impl for<'current> FnOnce(
			AtomicLiveMutationCurrent<'current>,
		) -> Result<AtomicMutation, C>,
	) -> Result<AtomicMutationResult, TaskError<C>> {
		self.entries
			.run_mutation(database, key, MissingKeyPolicy::Observe, |slot| {
				let live_body =
					slot.live_row()
						.map(|row| row.body.as_slice())
						.ok_or_else(|| {
							ParanoidError::not_found("raw KV record is absent or expired")
						})?;
				let mutation =
					decide_mutation_fn(AtomicLiveMutationCurrent::new(live_body, slot.observed_at))
						.map_err(TaskError::callback)?;
				plan_raw_mutation(slot, mutation).map_err(TaskError::from)
			})
			.await
	}

	/// Locks `key`, runs `initialize_value_fn` if no live value exists, then runs
	/// `decide_mutation_fn` once and applies the resulting mutation.
	pub async fn mutate_live_or_init<C>(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		initialize_value_fn: impl FnOnce(StateTimestampMicros) -> Result<(Vec<u8>, Ttl), C>,
		decide_mutation_fn: impl for<'current> FnOnce(
			AtomicLiveMutationCurrent<'current>,
		) -> Result<AtomicMutation, C>,
	) -> Result<RawLiveOrInitMutationResult, TaskError<C>> {
		self.entries
			.run_mutation(database, key, MissingKeyPolicy::Reserve, |slot| {
				let observed_at = slot.observed_at;
				if let Some(live_row) = slot.live_row() {
					let mutation = decide_mutation_fn(AtomicLiveMutationCurrent::new(
						live_row.body.as_slice(),
						observed_at,
					))
					.map_err(TaskError::callback)?;
					let (write_op, result) = plan_raw_mutation(slot, mutation)?;
					Ok((
						write_op,
						RawLiveOrInitMutationResult {
							value_seen: RawLiveOrInitValue::Existing {
								value: result
									.previous_live_value
									.expect("live value existed before mutation"),
							},
							outcome: result.outcome,
						},
					))
				} else {
					let (initial_value, initial_ttl) =
						initialize_value_fn(observed_at).map_err(TaskError::callback)?;
					let decision = decide_mutation_fn(AtomicLiveMutationCurrent::new(
						&initial_value,
						observed_at,
					))
					.map_err(TaskError::callback)?;
					let mutation = match decision {
						AtomicMutation::KeepExisting => AtomicMutation::SetBytes {
							value: initial_value.clone(),
							ttl: initial_ttl,
						},
						AtomicMutation::SetBytesPreservingExpiration { value } => {
							AtomicMutation::SetBytes {
								value,
								ttl: initial_ttl,
							}
						}
						other => other,
					};
					let (write_op, result) = plan_raw_mutation(slot, mutation)?;
					Ok((
						write_op,
						RawLiveOrInitMutationResult {
							value_seen: RawLiveOrInitValue::Initialized {
								value: initial_value,
							},
							outcome: result.outcome,
						},
					))
				}
			})
			.await
	}

	// -----------------------------------------------------------------------
	// Batch, paged, slot, and cleanup operations
	// -----------------------------------------------------------------------

	/// Reads every requested key in one set-based statement, returning entries in caller request
	/// order. An empty request performs no database work.
	pub async fn get_many(
		&self,
		database: impl Database<Read>,
		request: &RecordManyReadRequest,
	) -> Result<RecordManyReadResult<ObservedRawValue>, ParanoidError> {
		let pending = self.entries.pending_read();
		if !self.entries.ctx.lifecycle.is_running() {
			return Err(ParanoidError::runtime_stopped());
		}
		if request.is_empty() {
			return pending.finish(Ok(RecordManyReadResult::Empty));
		}
		let (rows, observed_at) = self.entries.get_many(database, request.keys()).await?;
		let entries = request
			.keys()
			.iter()
			.cloned()
			.zip(rows)
			.map(|(key, opt)| {
				RecordManyReadEntry::new(
					key,
					opt.map(|entry| ObservedRawValue::new(entry.body, entry.metadata)),
				)
			})
			.collect();
		pending.finish(Ok(RecordManyReadResult::Observed(
			RecordManyObservation::new(entries, observed_at),
		)))
	}

	/// Replaces or inserts every requested record in one set-based statement sharing one database
	/// clock reading and TTL. An empty request performs no database work.
	pub async fn set_many(
		&self,
		database: impl Database<Write>,
		request: RecordManySetRequest<Vec<u8>>,
	) -> Result<RecordManyWriteResult, ParanoidError> {
		if !self.entries.ctx.lifecycle.is_running() {
			return Err(ParanoidError::runtime_stopped());
		}
		if request.is_empty() {
			return Ok(RecordManyWriteResult::Empty);
		}
		let (keys, values, ttl) = request.into_parts();
		let count = keys.len();
		let outcome = self
			.entries
			.set_many(database, &keys, None, &values, ttl)
			.await?;
		Ok(RecordManyWriteResult::Written { count, outcome })
	}

	/// Reads one page of keys, values, and metadata in bytewise key order. An empty page may have a continuation.
	pub async fn read_page(
		&self,
		database: impl Database<Read>,
		request: &RecordPageRequest,
	) -> Result<RecordPageOutcome<RecordValuePageEntry<ObservedRawValue>>, ParanoidError> {
		let pending = self.entries.pending_read();
		pending.finish(
			self.entries
				.read_values(database, request, |key, entry| {
					Ok(RecordValuePageEntry {
						key,
						value: ObservedRawValue::new(entry.body, entry.metadata),
					})
				})
				.await,
		)
	}

	/// Claims the first absent or expired unlocked candidate key in canonical byte order and
	/// stores the request's bytes under it.
	pub async fn acquire_slot(
		&self,
		database: impl Database<Write>,
		request: RecordSlotRequest<Vec<u8>>,
	) -> Result<RecordSlotResult, ParanoidError> {
		let (selection, value) = request.into_parts();
		self.entries
			.acquire_slot(database, &selection, |_| Ok((None, value)))
			.await
	}
}

pub(crate) fn plan_raw_mutation(
	slot: LockedEntry,
	mutation: AtomicMutation,
) -> Result<(LockedWrite, AtomicMutationResult), ParanoidError> {
	let live_meta = slot.live_row().map(|row| row.metadata);
	let had_live_value = live_meta.is_some();
	let observed_at = slot.observed_at;
	let previous_live_value = slot.row.filter(|_| had_live_value).map(|row| row.body);
	match mutation {
		AtomicMutation::KeepExisting => Ok((
			LockedWrite::KeepExisting,
			AtomicMutationResult {
				previous_live_value,
				outcome: if had_live_value {
					AtomicMutationOutcome::KeptLiveValue
				} else {
					AtomicMutationOutcome::KeptAbsent
				},
			},
		)),
		AtomicMutation::Delete => Ok((
			LockedWrite::Delete,
			AtomicMutationResult {
				previous_live_value,
				outcome: if had_live_value {
					AtomicMutationOutcome::DeletedLiveValue
				} else {
					AtomicMutationOutcome::DeletedAbsent
				},
			},
		)),
		AtomicMutation::SetBytes { value, ttl } => {
			let expires_at = ttl.expiration_at(observed_at).map_err(|_| {
				ParanoidError::overflow("raw KV expiration exceeds the signed timestamp domain")
			})?;
			Ok((
				LockedWrite::Set {
					schema_version: None,
					body: value,
					metadata: RecordMetadata {
						expires_at,
						updated_at: observed_at,
					},
				},
				AtomicMutationResult {
					previous_live_value,
					outcome: AtomicMutationOutcome::SetBytes,
				},
			))
		}
		AtomicMutation::SetBytesPreservingExpiration { value } => {
			let Some(meta) = live_meta else {
				return Err(ParanoidError::not_found(
					"raw KV record is absent or expired",
				));
			};
			Ok((
				LockedWrite::Set {
					schema_version: None,
					body: value,
					metadata: RecordMetadata {
						expires_at: meta.expires_at,
						updated_at: observed_at,
					},
				},
				AtomicMutationResult {
					previous_live_value,
					outcome: AtomicMutationOutcome::SetBytesPreservingExpiration,
				},
			))
		}
	}
}
