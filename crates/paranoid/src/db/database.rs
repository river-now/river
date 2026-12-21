//! The database handles that Paranoid operations run against.

use super::{
	AccessMode, Pool, PortableExecutor, Read, TransactionFailure, Tx, Write,
	finish_pool_owned_rollback_only_transaction_and_preserve_rollback_error,
	finish_pool_owned_write_transaction_and_preserve_rollback_error,
};

/// A handle that a Paranoid operation runs against, parameterized by its required access mode
/// ([`Read`] or [`Write`]).
///
/// - `Database<Read>` is implemented for [`&Pool<Read>`](Pool), [`&Pool<Write>`](Pool),
///   [`&mut Tx<'_, Read>`](Tx), and [`&mut Tx<'_, Write>`](Tx). With a pool, the operation runs
///   in its own `READ ONLY` transaction, which ends with a rollback because it writes nothing;
///   PostgreSQL rejects a write there.
/// - `Database<Write>` is implemented for [`&Pool<Write>`](Pool) and [`&mut Tx<'_, Write>`](Tx).
///   With a pool, the operation runs in its own `READ COMMITTED` transaction (inheriting the
///   role's `default_transaction_read_only`), committing on success and rolling back on failure.
///
/// With a transaction handle, the operation joins that transaction and its owner commits or
/// rolls it back. Callbacks receive a [borrowed handle](BorrowedTx).
/// Authorization gets a [locking read](LockingReadTx) in the action's transaction.
/// Storage operations require the same installation
/// and `READ COMMITTED` isolation. Paranoid reuses admission for consecutive operations on one runtime.
/// A rollback to a savepoint can release the installation lock, so Paranoid
/// checks admission again after any batch that can perform such a rollback.
/// During V1 coexistence and backfill, Paranoid uses a savepoint around each
/// runtime write that joins a transaction. If a later record fails validation,
/// the caller can commit unrelated work without committing a partial operation.
/// Applications cannot implement this trait.
#[expect(
	private_bounds,
	reason = "a public supertrait would let generic callers recover &mut Tx through run"
)]
pub trait Database<M: AccessMode = Read>: DatabaseRunner<M> {}

impl<M: AccessMode> Database<Read> for &Pool<M> {}
impl<M: AccessMode> Database<Read> for &mut Tx<'_, M> {}
impl Database<Write> for &Pool<Write> {}
impl Database<Write> for &mut Tx<'_, Write> {}

/// A non-owning transaction handle. Its concrete type preserves the Send
/// guarantees of the underlying database operations in async callbacks.
pub struct BorrowedTx<'step, 'tx, M: AccessMode = Write>(pub(crate) &'step mut Tx<'tx, M>);

impl<'tx, M: AccessMode> BorrowedTx<'_, 'tx, M> {
	/// Lend this transaction to one operation so that the callback can use it again.
	pub fn reborrow(&mut self) -> BorrowedTx<'_, 'tx, M> {
		BorrowedTx(self.0)
	}
}

impl<M: AccessMode> Database<Read> for BorrowedTx<'_, '_, M> {}
impl Database<Write> for BorrowedTx<'_, '_, Write> {}

/// A transaction lent to an authorization check. It permits Paranoid reads,
/// including shared row locks, and excludes Paranoid writes. The surrounding
/// transaction retains locks until it ends or rolls back past the check.
/// Row locks cannot protect a missing key or extend a record's lifetime.
///
/// Application SQL uses the transaction's actual PostgreSQL privileges.
/// Use only read statements, including locking reads, during authorization.
pub struct LockingReadTx<'step, 'tx>(pub(crate) &'step mut Tx<'tx, Write>);

impl<'tx> LockingReadTx<'_, 'tx> {
	/// Lend this transaction to one operation so the check can use it again.
	pub fn reborrow(&mut self) -> LockingReadTx<'_, 'tx> {
		LockingReadTx(self.0)
	}
}

impl Database<Read> for LockingReadTx<'_, '_> {}

/// A transaction that can retain a shared row lock across operations.
/// Accepts write transaction borrows and authorization checks. A pool cannot
/// retain a lock for its caller and PostgreSQL forbids locking reads in a
/// read-only transaction. Applications cannot implement this trait.
pub trait LockingTx<'tx>: Database<Read> + PortableExecutor {
	/// Lend this transaction for reads and shared locks.
	fn borrow_for_lock(&mut self) -> LockingReadTx<'_, 'tx>;
}

