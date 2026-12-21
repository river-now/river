use super::statement_state::StatementInterruption;
use super::{TransactionOutcome, connection::TransactionConnection, reservoir::Reservoir};
use crate::contract::constants::{
	DB_BEGIN_TRANSACTION_LABEL as BEGIN_TRANSACTION_LABEL, DB_TX_COMMIT_LABEL as COMMIT_LABEL,
	DB_TX_COMMIT_PROBE_LABEL as COMMIT_PROBE_LABEL, DB_TX_COMMIT_PROBE_SQL,
	DB_TX_ROLLBACK_LABEL as ROLLBACK_LABEL,
};
use crate::db::transaction_ending::{
	CommitAttemptMarker, PendingTransactionEnding, RequestedTransactionEnding,
};
use crate::db::{
	DatabaseError, DatabaseOperationKind, DatabaseOperationObserver, TransactionPhase,
	wire::Request,
};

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
/// Once started, transaction control runs to completion. A caller that
/// leaves while waiting transfers the exchange and its retained resources
/// to the pool runtime. No result is delivered after abandonment.
pub(super) struct OwnedTransaction {
	connection: TransactionConnection,
	observers: TransactionObservers,
	/// Retained by the background ending task, including when the commit caller cancels.
	retained_resources: Vec<Box<dyn std::any::Any + Send + Sync>>,
}

/// Dropping an unfinished transaction closes its connection. Before COMMIT
/// starts, even a failed rollback cannot make its writes durable. After that
/// boundary only the driver's terminal response can resolve uncertainty.
#[derive(Default)]
struct TransactionObservers {
	outcome: TransactionOutcome,
	callbacks: Vec<Box<dyn FnOnce(TransactionOutcome) + Send>>,
}

impl Drop for TransactionObservers {
	fn drop(&mut self) {
		for callback in self.callbacks.drain(..) {
			callback(self.outcome);
		}
	}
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
		recorded: Result<(), crate::db::DriverError>,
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
	primary: Arc<crate::db::DriverError>,
	rollback: Option<Box<Self>>,
}

impl From<crate::db::DriverError> for TransactionEndingFailure {
	fn from(primary: crate::db::DriverError) -> Self {
		Self {
			primary: Arc::new(primary),
			rollback: None,
		}
	}
}

impl TransactionEndingFailure {
	fn with_rollback(primary: Arc<crate::db::DriverError>, rollback: Result<(), Self>) -> Self {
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
) -> Result<(), crate::db::DriverError> {
	match operation_observer {
		Some(operation_observer) => operation_observer.record_operation(kind, label, statement),
		None => Ok(()),
	}
}

pub(super) struct BeginOwnedTransactionInput<'a> {
	pub(super) pool: &'a Reservoir,
	pub(super) begin_statement: &'static str,
	pub(super) client_connection_check_interval_millis: u32,
	pub(super) interrupted_statement: Arc<StatementInterruption>,
}

impl OwnedTransaction {
	pub(super) fn after_point(connection: TransactionConnection) -> Self {
		let mut transaction = Self {
			connection,
			retained_resources: Vec::new(),
			observers: TransactionObservers::default(),
		};
		transaction.connection.confirm_begin();
		transaction
	}

	pub(super) fn connection_mut(&mut self) -> &mut TransactionConnection {
		&mut self.connection
	}

	/// Transfer the entire lease and its retained resources together. If a
	/// savepoint caller abandons the operation, its interrupted transaction
	/// cannot resume. The detached control reads through Sync and discards
	/// the still-active session before releasing those resources.
	pub(super) async fn savepoint(
		&mut self,
		request: Request,
	) -> Result<Result<crate::db::wire::Response, crate::db::DriverError>, crate::db::DriverError>
	{
		let mut lease = self.connection.take_active_lease();
		let resources = std::mem::take(&mut self.retained_resources);
		let (lease, resources, result) =
			super::control::finish(self.connection.runtime_handle(), async move {
				let result = async {
					let connection = lease.connection_mut();
					let mut response = connection.start(request)?;
					if response.next(connection).await?.is_some() {
						return Err(crate::db::DriverError::Protocol(
							"unexpected data in a savepoint exchange",
						));
					}
					Ok(response)
				}
				.await;
				(lease, resources, result)
			})
			.await?;
		self.connection.finish_savepoint(lease);
		self.retained_resources = resources;
		Ok(result)
	}

