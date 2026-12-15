use crate::client::{
	ConnectionTarget, HarnessClient, Login, PGOPTIONS_REJECTION, is_pgoptions_set,
};
use crate::config::{ParsedConfig, ParsedPgBouncerConfig, ParsedPoolers, PgTestHarnessConfig};
use crate::containers::{
	ContainerCleanup, ContainerLifecycle, ContainerRemoval, ContainerRuntime, ContainerStartup,
	Deadline, HarnessContainers, PgBouncerPorts, RECORDED_CREATION_SETTLE_BUDGET, container_name,
	ensure_image, remove_container, remove_uncertain_container_by_name, start_pg, start_pgbouncer,
	until,
};
use crate::contract::{
	DATABASE_NAME, LOOPBACK_HOST, PASSWORD_RANDOM_BYTES, PGBOUNCER_CONFIG_KEY_DEFAULT_POOL_SIZE,
	PGBOUNCER_CONFIG_KEY_MAX_CLIENT_CONN, PGBOUNCER_CONFIG_KEY_MAX_PREPARED_STATEMENTS,
	PGBOUNCER_CONFIG_KEY_POOL_MODE, PGBOUNCER_SHOW_CONFIG_COLUMN_KEY,
	PGBOUNCER_SHOW_CONFIG_COLUMN_VALUE, PGBOUNCER_SHOW_CONFIG_SQL,
	PGBOUNCER_SHOW_VERSION_COLUMN_VERSION, PGBOUNCER_SHOW_VERSION_SQL, READ_ONLY_ROLE_NAME,
	STATEMENT_TIMEOUT_ROLE_NAME, SUBJECT_TO_ROW_SECURITY_ROLE_NAME, UNLOGGED_SESSION_SQL,
	WRITER_ROLE_NAME, create_role_provisioning_sql,
};
use crate::database::PgTestHarnessDatabase;
use crate::error::{PgTestHarnessError, PgTestHarnessPhase, PgTestHarnessShutdownError};
use crate::port::{
	CreationTarget, HarnessRecord, IdentifierPorts, PortReservation, RecordedContainer,
	RecordedContainers, UnheldReservation, create_harness_identifier,
};
use bollard::Docker;
use paranoid::db::{DatabaseTls, PgIdentifier, PoolConfig};
use paranoid::sqlx::postgres::PgRow;
use paranoid::sqlx::{AssertSqlSafe, PgConnection, Row, raw_sql};
use primitives_rs::encoding::binary_to_text::ByteEncoding;
use primitives_rs::random::secure_bytes::generate_random_byte_array;
use secrecy::{ExposeSecret, SecretString};
use std::sync::Arc;
use std::time::Duration;

/// A server that the harness exposes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PgTestHarnessEndpoint {
	/// PostgreSQL itself, with no pooler.
	Pg,
	/// PgBouncer in transaction pooling.
	PgBouncerTransaction,
	/// PgBouncer in statement pooling.
	PgBouncerStatement,
}

/// One of the harness's two PgBouncer servers, by its pooling mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PgTestHarnessPooler {
	/// The PgBouncer in transaction pooling.
	Transaction,
	/// The PgBouncer in statement pooling.
	Statement,
}

impl PgTestHarnessPooler {
	/// The value of PgBouncer's `pool_mode` setting.
	pub(crate) fn pool_mode(self) -> &'static str {
		match self {
			Self::Transaction => crate::contract::PGBOUNCER_TRANSACTION_POOL_MODE,
			Self::Statement => crate::contract::PGBOUNCER_STATEMENT_POOL_MODE,
		}
	}
}

/// A database role that the harness provisions. Every role of one harness has the same
/// password, which the harness generates at its start and which the connection URLs contain.
/// No role is a superuser.
///
/// A scenario role has no privileges on relations. A test grants the privileges that its
/// scenario needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PgTestHarnessRole {
	/// The owner role, named `test`: the owner of the database `test` and of every database
	/// that [`PgTestHarnessDatabase::create`] makes, and the admin of each PgBouncer. Its role
	/// attributes are `LOGIN`, `CREATEROLE`, and `BYPASSRLS`. It creates the three scenario
	/// roles, so it can change their settings also in PostgreSQL 16 and later, where a role
	/// with `CREATEROLE` changes only the roles that it administers.
	Writer,
	/// A login role that is subject to row security.
	SubjectToRowSecurity,
	/// A login role with transactions that are read-only by default.
	ReadOnly,
	/// A login role with a statement timeout, from
	/// [`statement_timeout`](PgTestHarnessConfig::statement_timeout).
	StatementTimeout,
}

