//! Bounded, resumable backfill from the five legacy `0.0.1-pre.14` tables into V2 dedicated typed
//! tables.
//!
//! Concurrent moves serialize on the legacy row lock. Only the transaction
//! that deleted the source may insert the destination. A conflicting destination
//! must abort the batch so neither copy is lost.

use crate::installation::mode::RuntimeMode;
use std::sync::Arc;

use crate::contract::constants as c;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::bytea::Bytea;
use crate::db::{AccessMode, Tx, Write, owned_portable_query};
use crate::error::ParanoidError;

use crate::installation::context::RuntimeContext;
use crate::installation::layout::V1LegacyLayout;
use crate::installation::mode::V1AppScopeKind;
use crate::upgrade::from_v1::V1BridgeError;
use crate::upgrade::from_v1::cache::insert_migrated_cache_entry;
use crate::upgrade::from_v1::codec::{
	decode_cache_entry_body, decode_cache_epoch_body, decode_cache_epoch_key, decode_counter_body,
	decode_lease_body, decode_queue_dead_letter_body, decode_queue_job_body,
	decode_queue_pause_body, decode_throttler_body, decode_v1_throttler_key,
};
use crate::upgrade::from_v1::fleet::{LeaseIdentity, insert_migrated_lease, native_lease_identity};

use crate::upgrade::from_v1::queue::{
	migrate_decoded_queue_dead_letter, migrate_decoded_queue_job,
};
use crate::upgrade::from_v1::throttler::insert_migrated_throttler;
use crate::upgrade::from_v1::v1_table::{insert_migrated_counter_row, insert_migrated_kv_row};

type BackfillRow = (Bytea, Bytea, Option<Bytea>, Option<i64>, Option<i64>, i64);

/// Explicit stage progression for bounded legacy-table backfill.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BackfillStage {
	Core,
	Fleet,
	QueueJobs,
	QueueDeadLetters,
	QueuePauses,
	QueueCleanup,
	App,
	ComponentSchemas,
	Done,
}

impl BackfillStage {
	fn next(self) -> Self {
		match self {
			Self::Core => Self::Fleet,
			Self::Fleet => Self::QueueJobs,
			Self::QueueJobs => Self::QueueDeadLetters,
			Self::QueueDeadLetters => Self::QueuePauses,
			Self::QueuePauses => Self::QueueCleanup,
			Self::QueueCleanup => Self::App,
			Self::App => Self::ComponentSchemas,
			Self::ComponentSchemas | Self::Done => Self::Done,
		}
	}
}

fn require_updated_at(updated_at: Option<i64>, what: &str) -> Result<i64, ParanoidError> {
	updated_at.ok_or_else(|| {
		ParanoidError::invalid_state(format!(
			"v1 {what} row with non-null body has NULL updated_at"
		))
	})
}

/// Returns whether any of the four legacy `0.0.1-pre.14` data tables (`paranoid_core`,
/// `paranoid_queue`, `paranoid_fleet`, `paranoid_app`) still contain migratable rows.
///
/// Valued `V1_NAMESPACE_COMPONENT_SCHEMAS` rows in `paranoid_core` are excluded because
/// a separate stage archives those rows before table retirement.
pub(crate) async fn has_remaining_migratable_legacy_rows(
	tx: &mut Tx<'_, impl AccessMode>,
	v1: &V1LegacyLayout,
) -> Result<bool, V1BridgeError> {
	let sql = audited_sql!(
		"SELECT EXISTS (SELECT 1 FROM {core} WHERE namespace OPERATOR(pg_catalog.<>) $1 OR body IS NULL) \
		 OR EXISTS (SELECT 1 FROM {queue}) \
		 OR EXISTS (SELECT 1 FROM {fleet}) \
		 OR EXISTS (SELECT 1 FROM {app})",
		core = &v1.core,
		queue = &v1.queue,
		fleet = &v1.fleet,
		app = &v1.app,
	);
	tx.fetch_one_scalar(
		c::DB_UPGRADE_INSPECT_LABEL,
		owned_portable_query(sql).bind_validated(c::V1_NAMESPACE_COMPONENT_SCHEMAS),
	)
	.await
	.map_err(V1BridgeError::Database)
}

