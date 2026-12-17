//! Shared token bucket configuration for keyed rate limiters and throttlers.

use std::num::NonZeroU32;
use std::time::Duration;

use primitives_rs::rate_limit::token_bucket;

use super::gates::policy::invalid_activity;
use crate::fleet::gates::{
	biased_duration_to_pg_micros as gates_biased_duration_to_pg_micros,
	decode_u128_be as gates_decode_u128_be,
};
use crate::kv::{MIN_TTL, Ttl};
use crate::{InvalidInputError, ParanoidError};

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
	/// Positive refill interval with nanosecond precision. Elapsed database time
	/// is measured in microseconds. The time from empty to full, rounded up,
	/// may not exceed [`crate::kv::MAX_TTL`]. The interval itself can be
	/// longer when each interval supplies more than the bucket capacity.
	/// During V1 coexistence, throttlers require whole microseconds and
	/// both the interval and refill must fit [`crate::fleet::MAX_SETTINGS_DURATION`].
	pub interval: Duration,
}

impl RateLimit {
	pub(crate) fn bucket(self) -> Result<token_bucket::Config, InvalidInputError> {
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
		let refill = empty.time_until_full();
		if refill > crate::kv::MAX_TTL {
			return Err(InvalidInputError::new(
				"rate.interval",
				"full refill time exceeds the supported bucket lifetime",
			));
		}
		Ok(config)
	}
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedRateLimit(pub(crate) primitives_rs::rate_limit::token_bucket::Config);

impl ResolvedRateLimit {
	pub(crate) fn capacity(self) -> u32 {
		self.0.capacity.get()
	}

	pub(crate) fn tokens_per_interval(self) -> u32 {
		self.0.refill_tokens.get()
	}

	pub(crate) fn interval_micros(self) -> i64 {
		i64::try_from(self.0.refill_period.as_micros())
			.expect("V1 rate validated when opening the policy")
	}
}
pub(super) fn excessive_cost() -> ParanoidError {
	ParanoidError::invalid_input("cost", "token cost exceeds bucket capacity")
}

#[derive(Clone, Copy)]
pub(crate) struct BucketWrite {
	pub(super) credit_units: [u8; 16],
	pub(super) refilled_at: i64,
	pub(crate) expires_at: i64,
}

impl BucketWrite {
	pub(crate) fn from_bucket(
		bucket: &token_bucket::TokenBucket,
		now_micros: i64,
	) -> Result<Self, ParanoidError> {
		let snapshot = bucket.snapshot();
		let refilled_at = biased_duration_to_pg_micros(snapshot.last_time)?;
		let full_ttl = Ttl::expires_after(bucket.time_until_full().max(MIN_TTL))
			.map_err(|_| invalid_activity())?;
		let full_ttl_micros = full_ttl.positive_micros().ok_or_else(invalid_activity)?;
		let min_ttl_micros = Ttl::expires_after(MIN_TTL)
			.map_err(|_| invalid_activity())?
			.positive_micros()
			.ok_or_else(invalid_activity)?;
		let full_expiry = refilled_at
			.checked_add(full_ttl_micros)
			.ok_or_else(invalid_activity)?;
		let min_expiry = now_micros
			.checked_add(min_ttl_micros)
			.ok_or_else(invalid_activity)?;
		Ok(Self {
			credit_units: snapshot.credit_units.to_be_bytes(),
			refilled_at,
			expires_at: full_expiry.max(min_expiry),
		})
	}
}

fn biased_duration_to_pg_micros(duration: Duration) -> Result<i64, ParanoidError> {
	gates_biased_duration_to_pg_micros(duration).ok_or_else(invalid_activity)
}

pub(super) fn decode_u128_be(bytes: &[u8]) -> Result<u128, ParanoidError> {
	gates_decode_u128_be(bytes).ok_or_else(invalid_activity)
}

/// Converts a live bucket from an older configuration generation into `new_config`.
///
/// Advances refill under `old_config` up to `now` (never moving time backwards), then rescales
/// remaining credit monotonically with floor rounding and clamps to `new_config.capacity`. This
/// never creates credit on a generation upgrade.
pub(super) fn convert_bucket_to_config(
	old_config: token_bucket::Config,
	old_snapshot: token_bucket::Snapshot,
	new_config: token_bucket::Config,
	now: Duration,
) -> Result<token_bucket::TokenBucket, ParanoidError> {
	let mut old_bucket = token_bucket::TokenBucket::from_snapshot(old_config, old_snapshot)
		.map_err(|_| invalid_activity())?;
	if old_config == new_config {
		return Ok(old_bucket);
	}
	old_bucket.refill(now);
	let refilled = old_bucket.snapshot();
	let new_credit_units = rescale_credit_units_floor(
		refilled.credit_units,
		old_config.refill_period.as_nanos(),
		new_config.capacity,
		new_config.refill_period.as_nanos(),
	);
	token_bucket::TokenBucket::from_snapshot(
		new_config,
		token_bucket::Snapshot {
			credit_units: new_credit_units,
			last_time: refilled.last_time,
		},
	)
	.map_err(|_| invalid_activity())
}

fn rescale_credit_units_floor(
	old_credit_units: u128,
	old_period_nanos: u128,
	new_capacity: NonZeroU32,
	new_period_nanos: u128,
) -> u128 {
	debug_assert!(old_period_nanos > 0);
	debug_assert!(new_period_nanos > 0);
	let whole_tokens = old_credit_units / old_period_nanos;
	let cap_tokens = u128::from(new_capacity.get());
	if whole_tokens >= cap_tokens {
		return cap_tokens * new_period_nanos;
	}
	if old_period_nanos == new_period_nanos {
		return old_credit_units;
	}
	let fractional_token_credit_units = old_credit_units % old_period_nanos;
	whole_tokens * new_period_nanos
		+ mul_div_floor_u128(
			fractional_token_credit_units,
			new_period_nanos,
			old_period_nanos,
		)
}

/// Computes `floor(a * b / d)` exactly without overflow for `0 <= a < d` and `d > 0`.
fn mul_div_floor_u128(a: u128, b: u128, d: u128) -> u128 {
	debug_assert!(d > 0);
	debug_assert!(a < d);
	if a == 0 || b == 0 {
		return 0;
	}
	if let Some(prod) = a.checked_mul(b) {
		return prod / d;
	}
	let (lo, hi) = a.carrying_mul(b, 0);
	debug_assert!(hi < d);
	let mut remainder = hi;
	let mut quotient = 0u128;
	for shift in (0..128).rev() {
		let carry = remainder >> 127;
		remainder = (remainder << 1) | ((lo >> shift) & 1);
		if carry != 0 || remainder >= d {
			remainder = remainder.wrapping_sub(d);
			quotient |= 1u128 << shift;
		}
	}
	quotient
}
