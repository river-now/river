//! Legacy `0.0.1-pre.14` Raw KV and Document coexistence and lazy-migration bridge.

use crate::contract::constants as c;
use crate::db::audited_sql::{PgClockMicrosSql, PgStatementMicrosSql};
use crate::db::bytea::Bytea;
use crate::db::{AccessMode, PgQualifiedTableName, Tx, Write, owned_portable_query};
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::write_format_version;

use crate::records::{RecordKey, StateTimestampMicros};

use crate::upgrade::from_v1::v1_table::delete_row;
use crate::upgrade::from_v1::{V1BridgeError, record_v1_absent_lock};

/// Locking behavior when acquiring a legacy v1 KV row for an update or mutation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum V1LockPolicy {
	/// Reserve a temporary `NULL`-body lock row when the key is absent so concurrent writers serialize.
	Reserve,
	/// Lock an existing row without creating a placeholder when the key is absent.
	Observe,
}

/// One valued KV row read from legacy `paranoid_core` (`b"raw"`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct V1KvRow {
	pub(crate) body: Vec<u8>,
	pub(crate) expires_at: Option<i64>,
	pub(crate) updated_at: i64,
}

/// Observation of one legacy v1 KV row paired with the single-query database clock reading.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct V1KvObservation {
	pub(crate) row: Option<V1KvRow>,
	pub(crate) observed_at: i64,
}

/// Header-only observation of one legacy v1 KV row paired with the single-query database clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct V1KvHeaderObservation {
	/// `(expires_at, updated_at)` when a valued (`body IS NOT NULL`) row exists.
	pub(crate) metadata: Option<(Option<i64>, i64)>,
	pub(crate) observed_at: i64,
}

type RawObservationTuple = (Option<Bytea>, Option<i64>, Option<i64>, i64);

fn observation_from_tuple(
	(body, expires_at, updated_at, observed_at): RawObservationTuple,
) -> Result<V1KvObservation, V1BridgeError> {
	let Some(Bytea(body)) = body else {
		return Ok(V1KvObservation {
			row: None,
			observed_at,
		});
	};
	let updated_at = updated_at.ok_or_else(|| {
		V1BridgeError::Decode("v1 row with non-null body has NULL updated_at".to_owned())
	})?;
	Ok(V1KvObservation {
		row: Some(V1KvRow {
			body,
			expires_at,
			updated_at,
		}),
		observed_at,
	})
}

/// Reads one legacy v1 KV row and the database clock in a single `LEFT JOIN` query, returning
/// `observed_at` even when the key is absent or holds a `NULL`-body lock reservation.
pub(crate) async fn read_v1_row_observation(
	tx: &mut Tx<'_, impl AccessMode>,
	table: &PgQualifiedTableName,
	legacy_namespace: &[u8],
	key: &[u8],
	for_share: bool,
	label: &'static str,
) -> Result<V1KvObservation, V1BridgeError> {
	let sql = if for_share {
		audited_sql!(
			"WITH locked AS MATERIALIZED (\
				SELECT body, expires_at, updated_at \
				FROM {table} \
				WHERE namespace OPERATOR(pg_catalog.=) $1 \
				  AND key OPERATOR(pg_catalog.=) $2 \
				FOR SHARE\
			 ) \
			 SELECT l.body, l.expires_at, l.updated_at, {clock} \
			 FROM (SELECT 1) AS _probe \
			 LEFT JOIN locked l ON TRUE",
			table = table,
			clock = &PgClockMicrosSql,
		)
	} else {
		audited_sql!(
			"WITH observation AS MATERIALIZED (SELECT {clock} AS now_micros) \
			 SELECT r.body, r.expires_at, r.updated_at, observation.now_micros \
			 FROM observation \
			 LEFT JOIN {table} r \
			   ON r.namespace OPERATOR(pg_catalog.=) $1 \
			  AND r.key OPERATOR(pg_catalog.=) $2",
			table = table,
			clock = &PgStatementMicrosSql,
		)
	};
	let tuple: RawObservationTuple = tx
		.fetch_one_as(
			label,
			owned_portable_query(sql)
				.bind_validated(legacy_namespace)
				.bind_validated(key),
		)
		.await?;
	observation_from_tuple(tuple)
}