/// Each transaction checks the durable phase and converts at most one batch.
pub(crate) async fn run_bounded_backfill(ctx: &Arc<RuntimeContext>) -> Result<(), ParanoidError> {
	let limit = i64::from(c::UPGRADE_BACKFILL_BATCH_SIZE);
	let mut stage = BackfillStage::Core;

	while stage != BackfillStage::Done {
		if !ctx.lifecycle.is_running() {
			return Err(ParanoidError::runtime_stopped());
		}
		let current_stage = stage;
		let deleted_rows = ctx
			.write(
				&ctx.background_pool,
				c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
				async |tx| {
					if tx.storage_mode() != RuntimeMode::V2Migrating {
						return Ok(0);
					}
					crate::upgrade::format_upgrade::bound_transition_wait(tx).await?;
					match current_stage {
						BackfillStage::Core => backfill_core_batch(tx, ctx, limit).await,
						BackfillStage::Fleet => backfill_fleet_batch(tx, ctx, limit).await,
						BackfillStage::QueueJobs => backfill_queue_jobs_batch(tx, ctx, limit).await,
						BackfillStage::QueueDeadLetters => {
							backfill_queue_dead_letters_batch(tx, ctx, limit).await
						}
						BackfillStage::QueuePauses => {
							backfill_queue_pauses_batch(tx, ctx, limit).await
						}
						BackfillStage::QueueCleanup => {
							cleanup_queue_auxiliary_batch(tx, ctx, limit).await
						}
						BackfillStage::App => backfill_app_batch(tx, ctx, limit).await,
						BackfillStage::ComponentSchemas => {
							crate::upgrade::legacy_component_schemas::archive_batch(tx, ctx, limit)
								.await
						}
						BackfillStage::Done => Ok(0),
					}
				},
			)
			.await?;

		if deleted_rows == 0 {
			stage = stage.next();
		}
	}

	Ok(())
}

async fn backfill_core_batch(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	limit: i64,
) -> Result<u64, ParanoidError> {
	let sql = audited_sql!(
		"WITH batch AS ( \
			SELECT namespace, key \
			FROM {table} \
			WHERE namespace OPERATOR(pg_catalog.<>) $2 OR body IS NULL \
			ORDER BY namespace, key \
			LIMIT $1 \
			FOR UPDATE \
		 ) \
		 DELETE FROM {table} AS target \
		 USING batch \
		 WHERE target.namespace OPERATOR(pg_catalog.=) batch.namespace \
		   AND target.key OPERATOR(pg_catalog.=) batch.key \
		 RETURNING target.namespace, target.key, target.body, target.expires_at, target.updated_at, {clock}",
		table = &ctx.v1_layout.core,
		clock = &PgStatementMicrosSql,
	);
	let rows: Vec<BackfillRow> = tx
		.fetch_all_as(
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			owned_portable_query(sql)
				.bind_validated(limit)
				.bind_validated(c::V1_NAMESPACE_COMPONENT_SCHEMAS),
		)
		.await?;

	let deleted = rows.len() as u64;
	for (Bytea(namespace), Bytea(key), body, expires_at, updated_at, now_micros) in rows {
		let Some(Bytea(body)) = body else {
			continue;
		};
		if namespace.as_slice() == c::V1_NAMESPACE_PARTICIPANTS {
			continue;
		}
		let updated_at = require_updated_at(updated_at, "paranoid_core")?;
		if namespace.as_slice() == c::V1_NAMESPACE_COUNTERS {
			if expires_at.is_some_and(|expires_at_value| expires_at_value <= now_micros) {
				continue;
			}
			let key_text = std::str::from_utf8(&key)
				.map_err(|_| ParanoidError::invalid_state("v1 counter key is not valid UTF-8"))?;
			let value = decode_counter_body(&body).map_err(ParanoidError::invalid_state)?;
			insert_migrated_counter_row(
				tx,
				ctx,
				c::COUNTER_DOMAIN_COUNTER,
				key_text,
				value,
				updated_at,
			)
			.await?;
		} else if namespace.as_slice() == c::V1_NAMESPACE_LEASES {
			let v1_key = std::str::from_utf8(&key)
				.map_err(|_| ParanoidError::invalid_state("v1 lease key is not valid UTF-8"))?;
			let (domain, key) = native_lease_identity(tx, v1_key);
			let lease = decode_lease_body(&body).map_err(ParanoidError::invalid_state)?;
			insert_migrated_lease(
				tx,
				ctx,
				LeaseIdentity { domain, key: &key },
				&lease,
				updated_at,
			)
			.await?;
		} else if namespace.as_slice() == c::V1_NAMESPACE_RAW_KV {
			insert_migrated_kv_row(
				tx,
				ctx,
				c::KV_DOMAIN_RAW,
				c::CORE_RAW_NAMESPACE,
				&key,
				None,
				None,
				&body,
				expires_at,
				updated_at,
			)
			.await?;
		} else {
			return Err(ParanoidError::invalid_state(format!(
				"unrecognized namespace {:?} in legacy paranoid_core table",
				String::from_utf8_lossy(&namespace)
			)));
		}
	}
	Ok(deleted)
}