impl PgTestHarnessRole {
	/// The role's name in the database.
	pub fn name(self) -> &'static str {
		match self {
			Self::Writer => WRITER_ROLE_NAME,
			Self::SubjectToRowSecurity => SUBJECT_TO_ROW_SECURITY_ROLE_NAME,
			Self::ReadOnly => READ_ONLY_ROLE_NAME,
			Self::StatementTimeout => STATEMENT_TIMEOUT_ROLE_NAME,
		}
	}
}

/// The pool settings that the harness does not choose, for
/// [`PgTestHarness::pool_config`]. These are the application's own settings.
#[derive(Clone, Debug)]
pub struct PgTestHarnessPoolSettings {
	/// See [`PoolConfig::application_name`].
	pub application_name: String,
	/// See [`PoolConfig::max_connections`].
	pub max_connections: u32,
	/// See [`PoolConfig::min_connections`].
	pub min_connections: u32,
	/// See [`PoolConfig::acquire_timeout`].
	pub acquire_timeout: Duration,
	/// See [`PoolConfig::idle_timeout`].
	pub idle_timeout: Option<Duration>,
	/// See [`PoolConfig::max_lifetime`].
	pub max_lifetime: Option<Duration>,
	/// See [`PoolConfig::client_connection_check_interval`].
	pub client_connection_check_interval: Duration,
}

/// The pool configuration of the harness for a URL, with TLS disabled.
pub(crate) fn create_pool_config(
	database_url: SecretString,
	settings: PgTestHarnessPoolSettings,
) -> PoolConfig {
	PoolConfig {
		database_url,
		tls: DatabaseTls::Disabled,
		application_name: settings.application_name,
		max_connections: settings.max_connections,
		min_connections: settings.min_connections,
		acquire_timeout: settings.acquire_timeout,
		idle_timeout: settings.idle_timeout,
		max_lifetime: settings.max_lifetime,
		client_connection_check_interval: settings.client_connection_check_interval,
	}
}

/// A running PostgreSQL container and any PgBouncer containers that the configuration enables.
///
/// Each PgBouncer forwards a connection to the PostgreSQL database that the connection names,
/// so the harness's own database, `test`, and every database that
/// [`PgTestHarnessDatabase::create`] makes are reachable on every endpoint under their own
/// names. The containers share the host's network and listen on loopback ports.
///
/// The cluster's bootstrap superuser, `paranoid_superuser`, has a password of its own, which
/// differs from the password of the harness's roles, and serves the harness's own
/// administration: it provisions the roles and creates and removes databases. The only URL for
/// it is [`PgTestHarnessDatabase::superuser_connection_url`], for test setup that only a
/// superuser can perform, and PgBouncer does not accept it. The harness copies the superuser's
/// password into the PostgreSQL container as a file and the role password into each PgBouncer
/// container as a file, so neither password is in a container's environment or in a request
/// body that the runtime client logs.
///
/// Call [`shutdown`](Self::shutdown) to stop and remove the containers and learn about any
/// failure within the configured cleanup budget. Dropping the harness starts bounded container
/// removal within [`cleanup_timeout`](PgTestHarnessConfig::cleanup_timeout) on a separate thread
/// with an async runtime of its own without blocking the caller, so container removal also runs
/// when the async runtime where the harness ran is unwinding or has ended, as the runtime of a
/// `#[tokio::test]` does when its test returns or panics.
///
/// Containers can remain while background cleanup after drop is still running, when cleanup on
/// drop fails or exceeds `cleanup_timeout`, after a shutdown that could not remove a container,
/// and when the test process ends without running destructors or before the cleanup thread
/// finishes, for example after a kill signal, an abort, or a call to `std::process::exit`.
/// The harness installs no signal handler and runs no separate cleanup process.
/// In each of these cases all port reservations stay in the system's temporary
/// directory. The PostgreSQL reservation names the harness and records which of its containers
/// can exist, and the PgBouncer reservations refer to it. The ports stay reserved. The next
/// harness that starts removes the containers that the file names and then the file, before it
/// starts its own containers. It does so only when all of these hold:
///
/// - No live process holds the file locked. A harness holds the lock from its start until its
///   shutdown or the end of the removal that its drop started, and the operating system
///   releases the lock when the process ends. A process that the test process started with
///   `fork` and without `exec` holds the lock too, for as long as it lives.
/// - The starting harness runs on Unix, shares the temporary directory, and runs as the user
///   who owns the file.
/// - Both harnesses reach the container runtime at the same address; see
///   [`PgTestHarnessConfig`] for how the harness finds the address.
/// - The runtime removes the containers. When it does not, the file stays, and the next
///   harness that starts tries again.
///
/// A create request that the harness sent without receiving an answer, for example because the
/// startup deadline elapsed or the start was cancelled, leaves the creation uncertain: the
/// runtime can still create the container. The harness's own cleanup removes such a container
/// by its name when the runtime has one, and otherwise leaves the reservations to the next
/// harness that starts. That harness removes the container by its name, or, when the runtime
/// has no container of that name, counts the creation as settled. A container that the runtime
/// creates after that from the abandoned request is never started, so it holds no port, and it
/// keeps its label and name until someone removes it.
///
/// Startup continues after an error recovering an earlier harness, within the startup deadline.
/// [`Self::recovery_failures`] lists the observed errors. If startup fails, inspect
/// [`PgTestHarnessError::recovery_failures`] on the returned error.
///
/// Each container has the label `paranoid-testing.run`, with
/// its harness identifier as the value, and the name
/// `paranoid-testing-<identifier>-postgres`,
/// `paranoid-testing-<identifier>-pgbouncer-transaction`, or
/// `paranoid-testing-<identifier>-pgbouncer-statement`. The identifier is the ID of the test
/// process, the PostgreSQL port, the first PgBouncer port, and 16 random hexadecimal digits,
/// joined by `-`.
pub struct PgTestHarness {
	recovery_failures: Vec<PgTestHarnessError>,
	config: ParsedConfig,
	client: HarnessClient,
	ownership: HarnessOwnership,
}

