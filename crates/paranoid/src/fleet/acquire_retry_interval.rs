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
	/// Require a positive interval. Its full ±25% jitter range must fit both
	/// the local clock and a durable retry on the PostgreSQL clock.
	pub fn new(duration: Duration) -> Result<Self, InvalidInputError> {
		if duration.is_zero() {
			return Err(InvalidInputError::new(
				"acquire_retry_interval",
				"acquire retry interval must be positive",
			));
		}
		let upper_bound = acquire_retry_jitter(duration, None).upper_bound();
		if upper_bound > crate::contract::constants::MAX_DATABASE_DELAY {
			return Err(InvalidInputError::new(
				"acquire_retry_interval",
				"jittered acquire retry interval exceeds the database clock domain",
			));
		}
		if primitives_rs::time::Deadline::new_after(upper_bound).is_err() {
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
