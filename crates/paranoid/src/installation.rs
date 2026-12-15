//! Installation layout, format-version fencing, queue recovery policy, and internal installation
//! metadata primitives.
//!
//! Applications start and inspect installations through [`Paranoid::start`](crate::runtime::Paranoid::start)
//! and [`Paranoid::inspect`](crate::runtime::Paranoid::inspect), and observe installations read-only
//! through [`DetachedObserver`](crate::runtime::DetachedObserver). Applications interact with
//! Paranoid storage exclusively through Paranoid's Rust APIs so that Paranoid can evolve internal
//! tables and representations online without downtime.

use primitives_rs::id::time_sortable::SortableId;
use sqlx::Row;

use crate::contract::constants as c;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::bytea::Bytea;
use crate::db::{
	AccessMode, Database, DatabaseError, PgSchemaName, Read, Tx, Write, owned_portable_query,
	run_transaction_read,
};
pub use crate::{InvalidInputError, ParanoidError, ParanoidErrorKind};

pub(crate) mod bootstrap_lock;
pub(crate) mod context;
pub(crate) mod expiry;
pub(crate) mod format_fence;
pub(crate) mod instances;
pub(crate) mod layout;
pub(crate) mod lifecycle;
pub(crate) mod mode;
mod queue_recovery;

pub use queue_recovery::{QueueDeadLetterPolicy, QueueRecoveryPolicy};

use layout::{PgLayout, V1LegacyLayout, relation_exists};
use mode::{OpenedStorage, RecordedUpgrade};

/// Specifies whether startup may create an installation in the primary database.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstallationPolicy {
	/// Require an existing installation and use its recorded recovery policy.
	OpenExisting,
	/// Create an installation if absent or require an exact recovery policy match.
	CreateOrVerify(QueueRecoveryPolicy),
}

/// Whether opening an existing installation discovers the recorded installation ID or requires an
/// exact ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordedInstallationIdentity {
	/// Accept and return whichever installation ID is recorded in the schema.
	DiscoverRecorded,
	/// Require the recorded installation ID to equal this exact ID.
	Require(SortableId),
}

/// What a PostgreSQL schema contains.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PgInstallationState {
	/// No Paranoid installation exists in the schema.
	Absent,
	/// A current V2 installation exists in the schema.
	Current,
	/// A five-table v1 (`0.0.1-pre.0` through `0.0.1-pre.14`) installation exists in the schema
	/// and runs in zero-downtime coexistence mode until every live instance declares
	/// [`PgStorageCompatibility::V2`](crate::runtime::PgStorageCompatibility::V2) and all live v1
	/// binaries drain.
	LegacyV1,
}

/// Validated metadata for an opened installation before constructing a live runtime or observer.
pub(crate) struct OpenedInstallation {
	pub(crate) installation_id: SortableId,
	pub(crate) layout: PgLayout,
	pub(crate) v1_layout: V1LegacyLayout,
	pub(crate) storage: OpenedStorage,
	pub(crate) queue_recovery: QueueRecoveryPolicy,
}

/// Inspects what is recorded in `schema` without modifying the database.
pub(crate) async fn inspect_installation_state(
	database: impl Database<Read>,
	schema: &PgSchemaName,
) -> Result<PgInstallationState, ParanoidError> {
	let layout = PgLayout::new(schema);
	let v1_layout = V1LegacyLayout::new(schema);
	run_transaction_read(database, c::DB_INSTALLATION_INSPECT_LABEL, async |tx| {
		installation_state(tx, &layout, &v1_layout).await
	})
	.await
}

/// Inserts the singleton metadata row into `paranoid_installation`.
pub(crate) async fn insert_v2_installation_row(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	installation_id: SortableId,
	queue_recovery: QueueRecoveryPolicy,
	upgrade_state: Option<&serde_json::Value>,
) -> Result<(), DatabaseError> {
	let sql = audited_sql!(
		"WITH db_clock AS MATERIALIZED (SELECT {clock} AS now_micros) \
		 INSERT INTO {table} (\
			id, installation_id, schema_version, min_protocol_version, \
			queue_stale_threshold_micros, queue_dead_letter_policy, \
			upgrade_state, created_at, updated_at\
		) SELECT 1, $1, $2, $3, $4, $5, $6, db_clock.now_micros, db_clock.now_micros FROM db_clock",
		table = &layout.installation,
		clock = &PgStatementMicrosSql,
	);
	tx.exec(
		c::DB_INSTALLATION_CREATE_FRESH_LABEL,
		owned_portable_query(sql)
			.bind_validated(installation_id.as_bytes().as_slice())
			.bind_validated(c::PARANOID_SCHEMA_VERSION)
			.bind_validated(c::PARANOID_PROTOCOL_VERSION)
			.bind_validated(queue_recovery.stale_threshold_micros())
			.bind_validated(queue_recovery.dead_letters().to_code())
			.bind_validated(upgrade_state),
	)
	.await
	.map(|_| ())
}