/// What the harness owns until it has removed its containers: the client of the container
/// runtime, the reservations of its loopback ports, and the lifecycle of each container. Dropping
/// it ends the reservations as [`end_reservations`](Self::end_reservations) does.
struct HarnessResources {
	run_id: String,
	runtime: ContainerRuntime,
	/// The reservation of the PostgreSQL port, which records the harness and its containers.
	pg_reservation: PortReservation,
	pgbouncer_reservations: Vec<PortReservation>,
	containers: HarnessContainers,
	cleanup_timeout: Duration,
	container_stop_timeout_secs: i32,
}

impl HarnessResources {
	/// Removes every container that can exist, the two PgBouncer containers at the same time
	/// and then the PostgreSQL container, within `cleanup_timeout`, and returns the failures.
	async fn remove_containers(&mut self, removal: ContainerRemoval) -> Vec<PgTestHarnessError> {
		let end = match Deadline::after(self.cleanup_timeout, "cleanup_timeout") {
			Ok(end) => end,
			Err(error) => return vec![error],
		};
		let Self {
			run_id,
			runtime,
			pg_reservation,
			containers,
			container_stop_timeout_secs,
			..
		} = self;
		let cleanup = ContainerCleanup {
			docker: &runtime.docker,
			run_id,
			record: pg_reservation,
			stop_timeout_secs: *container_stop_timeout_secs,
			end,
			removal,
		};
		let HarnessContainers {
			pg,
			pgbouncer_transaction,
			pgbouncer_statement,
		} = containers;
		let (mut failures, statement) = futures_util::future::join(
			remove_container(
				&cleanup,
				pgbouncer_transaction,
				CreationTarget::PgBouncerTransaction,
			),
			remove_container(
				&cleanup,
				pgbouncer_statement,
				CreationTarget::PgBouncerStatement,
			),
		)
		.await;
		failures.extend(statement);
		failures.extend(remove_container(&cleanup, pg, CreationTarget::Postgres).await);
		failures
	}

	/// Releases the reservations when no container of the harness can exist, and
	/// otherwise leaves them to the next harness that starts, which removes the containers that
	/// the record names. Returns the release failures.
	fn end_reservations(&mut self) -> Vec<PgTestHarnessError> {
		let settled = self.containers.are_settled();
		let reservations =
			std::iter::once(&mut self.pg_reservation).chain(self.pgbouncer_reservations.iter_mut());
		if settled {
			reservations
				.filter_map(|reservation| reservation.release().err())
				.collect()
		} else {
			for reservation in reservations {
				reservation.leave_to_the_next_harness();
			}
			Vec::new()
		}
	}
}

impl Drop for HarnessResources {
	fn drop(&mut self) {
		let _ = self.end_reservations();
	}
}

/// Dropping the owner transfers unfinished container removal to a cleanup thread.
struct HarnessOwnership {
	state: HarnessOwnershipState,
}

enum HarnessOwnershipState {
	Owned(Box<HarnessResources>),
	Released,
}

impl HarnessOwnership {
	fn resources(&self) -> &HarnessResources {
		let HarnessOwnershipState::Owned(resources) = &self.state else {
			unreachable!("a running harness owns its resources");
		};
		resources
	}

	fn resources_mut(&mut self) -> &mut HarnessResources {
		let HarnessOwnershipState::Owned(resources) = &mut self.state else {
			unreachable!("a running harness owns its resources");
		};
		resources
	}

