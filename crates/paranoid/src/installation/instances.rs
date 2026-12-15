//! Low-level SQL operations on the 4-column `paranoid_instances` process-liveness table.
//!
//! Each running V2 runtime inserts one row
//! `(instance_id, protocol_version, target_storage_epoch, expires_at)` with a 60-second TTL,
//! refreshes `expires_at` by primary key every 15 seconds in steady-state `V2Native` (and every
//! 1 second during transient `V1Coexisting` / `V2Migrating` rollout transitions), and deletes its
//! row on graceful shutdown.

use std::time::Duration;

use primitives_rs::id::time_sortable::SortableId;

use crate::contract::constants as c;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::{
	AccessMode, Database, DatabaseError, PgIdentifier, Pool, Tx, Write, owned_portable_query,
	run_transaction_write,
};
use crate::installation::layout::PgLayout;
use crate::installation::mode::RuntimeMode;

/// Steady-state interval between primary-key heartbeat refreshes in `paranoid_instances`.
pub(crate) const INSTANCE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// Faster heartbeat interval used while a runtime is actively coexisting with or migrating from
/// legacy v1 tables so fleet-wide mode promotion finishes promptly.
pub(crate) const TRANSITION_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);

/// TTL granted on each `paranoid_instances` registration and heartbeat refresh (60 seconds).
pub(crate) const INSTANCE_TTL_MICROS: i64 = 60_000_000;

/// Returns the `protocol_version` recorded in `paranoid_instances` for `mode`.
pub(crate) const fn protocol_version_for_mode(mode: RuntimeMode) -> i32 {
	match mode {
		RuntimeMode::V1Coexisting => c::PARANOID_PROTOCOL_VERSION_V1_COEXISTING,
		RuntimeMode::V2Migrating => c::PARANOID_PROTOCOL_VERSION_MIGRATING_FROM_V1,
		RuntimeMode::V2Native => c::PARANOID_PROTOCOL_VERSION,
	}
}

/// Inserts or refreshes this runtime instance's row in `paranoid_instances`.
pub(crate) async fn upsert_instance(
	database: impl Database<Write>,
	layout: &PgLayout,
	instance_id: SortableId,
	protocol_version: i32,
	target_storage_epoch: i32,
	label: &'static str,
) -> Result<(), DatabaseError> {
	let ttl_micros = INSTANCE_TTL_MICROS;
	let sql = audited_sql!(
		"INSERT INTO {table} AS registered (instance_id, protocol_version, target_storage_epoch, expires_at) \
		 VALUES ($1, $2, $3, {clock} OPERATOR(pg_catalog.+) {ttl}) \
		 ON CONFLICT (instance_id) DO UPDATE SET \
			protocol_version = GREATEST(registered.protocol_version, EXCLUDED.protocol_version), \
			target_storage_epoch = EXCLUDED.target_storage_epoch, \
			expires_at = EXCLUDED.expires_at",
		table = &layout.instances,
		clock = &PgStatementMicrosSql,
		ttl = &ttl_micros,
	);
	run_transaction_write::<_, DatabaseError>(database, label, async |tx| {
		tx.exec(
			label,
			owned_portable_query(sql.clone())
				.bind_validated(instance_id.as_bytes().as_slice())
				.bind_validated(protocol_version)
				.bind_validated(target_storage_epoch),
		)
		.await
		.map(|_| ())
	})
	.await
}

/// Refreshes an existing registration row in `paranoid_instances`, returning `true` when the row
/// existed and was updated or `false` when the row is absent and requires re-admission.
pub(crate) async fn try_refresh_instance(
	pool: &Pool<Write>,
	layout: &PgLayout,
	instance_id: SortableId,
	protocol_version: i32,
	label: &'static str,
) -> Result<bool, DatabaseError> {
	let ttl = INSTANCE_TTL_MICROS;
	let sql = audited_sql!(
		"UPDATE {table} SET protocol_version = GREATEST(protocol_version, $2), expires_at = {clock} OPERATOR(pg_catalog.+) {ttl} WHERE instance_id OPERATOR(pg_catalog.=) $1",
		table = &layout.instances,
		clock = &PgStatementMicrosSql,
		ttl = &ttl,
	);
	run_transaction_write::<_, DatabaseError>(pool, label, async |tx| {
		tx.exec(
			label,
			owned_portable_query(sql.clone())
				.bind_validated(instance_id.as_bytes().as_slice())
				.bind_validated(protocol_version),
		)
		.await
		.map(|result| result.rows_affected() == 1)
	})
	.await
}

