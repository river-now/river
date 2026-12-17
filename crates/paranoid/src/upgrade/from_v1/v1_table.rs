//! Shared SQL helpers for reading, locking, updating, and migrating rows across the five legacy
//! `0.0.1-pre.14` tables (`paranoid_control`, `paranoid_core`, `paranoid_queue`, `paranoid_fleet`,
//! `paranoid_app`) and inserting migrated rows into V2 tables.

use crate::contract::constants as c;
use crate::db::audited_sql::{PgClockMicrosSql, PgStatementMicrosSql};
use crate::db::bytea::Bytea;
use crate::db::{AccessMode, PgQualifiedTableName, Tx, Write, owned_portable_query};
use crate::fleet::gates::hash_gate_permit_token;
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::write_format_version;
use crate::upgrade::from_v1::codec::DecodedV1Slot;
use crate::upgrade::from_v1::{V1BridgeError, record_v1_absent_lock};

// ---------------------------------------------------------------------------
// Single-namespace legacy v1 table helpers
// ---------------------------------------------------------------------------

/// Reads a non-null `body` from one legacy v1 table without locking.
pub(crate) async fn peek_body(
	tx: &mut Tx<'_, impl AccessMode>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	label: &'static str,
) -> Result<Option<Vec<u8>>, V1BridgeError> {
	let sql = audited_sql!(
		"SELECT body FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) $2 \
		   AND body IS NOT NULL",
		table = table,
	);
	let body: Option<Bytea> = tx
		.fetch_optional_scalar(
			label,
			owned_portable_query(sql)
				.bind_validated(namespace)
				.bind_validated(key),
		)
		.await?;
	Ok(body.map(|Bytea(bytes)| bytes))
}

/// Locks a legacy v1 row `FOR UPDATE` and returns its `body` (or `None` when absent or null-body).
pub(crate) async fn lock_body(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	label: &'static str,
) -> Result<Option<Vec<u8>>, V1BridgeError> {
	let sql = audited_sql!(
		"SELECT body FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) $2 \
		 FOR UPDATE",
		table = table,
	);
	let row: Option<(Option<Bytea>,)> = tx
		.fetch_optional_as(
			label,
			owned_portable_query(sql)
				.bind_validated(namespace)
				.bind_validated(key),
		)
		.await?;
	Ok(row.and_then(|(body,)| body.map(|Bytea(bytes)| bytes)))
}

/// Locks a legacy v1 row `FOR UPDATE` and reads post-lock `clock_timestamp()` in one query.
///
/// Returns `None` when no row exists for `(namespace, key)`, or `Some((body, observed_at))`
/// when a row (valued or placeholder) was locked.
pub(crate) async fn lock_body_with_clock(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	label: &'static str,
) -> Result<Option<(Option<Vec<u8>>, i64)>, V1BridgeError> {
	let sql = audited_sql!(
		"WITH locked AS MATERIALIZED ( \
			SELECT body FROM {table} \
			WHERE namespace OPERATOR(pg_catalog.=) $1 \
			  AND key OPERATOR(pg_catalog.=) $2 \
			FOR UPDATE \
		 ) \
		 SELECT body, {clock} FROM locked",
		table = table,
		clock = &PgClockMicrosSql,
	);
	let row: Option<(Option<Bytea>, i64)> = tx
		.fetch_optional_as(
			label,
			owned_portable_query(sql)
				.bind_validated(namespace)
				.bind_validated(key),
		)
		.await?;
	Ok(row.map(|(body, observed_at)| (body.map(|Bytea(bytes)| bytes), observed_at)))
}

/// Locks an existing or reserved legacy v1 row `FOR UPDATE` and returns `(body, expires_at, clock)`.
pub(crate) async fn lock_body_expires_with_clock(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	label: &'static str,
) -> Result<(Option<Vec<u8>>, Option<i64>, i64), V1BridgeError> {
	let sql = audited_sql!(
		"WITH locked AS MATERIALIZED ( \
			SELECT body, expires_at FROM {table} \
			WHERE namespace OPERATOR(pg_catalog.=) $1 \
			  AND key OPERATOR(pg_catalog.=) $2 \
			FOR UPDATE \
		 ) \
		 SELECT body, expires_at, {clock} FROM locked",
		table = table,
		clock = &PgClockMicrosSql,
	);
	let (body, expires_at, observed_at): (Option<Bytea>, Option<i64>, i64) = tx
		.fetch_one_as(
			label,
			owned_portable_query(sql)
				.bind_validated(namespace)
				.bind_validated(key),
		)
		.await?;
	Ok((body.map(|Bytea(bytes)| bytes), expires_at, observed_at))
}

