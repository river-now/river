use crate::error::{PgTestHarnessError, PgTestHarnessPhase};
use std::time::Duration;

/// Settings for the PgBouncer containers managed by a [`crate::PgTestHarness`].
///
/// Each duration must be at least one millisecond, each pool bound at least one, and
/// [`max_prepared_statements`](Self::max_prepared_statements) at least zero.
#[derive(Clone, Debug)]
pub struct PgBouncerConfig {
	/// The PgBouncer image, as `name:tag`, `name@sha256:digest`, or `name:tag@sha256:digest`.
	/// The digest takes precedence over the tag. Its entry point must be
	/// PgBouncer, which receives the path of a configuration file as its only argument. The
	/// harness gives the configured container user ownership of that file and the user list, both
	/// with mode 0600. The image must run PgBouncer as a non-root user or start it with an option
	/// that drops root privileges. PgBouncer must be version 1.21.0 or later (see
	/// [`expected_version`](Self::expected_version)).
	pub image: String,
	/// The PgBouncer version, as `major.minor.patch`, at least 1.21.0. Startup fails when
	/// PgBouncer reports another version.
	///
	/// The harness writes `max_prepared_statements` into the PgBouncer configuration and reads it
	/// back at startup, and PgBouncer has that setting from 1.21.0, so the harness accepts no
	/// earlier version.
	pub expected_version: String,
	/// How long each PgBouncer start request and readiness wait may take. Pulling an image,
	/// creating the container, and copying files into it are not part of this narrower time.
	pub startup_timeout: Duration,
	/// The `max_client_conn` of each PgBouncer, from 1 to 2,147,483,647.
	pub max_clients: u32,
	/// The `default_pool_size` of each PgBouncer, from 1 to 2,147,483,647. A PgBouncer keeps
	/// one pool for each pair of a database and a role.
	pub pool_size: u32,
	/// The `max_prepared_statements` of each PgBouncer, from 0 to 2,147,483,647. The harness
	/// writes it into the configuration and verifies it at startup. Paranoid does not depend on
	/// the value.
	pub max_prepared_statements: u32,
}

/// Which PgBouncer pooler containers a [`crate::PgTestHarness`] starts alongside PostgreSQL.
///
/// Disabled poolers reserve no loopback TCP ports, pull no PgBouncer image, and create no
/// containers.
#[derive(Clone, Debug)]
pub enum PgTestHarnessPoolers {
	/// Start only PostgreSQL, with no PgBouncer containers.
	None,
	/// Start PostgreSQL and one PgBouncer container in transaction pooling mode.
	TransactionOnly(PgBouncerConfig),
	/// Start PostgreSQL and two PgBouncer containers, one in transaction pooling mode and one in
	/// statement pooling mode.
	TransactionAndStatement(PgBouncerConfig),
}

