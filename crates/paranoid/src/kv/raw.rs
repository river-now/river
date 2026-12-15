//! Raw byte key-value handle backed by `paranoid_kv`.

use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;

use primitives_rs::crypto::keysets::Keyset;

use crate::db::{Database, Pool, Read, Tx, Write};
use crate::error::{ParanoidError, TaskError};
use crate::installation::context::RuntimeContext;
use crate::kv::entries::{Entries, LockedEntry, LockedWrite, MetadataOp, MissingKeyPolicy};
use crate::kv::raw::encrypted::PgEncryptedRaw;
use crate::kv::raw::model::encryption::Namespace;
use crate::kv::raw::model::types::{
	ConditionalRawWriteResult, ObservedRawValue, RawExpiredCleanupRunRequest,
	RawExpiredCleanupRunResult, RawLiveOrInitMutationResult, RawLiveOrInitValue,
	RawManyObservation, RawManyReadEntry, RawManyReadRequest, RawManyReadResult, RawManySetRequest,
	RawManyWriteResult, RawSlotRequest, RawSlotResult, RawValueObservation, RawValuePageEntry,
	RawWriteResult, RecordDeleteBatchRequest, RecordDeleteBatchResult, RecordKeyEntry,
	RecordKeySelection, RecordLiveCount, RecordPageOutcome, RecordPageRequest,
	RecordSelectionDeleteRequest, RecordSelectionDeleteResult,
};
use crate::kv::{
	AtomicLiveMutationCurrent, AtomicMutation, AtomicMutationCurrent, AtomicMutationOutcome,
	AtomicMutationResult, KeyLifetime, Ttl,
};
use crate::kv::{RecordChange, RecordRevision, RecordSnapshot, RevisionOutcome};
use crate::records::{
	MAX_MANY_RECORD_ENTRIES, RecordHeaderObservation, RecordKey, RecordMetadata,
	StateTimestampMicros, check_many_record_keys,
};

pub(crate) mod encrypted;
pub(crate) mod model;

/// Cheap, owned, `Clone` handle for uninterpreted Raw byte key-value records backed by
/// `paranoid_kv`.
///
/// Pass [`Namespace::Core`] to [`Paranoid::raw`](crate::runtime::Paranoid::raw) to address the
/// installation's core Raw keyspace, or [`Namespace::Named`] to address an application-named Raw
/// namespace. Domain separation in `paranoid_kv` prevents collisions between core Raw, named Raw
/// namespaces, and typed documents.
#[derive(Clone)]
pub struct PgRaw {
	pub(crate) entries: Entries,
	namespace: Namespace,
}

impl PgRaw {
	pub(crate) fn new(ctx: Arc<RuntimeContext>, namespace: Namespace) -> Self {
		let entries = Entries::raw(ctx, namespace.clone());
		Self { entries, namespace }
	}

	/// Returns whether this handle addresses [`Namespace::Core`].
	pub fn is_core(&self) -> bool {
		self.namespace.is_core()
	}

	/// Returns this handle's logical [`Namespace`].
	pub fn namespace(&self) -> &Namespace {
		&self.namespace
	}

