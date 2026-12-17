use super::PgSqlState;
use super::operation_observer::OperationFaultError;

use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;

/// The phase of a failed transaction-control statement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransactionPhase {
	/// Beginning a transaction.
	Begin,
	/// Creating a savepoint.
	Savepoint,
	/// Committing a transaction.
	Commit,
	/// Rolling a transaction back.
	Rollback,
	/// Rolling back to a savepoint.
	RollbackToSavepoint,
	/// Releasing a savepoint.
	ReleaseSavepoint,
}

impl TransactionPhase {
	const fn description(self) -> &'static str {
		match self {
			Self::Begin => "beginning a transaction",
			Self::Savepoint => "creating a savepoint",
			Self::Commit => "committing a transaction",
			Self::Rollback => "rolling back a transaction",
			Self::RollbackToSavepoint => "rolling back to a savepoint",
			Self::ReleaseSavepoint => "releasing a savepoint",
		}
	}
}

/// Whether and why repeating the failed database work might succeed.
///
/// The classification comes from the SQLSTATE that PostgreSQL reported or, when it reported
/// none, from the kind of driver failure. It describes the failure and does not decide a retry
/// policy: whether to repeat work depends on whether the work is safe to repeat.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetryClassification {
	/// No transient cause was identified.
	NotRetryable,
	/// A concurrent transaction conflicted with this one (SQLSTATE `40001`).
	SerializationFailure,
	/// PostgreSQL chose this transaction to end a deadlock (SQLSTATE `40P01`).
	Deadlock,
	/// A lock was not available and the statement did not wait (SQLSTATE `55P03`).
	LockNotAvailable,
	/// The connection failed or could not be established (SQLSTATE class `08`, or an I/O, TLS,
	/// or pool failure).
	ConnectionFailure,
	/// The statement was canceled (SQLSTATE `57014`).
	QueryCanceled,
	/// The server is shutting down or not yet accepting connections (SQLSTATE `57P01`,
	/// `57P02`, or `57P03`).
	ServerUnavailable,
	/// The server ran out of a resource (SQLSTATE class `53`).
	InsufficientResources,
	/// The server or its operating system failed (SQLSTATE class `58`).
	SystemError,
}

impl RetryClassification {
	fn from_sql_state_code(code: &str) -> Self {
		match code {
			crate::contract::constants::SQLSTATE_SERIALIZATION_FAILURE => {
				Self::SerializationFailure
			}
			crate::contract::constants::SQLSTATE_DEADLOCK_DETECTED => Self::Deadlock,
			crate::contract::constants::SQLSTATE_LOCK_NOT_AVAILABLE => Self::LockNotAvailable,
			crate::contract::constants::SQLSTATE_QUERY_CANCELED => Self::QueryCanceled,
			crate::contract::constants::SQLSTATE_ADMIN_SHUTDOWN
			| crate::contract::constants::SQLSTATE_CRASH_SHUTDOWN
			| crate::contract::constants::SQLSTATE_CANNOT_CONNECT_NOW => Self::ServerUnavailable,
			_ if code
				.starts_with(crate::contract::constants::SQLSTATE_CLASS_CONNECTION_EXCEPTION) =>
			{
				Self::ConnectionFailure
			}
			_ if code
				.starts_with(crate::contract::constants::SQLSTATE_CLASS_INSUFFICIENT_RESOURCES) =>
			{
				Self::InsufficientResources
			}
			_ if code.starts_with(crate::contract::constants::SQLSTATE_CLASS_SYSTEM_ERROR) => {
				Self::SystemError
			}
			_ => Self::NotRetryable,
		}
	}

	fn from_driver_error(error: &crate::db::DriverError) -> Self {
		match error {
			crate::db::DriverError::UncertainStatement(cause)
			| crate::db::DriverError::RejectedCommit(cause) => Self::from_driver_error(cause),
			crate::db::DriverError::Io(_)
			| crate::db::DriverError::Tls(_)
			| crate::db::DriverError::PoolTimedOut
			| crate::db::DriverError::PoolClosed
			| crate::db::DriverError::WorkerStopped => Self::ConnectionFailure,
			_ => Self::NotRetryable,
		}
	}
}

