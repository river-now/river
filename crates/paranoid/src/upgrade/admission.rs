//! Single-transaction installation admission, V1/V2 detection, and heartbeat re-admission.

use primitives_rs::coherence::ReadCollector;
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
	InstallationVersions, OpenedStorage, PgStorageCompatibility, RuntimeMode, SharedRuntimeMode,
	pin_v1_control,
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
		return Ok(opened);
	}
	let (InstallationPolicy::CreateOrVerify, RecordedInstallationIdentity::DiscoverRecorded) =
		(policy, identity)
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
	insert_v2_installation_row(tx, layout, installation_id, None).await?;
	Ok(OpenedInstallation {
		installation_id,
		layout: layout.clone(),
		v1_layout: v1_layout.clone(),
		storage: OpenedStorage::Idle {
			min_protocol_version: c::PARANOID_PROTOCOL_VERSION,
		},
	})
}

pub(crate) struct RuntimeRegistration {
	pub(crate) instance_id: SortableId,
	pub(crate) storage_compatibility: PgStorageCompatibility,
	pub(crate) max_local_protocol: i32,
}

pub(crate) async fn open_or_create_and_admit_runtime(
	pool: &Pool<Write>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
	policy: InstallationPolicy,
	identity: RecordedInstallationIdentity,
	registration: RuntimeRegistration,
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
			registration.instance_id,
			protocol_version_for_mode(opened.storage.mode()).min(registration.max_local_protocol),
			registration.storage_compatibility,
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
			RuntimeRegistration {
				instance_id: ctx.instance_id,
				storage_compatibility: ctx.storage_compatibility,
				max_local_protocol: protocol,
			},
		)
		.await
		{
			Ok(admitted) => match admitted.storage.mode() {
				RuntimeMode::V1Coexisting => {}
				RuntimeMode::V2Migrating => ctx.mode.transition_to_v2_migrating(),
				RuntimeMode::V2Native => ctx.mode.transition_to_v2_native(),
			},
			Err(error) => {
				if matches!(
					error.kind(),
					ParanoidErrorKind::ConfigMismatch | ParanoidErrorKind::UnsupportedFormatVersion
				) {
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
				installation_id, ..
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
			})
		}
		V1ControlParseOutcome::FencedForV2 => {
			load_v2_installation(tx, layout, v1_layout, identity).await
		}
	}
}

// Schema version, protocol, upgrade state, and isolation follow every point result.
const POINT_ADMISSION_COLUMNS: usize = 4;

fn installation_mismatch() -> ParanoidError {
	ParanoidError::config_mismatch("the transaction does not address the admitted installation")
}

impl SharedRuntimeMode {
	/// Operations can share admission until application SQL could
	/// release the installation lock by rolling back to a savepoint.
	pub(crate) fn admit(
		&self,
		tx: &mut Tx<'_, impl AccessMode>,
		layout: &PgLayout,
		v1: &V1LegacyLayout,
	) -> impl Future<Output = Result<(), ParanoidError>> {
		self.admit_with_reads(tx, layout, v1, None)
	}

	async fn admit_with_reads(
		&self,
		tx: &mut Tx<'_, impl AccessMode>,
		layout: &PgLayout,
		v1: &V1LegacyLayout,
		reads: Option<&ReadCollector>,
	) -> Result<(), ParanoidError> {
		if tx.has_admission(self) {
			if let Some(reads) = reads {
				reads.unprovable();
			}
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
			"SELECT schema_version, min_protocol_version, upgrade_state, {read_committed}, \
			 {tracked} AND {in_recovery} FROM {table} \
			 WHERE id OPERATOR(pg_catalog.=) 1 AND installation_id OPERATOR(pg_catalog.=) $1",
			table = &layout.installation,
			read_committed = &crate::db::audited_sql::PgReadCommittedSql,
			tracked = &reads.is_some(),
			in_recovery = &crate::db::audited_sql::PgInRecoverySql,
		);
		let (schema_version, min_protocol_version, state, read_committed, in_recovery): (
			i32,
			i32,
			Option<serde_json::Value>,
			bool,
			bool,
		) = tx
			.fetch_optional_as(
				c::DB_INSTALLATION_ADMIT_LABEL,
				crate::db::owned_portable_query(sql)
					.bind_validated(self.installation_id().as_bytes().as_slice()),
			)
			.await?
			.ok_or_else(installation_mismatch)?;
		if in_recovery && let Some(reads) = reads {
			reads.unprovable();
		}
		let storage = self.validate_admission(
			InstallationVersions {
				schema_version,
				min_protocol_version,
			},
			state,
			read_committed,
		)?;
		tx.admit_storage(self, storage)
	}