	pub(super) fn retained<T: std::any::Any>(&self) -> impl Iterator<Item = &T> {
		self.retained_resources
			.iter()
			.filter_map(|item| item.downcast_ref::<T>())
	}

	pub(super) fn retain_resource(&mut self, resource: Box<dyn std::any::Any + Send + Sync>) {
		self.retained_resources.push(resource);
	}

	pub(super) fn on_transaction_outcome(
		&mut self,
		observer_fn: impl FnOnce(TransactionOutcome) + Send + 'static,
	) {
		self.observers.callbacks.push(Box::new(observer_fn));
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
			begin_statement,
			client_connection_check_interval_millis,
			interrupted_statement,
		} = input;
		let start = async || {
			let guarded = pool
				.acquire()
				.await
				.map_err(|driver_error| Self::begin_error(begin_statement, driver_error))?;
			// The transaction exists before BEGIN is sent, so a transaction that the task cannot
			// finish closes the connection.
			let transaction = OwnedTransaction {
				observers: TransactionObservers::default(),
				connection: TransactionConnection::new_beginning(
					guarded,
					interrupted_statement.clone(),
				),
				retained_resources: Vec::new(),
			};
			let begun = super::control::finish(pool.runtime(), async move {
				transaction
					.run_begin(begin_statement, client_connection_check_interval_millis)
					.await
					.map(|begun| UndeliveredTransaction(Some(begun)))
			})
			.await
			.map_err(|error| Self::begin_error(begin_statement, error))??;
			Ok::<_, DatabaseError>(begun.deliver())
		};
		// A disconnected BEGIN can never contain application work. On a
		// checkout race replace the socket once before invoking any caller.
		match start().await {
			Err(error) if error.driver_error().disconnected() => start().await,
			result => result,
		}
	}

	pub(super) fn begin_error(
		begin_statement: &'static str,
		driver_error: crate::db::DriverError,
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
		let request = Request::begin(begin_statement, client_connection_check_interval_millis)
			.map_err(|error| Self::begin_error(begin_statement, error))?;
		self.connection
			.connection_mut()
			.control(request)
			.await
			.map_err(|error| Self::begin_error(begin_statement, error))?;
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
		recorded: Result<(), crate::db::DriverError>,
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
		super::control::finish(&runtime, self.run_ending_statement(statement, request))
			.await
			.map_err(|error| pending.abandoned_error(error))?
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
						None => {
							self.connection
								.connection_mut()
								.control(
									Request::single(DB_TX_COMMIT_PROBE_SQL).expect("probe SQL"),
								)
								.await
						}
					}
				} else {
					Ok(())
				};
				if let Err(primary) = probe {
					if self.connection.connection_mut().session()
						== crate::db::wire::Session::Unconfirmed
					{
						return Err(ending_error(&request, primary.into()));
					}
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
					self.observers.outcome = TransactionOutcome::Unknown;
					attempted.mark_attempted();
					let committed = self
						.connection
						.connection_mut()
						.control(Request::commit().expect("commit SQL"))
						.await;
					self.observers.outcome = match &committed {
						Ok(()) => TransactionOutcome::Committed,
						Err(crate::db::DriverError::RejectedCommit(_)) => {
							TransactionOutcome::NotCommitted
						}
						Err(_) => TransactionOutcome::Unknown,
					};
					drop(self.observers);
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
		recorded: Result<(), crate::db::DriverError>,
	) -> Result<(), TransactionEndingFailure> {
		let rolled_back = match recorded {
			Ok(()) => {
				self.connection
					.connection_mut()
					.control(Request::rollback().expect("rollback SQL"))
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
