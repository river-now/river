//! Ceiling duration conversions, clamped floating-point conversions, and monotonic deadlines.

use std::error::Error as StdError;
use std::fmt;
use std::time::{Duration, Instant};

/// A duration conversion failure when a duration is zero or overflows the target representation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DurationConversionError {
	/// The input duration was zero when a strictly positive duration was required.
	Zero,
	/// The converted duration exceeded the target integer or `Duration` range.
	Overflow,
}

impl fmt::Display for DurationConversionError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Zero => f.write_str("duration must be greater than zero"),
			Self::Overflow => f.write_str("duration overflows target representation"),
		}
	}
}

impl StdError for DurationConversionError {}

fn duration_to_ceil_micros_u128(duration: Duration) -> Result<u128, DurationConversionError> {
	if duration.is_zero() {
		return Err(DurationConversionError::Zero);
	}
	let truncated = duration.as_micros();
	if !duration.subsec_nanos().is_multiple_of(1_000) {
		Ok(truncated + 1)
	} else {
		Ok(truncated)
	}
}

/// Rounds a positive `duration` up to whole microseconds as a `u64`.
///
/// Returns [`DurationConversionError::Zero`] when `duration` is zero and
/// [`DurationConversionError::Overflow`] when the rounded microsecond count exceeds `u64::MAX`.
pub fn duration_to_ceil_micros_u64(duration: Duration) -> Result<u64, DurationConversionError> {
	u64::try_from(duration_to_ceil_micros_u128(duration)?)
		.map_err(|_| DurationConversionError::Overflow)
}

/// Rounds a positive `duration` up to whole microseconds as an `i64`.
///
/// Returns [`DurationConversionError::Zero`] when `duration` is zero and
/// [`DurationConversionError::Overflow`] when the rounded microsecond count exceeds `i64::MAX`.
pub fn duration_to_ceil_micros_i64(duration: Duration) -> Result<i64, DurationConversionError> {
	i64::try_from(duration_to_ceil_micros_u128(duration)?)
		.map_err(|_| DurationConversionError::Overflow)
}

/// Rounds a positive `duration` up to whole seconds.
///
/// Returns [`DurationConversionError::Zero`] when `duration` is zero and
/// [`DurationConversionError::Overflow`] when rounding up exceeds `u64::MAX` seconds.
pub fn duration_to_ceil_secs(duration: Duration) -> Result<Duration, DurationConversionError> {
	if duration.is_zero() {
		return Err(DurationConversionError::Zero);
	}
	if duration.subsec_nanos() == 0 {
		return Ok(duration);
	}
	duration
		.as_secs()
		.checked_add(1)
		.map(Duration::from_secs)
		.ok_or(DurationConversionError::Overflow)
}

/// Converts a `u128` nanosecond count into a [`Duration`].
///
/// Returns [`DurationConversionError::Overflow`] when `nanos / 1_000_000_000` exceeds `u64::MAX`.
pub fn duration_from_nanos_u128(nanos: u128) -> Result<Duration, DurationConversionError> {
	let secs =
		u64::try_from(nanos / 1_000_000_000).map_err(|_| DurationConversionError::Overflow)?;
	let subsec_nanos = (nanos % 1_000_000_000) as u32;
	Ok(Duration::new(secs, subsec_nanos))
}

/// Converts a floating-point second count into a [`Duration`] clamped to `[Duration::ZERO, max]`.
///
/// Returns [`Duration::ZERO`] when `secs` is `NaN`, zero, or negative, or when `max` is zero.
/// Returns `max` when `secs` is positive infinity or exceeds `max`.
#[must_use]
pub fn duration_from_clamped_secs_f64(secs: f64, max: Duration) -> Duration {
	if secs.is_nan() || secs <= 0.0 || max.is_zero() {
		return Duration::ZERO;
	}
	Duration::try_from_secs_f64(secs).unwrap_or(max).min(max)
}

/// Adding a timeout duration to a monotonic [`Instant`] overflowed the platform clock range.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeadlineOverflowError;

impl fmt::Display for DeadlineOverflowError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("timeout duration overflows monotonic Instant")
	}
}

impl StdError for DeadlineOverflowError {}

/// A monotonic [`Deadline`] has already passed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeadlineElapsedError;

impl fmt::Display for DeadlineElapsedError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("operation deadline has elapsed")
	}
}

impl StdError for DeadlineElapsedError {}

/// A monotonic point in time by which an operation must finish.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Deadline {
	instant: Instant,
}

impl Deadline {
	/// Wraps an explicit monotonic [`Instant`] as a deadline.
	#[must_use]
	pub const fn new(instant: Instant) -> Self {
		Self { instant }
	}

	/// Computes a deadline at `Instant::now() + timeout`.
	pub fn new_after(timeout: Duration) -> Result<Self, DeadlineOverflowError> {
		Self::new_from_base(Instant::now(), timeout)
	}

	/// Computes a deadline at `base + timeout`.
	pub fn new_from_base(base: Instant, timeout: Duration) -> Result<Self, DeadlineOverflowError> {
		base.checked_add(timeout)
			.map(Self::new)
			.ok_or(DeadlineOverflowError)
	}

	/// Returns the underlying monotonic [`Instant`].
	#[must_use]
	pub const fn instant(&self) -> Instant {
		self.instant
	}

	/// Returns the remaining non-zero duration after `Instant::now()`, or `None` once `Instant::now() >= self.instant()`.
	#[must_use]
	pub fn remaining(&self) -> Option<Duration> {
		self.remaining_at(Instant::now())
	}

	/// Returns the remaining non-zero duration after `now`, or `None` once `now >= self.instant()`.
	#[must_use]
	pub fn remaining_at(&self, now: Instant) -> Option<Duration> {
		self.instant
			.checked_duration_since(now)
			.filter(|duration| !duration.is_zero())
	}

	/// Returns the remaining non-zero duration after `Instant::now()`, or [`DeadlineElapsedError`] once the deadline has passed.
	pub fn check(&self) -> Result<Duration, DeadlineElapsedError> {
		self.check_at(Instant::now())
	}

	/// Returns the remaining non-zero duration after `now`, or [`DeadlineElapsedError`] once `now >= self.instant()`.
	pub fn check_at(&self, now: Instant) -> Result<Duration, DeadlineElapsedError> {
		self.remaining_at(now).ok_or(DeadlineElapsedError)
	}
}

/// Waits for the full duration from construction on Tokio's monotonic clock.
/// Dropping the future cancels the wait.
#[cfg(feature = "tokio-time")]
pub fn sleep_for(duration: Duration) -> impl Future<Output = ()> {
	let start = tokio::time::Instant::now();
	async move {
		// Tokio can shorten a relative sleep to fit a portable deadline. Measure
		// from the original start so late wakeups count toward the next wait.
		while let Some(remaining) = duration.checked_sub(start.elapsed()) {
			if remaining.is_zero() {
				break;
			}
			tokio::time::sleep(remaining).await;
		}
	}
}
