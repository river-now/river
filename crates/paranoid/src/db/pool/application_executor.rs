//! `sqlx::Executor` support for owned Paranoid transactions (`&mut Tx<'_, M>`).

use super::connection::{TransactionConnection, should_note_statement_failure};
use super::statement_state::{
	InterruptedStatementDiscardError, StatementFailureTracker, StatementInterruptionGuard,
	StatementInterruptionMarker,
};
use super::{AccessMode, DatabaseOperationKind, DatabaseOperationObserver, Tx};
use crate::contract::constants::{
	DB_EXECUTOR_DESCRIBE_LABEL, DB_EXECUTOR_EXECUTE_LABEL, DB_EXECUTOR_EXECUTE_MANY_LABEL,
	DB_EXECUTOR_FETCH_ALL_LABEL, DB_EXECUTOR_FETCH_LABEL, DB_EXECUTOR_FETCH_MANY_LABEL,
	DB_EXECUTOR_FETCH_ONE_LABEL, DB_EXECUTOR_FETCH_OPTIONAL_LABEL, DB_EXECUTOR_PREPARE_LABEL,
};
use crate::db::operation_observer::OperationFaultError;
use futures_core::future::BoxFuture;
use futures_core::stream::BoxStream;
use futures_util::{StreamExt, TryStreamExt, stream};
use sqlx::postgres::{PgQueryResult, PgRow, PgStatement, PgTypeInfo};
use sqlx::{Database, Describe, Either, Execute, Executor, Postgres, SqlStr};
use std::pin::Pin;
use std::task::{Context, Poll};

/// Owns the query fields because SQLx consumes a query when extracting its SQL text.
struct ApplicationStatement {
	sql: SqlStr,
	prepared: Option<PgStatement>,
	arguments: Result<Option<<Postgres as Database>::Arguments>, sqlx::error::BoxDynError>,
	persistent: bool,
}

impl ApplicationStatement {
	fn new<'q>(mut query: impl Execute<'q, Postgres>) -> Self {
		Self {
			prepared: query.statement().cloned(),
			persistent: query.persistent(),
			arguments: query.take_arguments(),
			sql: query.sql(),
		}
	}
}

impl Execute<'_, Postgres> for ApplicationStatement {
	fn sql(self) -> SqlStr {
		self.sql
	}
	fn statement(&self) -> Option<&PgStatement> {
		self.prepared.as_ref()
	}
	fn take_arguments(
		&mut self,
	) -> Result<Option<<Postgres as Database>::Arguments>, sqlx::error::BoxDynError> {
		std::mem::replace(&mut self.arguments, Ok(None))
	}
	fn persistent(&self) -> bool {
		self.persistent
	}
}

#[derive(Debug, thiserror::Error)]
#[error("an owned transaction runs queries from SQL text, not from a prepared statement handle")]
struct PreparedStatementHandleError;

#[derive(Debug)]
enum TransactionExecutorState<'a> {
	Ready {
		connection: &'a mut TransactionConnection,
		interruption: StatementInterruptionMarker,
	},
	InterruptedStatement,
}

impl<'a> TransactionExecutorState<'a> {
	fn expect_ready(self) -> (&'a mut TransactionConnection, StatementInterruptionGuard) {
		match self {
			Self::Ready {
				connection,
				interruption,
			} => (connection, interruption.arm()),
			Self::InterruptedStatement => {
				unreachable!("check_and_observe rejects interrupted transactions before execution")
			}
		}
	}
}

#[derive(Debug)]
struct TransactionApplicationExecutor<'a> {
	admission: &'a mut super::Admission,
	state: TransactionExecutorState<'a>,
	observer: Option<DatabaseOperationObserver>,
}

impl<M: AccessMode> Tx<'_, M> {
	fn application_executor(&mut self) -> TransactionApplicationExecutor<'_> {
		let tx_inner = self.tx_inner_mut();
		let state = if tx_inner.statement_was_interrupted() {
			TransactionExecutorState::InterruptedStatement
		} else {
			let interruption = tx_inner.statement_interruption_marker();
			TransactionExecutorState::Ready {
				connection: tx_inner.inner.connection_mut(),
				interruption,
			}
		};
		TransactionApplicationExecutor {
			admission: &mut tx_inner.admission,
			state,
			observer: tx_inner.operation_observer.clone(),
		}
	}
}

