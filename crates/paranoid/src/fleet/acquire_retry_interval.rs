//! Validated fixed retry interval for waiting Semaphore and Throttler acquisitions.

use std::time::Duration;

use super::acquire_retry_jitter::acquire_retry_jitter;
use crate::invalid_input::InvalidInputError;

/// A validated positive fixed delay between waiting acquisition attempts for
/// [`PgSemaphore`](crate::fleet::PgSemaphore) and [`PgThrottler`](crate::fleet::PgThrottler).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PgAcquireRetryInterval {
	duration: Duration,
}

impl PgAcquireRetryInterval {
	/// Validates a positive base interval whose full ±25% jitter range fits the local clock.
	pub fn new(duration: Duration) -> Result<Self, InvalidInputError> {
		if duration.is_zero() {
			return Err(InvalidInputError::new(
				"acquire_retry_interval",
				"acquire retry interval must be positive",
			));
		}
		if primitives_rs::time::Deadline::new_after(
			acquire_retry_jitter(duration, None).upper_bound(),
		)
		.is_err()
		{
			return Err(InvalidInputError::new(
				"acquire_retry_interval",
				"jittered acquire retry interval exceeds the local monotonic clock domain",
			));
		}
		Ok(Self { duration })
	}

	/// The validated retry interval as a [`Duration`].
	pub const fn as_duration(self) -> Duration {
		self.duration
	}
}
