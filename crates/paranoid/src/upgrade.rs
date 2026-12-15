//! Runtime-driven zero-downtime online storage upgrade coordination and legacy component schema
//! export for Paranoid installations.
//!
//! Paranoid drives all internal storage upgrades automatically inside
//! [`Paranoid`](crate::runtime::Paranoid). Each running instance declares its
//! [`PgStorageCompatibility`] epoch on startup in
//! [`ParanoidConfig`](crate::runtime::ParanoidConfig) and advertises both its binary protocol
//! version and its declared target storage epoch in `paranoid_instances`.
//!
//! A binary must support both representations throughout a conversion. During
//! V1 coexistence all participants use V1. After cutover, Paranoid migrates
//! remaining rows in bounded batches and retires the four legacy data tables after
//! verifying that no participants or unconverted records remain. The V1
//! control record persists so that pre.14 cannot create a second installation.

pub(crate) mod admission;
pub(crate) mod format_upgrade;
pub(crate) mod from_v1;
mod legacy_component_schemas;

pub use crate::error::{ParanoidError, ParanoidErrorKind};
pub use crate::installation::mode::PgStorageCompatibility;
pub use legacy_component_schemas::{
	LegacyComponentSchemaEntry, export_legacy_component_schema_entries,
};

use std::sync::Arc;

use crate::contract::constants as c;
use crate::db::{Database, Read, run_transaction_read};
use crate::installation::context::RuntimeContext;
use crate::installation::instances::{has_live_instances_below, has_live_instances_below_epoch};
use crate::installation::layout::{PgLayout, V1LegacyLayout};
use crate::installation::mode::{OpenedStorage, SharedRuntimeMode};
use crate::upgrade::from_v1::backfill::has_remaining_migratable_legacy_rows;
use crate::upgrade::from_v1::cutover;
use crate::upgrade::from_v1::detect::has_live_v1_participants;
use crate::upgrade::legacy_component_schemas::count_remaining_legacy_component_schema_entries;

/// Online storage upgrade status. During an upgrade, a live runtime reports
/// its last non-transient failure in `blocked_reason` until it makes progress.
/// A detached observer has no local coordinator and reports `None`.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PgUpgradeStatus {
	/// No online storage upgrade is in progress.
	Idle {
		/// Recorded installation schema version.
		schema_version: i32,
		/// Minimum protocol version permitted to write to this installation.
		min_protocol_version: i32,
	},
	/// A five-table v1 (`0.0.1-pre.0` through `0.0.1-pre.14`) installation is active and running
	/// in zero-downtime coexistence mode.
	LegacyV1Coexisting {
		/// Whether at least one unexpired v1 participant row is still present in `paranoid_core`.
		live_v1_instances: bool,
		/// Whether at least one live V2 instance still declares [`PgStorageCompatibility::V1`].
		awaiting_compatibility_epoch: bool,
		/// Diagnostic reason if the background upgrade coordinator encountered a non-transient
		/// precondition or decode error (such as an unfinished V1 upgrade) before cutover.
		blocked_reason: Option<String>,
	},
	/// Cutover from v1 is complete and legacy rows are being moved into V2 tables in bounded
	/// background batches.
	FromV1Migrating {
		/// Whether any migratable legacy data rows remain in `paranoid_core`, `paranoid_queue`,
		/// `paranoid_fleet`, or `paranoid_app`.
		remaining_legacy_rows: bool,
		/// Number of application schema registrations awaiting archival from legacy tables.
		remaining_legacy_component_schemas: u64,
		/// The local coordinator reports any unresolved migration error here.
		blocked_reason: Option<String>,
	},
	/// V1 data tables are empty. Paranoid waits for migrating instances to promote
	/// before it drops those tables.
	FromV1Draining {
		/// Whether any unexpired instance below `PARANOID_PROTOCOL_VERSION` is still live.
		live_migrating_instances: bool,
		/// The local coordinator reports any unresolved migration error here.
		blocked_reason: Option<String>,
	},
}

/// Outcome of one background upgrade coordinator poll cycle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum BackgroundStepOutcome {
	/// Installation is completely idle and no further upgrade work is needed by this binary.
	Idle,
	/// Another transaction or process must finish before we can advance.
	Waiting,
}

enum BackgroundDispatch {
	Idle,
	Wait,
	Cutover,
	Backfill,
	Retire,
}

/// Inspects the installation's online upgrade status through a live runtime without modifying
/// database state.
pub(crate) async fn inspect_upgrade(
	ctx: &Arc<RuntimeContext>,
	database: impl Database<Read>,
) -> Result<PgUpgradeStatus, ParanoidError> {
	let _work = ctx
		.lifecycle
		.enter_work()
		.ok_or_else(ParanoidError::runtime_stopped)?;

	inspect_upgrade_detached(
		database,
		&ctx.layout,
		&ctx.v1_layout,
		&ctx.mode,
		ctx.upgrade_block_reason(),
	)
	.await
}