async fn backfill_fleet_batch(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	limit: i64,
) -> Result<u64, ParanoidError> {
	let sql = audited_sql!(
		"WITH batch AS ( \
			SELECT namespace, key \
			FROM {table} \
			ORDER BY namespace, key \
			LIMIT $1 \
			FOR UPDATE \
		 ) \
		 DELETE FROM {table} AS target \
		 USING batch \
		 WHERE target.namespace OPERATOR(pg_catalog.=) batch.namespace \
		   AND target.key OPERATOR(pg_catalog.=) batch.key \
		 RETURNING target.namespace, target.key, target.body, target.updated_at",
		table = &ctx.v1_layout.fleet,
	);
	let rows: Vec<(Bytea, Bytea, Option<Bytea>, Option<i64>)> = tx
		.fetch_all_as(
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			owned_portable_query(sql).bind_validated(limit),
		)
		.await?;

	let deleted = rows.len() as u64;
	for (Bytea(namespace), Bytea(key), body, updated_at) in rows {
		let Some(Bytea(body)) = body else {
			continue;
		};
		if namespace.as_slice() == c::V1_NAMESPACE_FLEET_CACHE_EPOCH {
			let updated_at = require_updated_at(updated_at, "cache_epoch")?;
			let cache_key = decode_cache_epoch_key(&key).map_err(ParanoidError::invalid_state)?;
			let epoch = decode_cache_epoch_body(&body).map_err(ParanoidError::invalid_state)?;
			insert_migrated_counter_row(
				tx,
				ctx,
				c::COUNTER_DOMAIN_CACHE_EPOCH,
				&cache_key,
				epoch,
				updated_at,
			)
			.await?;
		} else {
			return Err(ParanoidError::invalid_state(format!(
				"unrecognized namespace {:?} in legacy paranoid_fleet table",
				String::from_utf8_lossy(&namespace)
			)));
		}
	}
	Ok(deleted)
}

async fn backfill_queue_jobs_batch(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	limit: i64,
) -> Result<u64, ParanoidError> {
	let sql = audited_sql!(
		"WITH batch AS ( \
			SELECT key \
			FROM {table} \
			WHERE namespace OPERATOR(pg_catalog.=) $1 \
			  AND pg_catalog.octet_length(key) OPERATOR(pg_catalog.=) 16 \
			ORDER BY key \
			LIMIT $2 \
			FOR UPDATE \
		 ) \
		 DELETE FROM {table} AS target \
		 USING batch \
		 WHERE target.namespace OPERATOR(pg_catalog.=) $1 \
		   AND target.key OPERATOR(pg_catalog.=) batch.key \
		 RETURNING target.key, target.body",
		table = &ctx.v1_layout.queue,
	);
	let rows: Vec<(Bytea, Option<Bytea>)> = tx
		.fetch_all_as(
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			owned_portable_query(sql)
				.bind_validated(c::V1_NAMESPACE_QUEUE_JOBS)
				.bind_validated(limit),
		)
		.await?;
	let deleted = rows.len() as u64;
	for (Bytea(key), body) in rows {
		let Some(Bytea(body)) = body else {
			continue;
		};
		let decoded = decode_queue_job_body(&key, &body).map_err(ParanoidError::invalid_state)?;
		migrate_decoded_queue_job(tx, ctx, decoded).await?;
	}
	Ok(deleted)
}