/// Every setting of the harness. The harness has no defaults: each field is the caller's choice.
///
/// Each duration must be at least one millisecond, and each count at least one.
///
/// # Environment
///
/// The harness also reads these environment variables of the test process:
///
/// - `DOCKER_HOST` is the address of the container runtime, as a URL with the scheme `unix`,
///   `tcp`, or `http`. When it is not set or empty, the address is the first of these sockets that
///   exists: `/var/run/docker.sock`, `$XDG_RUNTIME_DIR/docker.sock`,
///   `$HOME/.docker/run/docker.sock`, and `$HOME/.docker/desktop/docker.sock`. A reservation
///   record names the runtime by this address.
/// - `DOCKER_TLS_VERIFY` must be unset or empty: the harness connects to the runtime without
///   TLS, so startup fails in the [`Environment`](PgTestHarnessPhase::Environment) phase when
///   the variable asks for TLS.
/// - `DOCKER_DEFAULT_PLATFORM`, when it is set and not empty, is the platform of the created
///   containers and of the pulled images. Otherwise the runtime chooses.
/// - `DOCKER_AUTH_CONFIG`, `DOCKER_CONFIG`, `HOME`, and `PATH` select the registry credentials of
///   an image pull, as the Docker CLI selects them: the JSON text of `DOCKER_AUTH_CONFIG`, or
///   else the file `config.json` in the directory `DOCKER_CONFIG`, or else in `$HOME/.docker`.
///   The file's `credHelpers` entry for the registry, then its `credsStore`, and then its
///   `auths` entry give the credentials, and a credential helper `docker-credential-<name>` is
///   found through `PATH`. Without a configuration, a pull sends no credentials. A pull fails
///   when the configuration names credentials that cannot be resolved.
/// - `TMPDIR`, through [`std::env::temp_dir`], is the directory of the port reservation files
///   used for leftover recovery. On Linux, harnesses in the same network namespace also exclude
///   each other's loopback ports across separate directories through abstract Unix domain sockets;
///   on other operating systems, port exclusion between harnesses of different processes requires
///   that the processes share this directory.
/// - `PGOPTIONS` must not be set: `sqlx` would send it as startup options on every connection
///   of the harness, so startup fails in the [`Environment`](PgTestHarnessPhase::Environment)
///   phase and a connection in the [`ClientConnect`](PgTestHarnessPhase::ClientConnect) phase.
#[derive(Clone, Debug)]
pub struct PgTestHarnessConfig {
	/// The PostgreSQL image, as `name:tag`, `name@sha256:digest`, or `name:tag@sha256:digest`.
	/// The digest takes precedence over the tag. A container runtime that
	/// enforces fully qualified names, such as Podman, needs the registry in the name. Its entry
	/// point must be the one of the official PostgreSQL images: it starts as root, reads the
	/// superuser's password from the file that `POSTGRES_PASSWORD_FILE` names (a file of the user
	/// root with the mode 0600, which the harness copies into the container), initializes the
	/// empty data directory with `POSTGRES_USER`, `POSTGRES_DB`, and `POSTGRES_INITDB_ARGS`, and
	/// passes the password in `PGPASSWORD` to its own connections because `initdb` requires
	/// passwords. The harness counts PostgreSQL as ready
	/// after the second log line `database system is ready to accept connections`, which the
	/// server writes after that initialization.
	///
	/// The entry point stores the superuser's password in the variables `POSTGRES_PASSWORD` and
	/// `PGPASSWORD` while it initializes the data directory, and the harness relies on it to
	/// remove both from the environment of the server that it starts afterwards. The entry point
	/// of the official images of PostgreSQL 14.24, 15.19, 16.15, 17.11, and 18.6 removes them.
	/// The entry point of `postgres:16.10` starts the server with `POSTGRES_PASSWORD` in its
	/// environment, where every process of the operating system user `postgres` can read it. On
	/// PostgreSQL 15 and earlier, those processes include a program that a role with
	/// `CREATEROLE`, such as the writer, runs with `COPY ... FROM PROGRAM` after it grants
	/// itself `pg_execute_server_program`.
	pub pg_image: String,
	/// Which PgBouncer pooler containers, if any, the harness starts alongside PostgreSQL.
	pub poolers: PgTestHarnessPoolers,
	/// How long the complete startup may take, including runtime discovery, image pulls,
	/// creation, file copies, readiness, role provisioning, and verification. Individual
	/// readiness limits cannot extend this shared deadline. Cleanup has a separate budget.
	pub startup_timeout: Duration,
	/// How long cleanup after failed startup, explicit shutdown, or dropping the harness may
	/// take. Explicit failures report unresolved cleanup; every unresolved removal leaves its
	/// recovery reservations in place.
	pub cleanup_timeout: Duration,
	/// How long the PostgreSQL start request and readiness wait may take. Pulling an image,
	/// creating the container, and copying files into it are not part of this narrower time.
	pub pg_startup_timeout: Duration,
	/// How long a container may take to stop before the runtime kills it. The runtime counts
	/// whole seconds, so a fraction rounds up.
	pub container_stop_timeout: Duration,
	/// How long opening one of the harness's own connections may take. It also bounds the
	/// connections that [`connect_direct`](crate::PgTestHarness::connect_direct) and
	/// [`connect_pgbouncer_admin`](crate::PgTestHarness::connect_pgbouncer_admin) return.
	pub client_connect_timeout: Duration,
	/// How long one statement that the harness runs on its own connections may take.
	pub client_query_timeout: Duration,
	/// The statement timeout of the [`StatementTimeout`](crate::PgTestHarnessRole::StatementTimeout)
	/// role. Use whole milliseconds from 1 through 2,147,483,647.
	pub statement_timeout: Duration,
	/// PostgreSQL's `max_connections`, from 4 to 262,143. Any enabled PgBouncer servers and every
	/// direct connection share this limit. PostgreSQL reserves three of these connections for
	/// superusers, so the roles of the harness share the rest, and it fails to start when this
	/// value and the number of its background processes together exceed 262,143.
	pub pg_max_connections: u32,
	/// How many times the harness draws a loopback port for each reserved port before it gives up
	/// because another harness holds the selected port; from 1 to 2,147,483,647.
	pub port_reservation_attempts: u32,
}

