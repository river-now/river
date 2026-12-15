//! Single-transaction installation admission, V1/V2 detection, and heartbeat re-admission.

use primitives_rs::id::time_sortable::SortableId;

use crate::contract::constants as c;
use crate::db::{
	AccessMode, AuditedSql, Database, Pool, Read, Tx, Write, run_transaction_read,
	run_transaction_write,
};
use crate::installation::InstallationPolicy;
use crate::installation::context::RuntimeContext;
use crate::installation::instances::{
	protocol_version_for_mode, try_refresh_instance, upsert_instance,
};
use crate::installation::layout::{PgLayout, V1LegacyLayout};
use crate::installation::mode::{
	OpenedStorage, RecordedUpgrade, RuntimeMode, SharedRuntimeMode, pin_v1_control,
};
use crate::installation::{
	OpenedInstallation, PgInstallationState, RecordedInstallationIdentity, bootstrap_lock,
	insert_v2_installation_row, installation_state, load_v2_installation,
};
use crate::upgrade::from_v1::detect::{
	V1ControlParseOutcome, V1ControlSnapshot, V1DetectError, read_v1_control_snapshot,
};
use crate::{ParanoidError, ParanoidErrorKind};

/// Loads an existing V2 or legacy V1 installation inside `tx`, returning `None` when no
/// installation exists in the schema.
pub(crate) async fn load_existing_installation(
	tx: &mut Tx<'_, impl AccessMode>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
	identity: RecordedInstallationIdentity,
) -> Result<Option<OpenedInstallation>, ParanoidError> {
	match installation_state(tx, layout, v1_layout).await? {
		PgInstallationState::Current => load_v2_installation(tx, layout, v1_layout, identity)
			.await
			.map(Some),
		PgInstallationState::LegacyV1 => load_v1_installation(tx, layout, v1_layout, identity)
			.await
			.map(Some),
		PgInstallationState::Absent => Ok(None),
	}
}

/// Opens an existing V2 or legacy V1 installation in a read-only transaction, returning `None`
/// when no installation exists in the schema.
pub(crate) async fn try_load_existing_installation(
	database: impl Database<Read>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
	identity: RecordedInstallationIdentity,
) -> Result<Option<OpenedInstallation>, ParanoidError> {
	run_transaction_read(database, c::DB_INSTALLATION_OPEN_LABEL, async |tx| {
		load_existing_installation(tx, layout, v1_layout, identity).await
	})
	.await
}

/// Only the application pool may create an installation. A dedicated background
/// pool must register against the exact installation that the application opened.
pub(crate) async fn open_for_start(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
	policy: InstallationPolicy,
	identity: RecordedInstallationIdentity,
) -> Result<OpenedInstallation, ParanoidError> {
	bootstrap_lock::acquire_transaction_lock(tx).await?;
	if let Some(opened) = load_existing_installation(tx, layout, v1_layout, identity).await? {
		if let InstallationPolicy::CreateOrVerify(expected) = policy
			&& opened.queue_recovery != expected
		{
			return Err(ParanoidError::config_mismatch(format!(
				"installation records queue recovery {:?}, expected {expected:?}",
				opened.queue_recovery
			)));
		}
		return Ok(opened);
	}
	let (
		InstallationPolicy::CreateOrVerify(queue_recovery),
		RecordedInstallationIdentity::DiscoverRecorded,
	) = (policy, identity)
	else {
		return Err(ParanoidError::config_mismatch(
			"the required installation is absent",
		));
	};
	layout.ensure_schema(tx).await?;
	v1_layout.create_fence(tx).await?;
	layout.create_all_tables(tx).await?;
	let installation_id = SortableId::generate().map_err(|error| {
		ParanoidError::internal(format!("installation ID generation failed: {error}"))
	})?;
	insert_v2_installation_row(tx, layout, installation_id, queue_recovery, None).await?;
	Ok(OpenedInstallation {
		installation_id,
		layout: layout.clone(),
		v1_layout: v1_layout.clone(),
		storage: OpenedStorage::Idle {
			min_protocol_version: c::PARANOID_PROTOCOL_VERSION,
		},
		queue_recovery,
	})
}

#[allow(
	clippy::too_many_arguments,
	reason = "single-transaction startup and re-admission entrypoint"
)]
pub(crate) async fn open_or_create_and_admit_runtime(
	pool: &Pool<Write>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
	policy: InstallationPolicy,
	identity: RecordedInstallationIdentity,
	instance_id: SortableId,
	storage_epoch: i32,
	max_local_protocol: i32,
) -> Result<OpenedInstallation, ParanoidError> {
	run_transaction_write(pool, c::DB_INSTANCES_REGISTER_LABEL, async |tx| {
		let opened = open_for_start(tx, layout, v1_layout, policy, identity).await?;
		if matches!(opened.storage, OpenedStorage::V1Coexisting(_)) {
			opened
				.layout
				.ensure_v1_coexisting_additive_tables(tx)
				.await?;
		}
		upsert_instance(
			tx,
			&opened.layout,
			instance_id,
			protocol_version_for_mode(opened.storage.mode()).min(max_local_protocol),
			storage_epoch,
			c::DB_INSTANCES_REGISTER_LABEL,
		)
		.await?;
		Ok(opened)
	})
	.await
}