	/// Removes the containers, ends the reservations, and returns every failure. When the
	/// caller drops this future before it finishes, the drop of `self` removes what remains on
	/// its cleanup thread.
	async fn finish(mut self, removal: ContainerRemoval) -> Vec<PgTestHarnessError> {
		let resources = self.resources_mut();
		let mut failures = resources.remove_containers(removal).await;
		failures.extend(resources.end_reservations());
		self.state = HarnessOwnershipState::Released;
		failures
	}
}

impl Drop for HarnessOwnership {
	fn drop(&mut self) {
		let HarnessOwnershipState::Owned(mut resources) =
			std::mem::replace(&mut self.state, HarnessOwnershipState::Released)
		else {
			return;
		};
		if resources.containers.are_settled() {
			// No container can exist, so dropping the resources releases the reservations.
			return;
		}
		// The async runtime where the harness ran can be unwinding or shutting down, and a
		// current-thread runtime cannot advance background tasks while `Drop` blocks its thread,
		// so container removal runs on a separate thread with an async runtime of its own without
		// blocking the caller. If the thread cannot start or its async runtime cannot be built,
		// dropping `resources` leaves the port reservations for the next harness to recover.
		let _ = std::thread::Builder::new()
			.name(crate::contract::CLEANUP_THREAD_NAME.to_owned())
			.spawn(move || {
				if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
					.enable_all()
					.build()
				{
					runtime.block_on(async {
						if let Ok(docker) = resources.runtime.reconnect() {
							resources.runtime.docker = docker;
							resources.remove_containers(ContainerRemoval::Remove).await;
						}
					});
					drop(resources);
					runtime.shutdown_timeout(Duration::ZERO);
				}
			});
	}
}

fn create_password() -> Result<SecretString, PgTestHarnessError> {
	let bytes: [u8; PASSWORD_RANDOM_BYTES] = generate_random_byte_array().map_err(|error| {
		PgTestHarnessError::with_source(
			PgTestHarnessPhase::Environment,
			"the platform's random source failed",
			error,
		)
	})?;
	Ok(SecretString::from(ByteEncoding::HexLower.encode(&bytes)))
}

/// Runs reservation I/O on Tokio's blocking pool and preserves the phase of a cancelled operation.
async fn run_reservation<T: Send + 'static>(
	phase: PgTestHarnessPhase,
	work: impl FnOnce() -> Result<T, PgTestHarnessError> + Send + 'static,
) -> Result<T, PgTestHarnessError> {
	match tokio::task::spawn_blocking(work).await {
		Ok(result) => result,
		Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
		Err(error) => Err(PgTestHarnessError::with_source(
			phase,
			"the async runtime shut down before the reservation operation ran",
			error,
		)),
	}
}

impl PgTestHarness {
	/// Starts PostgreSQL, creates the harness's roles, starts the configured PgBouncer servers, and
	/// checks that each one reports the configured version, its pooling mode, the bounds, and
	/// the prepared statement limit.
	///
	/// When a step fails, the harness removes whatever had started, and the error lists any
	/// failure of that cleanup. When the caller drops the returned future before it finishes,
	/// the harness removes what had started on its cleanup thread, as a dropped harness does.
	///
	/// Before it starts its own containers, the harness removes the containers and the port
	/// reservations that an earlier harness left; see [`PgTestHarness`].
	///
	/// The total startup budget includes the runtime check, image pulls, runtime requests,
	/// leftover recovery, readiness, and database provisioning and verification. Each readiness
	/// limit is also bounded by that shared deadline. Failed startup receives a separate cleanup
	/// budget. A creation that the deadline interrupts is uncertain, and its reservations stay
	/// until a harness settles it, as [`PgTestHarness`] describes.
	pub async fn start(config: PgTestHarnessConfig) -> Result<Self, PgTestHarnessError> {
		Self::start_internal(config, None).await
	}

	pub(crate) async fn start_with_preferred_port(
		config: PgTestHarnessConfig,
		preferred_pg_port: u16,
	) -> Result<Self, PgTestHarnessError> {
		Self::start_internal(config, Some(preferred_pg_port)).await
	}

	async fn start_internal(
		config: PgTestHarnessConfig,
		preferred_pg_port: Option<u16>,
	) -> Result<Self, PgTestHarnessError> {
		let mut failures = Vec::new();
		match Self::start_with_recovery(config, preferred_pg_port, &mut failures).await {
			Ok(mut harness) => {
				harness.recovery_failures = failures;
				Ok(harness)
			}
			Err(error) => Err(error.with_recovery_failures(failures)),
		}
	}