/// A parsed image reference that the container runtime accepts unchanged.
#[derive(Clone, Debug)]
pub(crate) struct ImageReference {
	pub(crate) reference: String,
}

/// Validated PgBouncer settings shared by enabled pooler containers.
#[derive(Clone, Debug)]
pub(crate) struct ParsedPgBouncerConfig {
	pub(crate) image: ImageReference,
	pub(crate) expected_version: String,
	pub(crate) startup_timeout: Duration,
	pub(crate) max_clients: u32,
	pub(crate) pool_size: u32,
	pub(crate) max_prepared_statements: u32,
}

/// Validated pooler selection.
#[derive(Clone, Debug)]
pub(crate) enum ParsedPoolers {
	None,
	TransactionOnly(ParsedPgBouncerConfig),
	TransactionAndStatement(ParsedPgBouncerConfig),
}

impl ParsedPoolers {
	pub(crate) fn count(&self) -> usize {
		match self {
			Self::None => 0,
			Self::TransactionOnly(_) => 1,
			Self::TransactionAndStatement(_) => 2,
		}
	}
}

/// The configuration after its checks, in the units the harness uses.
#[derive(Clone, Debug)]
pub(crate) struct ParsedConfig {
	pub(crate) pg_image: ImageReference,
	pub(crate) poolers: ParsedPoolers,
	pub(crate) startup_timeout: Duration,
	pub(crate) cleanup_timeout: Duration,
	pub(crate) pg_startup_timeout: Duration,
	pub(crate) container_stop_timeout_secs: i32,
	pub(crate) client_connect_timeout: Duration,
	pub(crate) client_query_timeout: Duration,
	pub(crate) statement_timeout_millis: u32,
	pub(crate) pg_max_connections: u32,
	pub(crate) port_reservation_attempts: u32,
}

impl PgBouncerConfig {
	fn parse(&self) -> Result<ParsedPgBouncerConfig, PgTestHarnessError> {
		Ok(ParsedPgBouncerConfig {
			image: parse_image(&self.image, "pgbouncer_image")?,
			expected_version: parse_version(&self.expected_version)?,
			startup_timeout: parse_lifecycle_budget(
				self.startup_timeout,
				"pgbouncer_startup_timeout",
			)?,
			max_clients: parse_count(self.max_clients, "pgbouncer_max_clients")?,
			pool_size: parse_count(self.pool_size, "pgbouncer_pool_size")?,
			max_prepared_statements: parse_count_or_zero(
				self.max_prepared_statements,
				"pgbouncer_max_prepared_statements",
			)?,
		})
	}
}