	/// Builds an encrypted view of this Raw handle using `keyset` without database work.
	pub fn encrypted<'k>(&self, keyset: &'k Keyset) -> PgEncryptedRaw<'k> {
		PgEncryptedRaw::new(self.clone(), keyset)
	}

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
		self.entries
			.snapshot(database, key, |entry| {
				Ok(ObservedRawValue::new(entry.body, entry.metadata))
			})
			.await
	}

	/// Reads one record's live bytes, or returns `None` when the key is absent or expired.
	pub async fn get_bytes(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<Option<Vec<u8>>, ParanoidError> {
		self.entries
			.get(database, key)
			.await
			.map(|opt| opt.map(|entry| entry.body))
	}

	/// Reads one record's live value, metadata, and the statement's database clock reading.
	pub async fn get_bytes_observation(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<RawValueObservation, ParanoidError> {
		self.entries
			.observe(database, key)
			.await
			.map(|(opt, observed_at)| {
				RawValueObservation::new(
					opt.map(|entry| ObservedRawValue::new(entry.body, entry.metadata)),
					observed_at,
				)
			})
	}

	/// Reads one record while retaining a PostgreSQL `FOR SHARE` row lock until the transaction
	/// ends, blocking concurrent updates and deletes while permitting concurrent shared reads.
	pub async fn get_bytes_observation_with_lock(
		&self,
		tx: &mut Tx<'_, Write>,
		key: &RecordKey,
	) -> Result<RawValueObservation, ParanoidError> {
		self.entries
			.observe_for_share(tx, key)
			.await
			.map(|(opt, observed_at)| {
				RawValueObservation::new(
					opt.map(|entry| ObservedRawValue::new(entry.body, entry.metadata)),
					observed_at,
				)
			})
	}

	/// Returns whether `key` holds a live value without reading its body.
	pub async fn exists(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<bool, ParanoidError> {
		self.entries.exists(database, key).await
	}

	/// Reads a record's metadata and the database clock without reading its body.
	pub async fn get_header(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<RecordHeaderObservation, ParanoidError> {
		self.entries.get_header(database, key).await
	}

	/// Returns the remaining lifetime of a live record, or `None` when absent or expired.
	pub async fn lifetime(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<Option<KeyLifetime>, ParanoidError> {
		self.entries.lifetime(database, key).await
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
	) -> Result<RawWriteResult, ParanoidError> {
		self.entries.set(database, key, None, &value, ttl).await
	}

	/// Inserts `value` only when `key` is absent or expired at the database clock.
	pub async fn set_bytes_if_absent(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		value: Vec<u8>,
		ttl: Ttl,
	) -> Result<ConditionalRawWriteResult, ParanoidError> {
		self.entries
			.set_if_absent(database, key, None, &value, ttl)
			.await
	}

	/// Deletes `key` (whether live or expired) and returns whether a row was removed.
	pub async fn delete(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<bool, ParanoidError> {
		self.entries.delete(database, key).await
	}

	/// Deletes `key` only when it holds a live value, failing with
	/// [`ParanoidErrorKind::NotFound`](crate::ParanoidErrorKind::NotFound) otherwise.
	pub async fn delete_live(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<(), ParanoidError> {
		self.entries.delete_live(database, key).await
	}

	/// Updates `updated_at` on a live record without changing its bytes or expiration.
	pub async fn touch(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<(), ParanoidError> {
		self.entries
			.update_metadata(database, key, MetadataOp::Touch)
			.await
			.map(|_| ())
	}

	/// Replaces a live record's expiration with `ttl` counted from the database clock.
	pub async fn set_ttl(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		ttl: Ttl,
	) -> Result<(), ParanoidError> {
		self.entries
			.update_metadata(database, key, MetadataOp::SetTtl(ttl))
			.await
			.map(|_| ())
	}

	/// Marks a live record expired at the current database clock while keeping its stored bytes
	/// until cleanup or deletion removes the row.
	pub async fn expire(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<(), ParanoidError> {
		self.entries
			.update_metadata(database, key, MetadataOp::Expire)
			.await
			.map(|_| ())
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
		request: &RawManyReadRequest,
	) -> Result<RawManyReadResult, ParanoidError> {
		if !self.entries.ctx.lifecycle.is_running() {
			return Err(ParanoidError::runtime_stopped());
		}
		if request.is_empty() {
			return Ok(RawManyReadResult::Empty);
		}
		let (rows, observed_at) = self.entries.get_many(database, request.keys()).await?;
		let entries = request
			.keys()
			.iter()
			.cloned()
			.zip(rows)
			.map(|(key, opt)| {
				RawManyReadEntry::new(
					key,
					opt.map(|entry| ObservedRawValue::new(entry.body, entry.metadata)),
				)
			})
			.collect();
		Ok(RawManyReadResult::Observed(RawManyObservation::new(
			entries,
			observed_at,
		)))
	}

	/// Replaces or inserts every requested record in one set-based statement sharing one database
	/// clock reading and TTL. An empty request performs no database work.
	pub async fn set_many(
		&self,
		database: impl Database<Write>,
		request: RawManySetRequest,
	) -> Result<RawManyWriteResult, ParanoidError> {
		if !self.entries.ctx.lifecycle.is_running() {
			return Err(ParanoidError::runtime_stopped());
		}
		if request.is_empty() {
			return Ok(RawManyWriteResult::Empty);
		}
		let (keys, values, ttl) = request.into_parts();
		let count = keys.len();
		let outcome = self
			.entries
			.set_many(database, &keys, None, &values, ttl)
			.await?;
		Ok(RawManyWriteResult::Written { count, outcome })
	}

	/// Deletes every listed key (live or expired) in one set-based statement and returns the
	/// number of removed rows.
	pub async fn delete_many(
		&self,
		database: impl Database<Write>,
		keys: &[RecordKey],
	) -> Result<u64, ParanoidError> {
		if !self.entries.ctx.lifecycle.is_running() {
			return Err(ParanoidError::runtime_stopped());
		}
		check_many_record_keys(keys, MAX_MANY_RECORD_ENTRIES)?;
		if keys.is_empty() {
			return Ok(0);
		}
		self.entries.delete_many(database, keys).await
	}

	/// Counts live records matching `selection` in one statement.
	pub async fn count_live(
		&self,
		database: impl Database<Read>,
		selection: &RecordKeySelection,
	) -> Result<RecordLiveCount, ParanoidError> {
		self.entries.count_live(database, selection).await
	}

	/// Reads one page of keys, values, and metadata in bytewise key order. An empty page may have a continuation.
	pub async fn read_page(
		&self,
		database: impl Database<Read>,
		request: &RecordPageRequest,
	) -> Result<RecordPageOutcome<RawValuePageEntry>, ParanoidError> {
		self.entries.read_page(database, request).await
	}

	/// Reads one page of keys and metadata (without values) in bytewise key order. An empty page may have a continuation.
	pub async fn read_key_page(
		&self,
		database: impl Database<Read>,
		request: &RecordPageRequest,
	) -> Result<RecordPageOutcome<RecordKeyEntry>, ParanoidError> {
		self.entries.read_key_page(database, request).await
	}

	/// Claims the first absent or expired unlocked candidate key in canonical byte order and
	/// stores the request's bytes under it.
	pub async fn acquire_slot(
		&self,
		database: impl Database<Write>,
		request: RawSlotRequest,
	) -> Result<RawSlotResult, ParanoidError> {
		let (selection, value) = request.into_parts();
		self.entries
			.acquire_slot(database, &selection, |_| Ok((None, value)))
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
	/// batch deletes nothing. During migration a second statement can check
	/// keys that moved while Paranoid waited for locks.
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

	/// Each step commits separately. Shutdown interrupts the delay between steps.
	/// On failure, inspect [`ParanoidError::committed_prefix`] for completed work.
	pub async fn cleanup_expired_with_delay(
		&self,
		pool: &Pool<Write>,
		request: &RawExpiredCleanupRunRequest,
	) -> Result<RawExpiredCleanupRunResult, ParanoidError> {
		self.entries.cleanup_expired_with_delay(pool, request).await
	}
}

impl fmt::Debug for PgRaw {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgRaw")
			.field("is_core", &self.is_core())
			.finish_non_exhaustive()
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