/// Inserts a `NULL`-body reservation row if `(namespace, key)` is absent so concurrent writers
/// serialize on the key.
pub(crate) async fn reserve_placeholder(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	label: &'static str,
) -> Result<(), V1BridgeError> {
	let sql = audited_sql!(
		"INSERT INTO {table} (namespace, key, body, expires_at, updated_at, index_fields) \
		 VALUES ($1, $2, NULL::pg_catalog.bytea, NULL::pg_catalog.int8, NULL::pg_catalog.int8, '{{}}'::pg_catalog.jsonb) \
		 ON CONFLICT (namespace, key) DO NOTHING",
		table = table,
	);
	tx.exec(
		label,
		owned_portable_query(sql)
			.bind_validated(namespace)
			.bind_validated(key),
	)
	.await?;
	Ok(())
}

/// Deletes an unused `NULL`-body reservation row for `(namespace, key)`.
pub(crate) async fn cleanup_placeholder(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	label: &'static str,
) -> Result<(), V1BridgeError> {
	let sql = audited_sql!(
		"DELETE FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) $2 \
		   AND body IS NULL",
		table = table,
	);
	tx.exec(
		label,
		owned_portable_query(sql)
			.bind_validated(namespace)
			.bind_validated(key),
	)
	.await?;
	Ok(())
}

/// Locks `(namespace, key)` `FOR UPDATE`, inserting a `NULL`-body placeholder registered for
/// before-commit cleanup if the key is absent, and returns any existing non-null `body`.
pub(crate) async fn reserve_and_lock_placeholder(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	label: &'static str,
) -> Result<Option<Vec<u8>>, V1BridgeError> {
	let lock_sql = audited_sql!(
		"SELECT body FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) $2 \
		 FOR UPDATE",
		table = table,
	);
	let reserve_sql = audited_sql!(
		"INSERT INTO {table} (namespace, key, body, expires_at, updated_at, index_fields) \
		 VALUES ($1, $2, NULL::pg_catalog.bytea, NULL::pg_catalog.int8, NULL::pg_catalog.int8, '{{}}'::pg_catalog.jsonb) \
		 ON CONFLICT (namespace, key) DO NOTHING \
		 RETURNING 1::pg_catalog.int4",
		table = table,
	);
	loop {
		if let Some((body,)) = tx
			.fetch_optional_as::<(Option<Bytea>,)>(
				label,
				owned_portable_query(&lock_sql)
					.bind_validated(namespace)
					.bind_validated(key),
			)
			.await?
		{
			if let Some(Bytea(bytes)) = body {
				return Ok(Some(bytes));
			}
			record_v1_absent_lock(tx, table.clone(), namespace, key, label);
			return Ok(None);
		}
		if tx
			.fetch_optional_scalar::<i32>(
				label,
				owned_portable_query(&reserve_sql)
					.bind_validated(namespace)
					.bind_validated(key),
			)
			.await?
			.is_some()
		{
			record_v1_absent_lock(tx, table.clone(), namespace, key, label);
			return Ok(None);
		}
	}
}

/// Inserts a new permanent row (no expiry) with optional projection `index_fields`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn insert_permanent_row(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	body: &[u8],
	updated_at: i64,
	index_fields: Option<&serde_json::Value>,
	label: &'static str,
) -> Result<(), V1BridgeError> {
	let empty;
	let fields = match index_fields {
		Some(fields) => fields,
		None => {
			empty = serde_json::Value::Object(serde_json::Map::new());
			&empty
		}
	};
	let sql = audited_sql!(
		"INSERT INTO {table} (namespace, key, body, expires_at, updated_at, index_fields) \
		 VALUES ($1, $2, $3, NULL::pg_catalog.int8, $4, $5)",
		table = table,
	);
	tx.exec(
		label,
		owned_portable_query(sql)
			.bind_validated(namespace)
			.bind_validated(key)
			.bind_validated(body)
			.bind_validated(updated_at)
			.bind_validated(fields),
	)
	.await?;
	Ok(())
}

