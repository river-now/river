//! Zero-downtime online cutover, resumable backfill orchestration, drain verification, and legacy
//! table retirement for five-table v1 (`0.0.1-pre.0` through `0.0.1-pre.14`) installations
//! upgrading to V2.

use std::sync::Arc;

use crate::contract::constants as c;
use crate::db::audited_sql::{PgClockMicrosSql, PgStatementMicrosSql};
use crate::db::{AccessMode, AuditedSqlBuilder, Tx, owned_portable_query, run_transaction_write};
use crate::error::ParanoidError;
use crate::installation::context::RuntimeContext;
use crate::installation::instances::{InstanceFence, has_blocking_registrations};
use crate::installation::mode::{RecordedUpgrade, upgrade_state_json};
use crate::installation::{bootstrap_lock, insert_v2_installation_row, read_recorded_upgrade};
use crate::upgrade::admission::refresh_or_readmit_instance;
use crate::upgrade::from_v1::backfill::has_remaining_migratable_legacy_rows;
use crate::upgrade::from_v1::detect::{
	V1ControlParseOutcome, V1ControlSnapshot, V1DetectError, has_live_v1_participants,
	read_v1_control_snapshot,
};
use crate::upgrade::legacy_component_schemas::count_remaining_legacy_component_schema_entries;

fn map_detect_error(error: V1DetectError) -> ParanoidError {
	match error {
		V1DetectError::Database(db) => ParanoidError::from(db),
		V1DetectError::ActiveV10SourceData => ParanoidError::precondition_failed(
			"v1 installation still holds unmigrated data in 0.0.0-pre.10 tables and cannot upgrade to V2",
		),
		V1DetectError::InvalidControl(message) => ParanoidError::invalid_state(message),
	}
}

pub(crate) async fn validate_snapshot_for_cutover(
	tx: &mut Tx<'_, impl AccessMode>,
	ctx: &RuntimeContext,
	snapshot: &V1ControlSnapshot,
) -> Result<(), ParanoidError> {
	let v1 = &ctx.v1_layout;
	if snapshot.installation_id != ctx.installation_id {
		return Err(ParanoidError::config_mismatch(
			"V1 installation identity changed before cutover",
		));
	}
	if snapshot
		.recorded_upgrade
		.is_some_and(|status| status.is_unfinished())
	{
		return Err(ParanoidError::precondition_failed(
			"0.0.1-pre.14 installation has an unfinished legacy upgrade; complete it before upgrading to V2",
		));
	}
	// The control snapshot accounts for exactly one row. Check all five tables
	// in one statement before fencing V1 writers and retiring their storage.
	let mut sql = AuditedSqlBuilder::new();
	sql.push_text("SELECT EXISTS (SELECT 1 FROM ");
	sql.push_argument(&v1.control);
	sql.push_text(" OFFSET 1)");
	// The first unsupported namespace is either the first key or the successor
	// of an allowed namespace. Each lookup seeks in the (namespace, key) index.
	let tables = [&v1.core, &v1.queue, &v1.fleet, &v1.app];
	for (index, table) in tables.iter().enumerate() {
		sql.push_text(", EXISTS (WITH candidates AS ((SELECT namespace FROM ");
		sql.push_argument(table);
		sql.push_text(
			" ORDER BY namespace USING OPERATOR(pg_catalog.<) LIMIT 1) \
			UNION ALL SELECT next.namespace FROM pg_catalog.unnest(",
		);
		sql.push_parameter(index + 1);
		sql.push_text(
			"::pg_catalog.bytea[]) AS allowed(allowed_namespace) \
			CROSS JOIN LATERAL (SELECT namespace FROM ",
		);
		sql.push_argument(table);
		sql.push_text(
			" WHERE namespace OPERATOR(pg_catalog.>) allowed.allowed_namespace \
			ORDER BY namespace USING OPERATOR(pg_catalog.<) LIMIT 1) AS next) \
			SELECT 1 FROM candidates WHERE NOT (namespace OPERATOR(pg_catalog.=) ANY(",
		);
		sql.push_parameter(index + 1);
		sql.push_text(")))");
	}
	let core = [
		c::V1_NAMESPACE_PARTICIPANTS,
		c::V1_NAMESPACE_COUNTERS,
		c::V1_NAMESPACE_COMPONENT_SCHEMAS,
		c::V1_NAMESPACE_LEASES,
		c::V1_NAMESPACE_RAW_KV,
	];
	let queue = [
		c::V1_NAMESPACE_QUEUE_JOBS,
		c::V1_NAMESPACE_QUEUE_ACTIVE_DEDUPE,
		c::V1_NAMESPACE_QUEUE_DEAD_LETTERS,
		c::V1_NAMESPACE_QUEUE_DEAD_LETTER_ORIGINALS,
		c::V1_NAMESPACE_QUEUE_PAUSES,
	];
	let app: Vec<_> = snapshot
		.app_scopes
		.iter()
		.map(|scope| scope.namespace.clone())
		.collect();
	let (extra_control, core, queue, fleet, app): (bool, bool, bool, bool, bool) = tx
		.fetch_one_as(
			c::DB_UPGRADE_INSPECT_LABEL,
			owned_portable_query(sql.finish())
				.bind_validated(Vec::from(core.map(<[u8]>::to_vec)))
				.bind_validated(Vec::from(queue.map(<[u8]>::to_vec)))
				.bind_validated(vec![c::V1_NAMESPACE_FLEET_CACHE_EPOCH.to_vec()])
				.bind_validated(app),
		)
		.await?;
	if extra_control {
		return Err(ParanoidError::precondition_failed(format!(
			"unexpected extra V1 control record in {}",
			v1.control.quoted()
		)));
	}
	for (table, unsupported) in tables.into_iter().zip([core, queue, fleet, app]) {
		if unsupported {
			return Err(ParanoidError::precondition_failed(format!(
				"unsupported V1 namespace in {}",
				table.quoted()
			)));
		}
	}
	Ok(())
}

