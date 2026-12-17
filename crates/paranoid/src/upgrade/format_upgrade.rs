//! Online storage transitions. The minimum protocol identifies the physical
//! layout that clients must understand. A transition owns its DDL, conversion,
//! validation and retirement. Unrelated tables keep their own row formats.

use std::num::NonZeroU32;

use primitives_rs::id::time_sortable::SortableId;

use crate::contract::constants as c;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::{PgSchemaName, Pool, Tx, Write, owned_portable_query, run_transaction_write};
use crate::error::ParanoidError;
use crate::installation::instances::{
	InstanceFence, has_blocking_registrations, has_live_instances_below,
};
use crate::installation::layout::PgLayout;
use crate::installation::mode::{RecordedUpgrade, upgrade_state_json};

pub(crate) async fn bound_transition_wait(tx: &mut Tx<'_, Write>) -> Result<(), ParanoidError> {
	tx.exec(
		c::DB_UPGRADE_CUTOVER_LABEL,
		crate::db::AuditedSql::from_static(c::UPGRADE_SET_LOCAL_LOCK_TIMEOUT),
	)
	.await?;
	Ok(())
}

/// Every admitted operation holds an access share lock until transaction
/// completion or savepoint rollback. Bound the time that new readers can queue
/// behind the protocol transition.
pub(crate) async fn lock_installation_for_transition(
	tx: &mut crate::db::Tx<'_, Write>,
	layout: &PgLayout,
) -> Result<(), ParanoidError> {
	tx.exec(
		c::DB_UPGRADE_CUTOVER_LABEL,
		audited_sql!(
			"LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE",
			table = &layout.installation
		),
	)
	.await?;
	Ok(())
}

/// A compiled conversion between two native storage protocols. Each destination
/// protocol identifies one layout. Clients that advertise it must understand
/// both layouts during conversion and write only the new representation.
#[doc(hidden)]
pub trait NativeMigration: Sync {
	const SOURCE: i32;
	const TARGET: i32;

	/// Install the destination layout without rewriting existing rows.
	fn prepare(
		&self,
		tx: &mut Tx<'_, Write>,
	) -> impl Future<Output = Result<(), ParanoidError>> + Send;
	/// Convert at most limit rows. Return zero only after all source rows are gone.
	fn convert(
		&self,
		tx: &mut Tx<'_, Write>,
		limit: NonZeroU32,
	) -> impl Future<Output = Result<u64, ParanoidError>> + Send;
	/// Verify the destination while ordinary transactions continue. Subsequent
	/// writes must preserve the verified properties until retirement.
	fn verify(
		&self,
		tx: &mut Tx<'_, Write>,
	) -> impl Future<Output = Result<bool, ParanoidError>> + Send;
	/// Remove obsolete storage after all transactions using it have finished.
	fn retire(
		&self,
		tx: &mut Tx<'_, Write>,
	) -> impl Future<Output = Result<(), ParanoidError>> + Send;
}

#[doc(hidden)]
#[derive(Debug, PartialEq, Eq)]
pub enum MigrationStep {
	Prepared,
	Converted(NonZeroU32),
	Verified,
	Complete,
}

enum FormatUpgradePhase {
	Prepare,
	Convert,
	Retire,
	Complete,
}

fn marker<M: NativeMigration>(phase: &'static str) -> serde_json::Value {
	upgrade_state_json([
		(c::UPGRADE_STATE_FIELD_PHASE, phase.into()),
		(c::UPGRADE_STATE_FIELD_SOURCE_PROTOCOL, M::SOURCE.into()),
	])
}

fn phase<M: NativeMigration>(
	protocol: i32,
	state: Option<serde_json::Value>,
) -> Result<FormatUpgradePhase, ParanoidError> {
	if let Some(value) = state.as_ref()
		&& !matches!(
			value[c::UPGRADE_STATE_FIELD_PHASE].as_str(),
			Some(c::UPGRADE_PHASE_NATIVE_COPY | c::UPGRADE_PHASE_NATIVE_RETIRE)
		) {
		// A recognized migration owned by another driver is a precondition
		// failure. Unknown state must retain the reader's typed rejection.
		RecordedUpgrade::decode(Some(value))?;
	}
	match (protocol, state) {
		(p, None) if p == M::SOURCE => Ok(FormatUpgradePhase::Prepare),
		(p, None) if p == M::TARGET => Ok(FormatUpgradePhase::Complete),
		(p, Some(marker_value)) if p == M::TARGET => {
			if marker_value == marker::<M>(c::UPGRADE_PHASE_NATIVE_COPY) {
				return Ok(FormatUpgradePhase::Convert);
			}
			if marker_value == marker::<M>(c::UPGRADE_PHASE_NATIVE_RETIRE) {
				return Ok(FormatUpgradePhase::Retire);
			}
			Err(ParanoidError::precondition_failed(
				"unexpected native conversion state",
			))
		}
		_ => Err(ParanoidError::precondition_failed(
			"installation does not match this storage conversion",
		)),
	}
}