/// Inserts a permanent row at PostgreSQL's statement clock if `(namespace, key)` is absent,
/// returning `true` when this statement inserted the row.
pub(crate) async fn insert_permanent_row_if_absent_now(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	body: &[u8],
	label: &'static str,
) -> Result<bool, V1BridgeError> {
	let sql = audited_sql!(
		"INSERT INTO {table} (namespace, key, body, expires_at, updated_at, index_fields) \
		 VALUES ($1, $2, $3, NULL::pg_catalog.int8, {clock}, '{{}}'::pg_catalog.jsonb) \
		 ON CONFLICT (namespace, key) DO NOTHING",
		table = table,
		clock = &PgStatementMicrosSql,
	);
	let query_result = tx
		.exec(
			label,
			owned_portable_query(sql)
				.bind_validated(namespace)
				.bind_validated(key)
				.bind_validated(body),
		)
		.await?;
	Ok(query_result.rows_affected() == 1)
}

/// Upserts a row with explicit `expires_at` and `updated_at` and empty `index_fields`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn upsert_row(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	body: &[u8],
	expires_at: Option<i64>,
	updated_at: i64,
	label: &'static str,
) -> Result<(), V1BridgeError> {
	let sql = audited_sql!(
		"INSERT INTO {table} (namespace, key, body, expires_at, updated_at, index_fields) \
		 VALUES ($1, $2, $3, $4, $5, '{{}}'::pg_catalog.jsonb) \
		 ON CONFLICT (namespace, key) DO UPDATE SET \
			body = EXCLUDED.body, \
			expires_at = EXCLUDED.expires_at, \
			updated_at = EXCLUDED.updated_at, \
			index_fields = EXCLUDED.index_fields",
		table = table,
	);
	tx.exec(
		label,
		owned_portable_query(sql)
			.bind_validated(namespace)
			.bind_validated(key)
			.bind_validated(body)
			.bind_validated(expires_at)
			.bind_validated(updated_at),
	)
	.await?;
	Ok(())
}

/// Upserts a permanent row (no expiry) with explicit `updated_at` and empty `index_fields`.
pub(crate) async fn upsert_permanent_row(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	body: &[u8],
	updated_at: i64,
	label: &'static str,
) -> Result<(), V1BridgeError> {
	upsert_row(tx, table, namespace, key, body, None, updated_at, label).await
}

/// Upserts a permanent row stamped with PostgreSQL's statement clock (`statement_timestamp()`).
pub(crate) async fn upsert_permanent_row_now(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	body: &[u8],
	label: &'static str,
) -> Result<(), V1BridgeError> {
	let sql = audited_sql!(
		"INSERT INTO {table} (namespace, key, body, expires_at, updated_at, index_fields) \
		 VALUES ($1, $2, $3, NULL::pg_catalog.int8, {clock}, '{{}}'::pg_catalog.jsonb) \
		 ON CONFLICT (namespace, key) DO UPDATE SET \
			body = EXCLUDED.body, \
			expires_at = NULL::pg_catalog.int8, \
			updated_at = EXCLUDED.updated_at, \
			index_fields = EXCLUDED.index_fields",
		table = table,
		clock = &PgStatementMicrosSql,
	);
	tx.exec(
		label,
		owned_portable_query(sql)
			.bind_validated(namespace)
			.bind_validated(key)
			.bind_validated(body),
	)
	.await?;
	Ok(())
}

