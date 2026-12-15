use super::Duration;

/// Maximum dynamic slot capacity for a Semaphore or a Throttler concurrency limit.
///
/// Matches the positive `pg_catalog.int4` range stored in PostgreSQL.
pub const MAX_SLOT_COUNT: u32 = i32::MAX as u32;

/// The multiple of a Throttler's longest window used to bound settings durations safely within
/// signed 64-bit microsecond timestamps.
pub(in crate::fleet) const FLEET_THROTTLER_ACTIVITY_TTL_MULTIPLIER: u32 = 10;

/// [`MAX_SETTINGS_DURATION`] in whole microseconds.
pub(in crate::fleet) const MAX_SETTINGS_DURATION_MICROS: i64 =
	crate::contract::constants::MAX_DATABASE_DELAY.as_micros() as i64
		/ FLEET_THROTTLER_ACTIVITY_TTL_MULTIPLIER as i64;

/// The longest duration that Semaphore or Throttler settings accept.
///
/// This bound applies to a Semaphore's maximum hold, to a Throttler's maximum hold, recovery
/// timeout, and probe window, and to the time that an empty Throttler rate-limit bucket takes
/// to refill to its capacity.
pub const MAX_SETTINGS_DURATION: Duration =
	Duration::from_micros(MAX_SETTINGS_DURATION_MICROS as u64);

/// Returns `duration` in whole microseconds, rounded up, when it is positive and at most
/// [`MAX_SETTINGS_DURATION`], and `None` otherwise.
pub(in crate::fleet) fn settings_duration_micros(duration: Duration) -> Option<i64> {
	if duration.is_zero() {
		return None;
	}
	primitives_rs::time::duration_to_ceil_micros_i64(duration)
		.ok()
		.filter(|micros| *micros <= MAX_SETTINGS_DURATION_MICROS)
}

pub(crate) const FLEET_ACQUIRE_RETRY_JITTER_FRACTION: f64 = 0.25;
