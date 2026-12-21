//! Set-based, paged, slot-acquisition, and cleanup operations on [`Entries`].

use std::num::NonZeroU32;

use primitives_rs::time::sleep_for;

use super::point::LockBackend;
use crate::contract::constants as c;
use crate::db::audited_sql::{PgClockMicrosSql, PgStatementMicrosSql};
use crate::db::bytea::Bytea;
use crate::db::{AuditedSqlBuilder, Database, Pool, Read, Tx, Write, owned_portable_query};
use crate::error::ParanoidError;
use crate::installation::expiry::{ExpiryScope, expire_scoped};
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::mode::RuntimeMode;
use crate::kv::Ttl;
use crate::kv::entries::{Entries, StoredEntry};
use crate::kv::raw::model::types::{
	RecordDeleteBatchRequest, RecordDeleteBatchResult, RecordExpiredCleanupRunRequest,
	RecordExpiredCleanupRunResult, RecordKeyEntry, RecordKeySelection, RecordLiveCount, RecordPage,
	RecordPageOutcome, RecordPageRequest, RecordSelectionDeleteRequest,
	RecordSelectionDeleteResult, RecordSlotResult, RecordWriteResult, SlotSelection,
};
use crate::kv::scan::{PageRow, ScanProjection, ScanSource};
use crate::records::{
	RecordExpiredCleanupCommitted, RecordKey, RecordMetadata, StateTimestampMicros,
};
use crate::upgrade::from_v1::kv::reserve_legacy_slot;

impl Entries {
	pub(crate) async fn get_many(
		&self,
		database: impl Database<Read>,
		keys: &[RecordKey],
	) -> Result<(Vec<Option<StoredEntry>>, StateTimestampMicros), ParanoidError> {
		for key in keys {
			self.validate_key(key)?;
		}
		if self.reads.is_some() {
			for key in keys {
				self.record_read(&database, Some(key));
			}
		}
		self.ctx
			.read_with_evidence(
				database,
				self.labels.get_many,
				self.reads.as_ref(),
				async |tx| {
					let source = ScanSource::for_entries(self, tx).await?;
					let key_bytes: Vec<Vec<u8>> =
						keys.iter().map(|k| k.as_bytes().to_vec()).collect();
					let mut sql = AuditedSqlBuilder::new();
					sql.push_text("WITH observation AS MATERIALIZED (SELECT ");
					sql.push_argument(&PgStatementMicrosSql);
					sql.push_text(
						" AS now_micros), keys AS (SELECT ord::pg_catalog.int8 AS ord, k FROM pg_catalog.unnest(",
					);
					sql.push_parameter(source.next_param());
					sql.push_text(
						"::pg_catalog.bytea[]) WITH ORDINALITY AS t(k, ord)) \
				 SELECT keys.ord, r.format_version, r.schema_version, r.body, \
				        r.expires_at, r.updated_at, ",
					);
					sql.push_text(
						"observation.now_micros FROM keys CROSS JOIN observation LEFT JOIN ",
					);
					source.push_relation(&mut sql, ScanProjection::Values);
					sql.push_text(
						" r ON r.domain OPERATOR(pg_catalog.=) $1 \
				 AND r.namespace OPERATOR(pg_catalog.=) $2 \
				 AND r.key OPERATOR(pg_catalog.=) keys.k \
				 ORDER BY keys.ord USING OPERATOR(pg_catalog.<)",
					);
					let finished = sql.finish();
					let mut query = owned_portable_query(finished)
						.bind_validated(source.domain)
						.bind_validated(source.namespace.as_slice());
					if let Some(namespace) = source.legacy_bind() {
						query = query.bind_validated(namespace);
					}
					type GetManyRow = (
						i64,
						Option<i16>,
						Option<i32>,
						Option<Bytea>,
						Option<i64>,
						Option<i64>,
						i64,
					);
					let rows: Vec<GetManyRow> = tx
						.fetch_all_as(self.labels.get_many, query.bind_validated(key_bytes))
						.await?;
					if rows.len() != keys.len() {
						return Err(ParanoidError::corrupt_record(
							None,
							"get_many returned unexpected row count",
						));
					}
					let observed_at = StateTimestampMicros::new(rows[0].6);
					let mut entries = Vec::with_capacity(rows.len());
					for (
						index,
						(
							ord,
							format_version,
							schema_version,
							body,
							expires_at,
							updated_at,
							row_clock,
						),
					) in rows.into_iter().enumerate()
					{
						if ord != (index as i64) + 1 || row_clock != observed_at.as_i64() {
							return Err(ParanoidError::corrupt_record(
								None,
								"get_many row order or clock mismatch",
							));
						}
						let key = &keys[index];
						self.record_expiry(expires_at, row_clock);
						let entry = match format_version {
							None => None,
							Some(format_version) => {
								check_row_format_version(format_version)?;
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
								let metadata = RecordMetadata {
									expires_at: expires_at.map(StateTimestampMicros::new),
									updated_at: StateTimestampMicros::new(updated_at),
								};
								if metadata.is_live_at(observed_at) {
									Some(StoredEntry {
										schema_version,
										body,
										metadata,
									})
								} else {
									None
								}
							}
						};
						entries.push(entry);
					}
					Ok((entries, observed_at))
				},
			)
			.await
	}