/// Upserts a permanent row stamped with PostgreSQL's post-authority `clock_timestamp()`.
pub(crate) async fn upsert_permanent_row_clock_now(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	body: &[u8],
	label: &'static str,
) -> Result<(), V1BridgeError> {
	let sql = audited_sql!(
		"INSERT INTO {table} (namespace, key, body, expires_at, updated_at, index_fields) \
		 VALUES ($1, $2, $3, NULL::pg_catalog.int8, {clock}, '{{}}'::pg_catalog.jsonb) \
		 ON CONFLICT (namespace, key) DO UPDATE SET \
			body = EXCLUDED.body, \
			expires_at = EXCLUDED.expires_at, \
			updated_at = EXCLUDED.updated_at, \
			index_fields = EXCLUDED.index_fields",
		table = table,
		clock = &PgClockMicrosSql,
	);
	tx.exec(
		label,
		owned_portable_query(sql)
			.bind_validated(namespace)
			.bind_validated(key)
			.bind_validated(body),
	)
	.await?;
	Ok(())
}

/// Updates an existing permanent row (no expiry) with optional projection `index_fields`,
/// returning `rows_affected()`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn update_permanent_row(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	body: &[u8],
	updated_at: i64,
	index_fields: Option<&serde_json::Value>,
	label: &'static str,
) -> Result<u64, V1BridgeError> {
	let empty;
	let fields = match index_fields {
		Some(fields) => fields,
		None => {
			empty = serde_json::Value::Object(serde_json::Map::new());
			&empty
		}
	};
	let sql = audited_sql!(
		"UPDATE {table} \
		 SET body = $3, expires_at = NULL::pg_catalog.int8, updated_at = $4, index_fields = $5 \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) $2",
		table = table,
	);
	let query_result = tx
		.exec(
			label,
			owned_portable_query(sql)
				.bind_validated(namespace)
				.bind_validated(key)
				.bind_validated(body)
				.bind_validated(updated_at)
				.bind_validated(fields),
		)
		.await?;
	Ok(query_result.rows_affected())
}

/// Deletes a legacy v1 row for `(namespace, key)`.
pub(crate) async fn delete_row(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	label: &'static str,
) -> Result<(), V1BridgeError> {
	let sql = audited_sql!(
		"DELETE FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) $2",
		table = table,
	);
	tx.exec(
		label,
		owned_portable_query(sql)
			.bind_validated(namespace)
			.bind_validated(key),
	)
	.await?;
	Ok(())
}

/// Deletes `(namespace, key)` and returns its non-null `body` when present.
pub(crate) async fn delete_row_returning_body(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	label: &'static str,
) -> Result<Option<Vec<u8>>, V1BridgeError> {
	let sql = audited_sql!(
		"DELETE FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) $2 \
		 RETURNING body",
		table = table,
	);
	let row: Option<(Option<Bytea>,)> = tx
		.fetch_optional_as(
			label,
			owned_portable_query(sql)
				.bind_validated(namespace)
				.bind_validated(key),
		)
		.await?;
	Ok(row.and_then(|(body,)| body.map(|Bytea(bytes)| bytes)))
}

/// Deletes `(namespace, key)` and returns `(body, updated_at)` when a valued row was removed.
pub(crate) async fn delete_row_returning_body_updated_at(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	row_kind: &str,
) -> Result<Option<(Vec<u8>, i64)>, V1BridgeError> {
	let sql = audited_sql!(
		"DELETE FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) $2 \
		 RETURNING body, updated_at",
		table = table,
	);
	let row: Option<(Option<Bytea>, Option<i64>)> = tx
		.fetch_optional_as(
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			owned_portable_query(sql)
				.bind_validated(namespace)
				.bind_validated(key),
		)
		.await?;
	let Some((Some(Bytea(body)), updated_at)) = row else {
		return Ok(None);
	};
	let updated_at = updated_at.ok_or_else(|| {
		V1BridgeError::Decode(format!("v1 {row_kind} row with body has NULL updated_at"))
	})?;
	Ok(Some((body, updated_at)))
}

// ---------------------------------------------------------------------------
// V1 application rows
// ---------------------------------------------------------------------------

