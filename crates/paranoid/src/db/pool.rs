use super::portable_query::IntoOwnedSql;
use super::transaction_ending::PendingTransactionEnding;
use super::{
	BorrowedTx, DatabaseError, DatabaseOperationKind, DatabaseOperationObserver, TransactionError,
	TransactionPhase,
};
use super::{
	DriverError, FromRow, PgQueryResult, PgRow,
	wire::{Request, Statement},
};
use crate::contract::constants::{
	DB_BEGIN_READ_ONLY_SQL as BEGIN_READ_ONLY_SQL,
	DB_BEGIN_TRANSACTION_LABEL as BEGIN_TRANSACTION_LABEL,
	DB_BEGIN_WRITE_POOL_SQL as BEGIN_WRITE_POOL_SQL, DB_CONNECT_LABEL as CONNECT_LABEL,
	DB_TX_COMMIT_LABEL as COMMIT_LABEL,
	DB_TX_DISCARD_INTERRUPTED_STATEMENT_LABEL as DISCARD_INTERRUPTED_STATEMENT_LABEL,
	DB_TX_ROLLBACK_LABEL as ROLLBACK_LABEL,
};
pub(super) use application_executor::{Collected, QueryStream};
use futures_core::future::BoxFuture;
use reservoir::Reservoir;
use std::any::Any;
use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;

mod application_executor;
mod dedicated;
pub use dedicated::{PgBouncerAdmin, PgSession};
mod config;
mod connection;
mod control;
mod owned_transaction;
mod point;
mod reservoir;
mod savepoint;
mod statement_state;

pub use config::{DatabaseTls, PoolConfig};
use config::{client_connection_check_interval_millis, validate_and_build_connect_options};

use owned_transaction::{BeginOwnedTransactionInput, OwnedTransaction, record_transaction_control};
pub(crate) use savepoint::SavepointDisposition;
use savepoint::SavepointOwner;
use statement_state::StatementInterruption;
pub(crate) use statement_state::{StatementInterruptionGuard, StatementInterruptionMarker};

/// Marker type for read-only pools, transactions, and database operations.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Read;

/// Marker type for read-write pools, transactions, and database operations.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Write;

/// Sealed marker trait for [`Pool`], [`Tx`], and [`Database`](super::Database) access modes
/// ([`Read`] or [`Write`]).
///
/// Applications cannot implement this trait.
pub trait AccessMode: sealed::AccessMode {}

impl AccessMode for Read {}
impl AccessMode for Write {}

/// Error returned by deadline-bounded transaction statement helpers when the deadline elapses
/// before the database statement finishes. The transaction is marked interrupted and must be
/// discarded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct StatementDeadlineElapsed;

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum BeforeCommitPhase {
	FinalizeWrites,
	ObserveWrites,
}

#[derive(Clone, Copy, Default)]
pub(crate) enum TransactionOutcome {
	/// No COMMIT was attempted, or PostgreSQL rejected it.
	#[default]
	NotCommitted,
	Committed,
	Unknown,
}

/// Crate-internal cleanup or finalization hook executed on a [`Tx<'_, Write>`] immediately before
/// `COMMIT`.
pub(crate) trait BeforeCommitHook: Any + Send {
	fn phase(&self) -> BeforeCommitPhase {
		BeforeCommitPhase::FinalizeWrites
	}

	/// Returns a type-erased mutable reference so callers can inspect or update a registered hook
	/// in place without exposing domain types to `db`.
	fn as_any_mut(&mut self) -> &mut dyn Any;

	/// Clones this hook's state so a nested savepoint can roll back hook entries recorded during
	/// a failed subtransaction.
	fn clone_box(&self) -> Box<dyn BeforeCommitHook>;

	/// Executes this hook against the active write transaction immediately before `COMMIT`.
	fn run<'a, 'tx>(
		self: Box<Self>,
		tx: &'a mut Tx<'tx, Write>,
	) -> BoxFuture<'a, Result<(), DatabaseError>>;
}

type Admission = Option<Arc<dyn Any + Send + Sync>>;

mod sealed {
	use super::{
		BeforeCommitHook, DatabaseOperationObserver, OwnedTransaction, Pool, Read, Reservoir,
		StatementInterruption, Tx, Write,
	};
	use std::marker::PhantomData;
	use std::sync::Arc;

	#[derive(Clone)]
	pub struct PoolInner {
		pub(super) inner: Reservoir,
		pub(super) capacity_identity: Arc<()>,
		pub(super) client_connection_check_interval_millis: u32,
		pub(super) operation_observer: Option<DatabaseOperationObserver>,
	}