/// Renews an existing registration and returns the `protocol_version` persisted in
/// `paranoid_instances`. A missing row requires re-admission under the bootstrap lock before this
/// process can register again; a protocol-fence mismatch initiates runtime shutdown.
pub(crate) async fn refresh_or_readmit_instance(
	ctx: &RuntimeContext,
	label: &'static str,
) -> Result<i32, ParanoidError> {
	let protocol = protocol_version_for_mode(ctx.mode.load());
	let found = try_refresh_instance(
		&ctx.background_pool,
		&ctx.layout,
		ctx.instance_id,
		protocol,
		label,
	)
	.await?;
	if !found {
		match open_or_create_and_admit_runtime(
			&ctx.background_pool,
			&ctx.layout,
			&ctx.v1_layout,
			InstallationPolicy::OpenExisting,
			RecordedInstallationIdentity::Require(ctx.installation_id),
			ctx.instance_id,
			ctx.storage_compatibility.storage_epoch(),
			protocol,
		)
		.await
		{
			Ok(admitted) => match admitted.storage.mode() {
				RuntimeMode::V1Coexisting => {}
				RuntimeMode::V2Migrating => ctx.mode.transition_to_v2_migrating(),
				RuntimeMode::V2Native => ctx.mode.transition_to_v2_native(),
			},
			Err(error) => {
				if error.kind() == ParanoidErrorKind::ConfigMismatch {
					drop(ctx.lifecycle.initiate_shutdown());
				}
				return Err(error);
			}
		}
	}
	Ok(protocol)
}

async fn load_v1_installation(
	tx: &mut Tx<'_, impl AccessMode>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
	identity: RecordedInstallationIdentity,
) -> Result<OpenedInstallation, ParanoidError> {
	pin_v1_control(tx, v1_layout).await?;
	let inspected = read_v1_control_snapshot(tx, v1_layout)
		.await
		.map_err(|error| match error {
			V1DetectError::Database(db) => ParanoidError::from(db),
			V1DetectError::ActiveV10SourceData => ParanoidError::config_mismatch(
				"this installation still holds unmigrated data in 0.0.0-pre.10 tables; complete v10 data retirement before upgrading to V2",
			),
			V1DetectError::InvalidControl(message) => ParanoidError::config_mismatch(message),
		})?;

	match inspected {
		V1ControlParseOutcome::Active(
			snapshot @ V1ControlSnapshot {
				installation_id,
				queue_recovery,
				..
			},
		) => {
			if let RecordedInstallationIdentity::Require(expected) = identity
				&& installation_id != expected
			{
				return Err(ParanoidError::config_mismatch(format!(
					"recorded v1 installation_id {installation_id} does not match required {expected}"
				)));
			}
			Ok(OpenedInstallation {
				installation_id,
				layout: layout.clone(),
				v1_layout: v1_layout.clone(),
				storage: OpenedStorage::V1Coexisting(std::sync::Arc::new(snapshot)),
				queue_recovery,
			})
		}
		V1ControlParseOutcome::FencedForV2 => {
			load_v2_installation(tx, layout, v1_layout, identity).await
		}
	}
}

impl SharedRuntimeMode {
	/// Operations can share admission until application SQL could
	/// release the installation lock by rolling back to a savepoint.
	pub(crate) async fn admit(
		&self,
		tx: &mut Tx<'_, impl AccessMode>,
		layout: &PgLayout,
		v1: &V1LegacyLayout,
	) -> Result<(), ParanoidError> {
		if tx.has_admission(self) {
			return Ok(());
		}
		if self.load() == RuntimeMode::V1Coexisting {
			let opened = load_v1_installation(
				tx,
				layout,
				v1,
				RecordedInstallationIdentity::Require(self.installation_id()),
			)
			.await?;
			match opened.storage.mode() {
				RuntimeMode::V1Coexisting => {}
				RuntimeMode::V2Migrating => self.transition_to_v2_migrating(),
				RuntimeMode::V2Native => self.transition_to_v2_native(),
			}
			return tx.admit_storage(self, opened.storage);
		}
		let sql = audited_sql!(
			"SELECT min_protocol_version, upgrade_state, {read_committed} FROM {table} WHERE id OPERATOR(pg_catalog.=) 1 \
			 AND installation_id OPERATOR(pg_catalog.=) $1 \
			 AND schema_version OPERATOR(pg_catalog.=) $2",
			table = &layout.installation,
			read_committed = &crate::db::audited_sql::PgReadCommittedSql,
		);
		let (protocol, state, read_committed): (i32, Option<serde_json::Value>, bool) = tx
			.fetch_optional_as(
				c::DB_INSTALLATION_ADMIT_LABEL,
				crate::db::owned_portable_query(sql)
					.bind_validated(self.installation_id().as_bytes().as_slice())
					.bind_validated(c::PARANOID_SCHEMA_VERSION),
			)
			.await?
			.ok_or_else(|| {
				ParanoidError::config_mismatch(
					"the transaction addresses another installation or an unsupported schema",
				)
			})?;
		if !read_committed {
			return Err(ParanoidError::config_mismatch(
				c::INSTALLATION_ISOLATION_ERROR,
			));
		}
		if protocol > c::PARANOID_PROTOCOL_VERSION {
			return Err(ParanoidError::unsupported_version(format!(
				"installation requires protocol {protocol}, binary supports {}",
				c::PARANOID_PROTOCOL_VERSION
			)));
		}
		let storage = OpenedStorage::from_v2(protocol, RecordedUpgrade::decode(state.as_ref())?)?;
		if self.load() != storage.mode() {
			if storage.mode() != RuntimeMode::V2Native {
				return Err(ParanoidError::config_mismatch(
					"the database is behind the admitted storage phase",
				));
			}
			self.transition_to_v2_native();
		}
		tx.admit_storage(self, storage)
	}

