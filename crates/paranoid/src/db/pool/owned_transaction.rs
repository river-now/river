use super::connection::{GuardedPoolConnection, TransactionConnection};
use super::statement_state::StatementInterruption;
use crate::contract::constants::{
	DB_BEGIN_TRANSACTION_LABEL as BEGIN_TRANSACTION_LABEL,
	DB_SET_LOCAL_CLIENT_CONNECTION_CHECK_INTERVAL_PREFIX_SQL, DB_TX_COMMIT_LABEL as COMMIT_LABEL,
	DB_TX_COMMIT_PROBE_LABEL as COMMIT_PROBE_LABEL, DB_TX_COMMIT_PROBE_SQL,
	DB_TX_ROLLBACK_LABEL as ROLLBACK_LABEL,
};
use crate::db::transaction_ending::{
	CommitAttemptMarker, PendingTransactionEnding, RequestedTransactionEnding,
};
use crate::db::{
	DatabaseError, DatabaseOperationKind, DatabaseOperationObserver, TransactionPhase,
	raw_simple_sql,
};
use sqlx::{Database, PgPool, Postgres, SqlSafeStr};
use sqlx_core::transaction::TransactionManager;
use std::fmt;
use std::sync::Arc;

/// A transaction that owns its pooled connection.
///
/// A transaction that ends through `commit` or `rollback`
/// returns its connection to the pool. A transaction that drops before it ends, such as when
/// the caller drops the future of an operation while a statement of the application's or of an
/// operation's work runs, closes its connection instead: the connection may still be running
/// that statement, so it never returns to the pool as usable, and the pool opens a replacement
/// for later operations. PostgreSQL rolls back a transaction after its connection closes.
///
/// A transaction-control statement that Paranoid has started (`BEGIN`, `COMMIT`, `ROLLBACK`)
/// is the exception to that interruptibility. It runs in a task of its own, so a caller that
/// drops its future after Paranoid sent the statement does not stop it: the task reads the
/// statement's answer and then returns the connection to the pool, or closes it when the
/// answer shows that the connection is not safe to reuse. A pooler between Paranoid and
/// PostgreSQL then sees the statement end instead of a client that disconnects while the
/// statement is in flight, so the transaction's fate does not depend on whether a pooler is
/// present. A dropped future yields no result.
pub(super) struct OwnedTransaction {
	connection: TransactionConnection,
	/// Retained by the background ending task, including when the commit caller cancels.
	retained_resources: Vec<Box<dyn std::any::Any + Send + Sync>>,
}

/// Owns a begun transaction until the caller receives it. A caller can stop waiting even
/// after the task reads the answer to `BEGIN`.
struct UndeliveredTransaction(Option<OwnedTransaction>);

impl UndeliveredTransaction {
	fn deliver(mut self) -> OwnedTransaction {
		self.0
			.take()
			.expect("a begun transaction is delivered once")
	}
}

impl Drop for UndeliveredTransaction {
	fn drop(&mut self) {
		if let Some(transaction) = self.0.take() {
			let runtime = transaction.connection.runtime_handle().clone();
			let _enter = runtime.enter();
			runtime.spawn(async move {
				transaction.abandon_begun_transaction().await;
			});
		}
	}
}

/// The statement that ends a transaction, with what that statement needs. The requested ending
/// and the failure that replaced a requested commit are a [`PendingTransactionEnding`].
enum EndingStatement {
	Commit {
		after_failed_statement: bool,
		observer: Option<DatabaseOperationObserver>,
		attempted: CommitAttemptMarker,
	},
	Rollback {
		recorded: Result<(), sqlx::Error>,
	},
}

/// The failure that an ending reports when its own statement failed. A rollback in place of a
/// requested commit reports the failure that prevented the commit, with the rollback's failure
/// as its rollback error.
fn ending_error(
	request: &PendingTransactionEnding,
	failure: TransactionEndingFailure,
) -> DatabaseError {
	let error = match request.primary() {
		Some(primary) => primary.shared().with_rollback_error(
			failure.into_database_error(ROLLBACK_LABEL, TransactionPhase::Rollback),
		),
		None => failure.into_database_error(request.operation_label(), request.requested().phase()),
	};
	requested_ending_error(request, error)
}

/// `error` as the failure of `request`: the failure of a requested commit records whether
/// Paranoid asked the driver to send the `COMMIT`.
fn requested_ending_error(
	request: &PendingTransactionEnding,
	error: DatabaseError,
) -> DatabaseError {
	match request.requested() {
		RequestedTransactionEnding::Commit => {
			error.with_commit_attempted(request.commit_attempted())
		}
		RequestedTransactionEnding::Rollback => error,
	}
}

/// Driver causes retained until the consuming transaction publishes its typed failure.
struct TransactionEndingFailure {
	primary: Arc<sqlx::Error>,
	rollback: Option<Box<Self>>,
}