impl<'tx> LockingTx<'tx> for &mut Tx<'tx, Write> {
	fn borrow_for_lock(&mut self) -> LockingReadTx<'_, 'tx> {
		LockingReadTx(self)
	}
}
impl<'tx> LockingTx<'tx> for BorrowedTx<'_, 'tx, Write> {
	fn borrow_for_lock(&mut self) -> LockingReadTx<'_, 'tx> {
		LockingReadTx(self.0)
	}
}
impl<'tx> LockingTx<'tx> for LockingReadTx<'_, 'tx> {
	fn borrow_for_lock(&mut self) -> LockingReadTx<'_, 'tx> {
		self.reborrow()
	}
}

/// A transaction lent for application SQL and Paranoid operations. Every
/// operation joins the same transaction. Its owner alone controls commit
/// and rollback. Helpers can accept both ordinary mutable references and
/// borrows from callbacks that run inside a Paranoid transaction.
pub trait BorrowedWriteTx<'tx>: LockingTx<'tx> + Database<Write> {
	/// Lend the transaction to one operation and keep using it afterwards.
	fn reborrow(&mut self) -> BorrowedTx<'_, 'tx>;
}

impl<'tx> BorrowedWriteTx<'tx> for &mut Tx<'tx, Write> {
	fn reborrow(&mut self) -> BorrowedTx<'_, 'tx> {
		BorrowedTx(self)
	}
}
impl<'tx> BorrowedWriteTx<'tx> for BorrowedTx<'_, 'tx> {
	fn reborrow(&mut self) -> BorrowedTx<'_, 'tx> {
		self.reborrow()
	}
}

pub(crate) trait DatabaseRunner<M: AccessMode>: Sized + Send {
	const BORROWS_TRANSACTION: bool;

	/// A pool starts a new transaction. Only an existing transaction can
	/// own a resource that an enclosing operation retained.
	fn retains<T: 'static>(&self, _predicate: impl FnMut(&T) -> bool) -> bool {
		false
	}

	fn standalone_pool(&self) -> Option<&crate::db::pool::PoolInner> {
		None
	}

	/// With a pool, begin and end a transaction, converting transaction control errors
	/// through [`TransactionFailure`]. With a transaction, join it.
	fn run<R, E, W>(
		self,
		operation_label: &'static str,
		work_fn: W,
	) -> impl Future<Output = Result<R, E>>
	where
		E: TransactionFailure,
		W: AsyncFnOnce(&mut Tx<'_, M>) -> Result<R, E>;
}