/// Reads a valued row by namespace and key along with statement clock.
pub(crate) async fn read_app_row(
	tx: &mut Tx<'_, impl AccessMode>,
	app: &PgQualifiedTableName,
	namespace: Option<&[u8]>,
	key: &[u8],
	label: &'static str,
) -> Result<Option<(Vec<u8>, Option<i64>, Option<i64>, i64)>, V1BridgeError> {
	let Some(namespace) = namespace else {
		return Ok(None);
	};
	let sql = audited_sql!(
		"SELECT body, expires_at, updated_at, {clock} FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) $2 \
		   AND body IS NOT NULL",
		table = app,
		clock = &PgStatementMicrosSql,
	);
	let row: Option<(Bytea, Option<i64>, Option<i64>, i64)> = tx
		.fetch_optional_as(
			label,
			owned_portable_query(sql)
				.bind_validated(namespace)
				.bind_validated(key),
		)
		.await?;
	Ok(
		row.map(|(Bytea(body), expires_at, updated_at, now_micros)| {
			(body, expires_at, updated_at, now_micros)
		}),
	)
}

/// Locks a valued row by namespace and key `FOR UPDATE` and reads
/// post-lock `clock_timestamp()`.
pub(crate) async fn lock_existing_app_row(
	tx: &mut Tx<'_, Write>,
	app: &PgQualifiedTableName,
	namespace: Option<&[u8]>,
	key: &[u8],
	label: &'static str,
) -> Result<Option<(Vec<u8>, Vec<u8>, Option<i64>, i64)>, V1BridgeError> {
	let Some(namespace) = namespace else {
		return Ok(None);
	};
	let sql = audited_sql!(
		"WITH locked AS MATERIALIZED ( \
			SELECT namespace, body, updated_at FROM {table} \
			WHERE namespace OPERATOR(pg_catalog.=) $1 \
			  AND key OPERATOR(pg_catalog.=) $2 \
			  AND body IS NOT NULL \
			FOR UPDATE \
		 ) \
		 SELECT namespace, body, updated_at, {clock} FROM locked",
		table = app,
		clock = &PgClockMicrosSql,
	);
	let row: Option<(Bytea, Bytea, Option<i64>, i64)> = tx
		.fetch_optional_as(
			label,
			owned_portable_query(sql)
				.bind_validated(namespace)
				.bind_validated(key),
		)
		.await?;
	Ok(
		row.map(|(Bytea(namespace), Bytea(body), updated_at, now_micros)| {
			(namespace, body, updated_at, now_micros)
		}),
	)
}

/// Inserts an initial `paranoid_app` row (or fills a `NULL`-body reservation row) stamped with
/// PostgreSQL's statement clock without overwriting an existing valued row.
pub(crate) async fn init_app_row_if_absent_now(
	tx: &mut Tx<'_, Write>,
	app: &PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	body: &[u8],
	label: &'static str,
) -> Result<(), V1BridgeError> {
	let sql = audited_sql!(
		"INSERT INTO {table} AS existing (namespace, key, body, expires_at, updated_at, index_fields) \
		 VALUES ($1, $2, $3, NULL::pg_catalog.int8, {clock}, '{{}}'::pg_catalog.jsonb) \
		 ON CONFLICT (namespace, key) DO UPDATE SET \
			body = EXCLUDED.body, \
			expires_at = NULL::pg_catalog.int8, \
			updated_at = EXCLUDED.updated_at, \
			index_fields = EXCLUDED.index_fields \
		 WHERE existing.body IS NULL",
		table = app,
		clock = &PgStatementMicrosSql,
	);
	tx.exec(
		label,
		owned_portable_query(sql)
			.bind_validated(namespace)
			.bind_validated(key)
			.bind_validated(body),
	)
	.await?;
	Ok(())
}