	pub struct TxInner<'tx> {
		pub(super) inner: OwnedTransaction,
		pub(super) pool: PhantomData<&'tx PoolInner>,
		pub(super) operation_observer: Option<DatabaseOperationObserver>,
		// Application SQL may roll back to a savepoint that predates the installation lock.
		pub(super) admission: super::Admission,
		pub(super) savepoint_owner: super::SavepointOwner,
		pub(super) interrupted_statement: Arc<StatementInterruption>,
	}

	pub struct WriteTxStorage<'tx> {
		pub(super) read: Tx<'tx, Read>,
		pub(super) before_commit: Vec<Box<dyn BeforeCommitHook>>,
	}

	pub trait AccessMode: Sized + 'static {
		type PoolStorage: Clone + Send + Sync;
		type TxStorage<'tx>: Send;

		const POOL_DEBUG_NAME: &'static str;
		const TX_DEBUG_NAME: &'static str;

		fn pool_inner(storage: &Self::PoolStorage) -> &PoolInner;
		fn map_pool_storage(
			storage: &Self::PoolStorage,
			map_fn: impl FnOnce(&PoolInner) -> PoolInner,
		) -> Self::PoolStorage;
		fn tx_inner<'a, 'tx>(storage: &'a Self::TxStorage<'tx>) -> &'a TxInner<'tx>;
		fn tx_inner_mut<'a, 'tx>(storage: &'a mut Self::TxStorage<'tx>) -> &'a mut TxInner<'tx>;
		fn into_tx_inner<'tx>(storage: Self::TxStorage<'tx>) -> TxInner<'tx>;
		fn as_read_tx_mut<'a, 'tx>(tx: &'a mut Tx<'tx, Self>) -> &'a mut Tx<'tx, Read>
		where
			Self: super::AccessMode;
	}

	impl AccessMode for Read {
		type PoolStorage = PoolInner;
		type TxStorage<'tx> = TxInner<'tx>;

		const POOL_DEBUG_NAME: &'static str = "Pool<Read>";
		const TX_DEBUG_NAME: &'static str = "Tx<Read>";

		fn pool_inner(storage: &Self::PoolStorage) -> &PoolInner {
			storage
		}

		fn map_pool_storage(
			storage: &Self::PoolStorage,
			map_fn: impl FnOnce(&PoolInner) -> PoolInner,
		) -> Self::PoolStorage {
			map_fn(storage)
		}

		fn tx_inner<'a, 'tx>(storage: &'a Self::TxStorage<'tx>) -> &'a TxInner<'tx> {
			storage
		}

		fn tx_inner_mut<'a, 'tx>(storage: &'a mut Self::TxStorage<'tx>) -> &'a mut TxInner<'tx> {
			storage
		}

		fn into_tx_inner<'tx>(storage: Self::TxStorage<'tx>) -> TxInner<'tx> {
			storage
		}

		fn as_read_tx_mut<'a, 'tx>(tx: &'a mut Tx<'tx, Self>) -> &'a mut Tx<'tx, Read> {
			tx
		}
	}

	impl AccessMode for Write {
		type PoolStorage = Pool<Read>;
		type TxStorage<'tx> = WriteTxStorage<'tx>;

		const POOL_DEBUG_NAME: &'static str = "Pool<Write>";
		const TX_DEBUG_NAME: &'static str = "Tx<Write>";

		fn pool_inner(storage: &Self::PoolStorage) -> &PoolInner {
			&storage.storage
		}

		fn map_pool_storage(
			storage: &Self::PoolStorage,
			map_fn: impl FnOnce(&PoolInner) -> PoolInner,
		) -> Self::PoolStorage {
			Pool {
				storage: map_fn(&storage.storage),
			}
		}

		fn tx_inner<'a, 'tx>(storage: &'a Self::TxStorage<'tx>) -> &'a TxInner<'tx> {
			&storage.read.storage
		}

		fn tx_inner_mut<'a, 'tx>(storage: &'a mut Self::TxStorage<'tx>) -> &'a mut TxInner<'tx> {
			&mut storage.read.storage
		}

		fn into_tx_inner<'tx>(storage: Self::TxStorage<'tx>) -> TxInner<'tx> {
			storage.read.storage
		}

		fn as_read_tx_mut<'a, 'tx>(tx: &'a mut Tx<'tx, Self>) -> &'a mut Tx<'tx, Read> {
			&mut tx.storage.read
		}
	}
}

pub(crate) use sealed::PoolInner;
use sealed::{TxInner, WriteTxStorage};

/// Paranoid-owned, PostgreSQL pool parameterized by its access mode ([`Read`] or
/// [`Write`]).
///
/// Construct a read-only handle with [`Pool::connect_read`] or a read-write handle with
/// [`Pool::connect_write`]. The mode marker is a Rust API marker over the credentials used to
/// connect; it does not inspect, reduce, or enforce Postgres privileges.
///
/// Keep the Tokio runtime that opens the pool running through [`Pool::close`]. It drives
/// acquisition deadlines and pooled sockets and completes abandoned transaction control,
/// even when callers use the pool from other Tokio runtimes.
///
/// A `&Pool<M>` implements [`PortableExecutor`](super::PortableExecutor), so applications run
/// pooler-safe [`PortableQuery`](super::PortableQuery) statements directly on the
/// pool. Each exchange uses an unnamed statement with binary parameters.
///
/// If an application drops a query future after it sends a statement on a bare pool, PostgreSQL
/// can finish the statement and commit its writes. The statement can occupy a pool connection
/// until it finishes. Use an owned transaction when abandoning the work before commit must roll
/// back its writes.
///
/// Application SQL on a pool must not start or end a transaction, and it must not run a prepared
/// statement with `EXECUTE`, as in a [`Tx`]: a transaction that the SQL left open would stay on
/// the pooled connection for the next user of that connection. Such a request is rejected before
/// any of its statements execute. The check reads an ordinary string constant that contains a
/// backslash both with and without backslash escapes because the `standard_conforming_strings`
/// setting decides where such a constant ends, and it rejects the request when either reading
/// starts or ends a transaction. Write such text as an `E'…'` constant, or bind it as a value.
///
/// Paranoid's operations run in transactions, so they need a direct connection to PostgreSQL or
/// a pooler in transaction pooling mode. A pooler in statement pooling mode does not support
/// them; see the [`db`](crate::db) module documentation.
pub struct Pool<M: AccessMode = Read> {
	storage: M::PoolStorage,
}

