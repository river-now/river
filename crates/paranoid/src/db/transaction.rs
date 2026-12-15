//! Runs Paranoid's work in a transaction that a handle supplies or that a pool begins, and ends
//! a transaction that a pool began.

use std::time::Duration;

use primitives_rs::time::Deadline;

use crate::contract::constants as c;

use super::{
	AccessMode, BoundedTransactionFailure, Database, DatabaseError, Pool, Read, SqlTemplate,
	TransactionFailure, Tx, Write, owned_portable_query, sql_template,
};

const SET_LOCAL_STATEMENT_TIMEOUT_TEMPLATE: SqlTemplate =
	sql_template!(c::DB_SET_LOCAL_STATEMENT_TIMEOUT_SQL);

// The local timer enforces the exact remaining budget. PostgreSQL only accepts
// whole milliseconds, and zero would disable the server-side guard.
fn pg_statement_timeout_value(timeout: Duration) -> String {
	debug_assert!(!timeout.is_zero());
	let millis = timeout.as_nanos().div_ceil(1_000_000);
	format!("{millis}ms")
}

/// Runs `work_fn` in a write transaction that the handle supplies or joins. The error type
/// builds its own failures for the transaction control statements.
pub(crate) async fn run_transaction_write<R, E: TransactionFailure>(
	database: impl Database<Write>,
	operation_label: &'static str,
	work_fn: impl AsyncFnOnce(&mut Tx<'_, Write>) -> Result<R, E>,
) -> Result<R, E> {
	database.run(operation_label, work_fn).await
}

/// The read counterpart of [`run_transaction_write`].
pub(crate) async fn run_transaction_read<R, E: TransactionFailure>(
	database: impl Database<Read>,
	operation_label: &'static str,
	work_fn: impl AsyncFnOnce(&mut Tx<'_, Read>) -> Result<R, E>,
) -> Result<R, E> {
	database.run(operation_label, work_fn).await
}

/// Runs `work_fn` inside a pool-owned write transaction, enforcing `timeout` locally and via
/// transaction-local `statement_timeout` when `Some`.
pub(crate) async fn run_bounded_write_transaction<R, E: BoundedTransactionFailure>(
	pool: &Pool<Write>,
	operation_label: &'static str,
	timeout: Option<Duration>,
	work_fn: impl AsyncFnOnce(&mut Tx<'_, Write>) -> Result<R, E>,
) -> Result<R, E> {
	run_bounded_write_transaction_or_stop(
		pool,
		operation_label,
		timeout,
		std::future::pending(),
		work_fn,
	)
	.await
}

/// Runs `work_fn` inside a pool-owned write transaction, enforcing `timeout` locally and via
/// transaction-local `statement_timeout` when `Some`, while allowing `on_stop` to cancel pool
/// acquisition or statement execution before `COMMIT` begins.
pub(crate) async fn run_bounded_write_transaction_or_stop<R, E: BoundedTransactionFailure>(
	pool: &Pool<Write>,
	operation_label: &'static str,
	timeout: Option<Duration>,
	on_stop: impl Future<Output = R>,
	work_fn: impl AsyncFnOnce(&mut Tx<'_, Write>) -> Result<R, E>,
) -> Result<R, E> {
	let Some(timeout) = timeout else {
		let prepare = async {
			let mut tx = pool
				.begin_labeled_transaction(operation_label)
				.await
				.map_err(|error| {
					E::from_database_error(error.with_operation_label(operation_label))
				})?;
			let mut guard = tx.track_statement_interruption();
			let result = work_fn(&mut tx).await;
			guard.complete();
			Ok::<_, E>((tx, result))
		};
		let (tx, result) = tokio::select! {
			biased;
			stopped = on_stop => return Ok(stopped),
			prepared = prepare => prepared?,
		};
		return finish_pool_owned_write_transaction_and_preserve_rollback_error(
			operation_label,
			tx,
			result,
			E::from_database_error,
			E::from_rollback_failure,
		)
		.await;
	};

	if Deadline::new_after(timeout).is_err() {
		return Err(E::from_operation_timeout(operation_label, timeout));
	}
	let Some(tokio_deadline) = tokio::time::Instant::now().checked_add(timeout) else {
		return Err(E::from_operation_timeout(operation_label, timeout));
	};
	let prepare = async {
		let mut tx = tokio::time::timeout_at(
			tokio_deadline,
			pool.begin_labeled_transaction(operation_label),
		)
		.await
		.map_err(|_| E::from_operation_timeout(operation_label, timeout))?
		.map_err(|error| E::from_database_error(error.with_operation_label(operation_label)))?;

		let remaining_timeout = tokio_deadline
			.checked_duration_since(tokio::time::Instant::now())
			.filter(|remaining| !remaining.is_zero())
			.ok_or_else(|| {
				tx.statement_interruption_marker().mark_interrupted();
				E::from_operation_timeout(operation_label, timeout)
			})?;
		let timeout_value = pg_statement_timeout_value(remaining_timeout);
		match tx
			.exec_until(
				tokio_deadline,
				c::DB_TX_SET_LOCAL_STATEMENT_TIMEOUT_LABEL,
				owned_portable_query(SET_LOCAL_STATEMENT_TIMEOUT_TEMPLATE)
					.bind_validated(timeout_value),
			)
			.await
		{
			Ok(Ok(_)) => {}
			Ok(Err(error)) => return Err(E::from_database_error(error)),
			Err(_) => {
				drop(tx);
				return Err(E::from_operation_timeout(operation_label, timeout));
			}
		}

		let mut guard = tx.track_statement_interruption();
		let result = tokio::time::timeout_at(tokio_deadline, work_fn(&mut tx))
			.await
			.map_err(|_| E::from_operation_timeout(operation_label, timeout))?;
		guard.complete();
		Ok::<_, E>((tx, result))
	};
	let (mut tx, result) = tokio::select! {
		biased;
		stopped = on_stop => return Ok(stopped),
		prepared = prepare => prepared?,
	};
	let marker = tx.statement_interruption_marker();
	let committing = result.is_ok();
	let result = result.map_err(|error| {
		if error.is_query_canceled() {
			E::from_operation_timeout(operation_label, timeout)
		} else {
			error
		}
	});
	let finish = finish_pool_owned_write_transaction_and_preserve_rollback_error(
		operation_label,
		tx,
		result,
		E::from_database_error,
		E::from_rollback_failure,
	);
	match tokio::time::timeout_at(tokio_deadline, finish).await {
		Ok(finished) => finished,
		Err(_) => {
			marker.mark_interrupted();
			if committing {
				Err(E::from_commit_timeout(operation_label, timeout))
			} else {
				Err(E::from_operation_timeout(operation_label, timeout))
			}
		}
	}
}

/// Finishes the pool-owned transaction of an operation that failed with `error`: rolls the
/// transaction back and returns the failure that the operation reports.
///
/// When Paranoid interrupted one of the transaction's statements, the rollback discards the
/// connection instead of sending `ROLLBACK` because the connection's state is unknown, and
/// PostgreSQL ends the transaction when it notices that the connection closed. That discard is
/// the expected end of the interrupted operation, not a failure, so the operation reports its
/// own failure. Any other failed rollback is reported with `build_rollback_error`.
async fn finish_pool_owned_failed_transaction<M: AccessMode, E>(
	operation_label: &'static str,
	tx: Tx<'_, M>,
	error: E,
	build_rollback_error: impl FnOnce(E, DatabaseError) -> E,
) -> E {
	let statement_was_interrupted = tx.statement_was_interrupted();
	match tx.rollback().await {
		Ok(()) => error,
		Err(_) if statement_was_interrupted => error,
		Err(rollback_error) => {
			build_rollback_error(error, rollback_error.with_operation_label(operation_label))
		}
	}
}

pub(crate) async fn finish_pool_owned_write_transaction_and_preserve_rollback_error<T, E>(
	operation_label: &'static str,
	tx: Tx<'_, Write>,
	result: Result<T, E>,
	build_database_error: impl FnOnce(DatabaseError) -> E,
	build_rollback_error: impl FnOnce(E, DatabaseError) -> E,
) -> Result<T, E> {
	match result {
		Ok(value) => {
			tx.commit().await.map_err(|error| {
				build_database_error(error.with_operation_label(operation_label))
			})?;
			Ok(value)
		}
		Err(error) => Err(finish_pool_owned_failed_transaction(
			operation_label,
			tx,
			error,
			build_rollback_error,
		)
		.await),
	}
}

pub(crate) async fn finish_pool_owned_rollback_only_transaction_and_preserve_rollback_error<
	T,
	E,
>(
	operation_label: &'static str,
	tx: Tx<'_, Read>,
	result: Result<T, E>,
	build_database_error: impl FnOnce(DatabaseError) -> E,
	build_rollback_error: impl FnOnce(E, DatabaseError) -> E,
) -> Result<T, E> {
	match result {
		Ok(value) => {
			tx.rollback().await.map_err(|error| {
				build_database_error(error.with_operation_label(operation_label))
			})?;
			Ok(value)
		}
		Err(error) => Err(finish_pool_owned_failed_transaction(
			operation_label,
			tx,
			error,
			build_rollback_error,
		)
		.await),
	}
}
