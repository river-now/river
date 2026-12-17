//! Validated run and wait options for lease-backed Fleet primitives.

use std::num::NonZeroU32;
use std::time::Duration;

use primitives_rs::time::Deadline;

use crate::fleet::supervisor::{AcquireWaitPolicy, ClaimRenewalPolicy, RenewalSchedule};
use crate::fleet::{ClaimDuration, PgAcquireRetryInterval};
use crate::invalid_input::InvalidInputError;

/// Validated lease claim and automatic renewal options.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PgLeaseRunOptions {
	claim_duration: ClaimDuration,
	heartbeat_interval: Duration,
	max_consecutive_renewal_failures: NonZeroU32,
}

impl PgLeaseRunOptions {
	/// Validates lease claim and automatic renewal timing without database work.
	///
	/// `heartbeat_interval` must be positive and strictly shorter than `claim_duration`.
	/// `max_consecutive_renewal_failures` sets the consecutive retryable renewal failure limit
	/// before `COMMIT` at which supervision ends leadership; non-retryable errors, `Ok(None)`,
	/// or commit-unknown errors end leadership immediately.
	pub fn new(
		claim_duration: ClaimDuration,
		heartbeat_interval: Duration,
		max_consecutive_renewal_failures: NonZeroU32,
	) -> Result<Self, InvalidInputError> {
		if heartbeat_interval.is_zero() || heartbeat_interval >= claim_duration.as_duration() {
			return Err(InvalidInputError::new(
				"heartbeat_interval",
				"automatic lease renewal interval must be positive and shorter than claim_duration",
			));
		}
		if Deadline::new_after(heartbeat_interval).is_err()
			|| Deadline::new_after(claim_duration.as_duration()).is_err()
		{
			return Err(InvalidInputError::new(
				"claim_duration",
				"lease run timing exceeds the local monotonic clock domain",
			));
		}
		Ok(Self {
			claim_duration,
			heartbeat_interval,
			max_consecutive_renewal_failures,
		})
	}

	/// Returns the validated duration of each lease claim and automatic renewal.
	pub const fn claim_duration(self) -> ClaimDuration {
		self.claim_duration
	}

	/// Returns the validated interval between automatic renewals.
	pub const fn heartbeat_interval(self) -> Duration {
		self.heartbeat_interval
	}

	/// Returns the consecutive retryable renewal failure limit before leadership is lost.
	pub const fn max_consecutive_renewal_failures(self) -> NonZeroU32 {
		self.max_consecutive_renewal_failures
	}

	pub(crate) fn renewal_policy(self) -> ClaimRenewalPolicy {
		ClaimRenewalPolicy::Renew(RenewalSchedule {
			window: self.claim_duration.as_duration(),
			heartbeat_interval: self.heartbeat_interval,
			max_consecutive_failures: self.max_consecutive_renewal_failures,
		})
	}
}

/// Validated retry-delay options for waiting lease acquisitions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PgLeaseAcquireWaitOptions {
	initial: PgAcquireRetryInterval,
	max_interval: Duration,
}

impl PgLeaseAcquireWaitOptions {
	/// Validates waiting acquisition backoff delays without database work.
	///
	/// Base delays start at `initial` and double until they reach `max_interval` (at least
	/// `initial`). Each wait applies ±25% jitter, then caps the result at `max_interval`.
	pub fn new(
		initial: PgAcquireRetryInterval,
		max_interval: Duration,
	) -> Result<Self, InvalidInputError> {
		if max_interval < initial.as_duration() {
			return Err(InvalidInputError::new(
				"max_interval",
				"lease acquire retry intervals must be positive and initial must not exceed max_interval",
			));
		}
		if Deadline::new_after(max_interval).is_err() {
			return Err(InvalidInputError::new(
				"max_interval",
				"lease acquire wait timing exceeds the local monotonic clock domain",
			));
		}
		Ok(Self {
			initial,
			max_interval,
		})
	}

	/// Returns the validated initial retry interval.
	pub const fn initial(self) -> PgAcquireRetryInterval {
		self.initial
	}

	/// Returns the validated maximum retry interval.
	pub const fn max_interval(self) -> Duration {
		self.max_interval
	}

	pub(crate) fn wait_policy(self) -> AcquireWaitPolicy {
		AcquireWaitPolicy::ExponentialJittered {
			next: self.initial.as_duration(),
			max: self.max_interval,
		}
	}
}