impl<M: AccessMode> Clone for Pool<M> {
	fn clone(&self) -> Self {
		Self {
			storage: self.storage.clone(),
		}
	}
}

/// Paranoid-owned, PostgreSQL transaction parameterized by its access mode ([`Read`] or
/// [`Write`]).
///
/// A mutable borrow implements [`PortableExecutor`](super::PortableExecutor).
/// Application SQL commits or rolls back with Paranoid-owned operations.
///
/// A [`Tx<'_, Read>`] runs inside a `READ COMMITTED`, `READ ONLY` transaction and exposes
/// [`rollback`](Tx::rollback) only. A [`Tx<'_, Write>`] runs inside a `READ COMMITTED`
/// transaction (inheriting the role's `default_transaction_read_only`) and exposes both
/// [`commit`](Tx::commit) and [`rollback`](Tx::rollback).
///
/// A transaction that drops before [`commit`](Tx::commit) or [`rollback`](Tx::rollback) closes
/// its connection instead of returning it to the pool because a statement of the transaction can
/// still be running on that connection. The pool opens a replacement connection for later
/// operations. Closing the connection does not cancel a statement that the database is running;
/// the statement ends when PostgreSQL next checks the connection, which it does between
/// statements and, when `client_connection_check_interval` is positive, while a statement runs or
/// waits for a lock. Every transaction that Paranoid begins sets that setting to
/// [`PoolConfig::client_connection_check_interval`] with `SET LOCAL`, so a statement of an
/// abandoned transaction ends within that interval, not at once. Application SQL that runs on a
/// bare `&Pool` outside a transaction is not covered.
///
/// [`commit`](Tx::commit) and [`rollback`](Tx::rollback) are exceptions. Once Paranoid sends
/// `COMMIT` or `ROLLBACK`, the statement runs to completion even if the caller drops the future.
/// Only then can the connection return to the pool. Dropping the future does not disconnect
/// the client from a pooler while the statement is in flight. The caller that drops the future
/// learns nothing about the outcome.
///
/// Use this handle's consuming `commit` and `rollback` methods for whole-transaction completion.
/// Application SQL may use savepoints but must not start, end, chain, or prepare the owned
/// transaction for two-phase completion, and it must not run a prepared statement, with `EXECUTE`
/// or with a prepared statement handle because such a statement's text is not visible to
/// Paranoid. Such requests are rejected before any of their statements execute. Starting another
/// transaction requires another Rust handle.
/// The check reads an ordinary string constant that contains a backslash both with and without
/// backslash escapes because the `standard_conforming_strings` setting decides where such a
/// constant ends, and it rejects the request when either reading starts or ends a transaction.
/// Write such text as an `E'…'` constant, or bind it as a value.
pub struct Tx<'tx, M: AccessMode = Read> {
	storage: M::TxStorage<'tx>,
}

trait StatementOperation {
	type Output;
	const KIND: DatabaseOperationKind;
	fn extract(results: Collected) -> Result<Self::Output, DriverError>;
}

struct OpExecute;
impl StatementOperation for OpExecute {
	type Output = PgQueryResult;
	const KIND: DatabaseOperationKind = DatabaseOperationKind::Execute;
	fn extract(results: Collected) -> Result<Self::Output, DriverError> {
		Ok(results.result)
	}
}
struct OpFetchOne;
impl StatementOperation for OpFetchOne {
	type Output = PgRow;
	const KIND: DatabaseOperationKind = DatabaseOperationKind::FetchOne;
	fn extract(mut results: Collected) -> Result<Self::Output, DriverError> {
		results.rows.pop().ok_or(DriverError::RowNotFound)
	}
}
struct OpFetchAll;
impl StatementOperation for OpFetchAll {
	type Output = Vec<PgRow>;
	const KIND: DatabaseOperationKind = DatabaseOperationKind::FetchAll;
	fn extract(results: Collected) -> Result<Self::Output, DriverError> {
		Ok(results.rows)
	}
}
struct OpFetchOptional;
impl StatementOperation for OpFetchOptional {
	type Output = Option<PgRow>;
	const KIND: DatabaseOperationKind = DatabaseOperationKind::FetchOptional;
	fn extract(mut results: Collected) -> Result<Self::Output, DriverError> {
		Ok(results.rows.pop())
	}
}

impl PoolInner {
	async fn connect(config: PoolConfig) -> Result<Self, DatabaseError> {
		let connect_options = validate_and_build_connect_options(&config).map_err(|error| {
			DatabaseError::for_connection(
				CONNECT_LABEL,
				DriverError::Configuration(Box::new(error)),
			)
		})?;

		let client_connection_check_interval_millis =
			client_connection_check_interval_millis(&config);
		let inner = Reservoir::open(&config, connect_options)
			.await
			.map_err(|error| DatabaseError::for_connection(CONNECT_LABEL, error))?;
		Ok(Self {
			inner,
			capacity_identity: Arc::new(()),
			client_connection_check_interval_millis,
			operation_observer: None,
		})
	}

	fn clone_with_observer(&self, operation_observer: DatabaseOperationObserver) -> Self {
		Self {
			operation_observer: Some(operation_observer),
			..self.clone()
		}
	}