/// A failure of database work: connecting, acquiring a connection, running a transaction
/// control statement, or running a query. The queries include an application's own
/// [`portable_query`](super::portable_query).
///
/// The error names the Paranoid operation that was running and, when a statement failed, the
/// statement as its template with `$n` placeholders. When a transaction control statement failed,
/// the error names its
/// phase. When PostgreSQL reported a SQLSTATE, the error carries it, together with a
/// [`RetryClassification`]. When PostgreSQL reported the names of the constraint, table,
/// column, schema, or data type that the failure concerns, the error carries them too.
///
/// PostgreSQL's messages and details can contain row values, and Paranoid's portable queries
/// can explicitly inline literal arguments. The error therefore does not print or
/// expose the driver's error by default: [`source`](StdError::source) returns `None`, and
/// neither `Display` nor `Debug` includes statement text, driver details or identifiers.
/// A template can contain inline literals, and PostgreSQL functions can include row data
/// in reported identifiers. Inspect those fields and [`driver_error`](Self::driver_error)
/// only where it is safe to expose their contents.
pub struct DatabaseError(Arc<DatabaseErrorDetails>);

#[derive(Clone)]
struct DatabaseErrorDetails {
	operation_label: &'static str,
	statement: Option<Box<str>>,
	phase: Option<FailedPhase>,
	sql_state: Option<PgSqlState>,
	retry: RetryClassification,
	identifiers: ReportedIdentifiers,
	driver_error: Arc<crate::db::DriverError>,
	rollback_error: Option<Arc<DatabaseError>>,
}

/// The transaction-control phase of a failure. A commit-phase failure records whether Paranoid
/// asked the driver to send the `COMMIT`, or ended the transaction with a rollback in place of
/// the commit.
#[derive(Clone, Copy, Debug)]
enum FailedPhase {
	Begin,
	Savepoint,
	Commit { attempted: bool },
	Rollback,
	RollbackToSavepoint,
	ReleaseSavepoint,
}

impl FailedPhase {
	/// A commit-phase failure without a recorded attempt follows an attempted `COMMIT`.
	fn new(phase: TransactionPhase) -> Self {
		match phase {
			TransactionPhase::Begin => Self::Begin,
			TransactionPhase::Savepoint => Self::Savepoint,
			TransactionPhase::Commit => Self::Commit { attempted: true },
			TransactionPhase::Rollback => Self::Rollback,
			TransactionPhase::RollbackToSavepoint => Self::RollbackToSavepoint,
			TransactionPhase::ReleaseSavepoint => Self::ReleaseSavepoint,
		}
	}

	fn phase(self) -> TransactionPhase {
		match self {
			Self::Begin => TransactionPhase::Begin,
			Self::Savepoint => TransactionPhase::Savepoint,
			Self::Commit { .. } => TransactionPhase::Commit,
			Self::Rollback => TransactionPhase::Rollback,
			Self::RollbackToSavepoint => TransactionPhase::RollbackToSavepoint,
			Self::ReleaseSavepoint => TransactionPhase::ReleaseSavepoint,
		}
	}
}

/// The names that PostgreSQL reports for a failure.
#[derive(Clone, Default)]
struct ReportedIdentifiers {
	constraint: Option<Box<str>>,
	table: Option<Box<str>>,
	column: Option<Box<str>>,
	schema: Option<Box<str>>,
	data_type: Option<Box<str>>,
}

impl ReportedIdentifiers {
	fn from_driver_error(driver_error: &crate::db::DriverError) -> Self {
		let Some(pg_error) = driver_error.server_error() else {
			return Self::default();
		};
		Self {
			constraint: pg_error.constraint().map(Box::from),
			table: pg_error.table().map(Box::from),
			column: pg_error.column().map(Box::from),
			schema: pg_error.schema().map(Box::from),
			data_type: pg_error.data_type().map(Box::from),
		}
	}
}

