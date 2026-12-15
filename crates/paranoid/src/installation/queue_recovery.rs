//! Installation-wide Queue stale-claim recovery and dead-letter settings.

use std::time::Duration;

use crate::InvalidInputError;
use crate::contract::constants::{
	QUEUE_DEAD_LETTER_POLICY_KEEP_FAILED, QUEUE_DEAD_LETTER_POLICY_MOVE_TO_DEAD_LETTERS,
};

/// What happens to a Queue job when it fails for the final time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueueDeadLetterPolicy {
	/// Keep the job in `paranoid_queue_jobs` with `Failed` status.
	KeepFailed,
	/// Transition the job to dead-letter status in `paranoid_queue_jobs` under a new dead-letter ID.
	MoveToDeadLetters,
}

impl QueueDeadLetterPolicy {
	/// Encodes this policy as its PostgreSQL `int2` wire code.
	pub(crate) const fn to_code(self) -> i16 {
		match self {
			Self::KeepFailed => QUEUE_DEAD_LETTER_POLICY_KEEP_FAILED,
			Self::MoveToDeadLetters => QUEUE_DEAD_LETTER_POLICY_MOVE_TO_DEAD_LETTERS,
		}
	}

	/// Decodes a PostgreSQL `int2` wire code into a policy.
	pub(crate) fn from_code(code: i16) -> Option<Self> {
		match code {
			QUEUE_DEAD_LETTER_POLICY_KEEP_FAILED => Some(Self::KeepFailed),
			QUEUE_DEAD_LETTER_POLICY_MOVE_TO_DEAD_LETTERS => Some(Self::MoveToDeadLetters),
			_ => None,
		}
	}
}

/// Validated installation-wide Queue recovery settings recorded when an installation is created.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueueRecoveryPolicy {
	stale_threshold_micros: i64,
	dead_letters: QueueDeadLetterPolicy,
}

impl QueueRecoveryPolicy {
	/// Validates Queue recovery settings without database work.
	///
	/// The stale threshold is rounded up to whole microseconds for both the recorded
	/// recovery policy and the worker heartbeat deadline.
	pub fn new(
		stale_threshold: Duration,
		dead_letters: QueueDeadLetterPolicy,
	) -> Result<Self, InvalidInputError> {
		if stale_threshold.is_zero() {
			return Err(InvalidInputError::new(
				"stale_threshold",
				"the Queue stale threshold must be positive",
			));
		}
		let stale_threshold_micros =
			primitives_rs::time::duration_to_ceil_micros_i64(stale_threshold).map_err(|_| {
				InvalidInputError::new(
					"stale_threshold",
					"the Queue stale threshold exceeds the signed 64-bit microsecond range",
				)
			})?;
		Self::from_positive_micros(stale_threshold_micros, dead_letters)
	}

	/// Constructs a validated policy directly from a persisted positive microsecond count.
	pub(crate) fn from_positive_micros(
		stale_threshold_micros: i64,
		dead_letters: QueueDeadLetterPolicy,
	) -> Result<Self, InvalidInputError> {
		if stale_threshold_micros <= 0 {
			return Err(InvalidInputError::new(
				"stale_threshold",
				"the Queue stale threshold must be positive",
			));
		}
		Ok(Self {
			stale_threshold_micros,
			dead_letters,
		})
	}

	/// Returns the stale threshold in positive microseconds.
	pub const fn stale_threshold_micros(self) -> i64 {
		self.stale_threshold_micros
	}

	/// Returns the stale threshold as a [`Duration`].
	pub const fn stale_threshold(self) -> Duration {
		Duration::from_micros(self.stale_threshold_micros.cast_unsigned())
	}

	/// Returns the dead-letter policy for terminally failed jobs.
	pub const fn dead_letters(self) -> QueueDeadLetterPolicy {
		self.dead_letters
	}
}
