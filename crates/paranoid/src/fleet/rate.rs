//! Shared token bucket configuration for keyed rate limiters and throttlers.

use std::num::NonZeroU32;
use std::time::Duration;

use primitives_rs::rate_limit::token_bucket;

use crate::InvalidInputError;

/// A token bucket starts full and gains `tokens_per_interval` tokens over each `interval`.
/// A keyed rate limiter requires an explicit cost for each charge. A throttler charges one
/// token unless the application sets [another cost](super::PgThrottler::with_rate_limit_cost).
/// Releasing a permit never returns its tokens, even if the task never runs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RateLimit {
	/// Maximum burst in tokens, from one through `i32::MAX`.
	pub capacity: u32,
	/// Tokens per refill interval, from one through `i32::MAX`.
	pub tokens_per_interval: u32,
	/// Positive refill interval. Throttlers require whole microseconds. Keyed rate
	/// limiters preserve nanoseconds. Both observe elapsed database time in microseconds.
	pub interval: Duration,
}

impl RateLimit {
	pub(super) fn bucket(self) -> Result<(token_bucket::Config, Duration), InvalidInputError> {
		let tokens = |field, value| {
			NonZeroU32::new(value)
				.filter(|n| n.get() <= i32::MAX as u32)
				.ok_or_else(|| {
					InvalidInputError::new(
						field,
						format!("{field} must be between 1 and {}", i32::MAX),
					)
				})
		};
		let config = token_bucket::Config {
			capacity: tokens("rate.capacity", self.capacity)?,
			refill_tokens: tokens("rate.tokens_per_interval", self.tokens_per_interval)?,
			refill_period: self.interval,
		};
		let empty = token_bucket::TokenBucket::from_snapshot(
			config,
			token_bucket::Snapshot {
				credit_units: 0,
				last_time: Duration::ZERO,
			},
		)
		.map_err(|error| InvalidInputError::new("rate.interval", error.to_string()))?;
		Ok((config, empty.time_until_full()))
	}
}