impl DatabaseError {
	/// Shares immutable causes; metadata rewrites use copy-on-write.
	pub fn shared(&self) -> Self {
		Self(Arc::clone(&self.0))
	}

	fn new(
		operation_label: &'static str,
		statement: Option<&str>,
		phase: Option<TransactionPhase>,
		driver_error: Arc<crate::db::DriverError>,
	) -> Self {
		let sql_state = driver_error
			.server_error()
			.map(|database_error| database_error.code())
			.map(PgSqlState::from_code);
		let retry = match &sql_state {
			Some(sql_state) => RetryClassification::from_sql_state_code(sql_state.as_str()),
			None => OperationFaultError::retry_in_driver_error(&driver_error)
				.unwrap_or_else(|| RetryClassification::from_driver_error(&driver_error)),
		};
		Self(Arc::new(DatabaseErrorDetails {
			operation_label,
			statement: statement.map(Box::from),
			phase: phase.map(FailedPhase::new),
			sql_state,
			retry,
			identifiers: ReportedIdentifiers::from_driver_error(&driver_error),
			driver_error,
			rollback_error: None,
		}))
	}

	/// A statement of the operation that `operation_label` names failed. `statement` is its
	/// template without values.
	pub(crate) fn for_statement(
		operation_label: &'static str,
		statement: &str,
		driver_error: crate::db::DriverError,
	) -> Self {
		Self::new(
			operation_label,
			Some(statement),
			None,
			Arc::new(driver_error),
		)
	}

	/// A transaction control statement failed. A commit-phase failure follows an attempted
	/// `COMMIT` until [`with_commit_attempted`](Self::with_commit_attempted) records otherwise.
	pub(super) fn for_transaction(
		operation_label: &'static str,
		phase: TransactionPhase,
		statement: Option<&str>,
		driver_error: crate::db::DriverError,
	) -> Self {
		Self::new(
			operation_label,
			statement,
			Some(phase),
			Arc::new(driver_error),
		)
	}

	pub(super) fn for_transaction_shared_driver(
		operation_label: &'static str,
		phase: TransactionPhase,
		driver_error: Arc<crate::db::DriverError>,
	) -> Self {
		Self::new(operation_label, None, Some(phase), driver_error)
	}

	/// Connecting or acquiring a connection failed.
	pub(super) fn for_connection(
		operation_label: &'static str,
		driver_error: crate::db::DriverError,
	) -> Self {
		Self::new(operation_label, None, None, Arc::new(driver_error))
	}

	/// Names `operation_label` as the label of the failed Paranoid operation.
	pub(crate) fn with_operation_label(mut self, operation_label: &'static str) -> Self {
		Arc::make_mut(&mut self.0).operation_label = operation_label;
		self
	}

	/// Records whether Paranoid asked the driver to send the `COMMIT` of this commit-phase
	/// failure, from the actual owned transaction path and not from operation labels. The
	/// failure must have the commit phase.
	pub(super) fn with_commit_attempted(mut self, attempted: bool) -> Self {
		let Some(FailedPhase::Commit {
			attempted: recorded,
		}) = &mut Arc::make_mut(&mut self.0).phase
		else {
			unreachable!("only a commit-phase failure records a commit attempt");
		};
		*recorded = attempted;
		self
	}

	/// Transitions a statement failure that prevented commit (such as a `before_commit` hook
	/// failure) into a commit-phase failure while preserving its statement, SQLSTATE, retry
	/// classification, and driver error.
	pub(super) fn into_commit_phase(mut self, attempted: bool) -> Self {
		Arc::make_mut(&mut self.0).phase = Some(FailedPhase::Commit { attempted });
		self
	}

	pub(crate) fn with_rollback_error(mut self, rollback_error: DatabaseError) -> Self {
		Arc::make_mut(&mut self.0).rollback_error = Some(Arc::new(rollback_error));
		self
	}