/// Reads one legacy v1 KV header (without transferring `body` bytes) and the database clock in a
/// single `LEFT JOIN` query.
pub(crate) async fn read_v1_header_observation(
	tx: &mut Tx<'_, impl AccessMode>,
	table: &PgQualifiedTableName,
	legacy_namespace: &[u8],
	key: &[u8],
	label: &'static str,
) -> Result<V1KvHeaderObservation, V1BridgeError> {
	let sql = audited_sql!(
		"WITH observation AS MATERIALIZED (SELECT {clock} AS now_micros) \
		 SELECT (r.body IS NOT NULL), r.expires_at, r.updated_at, observation.now_micros \
		 FROM observation \
		 LEFT JOIN {table} r \
		   ON r.namespace OPERATOR(pg_catalog.=) $1 \
		  AND r.key OPERATOR(pg_catalog.=) $2",
		table = table,
		clock = &PgStatementMicrosSql,
	);
	let (has_body, expires_at, updated_at, observed_at): (
		Option<bool>,
		Option<i64>,
		Option<i64>,
		i64,
	) = tx
		.fetch_one_as(
			label,
			owned_portable_query(sql)
				.bind_validated(legacy_namespace)
				.bind_validated(key),
		)
		.await?;
	if has_body != Some(true) {
		return Ok(V1KvHeaderObservation {
			metadata: None,
			observed_at,
		});
	}
	let updated_at = updated_at.ok_or_else(|| {
		V1BridgeError::Decode("v1 row with non-null body has NULL updated_at".to_owned())
	})?;
	Ok(V1KvHeaderObservation {
		metadata: Some((expires_at, updated_at)),
		observed_at,
	})
}

/// Locks a legacy v1 KV row with `FOR UPDATE` and returns its post-lock observation.
pub(crate) async fn lock_v1_row(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	legacy_namespace: &[u8],
	key: &[u8],
	policy: V1LockPolicy,
	label: &'static str,
) -> Result<V1KvObservation, V1BridgeError> {
	match policy {
		V1LockPolicy::Observe => {
			let sql = audited_sql!(
				"WITH locked AS MATERIALIZED (\
					SELECT body, expires_at, updated_at \
					FROM {table} \
					WHERE namespace OPERATOR(pg_catalog.=) $1 \
					  AND key OPERATOR(pg_catalog.=) $2 \
					FOR UPDATE\
				 ) \
				 SELECT l.body, l.expires_at, l.updated_at, {clock} \
				 FROM (SELECT 1) AS _probe \
				 LEFT JOIN locked l ON TRUE",
				table = table,
				clock = &PgClockMicrosSql,
			);
			let tuple: RawObservationTuple = tx
				.fetch_one_as(
					label,
					owned_portable_query(sql)
						.bind_validated(legacy_namespace)
						.bind_validated(key),
				)
				.await?;
			observation_from_tuple(tuple)
		}
		V1LockPolicy::Reserve => {
			let lock_sql = audited_sql!(
				"WITH locked AS MATERIALIZED (\
					SELECT body, expires_at, updated_at \
					FROM {table} \
					WHERE namespace OPERATOR(pg_catalog.=) $1 \
					  AND key OPERATOR(pg_catalog.=) $2 \
					FOR UPDATE\
				 ) \
				 SELECT body, expires_at, updated_at, {clock} FROM locked",
				table = table,
				clock = &PgClockMicrosSql,
			);
			let reserve_sql = audited_sql!(
				"INSERT INTO {table} (namespace, key, body, expires_at, updated_at, index_fields) \
				 VALUES ($1, $2, NULL, NULL, NULL, '{{}}'::pg_catalog.jsonb) \
				 ON CONFLICT (namespace, key) DO NOTHING \
				 RETURNING {clock}",
				table = table,
				clock = &PgClockMicrosSql,
			);
			loop {
				if let Some(tuple) = tx
					.fetch_optional_as::<RawObservationTuple>(
						label,
						owned_portable_query(&lock_sql)
							.bind_validated(legacy_namespace)
							.bind_validated(key),
					)
					.await?
				{
					let observation = observation_from_tuple(tuple)?;
					if observation.row.is_none() {
						record_v1_absent_lock(tx, table.clone(), legacy_namespace, key, label);
					}
					return Ok(observation);
				}
				if let Some(observed_at) = tx
					.fetch_optional_scalar::<i64>(
						label,
						owned_portable_query(&reserve_sql)
							.bind_validated(legacy_namespace)
							.bind_validated(key),
					)
					.await?
				{
					record_v1_absent_lock(tx, table.clone(), legacy_namespace, key, label);
					return Ok(V1KvObservation {
						row: None,
						observed_at,
					});
				}
			}
		}
	}
}