	pub(crate) async fn read<R>(
		&self,
		database: impl Database<Read>,
		label: &'static str,
		layout: &PgLayout,
		v1: &V1LegacyLayout,
		work: impl AsyncFnOnce(&mut Tx<'_, Read>) -> Result<R, ParanoidError>,
	) -> Result<R, ParanoidError> {
		run_transaction_read(database, label, async |tx| {
			self.admit(tx, layout, v1).await?;
			work(tx).await
		})
		.await
	}
}

impl RuntimeContext {
	pub(crate) async fn admit(
		&self,
		tx: &mut Tx<'_, impl AccessMode>,
	) -> Result<(), ParanoidError> {
		self.mode.admit(tx, &self.layout, &self.v1_layout).await
	}

	pub(crate) async fn read<R>(
		&self,
		database: impl Database<Read>,
		label: &'static str,
		work: impl AsyncFnOnce(&mut Tx<'_, Read>) -> Result<R, ParanoidError>,
	) -> Result<R, ParanoidError> {
		run_transaction_read(database, label, async |tx| {
			self.admit(tx).await?;
			work(tx).await
		})
		.await
	}

	pub(crate) async fn write<
		R,
		E: crate::db::TransactionFailure + From<ParanoidError>,
		D: Database<Write>,
	>(
		&self,
		database: D,
		label: &'static str,
		work: impl AsyncFnOnce(&mut Tx<'_, Write>) -> Result<R, E>,
	) -> Result<R, E> {
		run_transaction_write(database, label, async |tx| {
			self.admit(tx).await?;
			// Legacy operations may mutate several records before decoding the next one.
			if !D::BORROWS_TRANSACTION || tx.storage_mode() == RuntimeMode::V2Native {
				return work(tx).await;
			}
			in_savepoint(tx, work).await
		})
		.await
	}

	/// Protects operations that can write before discovering a recoverable error.
	/// A caller can catch that error and still commit the surrounding transaction.
	pub(crate) async fn write_with_savepoint<
		R,
		E: crate::db::TransactionFailure + From<ParanoidError>,
		D: Database<Write>,
	>(
		&self,
		database: D,
		label: &'static str,
		work: impl AsyncFnOnce(&mut Tx<'_, Write>) -> Result<R, E>,
	) -> Result<R, E> {
		run_transaction_write(database, label, async |tx| {
			self.admit(tx).await?;
			if D::BORROWS_TRANSACTION {
				in_savepoint(tx, work).await
			} else {
				work(tx).await
			}
		})
		.await
	}
}

async fn in_savepoint<R, E: crate::db::TransactionFailure>(
	tx: &mut Tx<'_, Write>,
	work: impl AsyncFnOnce(&mut Tx<'_, Write>) -> Result<R, E>,
) -> Result<R, E> {
	let control = c::DB_OPERATION_SAVEPOINT_LABEL;
	tx.exec_transaction_control(
		control,
		crate::db::TransactionPhase::Savepoint,
		AuditedSql::from_static(c::DB_OPERATION_SAVEPOINT),
	)
	.await
	.map_err(E::from_database_error)?;
	let saved_hooks = tx.snapshot_before_commit_hooks();
	let result = work(tx).await;
	if let Err(error) = result {
		if let Err(rollback) = tx
			.exec_transaction_control(
				control,
				crate::db::TransactionPhase::RollbackToSavepoint,
				AuditedSql::from_static(c::DB_OPERATION_ROLLBACK),
			)
			.await
		{
			return Err(E::from_rollback_failure(error, rollback));
		}
		tx.restore_before_commit_hooks(saved_hooks);
		if let Err(release) = tx
			.exec_transaction_control(
				control,
				crate::db::TransactionPhase::ReleaseSavepoint,
				AuditedSql::from_static(c::DB_OPERATION_RELEASE),
			)
			.await
		{
			return Err(E::from_rollback_failure(error, release));
		}
		return Err(error);
	}
	tx.exec_transaction_control(
		control,
		crate::db::TransactionPhase::ReleaseSavepoint,
		AuditedSql::from_static(c::DB_OPERATION_RELEASE),
	)
	.await
	.map_err(E::from_database_error)?;
	result
}
