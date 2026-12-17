//! Dedicated harness connections have no pool or reconnect path. An operation
//! takes the socket and only gives it back at an idle synchronization boundary.
use super::{DatabaseTls, config::connection_options};
use crate::contract::constants::*;
use crate::db::{
	DriverError, PgRow,
	wire::{Connection, ConsoleCommand, Request, Session},
};
use secrecy::SecretString;
use std::collections::BTreeMap;

enum Dedicated {
	Ready(Connection),
	Discarded,
}

/// One direct PostgreSQL session for test setup or inspection.
///
/// Pass a mutable borrow to a [portable query](crate::db::portable_query).
/// Session settings persist until close. An abandoned query, including an
/// unfinished stream, closes the socket. No statement is replayed, and this
/// handle never reconnects or joins a pool.
pub struct PgSession(Dedicated);

impl PgSession {
	/// Opens one direct PostgreSQL session with the supplied identity.
	/// Use a direct endpoint. A pooler cannot guarantee session affinity.
	pub async fn connect(
		database_url: &SecretString,
		application_name: &str,
		tls: &DatabaseTls,
	) -> Result<Self, DriverError> {
		let options = connection_options(database_url, application_name, tls)
			.map_err(|error| DriverError::Configuration(Box::new(error)))?;
		Ok(Self(Dedicated::Ready(options.connect().await?)))
	}

	pub(super) fn take(&mut self) -> Result<Connection, DriverError> {
		match std::mem::replace(&mut self.0, Dedicated::Discarded) {
			Dedicated::Ready(connection) => Ok(connection),
			Dedicated::Discarded => Err(DriverError::SessionDiscarded),
		}
	}

	pub(super) fn restore(&mut self, connection: Connection) {
		debug_assert_eq!(connection.session(), Session::Idle);
		self.0 = Dedicated::Ready(connection);
	}

	/// Sends Terminate on a live connection. Discarded sessions are already closed.
	pub async fn close(self) -> Result<(), DriverError> {
		match self.0 {
			Dedicated::Ready(connection) => connection.terminate().await,
			Dedicated::Discarded => Ok(()),
		}
	}
}

/// A PgBouncer administration session. The console supports a fixed set of
/// simple-protocol exchanges. An interrupted exchange discards the connection.
pub struct PgBouncerAdmin(PgSession);

impl PgBouncerAdmin {
	/// Opens the PgBouncer administration database.
	pub async fn connect(
		database_url: &SecretString,
		application_name: &str,
		tls: &DatabaseTls,
	) -> Result<Self, DriverError> {
		let options = connection_options(database_url, application_name, tls)
			.map_err(|error| DriverError::Configuration(Box::new(error)))?;
		if options.database != PGBOUNCER_ADMIN_DATABASE_NAME {
			return Err(DriverError::Configuration(
				"expected PgBouncer administration database".into(),
			));
		}
		Ok(Self(PgSession(Dedicated::Ready(options.connect().await?))))
	}

	async fn query(&mut self, command: ConsoleCommand) -> Result<Vec<PgRow>, DriverError> {
		let request = Request::console(command)?;
		let mut connection = self.0.take()?;
		let mut response = connection.start(request)?;
		let mut rows = Vec::new();
		let result = async {
			while let Some(row) = response.next(&mut connection).await? {
				if rows.len() >= command.max_rows() {
					return Err(DriverError::Protocol("too many PgBouncer console rows"));
				}
				rows.push(row);
			}
			Ok(rows)
		}
		.await;
		if connection.session() == Session::Idle {
			self.0.restore(connection);
		} else if matches!(command, ConsoleCommand::Reconnect) {
			return result.map_err(|cause| DriverError::UncertainStatement(Box::new(cause)));
		}
		result
	}

	/// Returns the version banner from SHOW VERSION.
	pub async fn version(&mut self) -> Result<String, DriverError> {
		let rows = self.query(ConsoleCommand::Version).await?;
		let [version] = rows.as_slice() else {
			return Err(DriverError::Protocol("missing PgBouncer version"));
		};
		version.try_get(PGBOUNCER_SHOW_VERSION_COLUMN_VERSION)
	}

	/// Returns every configuration key. A null value from SHOW CONFIG remains `None`.
	pub async fn settings(&mut self) -> Result<BTreeMap<String, Option<String>>, DriverError> {
		let mut settings = BTreeMap::new();
		for row in self.query(ConsoleCommand::Settings).await? {
			let key = row.try_get(PGBOUNCER_SHOW_CONFIG_COLUMN_KEY)?;
			let value = row.try_get(PGBOUNCER_SHOW_CONFIG_COLUMN_VALUE)?;
			if settings.insert(key, value).is_some() {
				return Err(DriverError::Protocol("duplicate PgBouncer setting"));
			}
		}
		Ok(settings)
	}

	/// Asks PgBouncer to replace server connections across all its databases.
	/// A lost reply may mean the command ran. The driver never retries it.
	pub async fn reconnect(&mut self) -> Result<(), DriverError> {
		self.query(ConsoleCommand::Reconnect).await.map(|_| ())
	}

	/// Closes this console session.
	pub async fn close(self) -> Result<(), DriverError> {
		self.0.close().await
	}
}
