//! Persistent concurrency limits for semaphores and throttlers.

use std::time::Duration;

use crate::fleet::{MAX_SLOT_COUNT, settings_duration_micros};
use crate::invalid_input::InvalidInputError;

/// A shared limit on concurrent runs and the maximum time each occupies its slot.
/// All handles for a key must agree on the stored capacity and hold duration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConcurrencyLimit {
	capacity: u32,
	max_hold_micros: i64,
}

impl ConcurrencyLimit {
	/// Validates a concurrency limit without database work.
	///
	/// `capacity` must be in `1..=MAX_SLOT_COUNT`. `max_hold_duration` must be positive and at
	/// most [`MAX_SETTINGS_DURATION`](crate::fleet::MAX_SETTINGS_DURATION), and is stored in
	/// whole microseconds rounded up. The local monotonic clock must support the
	/// resulting deadline.
	pub fn new(capacity: u32, max_hold_duration: Duration) -> Result<Self, InvalidInputError> {
		let max_hold_micros = settings_duration_micros(max_hold_duration).ok_or_else(|| {
			InvalidInputError::new(
				"max_hold_duration",
				"Concurrency maximum hold duration must be positive and at most the settings maximum",
			)
		})?;
		crate::invalid_input::local_deadline(
			"max_hold_duration",
			Duration::from_micros(max_hold_micros as u64),
		)?;
		if !(1..=MAX_SLOT_COUNT).contains(&capacity) {
			return Err(InvalidInputError::new(
				"capacity",
				format!("Concurrency capacity must be between 1 and {MAX_SLOT_COUNT}"),
			));
		}
		Ok(Self {
			capacity,
			max_hold_micros,
		})
	}

	/// Returns the configured slot capacity.
	pub fn capacity(self) -> u32 {
		self.capacity
	}

	/// Returns the configured maximum hold duration rounded up to whole microseconds.
	pub fn max_hold_duration(self) -> Duration {
		Duration::from_micros(self.max_hold_micros as u64)
	}

	pub(crate) fn capacity_i32(self) -> i32 {
		i32::try_from(self.capacity).expect("validated Concurrency capacity fits in i32")
	}

	pub(crate) fn max_hold_micros(self) -> i64 {
		self.max_hold_micros
	}
}