/// Each step rereads the durable state. A crash before commit rolls back the
/// batch and its progress together. A lost commit reply needs no special retry.
#[doc(hidden)]
pub async fn run_native_step<M: NativeMigration>(
	pool: &Pool<Write>,
	schema: &PgSchemaName,
	installation_id: SortableId,
	migration: &M,
	limit: NonZeroU32,
) -> Result<MigrationStep, ParanoidError> {
	if M::SOURCE < c::FIRST_NATIVE_PROTOCOL || M::TARGET <= M::SOURCE {
		return Err(ParanoidError::precondition_failed(
			"a conversion requires an increasing native protocol",
		));
	}
	let layout = PgLayout::new(schema);
	let label = c::DB_UPGRADE_BACKFILL_BATCH_LABEL;
	run_transaction_write(pool, label, async |tx| {
		bound_transition_wait(tx).await?;
		// Serialize drivers on this installation only. Readers can still enter.
		// NOWAIT prevents two drivers from queuing behind one another while one
		// upgrades its lock for cutover.
		tx.exec(
			label,
			audited_sql!(
				"LOCK TABLE {table} IN SHARE UPDATE EXCLUSIVE MODE NOWAIT",
				table = &layout.installation
			),
		)
		.await?;
		let sql = audited_sql!(
			"SELECT schema_version, min_protocol_version, upgrade_state FROM {table} \
			 WHERE id OPERATOR(pg_catalog.=) 1 AND installation_id OPERATOR(pg_catalog.=) $1",
			table = &layout.installation,
		);
		let (schema_version, protocol, state): (i32, i32, Option<serde_json::Value>) = tx
			.fetch_optional_as(
				label,
				owned_portable_query(sql).bind_validated(installation_id.as_bytes().as_slice()),
			)
			.await?
			.ok_or_else(|| {
				ParanoidError::config_mismatch("native upgrade requires the admitted installation")
			})?;

		crate::installation::check_schema_version(schema_version)?;
		let (step, next) = match phase::<M>(protocol, state)? {
			FormatUpgradePhase::Prepare => {
				// Avoid queuing readers while older instances are still active.
				// Registration can race this check, so check again under the lock.
				if has_live_instances_below(tx, &layout, M::TARGET).await? {
					return Err(ParanoidError::waiting_for_old_instances(
						"older storage protocols remain active",
					));
				}
				lock_installation_for_transition(tx, &layout).await?;
				if has_blocking_registrations(tx, &layout, InstanceFence::Protocol(M::TARGET))
					.await?
				{
					return Err(ParanoidError::waiting_for_old_instances(
						"older storage protocols remain active",
					));
				}
				migration.prepare(tx).await?;
				(
					MigrationStep::Prepared,
					Some(marker::<M>(c::UPGRADE_PHASE_NATIVE_COPY)),
				)
			}
			FormatUpgradePhase::Convert => {
				let count = migration.convert(tx, limit).await?;
				if count > u64::from(limit.get()) {
					return Err(ParanoidError::invalid_state(
						"storage conversion exceeded its batch limit",
					));
				}
				if let Some(converted) = NonZeroU32::new(count as u32) {
					return Ok(MigrationStep::Converted(converted));
				}
				if !migration.verify(tx).await? {
					return Err(ParanoidError::invalid_state(
						"storage conversion failed verification",
					));
				}
				(
					MigrationStep::Verified,
					Some(marker::<M>(c::UPGRADE_PHASE_NATIVE_RETIRE)),
				)
			}
			FormatUpgradePhase::Retire => {
				lock_installation_for_transition(tx, &layout).await?;
				migration.retire(tx).await?;
				(MigrationStep::Complete, None)
			}
			FormatUpgradePhase::Complete => return Ok(MigrationStep::Complete),
		};
		let sql = audited_sql!(
			"UPDATE {table} SET min_protocol_version = $1, upgrade_state = $2, updated_at = {clock} \
			 WHERE id OPERATOR(pg_catalog.=) 1",
			table = &layout.installation,
			clock = &PgStatementMicrosSql,
		);
		tx.exec(
			label,
			owned_portable_query(sql)
				.bind_validated(M::TARGET)
				.bind_validated(&next),
		)
		.await?;
		Ok(step)
	})
	.await
}