impl From<sqlx::Error> for TransactionEndingFailure {
	fn from(primary: sqlx::Error) -> Self {
		Self {
			primary: Arc::new(primary),
			rollback: None,
		}
	}
}

impl TransactionEndingFailure {
	fn with_rollback(primary: Arc<sqlx::Error>, rollback: Result<(), Self>) -> Self {
		Self {
			primary,
			rollback: rollback.err().map(Box::new),
		}
	}

	fn into_database_error(
		self,
		operation_label: &'static str,
		phase: TransactionPhase,
	) -> DatabaseError {
		let error =
			DatabaseError::for_transaction_shared_driver(operation_label, phase, self.primary);
		match self.rollback {
			Some(rollback) => error.with_rollback_error(
				rollback.into_database_error(ROLLBACK_LABEL, TransactionPhase::Rollback),
			),
			None => error,
		}
	}
}

/// Records the begin, commit, or rollback of a transaction when an observer is attached, and
/// returns any injected fault error.
pub(super) fn record_transaction_control(
	operation_observer: Option<&DatabaseOperationObserver>,
	kind: DatabaseOperationKind,
	label: &'static str,
	statement: Option<&str>,
) -> Result<(), sqlx::Error> {
	match operation_observer {
		Some(operation_observer) => operation_observer.record_operation(kind, label, statement),
		None => Ok(()),
	}
}

pub(super) struct BeginOwnedTransactionInput<'a> {
	pub(super) pool: &'a PgPool,
	pub(super) runtime: tokio::runtime::Handle,
	pub(super) begin_statement: &'static str,
	pub(super) client_connection_check_interval_millis: u32,
	pub(super) interrupted_statement: Arc<StatementInterruption>,
}

impl OwnedTransaction {
	pub(super) fn connection_mut(&mut self) -> &mut TransactionConnection {
		&mut self.connection
	}

	pub(super) fn retained<T: std::any::Any>(&self) -> impl Iterator<Item = &T> {
		self.retained_resources
			.iter()
			.filter_map(|item| item.downcast_ref::<T>())
	}

	pub(super) fn retain_resource(&mut self, resource: Box<dyn std::any::Any + Send + Sync>) {
		self.retained_resources.push(resource);
	}

	pub(super) fn note_statement_failure(&self) {
		self.connection.note_statement_failure();
	}

	pub(super) fn has_observed_statement_failure(&self) -> bool {
		self.connection.has_observed_statement_failure()
	}

	/// Begins the transaction with `begin_statement` and sets `client_connection_check_interval`
	/// locally in the same simple query, so the setting applies before any statement that can
	/// wait.
	///
	/// Acquiring the connection is a wait that the caller can interrupt. The `BEGIN` is not: when
	/// the caller drops the future after `BEGIN` was sent, Paranoid reads its answer and confirms
	/// rollback before returning the connection. A failed `BEGIN` closes the connection.
	pub(super) async fn begin(
		input: BeginOwnedTransactionInput<'_>,
	) -> Result<Self, DatabaseError> {
		let BeginOwnedTransactionInput {
			pool,
			runtime,
			begin_statement,
			client_connection_check_interval_millis,
			interrupted_statement,
		} = input;
		let guarded = GuardedPoolConnection::acquire(pool, runtime.clone())
			.await
			.map_err(|driver_error| Self::begin_error(begin_statement, driver_error))?;
		// The transaction exists before BEGIN is sent, so a transaction that the task cannot
		// finish closes the connection.
		let transaction = OwnedTransaction {
			connection: TransactionConnection::new_beginning(guarded, interrupted_statement),
			retained_resources: Vec::new(),
		};
		let task = {
			let _enter = runtime.enter();
			runtime.spawn(async move {
				transaction
					.run_begin(begin_statement, client_connection_check_interval_millis)
					.await
					.map(|begun| UndeliveredTransaction(Some(begun)))
			})
		};
		let begun = task
			.await
			.map_err(|_| Self::begin_error(begin_statement, sqlx::Error::WorkerCrashed))??;
		Ok(begun.deliver())
	}

	pub(super) fn begin_error(
		begin_statement: &'static str,
		driver_error: sqlx::Error,
	) -> DatabaseError {
		DatabaseError::for_transaction(
			BEGIN_TRANSACTION_LABEL,
			TransactionPhase::Begin,
			Some(begin_statement),
			driver_error,
		)
	}

