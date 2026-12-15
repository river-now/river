use super::{DatabaseError, RetryClassification};
use std::error::Error as StdError;
use std::fmt;
use std::sync::{Arc, Mutex};

/// Kind of database operation observed by a [`DatabaseOperationObserver`].
///
/// This instrumentation lets Paranoid's tests and an application's tests assert exact
/// minimum-query behavior in Postgres-backed test suites.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DatabaseOperationKind {
	/// A transaction was begun.
	BeginTransaction,
	/// A transaction was committed.
	CommitTransaction,
	/// A transaction was rolled back.
	RollbackTransaction,
	/// A statement was executed for its side effect.
	Execute,
	/// A query fetched all matching rows.
	FetchAll,
	/// A query fetched exactly one row.
	FetchOne,
	/// A query fetched at most one row.
	FetchOptional,
	/// Statements streamed their affected-row counts.
	ExecuteMany,
	/// A query streamed its rows.
	Fetch,
	/// Statements streamed their rows and affected-row counts.
	FetchMany,
	/// A statement was explicitly prepared with optional parameter type information.
	Prepare,
	/// A statement's parameter and result types were described.
	Describe,
}

/// One observed database operation, as recorded by a [`DatabaseOperationObserver`].
#[derive(Clone, Eq, PartialEq)]
pub struct DatabaseOperationRecord {
	/// The kind of operation observed.
	pub kind: DatabaseOperationKind,
	/// The call-site label attached to the operation.
	pub label: &'static str,
	/// The SQL template when available. This preserves any inline literals.
	pub statement: Option<String>,
	/// The label of the Paranoid operation that began the operation's transaction, such as
	/// `fleet.lease.renew` for the renewal of a lease. It is `None` in a
	/// transaction that the application began.
	pub transaction_label: Option<&'static str>,
}

impl fmt::Debug for DatabaseOperationRecord {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("DatabaseOperationRecord")
			.field("kind", &self.kind)
			.field("label", &self.label)
			.field("transaction_label", &self.transaction_label)
			.finish_non_exhaustive()
	}
}

/// Fault injected in place of one database operation by internal fault-injection hooks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DatabaseOperationFault {
	/// The [`retry`](super::DatabaseError::retry) classification of the injected
	/// [`DatabaseError`](super::DatabaseError).
	pub retry: RetryClassification,
}

type BeforeDatabaseOperationHook = Arc<dyn Fn(DatabaseOperationRecord) + Send + Sync + 'static>;
type DatabaseOperationFaultHook =
	Arc<dyn Fn(&DatabaseOperationRecord) -> Option<DatabaseOperationFault> + Send + Sync + 'static>;

/// Records database operations performed through a cloned pool or transaction
/// for minimum-query assertions in Postgres-backed test suites.
///
/// Attach one to a pool via [`Pool::clone_with_database_operation_observer`](super::Pool::clone_with_database_operation_observer),
/// then inspect the accumulated [`records`](Self::records) after driving the operation under test.
/// Application SQL uses labels such as `db.executor.fetch_all`, according to the
/// executor method. Observation starts when the future or stream is first polled;
/// dropping an unpolled operation records nothing. One executor call produces one
/// record, including a call that submits multiple SQL statements. Internal SQLx
/// protocol messages, such as implicit preparation, are not separate records.
/// Explicit preparation and description calls each produce their own record.
/// The kind identifies the executor method: SQLx typed queries can implement
/// `fetch_all` by collecting `fetch`, which produces a `Fetch` record.
/// Both SQLx query records and [`PortableQuery`](super::PortableQuery) records keep bound values
/// redacted as `$n` template placeholders. Inline SQL literals are retained, and records
/// accumulate until cleared. Use the observer on a bounded test workload.
#[derive(Clone, Default)]
pub struct DatabaseOperationObserver {
	records: Arc<Mutex<Vec<DatabaseOperationRecord>>>,
	before_operation_hook: Option<BeforeDatabaseOperationHook>,
	operation_fault_hook: Option<DatabaseOperationFaultHook>,
	holder: ObserverHolder,
}

/// What holds one copy of an observer.
#[derive(Clone, Default)]
enum ObserverHolder {
	/// A pool.
	#[default]
	Pool,
	/// One transaction, carrying the label of the Paranoid operation that began it.
	Transaction { label: Option<&'static str> },
}

impl fmt::Debug for DatabaseOperationObserver {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("DatabaseOperationObserver")
			.field(
				"record_count",
				&self
					.records
					.lock()
					.expect("database operation observer lock poisoned")
					.len(),
			)
			.field(
				"has_before_operation_hook",
				&self.before_operation_hook.is_some(),
			)
			.field(
				"has_operation_fault_hook",
				&self.operation_fault_hook.is_some(),
			)
			.finish()
	}
}

impl DatabaseOperationObserver {
	/// Returns this observer with `hook` as its before-operation hook, which Paranoid invokes
	/// synchronously as each operation is recorded. The returned observer keeps the records of
	/// this observer, and `hook` replaces an earlier before-operation hook.
	///
	/// This lets a test inject a side effect (such as a concurrent racing write) at an
	/// exact point in a multi-step database operation.
	pub fn with_before_operation_hook(
		self,
		hook: impl Fn(DatabaseOperationRecord) + Send + Sync + 'static,
	) -> Self {
		Self {
			before_operation_hook: Some(Arc::new(hook)),
			..self
		}
	}