	/// The separate rollback failure after this primary transaction-ending failure.
	/// Its operation, phase, classification, and driver details remain independently available.
	pub fn rollback_error(&self) -> Option<&DatabaseError> {
		self.0.rollback_error.as_deref()
	}

	/// The label of the Paranoid operation that was running, such as `kv.native_store.get_bytes`.
	///
	/// These are the labels that [`DatabaseOperationObserver`](super::DatabaseOperationObserver)
	/// records. A portable query that the application runs itself has the label
	/// `db.portable_query`, and the observer records it with the label of the executor method
	/// that runs it, such as `db.executor.fetch_all`.
	pub fn operation_label(&self) -> &'static str {
		self.0.operation_label
	}

	/// The statement template with `$n` placeholders. Inline literals are preserved.
	/// `None` when no statement failed, such as when a connection could not be established.
	pub fn statement(&self) -> Option<&str> {
		self.0.statement.as_deref()
	}

	/// The transaction phase, when a transaction control statement failed.
	pub fn phase(&self) -> Option<TransactionPhase> {
		self.0.phase.map(FailedPhase::phase)
	}

	/// Whether a failed commit attempt could have persisted the transaction's work: Paranoid
	/// asked the driver to send the `COMMIT`, and that call failed, so the transaction may or
	/// may not have committed. The rollback paths after a fault-hook rejection, an abandoned
	/// state mutation, and a failed commit probe return false, even though the caller requested
	/// commit and `phase` reports the commit phase.
	pub fn commit_outcome_is_unknown(&self) -> bool {
		matches!(self.0.phase, Some(FailedPhase::Commit { attempted: true }))
			&& !matches!(
				self.driver_error(),
				crate::db::DriverError::RejectedCommit(_)
			)
	}

	/// A standalone application statement may have executed before communication
	/// failed. Repeating it can duplicate its effects. Even a successful command
	/// tag does not establish implicit commit until the server confirms readiness.
	pub fn statement_outcome_is_unknown(&self) -> bool {
		matches!(
			self.driver_error(),
			crate::db::DriverError::UncertainStatement(_)
		)
	}

	/// The SQLSTATE that PostgreSQL reported, when it reported one.
	pub fn sql_state(&self) -> Option<&PgSqlState> {
		self.0.sql_state.as_ref()
	}

	/// Why repeating the work might succeed. This considers only the primary database
	/// failure, even when a connection failed during COMMIT. In that case the work may
	/// already have committed and [`Self::is_transient`] returns false.
	pub fn retry(&self) -> RetryClassification {
		self.0.retry
	}

	/// Worker maintenance can repeat after an uncertain commit, but every
	/// failure in the chain must permit another attempt.
	pub(crate) fn permits_worker_retry(&self) -> bool {
		self.retry() != RetryClassification::NotRetryable
			&& self.rollback_error().is_none_or(Self::permits_worker_retry)
	}

	/// Whether this failure and any rollback failure are transient, and the commit
	/// outcome is known. Inspect [`Self::retry`] for the primary failure alone.
	pub fn is_transient(&self) -> bool {
		!self.commit_outcome_is_unknown()
			&& !self.statement_outcome_is_unknown()
			&& self.0.retry != RetryClassification::NotRetryable
			&& self.rollback_error().is_none_or(Self::is_transient)
	}

	/// The label of the database operation that an internal fault hook failed, when a fault
	/// hook caused this failure. `None` for every failure that the database or driver reported.
	pub(crate) fn faulted_operation_label(&self) -> Option<&'static str> {
		OperationFaultError::label_in_driver_error(&self.0.driver_error)
	}

	/// An unexpected failure of the statement that aborts a fault-injected transaction.
	pub(crate) fn abort_statement_error(&self) -> Option<&DatabaseError> {
		OperationFaultError::abort_statement_error_in_driver_error(&self.0.driver_error)
	}

	/// The name of the constraint that PostgreSQL reported, when it reported one.
	pub fn constraint(&self) -> Option<&str> {
		self.0.identifiers.constraint.as_deref()
	}

	/// The name of the table that PostgreSQL reported, when it reported one.
	pub fn table(&self) -> Option<&str> {
		self.0.identifiers.table.as_deref()
	}

	/// The name of the column that PostgreSQL reported, when it reported one.
	pub fn column(&self) -> Option<&str> {
		self.0.identifiers.column.as_deref()
	}

	/// The name of the schema that PostgreSQL reported, when it reported one.
	pub fn schema(&self) -> Option<&str> {
		self.0.identifiers.schema.as_deref()
	}

	/// The name of the data type that PostgreSQL reported, when it reported one.
	pub fn data_type(&self) -> Option<&str> {
		self.0.identifiers.data_type.as_deref()
	}

	/// The error that the `PostgreSQL` driver returned.
	///
	/// The driver's message and detail can contain the values of the rows that the statement
	/// read or wrote, and the statement text of a portable query contains its values as
	/// literals. Do not write this error to logs that are not allowed to hold such values.
	pub fn driver_error(&self) -> &crate::db::DriverError {
		&self.0.driver_error
	}
}