/// Upserts one legacy v1 KV row in a single statement, returning `Ok(None)` when `ttl_micros`
/// overflows `i64::MAX` at the database clock.
pub(crate) async fn write_v1_row(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	legacy_namespace: &[u8],
	key: &[u8],
	body: &[u8],
	ttl_micros: Option<i64>,
	label: &'static str,
) -> Result<Option<(Option<i64>, i64)>, V1BridgeError> {
	let max_i64 = i64::MAX;
	let sql = audited_sql!(
		"WITH now_clock AS MATERIALIZED (SELECT {clock} AS ts), \
		 written AS (\
			INSERT INTO {table} (namespace, key, body, expires_at, updated_at, index_fields) \
			SELECT $1, $2, $3, \
			       CASE WHEN $4::pg_catalog.int8 IS NULL THEN NULL::pg_catalog.int8 \
			            ELSE now_clock.ts OPERATOR(pg_catalog.+) $4::pg_catalog.int8 END, \
			       now_clock.ts, \
			       '{{}}'::pg_catalog.jsonb \
			FROM now_clock \
			WHERE $4::pg_catalog.int8 IS NULL \
			   OR now_clock.ts OPERATOR(pg_catalog.<=) ({max_i64} OPERATOR(pg_catalog.-) $4::pg_catalog.int8) \
			ON CONFLICT (namespace, key) DO UPDATE SET \
				body = EXCLUDED.body, \
				expires_at = EXCLUDED.expires_at, \
				updated_at = EXCLUDED.updated_at, \
				index_fields = EXCLUDED.index_fields \
			RETURNING expires_at, updated_at\
		 ) \
		 SELECT written.expires_at, written.updated_at, (written.updated_at IS NOT NULL) \
		 FROM now_clock \
		 LEFT JOIN written ON TRUE",
		table = table,
		clock = &PgStatementMicrosSql,
		max_i64 = &max_i64,
	);
	let (expires_at, updated_at, did_write): (Option<i64>, Option<i64>, bool) = tx
		.fetch_one_as(
			label,
			owned_portable_query(sql)
				.bind_validated(legacy_namespace)
				.bind_validated(key)
				.bind_validated(body)
				.bind_validated(ttl_micros),
		)
		.await?;
	if !did_write {
		return Ok(None);
	}
	let updated_at = updated_at.ok_or_else(|| {
		V1BridgeError::Decode("v1 upsert returned NULL updated_at after writing".to_owned())
	})?;
	Ok(Some((expires_at, updated_at)))
}

/// Updates an already-locked legacy v1 row (existing or reserved placeholder).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn update_locked_v1_row(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	legacy_namespace: &[u8],
	key: &[u8],
	body: &[u8],
	expires_at: Option<i64>,
	updated_at: i64,
	label: &'static str,
) -> Result<bool, V1BridgeError> {
	let sql = audited_sql!(
		"UPDATE {table} \
		 SET body = $3, expires_at = $4, updated_at = $5, index_fields = '{{}}'::pg_catalog.jsonb \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) $2 \
		 RETURNING 1::pg_catalog.int4",
		table = table,
	);
	let updated: Option<i32> = tx
		.fetch_optional_scalar(
			label,
			owned_portable_query(sql)
				.bind_validated(legacy_namespace)
				.bind_validated(key)
				.bind_validated(body)
				.bind_validated(expires_at)
				.bind_validated(updated_at),
		)
		.await?;
	Ok(updated.is_some())
}