pub(crate) async fn perform_atomic_cutover(ctx: &Arc<RuntimeContext>) -> Result<(), ParanoidError> {
	run_transaction_write(&ctx.background_pool, c::DB_UPGRADE_CUTOVER_LABEL, async |tx| {
		crate::upgrade::format_upgrade::bound_transition_wait(tx).await?;
		bootstrap_lock::acquire_transaction_lock(tx).await?;
		if read_recorded_upgrade(
			tx, &ctx.layout,
			crate::installation::RecordedInstallationIdentity::Require(ctx.installation_id),
		).await?.is_some() {
			return Ok::<_, ParanoidError>(());
		}

		// Ensure purely additive tables exist before locking `paranoid_control` so cutover never
		// acquires `SHARE` index-creation locks on active additive tables while holding
		// `ACCESS EXCLUSIVE` on `paranoid_control`.
		ctx.layout.ensure_v1_coexisting_additive_tables(tx).await?;
		let lock_sql = audited_sql!(
			"LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE",
			table = &ctx.v1_layout.control,
		);
		tx.exec(c::DB_UPGRADE_CUTOVER_LABEL, lock_sql).await?;
		ctx.layout.create_non_additive_v2_tables(tx).await?;

		if has_live_v1_participants(tx, &ctx.v1_layout).await? {
			return Err(ParanoidError::waiting_for_old_instances(
				"a legacy v1 participant became active before cutover locked paranoid_control",
			));
		}
		if has_blocking_registrations(
			tx,
			&ctx.layout,
			InstanceFence::StorageEpoch(c::PARANOID_STORAGE_EPOCH_V2),
		)
		.await?
		{
			return Err(ParanoidError::waiting_for_old_instances(
				"a live V2 instance still declares storage compatibility V1 before cutover locked paranoid_control",
			));
		}

		let snapshot = match read_v1_control_snapshot(tx, &ctx.v1_layout)
			.await
			.map_err(map_detect_error)?
		{
			V1ControlParseOutcome::Active(snapshot) => snapshot,
			V1ControlParseOutcome::FencedForV2 => {
				return Err(ParanoidError::invalid_state(
					"paranoid_control is already fenced for V2 but paranoid_installation has no singleton row",
				));
			}
		};
		validate_snapshot_for_cutover(tx, ctx, &snapshot).await?;

		let fence_sql = audited_sql!(
			"UPDATE {table} \
			 SET body = $3, updated_at = {clock} \
			 WHERE namespace OPERATOR(pg_catalog.=) $1 \
			   AND key OPERATOR(pg_catalog.=) $2 RETURNING updated_at",
			table = &ctx.v1_layout.control,
			clock = &PgClockMicrosSql,
		);
		let cutover_micros = tx
			.fetch_optional_scalar::<i64>(
				c::DB_UPGRADE_CUTOVER_LABEL,
				owned_portable_query(fence_sql)
					.bind_validated(c::V1_NAMESPACE_INSTALLATION)
					.bind_validated(c::V1_CONTROL_RECORD_KEY)
					.bind_validated(crate::contract::V1_CONTROL_FENCE.as_slice()),
			)
			.await?
			.ok_or_else(|| ParanoidError::invalid_state(
				"expected exactly one paranoid_control row while installing V2 cutover fence",
			))?;

		let upgrade_state = upgrade_state_json([
			(c::UPGRADE_STATE_FIELD_CUTOVER_MICROS, serde_json::Value::from(cutover_micros)),
			(
				c::UPGRADE_STATE_FIELD_PHASE,
				serde_json::Value::String(c::UPGRADE_PHASE_FROM_V1_MIGRATING.to_owned()),
			),
			(
				c::UPGRADE_STATE_FIELD_QUEUE_RECOVERY,
				serde_json::json!([
					snapshot.queue_recovery.stale_threshold_micros(),
					snapshot.queue_recovery.dead_letters().to_code()
				]),
			),
			(
				c::UPGRADE_STATE_FIELD_APP_SCOPES,
				serde_json::to_value(&snapshot.app_scopes).map_err(|error| {
					ParanoidError::invalid_state(format!("failed to encode app_scopes: {error}"))
				})?,
			),
			(
				c::UPGRADE_STATE_FIELD_RETIRED_V10,
				serde_json::to_value(snapshot.retired_v10).map_err(|error| {
					ParanoidError::invalid_state(format!("failed to encode retired_v10: {error}"))
				})?,
			),
		]);

		insert_v2_installation_row(
			tx,
			&ctx.layout,
			snapshot.installation_id,
			Some(&upgrade_state),
		)
		.await?;
		Ok(())
	})
	.await?;
	ctx.mode.transition_to_v2_migrating();
	refresh_or_readmit_instance(ctx, c::DB_INSTANCES_REGISTER_LABEL).await?;
	Ok(())
}