	async fn begin_transaction_with(
		&self,
		begin_statement: &'static str,
		transaction_label: Option<&'static str>,
	) -> Result<TxInner<'_>, DatabaseError> {
		let operation_observer = self
			.operation_observer
			.as_ref()
			.map(|observer| observer.for_transaction(transaction_label));
		let recorded = record_transaction_control(
			operation_observer.as_ref(),
			DatabaseOperationKind::BeginTransaction,
			BEGIN_TRANSACTION_LABEL,
			Some(begin_statement),
		);
		let interrupted_statement = Arc::new(StatementInterruption::new());
		let begun = match recorded {
			Ok(()) => {
				OwnedTransaction::begin(BeginOwnedTransactionInput {
					pool: &self.inner,
					begin_statement,
					client_connection_check_interval_millis: self
						.client_connection_check_interval_millis,
					interrupted_statement: Arc::clone(&interrupted_statement),
				})
				.await
			}
			// A fault hook failed the begin, so Paranoid acquires no connection and no
			// transaction exists.
			Err(fault) => Err(OwnedTransaction::begin_error(begin_statement, fault)),
		};
		let inner = begun?;
		Ok(TxInner {
			admission: None,
			savepoint_owner: SavepointOwner::Application,
			inner,
			pool: PhantomData,
			operation_observer,
			interrupted_statement,
		})
	}
}

impl<M: AccessMode> Pool<M> {
	pub(super) fn pool_inner(&self) -> &PoolInner {
		M::pool_inner(&self.storage)
	}

	/// Closes the underlying connection pool, which stops the pool from
	/// handing out connections, waits for every checked-out connection to be returned, and then
	/// closes every connection. Clones of this pool share the same underlying pool and are
	/// closed with it.
	///
	/// A `BEGIN`, `COMMIT`, or `ROLLBACK` that Paranoid has sent runs to its end even when its
	/// caller dropped the future, so `close` also waits for those statements' answers. A
	/// connection with an unanswered statement keeps `close` waiting until the operating system
	/// ends that connection.
	pub async fn close(&self) {
		self.pool_inner().inner.close().await;
	}

	/// Returns a clone of this pool that records its application executor calls and
	/// Paranoid database operations in `operation_observer`.
	pub fn clone_with_database_operation_observer(
		&self,
		operation_observer: DatabaseOperationObserver,
	) -> Self {
		Self {
			storage: M::map_pool_storage(&self.storage, |inner| {
				inner.clone_with_observer(operation_observer)
			}),
		}
	}

	/// Pool clones share acquisition capacity; independently connected pools do not.
	pub fn shares_connection_capacity<Other: AccessMode>(&self, other: &Pool<Other>) -> bool {
		Arc::ptr_eq(
			&self.pool_inner().capacity_identity,
			&other.pool_inner().capacity_identity,
		)
	}

	/// Starts an explicit `READ COMMITTED`, `READ ONLY` Postgres transaction. PostgreSQL rejects
	/// a write in it with SQLSTATE `25006`.
	pub async fn begin_read_transaction(&self) -> Result<Tx<'_, Read>, DatabaseError> {
		let storage = self
			.pool_inner()
			.begin_transaction_with(BEGIN_READ_ONLY_SQL, None)
			.await?;
		Ok(Tx { storage })
	}

	/// Begins a `READ ONLY` transaction for the Paranoid operation `transaction_label`, which
	/// names the transaction in an observer's records.
	pub(crate) async fn begin_labeled_read_transaction(
		&self,
		transaction_label: &'static str,
	) -> Result<Tx<'_, Read>, DatabaseError> {
		let storage = self
			.pool_inner()
			.begin_transaction_with(BEGIN_READ_ONLY_SQL, Some(transaction_label))
			.await?;
		Ok(Tx { storage })
	}

	/// Runs `work_fn` inside a `READ COMMITTED`, `READ ONLY` transaction begun from this pool,
	/// and ends that transaction with an explicit rollback so that the pooled connection returns
	/// to the pool instead of closing on drop.
	///
	/// PostgreSQL rejects any write inside the transaction with SQLSTATE `25006`. Dropping the
	/// returned future while `work_fn` runs drops the transaction and closes its connection, as
	/// [`Tx`] documents.
	pub async fn run_read_transaction<R, E>(
		&self,
		work_fn: impl AsyncFnOnce(BorrowedTx<'_, '_, Read>) -> Result<R, E>,
	) -> Result<R, TransactionError<E>> {
		let mut tx = self
			.begin_read_transaction()
			.await
			.map_err(TransactionError::Begin)?;
		match work_fn(BorrowedTx(&mut tx)).await {
			Ok(value) => {
				tx.rollback().await.map_err(TransactionError::Rollback)?;
				Ok(value)
			}
			Err(error) => Err(rollback_failed_user_transaction(tx, error).await),
		}
	}
}

impl Pool<Read> {
	/// Opens a Paranoid-owned Postgres pool marked for read-only APIs.
	pub async fn connect_read(config: PoolConfig) -> Result<Pool<Read>, DatabaseError> {
		Ok(Pool {
			storage: PoolInner::connect(config).await?,
		})
	}

	/// Opens a Paranoid-owned Postgres pool marked for read-write APIs.
	pub async fn connect_write(config: PoolConfig) -> Result<Pool<Write>, DatabaseError> {
		Ok(Pool {
			storage: Self::connect_read(config).await?,
		})
	}

	/// Starts an explicit `READ COMMITTED`, `READ ONLY` Postgres transaction. PostgreSQL rejects
	/// a write in it with SQLSTATE `25006`.
	pub async fn begin_transaction(&self) -> Result<Tx<'_, Read>, DatabaseError> {
		self.begin_read_transaction().await
	}
}

impl Pool<Write> {
	/// Borrows this write pool as a read-only pool handle without cloning connections.
	pub fn as_read(&self) -> &Pool<Read> {
		&self.storage
	}