	async fn run_begin(
		mut self,
		begin_statement: &'static str,
		client_connection_check_interval_millis: u32,
	) -> Result<Self, DatabaseError> {
		let begun = <Postgres as Database>::TransactionManager::begin(
			self.connection.connection_mut(),
			Some(
				sqlx::AssertSqlSafe(format!(
					"{begin_statement}; {DB_SET_LOCAL_CLIENT_CONNECTION_CHECK_INTERVAL_PREFIX_SQL}{client_connection_check_interval_millis}"
				))
				.into_sql_str(),
			),
		)
		.await;
		if let Err(driver_error) = begun {
			// The driver counts no transaction after a failed `BEGIN`, so it would queue no
			// rollback, but the session can still be inside the transaction block that the
			// `BEGIN` opened. The connection stays `Beginning`, and dropping the transaction
			// closes it.
			return Err(Self::begin_error(begin_statement, driver_error));
		}
		self.connection.confirm_begin();
		Ok(self)
	}

	pub(super) async fn commit(
		self,
		after_failed_statement: bool,
		observer: Option<DatabaseOperationObserver>,
	) -> Result<(), DatabaseError> {
		let attempted = CommitAttemptMarker::new();
		self.end(
			EndingStatement::Commit {
				after_failed_statement,
				observer,
				attempted: attempted.clone(),
			},
			PendingTransactionEnding::Commit {
				attempted,
				operation_label: COMMIT_LABEL,
			},
		)
		.await
	}

	pub(super) async fn rollback(
		self,
		request: PendingTransactionEnding,
		recorded: Result<(), sqlx::Error>,
	) -> Result<(), DatabaseError> {
		self.end(EndingStatement::Rollback { recorded }, request)
			.await
	}

	async fn end(
		mut self,
		statement: EndingStatement,
		request: PendingTransactionEnding,
	) -> Result<(), DatabaseError> {
		self.connection.start_ending();
		let pending = request.shared();
		let runtime = self.connection.runtime_handle().clone();
		let task = {
			let _enter = runtime.enter();
			runtime.spawn(async move { self.run_ending_statement(statement, request).await })
		};
		match task.await {
			Ok(result) => result,
			Err(_) => Err(pending.abandoned_error(sqlx::Error::WorkerCrashed)),
		}
	}

	async fn run_ending_statement(
		mut self,
		statement: EndingStatement,
		request: PendingTransactionEnding,
	) -> Result<(), DatabaseError> {
		match statement {
			EndingStatement::Commit {
				after_failed_statement,
				observer,
				attempted,
			} => {
				let probe = if after_failed_statement {
					let fault = observer.as_ref().and_then(|observer| {
						observer.observe(
							DatabaseOperationKind::Execute,
							COMMIT_PROBE_LABEL,
							Some(DB_TX_COMMIT_PROBE_SQL),
						)
					});
					match fault {
						Some(fault) => Err(self.connection.fail_statement(fault).await),
						None => raw_simple_sql(DB_TX_COMMIT_PROBE_SQL)
							.execute(self.connection.connection_mut())
							.await
							.map(|_| ()),
					}
				} else {
					Ok(())
				};
				if let Err(primary) = probe {
					let primary = Arc::new(primary);
					let recorded = record_transaction_control(
						observer.as_ref(),
						DatabaseOperationKind::RollbackTransaction,
						ROLLBACK_LABEL,
						None,
					);
					let rollback = self.perform_rollback(recorded).await;
					let error = ending_error(
						&request,
						TransactionEndingFailure::with_rollback(primary, rollback),
					);
					Err(error)
				} else {
					attempted.mark_attempted();
					let committed = <Postgres as Database>::TransactionManager::commit(
						self.connection.connection_mut(),
					)
					.await;
					self.connection
						.finish(committed)
						.map_err(|failure| ending_error(&request, failure.into()))
				}
			}
			EndingStatement::Rollback { recorded } => {
				match (self.perform_rollback(recorded).await, request.primary()) {
					(Ok(()), None) => Ok(()),
					(Ok(()), Some(primary)) => {
						Err(requested_ending_error(&request, primary.shared()))
					}
					(Err(failure), _) => Err(ending_error(&request, failure)),
				}
			}
		}
	}

	async fn perform_rollback(
		mut self,
		recorded: Result<(), sqlx::Error>,
	) -> Result<(), TransactionEndingFailure> {
		let rolled_back = match recorded {
			Ok(()) => {
				<Postgres as Database>::TransactionManager::rollback(
					self.connection.connection_mut(),
				)
				.await
			}
			Err(error) => Err(error),
		};
		self.connection
			.finish(rolled_back)
			.map_err(TransactionEndingFailure::from)
	}

	pub(super) fn discard(self, error: DatabaseError) -> Result<(), DatabaseError> {
		Err(error)
	}

	/// Explicitly rolls back a transaction that finished `BEGIN` after its caller stopped waiting,
	/// returning the connection to the pool after PostgreSQL confirms rollback.
	async fn abandon_begun_transaction(mut self) {
		self.connection.start_ending();
		let _ = self.perform_rollback(Ok(())).await;
	}
}

impl fmt::Debug for OwnedTransaction {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("OwnedTransaction")
			.field("connection", &self.connection)
			.finish_non_exhaustive()
	}
}
