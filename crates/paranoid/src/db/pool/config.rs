use crate::InvalidInputError;
use crate::contract::constants::{
	PG_TCP_PORT, PG_URL_QUERY_DBNAME, PG_URL_QUERY_HOST, PG_URL_QUERY_HOSTADDR,
	PG_URL_QUERY_PASSWORD, PG_URL_QUERY_PORT, PG_URL_QUERY_USER, PG_URL_SCHEME_POSTGRES,
	PG_URL_SCHEME_POSTGRESQL,
};
use crate::db::wire::{ConnectOptions, TransportSecurity};
use secrecy::{ExposeSecret, SecretString};
use std::time::Duration;

const MAX_CLIENT_CONNECTION_CHECK_INTERVAL_MILLIS: u32 = i32::MAX as u32;

/// Pool configuration for Paranoid-owned Postgres connections.
///
/// Every field is a choice that the application makes. `database_url` carries only the
/// connection's identity and credentials: its host, port, database, user, and password,
/// including the `host`, `hostaddr`, `port`, `dbname`, `user`, and `password` query
/// parameters. Provide each field exactly once, with optional port, password and
/// address override. Use UTF-8 percent encoding for reserved characters.
/// A URL that carries any other query parameter, such as `sslmode`,
/// `sslrootcert`, `application_name`, `connect_timeout`, or `options`, is rejected with
/// [`InvalidInputError`]. The rejection never shows the URL.
///
/// The URL and this configuration are authoritative. Paranoid reads no
/// environment or password files and logs neither credentials nor statements.
/// Password authentication uses SCRAM-SHA-256 with channel binding when offered
/// over TLS. A plain password request is honored only over verified TLS. The
/// driver rejects MD5 and never downgrades transport security.
#[derive(Clone, Debug)]
pub struct PoolConfig {
	/// Postgres connection URL: identity and credentials only.
	pub database_url: SecretString,
	/// How the connection uses TLS.
	pub tls: DatabaseTls,
	/// Postgres application name. It must be non-empty and must not contain null bytes.
	pub application_name: String,
	/// Maximum number of open pool connections.
	///
	/// A transaction that the application holds keeps one connection until it ends. An
	/// operation that runs independently of that transaction, such as a guard or its heartbeat,
	/// a worker, a cron, or an operation that takes the pool itself, needs a connection of its
	/// own from the same pool. The application must choose a value that leaves a connection for
	/// that work while its transactions hold theirs. When no connection is free, the work waits
	/// for `acquire_timeout` and then fails.
	pub max_connections: u32,
	/// Minimum total number of open pool connections to maintain.
	pub min_connections: u32,
	/// Maximum time to wait when acquiring or opening a connection.
	pub acquire_timeout: Duration,
	/// Maximum time an idle connection may remain in the pool; `None` keeps idle connections
	/// until the pool closes or they reach their maximum lifetime.
	pub idle_timeout: Option<Duration>,
	/// Maximum lifetime for a pooled connection; `None` places no limit on it.
	pub max_lifetime: Option<Duration>,
	/// How often PostgreSQL checks, while a statement of a Paranoid-owned transaction runs or
	/// waits, that the client's connection is still open. Paranoid sets
	/// `client_connection_check_interval` with `SET LOCAL` in the same round trip as the
	/// `BEGIN` of every transaction that it owns, read-only and read-write.
	///
	/// An operation that the caller abandons closes its connection (see [`Tx`](super::Tx)).
	/// PostgreSQL then ends that connection's backend, including a backend that waits for a lock,
	/// within this interval, so the backend does not outlive the operation and no second
	/// connection is needed to cancel it. A statement of an abandoned operation therefore ends
	/// within the interval, not at once. A shorter interval ends it sooner and makes PostgreSQL
	/// check the connection more often.
	///
	/// The value must be a whole number of milliseconds from 1 millisecond to
	/// 2,147,483,647 milliseconds. The setting does not cover application SQL that runs on a
	/// bare `&Pool` outside a transaction: that statement runs without a Paranoid-owned
	/// transaction, so it keeps the connection's own setting.
	pub client_connection_check_interval: Duration,
}

impl PoolConfig {
	/// Checks that every field and the database URL form a valid pooler-safe pool configuration
	/// without opening a database connection.
	pub fn validate(&self) -> Result<(), InvalidInputError> {
		validate_and_build_connect_options(self).map(|_| ())
	}
}

