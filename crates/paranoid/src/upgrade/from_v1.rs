//! Self-contained zero-downtime online upgrade from published `paranoid 0.0.1-pre.14` (v1) into
//! V2 dedicated typed PostgreSQL tables.
//!
//! All knowledge of the five legacy tables (`paranoid_control`, `paranoid_core`, `paranoid_queue`,
//! `paranoid_fleet`, and `paranoid_app`) and their `0.0.1-pre.14` JSON/key wire formats stays
//! isolated inside this module with zero dependencies on steady-state KV, Fleet, or Queue engines.

use std::any::Any;

use futures_core::future::BoxFuture;

use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::{
	AccessMode, BeforeCommitHook, DatabaseError, PgQualifiedTableName, Tx, Write,
	owned_portable_query,
};
use crate::error::ParanoidError;

pub(crate) mod backfill;
pub(crate) mod cache;
pub(crate) mod codec;
pub(crate) mod cutover;
pub(crate) mod detect;
pub(crate) mod fleet;
pub(crate) mod kv;
pub(crate) mod queue;
pub(crate) mod throttler;
pub(crate) mod v1_table;

/// Error returned by the isolated `from_v1` coexistence and lazy-migration bridges.
#[derive(Debug, thiserror::Error)]
pub(crate) enum V1BridgeError {
	/// A database statement failed.
	#[error("v1 upgrade bridge database work failed")]
	Database(#[from] DatabaseError),
	/// The requested operation cannot be represented in V1.
	#[error("v1 upgrade bridge precondition failed: {0}")]
	PreconditionFailed(std::borrow::Cow<'static, str>),
	/// The caller's configuration disagrees with the installed V1 scope policy.
	#[error("v1 upgrade bridge configuration mismatch: {0}")]
	ConfigMismatch(String),
	/// A signed 64-bit integer addition overflowed in legacy v1 counter storage.
	#[error("v1 counter arithmetic overflowed signed 64-bit bounds")]
	ArithmeticOverflow,
	/// A legacy `0.0.1-pre.14` row could not be decoded or encoded.
	#[error("v1 upgrade bridge failed to decode legacy record: {0}")]
	Decode(String),
}

impl V1BridgeError {
	fn precondition_failed(message: impl Into<std::borrow::Cow<'static, str>>) -> Self {
		Self::PreconditionFailed(message.into())
	}

	fn config_mismatch(message: impl Into<String>) -> Self {
		Self::ConfigMismatch(message.into())
	}
}

impl From<V1BridgeError> for ParanoidError {
	fn from(error: V1BridgeError) -> Self {
		match error {
			V1BridgeError::Database(db) => Self::from(db),
			V1BridgeError::PreconditionFailed(message) => Self::precondition_failed(message),
			V1BridgeError::ConfigMismatch(message) => Self::config_mismatch(message),
			V1BridgeError::ArithmeticOverflow => {
				Self::overflow("v1 counter arithmetic overflowed signed 64-bit bounds")
			}
			V1BridgeError::Decode(message) => Self::invalid_state(message),
		}
	}
}

/// Reads PostgreSQL's statement clock in Unix microseconds.
pub(crate) async fn read_statement_clock(
	tx: &mut Tx<'_, impl AccessMode>,
	label: &'static str,
) -> Result<i64, V1BridgeError> {
	let sql = audited_sql!("SELECT {clock}", clock = &PgStatementMicrosSql);
	tx.fetch_one_scalar(label, sql)
		.await
		.map_err(V1BridgeError::Database)
}

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
struct PendingV1AbsentLock {
	table: PgQualifiedTableName,
	namespace: Vec<u8>,
	key: Vec<u8>,
}

#[derive(Clone, Default)]
struct V1PendingAbsentLocks {
	entries: std::collections::BTreeMap<PendingV1AbsentLock, &'static str>,
}

impl BeforeCommitHook for V1PendingAbsentLocks {
	fn as_any_mut(&mut self) -> &mut dyn Any {
		self
	}

	fn clone_box(&self) -> Box<dyn BeforeCommitHook> {
		Box::new(self.clone())
	}

	fn run<'a, 'tx>(
		self: Box<Self>,
		tx: &'a mut Tx<'tx, Write>,
	) -> BoxFuture<'a, Result<(), DatabaseError>> {
		Box::pin(async move {
			let v1_admitted = matches!(
				tx.try_admitted_storage(),
				Some(crate::installation::mode::OpenedStorage::V1Coexisting(_))
			);
			let mut active_schemas = std::collections::BTreeMap::<String, bool>::new();
			for (entry, label) in self.entries {
				if !v1_admitted {
					let schema_key = entry.table.schema().as_str().to_owned();
					let active = match active_schemas.get(&schema_key).copied() {
						Some(active) => active,
						None => {
							let v1_layout = crate::installation::layout::V1LegacyLayout::new(
								entry.table.schema(),
							);
							let active = if crate::installation::layout::relation_exists(
								tx,
								&v1_layout.control,
							)
							.await?
							{
								crate::installation::mode::pin_v1_control(tx, &v1_layout).await?;
								let control_sql = audited_sql!(
									"SELECT body FROM {table} \
									 WHERE namespace OPERATOR(pg_catalog.=) $1 \
									   AND key OPERATOR(pg_catalog.=) $2",
									table = &v1_layout.control,
								);
								let body: Option<Option<crate::db::bytea::Bytea>> = tx
									.fetch_optional_scalar(
										crate::contract::constants::DB_INSTALLATION_OPEN_LABEL,
										owned_portable_query(control_sql)
											.bind_validated(
												crate::contract::constants::V1_NAMESPACE_INSTALLATION,
											)
											.bind_validated(
												crate::contract::constants::V1_CONTROL_RECORD_KEY,
											),
									)
									.await?;
								matches!(
									body,
									Some(Some(crate::db::bytea::Bytea(bytes)))
										if bytes.as_slice() != crate::contract::V1_CONTROL_FENCE.as_slice()
								)
							} else {
								false
							};
							active_schemas.insert(schema_key, active);
							active
						}
					};
					if !active {
						continue;
					}
				}
				let sql = audited_sql!(
					"DELETE FROM {table} \
					 WHERE namespace OPERATOR(pg_catalog.=) $1 \
					   AND key OPERATOR(pg_catalog.=) $2 \
					   AND body IS NULL",
					table = &entry.table,
				);
				tx.exec(
					label,
					owned_portable_query(sql)
						.bind_validated(entry.namespace.as_slice())
						.bind_validated(entry.key.as_slice()),
				)
				.await?;
			}
			Ok(())
		})
	}
}

/// Records an uncommitted legacy v1 absent-key lock placeholder row (`body IS NULL`) so
/// [`Tx::commit`] deletes it if it still exists. A savepoint rollback can restore
/// the placeholder after a write, so keep the entry until commit.
pub(crate) fn record_v1_absent_lock(
	tx: &mut Tx<'_, Write>,
	table: PgQualifiedTableName,
	namespace: &[u8],
	key: &[u8],
	label: &'static str,
) {
	let locks = tx.before_commit_hook_mut::<V1PendingAbsentLocks>();
	locks
		.entries
		.entry(PendingV1AbsentLock {
			table,
			namespace: namespace.to_vec(),
			key: key.to_vec(),
		})
		.or_insert(label);
}