/// Inspects the installation's online upgrade status without requiring a live runtime.
pub(crate) async fn inspect_upgrade_detached(
	database: impl Database<Read>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
	mode: &SharedRuntimeMode,
	blocked_reason: Option<String>,
) -> Result<PgUpgradeStatus, ParanoidError> {
	run_transaction_read(database, c::DB_UPGRADE_INSPECT_LABEL, async |tx| {
		mode.admit(tx, layout, v1_layout).await?;
		match tx.admitted_storage() {
			OpenedStorage::V1Coexisting(_) => {
				let live_v1_instances = has_live_v1_participants(tx, v1_layout).await?;
				let awaiting_compatibility_epoch =
					if crate::installation::layout::relation_exists(tx, &layout.instances).await? {
						has_live_instances_below_epoch(tx, layout, c::PARANOID_STORAGE_EPOCH_V2)
							.await?
					} else {
						false
					};
				Ok(PgUpgradeStatus::LegacyV1Coexisting {
					live_v1_instances,
					awaiting_compatibility_epoch,
					blocked_reason,
				})
			}
			OpenedStorage::Idle {
				min_protocol_version,
			} => Ok(PgUpgradeStatus::Idle {
				schema_version: c::PARANOID_SCHEMA_VERSION,
				min_protocol_version: *min_protocol_version,
			}),
			OpenedStorage::V2Migrating(bridge) => {
				let bridge = Arc::clone(bridge);
				let remaining_legacy_rows =
					has_remaining_migratable_legacy_rows(tx, v1_layout).await?;
				let remaining_legacy_component_schemas =
					count_remaining_legacy_component_schema_entries(
						tx,
						v1_layout,
						bridge.retired_v10.as_ref(),
					)
					.await?;
				Ok(PgUpgradeStatus::FromV1Migrating {
					remaining_legacy_rows,
					remaining_legacy_component_schemas,
					blocked_reason,
				})
			}
			OpenedStorage::Draining => {
				let live_migrating_instances =
					has_live_instances_below(tx, layout, c::PARANOID_PROTOCOL_VERSION).await?;
				Ok(PgUpgradeStatus::FromV1Draining {
					live_migrating_instances,
					blocked_reason,
				})
			}
		}
	})
	.await
}

/// The database records each committed phase. A new coordinator uses the
/// same transaction admission as an application request, even after a crash.
pub(crate) async fn run_background_upgrade_step(
	ctx: &Arc<RuntimeContext>,
) -> Result<BackgroundStepOutcome, ParanoidError> {
	loop {
		if !ctx.lifecycle.is_running() {
			return Err(ParanoidError::runtime_stopped());
		}
		let action = ctx
			.read(
				&ctx.background_pool,
				c::DB_UPGRADE_INSPECT_LABEL,
				async |tx| {
					Ok(match tx.admitted_storage() {
						OpenedStorage::V1Coexisting(snapshot) => {
							let snapshot = Arc::clone(snapshot);
							if ctx.storage_compatibility == PgStorageCompatibility::V1
								|| has_live_v1_participants(tx, &ctx.v1_layout).await?
								|| has_live_instances_below_epoch(
									tx,
									&ctx.layout,
									c::PARANOID_STORAGE_EPOCH_V2,
								)
								.await?
							{
								BackgroundDispatch::Wait
							} else {
								cutover::validate_snapshot_for_cutover(tx, ctx, &snapshot).await?;
								BackgroundDispatch::Cutover
							}
						}
						OpenedStorage::V2Migrating(_) => BackgroundDispatch::Backfill,
						OpenedStorage::Draining => {
							if has_live_instances_below(
								tx,
								&ctx.layout,
								c::PARANOID_PROTOCOL_VERSION,
							)
							.await?
							{
								BackgroundDispatch::Wait
							} else {
								BackgroundDispatch::Retire
							}
						}
						OpenedStorage::Idle { .. } => BackgroundDispatch::Idle,
					})
				},
			)
			.await?;
		let result = match action {
			BackgroundDispatch::Idle => return Ok(BackgroundStepOutcome::Idle),
			BackgroundDispatch::Wait => return Ok(BackgroundStepOutcome::Waiting),
			BackgroundDispatch::Cutover => cutover::perform_atomic_cutover(ctx).await,
			BackgroundDispatch::Backfill => {
				from_v1::backfill::run_bounded_backfill(ctx).await?;
				cutover::begin_drain(ctx).await
			}
			BackgroundDispatch::Retire => cutover::retire(ctx).await,
		};
		if let Err(error) = result {
			if error.kind() == ParanoidErrorKind::WaitingForOldInstances {
				return Ok(BackgroundStepOutcome::Waiting);
			}
			return Err(error);
		}
		ctx.set_upgrade_block_reason(None);
	}
}