fn invalid_pool_config(reason: &'static str) -> InvalidInputError {
	InvalidInputError::new(
		"pool_config",
		format!("invalid Postgres pool configuration: {reason}"),
	)
}

fn invalid_database_url() -> InvalidInputError {
	InvalidInputError::new("database_url", "invalid Postgres database URL")
}

/// How a Paranoid-owned Postgres connection uses TLS.
///
/// The TLS-enabled variants require encryption and never retry without it.
/// Both verifying variants check the server name. Select exactly one trust store.
/// Neither variant reads a file named in the URL or adds system roots.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DatabaseTls {
	/// Plaintext. Use it only where the transport is otherwise protected, such as a local
	/// socket in development.
	Disabled,
	/// TLS that encrypts the connection without authenticating the server. An attacker who
	/// can intercept the connection can impersonate the server, so this variant protects
	/// against passive observers only.
	DangerousSkipServerVerification,
	/// Verifies the server name and requires a certificate chain to one
	/// of the supplied roots.
	VerifyFull {
		/// One or more PEM-encoded X.509 certificates. Only these roots are trusted.
		root_certificates: Vec<u8>,
	},
	/// TLS that verifies that the server's certificate chains to one of the public root
	/// certificates from WebPKI, and that the certificate matches the host name of
	/// the URL. Use it for a server with a certificate from a public certificate authority.
	VerifyFullWithPublicRoots,
}

pub(super) fn validate_and_build_connect_options(
	config: &PoolConfig,
) -> Result<ConnectOptions, InvalidInputError> {
	validate_pg_pool_fields(config)?;
	connection_options(&config.database_url, &config.application_name, &config.tls)
}

pub(in crate::db) fn connection_options(
	database_url: &SecretString,
	application_name: &str,
	tls: &DatabaseTls,
) -> Result<ConnectOptions, InvalidInputError> {
	if application_name.trim().is_empty() || application_name.as_bytes().contains(&0) {
		return Err(invalid_pool_config(
			"application_name must contain a visible character and must not contain null bytes",
		));
	}
	let (url, authority_password) = parse_database_url_identity(database_url.expose_secret())?;
	// Resolve each field once, so no endpoint, username or credential can
	// silently override another. The URL parser preserves escaped authority fields.
	let mut host = url.host_str().map(percent_decode_utf8).transpose()?;
	let mut port = url.port();
	let mut hostaddr = None;
	let mut user = (!url.username().is_empty())
		.then(|| percent_decode_utf8(url.username()))
		.transpose()?;
	let mut password = authority_password.map(percent_decode_utf8).transpose()?;
	let mut database = url
		.path()
		.strip_prefix('/')
		.filter(|part| !part.is_empty())
		.map(percent_decode_utf8)
		.transpose()?;
	// This URI uses percent encoding. Form decoding would turn '+' into a space.
	for pair in url.query().into_iter().flat_map(|query| query.split('&')) {
		let (name, value) = pair.split_once('=').ok_or_else(invalid_database_url)?;
		let name = percent_decode_utf8(name)?;
		let value = percent_decode_utf8(value)?;
		let replaced = match name.as_ref() {
			PG_URL_QUERY_HOST => host.replace(value).is_some(),
			PG_URL_QUERY_HOSTADDR => hostaddr
				.replace(
					value
						.parse::<std::net::IpAddr>()
						.map_err(|_| invalid_database_url())?,
				)
				.is_some(),
			PG_URL_QUERY_PORT => port
				.replace(value.parse::<u16>().map_err(|_| invalid_database_url())?)
				.is_some(),
			PG_URL_QUERY_DBNAME => database.replace(value).is_some(),
			PG_URL_QUERY_USER => user.replace(value).is_some(),
			PG_URL_QUERY_PASSWORD => password.replace(value).is_some(),
			_ => {
				return Err(invalid_pool_config(
					"database_url accepts only host, hostaddr, port, dbname, user and password parameters",
				));
			}
		};
		if replaced {
			return Err(invalid_pool_config(
				"database_url must not specify an identity field more than once",
			));
		}
	}

	let user = user
		.filter(|s| !s.is_empty())
		.ok_or_else(|| invalid_pool_config("database_url must name the user"))?;
	let database = database
		.filter(|s| !s.is_empty())
		.ok_or_else(|| invalid_pool_config("database_url must name the database"))?;
	if port == Some(0) {
		return Err(invalid_pool_config("database_url port must be nonzero"));
	}
	let host = match host.as_deref() {
		Some("") => return Err(invalid_pool_config("database_url host must not be empty")),
		Some(name) if name.starts_with('/') => {
			if !cfg!(unix) || hostaddr.is_some() || !matches!(tls, DatabaseTls::Disabled) {
				return Err(invalid_pool_config(
					"a Unix socket requires a Unix platform, no hostaddr, and TLS disabled",
				));
			}
			name.to_owned()
		}
		Some(name) => name
			.strip_prefix('[')
			.and_then(|part| part.strip_suffix(']'))
			.unwrap_or(name)
			.to_owned(),
		None => {
			let ip =
				hostaddr.ok_or_else(|| invalid_pool_config("database_url must name the host"))?;
			if matches!(
				tls,
				DatabaseTls::VerifyFull { .. } | DatabaseTls::VerifyFullWithPublicRoots
			) {
				return Err(invalid_pool_config(
					"verified TLS requires a host for certificate verification",
				));
			}
			ip.to_string()
		}
	};
	if !matches!(tls, DatabaseTls::Disabled)
		&& rustls_pki_types::ServerName::try_from(host.as_str()).is_err()
	{
		return Err(invalid_pool_config("invalid TLS server name"));
	}
	Ok(ConnectOptions {
		host,
		hostaddr,
		port: port.unwrap_or(PG_TCP_PORT),
		user: user.into_owned(),
		database: database.into_owned(),
		password: password.map(|password| SecretString::from(password.into_owned())),
		application_name: application_name.to_owned(),
		tls: TransportSecurity::try_from(tls)?,
	})
}