/// Deletes one valued (`body IS NOT NULL`) legacy v1 KV row and returns whether a row was removed.
pub(crate) async fn delete_v1_row(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	legacy_namespace: &[u8],
	key: &[u8],
	label: &'static str,
) -> Result<bool, V1BridgeError> {
	let sql = audited_sql!(
		"DELETE FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) $2 \
		   AND body IS NOT NULL \
		 RETURNING TRUE",
		table = table,
	);
	let deleted: Option<bool> = tx
		.fetch_optional_scalar(
			label,
			owned_portable_query(sql)
				.bind_validated(legacy_namespace)
				.bind_validated(key),
		)
		.await?;
	Ok(deleted.is_some())
}

/// Deletes an already-locked legacy v1 KV row.
pub(crate) async fn delete_locked_v1_row(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	legacy_namespace: &[u8],
	key: &[u8],
	label: &'static str,
) -> Result<(), V1BridgeError> {
	delete_row(tx, table, legacy_namespace, key, label).await
}

/// Locks one absent or expired candidate in a legacy v1 table before its caller encodes a value
/// for that key.
pub(crate) async fn reserve_legacy_slot(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	candidates: &[RecordKey],
	label: &'static str,
) -> Result<(Option<RecordKey>, StateTimestampMicros), V1BridgeError> {
	let mut remaining: Vec<Vec<u8>> = candidates
		.iter()
		.map(|key| key.as_bytes().to_vec())
		.collect();
	let probe = audited_sql!(
		"WITH absent AS (
			SELECT k FROM pg_catalog.unnest($2::pg_catalog.bytea[]) AS keys(k)
			WHERE NOT EXISTS (SELECT 1 FROM {table} r WHERE r.namespace OPERATOR(pg_catalog.=) $1 AND r.key OPERATOR(pg_catalog.=) k)
			ORDER BY k USING OPERATOR(pg_catalog.<) LIMIT 1
		), available AS (
			SELECT r.key AS k FROM {table} r
			WHERE r.namespace OPERATOR(pg_catalog.=) $1 AND r.key OPERATOR(pg_catalog.=) ANY($2::pg_catalog.bytea[])
			  AND (r.body IS NULL OR r.expires_at OPERATOR(pg_catalog.<=) {clock})
			  AND NOT EXISTS (SELECT 1 FROM absent WHERE k OPERATOR(pg_catalog.<) r.key)
			ORDER BY r.key USING OPERATOR(pg_catalog.<) LIMIT 1 FOR UPDATE OF r SKIP LOCKED
		) SELECT (SELECT k FROM (SELECT k FROM absent UNION ALL SELECT k FROM available) choices ORDER BY k USING OPERATOR(pg_catalog.<) LIMIT 1), {clock}",
		table = table, clock = &PgStatementMicrosSql,
	);
	let reserve = audited_sql!(
		"INSERT INTO {table} AS r (namespace, key, body, expires_at, updated_at, index_fields)
		 VALUES ($1, $2, NULL, NULL, NULL, '{{}}'::pg_catalog.jsonb)
		 ON CONFLICT (namespace, key) DO UPDATE SET key = r.key
		 WHERE r.body IS NULL OR r.expires_at OPERATOR(pg_catalog.<=) {clock}
		 RETURNING body IS NULL, {clock}",
		table = table,
		clock = &PgClockMicrosSql,
	);
	loop {
		let (key, now): (Option<Bytea>, i64) = tx
			.fetch_one_as(
				label,
				owned_portable_query(&probe)
					.bind_validated(namespace)
					.bind_validated(remaining.as_slice()),
			)
			.await?;
		let Some(Bytea(key)) = key else {
			return Ok((None, StateTimestampMicros::new(now)));
		};
		let locked: Option<(bool, i64)> = tx
			.fetch_optional_as(
				label,
				owned_portable_query(&reserve)
					.bind_validated(namespace)
					.bind_validated(key.as_slice()),
			)
			.await?;
		if let Some((empty, now)) = locked {
			if empty {
				record_v1_absent_lock(tx, table.clone(), namespace, &key, label);
			}
			return Ok((Some(RecordKey::new(key)), StateTimestampMicros::new(now)));
		}
		remaining.retain(|candidate| candidate != &key);
		if remaining.is_empty() {
			return Ok((None, StateTimestampMicros::new(now)));
		}
	}
}