	/// Attaches an internal fault-injection hook evaluated synchronously after recording each
	/// operation and invoking any before-operation hook.
	pub(crate) fn with_operation_fault_hook(
		self,
		hook: impl Fn(&DatabaseOperationRecord) -> Option<DatabaseOperationFault>
		+ Send
		+ Sync
		+ 'static,
	) -> Self {
		Self {
			operation_fault_hook: Some(Arc::new(hook)),
			..self
		}
	}

	/// Returns the copy of this observer that one transaction holds. `transaction_label` is the
	/// label of the Paranoid operation that begins the transaction.
	pub(super) fn for_transaction(&self, transaction_label: Option<&'static str>) -> Self {
		Self {
			holder: ObserverHolder::Transaction {
				label: transaction_label,
			},
			..self.clone()
		}
	}

	/// Records an operation, invokes the before-operation hook, and returns any fault injected
	/// by the fault hook.
	pub(super) fn observe(
		&self,
		kind: DatabaseOperationKind,
		label: &'static str,
		statement: Option<&str>,
	) -> Option<OperationFaultError> {
		let transaction_label = match &self.holder {
			ObserverHolder::Pool => None,
			ObserverHolder::Transaction { label } => *label,
		};
		let record = DatabaseOperationRecord {
			kind,
			label,
			statement: statement.map(ToOwned::to_owned),
			transaction_label,
		};
		self.records
			.lock()
			.expect("database operation observer lock poisoned")
			.push(record.clone());
		let Some(operation_fault_hook) = &self.operation_fault_hook else {
			if let Some(before_operation_hook) = &self.before_operation_hook {
				before_operation_hook(record);
			}
			return None;
		};
		if let Some(before_operation_hook) = &self.before_operation_hook {
			before_operation_hook(record.clone());
		}
		operation_fault_hook(&record).map(|fault| OperationFaultError {
			label,
			retry: fault.retry,
			abort_statement_error: None,
		})
	}

	/// Records a pool or transaction-control operation and returns any injected fault directly as
	/// a driver error.
	pub(super) fn record_operation(
		&self,
		kind: DatabaseOperationKind,
		label: &'static str,
		statement: Option<&str>,
	) -> Result<(), sqlx::Error> {
		match self.observe(kind, label, statement) {
			Some(fault) => Err(fault.into_driver_error()),
			None => Ok(()),
		}
	}

	/// Returns every operation recorded so far, in recorded order.
	pub fn records(&self) -> Vec<DatabaseOperationRecord> {
		self.records
			.lock()
			.expect("database operation observer lock poisoned")
			.clone()
	}

	/// Discards every operation recorded so far.
	pub fn clear(&self) {
		self.records
			.lock()
			.expect("database operation observer lock poisoned")
			.clear();
	}
}

/// The failure of an operation that an observer's fault hook failed.
///
/// It travels as the source of an `sqlx::Error`, in the place where the driver's error of the
/// operation would be, which means that the failure takes the path of a failure in the database.
/// [`DatabaseError`](super::DatabaseError) recognizes it there.
#[derive(Debug)]
pub(super) struct OperationFaultError {
	label: &'static str,
	retry: RetryClassification,
	abort_statement_error: Option<DatabaseError>,
}

impl OperationFaultError {
	pub(super) fn with_abort_statement_error(mut self, error: DatabaseError) -> Self {
		self.abort_statement_error = Some(error);
		self
	}

	fn in_driver_error(driver_error: &sqlx::Error) -> Option<&Self> {
		match driver_error {
			sqlx::Error::Configuration(source) => source.downcast_ref::<Self>(),
			_ => None,
		}
	}

	pub(super) fn abort_statement_error_in_driver_error(
		driver_error: &sqlx::Error,
	) -> Option<&DatabaseError> {
		Self::in_driver_error(driver_error)?
			.abort_statement_error
			.as_ref()
	}

	pub(super) fn into_driver_error(self) -> sqlx::Error {
		sqlx::Error::Configuration(Box::new(self))
	}

	/// The label of the operation that a fault hook failed, when `driver_error` is such a
	/// failure.
	pub(super) fn label_in_driver_error(driver_error: &sqlx::Error) -> Option<&'static str> {
		Self::in_driver_error(driver_error).map(|fault| fault.label)
	}

	/// The retry classification that the fault hook chose, when `driver_error` is a failure
	/// that a fault hook injected.
	pub(super) fn retry_in_driver_error(driver_error: &sqlx::Error) -> Option<RetryClassification> {
		Self::in_driver_error(driver_error).map(|fault| fault.retry)
	}
}

impl fmt::Display for OperationFaultError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			formatter,
			"the fault hook of a database operation observer failed the operation {}, which Paranoid did not send",
			self.label
		)
	}
}

impl StdError for OperationFaultError {}