fn percent_decode_utf8(text: &str) -> Result<std::borrow::Cow<'_, str>, InvalidInputError> {
	percent_encoding::percent_decode_str(text)
		.decode_utf8()
		.map_err(|_| invalid_database_url())
}

/// The validated interval in milliseconds, which PostgreSQL's setting takes.
pub(super) fn client_connection_check_interval_millis(config: &PoolConfig) -> u32 {
	u32::try_from(config.client_connection_check_interval.as_millis())
		.expect("PoolConfig validation bounds the interval")
}

fn validate_pg_pool_fields(config: &PoolConfig) -> Result<(), InvalidInputError> {
	let interval = config.client_connection_check_interval;
	if !interval.subsec_nanos().is_multiple_of(1_000_000)
		|| interval.is_zero()
		|| interval.as_millis() > u128::from(MAX_CLIENT_CONNECTION_CHECK_INTERVAL_MILLIS)
	{
		return Err(invalid_pool_config(
			"client_connection_check_interval must be a whole number of milliseconds from 1 to 2147483647",
		));
	}
	if config.max_connections as usize > tokio::sync::Semaphore::MAX_PERMITS {
		return Err(invalid_pool_config(
			"max_connections exceeds the platform limit",
		));
	}
	if config.max_connections == 0 {
		return Err(invalid_pool_config("max_connections must be at least 1"));
	}
	if config.min_connections > config.max_connections {
		return Err(invalid_pool_config(
			"min_connections must not exceed max_connections",
		));
	}
	for (field, timeout) in [
		("acquire_timeout", Some(config.acquire_timeout)),
		("idle_timeout", config.idle_timeout),
		("max_lifetime", config.max_lifetime),
	] {
		if let Some(duration) = timeout
			&& (duration.is_zero() || primitives_rs::time::Deadline::new_after(duration).is_err())
		{
			return Err(InvalidInputError::new(
				field,
				format!("{field} must be positive and fit the local monotonic clock"),
			));
		}
	}
	if config.database_url.expose_secret().trim().is_empty() {
		return Err(invalid_pool_config("database_url must not be empty"));
	}
	Ok(())
}

impl TryFrom<&DatabaseTls> for TransportSecurity {
	type Error = InvalidInputError;
	fn try_from(mode: &DatabaseTls) -> Result<Self, Self::Error> {
		match mode {
			DatabaseTls::Disabled => Ok(Self::Plaintext),
			DatabaseTls::DangerousSkipServerVerification => Ok(Self::Unverified),
			DatabaseTls::VerifyFullWithPublicRoots => Ok(Self::Verified(std::sync::Arc::new(
				rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
			))),
			DatabaseTls::VerifyFull { root_certificates } => trusted_roots(root_certificates)
				.map(|roots| Self::Verified(std::sync::Arc::new(roots))),
		}
	}
}

