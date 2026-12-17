use crate::contract::{CLIENT_APPLICATION_NAME, LOOPBACK_HOST};
use crate::contract::{PGBOUNCER_ADMIN_DATABASE_NAME, SUPERUSER_ROLE_NAME};
use crate::error::{PgTestHarnessError, PgTestHarnessPhase};
use crate::harness::{PgTestHarnessEndpoint, PgTestHarnessPooler, PgTestHarnessRole};
use crate::{PgBouncerAdmin, PgSession};
use paranoid::db::{DatabaseTls, DriverError};
use secrecy::{ExposeSecret, SecretString};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

/// Who a connection logs in as.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Login {
	Role(PgTestHarnessRole),
	/// The cluster's superuser, which PgBouncer does not accept.
	Superuser,
}

impl Login {
	fn name(self) -> &'static str {
		match self {
			Self::Role(role) => role.name(),
			Self::Superuser => SUPERUSER_ROLE_NAME,
		}
	}
}

/// A database on one of the harness's servers and who logs in to it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ConnectionTarget<'a> {
	pub(crate) port: u16,
	pub(crate) login: Login,
	pub(crate) database: &'a str,
}

/// What the harness needs to reach its servers: their loopback ports, the passwords of its
/// logins, and the timeouts of the harness's own connections and statements.
#[derive(Clone, Debug)]
pub(crate) struct HarnessClient {
	pub(crate) harness_identity: Arc<()>,
	/// The password of every role of the harness, which the harness generated at its start.
	pub(crate) role_password: SecretString,
	/// The password of the cluster's superuser, which the harness generated at its start and
	/// which differs from the password of the roles.
	pub(crate) superuser_password: SecretString,
	pub(crate) pg_port: u16,
	/// The ports of enabled PgBouncer servers: `[Transaction, Statement]`.
	pub(crate) pgbouncer_ports: [Option<u16>; 2],
	pub(crate) connect_timeout: Duration,
	pub(crate) query_timeout: Duration,
}

impl HarnessClient {
	/// The port of an enabled PgBouncer server, or `None` when that pooler is disabled.
	pub(crate) fn pgbouncer_port(&self, pooler: PgTestHarnessPooler) -> Option<u16> {
		match pooler {
			PgTestHarnessPooler::Transaction => self.pgbouncer_ports[0],
			PgTestHarnessPooler::Statement => self.pgbouncer_ports[1],
		}
	}

	/// The port of the server behind an endpoint, or `None` when that endpoint's pooler is disabled.
	pub(crate) fn port(&self, endpoint: PgTestHarnessEndpoint) -> Option<u16> {
		match endpoint {
			PgTestHarnessEndpoint::Pg => Some(self.pg_port),
			PgTestHarnessEndpoint::PgBouncerTransaction => {
				self.pgbouncer_port(PgTestHarnessPooler::Transaction)
			}
			PgTestHarnessEndpoint::PgBouncerStatement => {
				self.pgbouncer_port(PgTestHarnessPooler::Statement)
			}
		}
	}

	fn password(&self, login: Login) -> &str {
		match login {
			Login::Role(_) => self.role_password.expose_secret(),
			Login::Superuser => self.superuser_password.expose_secret(),
		}
	}

	/// The connection URL of a target. It contains the login's password.
	pub(crate) fn connection_url(&self, target: ConnectionTarget<'_>) -> SecretString {
		SecretString::from(format!(
			"postgresql://{}:{}@{LOOPBACK_HOST}:{}/{}",
			target.login.name(),
			self.password(target.login),
			target.port,
			target.database
		))
	}

	/// Opens a connection to a database of PostgreSQL itself.
	pub(crate) async fn connect_direct(
		&self,
		role: PgTestHarnessRole,
		database: &str,
	) -> Result<PgSession, PgTestHarnessError> {
		self.connect(
			ConnectionTarget {
				port: self.pg_port,
				login: Login::Role(role),
				database,
			},
			"could not connect to PostgreSQL",
		)
		.await
	}