	async fn start_with_recovery(
		config: PgTestHarnessConfig,
		preferred_pg_port: Option<u16>,
		recovery_failures: &mut Vec<PgTestHarnessError>,
	) -> Result<Self, PgTestHarnessError> {
		let config = config.parse()?;
		let end = Deadline::after(config.startup_timeout, "startup_timeout")?;
		if is_pgoptions_set() {
			return Err(PgTestHarnessError::new(
				PgTestHarnessPhase::Environment,
				PGOPTIONS_REJECTION,
			));
		}
		let role_password = create_password()?;
		let superuser_password = create_password()?;
		let runtime =
			ContainerRuntime::connect(end, config.startup_timeout.max(config.cleanup_timeout))
				.await?;
		let attempts = config.port_reservation_attempts;
		let (mut pg_port, scan) = until(
			end,
			PgTestHarnessPhase::Environment,
			run_reservation(PgTestHarnessPhase::PortReserve, move || {
				let pg_port = PortReservation::reserve_preferring(attempts, preferred_pg_port)?;
				let earlier = pg_port.take_unheld_reservations();
				Ok((pg_port, earlier))
			}),
		)
		.await?;
		*recovery_failures = scan.failures;
		until(end, PgTestHarnessPhase::Environment, async {
			remove_what_earlier_harnesses_left(scan.reservations, &runtime, end, recovery_failures)
				.await;
			if end.has_passed() {
				return Err(PgTestHarnessError::new(
					PgTestHarnessPhase::Environment,
					"the startup_timeout elapsed during leftover recovery",
				));
			}
			Ok(())
		})
		.await?;
		let runtime_url = runtime.address.url().to_owned();
		let pooler_count = config.poolers.count();
		// The reservations, the identifier, and the records are file and socket work.
		let (pg_port, pgbouncer_reservations, run_id) = until(
			end,
			PgTestHarnessPhase::PortReserve,
			run_reservation(PgTestHarnessPhase::PortReserve, move || {
				let mut pgbouncer_ports = Vec::with_capacity(pooler_count);
				for _ in 0..pooler_count {
					pgbouncer_ports.push(PortReservation::reserve(attempts)?);
				}
				let first_pgbouncer_port = pgbouncer_ports.first().map_or(0, PortReservation::port);
				let run_id = create_harness_identifier(IdentifierPorts {
					pg_port: pg_port.port(),
					first_pgbouncer_port,
				})
				.map_err(|error| {
					PgTestHarnessError::with_source(
						PgTestHarnessPhase::Environment,
						"the platform's random source failed",
						error,
					)
				})?;
				let record = HarnessRecord {
					identifier: run_id.clone(),
					runtime: runtime_url,
					containers: RecordedContainers::absent(),
				};
				pg_port.record_harness(&record)?;
				for port in &mut pgbouncer_ports {
					port.associate_with(&record)?;
				}
				Ok((pg_port, pgbouncer_ports, run_id))
			}),
		)
		.await?;
		let pgbouncer_ports = [
			pgbouncer_reservations.first().map(PortReservation::port),
			pgbouncer_reservations.get(1).map(PortReservation::port),
		];
		let client = HarnessClient {
			harness_identity: Arc::new(()),
			role_password,
			superuser_password,
			pg_port: pg_port.port(),
			pgbouncer_ports,
			connect_timeout: config.client_connect_timeout,
			query_timeout: config.client_query_timeout,
		};
		let mut harness = Self {
			recovery_failures: Vec::new(),
			client,
			ownership: HarnessOwnership {
				state: HarnessOwnershipState::Owned(Box::new(HarnessResources {
					run_id,
					runtime,
					pg_reservation: pg_port,
					pgbouncer_reservations,
					containers: HarnessContainers::not_created(),
					cleanup_timeout: config.cleanup_timeout,
					container_stop_timeout_secs: config.container_stop_timeout_secs,
				})),
			},
			config,
		};
		match harness.start_servers(end).await {
			Ok(()) => Ok(harness),
			Err(error) => {
				let failures = harness.ownership.finish(ContainerRemoval::Remove).await;
				Err(error.with_cleanup_failures(failures))
			}
		}
	}

	/// Failures that startup observed while recovering reservations or containers from earlier
	/// harnesses. Recovery skips active reservations and primary records that identify another runtime.
	pub fn recovery_failures(&self) -> &[PgTestHarnessError] {
		&self.recovery_failures
	}

	/// The Docker-compatible runtime URL that the harness used to start its containers.
	pub fn container_runtime_url(&self) -> &str {
		self.ownership.resources().runtime.address.url()
	}

