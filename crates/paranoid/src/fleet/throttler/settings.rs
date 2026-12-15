//! Validated settings for one `PgThrottler`.

use std::num::NonZeroU32;
use std::time::Duration;

use super::model::ResolvedThrottlerRateLimit;
use crate::fleet::constants::settings_duration_micros;
use crate::fleet::{ConcurrencyLimit, RateLimit};
use crate::invalid_input::InvalidInputError;

const MAX_PG_INT4: u32 = i32::MAX as u32;

/// Circuit breaker settings of a Throttler.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ThrottlerCircuitSettings {
	/// The positive number of consecutive failed runs that opens the circuit (at most `i32::MAX`).
	pub failure_threshold: u32,
	/// The time that the circuit stays open before it lets one probe run. It must be positive
	/// and at most [`MAX_SETTINGS_DURATION`](crate::fleet::MAX_SETTINGS_DURATION).
	pub recovery_timeout: Duration,
	/// The maximum time that a probe run holds the probe reservation without renewing it. It must
	/// be positive and at most [`MAX_SETTINGS_DURATION`](crate::fleet::MAX_SETTINGS_DURATION).
	/// Paranoid rounds both durations up to whole microseconds. The local monotonic
	/// clock must support the resulting probe deadline.
	pub probe_window: Duration,
	/// Each handle renews a probe at this positive interval, which must be
	/// shorter than the stored probe window. Paranoid does not persist this interval.
	pub probe_heartbeat_interval: Duration,
	/// This handle stops renewing a probe after this many consecutive retryable
	/// renewal failures. Paranoid does not persist this limit.
	pub max_consecutive_renewal_failures: NonZeroU32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedThrottlerCircuitSettings {
	failure_threshold: u32,
	open_duration_micros: i64,
	probe_max_hold_micros: i64,
	pub(super) probe_heartbeat_interval: Duration,
	pub(super) max_consecutive_renewal_failures: NonZeroU32,
}

impl ResolvedThrottlerCircuitSettings {
	fn resolve(settings: ThrottlerCircuitSettings) -> Result<Self, InvalidInputError> {
		if settings.failure_threshold == 0 {
			return Err(InvalidInputError::new(
				"failure_threshold",
				"Fleet circuit breaker failure threshold cannot be zero",
			));
		}
		let open_duration_micros =
			settings_duration_micros(settings.recovery_timeout).ok_or_else(|| {
				InvalidInputError::new(
					"recovery_timeout",
					"Fleet circuit breaker recovery timeout must be positive and at most the settings maximum",
				)
			})?;
		let probe_max_hold_micros =
			settings_duration_micros(settings.probe_window).ok_or_else(|| {
				InvalidInputError::new(
					"probe_window",
					"Fleet circuit breaker probe window must be positive and at most the settings maximum",
				)
			})?;
		crate::invalid_input::local_deadline(
			"probe_window",
			Duration::from_micros(probe_max_hold_micros as u64),
		)?;
		if settings.failure_threshold > MAX_PG_INT4 {
			return Err(InvalidInputError::new(
				"failure_threshold",
				format!(
					"Fleet circuit breaker failure threshold exceeds maximum of {}",
					i32::MAX
				),
			));
		}
		if settings.probe_heartbeat_interval.is_zero()
			|| settings.probe_heartbeat_interval
				>= Duration::from_micros(probe_max_hold_micros as u64)
		{
			return Err(InvalidInputError::new(
				"probe_heartbeat_interval",
				"probe heartbeat interval must be positive and shorter than the stored probe window",
			));
		}
		Ok(Self {
			probe_heartbeat_interval: settings.probe_heartbeat_interval,
			max_consecutive_renewal_failures: settings.max_consecutive_renewal_failures,
			failure_threshold: settings.failure_threshold,
			open_duration_micros,
			probe_max_hold_micros,
		})
	}

	pub(crate) fn failure_threshold(self) -> u32 {
		self.failure_threshold
	}

	pub(crate) fn open_duration_micros(self) -> i64 {
		self.open_duration_micros
	}

	pub(crate) fn probe_window(self) -> Duration {
		Duration::from_micros(self.probe_max_hold_micros as u64)
	}

	pub(crate) fn probe_max_hold_micros(self) -> i64 {
		self.probe_max_hold_micros
	}
}

/// Each handle must match the rate, concurrency, and circuit limits that
/// Paranoid stores for the key. Probe renewal timing and retry limits are local
/// to each handle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ThrottlerSettings {
	rate: Option<ResolvedThrottlerRateLimit>,
	concurrency: Option<ConcurrencyLimit>,
	circuit: Option<ResolvedThrottlerCircuitSettings>,
}

