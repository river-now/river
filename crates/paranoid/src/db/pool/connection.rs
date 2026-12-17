use super::reservoir::Lease;
use super::statement_state::{StatementFailureTracker, StatementInterruption};
use crate::contract::constants::{
	DB_TX_FAULT_ABORT_LABEL, DB_TX_FAULT_ABORT_SQL, SQLSTATE_DIVISION_BY_ZERO,
	SQLSTATE_IN_FAILED_SQL_TRANSACTION,
};
use crate::db::operation_observer::OperationFaultError;
use crate::db::{
	DatabaseError,
	wire::{Connection, Request},
};
use std::fmt;
use std::sync::Arc;

enum TransactionConnectionLifecycle {
	Beginning(Lease),
	Active(Lease),
	SavepointInFlight,
	Ending(Lease),
}

/// The pool guard owns the connection throughout the transaction. Only a confirmed
/// commit or rollback permits the ending task to return it to the pool.
pub(super) struct TransactionConnection {
	runtime: tokio::runtime::Handle,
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
			.field(
				"lifecycle",
				&match self.lifecycle {
					TransactionConnectionLifecycle::Beginning(_) => "beginning",
					TransactionConnectionLifecycle::Active(_) => "active",
					TransactionConnectionLifecycle::SavepointInFlight => "savepoint in flight",
					TransactionConnectionLifecycle::Ending(_) => "ending",
				},
			)
			.finish_non_exhaustive()
	}
}

impl TransactionConnection {
	pub(super) fn new_beginning(
		guarded: Lease,
		interrupted_statement: Arc<StatementInterruption>,
	) -> Self {
		Self {
			runtime: guarded.runtime().clone(),
			lifecycle: TransactionConnectionLifecycle::Beginning(guarded),
			statement_failed: StatementFailureTracker::new(),
			interrupted_statement,
		}
	}

	pub(super) fn runtime_handle(&self) -> &tokio::runtime::Handle {
		&self.runtime
	}

	pub(super) fn check_ready_for_statement(&self) -> Result<(), crate::db::DriverError> {
		if self.interrupted_statement.was_interrupted() {
			return Err(crate::db::DriverError::Interrupted);
		}
		Ok(())
	}

	pub(super) fn connection_mut(&mut self) -> &mut Connection {
		self.lease_mut().connection_mut()
	}

	pub(super) fn note_statement_failure(&self) {
		self.statement_failed.note_failure();
	}

	pub(super) fn has_observed_statement_failure(&self) -> bool {
		self.statement_failed.has_observed_failure()
	}

	pub(super) fn lease_mut(&mut self) -> &mut Lease {
		match &mut self.lifecycle {
			TransactionConnectionLifecycle::Beginning(lease)
			| TransactionConnectionLifecycle::Active(lease)
			| TransactionConnectionLifecycle::Ending(lease) => lease,
			TransactionConnectionLifecycle::SavepointInFlight => {
				unreachable!("savepoint owns the session")
			}
		}
	}

	pub(super) fn confirm_begin(&mut self) {
		let TransactionConnectionLifecycle::Beginning(lease) = std::mem::replace(
			&mut self.lifecycle,
			TransactionConnectionLifecycle::SavepointInFlight,
		) else {
			panic!("only BEGIN can activate a transaction")
		};
		self.lifecycle = TransactionConnectionLifecycle::Active(lease);
	}

	pub(super) fn take_active_lease(&mut self) -> Lease {
		let TransactionConnectionLifecycle::Active(lease) = std::mem::replace(
			&mut self.lifecycle,
			TransactionConnectionLifecycle::SavepointInFlight,
		) else {
			panic!("expected active transaction")
		};
		lease
	}

	pub(super) fn finish_savepoint(&mut self, lease: Lease) {
		assert!(matches!(
			self.lifecycle,
			TransactionConnectionLifecycle::SavepointInFlight
		));
		self.lifecycle = TransactionConnectionLifecycle::Active(lease);
	}

	pub(super) fn start_ending(&mut self) {
		self.lifecycle = TransactionConnectionLifecycle::Ending(self.take_active_lease());
	}

	pub(super) fn finish(
		self,
		result: Result<(), crate::db::DriverError>,
	) -> Result<(), crate::db::DriverError> {
		let TransactionConnectionLifecycle::Ending(mut lease) = self.lifecycle else {
			panic!("only an ending transaction can return its connection")
		};
		result?;
		lease.return_to_pool();
		Ok(())
	}

	/// Sends the statement that PostgreSQL rejects, and returns `fault` as the failure of the
	/// statement that an internal fault hook failed.
	pub(super) async fn fail_statement(
		&mut self,
		fault: OperationFaultError,
	) -> crate::db::DriverError {
		self.note_statement_failure();
		let result = self
			.connection_mut()
			.control(Request::single(DB_TX_FAULT_ABORT_SQL).expect("fault SQL"))
			.await;
		let fault = match result {
			Err(error)
				if !error.server_error().is_some_and(|database_error| {
					matches!(
						database_error.code(),
						SQLSTATE_DIVISION_BY_ZERO | SQLSTATE_IN_FAILED_SQL_TRANSACTION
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