/// Check the installation before interpreting any phase-specific metadata.
pub(crate) async fn read_recorded_upgrade(
	tx: &mut Tx<'_, impl AccessMode>,
	layout: &PgLayout,
	identity: RecordedInstallationIdentity,
) -> Result<Option<RecordedUpgrade>, ParanoidError> {
	if !relation_exists(tx, &layout.installation).await? {
		return Ok(None);
	}
	let sql = audited_sql!(
		"SELECT schema_version, min_protocol_version, upgrade_state, installation_id \
		 FROM {table} WHERE id OPERATOR(pg_catalog.=) 1",
		table = &layout.installation,
	);
	let Some((schema_version, min_protocol_version, upgrade_state, Bytea(actual))) = tx
		.fetch_optional_as::<(i32, i32, Option<serde_json::Value>, Bytea)>(
			c::DB_UPGRADE_INSPECT_LABEL,
			sql,
		)
		.await?
	else {
		return Ok(None);
	};
	if let RecordedInstallationIdentity::Require(expected) = identity
		&& actual.as_slice() != expected.as_bytes().as_slice()
	{
		return Err(ParanoidError::config_mismatch(
			"the upgrade transaction addresses another installation",
		));
	}
	if schema_version != c::PARANOID_SCHEMA_VERSION
		|| min_protocol_version != c::PARANOID_PROTOCOL_VERSION
	{
		return Err(ParanoidError::unsupported_version(format!(
			"unsupported installation schema {schema_version} or minimum protocol {min_protocol_version}"
		)));
	}
	Ok(Some(RecordedUpgrade::decode(upgrade_state.as_ref())?))
}

const INSTALLATION_TABLES_EXIST_TEMPLATE: crate::db::SqlTemplate =
	crate::db::sql_template!(c::PG_INSTALLATION_TABLES_EXIST_SQL);

pub(crate) async fn installation_state(
	tx: &mut Tx<'_, impl AccessMode>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
) -> Result<PgInstallationState, ParanoidError> {
	let label = c::DB_INSTALLATION_VALIDATE_TABLE_LABEL;
	let (has_v2_table, has_v1_control): (bool, bool) = tx
		.fetch_one_as(
			label,
			owned_portable_query(INSTALLATION_TABLES_EXIST_TEMPLATE)
				.bind_validated(layout.installation.quoted().to_string())
				.bind_validated(v1_layout.control.quoted().to_string()),
		)
		.await?;
	if has_v2_table {
		let sql = audited_sql!(
			"SELECT EXISTS (SELECT 1 FROM {table} WHERE id OPERATOR(pg_catalog.=) 1)",
			table = &layout.installation
		);
		if tx
			.fetch_one_scalar::<bool>(c::DB_INSTALLATION_INSPECT_LABEL, sql)
			.await?
		{
			if !has_v1_control {
				return Err(ParanoidError::config_mismatch(
					"V2 installation lacks the required V1 control fence",
				));
			}
			return Ok(PgInstallationState::Current);
		}
	}
	if has_v1_control {
		return Ok(PgInstallationState::LegacyV1);
	}
	if has_v2_table {
		return Err(ParanoidError::config_mismatch(
			"paranoid_installation table exists but has no singleton row",
		));
	}
	Ok(PgInstallationState::Absent)
}

