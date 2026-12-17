//! Single-key point reads, writes, metadata updates, and atomic locking mutations on [`Entries`].

use crate::contract::constants as c;
use crate::db::audited_sql::{PgClockMicrosSql, PgStatementMicrosSql};
use crate::db::bytea::Bytea;
use crate::db::{AuditedSqlBuilder, Database, Read, Tx, Write, owned_portable_query};
use crate::error::ParanoidError;
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::mode::RuntimeMode;
use crate::kv::KeyLifetime;
use crate::kv::Ttl;
use crate::kv::entries::{
	Entries, LockedEntry, LockedWrite, MetadataOp, MissingKeyPolicy, StoredEntry,
};
use crate::kv::mutation::record_v2_absent_lock;
use crate::kv::raw::model::types::{
	ConditionalRecordWriteResult, RecordWriteResult, compute_lifetime,
};
use crate::records::{RecordHeaderObservation, RecordKey, RecordMetadata, StateTimestampMicros};
use crate::upgrade::from_v1::kv::{
	V1LockPolicy, delete_locked_v1_row, delete_v1_row, lock_v1_row, read_v1_header_observation,
	read_v1_row_observation, update_locked_v1_row, write_v1_row,
};

type SetResultRow = (Option<i16>, i64, Option<i64>, Option<i64>, bool);
type ConditionalSetRow = (
	Option<i16>,
	Option<i64>,
	i64,
	Option<i64>,
	Option<i64>,
	bool,
);
type EntryGetRow = (i16, Option<i32>, Bytea, Option<i64>, i64, i64, i64);
type EntryObservationRow = (
	Option<i16>,
	Option<i32>,
	Option<Bytea>,
	Option<i64>,
	Option<i64>,
	i64,
);

type LiveUpdateRow = (
	Option<i16>,
	Option<i64>,
	Option<i64>,
	i64,
	Option<i64>,
	Option<i64>,
	Option<i64>,
);

pub(super) enum LiveUpdate<'a> {
	Metadata(MetadataOp),
	Replace {
		expected: i64,
		schema_version: Option<i32>,
		body: &'a [u8],
		expiration: MetadataOp,
	},
}

#[derive(Clone, Copy)]
pub(super) enum LockBackend {
	V1,
	V2,
}

enum LegacyObservation<T> {
	Value(T),
	Native,
}

enum V2LockedRow {
	Absent,
	Placeholder,
	Present(StoredEntry),
}

impl Entries {
	async fn try_read_legacy_row(
		&self,
		tx: &mut Tx<'_, Read>,
		key: &RecordKey,
		label: &'static str,
	) -> Result<LegacyObservation<(Option<StoredEntry>, StateTimestampMicros)>, ParanoidError> {
		if self.uses_v1(tx)? {
			let (table, namespace) = self.v1_target();
			let observation =
				read_v1_row_observation(tx, table, namespace, key.as_bytes(), false, label).await?;
			return self
				.decode_live_v1_observation(observation)
				.map(LegacyObservation::Value);
		}
		if tx.storage_mode() == RuntimeMode::V2Migrating && self.has_legacy_scope() {
			let (table, namespace) = self.v1_target();
			let observation =
				read_v1_row_observation(tx, table, namespace, key.as_bytes(), false, label).await?;
			if observation.row.is_some() {
				return self
					.decode_live_v1_observation(observation)
					.map(LegacyObservation::Value);
			}
		}
		Ok(LegacyObservation::Native)
	}

	async fn try_read_legacy_header(
		&self,
		tx: &mut Tx<'_, Read>,
		key: &RecordKey,
		label: &'static str,
	) -> Result<LegacyObservation<RecordHeaderObservation>, ParanoidError> {
		let to_observation = |metadata: Option<(Option<i64>, i64)>, observed_at: i64| {
			let meta = metadata.map(|(expires_at_value, updated_at_value)| RecordMetadata {
				expires_at: expires_at_value.map(StateTimestampMicros::new),
				updated_at: StateTimestampMicros::new(updated_at_value),
			});
			RecordHeaderObservation::new(meta, StateTimestampMicros::new(observed_at))
		};
		if self.uses_v1(tx)? {
			let (table, namespace) = self.v1_target();
			let observation =
				read_v1_header_observation(tx, table, namespace, key.as_bytes(), label).await?;
			return Ok(LegacyObservation::Value(to_observation(
				observation.metadata,
				observation.observed_at,
			)));
		}
		if tx.storage_mode() == RuntimeMode::V2Migrating && self.has_legacy_scope() {
			let (table, namespace) = self.v1_target();
			let observation =
				read_v1_header_observation(tx, table, namespace, key.as_bytes(), label).await?;
			if observation.metadata.is_some() {
				return Ok(LegacyObservation::Value(to_observation(
					observation.metadata,
					observation.observed_at,
				)));
			}
		}
		Ok(LegacyObservation::Native)
	}