async fn backfill_queue_dead_letters_batch(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	limit: i64,
) -> Result<u64, ParanoidError> {
	let sql = audited_sql!(
		"WITH batch AS ( \
			SELECT key \
			FROM {table} \
			WHERE namespace OPERATOR(pg_catalog.=) $1 \
			ORDER BY key \
			LIMIT $2 \
			FOR UPDATE \
		 ) \
		 DELETE FROM {table} AS target \
		 USING batch \
		 WHERE target.namespace OPERATOR(pg_catalog.=) $1 \
		   AND target.key OPERATOR(pg_catalog.=) batch.key \
		 RETURNING target.key, target.body",
		table = &ctx.v1_layout.queue,
	);
	let rows: Vec<(Bytea, Option<Bytea>)> = tx
		.fetch_all_as(
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			owned_portable_query(sql)
				.bind_validated(c::V1_NAMESPACE_QUEUE_DEAD_LETTERS)
				.bind_validated(limit),
		)
		.await?;
	let deleted = rows.len() as u64;
	for (Bytea(key), body) in rows {
		let Some(Bytea(body)) = body else {
			continue;
		};
		let dead_letter =
			decode_queue_dead_letter_body(&key, &body).map_err(ParanoidError::invalid_state)?;
		migrate_decoded_queue_dead_letter(tx, ctx, &dead_letter).await?;
	}
	Ok(deleted)
}

async fn backfill_queue_pauses_batch(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	limit: i64,
) -> Result<u64, ParanoidError> {
	let sql = audited_sql!(
		"WITH batch AS ( \
			SELECT key \
			FROM {table} \
			WHERE namespace OPERATOR(pg_catalog.=) $1 \
			ORDER BY key \
			LIMIT $2 \
			FOR UPDATE \
		 ) \
		 DELETE FROM {table} AS target \
		 USING batch \
		 WHERE target.namespace OPERATOR(pg_catalog.=) $1 \
		   AND target.key OPERATOR(pg_catalog.=) batch.key \
		 RETURNING target.key, target.body, target.updated_at",
		table = &ctx.v1_layout.queue,
	);
	let rows: Vec<(Bytea, Option<Bytea>, Option<i64>)> = tx
		.fetch_all_as(
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			owned_portable_query(sql)
				.bind_validated(c::V1_NAMESPACE_QUEUE_PAUSES)
				.bind_validated(limit),
		)
		.await?;
	let deleted = rows.len() as u64;
	for (Bytea(key), body, updated_at) in rows {
		let Some(Bytea(body)) = body else {
			continue;
		};
		let paused_at = require_updated_at(updated_at, "queue pause")?;
		let scope_key =
			decode_queue_pause_body(&key, &body).map_err(ParanoidError::invalid_state)?;
		insert_migrated_counter_row(
			tx,
			ctx,
			c::COUNTER_DOMAIN_QUEUE_PAUSE,
			&scope_key,
			c::QUEUE_PAUSE_BOTH,
			paused_at,
		)
		.await?;
	}
	Ok(deleted)
}