impl PgTestHarnessConfig {
	pub(crate) fn parse(&self) -> Result<ParsedConfig, PgTestHarnessError> {
		let stop_timeout_secs =
			parse_duration(self.container_stop_timeout, "container_stop_timeout")?
				.as_secs()
				.saturating_add(u64::from(self.container_stop_timeout.subsec_nanos() > 0));
		let poolers = match &self.poolers {
			PgTestHarnessPoolers::None => ParsedPoolers::None,
			PgTestHarnessPoolers::TransactionOnly(pgbouncer) => {
				ParsedPoolers::TransactionOnly(pgbouncer.parse()?)
			}
			PgTestHarnessPoolers::TransactionAndStatement(pgbouncer) => {
				ParsedPoolers::TransactionAndStatement(pgbouncer.parse()?)
			}
		};
		Ok(ParsedConfig {
			pg_image: parse_image(&self.pg_image, "pg_image")?,
			poolers,
			startup_timeout: parse_lifecycle_budget(self.startup_timeout, "startup_timeout")?,
			cleanup_timeout: parse_lifecycle_budget(self.cleanup_timeout, "cleanup_timeout")?,
			pg_startup_timeout: parse_lifecycle_budget(
				self.pg_startup_timeout,
				"pg_startup_timeout",
			)?,
			container_stop_timeout_secs: i32::try_from(stop_timeout_secs).map_err(|_| {
				config_error("container_stop_timeout must be at most 2,147,483,647 seconds")
			})?,
			client_connect_timeout: parse_lifecycle_budget(
				self.client_connect_timeout,
				"client_connect_timeout",
			)?,
			client_query_timeout: parse_lifecycle_budget(
				self.client_query_timeout,
				"client_query_timeout",
			)?,
			statement_timeout_millis: parse_statement_timeout(self.statement_timeout)?,
			pg_max_connections: parse_pg_max_connections(self.pg_max_connections)?,
			port_reservation_attempts: parse_count(
				self.port_reservation_attempts,
				"port_reservation_attempts",
			)?,
		})
	}
}

fn config_error(reason: impl Into<String>) -> PgTestHarnessError {
	PgTestHarnessError::new(PgTestHarnessPhase::Config, reason)
}

/// The largest count that the configuration accepts: PostgreSQL and PgBouncer read these
/// settings as signed 32-bit integers.
const MAX_COUNT: u32 = i32::MAX as u32;

fn parse_count(value: u32, name: &str) -> Result<u32, PgTestHarnessError> {
	if value == 0 {
		return Err(config_error(format!("{name} must be at least 1")));
	}
	parse_count_or_zero(value, name)
}

fn parse_count_or_zero(value: u32, name: &str) -> Result<u32, PgTestHarnessError> {
	if value > MAX_COUNT {
		return Err(config_error(format!("{name} must be at most {MAX_COUNT}")));
	}
	Ok(value)
}

/// PostgreSQL reserves `superuser_reserved_connections` (by default 3) of its connections for
/// superusers and fails to start unless `max_connections` exceeds that number.
const MIN_PG_MAX_CONNECTIONS: u32 = 4;

/// The largest `max_connections` that PostgreSQL accepts.
const MAX_PG_MAX_CONNECTIONS: u32 = 262_143;

fn parse_pg_max_connections(value: u32) -> Result<u32, PgTestHarnessError> {
	if !(MIN_PG_MAX_CONNECTIONS..=MAX_PG_MAX_CONNECTIONS).contains(&value) {
		return Err(config_error(format!(
			"pg_max_connections must be from {MIN_PG_MAX_CONNECTIONS} to {MAX_PG_MAX_CONNECTIONS}"
		)));
	}
	Ok(value)
}