	pub(crate) async fn get(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<Option<StoredEntry>, ParanoidError> {
		self.record_read(&database, Some(key));
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		if let Some(pool) = self.ctx.native_pool(&database) {
			return Ok(self.observe_native_point(pool, key).await?.0);
		}
		self.ctx
			.read(database, self.labels.get, async |tx| {
				match self.try_read_legacy_row(tx, key, self.labels.get).await? {
					LegacyObservation::Value((v, _)) => Ok(v),
					LegacyObservation::Native => {
						Ok(self.v2_get(tx, key).await?.map(|(entry, _)| entry))
					}
				}
			})
			.await
	}

	pub(crate) async fn observe(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<(Option<StoredEntry>, StateTimestampMicros), ParanoidError> {
		self.record_read(&database, Some(key));
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		if let Some(pool) = self.ctx.native_pool(&database) {
			return self.observe_native_point(pool, key).await;
		}
		self.ctx
			.read(database, self.labels.get, async |tx| {
				match self.try_read_legacy_row(tx, key, self.labels.get).await? {
					LegacyObservation::Value(observation) => Ok(observation),
					LegacyObservation::Native => self.v2_observe(tx, key).await,
				}
			})
			.await
	}

	pub(crate) async fn observe_for_share(
		&self,
		tx: &mut Tx<'_, Write>,
		key: &RecordKey,
	) -> Result<(Option<StoredEntry>, StateTimestampMicros), ParanoidError> {
		if let Some(reads) = &self.reads {
			reads.unprovable();
		}
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		self.ctx
			.write(tx, self.labels.get, async |tx| {
				if self.uses_v1(tx)? {
					let (table, namespace) = self.v1_target();
					let observation = read_v1_row_observation(
						tx,
						table,
						namespace,
						key.as_bytes(),
						true,
						self.labels.get,
					)
					.await?;
					return self.decode_live_v1_observation(observation);
				}
				self.maybe_lazy_migrate_key(tx, key).await?;
				self.v2_observe_for_share(tx, key).await
			})
			.await
	}

	pub(crate) async fn exists(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<bool, ParanoidError> {
		let observation = self
			.observe_header(database, key, self.labels.exists)
			.await?;
		Ok(observation
			.metadata()
			.is_some_and(|metadata| metadata.is_live_at(observation.observed_at())))
	}

	pub(crate) async fn get_header(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<RecordHeaderObservation, ParanoidError> {
		self.observe_header(database, key, self.labels.get_header)
			.await
	}

	pub(crate) async fn lifetime(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<Option<KeyLifetime>, ParanoidError> {
		if let Some(reads) = &self.reads {
			reads.unprovable();
		}
		let observation = self
			.observe_header(database, key, self.labels.lifetime)
			.await?;
		Ok(observation
			.metadata()
			.and_then(|metadata| compute_lifetime(metadata, observation.observed_at())))
	}

	async fn observe_header(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
		label: &'static str,
	) -> Result<RecordHeaderObservation, ParanoidError> {
		self.record_read(&database, Some(key));
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		if let Some(pool) = self.ctx.native_pool(&database) {
			let row = self
				.ctx
				.mode
				.read_optional_native_point(
					&self.ctx.layout,
					pool,
					label,
					self.reads.as_ref(),
					self.header_query(key),
				)
				.await?
				.ok_or_else(|| ParanoidError::invalid_state("missing record observation"))?;
			return self.decode_header(key, row);
		}
		self.ctx
			.read(database, label, async |tx| {
				match self.try_read_legacy_header(tx, key, label).await? {
					LegacyObservation::Value(observation) => Ok(observation),
					LegacyObservation::Native => {
						let row = tx.fetch_one_as(label, self.header_query(key)).await?;
						self.decode_header(key, row)
					}
				}
			})
			.await
	}

	pub(crate) async fn set(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		schema_version: Option<i32>,
		body: &[u8],
		ttl: Ttl,
	) -> Result<RecordWriteResult, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		self.write_single(
			database,
			self.labels.set,
			async |tx| {
				if self.uses_v1(tx)? {
					let (table, namespace) = self.v1_target();
					let written = write_v1_row(
						tx,
						table,
						namespace,
						key.as_bytes(),
						body,
						ttl.positive_micros(),
						self.labels.set,
					)
					.await?;
					let Some((expires_at, updated_at)) = written else {
						return Err(ParanoidError::overflow(
							"KV expiration exceeds the signed timestamp domain",
						));
					};
					let updated_at = StateTimestampMicros::new(updated_at);
					return Ok(Some(RecordWriteResult::new(
						updated_at,
						RecordMetadata {
							expires_at: expires_at.map(StateTimestampMicros::new),
							updated_at,
						},
					)));
				}
				self.maybe_lazy_migrate_key(tx, key).await?;
				Ok(None)
			},
			|| self.v2_set_query(key, schema_version, body, ttl),
			async |tx, row| self.validate_set(tx, key, ttl, row).await,
		)
		.await
	}

	pub(crate) async fn set_if_absent(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		schema_version: Option<i32>,
		body: &[u8],
		ttl: Ttl,
	) -> Result<ConditionalRecordWriteResult, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		self.write_single(
			database,
			self.labels.set_if_absent,
			async |tx| {
				if self.uses_v1(tx)? {
					let (table, namespace) = self.v1_target();
					let locked = lock_v1_row(
						tx,
						table,
						namespace,
						key.as_bytes(),
						V1LockPolicy::Reserve,
						self.labels.set_if_absent,
					)
					.await?;
					let observed_at = StateTimestampMicros::new(locked.observed_at);
					if let Some(row) = locked.row
						&& row
							.expires_at
							.is_none_or(|expires_at_value| locked.observed_at < expires_at_value)
					{
						return Ok(Some(ConditionalRecordWriteResult::Existing { observed_at }));
					}
					let expires_at = ttl.expiration_at(observed_at).map_err(|_| {
						ParanoidError::overflow("KV expiration exceeds the signed timestamp domain")
					})?;
					let updated = update_locked_v1_row(
						tx,
						table,
						namespace,
						key.as_bytes(),
						body,
						expires_at.map(StateTimestampMicros::as_i64),
						observed_at.as_i64(),
						self.labels.set_if_absent,
					)
					.await?;
					if !updated {
						return Err(ParanoidError::conflict(
							"concurrent write conflicted with KV write",
						));
					}
					return Ok(Some(ConditionalRecordWriteResult::Created(
						RecordWriteResult::new(
							observed_at,
							RecordMetadata {
								expires_at,
								updated_at: observed_at,
							},
						),
					)));
				}
				self.maybe_lazy_migrate_key(tx, key).await?;
				Ok(None)
			},
			|| self.conditional_set_query(key, schema_version, body, ttl),
			async |tx, row| {
				self.validate_conditional_set(tx, key, schema_version, body, ttl, row)
					.await
			},
		)
		.await
	}

	pub(crate) async fn delete(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<bool, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		self.write_single(
			database,
			self.labels.delete,
			async |tx| {
				if self.uses_v1(tx)? {
					let (table, namespace) = self.v1_target();
					return Ok(Some(
						delete_v1_row(tx, table, namespace, key.as_bytes(), self.labels.delete)
							.await?,
					));
				}
				self.maybe_lazy_migrate_key(tx, key).await?;
				Ok(None)
			},
			|| self.delete_query(key),
			async |_, row| Self::validate_delete(row),
		)
		.await
	}

	pub(crate) async fn delete_live(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<(), ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		self.write_single(
			database,
			self.labels.delete_live,
			async |tx| {
				if self.uses_v1(tx)? {
					let (table, namespace) = self.v1_target();
					let locked = lock_v1_row(
						tx,
						table,
						namespace,
						key.as_bytes(),
						V1LockPolicy::Observe,
						self.labels.delete_live,
					)
					.await?;
					let is_live = locked.row.is_some_and(|row| {
						row.expires_at
							.is_none_or(|expires_at_value| locked.observed_at < expires_at_value)
					});
					if !is_live {
						return Err(ParanoidError::not_found("KV record is absent or expired"));
					}
					delete_locked_v1_row(
						tx,
						table,
						namespace,
						key.as_bytes(),
						self.labels.delete_live,
					)
					.await?;
					return Ok(Some(()));
				}
				self.maybe_lazy_migrate_key(tx, key).await?;
				Ok(None)
			},
			|| self.delete_live_query(key, None),
			async |_, row| {
				if Self::validate_delete(row)? {
					Ok(())
				} else {
					Err(ParanoidError::not_found("KV record is absent or expired"))
				}
			},
		)
		.await
	}

	pub(crate) async fn update_metadata(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		op: MetadataOp,
	) -> Result<RecordMetadata, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let label = match op {
			MetadataOp::Touch => self.labels.touch,
			MetadataOp::SetTtl(_) => self.labels.set_ttl,
			MetadataOp::Expire => self.labels.expire,
		};
		self.write_single(
			database,
			label,
			async |tx| {
				if self.uses_v1(tx)? {
					let (table, namespace) = self.v1_target();
					let locked = lock_v1_row(
						tx,
						table,
						namespace,
						key.as_bytes(),
						V1LockPolicy::Observe,
						label,
					)
					.await?;
					let Some(row) = locked.row else {
						return Err(ParanoidError::not_found("KV record is absent or expired"));
					};
					let observed_at = StateTimestampMicros::new(locked.observed_at);
					let current_expires_at = row.expires_at.map(StateTimestampMicros::new);
					if current_expires_at
						.is_some_and(|expires_at_value| observed_at >= expires_at_value)
					{
						return Err(ParanoidError::not_found("KV record is absent or expired"));
					}
					let expires_at = match op {
						MetadataOp::Touch => current_expires_at,
						MetadataOp::Expire => Some(observed_at),
						MetadataOp::SetTtl(ttl) => {
							ttl.expiration_at(observed_at).map_err(|_| {
								ParanoidError::overflow(
									"KV expiration exceeds the signed timestamp domain",
								)
							})?
						}
					};
					let updated = update_locked_v1_row(
						tx,
						table,
						namespace,
						key.as_bytes(),
						&row.body,
						expires_at.map(StateTimestampMicros::as_i64),
						observed_at.as_i64(),
						label,
					)
					.await?;
					if !updated {
						return Err(ParanoidError::conflict(
							"concurrent write conflicted with KV metadata update",
						));
					}
					return Ok(Some(RecordMetadata {
						expires_at,
						updated_at: observed_at,
					}));
				}
				self.maybe_lazy_migrate_key(tx, key).await?;
				Ok(None)
			},
			|| self.update_query(key, LiveUpdate::Metadata(op)),
			async |_, row| {
				Self::validate_update(None, op, row)?
					.map(|(metadata, _)| metadata)
					.ok_or_else(|| ParanoidError::not_found("KV record is absent or expired"))
			},
		)
		.await
	}

	pub(crate) async fn run_mutation<
		E: crate::db::TransactionFailure + From<ParanoidError>,
		Out,
	>(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		missing: MissingKeyPolicy,
		decide_fn: impl FnOnce(LockedEntry) -> Result<(LockedWrite, Out), E>,
	) -> Result<Out, E> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let mut decide_fn = Some(decide_fn);
		self.ctx
			.write(database, self.labels.mutate, async |tx| {
				self.track_writes(tx);
				let (backend, slot) = self.lock_for_mutation(tx, key, missing).await?;
				let had_stored_row = slot.has_stored_row();
				let decide = decide_fn
					.take()
					.expect("mutation decision callback runs once");
				let (write_op, out) = decide(slot)?;
				self.apply_locked_write(tx, key, &backend, had_stored_row, write_op)
					.await?;
				Ok(out)
			})
			.await
	}

	// -----------------------------------------------------------------------
	// V2 single-statement point queries
	// -----------------------------------------------------------------------

	pub(super) async fn v2_get(
		&self,
		tx: &mut Tx<'_, Read>,
		key: &RecordKey,
	) -> Result<Option<(StoredEntry, i64)>, ParanoidError> {
		let row = tx
			.fetch_optional_as(self.labels.get, self.revision_query(key))
			.await?;
		self.decode_revision(row)
	}

	pub(super) fn revision_query(&self, key: &RecordKey) -> crate::db::PortableQuery {
		let domain = self.domain().as_i16();
		let sql = audited_sql!(
			"SELECT format_version, schema_version, body, expires_at, updated_at, revision, {clock} \
			 FROM {table} \
			 WHERE domain OPERATOR(pg_catalog.=) $1 \
			   AND namespace OPERATOR(pg_catalog.=) $2 \
			   AND key OPERATOR(pg_catalog.=) $3",
			table = &self.ctx.layout.kv,
			clock = &PgClockMicrosSql,
		);
		owned_portable_query(sql)
			.bind_validated(domain)
			.bind_validated(self.namespace_bytes())
			.bind_validated(key.as_bytes())
	}

	pub(super) fn decode_revision(
		&self,
		row: Option<EntryGetRow>,
	) -> Result<Option<(StoredEntry, i64)>, ParanoidError> {
		let Some((
			format_version,
			schema_version,
			body,
			expires_at,
			updated_at,
			revision,
			now_micros,
		)) = row
		else {
			return Ok(None);
		};
		check_row_format_version(format_version)?;
		self.record_expiry(expires_at, now_micros);
		let metadata = RecordMetadata {
			expires_at: expires_at.map(StateTimestampMicros::new),
			updated_at: StateTimestampMicros::new(updated_at),
		};
		let observed_at = StateTimestampMicros::new(now_micros);
		Ok(metadata.is_live_at(observed_at).then_some((
			StoredEntry {
				schema_version,
				body: body.0,
				metadata,
			},
			revision,
		)))
	}

	async fn v2_observe(
		&self,
		tx: &mut Tx<'_, Read>,
		key: &RecordKey,
	) -> Result<(Option<StoredEntry>, StateTimestampMicros), ParanoidError> {
		let row: EntryObservationRow = tx
			.fetch_one_as(self.labels.get, self.observation_query(key))
			.await?;
		self.decode_observation_row(key, row)
	}

	fn observation_query(&self, key: &RecordKey) -> crate::db::PortableQuery {
		let domain = self.domain().as_i16();
		let sql = audited_sql!(
			"WITH observation AS MATERIALIZED (SELECT {clock} AS now_micros) \
			 SELECT r.format_version, r.schema_version, r.body, r.expires_at, r.updated_at, observation.now_micros \
			 FROM observation \
			 LEFT JOIN {table} r \
			   ON r.domain OPERATOR(pg_catalog.=) $1 \
			  AND r.namespace OPERATOR(pg_catalog.=) $2 \
			  AND r.key OPERATOR(pg_catalog.=) $3",
			table = &self.ctx.layout.kv,
			clock = &PgClockMicrosSql,
		);
		owned_portable_query(sql)
			.bind_validated(domain)
			.bind_validated(self.namespace_bytes())
			.bind_validated(key.as_bytes())
	}

	async fn observe_native_point(
		&self,
		pool: &crate::db::pool::PoolInner,
		key: &RecordKey,
	) -> Result<(Option<StoredEntry>, StateTimestampMicros), ParanoidError> {
		use crate::db::FromRow;
		let query = self.observation_query(key);
		let template = query.statement_template().to_owned();
		let row = self
			.ctx
			.mode
			.read_native_point(
				&self.ctx.layout,
				pool,
				self.labels.get,
				self.reads.as_ref(),
				query,
			)
			.await?;
		let data = EntryObservationRow::from_row(&row).map_err(|error| {
			crate::db::DatabaseError::for_statement(self.labels.get, &template, error)
		})?;
		self.decode_observation_row(key, data)
	}

	fn decode_observation_row(
		&self,
		key: &RecordKey,
		row: EntryObservationRow,
	) -> Result<(Option<StoredEntry>, StateTimestampMicros), ParanoidError> {
		let (format_version, schema_version, body, expires_at, updated_at, now_micros) = row;
		self.record_expiry(expires_at, now_micros);
		self.decode_v2_observation(
			key,
			format_version,
			schema_version,
			body,
			expires_at,
			updated_at,
			now_micros,
		)
	}

	async fn v2_observe_for_share(
		&self,
		tx: &mut Tx<'_, Write>,
		key: &RecordKey,
	) -> Result<(Option<StoredEntry>, StateTimestampMicros), ParanoidError> {
		let domain = self.domain().as_i16();
		let sql = audited_sql!(
			"WITH locked AS MATERIALIZED (\
				SELECT format_version, schema_version, body, expires_at, updated_at \
				FROM {table} \
				WHERE domain OPERATOR(pg_catalog.=) $1 \
				  AND namespace OPERATOR(pg_catalog.=) $2 \
				  AND key OPERATOR(pg_catalog.=) $3 \
				FOR SHARE\
			 ) \
			 SELECT l.format_version, l.schema_version, l.body, l.expires_at, l.updated_at, {clock} \
			 FROM (SELECT 1) AS _probe \
			 LEFT JOIN locked l ON TRUE",
			table = &self.ctx.layout.kv,
			clock = &PgClockMicrosSql,
		);
		let (format_version, schema_version, body, expires_at, updated_at, now_micros): EntryObservationRow = tx
			.fetch_one_as(
				self.labels.get,
				owned_portable_query(sql)
					.bind_validated(domain)
					.bind_validated(self.namespace_bytes())
					.bind_validated(key.as_bytes()),
			)
			.await?;
		self.decode_v2_observation(
			key,
			format_version,
			schema_version,
			body,
			expires_at,
			updated_at,
			now_micros,
		)
	}

	fn header_query(&self, key: &RecordKey) -> crate::db::PortableQuery {
		let domain = self.domain().as_i16();
		let sql = audited_sql!(
			"WITH observation AS MATERIALIZED (SELECT {clock} AS now_micros) \
			 SELECT r.format_version, r.expires_at, r.updated_at, observation.now_micros \
			 FROM observation \
			 LEFT JOIN {table} r \
			   ON r.domain OPERATOR(pg_catalog.=) $1 \
			  AND r.namespace OPERATOR(pg_catalog.=) $2 \
			  AND r.key OPERATOR(pg_catalog.=) $3",
			table = &self.ctx.layout.kv,
			clock = &PgClockMicrosSql,
		);
		owned_portable_query(sql)
			.bind_validated(domain)
			.bind_validated(self.namespace_bytes())
			.bind_validated(key.as_bytes())
	}

	fn decode_header(
		&self,
		key: &RecordKey,
		row: (Option<i16>, Option<i64>, Option<i64>, i64),
	) -> Result<RecordHeaderObservation, ParanoidError> {
		let (format_version, expires_at, updated_at, now_micros) = row;
		self.record_expiry(expires_at, now_micros);
		let observed_at = StateTimestampMicros::new(now_micros);
		let Some(format_version) = format_version else {
			return Ok(RecordHeaderObservation::new(None, observed_at));
		};
		check_row_format_version(format_version)?;
		if expires_at == Some(c::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT) {
			return Ok(RecordHeaderObservation::new(None, observed_at));
		}
		let updated_at = updated_at.ok_or_else(|| {
			ParanoidError::corrupt_record(self.record_identity(key), "kv row missing updated_at")
		})?;
		Ok(RecordHeaderObservation::new(
			Some(RecordMetadata {
				expires_at: expires_at.map(StateTimestampMicros::new),
				updated_at: StateTimestampMicros::new(updated_at),
			}),
			observed_at,
		))
	}

	fn v2_set_query(
		&self,
		key: &RecordKey,
		schema_version: Option<i32>,
		body: &[u8],
		ttl: Ttl,
	) -> crate::db::PortableQuery {
		let domain = self.domain().as_i16();
		let namespace = self.namespace_bytes();
		let write_format_version = write_format_version();
		let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
		let max_i64 = i64::MAX;
		let sql = audited_sql!(
			"existing AS MATERIALIZED (\
				SELECT format_version \
				FROM {table} \
				WHERE EXISTS (SELECT 1 FROM eligible) \
				  AND domain OPERATOR(pg_catalog.=) $1 \
				  AND namespace OPERATOR(pg_catalog.=) $2 \
				  AND key OPERATOR(pg_catalog.=) $3 \
				FOR UPDATE\
			 ), \
			 observation AS MATERIALIZED (\
				SELECT existing.format_version AS existing_format_version, {clock} AS now_micros \
				FROM eligible \
				LEFT JOIN existing ON TRUE\
			 ), \
			 upserted AS (\
				INSERT INTO {table} AS target (\
					domain, namespace, key, format_version, schema_version, body, expires_at, updated_at\
				) \
				SELECT \
					$1, \
					$2, \
					$3, \
					{write_format_version}, \
					$4, \
					$5, \
					CASE WHEN $6::pg_catalog.int8 IS NULL THEN NULL \
					     ELSE observation.now_micros OPERATOR(pg_catalog.+) $6::pg_catalog.int8 END, \
					observation.now_micros \
				FROM observation \
				WHERE (observation.existing_format_version IS NULL OR (observation.existing_format_version OPERATOR(pg_catalog.>=) 1 AND observation.existing_format_version OPERATOR(pg_catalog.<=) {max_format_version})) \
				  AND ($6::pg_catalog.int8 IS NULL OR observation.now_micros OPERATOR(pg_catalog.<=) ({max_i64} OPERATOR(pg_catalog.-) $6::pg_catalog.int8)) \
				ON CONFLICT (domain, namespace, key) DO UPDATE SET \
					format_version = EXCLUDED.format_version, \
					schema_version = EXCLUDED.schema_version, \
					body = EXCLUDED.body, \
					expires_at = EXCLUDED.expires_at, \
					revision = EXCLUDED.revision, updated_at = EXCLUDED.updated_at \
				WHERE target.format_version OPERATOR(pg_catalog.>=) 1 \
				  AND target.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
				RETURNING expires_at, updated_at\
			 ) \
			 SELECT observation.existing_format_version, observation.now_micros, upserted.expires_at, upserted.updated_at, (upserted.updated_at IS NOT NULL), admission.* \
			 FROM admission LEFT JOIN observation ON TRUE \
			 LEFT JOIN upserted ON TRUE",
			table = &self.ctx.layout.kv,
			clock = &PgClockMicrosSql,
			write_format_version = &write_format_version,
			max_format_version = &max_format_version,
			max_i64 = &max_i64,
		);
		owned_portable_query(sql)
			.bind_validated(domain)
			.bind_validated(namespace)
			.bind_validated(key.as_bytes())
			.bind_validated(schema_version)
			.bind_validated(body)
			.bind_validated(ttl.positive_micros())
	}

