//! Secure unit floating-point sampling and symmetric duration jitter.

use std::fmt;
use std::time::Duration;

use crate::random::secure_bytes::{RandomError, fill_random_bytes};
use crate::time::duration_from_clamped_secs_f64;

/// A symmetric fractional spread from zero to one inclusive.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JitterFraction(f64);

/// The supplied spread was outside the closed unit interval.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidJitterFraction;

impl fmt::Display for InvalidJitterFraction {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("jitter fraction must be between zero and one inclusive")
	}
}

impl std::error::Error for InvalidJitterFraction {}

impl JitterFraction {
	/// Validates the fractional spread. Zero disables jitter. A fraction of one allows
	/// a delay from zero to twice the base before capping.
	pub const fn new(fraction: f64) -> Result<Self, InvalidJitterFraction> {
		if fraction >= 0.0 && fraction <= 1.0 {
			Ok(Self(fraction))
		} else {
			Err(InvalidJitterFraction)
		}
	}

	/// Returns the validated spread, for example `0.2` for ±20%.
	pub const fn as_f64(self) -> f64 {
		self.0
	}
}

/// A caller-supplied unit sample lay outside the inclusive interval `[0, 1]`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidJitterUnit;

impl fmt::Display for InvalidJitterUnit {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("jitter sample must be between zero and one inclusive")
	}
}

impl std::error::Error for InvalidJitterUnit {}

/// Symmetric multiplicative jitter, clamped to the interval from zero to `max`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SymmetricJitter {
	/// Base duration before jitter is applied.
	pub base: Duration,
	/// Fractional spread around the base duration.
	pub fraction: JitterFraction,
	/// Maximum duration after jitter is applied.
	pub max: Duration,
}

impl SymmetricJitter {
	/// Upper bound of the jittered duration, including the endpoint for unit sample 1.
	pub fn upper_bound(self) -> Duration {
		self.duration_at(1.0)
	}

	fn duration_at(self, unit: f64) -> Duration {
		// Scale only the displacement so a zero spread or midpoint preserves every
		// nanosecond of the base, even beyond the precision of floating-point seconds.
		let offset = self.fraction.0 * (2.0 * unit - 1.0);
		let delta = if offset.abs() == 1.0 {
			self.base
		} else {
			duration_from_clamped_secs_f64(self.base.as_secs_f64() * offset.abs(), Duration::MAX)
		};
		if offset < 0.0 {
			self.base.saturating_sub(delta)
		} else {
			self.base.saturating_add(delta)
		}
		.min(self.max)
	}

	fn sample_with(
		self,
		sample_fn: impl FnOnce() -> Result<f64, RandomError>,
	) -> Result<Duration, RandomError> {
		let low = self.duration_at(0.0);
		if low == self.upper_bound() {
			return Ok(low);
		}
		Ok(self.duration_at(sample_fn()?))
	}
}

/// Samples a uniformly distributed `f64` in `[0.0, 1.0)` with 53 bits of precision from the
/// platform secure random source.
pub fn generate_random_unit_f64() -> Result<f64, RandomError> {
	let mut bytes = [0_u8; 8];
	fill_random_bytes(&mut bytes)?;
	let mantissa = u64::from_le_bytes(bytes) >> 11;
	Ok((mantissa as f64) * (1.0 / ((1_u64 << 53) as f64)))
}

/// Applies jitter from a caller-supplied sample in `[0, 1]`. The midpoint returns
/// the base duration capped by `max`. Invalid samples fail even when jitter is disabled.
pub fn apply_symmetric_jitter_with_unit(
	options: SymmetricJitter,
	unit: f64,
) -> Result<Duration, InvalidJitterUnit> {
	if !(0.0..=1.0).contains(&unit) {
		return Err(InvalidJitterUnit);
	}
	Ok(options.duration_at(unit))
}

/// Samples secure randomness only when the resulting duration can vary.
pub fn jitter_duration_symmetric(options: SymmetricJitter) -> Result<Duration, RandomError> {
	options.sample_with(generate_random_unit_f64)
}