/// Deletes a valued `paranoid_app` row by namespace and key for lazy migration,
/// returning `(body, expires_at, updated_at, now_micros)`.
pub(crate) async fn delete_app_row_returning(
	tx: &mut Tx<'_, Write>,
	app: &PgQualifiedTableName,
	namespace: Option<&[u8]>,
	key: &[u8],
	row_kind: &str,
) -> Result<Option<(Vec<u8>, Option<i64>, i64, i64)>, V1BridgeError> {
	let Some(namespace) = namespace else {
		return Ok(None);
	};
	let sql = audited_sql!(
		"DELETE FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) $2 \
		   AND body IS NOT NULL \
		 RETURNING body, expires_at, updated_at, {clock}",
		table = app,
		clock = &PgStatementMicrosSql,
	);
	let row: Option<(Bytea, Option<i64>, Option<i64>, i64)> = tx
		.fetch_optional_as(
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			owned_portable_query(sql)
				.bind_validated(namespace)
				.bind_validated(key),
		)
		.await?;
	let Some((Bytea(body), expires_at, updated_at, now_micros)) = row else {
		return Ok(None);
	};
	let updated_at = updated_at.ok_or_else(|| {
		V1BridgeError::Decode(format!(
			"v1 {row_kind} row with non-null body has NULL updated_at"
		))
	})?;
	Ok(Some((body, expires_at, updated_at, now_micros)))
}

// ---------------------------------------------------------------------------
// Shared V2 row-migration insert helpers (one per V2 table)
// ---------------------------------------------------------------------------

/// Inserts a migrated counter, cache epoch, or queue pause.
pub(crate) async fn insert_migrated_counter_row(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	domain: i16,
	key: &str,
	value: i64,
	updated_at: i64,
) -> Result<(), V1BridgeError> {
	let format_version = write_format_version();
	let sql = audited_sql!(
		"INSERT INTO {table} (domain, key, format_version, value, updated_at) \
		 VALUES ({domain}, $1, {format_version}, $2, $3)",
		table = &ctx.layout.counters,
		domain = &domain,
		format_version = &format_version,
	);
	tx.exec(
		c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
		owned_portable_query(sql)
			.bind_validated(key)
			.bind_validated(value)
			.bind_validated(updated_at),
	)
	.await
	.map(|_| ())
	.map_err(V1BridgeError::Database)
}

/// Inserts a migrated core raw record or cache entry.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn insert_migrated_kv_row(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	domain: i16,
	namespace: &[u8],
	key: &[u8],
	schema_version: Option<i32>,
	epoch: Option<i64>,
	body: &[u8],
	expires_at: Option<i64>,
	updated_at: i64,
) -> Result<(), V1BridgeError> {
	let format_version = write_format_version();
	let sql = audited_sql!(
		"INSERT INTO {table} (\
			domain, namespace, key, format_version, schema_version, epoch, body, expires_at, updated_at\
		) VALUES ($1, $2, $3, {format_version}, $4, $5, $6, $7, $8)",
		table = &ctx.layout.kv,
		format_version = &format_version,
	);
	tx.exec(
		c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
		owned_portable_query(sql)
			.bind_validated(domain)
			.bind_validated(namespace)
			.bind_validated(key)
			.bind_validated(schema_version)
			.bind_validated(epoch)
			.bind_validated(body)
			.bind_validated(expires_at)
			.bind_validated(updated_at),
	)
	.await
	.map(|_| ())
	.map_err(V1BridgeError::Database)
}

/// Copies live throttler permits and hashes each capability token for V2 storage.
pub(crate) async fn insert_migrated_throttler_permits(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,

	gate_key: &str,
	slots: &[DecodedV1Slot],
	now_micros: i64,
) -> Result<(), V1BridgeError> {
	let format_version = write_format_version();
	let sql = audited_sql!(
		"INSERT INTO {table} (\
			gate_kind, gate_key, slot_index, format_version, holder_id, token_hash, expires_at, updated_at\
		) VALUES ({gate_kind}, $1, $2, {format_version}, $3, $4, $5, $6)",
		table = &ctx.layout.gate_permits,
		gate_kind = &c::GATE_KIND_THROTTLER,
		format_version = &format_version,
	);
	for slot in slots {
		if slot.expires_at <= now_micros {
			continue;
		}
		let token_hash = hash_gate_permit_token(&slot.capability_token);
		tx.exec(
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			owned_portable_query(&sql)
				.bind_validated(gate_key.as_bytes())
				.bind_validated(slot.slot_index)
				.bind_validated(slot.holder_id.as_str())
				.bind_validated(token_hash.as_slice())
				.bind_validated(slot.expires_at)
				.bind_validated(slot.updated_at),
		)
		.await?;
	}
	Ok(())
}