	async fn validate_set(
		&self,
		tx: &mut Tx<'_, Write>,
		key: &RecordKey,
		ttl: Ttl,
		result: SetResultRow,
	) -> Result<RecordWriteResult, ParanoidError> {
		let (existing_format_version, now_micros, stored_expires_at, stored_updated_at, did_write) =
			result;
		if let Some(format_version) = existing_format_version {
			check_row_format_version(format_version)?;
		}
		let observed_at = StateTimestampMicros::new(now_micros);
		if did_write {
			let updated_at = stored_updated_at
				.map(StateTimestampMicros::new)
				.unwrap_or(observed_at);
			return Ok(RecordWriteResult::new(
				observed_at,
				RecordMetadata {
					expires_at: stored_expires_at.map(StateTimestampMicros::new),
					updated_at,
				},
			));
		}
		if ttl.expiration_at(observed_at).is_err() {
			return Err(ParanoidError::overflow(
				"KV expiration exceeds the signed timestamp domain",
			));
		}
		self.fail_closed_on_conflicting_format_version(tx, key, self.labels.set)
			.await
	}

	fn conditional_set_query(
		&self,
		key: &RecordKey,
		schema_version: Option<i32>,
		body: &[u8],
		ttl: Ttl,
	) -> crate::db::PortableQuery {
		let domain = self.domain().as_i16();
		let namespace = self.namespace_bytes();
		let write_format_version = write_format_version();
		let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
		let max_i64 = i64::MAX;
		let sql = audited_sql!(
			"existing AS MATERIALIZED (\
				SELECT format_version, expires_at \
				FROM {table} \
				WHERE EXISTS (SELECT 1 FROM eligible) AND domain OPERATOR(pg_catalog.=) $1 \
				  AND namespace OPERATOR(pg_catalog.=) $2 \
				  AND key OPERATOR(pg_catalog.=) $3 \
				FOR UPDATE\
			 ), \
			 observation AS MATERIALIZED (\
				SELECT existing.format_version AS existing_format_version, existing.expires_at AS existing_expires_at, {clock} AS now_micros \
				FROM eligible \
				LEFT JOIN existing ON TRUE\
			 ), \
			 upserted AS (\
				INSERT INTO {table} AS target (\
					domain, namespace, key, format_version, schema_version, body, expires_at, updated_at\
				) \
				SELECT \
					$1, \
					$2, \
					$3, \
					{write_format_version}, \
					$4, \
					$5, \
					CASE WHEN $6::pg_catalog.int8 IS NULL THEN NULL \
					     ELSE observation.now_micros OPERATOR(pg_catalog.+) $6::pg_catalog.int8 END, \
					observation.now_micros \
				FROM observation \
				WHERE (observation.existing_format_version IS NULL OR (\
					observation.existing_format_version OPERATOR(pg_catalog.>=) 1 \
					AND observation.existing_format_version OPERATOR(pg_catalog.<=) {max_format_version} \
					AND observation.existing_expires_at IS NOT NULL \
					AND observation.existing_expires_at OPERATOR(pg_catalog.<=) observation.now_micros\
				  )) \
				  AND ($6::pg_catalog.int8 IS NULL OR observation.now_micros OPERATOR(pg_catalog.<=) ({max_i64} OPERATOR(pg_catalog.-) $6::pg_catalog.int8)) \
				ON CONFLICT (domain, namespace, key) DO UPDATE SET \
					format_version = EXCLUDED.format_version, \
					schema_version = EXCLUDED.schema_version, \
					body = EXCLUDED.body, \
					expires_at = EXCLUDED.expires_at, \
					revision = EXCLUDED.revision, updated_at = EXCLUDED.updated_at \
				WHERE EXISTS (SELECT 1 FROM existing) AND target.format_version OPERATOR(pg_catalog.>=) 1 \
				  AND target.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
				  AND target.expires_at IS NOT NULL \
				  AND target.expires_at OPERATOR(pg_catalog.<=) EXCLUDED.updated_at \
				RETURNING expires_at, updated_at\
			 ) \
			 SELECT observation.existing_format_version, observation.existing_expires_at, observation.now_micros, upserted.expires_at, upserted.updated_at, (upserted.updated_at IS NOT NULL), admission.* \
			 FROM admission LEFT JOIN observation ON TRUE \
			 LEFT JOIN upserted ON TRUE",
			table = &self.ctx.layout.kv,
			clock = &PgClockMicrosSql,
			write_format_version = &write_format_version,
			max_format_version = &max_format_version,
			max_i64 = &max_i64,
		);
		owned_portable_query(sql)
			.bind_validated(domain)
			.bind_validated(namespace)
			.bind_validated(key.as_bytes())
			.bind_validated(schema_version)
			.bind_validated(body)
			.bind_validated(ttl.positive_micros())
	}

	async fn validate_conditional_set(
		&self,
		tx: &mut Tx<'_, Write>,
		key: &RecordKey,
		schema_version: Option<i32>,
		body: &[u8],
		ttl: Ttl,
		first: ConditionalSetRow,
	) -> Result<ConditionalRecordWriteResult, ParanoidError> {
		// A concurrent insert can win after the snapshot. ON CONFLICT
		// locks it but must not mutate it until a fresh observation.
		let mut observed = Some(first);
		for _ in 0..2 {
			let (
				existing_format_version,
				existing_expires_at,
				now_micros,
				stored_expires_at,
				stored_updated_at,
				did_write,
			) = match observed.take() {
				Some(values) => values,
				None => {
					crate::installation::context::RuntimeContext::write_admitted_point(
						tx,
						self.labels.set_if_absent,
						self.conditional_set_query(key, schema_version, body, ttl),
					)
					.await?
				}
			};
			if let Some(format_version) = existing_format_version {
				check_row_format_version(format_version)?;
			}
			let observed_at = StateTimestampMicros::new(now_micros);
			if did_write {
				let updated_at = stored_updated_at
					.map(StateTimestampMicros::new)
					.unwrap_or(observed_at);
				return Ok(ConditionalRecordWriteResult::Created(
					RecordWriteResult::new(
						observed_at,
						RecordMetadata {
							expires_at: stored_expires_at.map(StateTimestampMicros::new),
							updated_at,
						},
					),
				));
			}
			if existing_format_version.is_some()
				&& existing_expires_at.is_none_or(|expires_at_value| now_micros < expires_at_value)
			{
				return Ok(ConditionalRecordWriteResult::Existing { observed_at });
			}
			if ttl.expiration_at(observed_at).is_err() {
				return Err(ParanoidError::overflow(
					"KV expiration exceeds the signed timestamp domain",
				));
			}
		}
		Err(ParanoidError::conflict(
			"conditional insert could not observe the conflicting row under lock",
		))
	}

	fn delete_query(&self, key: &RecordKey) -> crate::db::PortableQuery {
		let domain = self.domain().as_i16();
		let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
		let sql = audited_sql!(
			"existing AS MATERIALIZED (\
				SELECT format_version \
				FROM {table} \
				WHERE EXISTS (SELECT 1 FROM eligible) AND domain OPERATOR(pg_catalog.=) $1 \
				  AND namespace OPERATOR(pg_catalog.=) $2 \
				  AND key OPERATOR(pg_catalog.=) $3 \
				  AND (expires_at IS NULL OR expires_at OPERATOR(pg_catalog.<>) $4) \
				FOR UPDATE\
			 ), \
			 deleted AS (\
				DELETE FROM {table} r \
				USING existing e \
				WHERE r.domain OPERATOR(pg_catalog.=) $1 \
				  AND r.namespace OPERATOR(pg_catalog.=) $2 \
				  AND r.key OPERATOR(pg_catalog.=) $3 \
				  AND (r.expires_at IS NULL OR r.expires_at OPERATOR(pg_catalog.<>) $4) \
				  AND e.format_version OPERATOR(pg_catalog.>=) 1 \
				  AND e.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
				RETURNING 1\
			 ) \
			 SELECT \
				(SELECT format_version FROM existing), \
				EXISTS (SELECT 1 FROM deleted), admission.* FROM admission",
			table = &self.ctx.layout.kv,
			max_format_version = &max_format_version,
		);
		owned_portable_query(sql)
			.bind_validated(domain)
			.bind_validated(self.namespace_bytes())
			.bind_validated(key.as_bytes())
			.bind_validated(c::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT)
	}

	pub(super) fn validate_delete(
		(existing_format_version, did_delete): (Option<i16>, bool),
	) -> Result<bool, ParanoidError> {
		if let Some(format_version) = existing_format_version {
			check_row_format_version(format_version)?;
		}
		Ok(did_delete)
	}

	pub(super) fn delete_live_query(
		&self,
		key: &RecordKey,
		expected: Option<i64>,
	) -> crate::db::PortableQuery {
		let domain = self.domain().as_i16();
		let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
		let sql = audited_sql!(
			"existing AS MATERIALIZED (\
				SELECT format_version, revision, expires_at \
				FROM {table} \
				WHERE EXISTS (SELECT 1 FROM eligible) AND domain OPERATOR(pg_catalog.=) $1 \
				  AND namespace OPERATOR(pg_catalog.=) $2 \
				  AND key OPERATOR(pg_catalog.=) $3 \
				FOR UPDATE\
			 ), \
			 observation AS MATERIALIZED (\
				SELECT existing.revision, existing.format_version AS existing_format_version, existing.expires_at AS existing_expires_at, {clock} AS now_micros \
				FROM eligible \
				LEFT JOIN existing ON TRUE\
			 ), \
			 deleted AS (\
				DELETE FROM {table} r \
				USING observation \
				WHERE r.domain OPERATOR(pg_catalog.=) $1 \
				  AND r.namespace OPERATOR(pg_catalog.=) $2 \
				  AND r.key OPERATOR(pg_catalog.=) $3 \
				  AND ($4::pg_catalog.int8 IS NULL OR observation.revision OPERATOR(pg_catalog.=) $4) \
				  AND observation.existing_format_version OPERATOR(pg_catalog.>=) 1 \
				  AND observation.existing_format_version OPERATOR(pg_catalog.<=) {max_format_version} \
				  AND (observation.existing_expires_at IS NULL OR observation.existing_expires_at OPERATOR(pg_catalog.>) observation.now_micros) \
				RETURNING 1\
			 ) \
			 SELECT observation.existing_format_version, EXISTS (SELECT 1 FROM deleted), admission.* \
			 FROM admission LEFT JOIN observation ON TRUE",
			table = &self.ctx.layout.kv,
			clock = &PgClockMicrosSql,
			max_format_version = &max_format_version,
		);
		owned_portable_query(sql)
			.bind_validated(domain)
			.bind_validated(self.namespace_bytes())
			.bind_validated(key.as_bytes())
			.bind_validated(expected)
	}

	pub(super) fn update_query(
		&self,
		key: &RecordKey,
		update: LiveUpdate<'_>,
	) -> crate::db::PortableQuery {
		let domain = self.domain().as_i16();
		let namespace = self.namespace_bytes();
		let write_format_version = write_format_version();
		let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
		let max_i64 = i64::MAX;
		let (expected, op) = match update {
			LiveUpdate::Metadata(op) => (None, op),
			LiveUpdate::Replace {
				expected,
				expiration,
				..
			} => (Some(expected), expiration),
		};
		let ttl_micros = match op {
			MetadataOp::Touch => None,
			MetadataOp::Expire => Some(0_i64),
			MetadataOp::SetTtl(ttl) => ttl.positive_micros(),
		};

		// The clock must run after the row lock wait. Metadata updates must
		// leave the stored representation out of the statement entirely.
		let mut sql = AuditedSqlBuilder::new();
		sql.push_text(
			"existing AS MATERIALIZED (SELECT format_version, revision, expires_at FROM ",
		);
		sql.push_argument(&self.ctx.layout.kv);
		sql.push_text(
			" WHERE EXISTS (SELECT 1 FROM eligible) AND domain OPERATOR(pg_catalog.=) $1 \
				  AND namespace OPERATOR(pg_catalog.=) $2 \
				  AND key OPERATOR(pg_catalog.=) $3 \
				FOR UPDATE\
			 ), observation AS MATERIALIZED (\
				SELECT existing.*, ",
		);
		sql.push_argument(&PgClockMicrosSql);
		sql.push_text(
			" AS now_micros FROM eligible LEFT JOIN existing ON TRUE\
			 ), updated AS (UPDATE ",
		);
		sql.push_argument(&self.ctx.layout.kv);
		sql.push_text(" r SET format_version = ");
		sql.push_argument(&write_format_version);
		sql.push_text(", revision = DEFAULT, updated_at = observation.now_micros ");
		if matches!(update, LiveUpdate::Replace { .. }) {
			sql.push_text(", schema_version = $6, body = $7 ");
		}
		if !matches!(op, MetadataOp::Touch) {
			sql.push_text(
				", expires_at = CASE WHEN $4::pg_catalog.int8 IS NULL THEN NULL \
				                      ELSE observation.now_micros OPERATOR(pg_catalog.+) $4::pg_catalog.int8 END ",
			);
		}
		sql.push_text(
			"FROM observation \
				WHERE r.domain OPERATOR(pg_catalog.=) $1 \
				  AND r.namespace OPERATOR(pg_catalog.=) $2 \
				  AND r.key OPERATOR(pg_catalog.=) $3 \
				  AND ($5::pg_catalog.int8 IS NULL OR observation.revision OPERATOR(pg_catalog.=) $5) \
				  AND observation.format_version OPERATOR(pg_catalog.>=) 1 \
				  AND observation.format_version OPERATOR(pg_catalog.<=) ",
		);
		sql.push_argument(&max_format_version);
		sql.push_text(
			" AND (observation.expires_at IS NULL OR observation.expires_at OPERATOR(pg_catalog.>) observation.now_micros) \
				  AND ($4::pg_catalog.int8 IS NULL OR observation.now_micros OPERATOR(pg_catalog.<=) (",
		);
		sql.push_argument(&max_i64);
		sql.push_text(" OPERATOR(pg_catalog.-) $4::pg_catalog.int8)) \
				RETURNING r.expires_at, r.updated_at, r.revision\
			 ) \
			 SELECT observation.format_version, observation.revision, observation.expires_at, observation.now_micros, updated.expires_at, updated.updated_at, updated.revision, admission.* \
			 FROM admission LEFT JOIN observation ON TRUE LEFT JOIN updated ON TRUE");
		let mut query = owned_portable_query(sql.finish())
			.bind_validated(domain)
			.bind_validated(namespace)
			.bind_validated(key.as_bytes())
			.bind_validated(ttl_micros)
			.bind_validated(expected);
		if let LiveUpdate::Replace {
			schema_version,
			body,
			..
		} = update
		{
			query = query.bind_validated(schema_version).bind_validated(body);
		}
		query
	}

	pub(super) fn validate_update(
		expected: Option<i64>,
		op: MetadataOp,
		row: LiveUpdateRow,
	) -> Result<Option<(RecordMetadata, i64)>, ParanoidError> {
		let (
			existing_format_version,
			revision,
			existing_expires_at,
			now_micros,
			stored_expires_at,
			stored_updated_at,
			stored_id,
		) = row;
		let Some(format_version) = existing_format_version else {
			return Ok(None);
		};
		check_row_format_version(format_version)?;
		if let Some(updated_at) = stored_updated_at {
			let id = stored_id.ok_or_else(|| {
				ParanoidError::invalid_state("missing revision after record update")
			})?;
			return Ok(Some((
				RecordMetadata {
					expires_at: stored_expires_at.map(StateTimestampMicros::new),
					updated_at: StateTimestampMicros::new(updated_at),
				},
				id,
			)));
		}
		if let MetadataOp::SetTtl(ttl) = op
			&& expected.is_none_or(|id| revision == Some(id))
			&& existing_expires_at.is_none_or(|expires_at_value| now_micros < expires_at_value)
			&& ttl
				.expiration_at(StateTimestampMicros::new(now_micros))
				.is_err()
		{
			return Err(ParanoidError::overflow(
				"KV expiration exceeds the signed timestamp domain",
			));
		}
		Ok(None)
	}

	// -----------------------------------------------------------------------
	// Unified locking & atomic mutation helpers
	// -----------------------------------------------------------------------

	async fn lock_for_mutation(
		&self,
		tx: &mut Tx<'_, Write>,
		key: &RecordKey,
		missing: MissingKeyPolicy,
	) -> Result<(LockBackend, LockedEntry), ParanoidError> {
		let policy = match missing {
			MissingKeyPolicy::Reserve => V1LockPolicy::Reserve,
			MissingKeyPolicy::Observe => V1LockPolicy::Observe,
		};
		if self.uses_v1(tx)? {
			let (table, namespace) = self.v1_target();
			let locked = lock_v1_row(
				tx,
				table,
				namespace,
				key.as_bytes(),
				policy,
				self.labels.mutate,
			)
			.await?;
			let row = locked.row.map(Self::decode_v1_row);
			return Ok((
				LockBackend::V1,
				LockedEntry {
					row,
					observed_at: StateTimestampMicros::new(locked.observed_at),
				},
			));
		}
		self.maybe_lazy_migrate_key(tx, key).await?;
		let slot = match missing {
			MissingKeyPolicy::Reserve => self.v2_lock_or_reserve_for_update(tx, key).await?,
			MissingKeyPolicy::Observe => {
				let (row, observed_at) = self.v2_lock_for_update_raw(tx, key).await?;
				LockedEntry {
					row: match row {
						V2LockedRow::Present(entry) => Some(entry),
						V2LockedRow::Absent | V2LockedRow::Placeholder => None,
					},
					observed_at,
				}
			}
		};
		Ok((LockBackend::V2, slot))
	}

	async fn v2_lock_for_update_raw(
		&self,
		tx: &mut Tx<'_, Write>,
		key: &RecordKey,
	) -> Result<(V2LockedRow, StateTimestampMicros), ParanoidError> {
		let domain = self.domain().as_i16();
		let sql = audited_sql!(
			"WITH locked AS MATERIALIZED (\
				SELECT format_version, schema_version, body, expires_at, updated_at \
				FROM {table} \
				WHERE domain OPERATOR(pg_catalog.=) $1 \
				  AND namespace OPERATOR(pg_catalog.=) $2 \
				  AND key OPERATOR(pg_catalog.=) $3 \
				FOR UPDATE\
			 ) \
			 SELECT l.format_version, l.schema_version, l.body, l.expires_at, l.updated_at, {clock} \
			 FROM (SELECT 1) AS _probe \
			 LEFT JOIN locked l ON TRUE",
			table = &self.ctx.layout.kv,
			clock = &PgClockMicrosSql,
		);
		let (format_version, schema_version, body, expires_at, updated_at, now_micros): EntryObservationRow = tx
			.fetch_one_as(
				self.labels.mutate,
				owned_portable_query(sql)
					.bind_validated(domain)
					.bind_validated(self.namespace_bytes())
					.bind_validated(key.as_bytes()),
			)
			.await?;
		let observed_at = StateTimestampMicros::new(now_micros);
		let row = match format_version {
			None => V2LockedRow::Absent,
			Some(format_version) => {
				check_row_format_version(format_version)?;
				if expires_at == Some(c::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT) {
					V2LockedRow::Placeholder
				} else {
					let body = body
						.ok_or_else(|| {
							ParanoidError::corrupt_record(
								self.record_identity(key),
								"kv row missing body",
							)
						})?
						.0;
					let updated_at = updated_at.ok_or_else(|| {
						ParanoidError::corrupt_record(
							self.record_identity(key),
							"kv row missing updated_at",
						)
					})?;
					V2LockedRow::Present(StoredEntry {
						schema_version,
						body,
						metadata: RecordMetadata {
							expires_at: expires_at.map(StateTimestampMicros::new),
							updated_at: StateTimestampMicros::new(updated_at),
						},
					})
				}
			}
		};
		Ok((row, observed_at))
	}

	async fn v2_lock_or_reserve_for_update(
		&self,
		tx: &mut Tx<'_, Write>,
		key: &RecordKey,
	) -> Result<LockedEntry, ParanoidError> {
		let domain = self.domain().as_i16();
		let namespace = self.namespace_bytes();
		let write_format_version = write_format_version();
		loop {
			let (row, observed_at) = self.v2_lock_for_update_raw(tx, key).await?;
			match row {
				V2LockedRow::Present(entry) => {
					return Ok(LockedEntry {
						row: Some(entry),
						observed_at,
					});
				}
				V2LockedRow::Placeholder => {
					record_v2_absent_lock(
						tx,
						self.ctx.layout.kv.clone(),
						domain,
						namespace,
						key.as_bytes(),
						self.labels.mutate,
					);
					return Ok(LockedEntry {
						row: None,
						observed_at,
					});
				}
				V2LockedRow::Absent => {}
			}
			let insert_sql = audited_sql!(
				"INSERT INTO {table} (\
					domain, namespace, key, format_version, schema_version, body, expires_at, updated_at\
				) VALUES ($1, $2, $3, {write_format_version}, NULL, ''::pg_catalog.bytea, $4, {stmt_clock}) \
				ON CONFLICT (domain, namespace, key) DO NOTHING \
				RETURNING {post_lock_clock}",
				table = &self.ctx.layout.kv,
				write_format_version = &write_format_version,
				stmt_clock = &PgStatementMicrosSql,
				post_lock_clock = &PgClockMicrosSql,
			);
			let inserted_now: Option<i64> = tx
				.fetch_optional_scalar(
					self.labels.mutate,
					owned_portable_query(insert_sql)
						.bind_validated(domain)
						.bind_validated(namespace)
						.bind_validated(key.as_bytes())
						.bind_validated(c::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT),
				)
				.await?;
			if let Some(now_micros) = inserted_now {
				record_v2_absent_lock(
					tx,
					self.ctx.layout.kv.clone(),
					domain,
					namespace,
					key.as_bytes(),
					self.labels.mutate,
				);
				return Ok(LockedEntry {
					row: None,
					observed_at: StateTimestampMicros::new(now_micros),
				});
			}
		}
	}

	async fn apply_locked_write(
		&self,
		tx: &mut Tx<'_, Write>,
		key: &RecordKey,
		backend: &LockBackend,
		had_stored_row: bool,
		write_op: LockedWrite,
	) -> Result<(), ParanoidError> {
		match write_op {
			LockedWrite::KeepExisting => Ok(()),
			LockedWrite::Delete => {
				if !had_stored_row {
					return Ok(());
				}
				match backend {
					LockBackend::V1 => {
						let (table, namespace) = self.v1_target();
						delete_locked_v1_row(
							tx,
							table,
							namespace,
							key.as_bytes(),
							self.labels.mutate,
						)
						.await?;
						Ok(())
					}
					LockBackend::V2 => {
						let domain = self.domain().as_i16();
						let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
						let sql = audited_sql!(
							"DELETE FROM {table} \
							 WHERE domain OPERATOR(pg_catalog.=) $1 \
							   AND namespace OPERATOR(pg_catalog.=) $2 \
							   AND key OPERATOR(pg_catalog.=) $3 \
							   AND format_version OPERATOR(pg_catalog.>=) 1 \
							   AND format_version OPERATOR(pg_catalog.<=) {max_format_version}",
							table = &self.ctx.layout.kv,
							max_format_version = &max_format_version,
						);
						tx.exec(
							self.labels.mutate,
							owned_portable_query(sql)
								.bind_validated(domain)
								.bind_validated(self.namespace_bytes())
								.bind_validated(key.as_bytes()),
						)
						.await?;
						Ok(())
					}
				}
			}
			LockedWrite::Set {
				schema_version,
				body,
				metadata,
			} => {
				self.write_locked_value(
					tx,
					key,
					*backend,
					StoredEntry {
						schema_version,
						body,
						metadata,
					},
					self.labels.mutate,
				)
				.await
			}
		}
	}

	pub(super) async fn write_locked_value(
		&self,
		tx: &mut Tx<'_, Write>,
		key: &RecordKey,
		backend: LockBackend,
		entry: StoredEntry,
		label: &'static str,
	) -> Result<(), ParanoidError> {
		let StoredEntry {
			schema_version,
			body,
			metadata,
		} = entry;
		match backend {
			LockBackend::V1 => {
				let (table, namespace) = self.v1_target();
				let updated = update_locked_v1_row(
					tx,
					table,
					namespace,
					key.as_bytes(),
					&body,
					metadata.expires_at.map(StateTimestampMicros::as_i64),
					metadata.updated_at.as_i64(),
					label,
				)
				.await?;
				if updated {
					Ok(())
				} else {
					Err(ParanoidError::conflict(
						"concurrent write conflicted with atomic KV mutation",
					))
				}
			}
			LockBackend::V2 => {
				let domain = self.domain().as_i16();
				let namespace = self.namespace_bytes();
				let write_format_version = write_format_version();
				let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
				let sql = audited_sql!(
					"UPDATE {table} \
						 SET format_version = {write_format_version}, \
						     schema_version = $4, \
						     body = $5, \
						     expires_at = $6, \
						     revision = DEFAULT, updated_at = $7 \
						 WHERE domain OPERATOR(pg_catalog.=) $1 \
						   AND namespace OPERATOR(pg_catalog.=) $2 \
						   AND key OPERATOR(pg_catalog.=) $3 \
						   AND format_version OPERATOR(pg_catalog.>=) 1 \
						   AND format_version OPERATOR(pg_catalog.<=) {max_format_version} \
						 RETURNING 1::pg_catalog.int4",
					table = &self.ctx.layout.kv,
					write_format_version = &write_format_version,
					max_format_version = &max_format_version,
				);
				let updated: Option<i32> = tx
					.fetch_optional_scalar(
						label,
						owned_portable_query(sql)
							.bind_validated(domain)
							.bind_validated(namespace)
							.bind_validated(key.as_bytes())
							.bind_validated(schema_version)
							.bind_validated(body.as_slice())
							.bind_validated(metadata.expires_at.map(StateTimestampMicros::as_i64))
							.bind_validated(metadata.updated_at.as_i64()),
					)
					.await?;
				if updated.is_some() {
					Ok(())
				} else {
					Err(ParanoidError::conflict(
						"concurrent write conflicted with atomic KV mutation",
					))
				}
			}
		}
	}

	// -----------------------------------------------------------------------
	// Shared decoding & format-fence diagnostics
	// -----------------------------------------------------------------------

	fn decode_live_v1_observation(
		&self,
		observation: crate::upgrade::from_v1::kv::V1KvObservation,
	) -> Result<(Option<StoredEntry>, StateTimestampMicros), ParanoidError> {
		let observed_at = StateTimestampMicros::new(observation.observed_at);
		let Some(row) = observation.row else {
			return Ok((None, observed_at));
		};
		if row
			.expires_at
			.is_some_and(|expires_at_value| observation.observed_at >= expires_at_value)
		{
			return Ok((None, observed_at));
		}
		let entry = Self::decode_v1_row(row);
		Ok((Some(entry), observed_at))
	}

	#[allow(clippy::too_many_arguments)]
	fn decode_v2_observation(
		&self,
		key: &RecordKey,
		format_version: Option<i16>,
		schema_version: Option<i32>,
		body: Option<Bytea>,
		expires_at: Option<i64>,
		updated_at: Option<i64>,
		now_micros: i64,
	) -> Result<(Option<StoredEntry>, StateTimestampMicros), ParanoidError> {
		let observed_at = StateTimestampMicros::new(now_micros);
		let Some(format_version) = format_version else {
			return Ok((None, observed_at));
		};
		check_row_format_version(format_version)?;
		let body = body
			.ok_or_else(|| {
				ParanoidError::corrupt_record(self.record_identity(key), "kv row missing body")
			})?
			.0;
		let updated_at = updated_at.ok_or_else(|| {
			ParanoidError::corrupt_record(self.record_identity(key), "kv row missing updated_at")
		})?;
		let metadata = RecordMetadata {
			expires_at: expires_at.map(StateTimestampMicros::new),
			updated_at: StateTimestampMicros::new(updated_at),
		};
		let value = metadata.is_live_at(observed_at).then_some(StoredEntry {
			schema_version,
			body,
			metadata,
		});
		Ok((value, observed_at))
	}

	pub(super) async fn fail_closed_on_conflicting_format_version<T>(
		&self,
		tx: &mut Tx<'_, Write>,
		key: &RecordKey,
		label: &'static str,
	) -> Result<T, ParanoidError> {
		let domain = self.domain().as_i16();
		let probe_sql = audited_sql!(
			"SELECT format_version \
			 FROM {table} \
			 WHERE domain OPERATOR(pg_catalog.=) $1 \
			   AND namespace OPERATOR(pg_catalog.=) $2 \
			   AND key OPERATOR(pg_catalog.=) $3",
			table = &self.ctx.layout.kv,
		);
		if let Some(format_version) = tx
			.fetch_optional_scalar::<i16>(
				label,
				owned_portable_query(probe_sql)
					.bind_validated(domain)
					.bind_validated(self.namespace_bytes())
					.bind_validated(key.as_bytes()),
			)
			.await?
		{
			check_row_format_version(format_version)?;
		}
		Err(ParanoidError::fenced_by_newer_format_version())
	}
}