impl fmt::Debug for DatabaseError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("DatabaseError")
			.field("operation_label", &self.0.operation_label)
			.field("phase", &self.phase())
			.field("sql_state", &self.0.sql_state)
			.field("retry", &self.0.retry)
			.field("faulted_operation_label", &self.faulted_operation_label())
			.field("rollback_error", &self.rollback_error())
			.field("abort_statement_error", &self.abort_statement_error())
			.finish_non_exhaustive()
	}
}

impl fmt::Display for DatabaseError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			formatter,
			"Postgres operation {} failed",
			self.0.operation_label
		)?;
		if let Some(phase) = self.phase() {
			write!(formatter, " while {}", phase.description())?;
		}
		if let Some(sql_state) = &self.0.sql_state {
			write!(formatter, " (SQLSTATE {sql_state})")?;
		}
		if let Some(label) = self.faulted_operation_label() {
			write!(
				formatter,
				" (the fault hook of a database operation observer failed the operation {label}, which Paranoid did not send)"
			)?;
		}
		if let Some(error) = self.rollback_error() {
			write!(formatter, "; rollback also failed: {error}")?;
		}
		if let Some(error) = self.abort_statement_error() {
			write!(formatter, "; fault abort statement also failed: {error}")?;
		}
		Ok(())
	}
}

impl StdError for DatabaseError {}

/// A failure returned by [`Pool::run_read_transaction`](super::Pool::run_read_transaction) or
/// [`Pool::run_write_transaction`](super::Pool::run_write_transaction).
#[derive(Debug)]
pub enum TransactionError<E> {
	/// Starting the transaction failed before the closure ran.
	Begin(DatabaseError),
	/// The closure returned an error, and the transaction rolled back.
	Work(E),
	/// The closure succeeded, and committing the transaction failed.
	///
	/// Inspect [`commit_outcome_is_unknown`](Self::commit_outcome_is_unknown) to check whether
	/// PostgreSQL may have committed the transaction.
	Commit(DatabaseError),
	/// The closure succeeded in a read-only transaction, and rolling back the transaction failed.
	Rollback(DatabaseError),
	/// The closure returned an error, and rolling back the transaction also failed.
	RollbackFailed {
		/// The error returned by the closure.
		error: E,
		/// The database error returned while rolling back the transaction.
		rollback_error: DatabaseError,
	},
}

impl<E> TransactionError<E> {
	/// Whether a failed commit attempt may have persisted the transaction's work.
	///
	/// See [`DatabaseError::commit_outcome_is_unknown`].
	pub fn commit_outcome_is_unknown(&self) -> bool {
		matches!(self, Self::Commit(error) if error.commit_outcome_is_unknown())
	}