/// Persisted throttler configuration columns loaded from `paranoid_gates`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PersistedThrottlerSettings {
	pub(crate) rate_capacity: Option<i32>,
	pub(crate) rate_tokens_per_interval: Option<i32>,
	pub(crate) rate_interval_micros: Option<i64>,
	pub(crate) concurrency_capacity: Option<i32>,
	pub(crate) concurrency_max_hold_micros: Option<i64>,
	pub(crate) circuit_failure_threshold: Option<i32>,
	pub(crate) circuit_open_duration_micros: Option<i64>,
	pub(crate) circuit_probe_max_hold_micros: Option<i64>,
}

impl ThrottlerSettings {
	/// Validates each present control. Fails when any control is invalid or when all three
	/// controls are `None`.
	pub fn new(
		rate: Option<RateLimit>,
		concurrency: Option<ConcurrencyLimit>,
		circuit: Option<ThrottlerCircuitSettings>,
	) -> Result<Self, InvalidInputError> {
		let rate = rate.map(parse_rate).transpose()?;
		let circuit = circuit
			.map(ResolvedThrottlerCircuitSettings::resolve)
			.transpose()?;

		if rate.is_none() && concurrency.is_none() && circuit.is_none() {
			return Err(InvalidInputError::new(
				"throttler_settings",
				"Throttler settings must have at least one control",
			));
		}
		Ok(Self {
			rate,
			concurrency,
			circuit,
		})
	}

	pub(crate) fn rate(self) -> Option<ResolvedThrottlerRateLimit> {
		self.rate
	}

	pub(crate) fn concurrency(self) -> Option<ConcurrencyLimit> {
		self.concurrency
	}

	pub(crate) fn circuit(self) -> Option<ResolvedThrottlerCircuitSettings> {
		self.circuit
	}

	pub(crate) fn matches_persisted(self, persisted: PersistedThrottlerSettings) -> bool {
		let PersistedThrottlerSettings {
			rate_capacity,
			rate_tokens_per_interval,
			rate_interval_micros,
			concurrency_capacity,
			concurrency_max_hold_micros,
			circuit_failure_threshold,
			circuit_open_duration_micros,
			circuit_probe_max_hold_micros,
		} = persisted;
		let expected_rate = self.rate.map(|r| {
			(
				r.capacity() as i32,
				r.tokens_per_interval() as i32,
				r.interval_micros(),
			)
		});
		let actual_rate = match (
			rate_capacity,
			rate_tokens_per_interval,
			rate_interval_micros,
		) {
			(Some(c), Some(t), Some(i)) => Some((c, t, i)),
			(None, None, None) => None,
			_ => return false,
		};
		if expected_rate != actual_rate {
			return false;
		}

		let expected_concurrency = self
			.concurrency
			.map(|c| (c.capacity() as i32, c.max_hold_micros()));
		let actual_concurrency = match (concurrency_capacity, concurrency_max_hold_micros) {
			(Some(c), Some(h)) => Some((c, h)),
			(None, None) => None,
			_ => return false,
		};
		if expected_concurrency != actual_concurrency {
			return false;
		}

		let expected_circuit = self.circuit.map(|c| {
			(
				c.failure_threshold() as i32,
				c.open_duration_micros(),
				c.probe_max_hold_micros(),
			)
		});
		let actual_circuit = match (
			circuit_failure_threshold,
			circuit_open_duration_micros,
			circuit_probe_max_hold_micros,
		) {
			(Some(f), Some(o), Some(p)) => Some((f, o, p)),
			(None, None, None) => None,
			_ => return false,
		};
		expected_circuit == actual_circuit
	}
}

fn parse_rate(rate: RateLimit) -> Result<ResolvedThrottlerRateLimit, InvalidInputError> {
	let (_, refill) = rate.bucket()?;
	if !rate.interval.subsec_nanos().is_multiple_of(1_000) {
		return Err(InvalidInputError::new(
			"rate.interval",
			"throttler refill intervals must use whole microseconds",
		));
	}
	let interval_micros = settings_duration_micros(rate.interval).ok_or_else(|| {
		InvalidInputError::new(
			"rate.interval",
			"throttler refill interval exceeds the settings maximum",
		)
	})?;
	if settings_duration_micros(refill).is_none() {
		return Err(InvalidInputError::new(
			"rate.interval",
			"a full refill must take at most the settings maximum",
		));
	}
	Ok(ResolvedThrottlerRateLimit {
		capacity: rate.capacity,
		tokens_per_interval: rate.tokens_per_interval,
		interval_micros,
	})
}