	/// The admin console of an enabled PgBouncer server, as the writer role.
	pub(crate) fn pgbouncer_admin_target(
		&self,
		pooler: PgTestHarnessPooler,
	) -> Option<ConnectionTarget<'static>> {
		Some(ConnectionTarget {
			port: self.pgbouncer_port(pooler)?,
			login: Login::Role(PgTestHarnessRole::Writer),
			database: PGBOUNCER_ADMIN_DATABASE_NAME,
		})
	}

	/// The superuser's target in a database of PostgreSQL itself, for the harness's own
	/// administration.
	pub(crate) fn superuser_target<'a>(&self, database: &'a str) -> ConnectionTarget<'a> {
		ConnectionTarget {
			port: self.pg_port,
			login: Login::Superuser,
			database,
		}
	}

	/// Opens a dedicated session. The driver never logs statement text.
	pub(crate) async fn connect(
		&self,
		target: ConnectionTarget<'_>,
		reason: impl Into<String>,
	) -> Result<PgSession, PgTestHarnessError> {
		self.open(
			reason,
			PgSession::connect(
				&self.connection_url(target),
				CLIENT_APPLICATION_NAME,
				&DatabaseTls::Disabled,
			),
		)
		.await
	}

	pub(crate) async fn connect_admin(
		&self,
		target: ConnectionTarget<'_>,
	) -> Result<PgBouncerAdmin, PgTestHarnessError> {
		self.open(
			"could not connect to the PgBouncer admin console",
			PgBouncerAdmin::connect(
				&self.connection_url(target),
				CLIENT_APPLICATION_NAME,
				&DatabaseTls::Disabled,
			),
		)
		.await
	}

	async fn open<T>(
		&self,
		reason: impl Into<String>,
		connection: impl Future<Output = Result<T, DriverError>>,
	) -> Result<T, PgTestHarnessError> {
		let phase = PgTestHarnessPhase::ClientConnect;
		match tokio::time::timeout(self.connect_timeout, connection).await {
			Ok(Ok(connection)) => Ok(connection),
			Ok(Err(error)) => Err(PgTestHarnessError::with_source(phase, reason, error)),
			Err(_) => Err(PgTestHarnessError::new(
				phase,
				format!("{}: the client_connect_timeout elapsed", reason.into()),
			)),
		}
	}

	/// Runs one statement of the harness's own under the query timeout.
	pub(crate) async fn run_query<T, E: Into<Box<dyn std::error::Error + Send + Sync>>>(
		&self,
		phase: PgTestHarnessPhase,
		reason: &'static str,
		query: impl Future<Output = Result<T, E>>,
	) -> Result<T, PgTestHarnessError> {
		match tokio::time::timeout(self.query_timeout, query).await {
			Ok(Ok(value)) => Ok(value),
			Ok(Err(error)) => Err(PgTestHarnessError::with_source(phase, reason, error)),
			Err(_) => Err(PgTestHarnessError::new(
				phase,
				format!("{reason}: the client_query_timeout elapsed"),
			)),
		}
	}

	/// Closes a connection that the harness opened under `client_connect_timeout`. If both the
	/// work and closure fail, the work error includes the closure failure in its cleanup failures.
	pub(crate) async fn close<T>(
		&self,
		close: impl Future<Output = Result<(), DriverError>>,
		outcome: Result<T, PgTestHarnessError>,
	) -> Result<T, PgTestHarnessError> {
		let closed = match tokio::time::timeout(self.connect_timeout, close).await {
			Ok(Ok(())) => Ok(()),
			Ok(Err(error)) => Err(PgTestHarnessError::with_source(
				PgTestHarnessPhase::ClientClose,
				"could not close a harness connection",
				error,
			)),
			Err(_) => Err(PgTestHarnessError::new(
				PgTestHarnessPhase::ClientClose,
				"could not close a harness connection: the client_connect_timeout elapsed",
			)),
		};
		match (outcome, closed) {
			(Ok(value), Ok(())) => Ok(value),
			(Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
			(Err(error), Err(close_error)) => Err(error.with_cleanup_failures(vec![close_error])),
		}
	}
}
