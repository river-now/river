//! PostgreSQL resolves a repeated savepoint name to the innermost one.
//! Every nested operation releases that boundary before returning. Application
//! SQL cannot shadow it or use an older savepoint to discard its caller's work.

use super::{DatabaseError, TransactionPhase, Tx, Write};
use crate::contract::constants as c;
use crate::db::{AuditedSql, TransactionFailure};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum SavepointOwner {
	Application,
	Paranoid,
}

/// An execution error always rolls back. A successful callback can also
/// return a business decision that must discard its provisional effects.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum SavepointDisposition {
	Keep,
	Revert,
}

fn cleanup_failure<T, E: TransactionFailure>(result: Result<T, E>, failure: DatabaseError) -> E {
	match result {
		Err(error) => E::from_rollback_failure(error, failure),
		Ok(_) => E::from_database_error(failure),
	}
}

impl Tx<'_, Write> {
	pub(crate) async fn managed_savepoint<T, E: TransactionFailure>(
		&mut self,
		label: &'static str,
		work_fn: impl AsyncFnOnce(&mut Tx<'_, Write>) -> Result<T, E>,
		disposition_fn: impl FnOnce(&T) -> SavepointDisposition,
	) -> Result<T, E> {
		// Cover even a dropped callback between SQL statements. The exchange
		// guard alone would allow a later commit of that callback's prefix.
		let mut interruption = self.track_statement_interruption();
		self.exec_transaction_control(
			label,
			TransactionPhase::Savepoint,
			AuditedSql::from_static(c::DB_OPERATION_SAVEPOINT),
		)
		.await
		.map_err(E::from_database_error)?;
		let owner = std::mem::replace(
			&mut self.tx_inner_mut().savepoint_owner,
			SavepointOwner::Paranoid,
		);
		let admission = self.tx_inner().admission.clone();
		let hooks = self
			.storage
			.before_commit
			.iter()
			.map(|hook| hook.clone_box())
			.collect();
		let result = work_fn(self).await;
		if result
			.as_ref()
			.map_or(SavepointDisposition::Revert, disposition_fn)
			== SavepointDisposition::Revert
		{
			if let Err(failure) = self
				.exec_transaction_control(
					label,
					TransactionPhase::RollbackToSavepoint,
					AuditedSql::from_static(c::DB_OPERATION_ROLLBACK),
				)
				.await
			{
				return Err(cleanup_failure(result, failure));
			}
			// The rollback released any locks acquired inside the scope. The
			// transaction's retained resources still live through its ending.
			self.tx_inner_mut().admission = admission;
			self.storage.before_commit = hooks;
		}
		if let Err(failure) = self
			.exec_transaction_control(
				label,
				TransactionPhase::ReleaseSavepoint,
				AuditedSql::from_static(c::DB_OPERATION_RELEASE),
			)
			.await
		{
			return Err(cleanup_failure(result, failure));
		}
		self.tx_inner_mut().savepoint_owner = owner;
		interruption.complete();
		result
	}
}
