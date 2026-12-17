//! The database handles that Paranoid operations run against.

use super::{
	AccessMode, Pool, Read, TransactionFailure, Tx, Write,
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
/// With a transaction handle, the operation joins that transaction and the caller commits or
/// rolls it back. Storage operations require the same installation and `READ COMMITTED`
/// isolation. Paranoid reuses admission for consecutive operations on one runtime.
/// A rollback to a savepoint can release the installation lock, so Paranoid
/// checks admission again after any batch that can perform such a rollback.
/// During V1 coexistence and backfill, Paranoid uses a savepoint around each
/// runtime write that joins a transaction. If a later record fails validation,
/// the caller can commit unrelated work without committing a partial operation.
/// Applications cannot implement this trait.
pub trait Database<M: AccessMode = Read>: sealed::Database<M> {}

impl<M: AccessMode> Database<Read> for &Pool<M> {}
impl<M: AccessMode> Database<Read> for &mut Tx<'_, M> {}
impl Database<Write> for &Pool<Write> {}
impl Database<Write> for &mut Tx<'_, Write> {}

pub mod sealed {
	use super::{AccessMode, TransactionFailure, Tx};

	/// Runs `work_fn` against a handle. When the handle is a pool, `work_fn` runs in a
	/// transaction that this method begins and ends, converting transaction control errors
	/// through [`TransactionFailure`]. When the handle is a transaction, `work_fn` joins it.
	pub trait Database<M: AccessMode>: Sized + Send {
		const BORROWS_TRANSACTION: bool;

		fn standalone_pool(&self) -> Option<&crate::db::pool::PoolInner> {
			None
		}

		fn run<R, E, W>(
			self,
			operation_label: &'static str,
			work_fn: W,
		) -> impl Future<Output = Result<R, E>>
		where
			E: TransactionFailure,
			W: AsyncFnOnce(&mut Tx<'_, M>) -> Result<R, E>;
	}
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

impl<M: AccessMode> sealed::Database<Read> for &Pool<M> {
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

impl<M: AccessMode> sealed::Database<Read> for &mut Tx<'_, M> {
	const BORROWS_TRANSACTION: bool = true;

	async fn run<R, E, W>(self, operation_label: &'static str, work_fn: W) -> Result<R, E>
	where
		E: TransactionFailure,
		W: AsyncFnOnce(&mut Tx<'_, Read>) -> Result<R, E>,
	{
		run_in_borrowed_tx(self.as_read_tx_mut(), operation_label, work_fn).await
	}
}

impl sealed::Database<Write> for &Pool<Write> {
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

impl sealed::Database<Write> for &mut Tx<'_, Write> {
	const BORROWS_TRANSACTION: bool = true;

	async fn run<R, E, W>(self, operation_label: &'static str, work_fn: W) -> Result<R, E>
	where
		E: TransactionFailure,
		W: AsyncFnOnce(&mut Tx<'_, Write>) -> Result<R, E>,
	{
		run_in_borrowed_tx(self, operation_label, work_fn).await
	}
}
