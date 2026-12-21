//! One owner drives a pipelined point operation. Startup runs to completion
//! on caller abandonment. Waiting on data remains interruptible, and commit
//! is possible only after the result is validated by the storage layer.
use super::{
	OwnedTransaction, PoolInner, StatementInterruption, Tx, TxInner, Write, WriteTxStorage,
	connection::TransactionConnection, record_transaction_control, reservoir::Lease,
};
use crate::contract::constants::*;
use crate::db::{
	DatabaseError, DatabaseOperationKind, DriverError, PgRow, TransactionFailure,
	wire::{PointOperation, Request, Response, Session, Statement},
};
use std::marker::PhantomData;
use std::sync::Arc;

struct PointExchange {
	lease: Lease,
	response: Response,
}

impl PointExchange {
	async fn row(&mut self) -> Result<Option<PgRow>, DriverError> {
		let connection = self.lease.connection_mut();
		let row = self.response.next(connection).await?;
		if row.is_some() && self.response.next(connection).await?.is_some() {
			return Err(DriverError::Protocol("point query returned multiple rows"));
		}
		Ok(row)
	}
}

impl PoolInner {
	async fn start_point(
		&self,
		statement: &Statement,
		operation: PointOperation,
	) -> Result<PointExchange, DriverError> {
		let request = Request::point(
			statement,
			self.client_connection_check_interval_millis,
			operation,
		)?;
		let mut lease = self.inner.acquire().await?;
		super::control::finish(self.inner.runtime(), async move {
			let connection = lease.connection_mut();
			let mut response = connection.start(request)?;
			response.finish_point_startup(connection).await?;
			Ok(PointExchange { lease, response })
		})
		.await?
	}

	pub(crate) async fn read_point(
		&self,
		label: &'static str,
		statement: Statement,
	) -> Result<Option<PgRow>, DatabaseError> {
		let report = |error| DatabaseError::for_statement(label, &statement.sql, error);
		if let Some(observer) = &self.operation_observer {
			observer
				.record_operation(
					DatabaseOperationKind::FetchOptional,
					label,
					Some(&statement.sql),
				)
				.map_err(report)?;
		}
		// The complete point batch is a read-only observation. A stale
		// connection may fail between the nonblocking idle check and BEGIN.
		// Replace it once. Application SQL is never replayed.
		let read = async || {
			let mut exchange = self.start_point(&statement, PointOperation::Read).await?;
			let row = exchange.row().await?;
			super::control::finish(self.inner.runtime(), async move {
				let connection = exchange.lease.connection_mut();
				exchange.response.next(connection).await?;
				exchange.lease.return_to_pool();
				Ok::<_, DriverError>(row)
			})
			.await?
		};
		match read().await {
			Err(error) if error.disconnected() => read().await,
			result => result,
		}
		.map_err(report)
	}

	pub(crate) async fn write_point<R, E: TransactionFailure>(
		&self,
		label: &'static str,
		mut statement: Statement,
		validate_fn: impl AsyncFnOnce(&mut Tx<'_, Write>, Option<PgRow>) -> Result<R, E>,
	) -> Result<R, E> {
		let observer = self
			.operation_observer
			.as_ref()
			.map(|observer| observer.for_transaction(Some(label)));
		let begin_error = |driver_error| {
			E::from_database_error(
				OwnedTransaction::begin_error(DB_BEGIN_WRITE_POOL_SQL, driver_error)
					.with_operation_label(label),
			)
		};
		record_transaction_control(
			observer.as_ref(),
			DatabaseOperationKind::BeginTransaction,
			DB_BEGIN_TRANSACTION_LABEL,
			Some(DB_BEGIN_WRITE_POOL_SQL),
		)
		.map_err(begin_error)?;
		let template = statement.sql.clone();
		let fault = observer.as_ref().and_then(|observer| {
			observer.observe(DatabaseOperationKind::FetchOne, label, Some(&template))
		});
		if fault.is_some() {
			statement = Statement {
				sql: DB_TX_FAULT_ABORT_SQL.to_owned(),
				parameters: Vec::new(),
			};
		}
		let mut exchange = self
			.start_point(&statement, PointOperation::Write)
			.await
			.map_err(begin_error)?;
		let row = exchange.row().await;
		let report =
			|error| E::from_database_error(DatabaseError::for_statement(label, &template, error));
		if !matches!(
			exchange.lease.connection_mut().session(),
			Session::Active | Session::Failed
		) {
			return Err(report(
				row.err()
					.unwrap_or(DriverError::Protocol("point write lost transaction")),
			));
		}
		let interrupted_statement = Arc::new(StatementInterruption::new());
		let connection =
			TransactionConnection::new_beginning(exchange.lease, interrupted_statement.clone());
		let inner = TxInner {
			inner: OwnedTransaction::after_point(connection),
			pool: PhantomData,
			operation_observer: observer,
			admission: None,
			savepoint_owner: super::SavepointOwner::Application,
			interrupted_statement,
		};
		let mut tx = Tx {
			storage: WriteTxStorage {
				read: Tx { storage: inner },
				before_commit: Vec::new(),
			},
		};
		let result = match (fault, row) {
			(Some(fault), Err(error))
				if error
					.server_error()
					.is_some_and(|error| error.code() == SQLSTATE_DIVISION_BY_ZERO) =>
			{
				Err(report(fault.into_driver_error()))
			}
			(_, Err(error)) => Err(report(error)),
			(None, Ok(row)) => validate_fn(&mut tx, row).await,
			(Some(fault), Ok(_)) => Err(report(fault.into_driver_error())),
		};
		crate::db::finish_pool_owned_write_transaction_and_preserve_rollback_error(
			label,
			tx,
			result,
			E::from_database_error,
			E::from_rollback_failure,
		)
		.await
	}
}