/// Deletes this runtime instance's row from `paranoid_instances` on graceful shutdown.
pub(crate) async fn delete_instance(
	pool: &Pool<Write>,
	layout: &PgLayout,
	instance_id: SortableId,
) -> Result<(), DatabaseError> {
	let sql = audited_sql!(
		"DELETE FROM {table} WHERE instance_id OPERATOR(pg_catalog.=) $1",
		table = &layout.instances,
	);
	run_transaction_write::<_, DatabaseError>(pool, c::DB_INSTANCES_UNREGISTER_LABEL, async |tx| {
		tx.exec(
			c::DB_INSTANCES_UNREGISTER_LABEL,
			owned_portable_query(sql.clone()).bind_validated(instance_id.as_bytes().as_slice()),
		)
		.await
		.map(|_| ())
	})
	.await
}

pub(crate) enum InstanceFence {
	Protocol(i32),
	StorageEpoch(i32),
}

/// Removes expired incompatible registrations before a fence. An update that races
/// this delete either keeps the registration active or must pass admission again.
/// The caller excludes new registrations until it commits the fence.
pub(crate) async fn has_blocking_registrations(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	fence: InstanceFence,
) -> Result<bool, DatabaseError> {
	let (column, minimum, label) = match fence {
		InstanceFence::Protocol(minimum) => (
			c::INSTANCE_PROTOCOL_COLUMN,
			minimum,
			c::DB_INSTANCES_CHECK_BELOW_LABEL,
		),
		InstanceFence::StorageEpoch(minimum) => (
			c::INSTANCE_EPOCH_COLUMN,
			minimum,
			c::DB_INSTANCES_CHECK_EPOCH_LABEL,
		),
	};
	let column = PgIdentifier::new(column).expect("valid instance column");
	let sql = audited_sql!(
		"WITH retired AS (DELETE FROM {table} WHERE {column} OPERATOR(pg_catalog.<) $1 AND expires_at OPERATOR(pg_catalog.<=) {clock} RETURNING instance_id)
		SELECT EXISTS (SELECT 1 FROM {table} AS instance WHERE {column} OPERATOR(pg_catalog.<) $1 AND NOT EXISTS (SELECT 1 FROM retired WHERE retired.instance_id OPERATOR(pg_catalog.=) instance.instance_id))",
		table = &layout.instances, column = &column, clock = &PgStatementMicrosSql,
	);
	tx.fetch_one_scalar(label, owned_portable_query(sql).bind_validated(minimum))
		.await
}

/// Returns whether any unexpired instance row has `protocol_version < target_protocol_version`.
pub(crate) async fn has_live_instances_below(
	tx: &mut Tx<'_, impl AccessMode>,
	layout: &PgLayout,
	target_protocol_version: i32,
) -> Result<bool, DatabaseError> {
	let sql = audited_sql!(
		"SELECT EXISTS (\
			SELECT 1 FROM {table} \
			WHERE protocol_version OPERATOR(pg_catalog.<) $1 \
			  AND expires_at OPERATOR(pg_catalog.>) {clock}\
		)",
		table = &layout.instances,
		clock = &PgStatementMicrosSql,
	);
	tx.fetch_one_scalar(
		c::DB_INSTANCES_CHECK_BELOW_LABEL,
		owned_portable_query(sql).bind_validated(target_protocol_version),
	)
	.await
}

/// Returns whether any unexpired instance row has `target_storage_epoch < target_epoch`.
pub(crate) async fn has_live_instances_below_epoch(
	tx: &mut Tx<'_, impl AccessMode>,
	layout: &PgLayout,
	target_epoch: i32,
) -> Result<bool, DatabaseError> {
	let sql = audited_sql!(
		"SELECT EXISTS (\
			SELECT 1 FROM {table} \
			WHERE target_storage_epoch OPERATOR(pg_catalog.<) $1 \
			  AND expires_at OPERATOR(pg_catalog.>) {clock}\
		)",
		table = &layout.instances,
		clock = &PgStatementMicrosSql,
	);
	tx.fetch_one_scalar(
		c::DB_INSTANCES_CHECK_EPOCH_LABEL,
		owned_portable_query(sql).bind_validated(target_epoch),
	)
	.await
}
