//! Optimistic writes after work outside a transaction.

use std::marker::PhantomData;

use super::point::LiveUpdate;
use super::{Entries, MetadataOp, StoredEntry};
use crate::contract::constants::KV_APPLY_IF_CURRENT_LABEL;
use crate::db::{Database, Read, Write};
use crate::error::ParanoidError;
use crate::installation::mode::RuntimeMode;
use crate::kv::raw::model::types::RecordContext;
use crate::kv::{RecordKey, RecordMetadata, Ttl};

/// A live value and its revision from one database read.
pub struct RecordSnapshot<T> {
	/// The observed record, including its metadata.
	pub record: T,
	/// Pass this revision to the same kind of handle after computing a change.
	pub revision: RecordRevision<T>,
}

/// An opaque comparison value for one key in one installation and namespace.
///
/// Any write, including a touch or a replacement with identical bytes, invalidates
/// earlier revisions. Deletion, recreation and expiry also invalidate them.
/// A revision neither grants authority nor orders writes. Use a revision outside
/// a transaction only after that transaction commits.
pub struct RecordRevision<T> {
	context: RecordContext,
	key: RecordKey,
	id: i64,
	value_type: PhantomData<fn() -> T>,
}

impl<T> std::fmt::Debug for RecordRevision<T> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("RecordRevision").finish_non_exhaustive()
	}
}

impl<T> RecordRevision<T> {
	/// Returns the key that a conditional write will address.
	pub fn key(&self) -> &RecordKey {
		&self.key
	}
}

/// A conditional change to a live record.
pub enum RecordChange<T> {
	/// Replace the value and preserve the absolute expiration.
	Replace(T),
	/// Replace the value and count a new TTL from the post-lock database clock.
	Set {
		/// The replacement value.
		value: T,
		/// The new lifetime.
		ttl: Ttl,
	},
	/// Remove the record.
	Delete,
}

/// The result of a conditional change. Paranoid never retries a conflict.
#[derive(Debug)]
#[must_use]
pub enum RevisionOutcome<T> {
	/// The replacement produced this revision and metadata in the same statement.
	/// Use the revision outside the transaction only after the transaction commits.
	Updated {
		/// Pass this revision to the next conditional change.
		revision: RecordRevision<T>,
		/// The stored modification and expiration times.
		metadata: RecordMetadata,
	},
	/// The transaction deleted the live record.
	Deleted,
	/// The record changed, expired or disappeared. Paranoid made no change.
	Conflict,
}

impl Entries {
	fn require_revisions(&self, mode: RuntimeMode) -> Result<(), ParanoidError> {
		if mode == RuntimeMode::V1Coexisting
			|| (mode == RuntimeMode::V2Migrating && self.has_legacy_scope())
		{
			return Err(ParanoidError::precondition_failed(
				"record revisions require V2 storage and completed backfill for core raw records",
			));
		}
		Ok(())
	}

	pub(crate) async fn snapshot<T>(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
		decode_fn: impl FnOnce(StoredEntry) -> Result<T, ParanoidError>,
	) -> Result<Option<RecordSnapshot<T>>, ParanoidError> {
		self.record_read(&database, Some(key));
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let row = if let Some(pool) = self.ctx.native_pool(&database) {
			let row = self
				.ctx
				.mode
				.read_optional_native_point(
					&self.ctx.layout,
					pool,
					self.labels.get,
					self.reads.as_ref(),
					self.revision_query(key),
				)
				.await?;
			self.decode_revision(row)?
		} else {
			self.ctx
				.read(database, self.labels.get, async |tx| {
					self.require_revisions(tx.storage_mode())?;
					self.v2_get(tx, key).await
				})
				.await?
		};
		let Some((entry, id)) = row else {
			return Ok(None);
		};
		Ok(Some(RecordSnapshot {
			record: decode_fn(entry)?,
			revision: RecordRevision {
				context: self.record_context(),
				key: key.clone(),
				id,
				value_type: PhantomData,
			},
		}))
	}

	pub(crate) async fn apply_if_current<T, V>(
		&self,
		database: impl Database<Write>,
		revision: &RecordRevision<T>,
		change: RecordChange<V>,
		encode_fn: impl FnOnce(V) -> Result<(Option<i32>, Vec<u8>), ParanoidError>,
	) -> Result<RevisionOutcome<T>, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		if revision.context != self.record_context() {
			return Err(ParanoidError::invalid_input(
				"revision",
				"revision belongs to another installation or record namespace",
			));
		}
		let replacement = match change {
			RecordChange::Replace(value) => Some((encode_fn(value)?, MetadataOp::Touch)),
			RecordChange::Set { value, ttl } => Some((encode_fn(value)?, MetadataOp::SetTtl(ttl))),
			RecordChange::Delete => None,
		};
		let label = KV_APPLY_IF_CURRENT_LABEL;
		let Some(((schema_version, body), expiration)) = &replacement else {
			return self
				.write_single(
					database,
					label,
					async |tx| {
						self.require_revisions(tx.storage_mode())?;
						Ok(None)
					},
					|| self.delete_live_query(&revision.key, Some(revision.id)),
					async |_, row| {
						Ok(if Self::validate_delete(row)? {
							RevisionOutcome::Deleted
						} else {
							RevisionOutcome::Conflict
						})
					},
				)
				.await;
		};
		self.write_single(
			database,
			label,
			async |tx| {
				self.require_revisions(tx.storage_mode())?;
				Ok(None)
			},
			|| {
				self.update_query(
					&revision.key,
					LiveUpdate::Replace {
						expected: revision.id,
						schema_version: *schema_version,
						body,
						expiration: *expiration,
					},
				)
			},
			async |_, row| {
				Ok(
					match Self::validate_update(Some(revision.id), *expiration, row)? {
						Some((metadata, id)) => RevisionOutcome::Updated {
							revision: RecordRevision {
								key: revision.key.clone(),
								context: revision.context.clone(),
								id,
								value_type: PhantomData,
							},
							metadata,
						},
						None => RevisionOutcome::Conflict,
					},
				)
			},
		)
		.await
	}
}
