use super::{DriverError, Transport};
use crate::contract::constants::*;
use bytes::BytesMut;
use postgres_protocol::message::frontend;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{self, WebPkiSupportedAlgorithms};
use rustls::{ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use sha2::{Digest, Sha256, Sha384, Sha512};
use spki::{
	AlgorithmIdentifierRef,
	der::{self, Decode, Reader, TagMode, TagNumber, asn1::AnyRef},
};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug)]
struct UnverifiedServer(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for UnverifiedServer {
	fn verify_server_cert(
		&self,
		_: &CertificateDer<'_>,
		_: &[CertificateDer<'_>],
		_: &ServerName<'_>,
		_: &[u8],
		_: UnixTime,
	) -> Result<ServerCertVerified, Error> {
		Ok(ServerCertVerified::assertion())
	}

	fn verify_tls12_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		signature: &DigitallySignedStruct,
	) -> Result<HandshakeSignatureValid, Error> {
		crypto::verify_tls12_signature(message, cert, signature, &self.0)
	}

	fn verify_tls13_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		signature: &DigitallySignedStruct,
	) -> Result<HandshakeSignatureValid, Error> {
		crypto::verify_tls13_signature(message, cert, signature, &self.0)
	}

	fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
		self.0.supported_schemes()
	}
}

/// A verified session uses exactly the root store accepted during configuration.
pub(in crate::db) enum TransportSecurity {
	Plaintext,
	Unverified,
	Verified(Arc<RootCertStore>),
}

pub(super) enum Peer {
	Plaintext,
	Tls {
		certificate: CertificateDer<'static>,
		verified: bool,
	},
}

fn tls_error(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> DriverError {
	DriverError::Tls(error.into())
}

pub(super) async fn negotiate(
	mut socket: Transport,
	tls: &TransportSecurity,
	host: &str,
) -> Result<(Transport, Peer), DriverError> {
	if matches!(tls, TransportSecurity::Plaintext) {
		return Ok((socket, Peer::Plaintext));
	}
	let server_name = ServerName::try_from(host.to_owned()).map_err(tls_error)?;
	let provider = crypto::aws_lc_rs::default_provider();
	let algorithms = provider.signature_verification_algorithms;
	let builder = ClientConfig::builder_with_provider(Arc::new(provider))
		.with_safe_default_protocol_versions()
		.map_err(tls_error)?;
	let (config, verified) = match tls {
		TransportSecurity::Plaintext => unreachable!("plaintext handled before negotiation"),
		TransportSecurity::Verified(roots) => (
			builder
				.with_root_certificates(Arc::clone(roots))
				.with_no_client_auth(),
			true,
		),
		TransportSecurity::Unverified => (
			builder
				.dangerous()
				.with_custom_certificate_verifier(Arc::new(UnverifiedServer(algorithms)))
				.with_no_client_auth(),
			false,
		),
	};
	let mut request = BytesMut::new();
	frontend::ssl_request(&mut request);
	socket.write_all(&request).await?;
	if socket.read_u8().await? != PG_SSL_ACCEPT {
		return Err(tls_error("PostgreSQL refused TLS"));
	}
	let stream = tokio_rustls::TlsConnector::from(Arc::new(config))
		.connect(server_name, socket)
		.await
		.map_err(tls_error)?;
	let certificate = stream
		.get_ref()
		.1
		.peer_certificates()
		.and_then(|chain| chain.first())
		.ok_or_else(|| tls_error("missing PostgreSQL peer certificate"))?
		.clone();
	Ok((
		Box::new(stream),
		Peer::Tls {
			certificate,
			verified,
		},
	))
}

// Channel binding hashes the entire leaf certificate with the digest of its
// signature, independently of the negotiated TLS cipher suite.
pub(super) fn server_endpoint(certificate: &[u8]) -> Result<Vec<u8>, DriverError> {
	let signature = AnyRef::from_der(certificate)
		.and_then(|outer| {
			outer.sequence(|fields| -> der::Result<_> {
				let _tbs = AnyRef::decode(fields)?;
				let signature = AlgorithmIdentifierRef::decode(fields)?;
				let _bits = AnyRef::decode(fields)?;
				Ok(signature)
			})
		})
		.map_err(tls_error)?;
	let mut algorithm = signature.oid.to_string();
	if algorithm == RSA_PSS {
		let parameters = signature
			.parameters
			.ok_or_else(|| tls_error("missing RSA-PSS parameters"))?;
		let hash = parameters
			.sequence(|fields| -> der::Result<_> {
				let hash = fields.context_specific::<AlgorithmIdentifierRef<'_>>(
					TagNumber(0),
					TagMode::Explicit,
				)?;
				while !fields.is_finished() {
					let _ = AnyRef::decode(fields)?;
				}
				Ok(hash)
			})
			.map_err(tls_error)?;
		algorithm = hash
			.ok_or_else(|| tls_error("missing RSA-PSS hash"))?
			.oid
			.to_string();
	}
	match algorithm.as_str() {
		RSA_SHA256 | ECDSA_SHA256 | ED25519 | HASH_SHA256 => {
			Ok(Sha256::digest(certificate).to_vec())
		}
		RSA_SHA384 | ECDSA_SHA384 | HASH_SHA384 => Ok(Sha384::digest(certificate).to_vec()),
		RSA_SHA512 | ECDSA_SHA512 | HASH_SHA512 => Ok(Sha512::digest(certificate).to_vec()),
		_ => Err(tls_error("unsupported PostgreSQL channel binding digest")),
	}
}
