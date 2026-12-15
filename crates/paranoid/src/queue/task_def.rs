//! Shared Queue task definitions and execution policy types.

use std::fmt;
use std::marker::PhantomData;
use std::time::Duration;

use crate::contract::constants::{QUEUE_TIMEOUT_KIND_DURATION, QUEUE_TIMEOUT_KIND_NONE};
use crate::invalid_input::InvalidInputError;

use super::constants::MAX_RETRIES;
use super::names::TaskName;

/// Execution timeout behavior recorded on a queued job.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JobTimeout {
	/// Run without a queue-enforced execution timeout.
	NoTimeout,
	/// Stop the job handler after this positive duration. Stored in whole microseconds (rounding
	/// fractional microseconds up to the next microsecond).
	ExpiresAfter(Duration),
}

impl JobTimeout {
	/// Encodes this timeout into its PostgreSQL `(timeout_kind, timeout_micros)` column pair.
	pub(crate) fn to_columns(self) -> Result<(i16, Option<i64>), InvalidInputError> {
		match self {
			Self::NoTimeout => Ok((QUEUE_TIMEOUT_KIND_NONE, None)),
			Self::ExpiresAfter(duration) => {
				let micros =
					primitives_rs::time::duration_to_ceil_micros_i64(duration).map_err(|_| {
						InvalidInputError::new(
							"timeout",
							"queue job timeout must be positive and fit in signed 64-bit microseconds",
						)
					})?;
				Ok((QUEUE_TIMEOUT_KIND_DURATION, Some(micros)))
			}
		}
	}

	/// Decodes a PostgreSQL `(timeout_kind, timeout_micros)` column pair.
	pub(crate) fn from_columns(kind: i16, micros: Option<i64>) -> Option<Self> {
		match (kind, micros) {
			(QUEUE_TIMEOUT_KIND_NONE, None) => Some(Self::NoTimeout),
			(QUEUE_TIMEOUT_KIND_DURATION, Some(value)) if value > 0 => Some(Self::ExpiresAfter(
				Duration::from_micros(value.cast_unsigned()),
			)),
			_ => None,
		}
	}

	/// Returns the timeout duration when an execution timeout is configured.
	pub const fn as_duration(self) -> Option<Duration> {
		match self {
			Self::NoTimeout => None,
			Self::ExpiresAfter(duration) => Some(duration),
		}
	}
}

/// Attempt budget and execution timeout recorded when a job is enqueued.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JobPolicy {
	/// Maximum number of retries after the first attempt.
	pub max_retries: u32,
	/// Execution timeout.
	pub timeout: JobTimeout,
}

impl JobPolicy {
	/// Validates that a stored job row can represent this policy.
	pub(in crate::queue) fn require_storable(self) -> Result<(), InvalidInputError> {
		if self.max_retries > MAX_RETRIES {
			return Err(InvalidInputError::new(
				"max_retries",
				"queue max retries must fit into a non-negative PostgreSQL int4",
			));
		}
		let _ = self.timeout.to_columns()?;
		Ok(())
	}
}

/// Name, payload type, and [`JobPolicy`] of one queue task shared by producers and workers.
///
/// Workers claim jobs by task name. Each job retains its original retry budget and timeout.
/// Before writing a new JSON format under the same name, make sure that every eligible
/// worker, including any rollback version, can process both formats correctly. An older
/// decoder might ignore new fields. Keep support for the old format until no old jobs
/// can run or be requeued from dead letters. A decode error causes a permanent failure.
/// The worker skips the handler and schedules no retry.
///
/// Use a distinct task name when the two formats require separate workers. Each name has its
/// own deduplication and pause state.
///
/// ```rust
/// use paranoid::queue::{JobPolicy, JobTimeout, TaskDef, TaskName};
/// use std::time::Duration;
///
/// // Jobs without a revision use the original format. Unknown revisions fail to decode.
/// #[derive(serde::Serialize, serde::Deserialize)]
/// #[serde(deny_unknown_fields)]
/// struct SendEmail {
///     message_id: u64,
///     #[serde(default)]
///     revision: Revision,
/// }
///
/// #[derive(Default, serde::Serialize, serde::Deserialize)]
/// enum Revision {
///     #[default]
///     Original,
///     V2 { template_id: u64 },
/// }
///
/// const SEND_EMAIL: TaskDef<SendEmail> = TaskDef::new(
///     TaskName::from_static("send-email"),
///     JobPolicy {
///         max_retries: 5,
///         timeout: JobTimeout::ExpiresAfter(Duration::from_secs(60)),
///     },
/// );
/// ```
pub struct TaskDef<T> {
	name: TaskName,
	policy: JobPolicy,
	payload_type: PhantomData<fn() -> T>,
}

impl<T> TaskDef<T> {
	/// Defines a task.
	pub const fn new(name: TaskName, policy: JobPolicy) -> Self {
		Self {
			name,
			policy,
			payload_type: PhantomData,
		}
	}

	/// Returns the task name.
	pub fn name(&self) -> &TaskName {
		&self.name
	}

	/// Returns the job policy.
	pub fn policy(&self) -> JobPolicy {
		self.policy
	}
}

impl<T> Clone for TaskDef<T> {
	fn clone(&self) -> Self {
		Self {
			name: self.name.clone(),
			policy: self.policy,
			payload_type: PhantomData,
		}
	}
}

impl<T> fmt::Debug for TaskDef<T> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("TaskDef")
			.field("name", &self.name)
			.field("policy", &self.policy)
			.finish()
	}
}