async fn run_in_borrowed_tx<M: AccessMode, R, E, W>(
	tx: &mut Tx<'_, M>,
	operation_label: &'static str,
	work_fn: W,
) -> Result<R, E>
where
	E: TransactionFailure,
	W: AsyncFnOnce(&mut Tx<'_, M>) -> Result<R, E>,
{
	tx.check_ready_for_operation(operation_label)
		.map_err(E::from_database_error)?;
	let mut interruption = tx.track_statement_interruption();
	let result = work_fn(tx).await;
	interruption.complete();
	if let Err(error) = &result
		&& error.involves_database_failure()
	{
		tx.note_statement_failure();
	}
	result
}

async fn run_read<M: AccessMode, R, E, W>(
	pool: &Pool<M>,
	operation_label: &'static str,
	work_fn: W,
) -> Result<R, E>
where
	E: TransactionFailure,
	W: AsyncFnOnce(&mut Tx<'_, Read>) -> Result<R, E>,
{
	let mut tx = pool
		.begin_labeled_read_transaction(operation_label)
		.await
		.map_err(|error| E::from_database_error(error.with_operation_label(operation_label)))?;
	let result = work_fn(&mut tx).await;
	finish_pool_owned_rollback_only_transaction_and_preserve_rollback_error(
		operation_label,
		tx,
		result,
		E::from_database_error,
		E::from_rollback_failure,
	)
	.await
}

async fn run_write<R, E, W>(
	pool: &Pool<Write>,
	operation_label: &'static str,
	work_fn: W,
) -> Result<R, E>
where
	E: TransactionFailure,
	W: AsyncFnOnce(&mut Tx<'_, Write>) -> Result<R, E>,
{
	let mut tx = pool
		.begin_labeled_transaction(operation_label)
		.await
		.map_err(|error| E::from_database_error(error.with_operation_label(operation_label)))?;
	let result = work_fn(&mut tx).await;
	finish_pool_owned_write_transaction_and_preserve_rollback_error(
		operation_label,
		tx,
		result,
		E::from_database_error,
		E::from_rollback_failure,
	)
	.await
}

impl<M: AccessMode> DatabaseRunner<Read> for &Pool<M> {
	const BORROWS_TRANSACTION: bool = false;

	fn standalone_pool(&self) -> Option<&crate::db::pool::PoolInner> {
		Some(self.pool_inner())
	}

	async fn run<R, E, W>(self, operation_label: &'static str, work_fn: W) -> Result<R, E>
	where
		E: TransactionFailure,
		W: AsyncFnOnce(&mut Tx<'_, Read>) -> Result<R, E>,
	{
		run_read(self, operation_label, work_fn).await
	}
}

impl<M: AccessMode> DatabaseRunner<Read> for &mut Tx<'_, M> {
	const BORROWS_TRANSACTION: bool = true;

	fn retains<T: 'static>(&self, predicate: impl FnMut(&T) -> bool) -> bool {
		self.retained().any(predicate)
	}

	async fn run<R, E, W>(self, operation_label: &'static str, work_fn: W) -> Result<R, E>
	where
		E: TransactionFailure,
		W: AsyncFnOnce(&mut Tx<'_, Read>) -> Result<R, E>,
	{
		run_in_borrowed_tx(self.as_read_tx_mut(), operation_label, work_fn).await
	}
}

impl DatabaseRunner<Write> for &Pool<Write> {
	const BORROWS_TRANSACTION: bool = false;

	fn standalone_pool(&self) -> Option<&crate::db::pool::PoolInner> {
		Some(self.pool_inner())
	}

	async fn run<R, E, W>(self, operation_label: &'static str, work_fn: W) -> Result<R, E>
	where
		E: TransactionFailure,
		W: AsyncFnOnce(&mut Tx<'_, Write>) -> Result<R, E>,
	{
		run_write(self, operation_label, work_fn).await
	}
}

impl DatabaseRunner<Write> for &mut Tx<'_, Write> {
	const BORROWS_TRANSACTION: bool = true;

	fn retains<T: 'static>(&self, predicate: impl FnMut(&T) -> bool) -> bool {
		self.retained().any(predicate)
	}

	async fn run<R, E, W>(self, operation_label: &'static str, work_fn: W) -> Result<R, E>
	where
		E: TransactionFailure,
		W: AsyncFnOnce(&mut Tx<'_, Write>) -> Result<R, E>,
	{
		run_in_borrowed_tx(self, operation_label, work_fn).await
	}
}

impl<M: AccessMode> DatabaseRunner<Read> for BorrowedTx<'_, '_, M> {
	const BORROWS_TRANSACTION: bool = true;

	fn retains<T: 'static>(&self, predicate: impl FnMut(&T) -> bool) -> bool {
		self.0.retained().any(predicate)
	}

	async fn run<R, E, W>(self, operation_label: &'static str, work_fn: W) -> Result<R, E>
	where
		E: TransactionFailure,
		W: AsyncFnOnce(&mut Tx<'_, Read>) -> Result<R, E>,
	{
		run_in_borrowed_tx(self.0.as_read_tx_mut(), operation_label, work_fn).await
	}
}
impl DatabaseRunner<Read> for LockingReadTx<'_, '_> {
	const BORROWS_TRANSACTION: bool = true;

	fn retains<T: 'static>(&self, predicate: impl FnMut(&T) -> bool) -> bool {
		self.0.retained().any(predicate)
	}

	async fn run<R, E, W>(self, operation_label: &'static str, work_fn: W) -> Result<R, E>
	where
		E: TransactionFailure,
		W: AsyncFnOnce(&mut Tx<'_, Read>) -> Result<R, E>,
	{
		run_in_borrowed_tx(self.0.as_read_tx_mut(), operation_label, work_fn).await
	}
}
impl DatabaseRunner<Write> for BorrowedTx<'_, '_, Write> {
	const BORROWS_TRANSACTION: bool = true;

	fn retains<T: 'static>(&self, predicate: impl FnMut(&T) -> bool) -> bool {
		self.0.retained().any(predicate)
	}

	async fn run<R, E, W>(self, operation_label: &'static str, work_fn: W) -> Result<R, E>
	where
		E: TransactionFailure,
		W: AsyncFnOnce(&mut Tx<'_, Write>) -> Result<R, E>,
	{
		run_in_borrowed_tx(self.0, operation_label, work_fn).await
	}
}