	pub(crate) async fn set_many(
		&self,
		database: impl Database<Write>,
		keys: &[RecordKey],
		schema_version: Option<i32>,
		bodies: &[Vec<u8>],
		ttl: Ttl,
	) -> Result<RecordWriteResult, ParanoidError> {
		for key in keys {
			self.validate_key(key)?;
		}
		let key_bytes: Vec<Vec<u8>> = keys.iter().map(|k| k.as_bytes().to_vec()).collect();
		let max_i64 = i64::MAX;
		let legacy_query_fn = || {
			let (table, namespace) = self.v1_target();
			let sql = audited_sql!(
				"WITH observation AS MATERIALIZED (SELECT {clock} AS now_micros), \
				 written AS (\
					INSERT INTO {table} (namespace, key, body, expires_at, updated_at, index_fields) \
					SELECT $1, i.k, i.b, \
					       CASE WHEN $4::pg_catalog.int8 IS NULL THEN NULL::pg_catalog.int8 \
					            ELSE observation.now_micros OPERATOR(pg_catalog.+) $4::pg_catalog.int8 END, \
					       observation.now_micros, '{{}}'::pg_catalog.jsonb \
					FROM ROWS FROM (pg_catalog.unnest($2::pg_catalog.bytea[]), \
					                pg_catalog.unnest($3::pg_catalog.bytea[])) AS i(k, b) \
					CROSS JOIN observation \
					WHERE $4::pg_catalog.int8 IS NULL \
					   OR observation.now_micros OPERATOR(pg_catalog.<=) ({max_i64} OPERATOR(pg_catalog.-) $4::pg_catalog.int8) \
					ORDER BY i.k USING OPERATOR(pg_catalog.<) \
					ON CONFLICT (namespace, key) DO UPDATE SET \
						body = EXCLUDED.body, \
						expires_at = EXCLUDED.expires_at, \
						updated_at = EXCLUDED.updated_at, \
						index_fields = EXCLUDED.index_fields \
					RETURNING 1\
				 ) \
				 SELECT NULL::pg_catalog.int2, NULL::pg_catalog.int2, observation.now_micros, \
				        (SELECT pg_catalog.count(*)::pg_catalog.int8 FROM written) \
				 FROM observation",
				table = table,
				clock = &PgStatementMicrosSql,
				max_i64 = &max_i64,
			);
			owned_portable_query(sql)
				.bind_validated(namespace)
				.bind_validated(key_bytes.as_slice())
				.bind_validated(bodies)
				.bind_validated(ttl.positive_micros())
		};
		let native_query_fn = || {
			let write_format_version = write_format_version();
			let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
			let sql = audited_sql!(
				"input AS MATERIALIZED (\
					SELECT k, b \
					FROM ROWS FROM (pg_catalog.unnest($3::pg_catalog.bytea[]), pg_catalog.unnest($4::pg_catalog.bytea[])) AS t(k, b) \
					WHERE EXISTS (SELECT 1 FROM eligible) \
					ORDER BY k USING OPERATOR(pg_catalog.<)\
				 ), \
				 existing AS MATERIALIZED (\
					SELECT r.key, r.format_version \
					FROM {table} r \
					JOIN input i ON r.key OPERATOR(pg_catalog.=) i.k \
					WHERE r.domain OPERATOR(pg_catalog.=) $1 \
					  AND r.namespace OPERATOR(pg_catalog.=) $2 \
					ORDER BY r.key USING OPERATOR(pg_catalog.<) \
					FOR UPDATE OF r\
				 ), \
				 observation AS MATERIALIZED (\
					SELECT \
						pg_catalog.max(format_version) AS max_format_version, \
						pg_catalog.min(format_version) AS min_format_version, \
						{clock} AS now_micros FROM existing\
				 ), \
				 upserted AS (\
					INSERT INTO {table} AS target (\
						domain, namespace, key, format_version, schema_version, body, expires_at, updated_at\
					) \
					SELECT \
						$1, \
						$2, \
						i.k, \
						{write_format_version}, \
						$5, \
						i.b, \
						CASE WHEN $6::pg_catalog.int8 IS NULL THEN NULL \
						     ELSE observation.now_micros OPERATOR(pg_catalog.+) $6::pg_catalog.int8 END, \
						observation.now_micros \
					FROM input i \
					CROSS JOIN observation \
					WHERE (observation.min_format_version IS NULL OR observation.min_format_version OPERATOR(pg_catalog.>=) 1) \
					  AND (observation.max_format_version IS NULL OR observation.max_format_version OPERATOR(pg_catalog.<=) {max_format_version}) \
					  AND ($6::pg_catalog.int8 IS NULL OR observation.now_micros OPERATOR(pg_catalog.<=) ({max_i64} OPERATOR(pg_catalog.-) $6::pg_catalog.int8)) \
					ON CONFLICT (domain, namespace, key) DO UPDATE SET \
						format_version = EXCLUDED.format_version, \
						schema_version = EXCLUDED.schema_version, \
						body = EXCLUDED.body, \
						expires_at = EXCLUDED.expires_at, \
						revision = EXCLUDED.revision, updated_at = EXCLUDED.updated_at \
					WHERE target.format_version OPERATOR(pg_catalog.>=) 1 \
					  AND target.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
					RETURNING 1\
				 ) \
				 SELECT observation.min_format_version, observation.max_format_version, observation.now_micros, (SELECT pg_catalog.count(*)::pg_catalog.int8 FROM upserted), admission.* \
				 FROM observation, admission",
				table = &self.ctx.layout.kv,
				clock = &PgClockMicrosSql,
				write_format_version = &write_format_version,
				max_format_version = &max_format_version,
				max_i64 = &max_i64,
			);
			owned_portable_query(sql)
				.bind_validated(self.domain().as_i16())
				.bind_validated(self.namespace_bytes())
				.bind_validated(key_bytes.as_slice())
				.bind_validated(bodies)
				.bind_validated(schema_version)
				.bind_validated(ttl.positive_micros())
		};
		let validate_fn =
			|(minimum, maximum, now_micros, written): (Option<i16>, Option<i16>, i64, i64)| {
				check_format_version_bounds([minimum, maximum])?;
				let observed_at = StateTimestampMicros::new(now_micros);
				let expires_at = ttl.expiration_at(observed_at).map_err(|_| {
					ParanoidError::overflow("KV expiration exceeds the signed timestamp domain")
				})?;
				if usize::try_from(written).ok() != Some(keys.len()) {
					return Err(ParanoidError::fenced_by_newer_format_version());
				}
				Ok(RecordWriteResult::new(
					observed_at,
					RecordMetadata {
						expires_at,
						updated_at: observed_at,
					},
				))
			};
		self.write_many(
			database,
			keys,
			self.labels.set_many,
			legacy_query_fn,
			native_query_fn,
			validate_fn,
		)
		.await
	}

	pub(crate) async fn delete_many(
		&self,
		database: impl Database<Write>,
		keys: &[RecordKey],
	) -> Result<u64, ParanoidError> {
		for key in keys {
			self.validate_key(key)?;
		}
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		crate::records::check_many_record_keys(keys, crate::records::MAX_MANY_RECORD_ENTRIES)?;
		if keys.is_empty() {
			return Ok(0);
		}
		let key_bytes: Vec<Vec<u8>> = keys.iter().map(|k| k.as_bytes().to_vec()).collect();
		let legacy_query_fn = || {
			let (table, namespace) = self.v1_target();
			let sql = audited_sql!(
				"WITH selected AS MATERIALIZED (\
				SELECT key FROM {table} \
				WHERE namespace OPERATOR(pg_catalog.=) $1 \
				  AND key OPERATOR(pg_catalog.=) ANY($2::pg_catalog.bytea[]) \
				  AND body IS NOT NULL \
				ORDER BY key USING OPERATOR(pg_catalog.<) \
				FOR UPDATE\
			 ), deleted AS (\
				DELETE FROM {table} r USING selected s \
				WHERE r.namespace OPERATOR(pg_catalog.=) $1 \
				  AND r.key OPERATOR(pg_catalog.=) s.key \
				RETURNING 1\
			 ) \
			 SELECT NULL::pg_catalog.int2, NULL::pg_catalog.int2, \
			        pg_catalog.count(*)::pg_catalog.int8 \
			 FROM deleted",
				table = table,
			);
			owned_portable_query(sql)
				.bind_validated(namespace)
				.bind_validated(key_bytes.as_slice())
		};
		let native_query_fn = || {
			let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
			let placeholder_expires_at = c::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT;
			let sql = audited_sql!(
				"input AS MATERIALIZED (\
				SELECT k \
				FROM pg_catalog.unnest($3::pg_catalog.bytea[]) AS t(k) \
				WHERE EXISTS (SELECT 1 FROM eligible) \
				ORDER BY k USING OPERATOR(pg_catalog.<)\
			 ), \
			 existing AS MATERIALIZED (\
				SELECT r.domain, r.namespace, r.key, r.format_version \
				FROM {table} r \
				JOIN input i ON r.key OPERATOR(pg_catalog.=) i.k \
				WHERE r.domain OPERATOR(pg_catalog.=) $1 \
				  AND r.namespace OPERATOR(pg_catalog.=) $2 \
				  AND (r.expires_at IS NULL OR r.expires_at OPERATOR(pg_catalog.<>) {placeholder_expires_at}) \
				ORDER BY r.key USING OPERATOR(pg_catalog.<) \
				FOR UPDATE OF r\
			 ), \
			 deleted AS (\
				DELETE FROM {table} r \
				USING existing e \
				WHERE r.domain OPERATOR(pg_catalog.=) e.domain \
				  AND r.namespace OPERATOR(pg_catalog.=) e.namespace \
				  AND r.key OPERATOR(pg_catalog.=) e.key \
				  AND NOT EXISTS (\
					SELECT 1 FROM existing \
					WHERE format_version OPERATOR(pg_catalog.<) 1 \
					   OR format_version OPERATOR(pg_catalog.>) {max_format_version}\
				  ) \
				RETURNING 1\
			 ) \
			 SELECT \
				(SELECT pg_catalog.min(format_version) FROM existing), \
				(SELECT pg_catalog.max(format_version) FROM existing), \
				(SELECT pg_catalog.count(*)::pg_catalog.int8 FROM deleted), admission.* FROM admission",
				table = &self.ctx.layout.kv,
				max_format_version = &max_format_version,
				placeholder_expires_at = &placeholder_expires_at,
			);
			owned_portable_query(sql)
				.bind_validated(self.domain().as_i16())
				.bind_validated(self.namespace_bytes())
				.bind_validated(key_bytes.as_slice())
		};
		let validate_fn = |(minimum, maximum, deleted): (Option<i16>, Option<i16>, i64)| {
			check_format_version_bounds([minimum, maximum])?;
			u64::try_from(deleted)
				.map_err(|_| ParanoidError::invalid_state("negative KV deletion count"))
		};
		self.write_many(
			database,
			keys,
			self.labels.delete_many,
			legacy_query_fn,
			native_query_fn,
			validate_fn,
		)
		.await
	}

	async fn write_many<R, T: crate::db::FromRow>(
		&self,
		database: impl Database<Write>,
		keys: &[RecordKey],
		label: &'static str,
		legacy_query_fn: impl FnOnce() -> crate::db::PortableQuery,
		native_query_fn: impl Fn() -> crate::db::PortableQuery,
		validate_fn: impl FnOnce(T) -> Result<R, ParanoidError>,
	) -> Result<R, ParanoidError> {
		if self.ctx.native_pool(&database).is_some() {
			return self
				.write_single(
					database,
					label,
					async |_| Ok(None),
					native_query_fn,
					async |_, row| validate_fn(row),
				)
				.await;
		}
		// Invisible inserts can conflict after earlier keys were written.
		// A format error after lazy migration must undo the migration as well.
		self.ctx
			.write_with_savepoint(database, label, async |tx| {
				self.track_writes(tx);
				let row = if self.uses_v1(tx)? {
					tx.fetch_one_as(label, legacy_query_fn()).await?
				} else {
					self.maybe_lazy_migrate_keys(tx, keys).await?;
					crate::installation::context::RuntimeContext::write_admitted_point(
						tx,
						label,
						native_query_fn(),
					)
					.await?
				};
				validate_fn(row)
			})
			.await
	}

	pub(crate) async fn count_live(
		&self,
		database: impl Database<Read>,
		selection: &RecordKeySelection,
	) -> Result<RecordLiveCount, ParanoidError> {
		self.validate_selection(selection)?;
		self.record_read(&database, None);
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		self.ctx
			.read_with_evidence(
				database,
				self.labels.count_live,
				self.reads.as_ref(),
				async |tx| {
					let source = ScanSource::for_entries(self, tx).await?;
					let row = source.count(tx, selection, self.labels.count_live).await?;
					// Expired rows can reappear after a backward clock step.
					// Live rows still bound the next retry even after proof loss.
					if row.has_expired_records
						&& let Some(reads) = &self.reads
					{
						reads.unprovable();
					}
					self.record_expiry(row.first_live_expiry_micros, row.observed_at_micros);
					check_format_version_bounds([row.min_format_version, row.max_format_version])?;
					Ok(RecordLiveCount::new(
						row.live_count.max(0) as u64,
						StateTimestampMicros::new(row.observed_at_micros),
					))
				},
			)
			.await
	}

	pub(crate) async fn read_values<T>(
		&self,
		database: impl Database<Read>,
		request: &RecordPageRequest,
		decode_fn: impl Fn(RecordKey, StoredEntry) -> Result<T, ParanoidError>,
	) -> Result<RecordPageOutcome<T>, ParanoidError> {
		self.scan_page(
			database,
			request,
			ScanProjection::Values,
			|key, metadata, body, schema_version| {
				let body = body.ok_or_else(|| {
					ParanoidError::corrupt_record(
						self.record_identity(&key),
						"page row missing body",
					)
				})?;
				decode_fn(
					key,
					StoredEntry {
						schema_version,
						body: body.0,
						metadata,
					},
				)
			},
		)
		.await
	}

	pub(crate) async fn read_key_page(
		&self,
		database: impl Database<Read>,
		request: &RecordPageRequest,
	) -> Result<RecordPageOutcome<RecordKeyEntry>, ParanoidError> {
		self.scan_page(
			database,
			request,
			ScanProjection::Keys,
			|key, metadata, _, _| Ok(RecordKeyEntry::new(key, metadata)),
		)
		.await
	}

	async fn scan_page<T>(
		&self,
		database: impl Database<Read>,
		request: &RecordPageRequest,
		projection: ScanProjection,
		decode_fn: impl Fn(
			RecordKey,
			RecordMetadata,
			Option<Bytea>,
			Option<i32>,
		) -> Result<T, ParanoidError>,
	) -> Result<RecordPageOutcome<T>, ParanoidError> {
		self.validate_selection(request.selection())?;
		let context = self.record_context();
		request.require_context(&context)?;
		self.record_read(&database, None);
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		self.ctx
			.read_with_evidence(
				database,
				self.labels.read_page,
				self.reads.as_ref(),
				async |tx| {
					let source = ScanSource::for_entries(self, tx).await?;
					let rows: Vec<PageRow> = tx
						.fetch_all_as(
							self.labels.read_page,
							source.page_query(request, projection),
						)
						.await?;
					let observed_at = StateTimestampMicros::new(
						rows.first()
							.ok_or_else(|| {
								ParanoidError::corrupt_record(None, "page has no observation time")
							})?
							.observed_at,
					);
					let mut entries = Vec::with_capacity(rows.len());
					let mut payload_size = 0usize;
					let more = rows.len() == request.limit().get() as usize
						|| rows
							.last()
							.is_some_and(|row| row.excess_record_size.is_some());
					let cursor = if more {
						rows.iter()
							.rev()
							.find_map(|row| row.key.as_ref())
							.map(|key| request.continuation(context, RecordKey::new(key.0.clone())))
					} else {
						None
					};
					for row in rows {
						self.record_expiry(row.expires_at, row.observed_at);
						if let Some(format_version) = row.format_version {
							check_row_format_version(format_version)?;
						}
						// Invisible candidates and the empty-scan timestamp have no payload.
						if !row.visible {
							continue;
						}
						if row.format_version.is_none() {
							return Err(ParanoidError::corrupt_record(
								None,
								"page row missing format_version",
							));
						}
						if let Some(required) = row.excess_record_size {
							if row.key.is_some() || row.body.is_some() {
								return Err(ParanoidError::corrupt_record(
									None,
									"over-budget row included payload",
								));
							}
							if entries.is_empty() {
								return Ok(RecordPageOutcome::RecordDoesNotFit {
									required_payload_size: required as usize,
								});
							}
							break;
						}
						let key = row.key.ok_or_else(|| {
							ParanoidError::corrupt_record(None, "page row missing key")
						})?;
						payload_size +=
							key.0.len() + row.body.as_ref().map_or(0, |value| value.0.len());
						let updated_at = row.updated_at.ok_or_else(|| {
							ParanoidError::corrupt_record(None, "page row missing updated_at")
						})?;
						entries.push(decode_fn(
							RecordKey::new(key.0),
							RecordMetadata {
								expires_at: row.expires_at.map(StateTimestampMicros::new),
								updated_at: StateTimestampMicros::new(updated_at),
							},
							row.body,
							row.schema_version,
						)?);
					}
					Ok(RecordPageOutcome::Page(RecordPage::new(
						payload_size,
						entries,
						observed_at,
						cursor,
					)))
				},
			)
			.await
	}

	pub(crate) async fn acquire_slot(
		&self,
		database: impl Database<Write>,
		selection: &SlotSelection,
		prepare_entry_fn: impl FnOnce(&RecordKey) -> Result<(Option<i32>, Vec<u8>), ParanoidError>,
	) -> Result<RecordSlotResult, ParanoidError> {
		for key in selection.sorted_keys() {
			self.validate_key(key)?;
		}
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		if selection.is_empty() {
			return Ok(RecordSlotResult::Empty);
		}
		let label = self.labels.acquire_slot;
		self.ctx
			.write_with_savepoint(database, label, async |tx| {
				self.track_writes(tx);
				let (backend, (key, observed_at)) = if self.uses_v1(tx)? {
					let (table, namespace) = self.v1_target();
					(
						LockBackend::V1,
						reserve_legacy_slot(tx, table, namespace, selection.sorted_keys(), label)
							.await?,
					)
				} else {
					self.maybe_lazy_migrate_keys(tx, selection.sorted_keys())
						.await?;
					(LockBackend::V2, self.reserve_v2_slot(tx, selection).await?)
				};
				let Some(key) = key else {
					return Ok(RecordSlotResult::Unavailable { observed_at });
				};
				let expires_at = selection.ttl().expiration_at(observed_at).map_err(|_| {
					ParanoidError::overflow("KV expiration exceeds the signed timestamp domain")
				})?;
				let metadata = RecordMetadata {
					expires_at,
					updated_at: observed_at,
				};
				let (schema_version, body) = prepare_entry_fn(&key)?;
				self.write_locked_value(
					tx,
					&key,
					backend,
					StoredEntry {
						schema_version,
						body,
						metadata,
					},
					label,
				)
				.await?;
				Ok(RecordSlotResult::Acquired {
					key,
					outcome: RecordWriteResult::new(observed_at, metadata),
				})
			})
			.await
	}

	async fn reserve_v2_slot(
		&self,
		tx: &mut Tx<'_, Write>,
		selection: &SlotSelection,
	) -> Result<(Option<RecordKey>, StateTimestampMicros), ParanoidError> {
		let domain = self.domain().as_i16();
		let namespace = self.namespace_bytes();
		let write_format_version = write_format_version();
		let placeholder = c::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT;
		let candidates: Vec<Vec<u8>> = selection
			.sorted_keys()
			.iter()
			.map(|k| k.as_bytes().to_vec())
			.collect();
		let probe_sql = audited_sql!(
			"WITH observation AS MATERIALIZED (SELECT {clock} AS now_micros), \
			 candidates AS MATERIALIZED (\
				SELECT k \
				FROM pg_catalog.unnest($3::pg_catalog.bytea[]) AS t(k) \
				ORDER BY k USING OPERATOR(pg_catalog.<)\
			 ), \
			 present AS MATERIALIZED (\
				SELECT r.key, r.format_version \
				FROM {table} r \
				JOIN candidates c ON r.key OPERATOR(pg_catalog.=) c.k \
				WHERE r.domain OPERATOR(pg_catalog.=) $1 \
				  AND r.namespace OPERATOR(pg_catalog.=) $2\
			 ), \
			 first_absent AS MATERIALIZED (\
				SELECT c.k \
				FROM candidates c \
				WHERE NOT EXISTS (SELECT 1 FROM present p WHERE p.key OPERATOR(pg_catalog.=) c.k) \
				ORDER BY c.k USING OPERATOR(pg_catalog.<) \
				LIMIT 1\
			 ), \
			 locked_expired AS MATERIALIZED (\
				SELECT r.key, r.format_version \
				FROM {table} r \
				JOIN candidates c ON r.key OPERATOR(pg_catalog.=) c.k \
				CROSS JOIN observation \
				WHERE r.domain OPERATOR(pg_catalog.=) $1 \
				  AND r.namespace OPERATOR(pg_catalog.=) $2 \
				  AND r.expires_at IS NOT NULL \
				  AND r.expires_at OPERATOR(pg_catalog.<=) observation.now_micros \
				  AND NOT EXISTS (\
					SELECT 1 FROM first_absent fa \
					WHERE fa.k OPERATOR(pg_catalog.<) r.key\
				  ) \
				ORDER BY r.key USING OPERATOR(pg_catalog.<) \
				LIMIT 1 \
				FOR UPDATE OF r SKIP LOCKED
			 ), reserved AS (
				INSERT INTO {table} (domain, namespace, key, format_version, body, expires_at, updated_at)
				SELECT $1, $2, k, {write_format_version}, ''::pg_catalog.bytea, {placeholder}, {clock}
				FROM first_absent WHERE NOT EXISTS (SELECT 1 FROM locked_expired)
				ON CONFLICT (domain, namespace, key) DO NOTHING
				RETURNING key
			 ), chosen AS (
				SELECT key, format_version FROM locked_expired
				UNION ALL SELECT key, {write_format_version}::pg_catalog.int2 FROM reserved
			 )
			 SELECT {post_lock_clock},
				(SELECT pg_catalog.min(format_version) FROM present),
				(SELECT pg_catalog.max(format_version) FROM present),
				chosen.key, chosen.format_version, EXISTS (SELECT 1 FROM first_absent)
			 FROM observation LEFT JOIN chosen ON TRUE",
			table = &self.ctx.layout.kv,
			clock = &PgStatementMicrosSql,
			post_lock_clock = &PgClockMicrosSql,
			write_format_version = &write_format_version,
			placeholder = &placeholder,
		);

		// An uncommitted insert can make an apparently free key unavailable.
		// Recheck all candidates in a fresh snapshot before encoding any value.
		loop {
			let (
				now_micros,
				min_format_version,
				max_format_version,
				chosen,
				locked_format_version,
				saw_absent,
			): (
				i64,
				Option<i16>,
				Option<i16>,
				Option<Bytea>,
				Option<i16>,
				bool,
			) = tx
				.fetch_one_as(
					self.labels.acquire_slot,
					owned_portable_query(&probe_sql)
						.bind_validated(domain)
						.bind_validated(namespace)
						.bind_validated(candidates.as_slice()),
				)
				.await?;
			check_format_version_bounds([min_format_version, max_format_version])?;
			if let Some(version) = locked_format_version {
				check_row_format_version(version)?;
			}
			if chosen.is_some() || !saw_absent {
				return Ok((
					chosen.map(|key| RecordKey::new(key.0)),
					StateTimestampMicros::new(now_micros),
				));
			}
		}
	}

	pub(crate) async fn cleanup_expired(
		&self,
		database: impl Database<Write>,
		limit: NonZeroU32,
	) -> Result<u64, ParanoidError> {
		let ctx = &self.ctx;
		let _work = ctx.lifecycle.enter_database_work(&database)?;
		let label = self.labels.cleanup_expired;
		let source = ExpiryScope::Records(self.native_collection());
		if ctx.mode.load() == RuntimeMode::V2Native {
			return Ok(u64::from(
				expire_scoped(database, ctx, source, limit, label)
					.await?
					.deleted,
			));
		}
		ctx.write(database, label, async |tx| {
			self.track_writes(tx);
			let mut remaining = limit;
			let mut deleted = 0;
			let legacy = self.uses_v1(tx)?;
			if legacy || (tx.storage_mode() == RuntimeMode::V2Migrating && self.has_legacy_scope())
			{
				let window =
					expire_scoped(&mut *tx, ctx, ExpiryScope::Legacy, limit, label).await?;
				deleted = window.deleted;
				let Some(left) = NonZeroU32::new(limit.get() - window.examined) else {
					return Ok(u64::from(deleted));
				};
				if legacy {
					return Ok(u64::from(deleted));
				}
				remaining = left;
			}
			let window = expire_scoped(tx, ctx, source, remaining, label).await?;
			Ok(u64::from(deleted + window.deleted))
		})
		.await
	}

	pub(crate) async fn delete_batch(
		&self,
		database: impl Database<Write>,
		request: &RecordDeleteBatchRequest,
	) -> Result<RecordDeleteBatchResult, ParanoidError> {
		self.validate_selection(request.selection())?;
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		// In V2Migrating, delete_step can touch legacy storage before encountering an
		// unsupported format_version in V2 storage. Roll back the whole batch on failure.
		self.ctx
			.write_with_savepoint(database, self.labels.delete_many, async |tx| {
				self.track_writes(tx);
				self.delete_step(tx, request).await
			})
			.await
	}

	pub(crate) async fn delete_selection(
		&self,
		database: impl Database<Write>,
		request: &RecordSelectionDeleteRequest,
	) -> Result<RecordSelectionDeleteResult, ParanoidError> {
		self.validate_selection(request.selection())?;
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		// A later window can encounter an unsupported row format.
		self.ctx
			.write_with_savepoint(database, self.labels.delete_many, async |tx| {
				self.track_writes(tx);
				let mut step = request.batch().clone();
				let mut deleted = 0_u64;
				let mut batches = 0_u64;
				loop {
					let batch = self.delete_step(tx, &step).await?;
					deleted += batch.deleted_count() as u64;
					batches += 1;
					let Some(next) = batch.next else {
						return Ok(RecordSelectionDeleteResult::new(deleted, batches));
					};
					step = next;
				}
			})
			.await
	}

	pub(crate) async fn cleanup_expired_with_delay(
		&self,
		pool: &Pool<Write>,
		request: &RecordExpiredCleanupRunRequest,
	) -> Result<RecordExpiredCleanupRunResult, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let mut shutdown = self.ctx.lifecycle.subscribe_shutdown();
		let mut committed = RecordExpiredCleanupCommitted::empty();
		let mut step = request.batch().clone();
		loop {
			let batch = self
				.delete_batch(pool, &step)
				.await
				.map_err(|error| ParanoidError::cleanup_batch(committed, error))?;
			let deleted = batch.deleted_count();
			let Some(next) = committed.advance(deleted) else {
				return Err(ParanoidError::cleanup_progress_overflow(committed));
			};
			committed = next;
			let Some(next) = batch.next_request() else {
				return Ok(RecordExpiredCleanupRunResult::new(committed, batch));
			};
			step = next.clone();
			let delay = request.delay_between_full_batches();
			if !delay.is_zero() {
				tokio::select! {
					_ = shutdown.wait_for(|stopping| *stopping) => {
						return Err(ParanoidError::cleanup_batch(committed, ParanoidError::runtime_stopped()));
					}
					() = sleep_for(delay) => {}
				}
			}
		}
	}
}

fn check_format_version_bounds(bounds: [Option<i16>; 2]) -> Result<(), ParanoidError> {
	for version in bounds.into_iter().flatten() {
		check_row_format_version(version)?;
	}
	Ok(())
}
