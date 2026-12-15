use primitives_rs::secret_bytes::SecretToken32;
use subtle::ConstantTimeEq;

use crate::error::ParanoidError;

use super::fmt;

const FLEET_ACQUISITION_CAPABILITY_LEN: usize = 32;

/// Unforgeable private secret authorizing one Fleet slot or permit acquisition.
///
/// Holder IDs are diagnostic labels and grant no authority. This 32-byte secret token
/// prevents a stale handle from acting on a later acquisition.
#[derive(Clone)]
pub(crate) struct AcquisitionCapability(SecretToken32);

impl PartialEq for AcquisitionCapability {
	fn eq(&self, other: &Self) -> bool {
		self.0.ct_eq(&other.0).into()
	}
}

impl Eq for AcquisitionCapability {}

impl AcquisitionCapability {
	pub(crate) fn generate() -> Result<Self, ParanoidError> {
		let token = SecretToken32::generate().map_err(|error| {
			ParanoidError::internal_with_source(
				"failed to generate a Fleet acquisition capability",
				error,
			)
		})?;
		Ok(Self(token))
	}

	pub(crate) fn as_bytes(&self) -> &[u8; FLEET_ACQUISITION_CAPABILITY_LEN] {
		self.0.expose_secret()
	}
}

impl fmt::Debug for AcquisitionCapability {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("AcquisitionCapability")
			.field("len", &FLEET_ACQUISITION_CAPABILITY_LEN)
			.finish()
	}
}