pub(crate) async fn begin_drain(ctx: &Arc<RuntimeContext>) -> Result<(), ParanoidError> {
	run_transaction_write(
		&ctx.background_pool,
		c::DB_UPGRADE_FINALIZE_LABEL,
		async |tx| {
			crate::upgrade::format_upgrade::bound_transition_wait(tx).await?;
			bootstrap_lock::acquire_transaction_lock(tx).await?;
			let state = read_recorded_upgrade(
				tx,
				&ctx.layout,
				crate::installation::RecordedInstallationIdentity::Require(ctx.installation_id),
			)
			.await?
			.ok_or_else(|| ParanoidError::not_found("the V2 installation record is missing"))?;
			let bridge = match state {
				RecordedUpgrade::Idle | RecordedUpgrade::FromV1Draining(_) => {
					return Ok::<_, ParanoidError>(());
				}
				RecordedUpgrade::FromV1Migrating(bridge) => bridge,
			};
			if has_remaining_migratable_legacy_rows(tx, &ctx.v1_layout).await? {
				return Err(ParanoidError::invalid_state(
					"V1 rows remain after backfill",
				));
			}
			let remaining_components = count_remaining_legacy_component_schema_entries(
				tx,
				&ctx.v1_layout,
				bridge.retired_v10.as_ref(),
			)
			.await?;
			if remaining_components > 0 {
				return Err(ParanoidError::invalid_state(
					"V1 registrations remain after backfill",
				));
			}
			// Transactions that can still use V1 hold the installation
			// relation until they finish. The bootstrap lock serializes drivers.
			crate::upgrade::format_upgrade::lock_installation_for_transition(tx, &ctx.layout)
				.await?;
			let draining_state = upgrade_state_json([
				(
					c::UPGRADE_STATE_FIELD_PHASE,
					serde_json::Value::String(c::UPGRADE_PHASE_FROM_V1_DRAINING.to_owned()),
				),
				(
					c::UPGRADE_STATE_FIELD_RETIRED_V10,
					serde_json::to_value(bridge.retired_v10).map_err(|error| {
						ParanoidError::invalid_state(format!(
							"failed to encode retired_v10: {error}"
						))
					})?,
				),
			]);
			let sql = audited_sql!(
				"UPDATE {table} \
				 SET upgrade_state = $1, updated_at = {clock} \
				 WHERE id OPERATOR(pg_catalog.=) 1 \
				   AND upgrade_state IS NOT NULL",
				table = &ctx.layout.installation,
				clock = &PgStatementMicrosSql,
			);
			tx.exec(
				c::DB_UPGRADE_FINALIZE_LABEL,
				owned_portable_query(sql).bind_validated(&draining_state),
			)
			.await?;
			Ok(())
		},
	)
	.await?;
	ctx.mode.transition_to_v2_native();
	refresh_or_readmit_instance(ctx, c::DB_INSTANCES_HEARTBEAT_LABEL).await?;
	Ok(())
}