	fn validate_admission(
		&self,
		versions: InstallationVersions,
		state: Option<serde_json::Value>,
		read_committed: bool,
	) -> Result<OpenedStorage, ParanoidError> {
		if !read_committed {
			return Err(ParanoidError::config_mismatch(
				c::INSTALLATION_ISOLATION_ERROR,
			));
		}
		let storage = OpenedStorage::from_v2(versions, state.as_ref())?;
		if self.load() != storage.mode() {
			if storage.mode() != RuntimeMode::V2Native {
				return Err(ParanoidError::config_mismatch(
					"the database is behind the admitted storage phase",
				));
			}
			self.transition_to_v2_native();
		}
		Ok(storage)
	}

	pub(crate) async fn read<R>(
		&self,
		database: impl Database<Read>,
		label: &'static str,
		layout: &PgLayout,
		v1: &V1LegacyLayout,
		work_fn: impl AsyncFnOnce(&mut Tx<'_, Read>) -> Result<R, ParanoidError>,
	) -> Result<R, ParanoidError> {
		run_transaction_read(database, label, async |tx| {
			self.admit(tx, layout, v1).await?;
			work_fn(tx).await
		})
		.await
	}
}

impl RuntimeContext {
	pub(crate) fn native_pool<'a, M: AccessMode>(
		&self,
		database: &'a impl Database<M>,
	) -> Option<&'a crate::db::pool::PoolInner> {
		if self.mode.load() == RuntimeMode::V2Native {
			database.standalone_pool()
		} else {
			None
		}
	}
}

impl SharedRuntimeMode {
	fn point_admission(&self, layout: &PgLayout) -> crate::db::PortableQuery {
		let admission = audited_sql!(
			"SELECT schema_version OPERATOR(pg_catalog.=) $2 AND min_protocol_version OPERATOR(pg_catalog.=) {protocol} AND {read_committed} AS admitted, \
			 schema_version, min_protocol_version, upgrade_state, {read_committed} AS read_committed \
			 FROM {table} WHERE id OPERATOR(pg_catalog.=) 1 \
			 AND installation_id OPERATOR(pg_catalog.=) $1",
			table = &layout.installation,
			read_committed = &crate::db::audited_sql::PgReadCommittedSql,
			protocol = &c::PARANOID_PROTOCOL_VERSION,
		);
		crate::db::owned_portable_query(admission)
			.bind_validated(self.installation_id().as_bytes().as_slice())
			.bind_validated(c::PARANOID_SCHEMA_VERSION)
	}

	fn check_native_point(
		&self,
		layout: &PgLayout,
		label: &'static str,
		row: &crate::db::PgRow,
	) -> Result<OpenedStorage, ParanoidError> {
		let report = |error| {
			crate::db::DatabaseError::for_statement(
				label,
				self.point_admission(layout).statement_template(),
				error,
			)
		};
		let schema_column = row
			.len()
			.checked_sub(POINT_ADMISSION_COLUMNS)
			.ok_or_else(installation_mismatch)?;
		self.validate_admission(
			InstallationVersions {
				schema_version: row.try_get(schema_column).map_err(report)?,
				min_protocol_version: row.try_get(schema_column + 1).map_err(report)?,
			},
			row.try_get(schema_column + 2).map_err(report)?,
			row.try_get(schema_column + 3).map_err(report)?,
		)
	}

	/// The left join retains the installation fields even on a cache miss.
	/// Validate those fields before decoding any data from the point query.
	pub(crate) async fn read_native_point(
		&self,
		layout: &PgLayout,
		pool: &crate::db::pool::PoolInner,
		label: &'static str,
		reads: Option<&ReadCollector>,
		point: crate::db::PortableQuery,
	) -> Result<crate::db::PgRow, ParanoidError> {
		let checked = |point| {
			let origin = if reads.is_some() {
				format!("{}, ", c::PG_IN_RECOVERY_SQL)
			} else {
				String::new()
			};
			self.point_admission(layout).compose(point, |admission, point| format!(
				"SELECT d.*, {origin}a.schema_version, a.min_protocol_version, a.upgrade_state, a.read_committed FROM ({admission}) AS a LEFT JOIN LATERAL (SELECT point.*, TRUE AS present FROM ({point}) AS point WHERE a.admitted) AS d ON TRUE"
			))
		};
		// PostgreSQL can reject a reference to a retired column before it
		// evaluates the admission predicate. Diagnose the protocol against
		// the installation alone without retrying the data statement.
		let (row, layout_error) = match pool.read_point(label, checked(point)).await {
			Ok(row) => (row, None),
			Err(error)
				if error.sql_state().is_some_and(|state| {
					matches!(
						state.as_str(),
						c::SQLSTATE_UNDEFINED_COLUMN
							| c::SQLSTATE_UNDEFINED_TABLE
							| c::SQLSTATE_WRONG_OBJECT_TYPE
					)
				}) =>
			{
				let probe = crate::db::owned_portable_query(audited_sql!("SELECT 1"));
				(
					pool.read_point(c::DB_INSTALLATION_ADMIT_LABEL, checked(probe))
						.await?,
					Some(error),
				)
			}
			Err(error) => return Err(error.into()),
		};
		let row = row.ok_or_else(installation_mismatch)?;
		self.check_native_point(layout, label, &row)?;
		if let Some(reads) = reads {
			let position = row
				.len()
				.checked_sub(POINT_ADMISSION_COLUMNS + 1)
				.ok_or_else(installation_mismatch)?;
			if row.try_get::<bool, _>(position).map_err(|error| {
				crate::db::DatabaseError::for_statement(label, c::PG_IN_RECOVERY_SQL, error)
			})? {
				reads.unprovable();
			}
		}
		if let Some(error) = layout_error {
			return Err(error.into());
		}
		Ok(row)
	}