	/// Stops and removes the containers and releases the reserved ports. Every step runs even
	/// when an earlier one fails. When a container could not be removed, the port
	/// reservations stay in place, and the next harness that starts tries the removal again
	/// and then removes the reservations. The complete operation is bounded by
	/// `cleanup_timeout`; a stop or removal beyond that deadline is reported as unresolved.
	pub async fn shutdown(self) -> Result<(), PgTestHarnessShutdownError> {
		let failures = self
			.ownership
			.finish(ContainerRemoval::StopThenRemove)
			.await;
		match PgTestHarnessShutdownError::from_failures(failures) {
			Some(error) => Err(error),
			None => Ok(()),
		}
	}

	/// The connection URL for a role on an endpoint, or `None` when that endpoint's pooler was not
	/// enabled in [`PgTestHarnessConfig::poolers`]. It contains the password.
	pub fn connection_url(
		&self,
		endpoint: PgTestHarnessEndpoint,
		role: PgTestHarnessRole,
	) -> Option<SecretString> {
		Some(self.client.connection_url(ConnectionTarget {
			port: self.client.port(endpoint)?,
			login: Login::Role(role),
			database: DATABASE_NAME,
		}))
	}

	/// The URL of a PgBouncer's admin console as the writer role, for a process that runs
	/// beside the harness and issues console commands such as `RECONNECT`, or `None` when that
	/// pooler was not enabled in [`PgTestHarnessConfig::poolers`]. It contains the password.
	pub fn pgbouncer_admin_url(&self, pooler: PgTestHarnessPooler) -> Option<SecretString> {
		Some(
			self.client
				.connection_url(self.client.pgbouncer_admin_target(pooler)?),
		)
	}

	/// A complete pool configuration for a role on an endpoint, with TLS disabled, or `None` when
	/// that endpoint's pooler was not enabled in [`PgTestHarnessConfig::poolers`]. The harness
	/// chooses the URL and the application chooses `settings`.
	pub fn pool_config(
		&self,
		endpoint: PgTestHarnessEndpoint,
		role: PgTestHarnessRole,
		settings: PgTestHarnessPoolSettings,
	) -> Option<PoolConfig> {
		Some(create_pool_config(
			self.connection_url(endpoint, role)?,
			settings,
		))
	}

	/// Opens a connection to PostgreSQL itself, for tests that inspect the server. The caller
	/// owns the connection and its queries; the query timeout of the configuration does not
	/// apply to it.
	pub async fn connect_direct(
		&self,
		role: PgTestHarnessRole,
	) -> Result<PgConnection, PgTestHarnessError> {
		self.client.connect_direct(role, DATABASE_NAME).await
	}

	/// The database with this name in the harness's PostgreSQL server, whether or not it
	/// exists yet. [`PgTestHarnessDatabase::create`] creates it so that each test can have a
	/// database of its own in one running harness.
	pub fn database(&self, name: PgIdentifier) -> PgTestHarnessDatabase {
		PgTestHarnessDatabase {
			client: self.client.clone(),
			name,
		}
	}

	/// Opens a connection to a PgBouncer's admin console as the writer role, for tests that
	/// inspect the pooler. Fails in [`PgTestHarnessPhase::ClientConnect`] when that pooler was
	/// not enabled in [`PgTestHarnessConfig::poolers`]. The caller owns the connection and its
	/// queries.
	pub async fn connect_pgbouncer_admin(
		&self,
		pooler: PgTestHarnessPooler,
	) -> Result<PgConnection, PgTestHarnessError> {
		let target = self.client.pgbouncer_admin_target(pooler).ok_or_else(|| {
			PgTestHarnessError::new(
				PgTestHarnessPhase::ClientConnect,
				format!(
					"the {} PgBouncer pooler is not enabled in this harness",
					pooler.pool_mode()
				),
			)
		})?;
		self.client
			.connect(target, "could not connect to the PgBouncer admin console")
			.await
	}