	/// The database error of a begin, commit, or rollback failure, if any.
	pub fn database_error(&self) -> Option<&DatabaseError> {
		match self {
			Self::Begin(error) | Self::Commit(error) | Self::Rollback(error) => Some(error),
			Self::RollbackFailed { rollback_error, .. } => Some(rollback_error),
			Self::Work(_) => None,
		}
	}

	/// The closure's error, when the closure failed.
	pub fn work_error(&self) -> Option<&E> {
		match self {
			Self::Work(error) | Self::RollbackFailed { error, .. } => Some(error),
			Self::Begin(_) | Self::Commit(_) | Self::Rollback(_) => None,
		}
	}

	/// The rollback failure, when ending or rolling back the transaction failed.
	pub fn rollback_error(&self) -> Option<&DatabaseError> {
		match self {
			Self::Rollback(error)
			| Self::RollbackFailed {
				rollback_error: error,
				..
			} => Some(error),
			Self::Commit(error) => error.rollback_error(),
			Self::Begin(_) | Self::Work(_) => None,
		}
	}
}

impl<E: fmt::Display> fmt::Display for TransactionError<E> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Begin(error) => {
				write!(formatter, "starting database transaction failed: {error}")
			}
			Self::Work(error) => write!(formatter, "database transaction work failed: {error}"),
			Self::Commit(error) => {
				write!(formatter, "committing database transaction failed: {error}")
			}
			Self::Rollback(error) => write!(
				formatter,
				"rolling back read-only database transaction failed: {error}"
			),
			Self::RollbackFailed {
				error,
				rollback_error,
			} => write!(
				formatter,
				"database transaction work failed ({error}), and rollback also failed ({rollback_error})"
			),
		}
	}
}

impl<E: StdError + 'static> StdError for TransactionError<E> {
	fn source(&self) -> Option<&(dyn StdError + 'static)> {
		match self {
			Self::Begin(error) | Self::Commit(error) | Self::Rollback(error) => Some(error),
			Self::Work(error) | Self::RollbackFailed { error, .. } => Some(error),
		}
	}
}

/// The failures of an operation that owns its transaction, as the operation's error type
/// builds them. Implemented through `impl_transaction_failure!`.
pub trait TransactionFailure: Sized {
	/// Beginning, committing, or rolling back the operation's own transaction failed.
	fn from_database_error(error: DatabaseError) -> Self;

	/// The operation failed, and then rolling back its own transaction also failed.
	fn from_rollback_failure(operation_error: Self, rollback_error: DatabaseError) -> Self;

	/// Whether a statement of the operation failed in the database, which leaves the
	/// operation's transaction unable to commit.
	fn involves_database_failure(&self) -> bool;

	/// Whether the operation's own `COMMIT` failed, which means that the transaction may or may
	/// not have committed.
	fn commit_outcome_is_unknown(&self) -> bool;
}

/// Timeout-aware extension of [`TransactionFailure`] for bounded-timeout write transactions.
pub(crate) trait BoundedTransactionFailure: TransactionFailure {
	/// A pool acquisition, statement, or rollback exceeded `timeout`.
	fn from_operation_timeout(operation_label: &'static str, timeout: std::time::Duration) -> Self;

	/// Committing the transaction exceeded `timeout`, leaving the commit outcome unknown.
	fn from_commit_timeout(operation_label: &'static str, timeout: std::time::Duration) -> Self;

	/// Whether this error represents a PostgreSQL query cancellation (`SQLSTATE 57014`),
	/// including `statement_timeout`.
	fn is_query_canceled(&self) -> bool;
}

impl TransactionFailure for DatabaseError {
	fn from_database_error(error: DatabaseError) -> Self {
		error
	}

	fn from_rollback_failure(operation_error: Self, rollback_error: DatabaseError) -> Self {
		operation_error.with_rollback_error(rollback_error)
	}

	fn involves_database_failure(&self) -> bool {
		true
	}

	fn commit_outcome_is_unknown(&self) -> bool {
		self.commit_outcome_is_unknown()
	}
}