fn executor_operation_label(kind: DatabaseOperationKind) -> &'static str {
	match kind {
		DatabaseOperationKind::Execute => DB_EXECUTOR_EXECUTE_LABEL,
		DatabaseOperationKind::ExecuteMany => DB_EXECUTOR_EXECUTE_MANY_LABEL,
		DatabaseOperationKind::Fetch => DB_EXECUTOR_FETCH_LABEL,
		DatabaseOperationKind::FetchMany => DB_EXECUTOR_FETCH_MANY_LABEL,
		DatabaseOperationKind::FetchAll => DB_EXECUTOR_FETCH_ALL_LABEL,
		DatabaseOperationKind::FetchOne => DB_EXECUTOR_FETCH_ONE_LABEL,
		DatabaseOperationKind::FetchOptional => DB_EXECUTOR_FETCH_OPTIONAL_LABEL,
		DatabaseOperationKind::Prepare => DB_EXECUTOR_PREPARE_LABEL,
		DatabaseOperationKind::Describe => DB_EXECUTOR_DESCRIBE_LABEL,
		_ => unreachable!("application executors do not control transaction lifetimes"),
	}
}

impl TransactionApplicationExecutor<'_> {
	fn check_and_observe(
		&mut self,
		kind: DatabaseOperationKind,
		sql: &str,
	) -> Result<Option<OperationFaultError>, sqlx::Error> {
		if matches!(self.state, TransactionExecutorState::InterruptedStatement) {
			return Err(sqlx::Error::Configuration(Box::new(
				InterruptedStatementDiscardError,
			)));
		}
		if super::super::transaction_sql::check_transaction_lifetime(sql)
			.map_err(|error| sqlx::Error::Configuration(Box::new(error)))?
			== super::super::transaction_sql::LockEffect::MayRelease
		{
			*self.admission = None;
		}
		let fault = self
			.observer
			.as_ref()
			.and_then(|observer| observer.observe(kind, executor_operation_label(kind), Some(sql)));
		Ok(fault)
	}

	fn prepare_query<'q>(
		&mut self,
		query: impl Execute<'q, Postgres>,
		kind: DatabaseOperationKind,
	) -> Result<(ApplicationStatement, Option<OperationFaultError>), sqlx::Error> {
		let mut query = ApplicationStatement::new(query);
		if query.prepared.is_some() {
			return Err(sqlx::Error::Configuration(Box::new(
				PreparedStatementHandleError,
			)));
		}
		// An unnamed statement cannot outlive the transaction or collide with another
		// client's named statement when a pooler reassigns the server connection.
		query.persistent = false;
		let fault = self.check_and_observe(kind, query.sql.as_str())?;
		Ok((query, fault))
	}
}

/// Yields the error of a fault-injected statement after aborting the PostgreSQL transaction,
/// disarming the interruption guard once the abort statement completes.
struct FailedStatementStream<'e, T> {
	state: FailedStatementStreamState<'e>,
	_item: std::marker::PhantomData<fn() -> T>,
}

enum FailedStatementStreamState<'e> {
	Pending(BoxFuture<'e, sqlx::Error>),
	Exhausted,
}

impl<T> futures_core::Stream for FailedStatementStream<'_, T> {
	type Item = Result<T, sqlx::Error>;

	fn poll_next(self: Pin<&mut Self>, ctx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
		let this = self.get_mut();
		let FailedStatementStreamState::Pending(failure) = &mut this.state else {
			return Poll::Ready(None);
		};
		let error = std::task::ready!(failure.as_mut().poll(ctx));
		this.state = FailedStatementStreamState::Exhausted;
		Poll::Ready(Some(Err(error)))
	}
}

