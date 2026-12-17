use std::fmt;
use std::sync::Arc;

use crate::contract::{DEPENDENCY_KEY_ENCODING_VERSION, NATIVE_DEPENDENCY_NAMESPACE_LENGTH};

/// An exact domain dependency, including a missing value, membership of a
/// collection, or a permission. Include every dimension (tenant, scope, etc.)
/// that distinguishes independent changes. Use a new namespace when changing
/// meaning, and keep writers touching all active versions during coexistence.
///
/// The encoding is a version byte, a one-byte UTF-8 namespace length, the
/// namespace, and the remaining identity bytes. Provider-native keys occupy a
/// disjoint space. Debug output omits both namespace and identity.
#[derive(Clone, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DependencyKey(Arc<[u8]>);

/// A dependency key cannot be represented by this protocol.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DependencyKeyError {
	/// The namespace is empty, too long, or malformed.
	InvalidNamespace,
	/// The identity exceeds the encoding's bound.
	IdentityTooLong,
	/// The framing is incomplete or for an unsupported encoding version.
	InvalidEncoding,
}

impl std::error::Error for DependencyKeyError {}

impl fmt::Display for DependencyKeyError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::InvalidNamespace => "a dependency namespace must be 1 to 255 UTF-8 bytes",
			Self::IdentityTooLong => "a dependency identity may contain at most 4096 bytes",
			Self::InvalidEncoding => "invalid or unsupported dependency key encoding",
		})
	}
}

impl DependencyKey {
	/// Builds an application key from a 1..=255 byte namespace and up to
	/// 4096 bytes of identity. Empty identities are useful for whole sets.
	pub fn new(namespace: &str, identity: &[u8]) -> Result<Self, DependencyKeyError> {
		if namespace.is_empty() {
			return Err(DependencyKeyError::InvalidNamespace);
		}
		Self::encode(namespace, identity)
	}

	#[doc(hidden)]
	pub fn native(identity: &[u8]) -> Result<Self, DependencyKeyError> {
		Self::encode("", identity)
	}

	fn encode(namespace: &str, identity: &[u8]) -> Result<Self, DependencyKeyError> {
		let length =
			u8::try_from(namespace.len()).map_err(|_| DependencyKeyError::InvalidNamespace)?;
		if identity.len() > super::MAX_DEPENDENCY_IDENTITY_BYTES {
			return Err(DependencyKeyError::IdentityTooLong);
		}
		let mut bytes = Vec::with_capacity(2 + namespace.len() + identity.len());
		bytes.extend_from_slice(&[DEPENDENCY_KEY_ENCODING_VERSION, length]);
		bytes.extend_from_slice(namespace.as_bytes());
		bytes.extend_from_slice(identity);
		Ok(Self(bytes.into()))
	}

	/// Decodes the canonical binary representation, rejecting other versions.
	pub fn from_bytes(bytes: &[u8]) -> Result<Self, DependencyKeyError> {
		let [DEPENDENCY_KEY_ENCODING_VERSION, length, body @ ..] = bytes else {
			return Err(DependencyKeyError::InvalidEncoding);
		};
		let (namespace, identity) = body
			.split_at_checked(usize::from(*length))
			.ok_or(DependencyKeyError::InvalidEncoding)?;
		let namespace =
			str::from_utf8(namespace).map_err(|_| DependencyKeyError::InvalidNamespace)?;
		Self::encode(namespace, identity)
	}

	/// Canonical binary representation suitable for bytewise comparison.
	pub fn as_bytes(&self) -> &[u8] {
		&self.0
	}

	/// The application namespace, or `None` for a provider-native key.
	pub fn namespace(&self) -> Option<&str> {
		let length = self.0[1];
		(length != NATIVE_DEPENDENCY_NAMESPACE_LENGTH).then(|| {
			str::from_utf8(&self.0[2..2 + usize::from(length)]).expect("validated namespace")
		})
	}

	/// The exact identity bytes following the namespace.
	pub fn identity(&self) -> &[u8] {
		&self.0[2 + usize::from(self.0[1])..]
	}
}

impl fmt::Debug for DependencyKey {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("DependencyKey")
			.field("byte_len", &self.0.len())
			.finish_non_exhaustive()
	}
}