	async fn start_servers(&mut self, end: Deadline) -> Result<(), PgTestHarnessError> {
		let Self {
			config,
			client,
			ownership,
			..
		} = self;
		let HarnessResources {
			run_id,
			runtime,
			pg_reservation,
			containers,
			..
		} = ownership.resources_mut();
		let startup = ContainerStartup {
			docker: &runtime.docker,
			run_id,
			record: pg_reservation,
			role_password: client.role_password.expose_secret(),
			superuser_password: client.superuser_password.expose_secret(),
			end,
		};
		start_pg(config, client.pg_port, &startup, &mut containers.pg).await?;
		until(
			end,
			PgTestHarnessPhase::PgRoles,
			provision_roles(config, client),
		)
		.await?;
		match &config.poolers {
			ParsedPoolers::None => Ok(()),
			ParsedPoolers::TransactionOnly(pgbouncer) => {
				ensure_image(
					&runtime.docker,
					&pgbouncer.image,
					end,
					PgTestHarnessPhase::PgBouncerStart,
				)
				.await?;
				start_and_verify_pgbouncer(
					pgbouncer,
					client,
					PgTestHarnessPooler::Transaction,
					&startup,
					&mut containers.pgbouncer_transaction,
					end,
				)
				.await
			}
			ParsedPoolers::TransactionAndStatement(pgbouncer) => {
				// Pre-pull the shared PgBouncer image once before starting both poolers concurrently.
				ensure_image(
					&runtime.docker,
					&pgbouncer.image,
					end,
					PgTestHarnessPhase::PgBouncerStart,
				)
				.await?;
				// Join both PgBouncer starts and verifications without cancelling a sibling mid-create.
				let (transaction_result, statement_result) = futures_util::future::join(
					start_and_verify_pgbouncer(
						pgbouncer,
						client,
						PgTestHarnessPooler::Transaction,
						&startup,
						&mut containers.pgbouncer_transaction,
						end,
					),
					start_and_verify_pgbouncer(
						pgbouncer,
						client,
						PgTestHarnessPooler::Statement,
						&startup,
						&mut containers.pgbouncer_statement,
						end,
					),
				)
				.await;
				transaction_result?;
				statement_result?;
				Ok(())
			}
		}
	}
}

async fn start_and_verify_pgbouncer(
	config: &ParsedPgBouncerConfig,
	client: &HarnessClient,
	pooler: PgTestHarnessPooler,
	startup: &ContainerStartup<'_>,
	lifecycle: &mut ContainerLifecycle,
	end: Deadline,
) -> Result<(), PgTestHarnessError> {
	let pgbouncer_port = client
		.pgbouncer_port(pooler)
		.expect("enabled pooler must have a reserved loopback port");
	start_pgbouncer(
		config,
		PgBouncerPorts {
			pg_port: client.pg_port,
			pgbouncer_port,
		},
		pooler,
		startup,
		lifecycle,
	)
	.await?;
	until(
		end,
		PgTestHarnessPhase::PgBouncerVerify,
		verify_pgbouncer(config, client, pooler),
	)
	.await
}

async fn provision_roles(
	config: &ParsedConfig,
	client: &HarnessClient,
) -> Result<(), PgTestHarnessError> {
	let mut connection = client
		.connect(
			client.superuser_target(DATABASE_NAME),
			format!(
				"could not connect to PostgreSQL on {LOOPBACK_HOST} after its container reported readiness; the container runtime must run the containers in the network of this process (host networking)"
			),
		)
		.await?;
	let provisioned = async {
		client
			.run_query(
				PgTestHarnessPhase::PgRoles,
				"could not turn off the server's statement logging for the session that creates the roles",
				raw_sql(UNLOGGED_SESSION_SQL).execute(&mut connection),
			)
			.await?;
		client
			.run_query(
				PgTestHarnessPhase::PgRoles,
				"could not configure the harness database roles",
				async {
					// The statements come from constants, one validated number, and the
					// hexadecimal role password.
					raw_sql(AssertSqlSafe(create_role_provisioning_sql(
						config.statement_timeout_millis,
						client.role_password.expose_secret(),
					)))
					.execute(&mut connection)
					.await
					.map(|_| ())
				},
			)
			.await
	}
	.await;
	client.close(connection, provisioned).await
}

async fn verify_pgbouncer(
	config: &ParsedPgBouncerConfig,
	client: &HarnessClient,
	pooler: PgTestHarnessPooler,
) -> Result<(), PgTestHarnessError> {
	let target = client
		.pgbouncer_admin_target(pooler)
		.expect("enabled pooler must have an admin target");
	let mut connection = client
		.connect(target, "could not connect to the PgBouncer admin console")
		.await?;
	let verified = inspect_pgbouncer(config, client, &mut connection, pooler).await;
	client.close(connection, verified).await
}