/// Streams rows/results from a transaction connection, noting server/transport failures and
/// holding a [`StatementInterruptionGuard`] until the stream terminates (`None` or `Err`).
struct TransactionExecutorStream<'e, T> {
	statement_failed: &'e StatementFailureTracker,
	interruption: StatementInterruptionGuard,
	stream: BoxStream<'e, Result<T, sqlx::Error>>,
}

impl<T> futures_core::Stream for TransactionExecutorStream<'_, T> {
	type Item = Result<T, sqlx::Error>;

	fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
		let poll = self.stream.as_mut().poll_next(cx);
		match &poll {
			Poll::Ready(None) => {
				self.interruption.complete();
			}
			Poll::Ready(Some(Err(error))) => {
				if should_note_statement_failure(error) {
					self.statement_failed.note_failure();
				}
				if super::statement_error_preserves_transaction_connection(error) {
					self.interruption.complete();
				} else {
					self.interruption.mark_interrupted();
				}
			}
			Poll::Pending | Poll::Ready(Some(Ok(_))) => {}
		}
		poll
	}
}

// Override each query method so SQLx's default delegation does not change its observed kind.
macro_rules! observed_query_future {
	($method:ident, $kind:ident, $output:ty) => {
		fn $method<'e, 'q: 'e, E>(mut self, query: E) -> BoxFuture<'e, Result<$output, sqlx::Error>>
		where
			'c: 'e,
			E: 'q + Execute<'q, Postgres>,
		{
			Box::pin(async move {
				let (query, fault) = self.prepare_query(query, DatabaseOperationKind::$kind)?;
				let (connection, mut interruption) = self.state.expect_ready();
				let result = match fault {
					Some(fault) => Err(connection.fail_statement(fault).await),
					None => {
						let (pg_conn, statement_failed) =
							connection.connection_and_failure_tracker();
						let result = pg_conn.$method(query).await;
						if let Err(error) = &result
							&& should_note_statement_failure(error)
						{
							statement_failed.note_failure();
						}
						result
					}
				};
				if result
					.as_ref()
					.err()
					.is_none_or(super::statement_error_preserves_transaction_connection)
				{
					interruption.complete();
				} else {
					interruption.mark_interrupted();
				}
				result
			})
		}
	};
}

macro_rules! observed_query_stream {
	($method:ident, $kind:ident, $output:ty) => {
		fn $method<'e, 'q: 'e, E>(mut self, query: E) -> BoxStream<'e, Result<$output, sqlx::Error>>
		where
			'c: 'e,
			E: 'q + Execute<'q, Postgres>,
		{
			stream::once(async move {
				let (query, fault) = self.prepare_query(query, DatabaseOperationKind::$kind)?;
				let (connection, mut interruption) = self.state.expect_ready();
				let stream: BoxStream<'e, Result<$output, sqlx::Error>> = match fault {
					Some(fault) => FailedStatementStream {
						state: FailedStatementStreamState::Pending(Box::pin(async move {
							let error = connection.fail_statement(fault).await;
							interruption.complete();
							error
						})),
						_item: std::marker::PhantomData,
					}
					.boxed(),
					None => {
						let (pg_conn, statement_failed) =
							connection.connection_and_failure_tracker();
						TransactionExecutorStream {
							statement_failed,
							interruption,
							stream: pg_conn.$method(query),
						}
						.boxed()
					}
				};
				Ok::<_, sqlx::Error>(stream)
			})
			.try_flatten()
			.boxed()
		}
	};
}