async fn cleanup_queue_auxiliary_batch(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	limit: i64,
) -> Result<u64, ParanoidError> {
	let sql = audited_sql!(
		"WITH batch AS ( \
			SELECT namespace, key \
			FROM {table} \
			ORDER BY namespace, key \
			LIMIT $1 \
			FOR UPDATE \
		 ) \
		 DELETE FROM {table} AS target \
		 USING batch \
		 WHERE target.namespace OPERATOR(pg_catalog.=) batch.namespace \
		   AND target.key OPERATOR(pg_catalog.=) batch.key \
		 RETURNING target.namespace, target.key, target.body",
		table = &ctx.v1_layout.queue,
	);
	let rows: Vec<(Bytea, Bytea, Option<Bytea>)> = tx
		.fetch_all_as(
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			owned_portable_query(sql).bind_validated(limit),
		)
		.await?;
	let deleted = rows.len() as u64;
	for (Bytea(namespace), Bytea(key), body) in rows {
		let is_expected_auxiliary = if body.is_none() {
			matches!(
				namespace.as_slice(),
				c::V1_NAMESPACE_QUEUE_JOBS
					| c::V1_NAMESPACE_QUEUE_ACTIVE_DEDUPE
					| c::V1_NAMESPACE_QUEUE_DEAD_LETTERS
					| c::V1_NAMESPACE_QUEUE_DEAD_LETTER_ORIGINALS
					| c::V1_NAMESPACE_QUEUE_PAUSES
			)
		} else {
			namespace.as_slice() == c::V1_NAMESPACE_QUEUE_ACTIVE_DEDUPE
				|| namespace.as_slice() == c::V1_NAMESPACE_QUEUE_DEAD_LETTER_ORIGINALS
				|| (namespace.as_slice() == c::V1_NAMESPACE_QUEUE_JOBS
					&& key.len() == 17
					&& key[0] == 1)
		};
		if !is_expected_auxiliary {
			return Err(ParanoidError::invalid_state(format!(
				"unexpected remaining row in legacy paranoid_queue namespace {:?} (key length {})",
				String::from_utf8_lossy(&namespace),
				key.len()
			)));
		}
	}
	Ok(deleted)
}

async fn backfill_app_batch(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	limit: i64,
) -> Result<u64, ParanoidError> {
	let sql = audited_sql!(
		"WITH batch AS ( \
			SELECT namespace, key \
			FROM {table} \
			ORDER BY namespace, key \
			LIMIT $1 \
			FOR UPDATE \
		 ) \
		 DELETE FROM {table} AS target \
		 USING batch \
		 WHERE target.namespace OPERATOR(pg_catalog.=) batch.namespace \
		   AND target.key OPERATOR(pg_catalog.=) batch.key \
		 RETURNING target.namespace, target.key, target.body, \
		           target.expires_at, target.updated_at, {clock}",
		table = &ctx.v1_layout.app,
		clock = &PgStatementMicrosSql,
	);
	let rows: Vec<BackfillRow> = tx
		.fetch_all_as(
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			owned_portable_query(sql).bind_validated(limit),
		)
		.await?;
	let deleted = rows.len() as u64;
	let bridge = tx.migrating_bridge();
	for (Bytea(namespace), Bytea(key), body, expires_at, updated_at, now_micros) in rows {
		let Some(kind) = bridge
			.app_scopes
			.iter()
			.find(|scope| scope.namespace == namespace)
			.map(|scope| scope.kind)
		else {
			return Err(ParanoidError::invalid_state(format!(
				"legacy paranoid_app row belongs to undeclared namespace {:?}",
				String::from_utf8_lossy(&namespace)
			)));
		};
		let Some(Bytea(body)) = body else {
			continue;
		};
		let updated_at = require_updated_at(updated_at, "paranoid_app")?;
		match kind {
			V1AppScopeKind::Throttler => {
				let Some(expected_key) =
					decode_v1_throttler_key(&key).map_err(ParanoidError::invalid_state)?
				else {
					continue;
				};
				let throttler = decode_throttler_body(expected_key, &body, updated_at)
					.map_err(ParanoidError::invalid_state)?;
				insert_migrated_throttler(tx, ctx, &throttler, now_micros).await?;
			}
			V1AppScopeKind::CacheEntry => {
				let entry =
					decode_cache_entry_body(&key, &body).map_err(ParanoidError::invalid_state)?;
				insert_migrated_cache_entry(tx, ctx, &entry, expires_at, updated_at).await?;
			}
		}
	}
	Ok(deleted)
}