fn trusted_roots(root_certificates: &[u8]) -> Result<rustls::RootCertStore, InvalidInputError> {
	use crate::contract::constants::{PG_TLS_CERTIFICATE_BEGIN, PG_TLS_CERTIFICATE_END};
	use rustls_pki_types::{CertificateDer, pem::PemObject};
	let mut store = rustls::RootCertStore::empty();
	// A PEM iterator silently skips unrelated sections and arbitrary text.
	// A trust bundle must account for every non-whitespace byte supplied.
	let invalid = || {
		invalid_pool_config("root_certificates must contain only PEM-encoded X.509 certificates")
	};
	let mut remaining = root_certificates.trim_ascii();
	while !remaining.is_empty() {
		let mut lines = remaining.split_inclusive(|byte| *byte == b'\n');
		let header = lines.next().ok_or_else(invalid)?;
		if header.trim_ascii_end() != PG_TLS_CERTIFICATE_BEGIN {
			return Err(invalid());
		}
		let mut end = header.len();
		loop {
			let line = lines.next().ok_or_else(invalid)?;
			end += line.len();
			if line.trim_ascii_end() == PG_TLS_CERTIFICATE_END {
				break;
			}
			if !line.iter().all(|byte| {
				byte.is_ascii_alphanumeric()
					|| byte.is_ascii_whitespace()
					|| matches!(byte, b'+' | b'/' | b'=')
			}) {
				return Err(invalid());
			}
		}
		let (block, rest) = remaining.split_at(end);
		let certificate = CertificateDer::from_pem_slice(block).map_err(|_| invalid())?;
		store.add(certificate).map_err(|_| invalid())?;
		remaining = rest.trim_ascii_start();
	}
	if store.is_empty() {
		return Err(invalid_pool_config(
			"root_certificates must contain at least one PEM-encoded X.509 certificate",
		));
	}
	Ok(store)
}

/// Parse without including any URL component in diagnostics.
fn parse_database_url_identity(
	database_url: &str,
) -> Result<(url::Url, Option<&str>), InvalidInputError> {
	// Reject inputs that URL normalization or lossy form decoding would change.
	// In particular, a path like /tenant/../other must never select "other".
	if database_url.trim() != database_url || database_url.bytes().any(|b| b.is_ascii_control()) {
		return Err(invalid_database_url());
	}
	for (offset, _) in database_url.match_indices('%') {
		if !database_url
			.as_bytes()
			.get(offset + 1..offset + 3)
			.is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))
		{
			return Err(invalid_database_url());
		}
	}
	if percent_decode_utf8(database_url)?.contains('\0') {
		return Err(invalid_database_url());
	}
	let (scheme, after_scheme) = database_url
		.split_once(':')
		.ok_or_else(invalid_database_url)?;
	if !scheme.eq_ignore_ascii_case(PG_URL_SCHEME_POSTGRES)
		&& !scheme.eq_ignore_ascii_case(PG_URL_SCHEME_POSTGRESQL)
	{
		return Err(invalid_pool_config(
			"database_url must use the postgres or postgresql scheme",
		));
	}
	let identity = after_scheme
		.strip_prefix("//")
		.ok_or_else(invalid_database_url)?;
	let endpoint = identity.split('?').next().expect("one segment");
	if let Some((_, path)) = endpoint.split_once('/')
		&& (path.contains('/') || matches!(percent_decode_utf8(path)?.as_ref(), "." | ".."))
	{
		return Err(invalid_pool_config(
			"database_url must have a single database name as its path",
		));
	}
	let url = url::Url::parse(database_url).map_err(|_| invalid_database_url())?;
	if url.fragment().is_some() {
		return Err(invalid_pool_config(
			"database_url must not contain a fragment",
		));
	}
	// Parsing the URL normalizes an explicit empty password to omission.
	// Decode the original field so it still counts in duplicate checks.
	let authority = endpoint.split('/').next().expect("one segment");
	let password = authority
		.rsplit_once('@')
		.and_then(|(userinfo, _)| userinfo.split_once(':'))
		.map(|(_, password)| password);
	Ok((url, password))
}