	/// Converts this write pool into a read-only pool handle sharing the same connections.
	pub fn into_read(self) -> Pool<Read> {
		self.storage
	}

	/// Starts an explicit `READ COMMITTED` Postgres transaction for write-requiring APIs. The
	/// statement names no access mode, so the transaction inherits the role's
	/// `default_transaction_read_only`: a role that sets it to `on` keeps that safeguard, and a
	/// write fails with SQLSTATE `25006`.
	pub async fn begin_transaction(&self) -> Result<Tx<'_, Write>, DatabaseError> {
		let read_storage = self
			.pool_inner()
			.begin_transaction_with(BEGIN_WRITE_POOL_SQL, None)
			.await?;
		Ok(Tx {
			storage: WriteTxStorage {
				read: Tx {
					storage: read_storage,
				},
				before_commit: Vec::new(),
			},
		})
	}

	/// Runs `work_fn` inside a `READ COMMITTED` transaction begun from this pool, committing on
	/// `Ok` and rolling back explicitly on `Err` so that the pooled connection returns to the
	/// pool instead of closing on drop.
	///
	/// Dropping the returned future while `work_fn` runs drops the transaction and closes its
	/// connection, as [`Tx`] documents.
	pub async fn run_write_transaction<R, E>(
		&self,
		work_fn: impl AsyncFnOnce(BorrowedTx<'_, '_, Write>) -> Result<R, E>,
	) -> Result<R, TransactionError<E>> {
		let mut tx = self
			.begin_transaction()
			.await
			.map_err(TransactionError::Begin)?;
		match work_fn(BorrowedTx(&mut tx)).await {
			Ok(value) => {
				tx.commit().await.map_err(TransactionError::Commit)?;
				Ok(value)
			}
			Err(error) => Err(rollback_failed_user_transaction(tx, error).await),
		}
	}

	/// Begins a write transaction for the Paranoid operation `transaction_label`, which names the
	/// transaction in an observer's records.
	pub(crate) async fn begin_labeled_transaction(
		&self,
		transaction_label: &'static str,
	) -> Result<Tx<'_, Write>, DatabaseError> {
		let read_storage = self
			.pool_inner()
			.begin_transaction_with(BEGIN_WRITE_POOL_SQL, Some(transaction_label))
			.await?;
		Ok(Tx {
			storage: WriteTxStorage {
				read: Tx {
					storage: read_storage,
				},
				before_commit: Vec::new(),
			},
		})
	}
}

async fn rollback_failed_user_transaction<M: AccessMode, E>(
	tx: Tx<'_, M>,
	error: E,
) -> TransactionError<E> {
	let statement_was_interrupted = tx.statement_was_interrupted();
	match tx.rollback().await {
		Ok(()) => TransactionError::Work(error),
		Err(_) if statement_was_interrupted => TransactionError::Work(error),
		Err(rollback_error) => TransactionError::RollbackFailed {
			error,
			rollback_error,
		},
	}
}

impl TxInner<'_> {
	fn statement_was_interrupted(&self) -> bool {
		self.interrupted_statement.was_interrupted()
	}

	pub(super) fn statement_interruption_marker(&mut self) -> StatementInterruptionMarker {
		StatementInterruptionMarker::new(Arc::clone(&self.interrupted_statement))
	}

	fn track_statement_interruption(&mut self) -> StatementInterruptionGuard {
		self.statement_interruption_marker().arm()
	}

	fn note_statement_failure(&self) {
		self.inner.note_statement_failure();
	}

	fn interrupted_statement_error(phase: TransactionPhase) -> DatabaseError {
		let error = DatabaseError::for_transaction(
			DISCARD_INTERRUPTED_STATEMENT_LABEL,
			phase,
			None,
			DriverError::Interrupted,
		);
		match phase {
			// The discard sends no `COMMIT`.
			TransactionPhase::Commit => error.with_commit_attempted(false),
			_ => error,
		}
	}

	async fn run_statement<Op: StatementOperation>(
		&mut self,
		label: &'static str,
		template: &str,
		statement: Statement,
	) -> Result<Op::Output, DriverError> {
		let parts = if statement.sql.contains(';') {
			super::transaction_sql::inspect(&statement.sql)
				.map_err(|error| DriverError::Configuration(Box::new(error)))?
				.1
		} else {
			Vec::new()
		};
		let query = self
			.start_statement(
				Op::KIND,
				label,
				template,
				Request::query(&statement, &parts)?,
				super::transaction_sql::Batch::Work,
			)
			.await?;
		Op::extract(query.collect(Op::KIND).await?)
	}

	async fn commit(self) -> Result<(), DatabaseError> {
		if self.statement_was_interrupted() {
			return self
				.inner
				.discard(Self::interrupted_statement_error(TransactionPhase::Commit));
		}
		let recorded = record_transaction_control(
			self.operation_observer.as_ref(),
			DatabaseOperationKind::CommitTransaction,
			COMMIT_LABEL,
			None,
		);
		match recorded {
			Ok(()) => {
				let after_failed_statement = self.inner.has_observed_statement_failure();
				self.inner
					.commit(after_failed_statement, self.operation_observer)
					.await
			}
			Err(fault) => {
				let rollback = record_transaction_control(
					self.operation_observer.as_ref(),
					DatabaseOperationKind::RollbackTransaction,
					ROLLBACK_LABEL,
					None,
				);
				self.inner
					.rollback(
						PendingTransactionEnding::rejected_commit(COMMIT_LABEL, fault),
						rollback,
					)
					.await
			}
		}
	}

	async fn rollback(self) -> Result<(), DatabaseError> {
		if self.statement_was_interrupted() {
			return self.inner.discard(Self::interrupted_statement_error(
				TransactionPhase::Rollback,
			));
		}
		let recorded = record_transaction_control(
			self.operation_observer.as_ref(),
			DatabaseOperationKind::RollbackTransaction,
			ROLLBACK_LABEL,
			None,
		);
		self.inner
			.rollback(
				PendingTransactionEnding::Rollback {
					operation_label: ROLLBACK_LABEL,
				},
				recorded,
			)
			.await
	}
}

