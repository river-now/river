use super::{
	PgSession, PoolInner, SavepointOwner, StatementInterruptionGuard, TxInner,
	connection::TransactionConnection, reservoir::Lease,
};
use crate::contract::constants::*;
use crate::db::{
	DatabaseOperationKind as Kind, DriverError, PgQueryResult, PgRow,
	transaction_sql::{self, Batch, LockEffect, SqlScope},
	wire::{Connection, Request, Response, Session, Statement},
};

fn label(kind: Kind) -> &'static str {
	match kind {
		Kind::Execute => DB_EXECUTOR_EXECUTE_LABEL,
		Kind::Fetch => DB_EXECUTOR_FETCH_LABEL,
		Kind::FetchAll => DB_EXECUTOR_FETCH_ALL_LABEL,
		Kind::FetchOne => DB_EXECUTOR_FETCH_ONE_LABEL,
		Kind::FetchOptional => DB_EXECUTOR_FETCH_OPTIONAL_LABEL,
		_ => unreachable!("a query operation"),
	}
}

fn application_request(
	statement: Statement,
	scope: SqlScope,
) -> Result<(Request, LockEffect, Batch), DriverError> {
	let (effect, parts, batch) = transaction_sql::inspect_for(&statement.sql, scope)
		.map_err(|error| DriverError::Configuration(Box::new(error)))?;
	Ok((Request::query(&statement, &parts)?, effect, batch))
}

impl PoolInner {
	pub(in crate::db) async fn start(
		&self,
		kind: Kind,
		template: &str,
		statement: Statement,
	) -> Result<QueryStream<'static>, DriverError> {
		let (request, _, _) = application_request(statement, SqlScope::Pooled)?;
		if let Some(observer) = &self.operation_observer {
			observer.record_operation(kind, label(kind), Some(template))?;
		}
		QueryStream::pooled(self.inner.acquire().await?, request)
	}
}

impl TxInner<'_> {
	pub(in crate::db) async fn start_application(
		&mut self,
		kind: Kind,
		template: &str,
		statement: Statement,
		scope: SqlScope,
	) -> Result<QueryStream<'_>, DriverError> {
		let scope = if self.savepoint_owner == SavepointOwner::Paranoid {
			SqlScope::Managed
		} else {
			scope
		};
		let (request, effect, batch) = application_request(statement, scope)?;
		if self.savepoint_owner == SavepointOwner::Paranoid && batch != Batch::Work {
			return Err(DriverError::ManagedSavepoint);
		}
		if effect == LockEffect::MayRelease {
			self.admission = None;
		}
		self.start_statement(kind, label(kind), template, request, batch)
			.await
	}

	pub(super) async fn start_statement(
		&mut self,
		kind: Kind,
		label: &'static str,
		template: &str,
		request: Request,
		batch: Batch,
	) -> Result<QueryStream<'_>, DriverError> {
		self.inner.connection_mut().check_ready_for_statement()?;
		let mut guard = self.track_statement_interruption();
		if let Some(fault) = self
			.operation_observer
			.as_ref()
			.and_then(|observer| observer.observe(kind, label, Some(template)))
		{
			let tx = self.inner.connection_mut();
			let failure = tx.fail_statement(fault).await;
			if tx.connection_mut().session() == Session::Failed {
				guard.complete();
			}
			return Err(failure);
		}
		if batch == Batch::Savepoints {
			let result = self.inner.savepoint(request).await?;
			let transaction = self.inner.connection_mut();
			match transaction.connection_mut().session() {
				Session::Active => guard.complete(),
				Session::Failed => {
					transaction.note_statement_failure();
					guard.complete();
				}
				_ => {}
			}
			return Ok(QueryStream {
				owner: Owner::Transaction { transaction, guard },
				connection: None,
				response: result?,
			});
		}
		let transaction = self.inner.connection_mut();
		let connection = transaction
			.lease_mut()
			.connection
			.take()
			.expect("confirmed transaction");
		QueryStream::new(
			Owner::Transaction { transaction, guard },
			connection,
			request,
		)
	}
}

enum Owner<'a> {
	Pool(Lease),
	Dedicated(&'a mut PgSession),
	Transaction {
		transaction: &'a mut TransactionConnection,
		guard: StatementInterruptionGuard,
	},
}

pub(in crate::db) struct Collected {
	pub(in crate::db) rows: Vec<PgRow>,
	pub(in crate::db) result: PgQueryResult,
}

/// Owns the socket until the complete exchange has been checked. An abandoned
/// operation closes it immediately even if its caller keeps the transaction.
pub struct QueryStream<'a> {
	owner: Owner<'a>,
	connection: Option<Connection>,
	response: Response,
}

impl<'a> QueryStream<'a> {
	pub(in crate::db) fn dedicated(
		session: &'a mut PgSession,
		statement: Statement,
	) -> Result<Self, DriverError> {
		let (request, _, _) = application_request(statement, SqlScope::Dedicated)?;
		let connection = session.take()?;
		Self::new(Owner::Dedicated(session), connection, request)
	}

	pub(super) fn pooled(mut lease: Lease, request: Request) -> Result<Self, DriverError> {
		let connection = lease.connection.take().expect("checked out");
		Self::new(Owner::Pool(lease), connection, request)
	}

	fn new(
		owner: Owner<'a>,
		mut connection: Connection,
		request: Request,
	) -> Result<Self, DriverError> {
		let response = connection.start(request)?;
		Ok(Self {
			owner,
			connection: Some(connection),
			response,
		})
	}

	pub(in crate::db) async fn next(&mut self) -> Result<Option<PgRow>, DriverError> {
		let Some(connection) = &mut self.connection else {
			return Ok(None);
		};
		let result = self.response.next(connection).await;
		if !matches!(result, Ok(Some(_))) {
			let connection = self.connection.take().expect("active exchange");
			match &mut self.owner {
				Owner::Dedicated(session) => {
					if connection.session() != Session::Idle {
						return result
							.map_err(|error| DriverError::UncertainStatement(Box::new(error)));
					}
					session.restore(connection);
				}
				Owner::Pool(lease) => {
					if connection.session() == Session::Unconfirmed {
						return result
							.map_err(|error| DriverError::UncertainStatement(Box::new(error)));
					}
					lease.connection = Some(connection);
					lease.return_to_pool();
				}
				Owner::Transaction { transaction, guard } => {
					if matches!(connection.session(), Session::Active | Session::Failed) {
						if connection.session() == Session::Failed {
							transaction.note_statement_failure();
						}
						transaction.lease_mut().connection = Some(connection);
						guard.complete();
					}
				}
			}
		}
		result
	}

	pub(in crate::db) async fn collect(mut self, kind: Kind) -> Result<Collected, DriverError> {
		let mut rows = Vec::new();
		while let Some(row) = self.next().await? {
			if kind == Kind::FetchAll
				|| (rows.is_empty() && matches!(kind, Kind::FetchOne | Kind::FetchOptional))
			{
				rows.push(row);
			}
		}
		Ok(Collected {
			rows,
			result: self.response.result,
		})
	}
}
