use super::TransportSecurity;
use super::tls::{self, Peer};
use super::{Connection, DriverError, Session, Transport};
use crate::contract::constants::*;
use bytes::BytesMut;
use fallible_iterator::FallibleIterator;
use postgres_protocol::{
	authentication::sasl::{ChannelBinding, SCRAM_SHA_256, SCRAM_SHA_256_PLUS, ScramSha256},
	message::{backend::Message, frontend},
};
use secrecy::{ExposeSecret, SecretString};
use std::net::IpAddr;
use tokio::io::AsyncWriteExt;
use zeroize::Zeroize;

pub(in crate::db) struct ConnectOptions {
	pub(in crate::db) host: String,
	pub(in crate::db) hostaddr: Option<IpAddr>,
	pub(in crate::db) port: u16,
	pub(in crate::db) user: String,
	pub(in crate::db) password: Option<SecretString>,
	pub(in crate::db) database: String,
	pub(in crate::db) application_name: String,
	pub(in crate::db) tls: TransportSecurity,
}

impl std::fmt::Debug for ConnectOptions {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("ConnectOptions").finish_non_exhaustive()
	}
}

enum Authentication {
	Initial,
	AwaitingChallenge(ScramSha256),
	AwaitingVerifier(ScramSha256),
	AwaitingOk,
	Authenticated,
}

impl ConnectOptions {
	async fn open(&self) -> Result<Transport, DriverError> {
		#[cfg(unix)]
		if self.host.starts_with('/') {
			let socket = std::path::Path::new(&self.host)
				.join(format!("{PG_UNIX_SOCKET_PREFIX}{}", self.port));
			return Ok(Box::new(tokio::net::UnixStream::connect(socket).await?));
		}
		let socket = match self.hostaddr {
			Some(ip) => tokio::net::TcpStream::connect((ip, self.port)).await?,
			None => tokio::net::TcpStream::connect((self.host.as_str(), self.port)).await?,
		};
		socket.set_nodelay(true)?;
		Ok(Box::new(socket))
	}

	fn password(&self) -> Result<&[u8], DriverError> {
		self.password
			.as_ref()
			.map(|pass| pass.expose_secret().as_bytes())
			.ok_or(DriverError::Authentication("server requires a password"))
	}

	pub(in crate::db) async fn connect(&self) -> Result<Connection, DriverError> {
		self.startup(self.open().await?).await
	}

	pub(super) async fn startup(&self, transport: Transport) -> Result<Connection, DriverError> {
		let (socket, peer) = tls::negotiate(transport, &self.tls, &self.host).await?;
		let mut connection = Connection {
			socket,
			buffer: BytesMut::new(),
			session: Session::Unconfirmed,
			created: tokio::time::Instant::now(),
		};
		let mut outgoing = BytesMut::new();
		frontend::startup_message(
			[
				(PG_STARTUP_USER, self.user.as_str()),
				(PG_STARTUP_DATABASE, self.database.as_str()),
				(PG_STARTUP_APPLICATION, self.application_name.as_str()),
				(PG_CLIENT_ENCODING, PG_UTF8),
			],
			&mut outgoing,
		)?;
		let mut remaining = Some(super::CONTROL_RESPONSE_BYTES);
		let mut auth = Authentication::Initial;
		let mut backend_key_received = false;
		let mut client_encoding_received = false;
		loop {
			if !outgoing.is_empty() {
				let sent = connection.socket.write_all(&outgoing).await;
				outgoing.as_mut().zeroize();
				outgoing.clear();
				sent?;
				connection.socket.flush().await?;
			}
			auth = match (
				auth,
				connection
					.drive(&mut super::Output::Sent, &mut remaining)
					.await?,
			) {
				(_, Message::ErrorResponse(error)) => return Err(DriverError::server(error)?),
				(state, Message::NoticeResponse(_)) => state,
				(Authentication::Initial, Message::AuthenticationCleartextPassword) => {
					if !matches!(peer, Peer::Tls { verified: true, .. }) {
						return Err(DriverError::Authentication(
							"a password request requires verified TLS",
						));
					}
					frontend::password_message(self.password()?, &mut outgoing)?;
					Authentication::AwaitingOk
				}
				(Authentication::Initial, Message::AuthenticationSasl(body)) => {
					let methods: Vec<_> = body.mechanisms().collect()?;
					let (method, binding) = match &peer {
						Peer::Tls { certificate, .. } if methods.contains(&SCRAM_SHA_256_PLUS) => (
							SCRAM_SHA_256_PLUS,
							ChannelBinding::tls_server_end_point(tls::server_endpoint(
								certificate,
							)?),
						),
						Peer::Tls { .. } if methods.contains(&SCRAM_SHA_256) => {
							(SCRAM_SHA_256, ChannelBinding::unrequested())
						}
						Peer::Plaintext if methods.contains(&SCRAM_SHA_256) => {
							(SCRAM_SHA_256, ChannelBinding::unsupported())
						}
						_ => return Err(DriverError::Authentication("SCRAM-SHA-256 unavailable")),
					};
					let scram = ScramSha256::new(self.password()?, binding);
					frontend::sasl_initial_response(method, scram.message(), &mut outgoing)?;
					Authentication::AwaitingChallenge(scram)
				}
				(
					Authentication::AwaitingChallenge(mut scram),
					Message::AuthenticationSaslContinue(challenge),
				) => {
					let scram = tokio::task::spawn_blocking(move || {
						scram
							.update(challenge.data())
							.map_err(|_| DriverError::Authentication("invalid SCRAM challenge"))?;
						Ok::<_, DriverError>(scram)
					})
					.await
					.map_err(|_| DriverError::WorkerStopped)??;
					frontend::sasl_response(scram.message(), &mut outgoing)?;
					Authentication::AwaitingVerifier(scram)
				}
				(
					Authentication::AwaitingVerifier(mut scram),
					Message::AuthenticationSaslFinal(proof),
				) => {
					scram
						.finish(proof.data())
						.map_err(|_| DriverError::Authentication("invalid SCRAM verifier"))?;
					Authentication::AwaitingOk
				}
				(
					Authentication::Initial | Authentication::AwaitingOk,
					Message::AuthenticationOk,
				) => Authentication::Authenticated,
				(Authentication::Authenticated, Message::ParameterStatus(status)) => {
					client_encoding_received |= status.name()? == PG_CLIENT_ENCODING;
					super::check_parameter(&status)?;
					Authentication::Authenticated
				}
				(Authentication::Authenticated, Message::BackendKeyData(_))
					if !backend_key_received =>
				{
					// Cancellation drops this socket. A PID or a second TCP connection
					// cannot identify a pooler's current backend without a race.
					backend_key_received = true;
					Authentication::Authenticated
				}
				(Authentication::Authenticated, Message::ReadyForQuery(ready))
					if ready.status() == PG_READY_IDLE && client_encoding_received =>
				{
					connection.session = Session::Idle;
					return Ok(connection);
				}
				_ => return Err(DriverError::Authentication("unsupported startup sequence")),
			};
		}
	}
}
