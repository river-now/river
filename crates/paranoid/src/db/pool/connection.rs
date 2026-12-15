use super::statement_state::{
	InterruptedStatementDiscardError, StatementFailureTracker, StatementInterruption,
};
use crate::contract::constants::{
	DB_TX_FAULT_ABORT_LABEL, DB_TX_FAULT_ABORT_SQL, SQLSTATE_DIVISION_BY_ZERO,
	SQLSTATE_IN_FAILED_SQL_TRANSACTION,
};
use crate::db::operation_observer::OperationFaultError;
use crate::db::{DatabaseError, raw_simple_sql};
use sqlx::pool::PoolConnection;
use sqlx::{PgConnection, PgPool, Postgres};
use std::fmt;
use std::sync::Arc;

/// Reports whether a statement error may have aborted PostgreSQL's transaction block.
///
/// `RowNotFound` is a driver-side missing-row error rather than a server or transport error.
pub(super) fn should_note_statement_failure(error: &sqlx::Error) -> bool {
	!matches!(error, sqlx::Error::RowNotFound)
}

enum GuardedPoolConnectionState {
	Attached { pooled: PoolConnection<Postgres> },
	Released,
}

/// Owns a checked-out pooled PostgreSQL connection and the captured Tokio runtime handle.
///
/// Only [`return_to_pool`](Self::return_to_pool) returns the connection to the pool. Dropping in
/// any other state closes the connection on the captured runtime handle, so an unknown-state
/// connection never returns to the pool and dropping outside a Tokio context never panics.
pub(super) struct GuardedPoolConnection {
	state: GuardedPoolConnectionState,
	runtime: tokio::runtime::Handle,
}

impl GuardedPoolConnection {
	pub(super) async fn acquire(
		pool: &PgPool,
		runtime: tokio::runtime::Handle,
	) -> Result<Self, sqlx::Error> {
		let pooled = pool.acquire().await?;
		Ok(Self {
			state: GuardedPoolConnectionState::Attached { pooled },
			runtime,
		})
	}

	pub(super) fn connection_mut(&mut self) -> &mut PgConnection {
		match &mut self.state {
			GuardedPoolConnectionState::Attached { pooled } => pooled,
			GuardedPoolConnectionState::Released => {
				unreachable!("a guarded pool connection is used only while attached")
			}
		}
	}

	fn take(&mut self) -> Option<PoolConnection<Postgres>> {
		let GuardedPoolConnectionState::Attached { pooled } =
			std::mem::replace(&mut self.state, GuardedPoolConnectionState::Released)
		else {
			return None;
		};
		Some(pooled)
	}

	pub(super) fn return_to_pool(mut self) {
		let pooled = self
			.take()
			.expect("only an attached connection can return to the pool");
		// SQLx checks the connection before reuse. A confirmed transaction result
		// must not wait for that separate exchange or for pool replenishment.
		let _enter = self.runtime.enter();
		drop(pooled);
	}
}

impl Drop for GuardedPoolConnection {
	fn drop(&mut self) {
		if let Some(mut pooled) = self.take() {
			// SQLx spawns the bounded close task on the current runtime.
			let _enter = self.runtime.enter();
			pooled.close_on_drop();
			drop(pooled);
		}
	}
}

#[derive(Debug)]
enum TransactionConnectionLifecycle {
	Beginning,
	Active,
	Ending,
}

/// The pool guard owns the connection throughout the transaction. Only a confirmed
/// commit or rollback permits the ending task to return it to the pool.
pub(super) struct TransactionConnection {
	guarded: GuardedPoolConnection,
	lifecycle: TransactionConnectionLifecycle,
	/// Whether a statement on this connection failed, whichever error its caller returned. Such
	/// a failure can leave PostgreSQL's transaction aborted, and PostgreSQL ends an aborted
	/// transaction with a rollback when it commits, and reports no error.
	statement_failed: StatementFailureTracker,
	/// Shared with `Tx` so statements fail closed after an interrupted statement.
	interrupted_statement: Arc<StatementInterruption>,
}

impl fmt::Debug for TransactionConnection {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("TransactionConnection")
			.field("lifecycle", &self.lifecycle)
			.finish_non_exhaustive()
	}
}

impl TransactionConnection {
	pub(super) fn new_beginning(
		guarded: GuardedPoolConnection,
		interrupted_statement: Arc<StatementInterruption>,
	) -> Self {
		Self {
			guarded,
			lifecycle: TransactionConnectionLifecycle::Beginning,
			statement_failed: StatementFailureTracker::new(),
			interrupted_statement,
		}
	}

	pub(super) fn runtime_handle(&self) -> &tokio::runtime::Handle {
		&self.guarded.runtime
	}

	pub(super) fn check_ready_for_statement(&self) -> Result<(), sqlx::Error> {
		if self.interrupted_statement.was_interrupted() {
			return Err(sqlx::Error::Configuration(Box::new(
				InterruptedStatementDiscardError,
			)));
		}
		Ok(())
	}

	pub(super) fn connection_mut(&mut self) -> &mut PgConnection {
		self.connection_and_failure_tracker().0
	}

	/// The connection, and the tracker that records the failures of its statements.
	pub(super) fn connection_and_failure_tracker(
		&mut self,
	) -> (&mut PgConnection, &StatementFailureTracker) {
		(self.guarded.connection_mut(), &self.statement_failed)
	}

	pub(super) fn note_statement_failure(&self) {
		self.statement_failed.note_failure();
	}

	pub(super) fn has_observed_statement_failure(&self) -> bool {
		self.statement_failed.has_observed_failure()
	}

	pub(super) fn confirm_begin(&mut self) {
		assert!(
			matches!(self.lifecycle, TransactionConnectionLifecycle::Beginning),
			"only BEGIN can activate a transaction"
		);
		self.lifecycle = TransactionConnectionLifecycle::Active;
	}

	pub(super) fn start_ending(&mut self) {
		assert!(
			matches!(self.lifecycle, TransactionConnectionLifecycle::Active),
			"only an active transaction can start ending"
		);
		self.lifecycle = TransactionConnectionLifecycle::Ending;
	}

	pub(super) fn finish(self, result: Result<(), sqlx::Error>) -> Result<(), sqlx::Error> {
		assert!(
			matches!(self.lifecycle, TransactionConnectionLifecycle::Ending),
			"only an ending transaction can return its connection"
		);
		result?;
		self.guarded.return_to_pool();
		Ok(())
	}

	/// Sends the statement that PostgreSQL rejects, and returns `fault` as the failure of the
	/// statement that an internal fault hook failed.
	pub(super) async fn fail_statement(&mut self, fault: OperationFaultError) -> sqlx::Error {
		self.note_statement_failure();
		let result = raw_simple_sql(DB_TX_FAULT_ABORT_SQL)
			.execute(self.connection_mut())
			.await;
		let fault = match result {
			Err(error)
				if !error.as_database_error().is_some_and(|database_error| {
					matches!(
						database_error.code().as_deref(),
						Some(SQLSTATE_DIVISION_BY_ZERO | SQLSTATE_IN_FAILED_SQL_TRANSACTION)
					)
				}) =>
			{
				fault.with_abort_statement_error(DatabaseError::for_statement(
					DB_TX_FAULT_ABORT_LABEL,
					DB_TX_FAULT_ABORT_SQL,
					error,
				))
			}
			_ => fault,
		};
		fault.into_driver_error()
	}
}