impl<'tx, M: AccessMode> Tx<'tx, M> {
	/// The storage layer owns the admission type. The SQL executor controls
	/// its lifetime because application SQL can release transaction locks.
	pub(crate) fn admission<T: Any>(&self) -> Option<&T> {
		self.tx_inner().admission.as_ref()?.downcast_ref()
	}

	pub(crate) fn remember_admission(&mut self, admission: impl Any + Send + Sync) {
		self.tx_inner_mut().admission = Some(Arc::new(admission));
	}

	pub(super) fn tx_inner(&self) -> &TxInner<'tx> {
		M::tx_inner(&self.storage)
	}

	pub(super) fn tx_inner_mut(&mut self) -> &mut TxInner<'tx> {
		M::tx_inner_mut(&mut self.storage)
	}

	pub(crate) fn as_read_tx_mut(&mut self) -> &mut Tx<'tx, Read> {
		M::as_read_tx_mut(self)
	}

	fn into_tx_inner(self) -> TxInner<'tx> {
		M::into_tx_inner(self.storage)
	}

	pub(crate) fn retained<T: Any>(&self) -> impl Iterator<Item = &T> {
		self.tx_inner().inner.retained()
	}

	/// Retains an owned resource until transaction control finishes or the connection is
	/// discarded. This includes background commit or rollback after the awaiting caller cancels.
	/// Savepoint rollback does not release retained resources. Retention does not confirm
	/// server-side rollback after a connection failure. Resources are never exposed in `Debug`.
	pub fn retain_resource(&mut self, resource: impl Send + Sync + 'static) {
		self.tx_inner_mut()
			.inner
			.retain_resource(Box::new(resource));
	}

	/// Rolls this transaction back. A rejected or failed rollback queues driver cleanup,
	/// without confirming that PostgreSQL has released the transaction's locks.
	pub async fn rollback(self) -> Result<(), DatabaseError> {
		self.into_tx_inner().rollback().await
	}

	/// Rejects a new borrowed-transaction operation when an earlier statement was interrupted on
	/// this transaction.
	pub(crate) fn check_ready_for_operation(
		&self,
		operation_label: &'static str,
	) -> Result<(), DatabaseError> {
		if self.statement_was_interrupted() {
			return Err(DatabaseError::for_connection(
				operation_label,
				DriverError::Interrupted,
			));
		}
		Ok(())
	}

	/// Records that a statement of this transaction failed in the database.
	pub(crate) fn note_statement_failure(&self) {
		self.tx_inner().note_statement_failure();
	}

	/// Used when a bounded wait can drop a statement before the driver reads its answer.
	pub(crate) fn statement_interruption_marker(&mut self) -> StatementInterruptionMarker {
		self.tx_inner_mut().statement_interruption_marker()
	}

	pub(crate) fn track_statement_interruption(&mut self) -> StatementInterruptionGuard {
		self.tx_inner_mut().track_statement_interruption()
	}

	/// Whether Paranoid interrupted a statement of this transaction, which means that ending the
	/// transaction discards its connection.
	pub(crate) fn statement_was_interrupted(&self) -> bool {
		self.tx_inner().statement_was_interrupted()
	}

	/// Executes an internal Paranoid query through the centralized observation, fault-injection,
	/// and statement-tracking choke point.
	pub(crate) async fn exec(
		&mut self,
		label: &'static str,
		query: impl IntoOwnedSql,
	) -> Result<PgQueryResult, DatabaseError> {
		let (template, raw_sql) = query.into_owned_portable_query().into_owned_parts();
		self.tx_inner_mut()
			.run_statement::<OpExecute>(label, template.as_str(), raw_sql)
			.await
			.map_err(|error| DatabaseError::for_statement(label, template.as_str(), error))
	}

	/// Executes an internal transaction-control statement (such as a savepoint) so failures
	/// populate [`DatabaseError::phase`] with the exact [`TransactionPhase`].
	async fn exec_transaction_control(
		&mut self,
		label: &'static str,
		phase: TransactionPhase,
		query: impl IntoOwnedSql,
	) -> Result<PgQueryResult, DatabaseError> {
		let (template, raw_sql) = query.into_owned_portable_query().into_owned_parts();
		async {
			let request = Request::query(&raw_sql, &[])?;
			let exchange = self
				.tx_inner_mut()
				.start_statement(
					DatabaseOperationKind::Execute,
					label,
					template.as_str(),
					request,
					super::transaction_sql::Batch::Savepoints,
				)
				.await?;
			OpExecute::extract(exchange.collect(DatabaseOperationKind::Execute).await?)
		}
		.await
		.map_err(|error| {
			DatabaseError::for_transaction(label, phase, Some(template.as_str()), error)
		})
	}

	/// Executes an internal Paranoid query bounded by `deadline`, marking the transaction
	/// interrupted if `deadline` elapses before completion.
	pub(crate) async fn exec_until(
		&mut self,
		deadline: tokio::time::Instant,
		label: &'static str,
		query: impl IntoOwnedSql,
	) -> Result<Result<PgQueryResult, DatabaseError>, StatementDeadlineElapsed> {
		let marker = self.statement_interruption_marker();
		match tokio::time::timeout_at(deadline, self.exec(label, query)).await {
			Ok(result) => Ok(result),
			Err(_) => {
				marker.mark_interrupted();
				Err(StatementDeadlineElapsed)
			}
		}
	}

	/// Fetches at most one raw row for an internal Paranoid query.
	pub(crate) async fn fetch_optional(
		&mut self,
		label: &'static str,
		query: impl IntoOwnedSql,
	) -> Result<Option<PgRow>, DatabaseError> {
		let (template, raw_sql) = query.into_owned_portable_query().into_owned_parts();
		self.tx_inner_mut()
			.run_statement::<OpFetchOptional>(label, template.as_str(), raw_sql)
			.await
			.map_err(|error| DatabaseError::for_statement(label, template.as_str(), error))
	}

	/// Fetches all raw rows for an internal Paranoid query.
	pub(crate) async fn fetch_all(
		&mut self,
		label: &'static str,
		query: impl IntoOwnedSql,
	) -> Result<Vec<PgRow>, DatabaseError> {
		let (template, raw_sql) = query.into_owned_portable_query().into_owned_parts();
		self.tx_inner_mut()
			.run_statement::<OpFetchAll>(label, template.as_str(), raw_sql)
			.await
			.map_err(|error| DatabaseError::for_statement(label, template.as_str(), error))
	}

	pub(crate) async fn fetch_point_as<O: FromRow>(
		&mut self,
		label: &'static str,
		statement: Statement,
	) -> Result<O, DatabaseError> {
		let template = statement.sql.clone();
		let report = |error| DatabaseError::for_statement(label, &template, error);
		let row = self
			.tx_inner_mut()
			.run_statement::<OpFetchOne>(label, &template, statement)
			.await
			.map_err(report)?;
		O::from_row(&row).map_err(report)
	}

	pub(crate) async fn fetch_one_mapped<O>(
		&mut self,
		label: &'static str,
		query: impl IntoOwnedSql,
		decode_fn: impl FnOnce(&PgRow) -> Result<O, DriverError>,
	) -> Result<O, DatabaseError> {
		let (template, raw_sql) = query.into_owned_portable_query().into_owned_parts();
		let row = self
			.tx_inner_mut()
			.run_statement::<OpFetchOne>(label, template.as_str(), raw_sql)
			.await
			.map_err(|error| DatabaseError::for_statement(label, template.as_str(), error))?;
		decode_fn(&row)
			.map_err(|error| DatabaseError::for_statement(label, template.as_str(), error))
	}

	async fn fetch_optional_mapped<O>(
		&mut self,
		label: &'static str,
		query: impl IntoOwnedSql,
		decode_fn: impl FnOnce(&PgRow) -> Result<O, DriverError>,
	) -> Result<Option<O>, DatabaseError> {
		let (template, raw_sql) = query.into_owned_portable_query().into_owned_parts();
		let row = self
			.tx_inner_mut()
			.run_statement::<OpFetchOptional>(label, template.as_str(), raw_sql)
			.await
			.map_err(|error| DatabaseError::for_statement(label, template.as_str(), error))?;
		row.map(|row| decode_fn(&row))
			.transpose()
			.map_err(|error| DatabaseError::for_statement(label, template.as_str(), error))
	}

	async fn fetch_all_mapped<O>(
		&mut self,
		label: &'static str,
		query: impl IntoOwnedSql,
		mut decode_fn: impl FnMut(&PgRow) -> Result<O, DriverError>,
	) -> Result<Vec<O>, DatabaseError> {
		let (template, raw_sql) = query.into_owned_portable_query().into_owned_parts();
		let rows = self
			.tx_inner_mut()
			.run_statement::<OpFetchAll>(label, template.as_str(), raw_sql)
			.await
			.map_err(|error| DatabaseError::for_statement(label, template.as_str(), error))?;
		rows.iter()
			.map(&mut decode_fn)
			.collect::<Result<_, _>>()
			.map_err(|error| DatabaseError::for_statement(label, template.as_str(), error))
	}

	/// Fetches exactly one row decoded as `O` via [`FromRow`].
	pub(crate) async fn fetch_one_as<O>(
		&mut self,
		label: &'static str,
		query: impl IntoOwnedSql,
	) -> Result<O, DatabaseError>
	where
		O: FromRow,
	{
		self.fetch_one_mapped(label, query, |row| O::from_row(row))
			.await
	}

	/// Fetches at most one row decoded as `O` via [`FromRow`].
	pub(crate) async fn fetch_optional_as<O>(
		&mut self,
		label: &'static str,
		query: impl IntoOwnedSql,
	) -> Result<Option<O>, DatabaseError>
	where
		O: FromRow,
	{
		self.fetch_optional_mapped(label, query, |row| O::from_row(row))
			.await
	}

	/// Fetches all rows decoded as `O` via [`FromRow`].
	pub(crate) async fn fetch_all_as<O>(
		&mut self,
		label: &'static str,
		query: impl IntoOwnedSql,
	) -> Result<Vec<O>, DatabaseError>
	where
		O: FromRow,
	{
		self.fetch_all_mapped(label, query, |row| O::from_row(row))
			.await
	}

	/// Fetches the first row's first column decoded as `O`.
	pub(crate) async fn fetch_one_scalar<O>(
		&mut self,
		label: &'static str,
		query: impl IntoOwnedSql,
	) -> Result<O, DatabaseError>
	where
		O: postgres_types::FromSqlOwned,
	{
		self.fetch_one_mapped(label, query, |row| row.try_get(0))
			.await
	}

	/// Fetches at most one row's first column decoded as `O`.
	pub(crate) async fn fetch_optional_scalar<O>(
		&mut self,
		label: &'static str,
		query: impl IntoOwnedSql,
	) -> Result<Option<O>, DatabaseError>
	where
		O: postgres_types::FromSqlOwned,
	{
		self.fetch_optional_mapped(label, query, |row| row.try_get(0))
			.await
	}
}