pub(crate) async fn retire(ctx: &Arc<RuntimeContext>) -> Result<(), ParanoidError> {
	run_transaction_write(
		&ctx.background_pool,
		c::DB_UPGRADE_FINALIZE_LABEL,
		async |tx| {
			crate::upgrade::format_upgrade::bound_transition_wait(tx).await?;
			bootstrap_lock::acquire_transaction_lock(tx).await?;
			let state = read_recorded_upgrade(
				tx,
				&ctx.layout,
				crate::installation::RecordedInstallationIdentity::Require(ctx.installation_id),
			)
			.await?
			.ok_or_else(|| ParanoidError::not_found("the V2 installation record is missing"))?;
			let retired_v10 = match state {
				RecordedUpgrade::Idle => return Ok(()),
				RecordedUpgrade::FromV1Migrating(_) => {
					return Err(ParanoidError::precondition_failed(
						"legacy backfill has not entered the drain phase",
					));
				}
				RecordedUpgrade::FromV1Draining(retired_v10) => retired_v10,
			};
			if has_blocking_registrations(
				tx,
				&ctx.layout,
				InstanceFence::Protocol(c::PARANOID_PROTOCOL_VERSION),
			)
			.await?
			{
				return Err(ParanoidError::waiting_for_old_instances(
					"migrating instances below PARANOID_PROTOCOL_VERSION are still active",
				));
			}
			if has_remaining_migratable_legacy_rows(tx, &ctx.v1_layout).await? {
				return Err(ParanoidError::precondition_failed(
					"legacy tables still contain unmigrated rows; refusing to drop legacy tables",
				));
			}
			if count_remaining_legacy_component_schema_entries(
				tx,
				&ctx.v1_layout,
				retired_v10.as_ref(),
			)
			.await?
				> 0
			{
				return Err(ParanoidError::precondition_failed(
					"legacy component schema registrations still require backfill",
				));
			}
			let lock = audited_sql!(
				"LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE",
				table = &ctx.v1_layout.control
			);
			tx.exec(c::DB_UPGRADE_FINALIZE_LABEL, lock).await?;
			for table in ctx.v1_layout.data_tables() {
				let drop_sql = audited_sql!("DROP TABLE IF EXISTS {table}", table = table);
				tx.exec(c::DB_UPGRADE_FINALIZE_LABEL, drop_sql).await?;
			}
			if let Some(source) = retired_v10 {
				for table in source.drop_order(ctx.layout.schema()) {
					let drop_sql =
						audited_sql!("DROP TABLE IF EXISTS {table} RESTRICT", table = &table);
					tx.exec(c::DB_UPGRADE_FINALIZE_LABEL, drop_sql).await?;
				}
			}
			let clear_sql = audited_sql!(
				"UPDATE {table} \
				 SET upgrade_state = NULL::pg_catalog.jsonb, updated_at = {clock} \
				 WHERE id OPERATOR(pg_catalog.=) 1",
				table = &ctx.layout.installation,
				clock = &PgStatementMicrosSql,
			);
			tx.exec(c::DB_UPGRADE_FINALIZE_LABEL, clear_sql).await?;
			Ok::<_, ParanoidError>(())
		},
	)
	.await
}