	pub(crate) async fn read_optional_native_point<T: crate::db::FromRow>(
		&self,
		layout: &PgLayout,
		pool: &crate::db::pool::PoolInner,
		label: &'static str,
		reads: Option<&ReadCollector>,
		point: crate::db::PortableQuery,
	) -> Result<Option<T>, ParanoidError> {
		let statement = point.statement_template().to_owned();
		let row = self
			.read_native_point(layout, pool, label, reads, point)
			.await?;
		let report = |error| crate::db::DatabaseError::for_statement(label, &statement, error);
		let present = row
			.len()
			.checked_sub(POINT_ADMISSION_COLUMNS + 1 + usize::from(reads.is_some()))
			.ok_or_else(installation_mismatch)?;
		match row.try_get::<Option<bool>, _>(present).map_err(report)? {
			Some(true) => Ok(Some(T::from_row(&row).map_err(report)?)),
			None => Ok(None),
			Some(false) => Err(installation_mismatch()),
		}
	}
}

impl RuntimeContext {
	/// Point writes provide a CTE list ending in a query that returns the
	/// result followed by admission.*. Every effect, including a reservation
	/// or a row lock, must depend on a row from eligible.
	pub(crate) async fn write_single<R, T: crate::db::FromRow>(
		&self,
		database: impl Database<Write>,
		label: &'static str,
		prepare_fn: impl AsyncFnOnce(&mut Tx<'_, Write>) -> Result<Option<R>, ParanoidError>,
		build_fn: impl Fn() -> crate::db::PortableQuery,
		validate_fn: impl AsyncFnOnce(&mut Tx<'_, Write>, T) -> Result<R, ParanoidError>,
	) -> Result<R, ParanoidError> {
		self.write_single_then(
			database,
			label,
			prepare_fn,
			build_fn,
			validate_fn,
			|_, result| result,
		)
		.await
	}

	/// Transfer a validated result to its owner before transaction control
	/// begins, including when the V1 branch returns the result directly.
	pub(crate) async fn write_single_then<R, T: crate::db::FromRow, O>(
		&self,
		database: impl Database<Write>,
		label: &'static str,
		prepare_fn: impl AsyncFnOnce(&mut Tx<'_, Write>) -> Result<Option<R>, ParanoidError>,
		build_fn: impl Fn() -> crate::db::PortableQuery,
		validate_fn: impl AsyncFnOnce(&mut Tx<'_, Write>, T) -> Result<R, ParanoidError>,
		before_commit_fn: impl FnOnce(&mut Tx<'_, Write>, R) -> O,
	) -> Result<O, ParanoidError> {
		if let Some(pool) = self.native_pool(&database) {
			let query = build_fn();
			let template = query.statement_template().to_owned();
			return Box::pin(
				self.write_native_point(pool, label, query, async |tx, row| {
					let values = match row {
						Some(row) => T::from_row(&row).map_err(|error| {
							crate::db::DatabaseError::for_statement(label, &template, error)
						})?,
						// Native draining requires client-side metadata validation
						// before the guarded write can run on this transaction.
						None => Self::write_admitted_point(tx, label, build_fn()).await?,
					};
					let result = validate_fn(tx, values).await?;
					Ok(before_commit_fn(tx, result))
				}),
			)
			.await;
		}
		Box::pin(self.write(database, label, async |tx| {
			let result = match prepare_fn(tx).await? {
				Some(result) => result,
				None => {
					let values = Self::write_admitted_point(tx, label, build_fn()).await?;
					validate_fn(tx, values).await?
				}
			};
			Ok(before_commit_fn(tx, result))
		}))
		.await
	}

	pub(crate) async fn write_admitted_point<T: crate::db::FromRow>(
		tx: &mut Tx<'_, Write>,
		label: &'static str,
		query: crate::db::PortableQuery,
	) -> Result<T, ParanoidError> {
		let admission = crate::db::owned_portable_query(audited_sql!("SELECT TRUE AS admitted"));
		let statement = admission.compose(query, |admission, point| {
			format!("WITH admission AS ({admission}), eligible AS (SELECT 1), {point}")
		});
		Ok(tx.fetch_point_as(label, statement).await?)
	}

	/// Lock and check membership in the same snapshot as the data statement.
	/// Only a native installation with no upgrade metadata may reach the
	/// mutation. A draining installation must have its metadata decoded first.
	async fn write_native_point<R>(
		&self,
		pool: &crate::db::pool::PoolInner,
		label: &'static str,
		point: crate::db::PortableQuery,
		validate_fn: impl AsyncFnOnce(
			&mut Tx<'_, Write>,
			Option<crate::db::PgRow>,
		) -> Result<R, ParanoidError>,
	) -> Result<R, ParanoidError> {
		let statement = self.mode.point_admission(&self.layout).compose(point, |admission,point| format!(
			"WITH admission AS MATERIALIZED ({admission} FOR SHARE), eligible AS MATERIALIZED (SELECT 1 FROM admission WHERE admitted AND upgrade_state IS NULL), {point}"
		));
		let result = pool
			.write_point(label, statement, async |tx, row| {
				let row = row.ok_or_else(installation_mismatch)?;
				let storage = self.mode.check_native_point(&self.layout, label, &row)?;
				let executed = matches!(storage, OpenedStorage::Idle { .. });
				tx.admit_storage(&self.mode, storage)?;
				validate_fn(tx, executed.then_some(row)).await
			})
			.await;
		if let Err(error) = &result
			&& error.rollback_error().is_none()
			&& error.database_error().is_some_and(|error| {
				error.phase().is_none()
					&& error.sql_state().is_some_and(|code| {
						matches!(
							code.as_str(),
							c::SQLSTATE_UNDEFINED_COLUMN
								| c::SQLSTATE_UNDEFINED_TABLE
								| c::SQLSTATE_WRONG_OBJECT_TYPE
						)
					})
			}) {
			// Resolve a parse failure against the current protocol without
			// replaying any potentially effective data statement.
			let probe = crate::db::owned_portable_query(audited_sql!("SELECT 1"));
			self.mode
				.read_native_point(
					&self.layout,
					pool,
					c::DB_INSTALLATION_ADMIT_LABEL,
					None,
					probe,
				)
				.await?;
		}
		result
	}

	pub(crate) fn admit(
		&self,
		tx: &mut Tx<'_, impl AccessMode>,
	) -> impl Future<Output = Result<(), ParanoidError>> {
		self.mode.admit(tx, &self.layout, &self.v1_layout)
	}

	pub(crate) fn read<R>(
		&self,
		database: impl Database<Read>,
		label: &'static str,
		work_fn: impl AsyncFnOnce(&mut Tx<'_, Read>) -> Result<R, ParanoidError>,
	) -> impl Future<Output = Result<R, ParanoidError>> {
		self.read_with_evidence(database, label, None, work_fn)
	}

	pub(crate) async fn read_with_evidence<R>(
		&self,
		database: impl Database<Read>,
		label: &'static str,
		reads: Option<&ReadCollector>,
		work_fn: impl AsyncFnOnce(&mut Tx<'_, Read>) -> Result<R, ParanoidError>,
	) -> Result<R, ParanoidError> {
		run_transaction_read(database, label, async |tx| {
			self.mode
				.admit_with_reads(tx, &self.layout, &self.v1_layout, reads)
				.await?;
			work_fn(tx).await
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
		work_fn: impl AsyncFnOnce(&mut Tx<'_, Write>) -> Result<R, E>,
	) -> Result<R, E> {
		run_transaction_write(database, label, async |tx| {
			self.admit(tx).await?;
			// Legacy operations may mutate several records before decoding the next one.
			if !D::BORROWS_TRANSACTION || tx.storage_mode() == RuntimeMode::V2Native {
				return work_fn(tx).await;
			}
			in_savepoint(tx, work_fn).await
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
		work_fn: impl AsyncFnOnce(&mut Tx<'_, Write>) -> Result<R, E>,
	) -> Result<R, E> {
		run_transaction_write(database, label, async |tx| {
			self.admit(tx).await?;
			if D::BORROWS_TRANSACTION {
				in_savepoint(tx, work_fn).await
			} else {
				work_fn(tx).await
			}
		})
		.await
	}
}

async fn in_savepoint<R, E: crate::db::TransactionFailure>(
	tx: &mut Tx<'_, Write>,
	work_fn: impl AsyncFnOnce(&mut Tx<'_, Write>) -> Result<R, E>,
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
	let result = work_fn(tx).await;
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