async fn inspect_pgbouncer(
	config: &ParsedPgBouncerConfig,
	client: &HarnessClient,
	connection: &mut PgConnection,
	pooler: PgTestHarnessPooler,
) -> Result<(), PgTestHarnessError> {
	let phase = PgTestHarnessPhase::PgBouncerVerify;
	let version = client
		.run_query(phase, "could not inspect the PgBouncer version", async {
			raw_sql(PGBOUNCER_SHOW_VERSION_SQL)
				.fetch_all(&mut *connection)
				.await
		})
		.await?;
	let settings = client
		.run_query(
			phase,
			"could not inspect the PgBouncer configuration",
			async {
				raw_sql(PGBOUNCER_SHOW_CONFIG_SQL)
					.fetch_all(&mut *connection)
					.await
			},
		)
		.await?;
	let setting = |key: &str| {
		settings
			.iter()
			.find(|row: &&PgRow| {
				row.try_get::<String, _>(PGBOUNCER_SHOW_CONFIG_COLUMN_KEY)
					.is_ok_and(|name| name == key)
			})
			.and_then(|row| {
				row.try_get::<String, _>(PGBOUNCER_SHOW_CONFIG_COLUMN_VALUE)
					.ok()
			})
	};
	let reported_and_expected = [
		(
			PGBOUNCER_SHOW_VERSION_COLUMN_VERSION,
			version.first().and_then(|row| {
				row.try_get::<String, _>(PGBOUNCER_SHOW_VERSION_COLUMN_VERSION)
					.ok()
			}),
			format!("PgBouncer {}", config.expected_version),
		),
		(
			PGBOUNCER_CONFIG_KEY_POOL_MODE,
			setting(PGBOUNCER_CONFIG_KEY_POOL_MODE),
			pooler.pool_mode().to_owned(),
		),
		(
			PGBOUNCER_CONFIG_KEY_MAX_CLIENT_CONN,
			setting(PGBOUNCER_CONFIG_KEY_MAX_CLIENT_CONN),
			config.max_clients.to_string(),
		),
		(
			PGBOUNCER_CONFIG_KEY_DEFAULT_POOL_SIZE,
			setting(PGBOUNCER_CONFIG_KEY_DEFAULT_POOL_SIZE),
			config.pool_size.to_string(),
		),
		(
			PGBOUNCER_CONFIG_KEY_MAX_PREPARED_STATEMENTS,
			setting(PGBOUNCER_CONFIG_KEY_MAX_PREPARED_STATEMENTS),
			config.max_prepared_statements.to_string(),
		),
	];
	let mismatches: Vec<String> = reported_and_expected
		.iter()
		.filter(|(_, reported, expected)| reported.as_deref() != Some(expected.as_str()))
		.map(|(name, reported, expected)| match reported {
			Some(reported) => format!("{name} {reported:?} instead of {expected:?}"),
			None => format!("no {name} instead of {expected:?}"),
		})
		.collect();
	if mismatches.is_empty() {
		Ok(())
	} else {
		Err(PgTestHarnessError::new(
			phase,
			format!(
				"PgBouncer did not report the configured version, pooling mode, pool bounds, and prepared statement limit: it reported {}",
				mismatches.join(", ")
			),
		))
	}
}

/// Process the primary reservations first. Each associated reservation must stay until its
/// primary record is gone or names a different harness.
async fn remove_what_earlier_harnesses_left(
	earlier: Vec<UnheldReservation>,
	runtime: &ContainerRuntime,
	end: Deadline,
	failures: &mut Vec<PgTestHarnessError>,
) {
	let (associated, primary): (Vec<_>, Vec<_>) = earlier
		.into_iter()
		.partition(UnheldReservation::is_associated);
	for reservation in primary.into_iter().chain(associated) {
		if end.has_passed() {
			return;
		}
		let result = match reservation.harness_record().cloned() {
			Some(record) if !runtime.address.is_recorded_as(&record.runtime) => continue,
			Some(record) => {
				remove_recorded_containers(reservation, &record, &runtime.docker, end).await
			}
			None => {
				run_reservation(PgTestHarnessPhase::PortRelease, move || {
					reservation.remove_if_unreferenced()
				})
				.await
			}
		};
		if let Err(error) = result {
			failures.push(error);
		}
	}
}

/// Record each confirmed removal before attempting the next container. A later start retries
/// any removal that the current recovery could not confirm or record.
async fn remove_recorded_containers(
	mut reservation: UnheldReservation,
	record: &HarnessRecord,
	docker: &Docker,
	end: Deadline,
) -> Result<(), PgTestHarnessError> {
	for target in CreationTarget::ALL {
		if record.containers.get(target) == RecordedContainer::Absent {
			continue;
		}
		until(end, PgTestHarnessPhase::Environment, async {
			remove_uncertain_container_by_name(
				docker,
				&record.identifier,
				target,
				RECORDED_CREATION_SETTLE_BUDGET,
				end,
			)
			.await
			.map_err(|error| {
				PgTestHarnessError::with_source(
					PgTestHarnessPhase::Environment,
					format!(
						"could not remove leftover container {}",
						container_name(&record.identifier, target)
					),
					error,
				)
			})
		})
		.await?;
		reservation = run_reservation(PgTestHarnessPhase::Environment, move || {
			reservation.record_absent(target)?;
			Ok(reservation)
		})
		.await?;
	}
	run_reservation(PgTestHarnessPhase::PortRelease, move || {
		reservation.remove()
	})
	.await
}