pub(crate) async fn load_v2_installation(
	tx: &mut Tx<'_, impl AccessMode>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
	identity: RecordedInstallationIdentity,
) -> Result<OpenedInstallation, ParanoidError> {
	layout.validate_all_tables_exist(tx).await?;

	let sql = audited_sql!(
		"SELECT installation_id, schema_version, min_protocol_version, \
		        queue_stale_threshold_micros, queue_dead_letter_policy, upgrade_state, {read_committed}, \
				EXISTS (SELECT 1 FROM {control} WHERE namespace OPERATOR(pg_catalog.=) $1 \
				AND key OPERATOR(pg_catalog.=) $2 AND body OPERATOR(pg_catalog.=) $3 AND expires_at IS NULL) \
		 FROM {table} WHERE id OPERATOR(pg_catalog.=) 1",
		read_committed = &crate::db::audited_sql::PgReadCommittedSql,
		table = &layout.installation,
		control = &v1_layout.control,
	);
	let row = tx
		.fetch_optional(
			c::DB_INSTALLATION_OPEN_LABEL,
			owned_portable_query(&sql)
				.bind_validated(c::V1_NAMESPACE_INSTALLATION)
				.bind_validated(c::V1_CONTROL_RECORD_KEY)
				.bind_validated(crate::contract::V1_CONTROL_FENCE.as_slice()),
		)
		.await?
		.ok_or_else(|| {
			ParanoidError::config_mismatch(
				"paranoid_installation table exists but has no singleton row",
			)
		})?;

	let fenced: bool = row.try_get(7).map_err(|error| {
		DatabaseError::for_statement(c::DB_INSTALLATION_OPEN_LABEL, sql.as_str(), error)
	})?;
	if !fenced {
		return Err(ParanoidError::config_mismatch(
			"missing or invalid V1 control fence",
		));
	}
	let read_committed: bool = row.try_get(6).map_err(|error| {
		DatabaseError::for_statement(c::DB_INSTALLATION_OPEN_LABEL, sql.as_str(), error)
	})?;
	if !read_committed {
		return Err(ParanoidError::config_mismatch(
			c::INSTALLATION_ISOLATION_ERROR,
		));
	}
	let Bytea(raw_id): Bytea = row.try_get(0).map_err(|error| {
		DatabaseError::for_statement(c::DB_INSTALLATION_OPEN_LABEL, sql.as_str(), error)
	})?;
	let id_bytes: [u8; 16] = raw_id
		.try_into()
		.map_err(|_| ParanoidError::config_mismatch("recorded installation_id is not 16 bytes"))?;
	let installation_id = SortableId::from_bytes(&id_bytes).map_err(|error| {
		ParanoidError::config_mismatch(format!("recorded installation_id is invalid: {error}"))
	})?;
	if let RecordedInstallationIdentity::Require(expected) = identity
		&& installation_id != expected
	{
		return Err(ParanoidError::config_mismatch(format!(
			"recorded installation_id {installation_id} does not match required {expected}"
		)));
	}

	let schema_version: i32 = row.try_get(1).map_err(|error| {
		DatabaseError::for_statement(c::DB_INSTALLATION_OPEN_LABEL, sql.as_str(), error)
	})?;
	if schema_version != c::PARANOID_SCHEMA_VERSION {
		return Err(ParanoidError::config_mismatch(format!(
			"recorded schema_version {schema_version} is unsupported by this binary (expected {})",
			c::PARANOID_SCHEMA_VERSION
		)));
	}

	let min_protocol_version: i32 = row.try_get(2).map_err(|error| {
		DatabaseError::for_statement(c::DB_INSTALLATION_OPEN_LABEL, sql.as_str(), error)
	})?;
	if min_protocol_version > c::PARANOID_PROTOCOL_VERSION {
		return Err(ParanoidError::config_mismatch(format!(
			"recorded min_protocol_version {min_protocol_version} exceeds this binary's protocol_version {}",
			c::PARANOID_PROTOCOL_VERSION
		)));
	}

	let stale_micros: i64 = row.try_get(3).map_err(|error| {
		DatabaseError::for_statement(c::DB_INSTALLATION_OPEN_LABEL, sql.as_str(), error)
	})?;
	let dead_letter_code: i16 = row.try_get(4).map_err(|error| {
		DatabaseError::for_statement(c::DB_INSTALLATION_OPEN_LABEL, sql.as_str(), error)
	})?;
	let dead_letters = QueueDeadLetterPolicy::from_code(dead_letter_code).ok_or_else(|| {
		ParanoidError::config_mismatch(format!(
			"recorded queue_dead_letter_policy code {dead_letter_code} is invalid"
		))
	})?;
	let queue_recovery = QueueRecoveryPolicy::from_positive_micros(stale_micros, dead_letters)
		.map_err(|error| {
			ParanoidError::config_mismatch(format!(
				"recorded queue_recovery policy is invalid: {error}"
			))
		})?;

	let upgrade_state: Option<serde_json::Value> = row.try_get(5).map_err(|error| {
		DatabaseError::for_statement(c::DB_INSTALLATION_OPEN_LABEL, sql.as_str(), error)
	})?;
	let storage = OpenedStorage::from_v2(
		min_protocol_version,
		RecordedUpgrade::decode(upgrade_state.as_ref())
			.map_err(|error| ParanoidError::config_mismatch(error.to_string()))?,
	)?;

	Ok(OpenedInstallation {
		installation_id,
		layout: layout.clone(),
		v1_layout: v1_layout.clone(),
		storage,
		queue_recovery,
	})
}