impl<'tx> Tx<'tx, Write> {
	/// Resolve the transaction even on rollback or caller abandonment.
	pub(crate) fn on_transaction_outcome(
		&mut self,
		observer_fn: impl FnOnce(TransactionOutcome) + Send + 'static,
	) {
		self.tx_inner_mut()
			.inner
			.on_transaction_outcome(observer_fn);
	}

	/// Borrows this write transaction as a read transaction handle.
	pub fn as_read(&self) -> &Tx<'tx, Read> {
		&self.storage.read
	}

	/// Returns a mutable reference to the registered [`BeforeCommitHook`] of type `T`, inserting
	/// `T::default()` if none is registered yet.
	pub(crate) fn before_commit_hook_mut<T: BeforeCommitHook + Default + 'static>(
		&mut self,
	) -> &mut T {
		if let Some(index) = self
			.storage
			.before_commit
			.iter_mut()
			.position(|hook| hook.as_any_mut().is::<T>())
		{
			return self.storage.before_commit[index]
				.as_any_mut()
				.downcast_mut::<T>()
				.expect("matched hook type");
		}
		self.storage.before_commit.push(Box::<T>::default());
		self.storage
			.before_commit
			.last_mut()
			.expect("just pushed hook")
			.as_any_mut()
			.downcast_mut::<T>()
			.expect("just pushed hook of type T")
	}

	/// Run finalizers before an owner's last database-clock check. The owner
	/// must roll back on failure and perform no further application work.
	pub(crate) async fn finalize_writes(&mut self) -> Result<(), DatabaseError> {
		self.storage.before_commit.sort_by_key(|hook| hook.phase());
		for hook in std::mem::take(&mut self.storage.before_commit) {
			if self.statement_was_interrupted() {
				break;
			}
			hook.run(self).await?;
		}
		Ok(())
	}

	/// Commits this transaction.
	///
	/// PostgreSQL aborts a transaction when one of its statements fails with an error that the
	/// server reports, in any message of the simple or the extended query protocol. This
	/// includes a statement that a cancellation or `statement_timeout` ends (SQLSTATE `57014`), a
	/// lock timeout (`55P03`), and a deadlock (`40P01`). Inside a savepoint, the failure aborts
	/// the savepoint's subtransaction, and a `ROLLBACK TO SAVEPOINT` to that savepoint or to an
	/// earlier one restores the transaction. An error that a PL/pgSQL `EXCEPTION` clause catches
	/// aborts nothing, and neither does an error that only the driver detects, such as a missing
	/// row or a value that cannot be decoded. A `COMMIT` of an aborted transaction rolls the
	/// transaction back, and PostgreSQL reports no error. After a failure of the connection,
	/// PostgreSQL rolls the transaction back when it notices the closed connection, and no later
	/// statement of the transaction succeeds.
	///
	/// The transaction's connection records every failure of a statement that runs on it,
	/// whether the statement belongs to the application or to a Paranoid operation, and
	/// whichever error the statement's caller then returns: every error that PostgreSQL reports,
	/// also an error of an earlier statement that the driver reads first, and every failure of
	/// the connection. A query that finds no row has not failed. After a recorded failure, this
	/// method runs an observed `db.tx.commit_probe` statement before it sends `COMMIT`. The probe
	/// succeeds when a savepoint rollback restored the transaction, and the transaction then
	/// commits. A failed probe requests an observed rollback if the session is still usable.
	/// It returns the probe failure in the [`TransactionPhase::Commit`] phase, preserving any
	/// rollback failure, so this method does not report a commit of an aborted transaction.
	pub async fn commit(mut self) -> Result<(), DatabaseError> {
		if let Err(primary) = self.finalize_writes().await {
			// A lost exchange has no confirmed session on which to roll back.
			if self.statement_was_interrupted() {
				return self
					.into_tx_inner()
					.inner
					.discard(primary.into_commit_phase(false));
			}
			let rollback = record_transaction_control(
				self.tx_inner().operation_observer.as_ref(),
				DatabaseOperationKind::RollbackTransaction,
				ROLLBACK_LABEL,
				None,
			);
			return self
				.into_tx_inner()
				.inner
				.rollback(
					PendingTransactionEnding::rejected_commit_database_error(primary),
					rollback,
				)
				.await;
		}
		self.into_tx_inner().commit().await
	}
}

impl<M: AccessMode> fmt::Debug for Pool<M> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct(M::POOL_DEBUG_NAME)
			.field("inner", &self.pool_inner().inner)
			.finish_non_exhaustive()
	}
}

impl<M: AccessMode> fmt::Debug for Tx<'_, M> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct(M::TX_DEBUG_NAME)
			.field("inner", &self.tx_inner().inner)
			.finish_non_exhaustive()
	}
}