impl<'c> Executor<'c> for TransactionApplicationExecutor<'c> {
	type Database = Postgres;
	observed_query_future!(execute, Execute, PgQueryResult);
	observed_query_future!(fetch_all, FetchAll, Vec<PgRow>);
	observed_query_future!(fetch_one, FetchOne, PgRow);
	observed_query_future!(fetch_optional, FetchOptional, Option<PgRow>);
	observed_query_stream!(execute_many, ExecuteMany, PgQueryResult);
	observed_query_stream!(fetch, Fetch, PgRow);
	observed_query_stream!(fetch_many, FetchMany, Either<PgQueryResult, PgRow>);

	fn prepare_with<'e>(
		mut self,
		sql: SqlStr,
		parameters: &'e [PgTypeInfo],
	) -> BoxFuture<'e, Result<PgStatement, sqlx::Error>>
	where
		'c: 'e,
	{
		Box::pin(async move {
			let fault = self.check_and_observe(DatabaseOperationKind::Prepare, sql.as_str())?;
			let (connection, mut interruption) = self.state.expect_ready();
			let result = match fault {
				Some(fault) => Err(connection.fail_statement(fault).await),
				None => {
					let (pg_conn, statement_failed) = connection.connection_and_failure_tracker();
					let result = pg_conn.prepare_with(sql, parameters).await;
					if let Err(error) = &result
						&& should_note_statement_failure(error)
					{
						statement_failed.note_failure();
					}
					result
				}
			};
			if result
				.as_ref()
				.err()
				.is_none_or(super::statement_error_preserves_transaction_connection)
			{
				interruption.complete();
			} else {
				interruption.mark_interrupted();
			}
			result
		})
	}

	fn describe<'e>(mut self, sql: SqlStr) -> BoxFuture<'e, Result<Describe<Postgres>, sqlx::Error>>
	where
		'c: 'e,
	{
		Box::pin(async move {
			let fault = self.check_and_observe(DatabaseOperationKind::Describe, sql.as_str())?;
			let (connection, mut interruption) = self.state.expect_ready();
			let result = match fault {
				Some(fault) => Err(connection.fail_statement(fault).await),
				None => {
					let (pg_conn, statement_failed) = connection.connection_and_failure_tracker();
					let result = pg_conn.describe(sql).await;
					if let Err(error) = &result
						&& should_note_statement_failure(error)
					{
						statement_failed.note_failure();
					}
					result
				}
			};
			let preserves_connection = result.as_ref().err().is_none_or(|error| {
				super::statement_error_preserves_transaction_connection(error)
					|| matches!(
						error,
						sqlx::Error::Protocol(message)
							if message.starts_with("cannot EXPLAIN unnamed statement:")
					)
			});
			if preserves_connection {
				interruption.complete();
			} else {
				interruption.mark_interrupted();
			}
			result
		})
	}
}

// Forward the complete Executor API, including methods with SQLx defaults, so observed kinds match
// the exact method called on `&mut Tx<'_, M>`.
macro_rules! forward_query_future {
	($method:ident, $output:ty) => {
		fn $method<'e, 'q: 'e, E>(self, query: E) -> BoxFuture<'e, Result<$output, sqlx::Error>>
		where
			'c: 'e,
			E: 'q + Execute<'q, Postgres>,
		{
			self.application_executor().$method(query)
		}
	};
}

macro_rules! forward_query_stream {
	($method:ident, $output:ty) => {
		fn $method<'e, 'q: 'e, E>(self, query: E) -> BoxStream<'e, Result<$output, sqlx::Error>>
		where
			'c: 'e,
			E: 'q + Execute<'q, Postgres>,
		{
			self.application_executor().$method(query)
		}
	};
}

impl<'c, M: AccessMode> Executor<'c> for &'c mut Tx<'_, M> {
	type Database = Postgres;
	forward_query_future!(execute, PgQueryResult);
	forward_query_future!(fetch_all, Vec<PgRow>);
	forward_query_future!(fetch_one, PgRow);
	forward_query_future!(fetch_optional, Option<PgRow>);
	forward_query_stream!(execute_many, PgQueryResult);
	forward_query_stream!(fetch, PgRow);
	forward_query_stream!(fetch_many, Either<PgQueryResult, PgRow>);

	fn prepare_with<'e>(
		self,
		sql: SqlStr,
		parameters: &'e [PgTypeInfo],
	) -> BoxFuture<'e, Result<PgStatement, sqlx::Error>>
	where
		'c: 'e,
	{
		self.application_executor().prepare_with(sql, parameters)
	}

	fn describe<'e>(self, sql: SqlStr) -> BoxFuture<'e, Result<Describe<Postgres>, sqlx::Error>>
	where
		'c: 'e,
	{
		self.application_executor().describe(sql)
	}
}