fn parse_duration(value: Duration, name: &str) -> Result<Duration, PgTestHarnessError> {
	if value < Duration::from_millis(1) {
		return Err(config_error(format!(
			"{name} must be at least 1 millisecond"
		)));
	}
	Ok(value)
}

fn parse_statement_timeout(value: Duration) -> Result<u32, PgTestHarnessError> {
	let millis = parse_duration(value, "statement_timeout")?.as_millis();
	if value > Duration::from_millis(u64::from(MAX_COUNT)) {
		return Err(config_error(
			"statement_timeout must be at most 2,147,483,647 milliseconds",
		));
	}
	if !value.subsec_nanos().is_multiple_of(1_000_000) {
		return Err(config_error(
			"statement_timeout must be a whole number of milliseconds",
		));
	}
	Ok(millis as u32)
}

fn parse_lifecycle_budget(value: Duration, name: &str) -> Result<Duration, PgTestHarnessError> {
	let value = parse_duration(value, name)?;
	if primitives_rs::time::Deadline::new_after(value).is_err() {
		return Err(config_error(format!(
			"{name} exceeds the runtime's clock range"
		)));
	}
	Ok(value)
}

/// The oldest PgBouncer release with `max_prepared_statements`, which the harness writes into
/// the configuration and verifies.
const MINIMUM_PGBOUNCER_VERSION: [u32; 3] = [1, 21, 0];

fn parse_version(value: &str) -> Result<String, PgTestHarnessError> {
	let numbers: Option<Vec<u32>> = value
		.split('.')
		.map(|part| {
			part.bytes()
				.all(|byte| byte.is_ascii_digit())
				.then(|| part.parse().ok())
				.flatten()
		})
		.collect();
	let Some(numbers) = numbers.filter(|numbers| numbers.len() == 3) else {
		return Err(config_error(
			"expected_pgbouncer_version must have major.minor.patch form",
		));
	};
	if numbers.as_slice() < MINIMUM_PGBOUNCER_VERSION.as_slice() {
		return Err(config_error(
			"expected_pgbouncer_version must be at least 1.21.0, the first release with max_prepared_statements, which the harness sets",
		));
	}
	Ok(value.to_owned())
}

fn parse_image(value: &str, name: &str) -> Result<ImageReference, PgTestHarnessError> {
	let invalid = || {
		config_error(format!(
			"{name} must be NAME:TAG or NAME[:TAG]@sha256:DIGEST without whitespace or NUL"
		))
	};
	let (named, digest) = match value.split_once('@') {
		Some((named, digest)) => {
			let hex = digest
				.strip_prefix(crate::contract::IMAGE_DIGEST_PREFIX)
				.ok_or_else(invalid)?;
			if hex.len() != 64
				|| !hex
					.bytes()
					.all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
			{
				return Err(invalid());
			}
			(named, Some(digest))
		}
		None => (value, None),
	};
	let image_name = match named.rsplit_once(':') {
		Some((image_name, tag)) if !tag.contains('/') => {
			if tag.is_empty()
				|| tag.len() > 128
				|| tag.starts_with(['.', '-'])
				|| !tag
					.bytes()
					.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
			{
				return Err(invalid());
			}
			image_name
		}
		_ if digest.is_some() => named,
		_ => return Err(invalid()),
	};
	// Only a registry prefix may contain a port or an IPv6 address. The
	// container runtime checks the remaining repository naming rules.
	if image_name.split('/').enumerate().any(|(i, part)| {
		part.is_empty()
			|| part == "."
			|| part == ".."
			|| !part.bytes().all(|b| {
				b.is_ascii_alphanumeric()
					|| matches!(b, b'_' | b'.' | b'-')
					|| (i == 0 && image_name.contains('/') && matches!(b, b':' | b'[' | b']'))
			})
	}) {
		return Err(invalid());
	}
	Ok(ImageReference {
		reference: match digest {
			Some(digest) => format!("{image_name}@{digest}"),
			None => value.to_owned(),
		},
	})
}
