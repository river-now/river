//! The token proving one worker's claim on one queue job, and its size.

use std::fmt;

use primitives_rs::secret_bytes::SecretToken32;
use subtle::ConstantTimeEq;

use crate::contract::constants as c;
use crate::error::ParanoidError;

/// Size, in bytes, of the random token proving a worker's claim on a job.
pub const WORKER_CLAIM_TOKEN_LEN: usize = 32;

pub(crate) fn hash_claim_token(token: &[u8; WORKER_CLAIM_TOKEN_LEN]) -> [u8; 32] {
	crate::capability::verifier(token, c::QUEUE_CLAIM_TOKEN_HASH_CONTEXT)
}

/// Unforgeable authority for one claim of one queue job.
#[derive(Clone)]
pub struct WorkerClaimToken(SecretToken32);

impl PartialEq for WorkerClaimToken {
	fn eq(&self, other: &Self) -> bool {
		self.0.ct_eq(&other.0).into()
	}
}

impl Eq for WorkerClaimToken {}

impl WorkerClaimToken {
	/// Restores authority from an already parsed, fixed-size persisted token.
	pub(crate) fn from_persisted_bytes(bytes: [u8; WORKER_CLAIM_TOKEN_LEN]) -> Self {
		Self(SecretToken32::from_array(bytes))
	}

	pub(in crate::queue) fn generate() -> Result<Self, ParanoidError> {
		SecretToken32::generate().map(Self).map_err(|error| {
			ParanoidError::internal_with_source("queue claim token generation failed", error)
		})
	}

	pub(crate) fn as_bytes(&self) -> &[u8; WORKER_CLAIM_TOKEN_LEN] {
		self.0.expose_secret()
	}

	pub(in crate::queue) fn hash(&self) -> [u8; 32] {
		hash_claim_token(self.as_bytes())
	}
}

impl fmt::Debug for WorkerClaimToken {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("WorkerClaimToken")
			.field("len", &WORKER_CLAIM_TOKEN_LEN)
			.finish()
	}
}
