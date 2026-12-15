use primitives_rs::random::jitter::{JitterFraction, SymmetricJitter, jitter_duration_symmetric};

use crate::error::ParanoidError;

use super::{Duration, FLEET_ACQUIRE_RETRY_JITTER_FRACTION};

pub(crate) fn acquire_retry_jitter(base_delay: Duration, max: Option<Duration>) -> SymmetricJitter {
	SymmetricJitter {
		base: base_delay,
		fraction: JitterFraction::new(FLEET_ACQUIRE_RETRY_JITTER_FRACTION)
			.expect("valid fleet jitter fraction"),
		max: max.unwrap_or(Duration::MAX),
	}
}

pub(crate) fn generate_jittered_acquire_retry_delay(
	base_delay: Duration,
	max: Option<Duration>,
) -> Result<Duration, ParanoidError> {
	jitter_duration_symmetric(acquire_retry_jitter(base_delay, max)).map_err(|error| {
		ParanoidError::internal_with_source("failed to generate Fleet retry jitter", error)
	})
}