/// Atomically moves one Raw KV key from legacy `paranoid_core` into
/// `paranoid_kv` during `V2Migrating`.
pub(crate) async fn lazy_migrate_raw_key(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	key: &[u8],
) -> Result<(), V1BridgeError> {
	let format_version = write_format_version();
	let sql = audited_sql!(
		"WITH moved AS (\
			DELETE FROM {legacy} \
			WHERE namespace OPERATOR(pg_catalog.=) $1 \
			  AND key OPERATOR(pg_catalog.=) $2 \
			RETURNING key, body, expires_at, updated_at\
		) \
		INSERT INTO {v2} (domain, namespace, key, format_version, schema_version, body, expires_at, updated_at) \
		SELECT $3, $4, moved.key, {format_version}, NULL, moved.body, moved.expires_at, moved.updated_at \
		FROM moved \
		WHERE moved.body IS NOT NULL",
		legacy = &ctx.v1_layout.core,
		v2 = &ctx.layout.kv,
		format_version = &format_version,
	);
	tx.exec(
		c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
		owned_portable_query(sql)
			.bind_validated(c::V1_NAMESPACE_RAW_KV)
			.bind_validated(key)
			.bind_validated(c::KV_DOMAIN_RAW)
			.bind_validated(c::CORE_RAW_NAMESPACE),
	)
	.await?;
	Ok(())
}

/// Atomically moves the requested Raw KV keys from legacy `paranoid_core` into
/// `paranoid_kv` during `V2Migrating`.
pub(crate) async fn lazy_migrate_raw_keys(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	keys: &[RecordKey],
) -> Result<(), V1BridgeError> {
	let format_version = write_format_version();
	let sql = audited_sql!(
		"WITH locked AS MATERIALIZED (\
			SELECT namespace, key \
			FROM {legacy} \
			WHERE namespace OPERATOR(pg_catalog.=) $1 \
			  AND key OPERATOR(pg_catalog.=) ANY($4::pg_catalog.bytea[]) \
			ORDER BY key USING OPERATOR(pg_catalog.<) \
			FOR UPDATE\
		), moved AS (\
			DELETE FROM {legacy} AS target \
			USING locked \
			WHERE target.namespace OPERATOR(pg_catalog.=) locked.namespace \
			  AND target.key OPERATOR(pg_catalog.=) locked.key \
			RETURNING target.key, target.body, target.expires_at, target.updated_at\
		) \
		INSERT INTO {v2} (domain, namespace, key, format_version, schema_version, body, expires_at, updated_at) \
		SELECT $2, $3, moved.key, {format_version}, NULL, moved.body, moved.expires_at, moved.updated_at \
		FROM moved \
		WHERE moved.body IS NOT NULL",
		legacy = &ctx.v1_layout.core,
		v2 = &ctx.layout.kv,
		format_version = &format_version,
	);
	tx.exec(
		c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
		owned_portable_query(sql)
			.bind_validated(c::V1_NAMESPACE_RAW_KV)
			.bind_validated(c::KV_DOMAIN_RAW)
			.bind_validated(c::CORE_RAW_NAMESPACE)
			.bind_validated(
				keys.iter()
					.map(|key| key.as_bytes().to_vec())
					.collect::<Vec<_>>(),
			),
	)
	.await?;
	Ok(())
}

/// V1 exposes a single raw collection. No typed or encrypted domain may
/// use its storage during coexistence or import from it during backfill.
pub(crate) fn has_v1_raw_records(domain: crate::kv::entries::KvDomain, namespace: &[u8]) -> bool {
	domain == crate::kv::entries::KvDomain::Raw && namespace == c::CORE_RAW_NAMESPACE
}
