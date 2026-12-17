//! Persisted Queue job, dead-letter, schedule, and claim authority models.

use std::fmt;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::contract::constants as c;
use crate::invalid_input::InvalidInputError;

use super::QueueDeadLetterPolicy;
use super::claim_token::WorkerClaimToken;
use super::constants::MAX_RUN_AT_OR_AFTER_UNIX_MICROS;
use super::names::{DedupeKey, TaskName, WorkerOwnerId};
use super::task_def::JobTimeout;
use crate::records::state_schema::StateRepresentationFormat;

/// Queue job identifier.
pub type JobId = primitives_rs::id::time_sortable::SortableId;

/// Queue dead-letter row identifier.
pub type DeadLetterId = primitives_rs::id::time_sortable::SortableId;

/// Persisted queue job lifecycle status.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JobStatus {
	/// Job is waiting to be claimed.
	Pending,
	/// Job is owned by a worker.
	Running,
	/// Job finished successfully.
	Completed,
	/// Job failed terminally or awaits operator retry.
	Failed,
}

impl JobStatus {
	pub(crate) const ALL: [Self; 4] = [Self::Pending, Self::Running, Self::Completed, Self::Failed];
	/// Returns the persisted text name of this status.
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Pending => c::QUEUE_JOB_STATUS_PENDING,
			Self::Running => c::QUEUE_JOB_STATUS_RUNNING,
			Self::Completed => c::QUEUE_JOB_STATUS_COMPLETED,
			Self::Failed => c::QUEUE_JOB_STATUS_FAILED,
		}
	}

	/// Encodes this status as its PostgreSQL `int2` wire code.
	pub(crate) const fn to_code(self) -> i16 {
		match self {
			Self::Pending => c::QUEUE_JOB_STATUS_CODE_PENDING,
			Self::Running => c::QUEUE_JOB_STATUS_CODE_RUNNING,
			Self::Completed => c::QUEUE_JOB_STATUS_CODE_COMPLETED,
			Self::Failed => c::QUEUE_JOB_STATUS_CODE_FAILED,
		}
	}

	/// Decodes a PostgreSQL `int2` wire code into a status.
	pub(crate) const fn from_code(code: i16) -> Option<Self> {
		match code {
			c::QUEUE_JOB_STATUS_CODE_PENDING => Some(Self::Pending),
			c::QUEUE_JOB_STATUS_CODE_RUNNING => Some(Self::Running),
			c::QUEUE_JOB_STATUS_CODE_COMPLETED => Some(Self::Completed),
			c::QUEUE_JOB_STATUS_CODE_FAILED => Some(Self::Failed),
			_ => None,
		}
	}
}

/// Earliest time at which a queued job may be claimed, expressed as Unix microseconds.
///
/// Claims compare stored timestamps against PostgreSQL's database clock rather than any client
/// process clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JobRunAtOrAfter {
	unix_micros: i64,
}

impl JobRunAtOrAfter {
	/// Creates a schedule time from Unix microseconds.
	pub fn from_unix_micros(unix_micros: i64) -> Result<Self, InvalidInputError> {
		if unix_micros < 0 {
			return Err(InvalidInputError::new(
				"run_at_or_after",
				format!(
					"queue scheduled run time is {unix_micros} Unix microseconds, minimum is 0"
				),
			));
		}
		if unix_micros > MAX_RUN_AT_OR_AFTER_UNIX_MICROS {
			return Err(InvalidInputError::new(
				"run_at_or_after",
				format!(
					"queue scheduled run time is {unix_micros} Unix microseconds, maximum is {MAX_RUN_AT_OR_AFTER_UNIX_MICROS}"
				),
			));
		}
		Ok(Self { unix_micros })
	}

	/// Creates a schedule time from a [`SystemTime`], rounding up to a whole microsecond.
	pub fn from_system_time(system_time: SystemTime) -> Result<Self, InvalidInputError> {
		let duration = system_time.duration_since(UNIX_EPOCH).map_err(|_| {
			InvalidInputError::new(
				"run_at_or_after",
				"queue scheduled run time cannot be before the Unix epoch",
			)
		})?;
		let unix_micros = duration.as_nanos().div_ceil(1_000);
		if unix_micros > MAX_RUN_AT_OR_AFTER_UNIX_MICROS as u128 {
			return Err(InvalidInputError::new(
				"run_at_or_after",
				format!(
					"queue scheduled run time is {unix_micros} Unix microseconds, maximum is {MAX_RUN_AT_OR_AFTER_UNIX_MICROS}"
				),
			));
		}
		Ok(Self {
			unix_micros: unix_micros as i64,
		})
	}

	/// Returns this schedule time as Unix microseconds.
	pub const fn as_unix_micros(self) -> i64 {
		self.unix_micros
	}
}

/// Strict priority among eligible due jobs, then earlier due time, then lower job ID.
/// A continuous backlog at a higher priority can starve lower priorities. To reserve
/// capacity for a task, give it dedicated workers.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(i16)]
pub enum JobPriority {
	/// Claim first.
	High = c::QUEUE_PRIORITY_HIGH,
	/// Ordinary work, including all V1 jobs.
	#[default]
	Normal = c::QUEUE_PRIORITY_NORMAL,
	/// Claim only after higher priorities.
	Low = c::QUEUE_PRIORITY_LOW,
}

impl JobPriority {
	pub(super) fn from_code(code: i16) -> Option<Self> {
		match code {
			c::QUEUE_PRIORITY_HIGH => Some(Self::High),
			c::QUEUE_PRIORITY_NORMAL => Some(Self::Normal),
			c::QUEUE_PRIORITY_LOW => Some(Self::Low),
			_ => None,
		}
	}
}

/// A retained payload including the exact representation needed for decoding or replay.
#[derive(Clone, Eq, PartialEq)]
#[non_exhaustive]
pub struct JobPayload {
	/// Identifier of the payload schema.
	pub schema_identifier: String,
	/// Positive representation version.
	pub schema_version: u32,
	/// Format of the stored bytes.
	pub format: StateRepresentationFormat,
	/// Exact payload bytes.
	pub bytes: Vec<u8>,
}

impl JobPayload {
	/// Decodes retained job or dead-letter bytes with the task's schema.
	/// Inspectors need neither an encoder nor a worker registration.
	pub fn decode<T, E>(
		&self,
		schema: &crate::records::state_schema::StateSchema<T, E>,
	) -> Result<T, crate::records::state_schema::StateSchemaError<E>> {
		use crate::records::state_schema::StateSchemaError;
		if self.schema_identifier != schema.identifier()
			|| schema
				.capabilities()
				.representation(self.schema_version)
				.is_some_and(|cap| cap.format != self.format)
		{
			return Err(StateSchemaError::WrongSchema {
				expected: schema.identifier(),
			});
		}
		schema.decode(self.schema_version, &self.bytes)
	}

	pub(super) fn from_v1(json: String) -> Self {
		Self {
			schema_identifier: c::QUEUE_JSON_SCHEMA.into(),
			schema_version: c::QUEUE_JSON_VERSION,
			format: StateRepresentationFormat::Json,
			bytes: json.into_bytes(),
		}
	}
}

/// Options for enqueuing a job. Defaults to immediate, normal priority without deduplication.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EnqueueOptions {
	/// Claim priority retained across retries and replay.
	pub priority: JobPriority,
	/// Earliest claim time. `None` makes the job claimable immediately at the database clock.
	pub run_at_or_after: Option<JobRunAtOrAfter>,
	/// Optional active deduplication key.
	pub dedupe_key: Option<DedupeKey>,
}

/// Result of an enqueue operation.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct EnqueueResult {
	/// Inserted or reused job identifier.
	pub job_id: JobId,
	/// Whether an existing active job with the same dedupe key was reused.
	pub deduplicated: bool,
}

/// Whether the handler of a running job has started executing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JobExecution {
	/// Claimed by a worker, but execution has not started yet.
	Unstarted,
	/// Handler execution started at `started_at_unix_micros`.
	Started {
		/// Handler start timestamp as Unix microseconds.
		started_at_unix_micros: i64,
	},
}

/// Explicit lifecycle state of a persisted queue job, carrying only fields valid in that state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JobLifecycle {
	/// Waiting to be claimed once due.
	Pending,
	/// Currently held by a worker claim.
	Running {
		/// Observable label of the worker claim (grants no authority).
		worker_owner_id: WorkerOwnerId,
		/// Claim timestamp as Unix microseconds.
		claimed_at_unix_micros: i64,
		/// Whether handler execution has started.
		execution: JobExecution,
		/// Missed-heartbeat window fixed for this claim. Recovery can revoke the
		/// claim when the last heartbeat is older than this duration.
		stale_threshold: std::time::Duration,
		/// Most recent execution heartbeat timestamp as Unix microseconds.
		execution_heartbeat_at_unix_micros: i64,
	},
	/// Finished successfully.
	Completed {
		/// Completion timestamp as Unix microseconds.
		finished_at_unix_micros: i64,
	},
	/// Failed terminally or awaiting operator retry.
	Failed {
		/// Failure timestamp as Unix microseconds.
		finished_at_unix_micros: i64,
	},
}

impl JobLifecycle {
	/// Returns the [`JobStatus`] corresponding to this lifecycle state.
	pub const fn status(&self) -> JobStatus {
		match self {
			Self::Pending => JobStatus::Pending,
			Self::Running { .. } => JobStatus::Running,
			Self::Completed { .. } => JobStatus::Completed,
			Self::Failed { .. } => JobStatus::Failed,
		}
	}

	/// Validates and constructs a [`JobLifecycle`] from stored table columns.
	pub(crate) fn from_stored_fields(
		fields: StoredJobLifecycleFields,
		stale_threshold_micros: Option<i64>,
	) -> Option<Self> {
		if (fields.status == JobStatus::Running) != stale_threshold_micros.is_some() {
			return None;
		}
		let StoredJobLifecycleFields {
			status,
			worker_owner_id,
			claimed_at,
			started_at,
			heartbeat_at,
			finished_at,
		} = fields;
		match (
			status,
			worker_owner_id,
			claimed_at,
			started_at,
			heartbeat_at,
			finished_at,
		) {
			(JobStatus::Pending, None, None, None, None, None) => Some(Self::Pending),
			(JobStatus::Completed, None, None, None, None, Some(finished_at_unix_micros)) => {
				Some(Self::Completed {
					finished_at_unix_micros,
				})
			}
			(JobStatus::Failed, None, None, None, None, Some(finished_at_unix_micros)) => {
				Some(Self::Failed {
					finished_at_unix_micros,
				})
			}
			(
				JobStatus::Running,
				Some(worker_owner_id),
				Some(claimed_at_unix_micros),
				started_at,
				Some(execution_heartbeat_at_unix_micros),
				None,
			) => Some(Self::Running {
				worker_owner_id,
				claimed_at_unix_micros,
				execution: match started_at {
					Some(started_at_unix_micros) => JobExecution::Started {
						started_at_unix_micros,
					},
					None => JobExecution::Unstarted,
				},
				execution_heartbeat_at_unix_micros,
				stale_threshold: std::time::Duration::from_micros(
					stale_threshold_micros
						.filter(|value| *value > 0)?
						.cast_unsigned(),
				),
			}),
			_ => None,
		}
	}
}

/// Stored columns parsed together by [`JobLifecycle::from_stored_fields`].
pub(crate) struct StoredJobLifecycleFields {
	pub(crate) status: JobStatus,
	pub(crate) worker_owner_id: Option<WorkerOwnerId>,
	pub(crate) claimed_at: Option<i64>,
	pub(crate) started_at: Option<i64>,
	pub(crate) heartbeat_at: Option<i64>,
	pub(crate) finished_at: Option<i64>,
}

/// Queue job loaded from PostgreSQL.
#[derive(Clone, Eq, PartialEq)]
#[non_exhaustive]
pub struct Job {
	/// Job identifier.
	pub id: JobId,
	/// Task name.
	pub task_name: TaskName,
	/// Serialized payload with its schema, representation version and format.
	pub payload: JobPayload,
	/// Scheduling priority.
	pub priority: JobPriority,
	/// Terminal disposition fixed when this job was enqueued.
	pub dead_letters: QueueDeadLetterPolicy,
	/// Lifecycle state and state-specific timestamps.
	pub lifecycle: JobLifecycle,
	/// Earliest claim time as Unix microseconds.
	pub run_at_or_after_unix_micros: i64,
	/// Last error diagnostic. Workers render messages containing NUL as labeled JSON strings.
	pub last_error_msg: Option<String>,
	/// Retry attempts consumed.
	pub retry_count: u32,
	/// Maximum retry attempts configured on the job.
	pub max_retries: u32,
	/// Execution timeout configured on the job.
	pub timeout: JobTimeout,
	/// Active dedupe key, when present.
	pub dedupe_key: Option<DedupeKey>,
	/// Creation timestamp as Unix microseconds.
	pub created_at_unix_micros: i64,
	/// Last update timestamp as Unix microseconds.
	pub updated_at_unix_micros: i64,
}

impl fmt::Debug for Job {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("Job")
			.field("id", &self.id)
			.field("task_name", &self.task_name)
			.field("lifecycle", &self.lifecycle)
			.field("retry_count", &self.retry_count)
			.field("max_retries", &self.max_retries)
			.finish_non_exhaustive()
	}
}

/// Internal owned claim pairing a claimed [`Job`] with its unforgeable 32-byte claim capability.
#[derive(Clone, Eq, PartialEq)]
#[must_use = "a claimed queue job carries live worker authority; complete, retry, fail, or return it explicitly"]
pub(in crate::queue) struct ClaimedJob {
	job: Arc<Job>,
	receipt: ClaimReceipt,
}

/// Heartbeat batches need authority and identity but no payload.
#[derive(Clone, Eq, PartialEq)]
pub(in crate::queue) struct ClaimReceipt {
	job_id: JobId,
	worker_owner_id: WorkerOwnerId,
	claim_token: WorkerClaimToken,
}

impl ClaimedJob {
	pub(crate) fn new(
		job: Job,
		worker_owner_id: WorkerOwnerId,
		claim_token: WorkerClaimToken,
	) -> Self {
		Self {
			receipt: ClaimReceipt {
				job_id: job.id,
				worker_owner_id,
				claim_token,
			},
			job: Arc::new(job),
		}
	}

	/// Returns the claimed job snapshot.
	pub fn job(&self) -> &Job {
		&self.job
	}

	/// Returns the claimed job ID.
	pub fn job_id(&self) -> JobId {
		self.receipt.job_id()
	}

	pub(in crate::queue) fn into_receipt(self) -> ClaimReceipt {
		self.receipt
	}

	pub(in crate::queue) fn receipt(&self) -> &ClaimReceipt {
		&self.receipt
	}

	pub(in crate::queue) fn worker_owner_id(&self) -> &WorkerOwnerId {
		self.receipt.worker_owner_id()
	}

	pub(in crate::queue) fn claim_token(&self) -> &WorkerClaimToken {
		self.receipt.claim_token()
	}
}

impl ClaimReceipt {
	pub(in crate::queue) fn job_id(&self) -> JobId {
		self.job_id
	}

	/// Returns the observable worker owner label attached to this claim.
	pub fn worker_owner_id(&self) -> &WorkerOwnerId {
		&self.worker_owner_id
	}

	/// Returns the private 32-byte capability token proving this claim.
	pub(in crate::queue) fn claim_token(&self) -> &WorkerClaimToken {
		&self.claim_token
	}
}

impl fmt::Debug for ClaimedJob {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("ClaimedJob")
			.field("job", &self.job)
			.field("worker_owner_id", self.worker_owner_id())
			.field("claim_token", self.claim_token())
			.finish()
	}
}

/// Outcome of a worker-owned mutation authorized by a claim capability.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OwnedJobUpdate<T> {
	/// The job transitioned under this claim's authority.
	Applied(T),
	/// The job no longer exists, is not running, or is no longer held by this claim.
	NotRunning,
}

/// Result of checking one worker claim during a nonblocking heartbeat.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HeartbeatOutcome {
	Renewed,
	NotHeld,
	Contended,
}

/// Reason a job moved into dead-letter storage.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeadLetterReason {
	/// The job exhausted its retry budget.
	MaxRetriesExceeded,
	/// The task handler returned a permanent error.
	PermanentError,
	/// An operator action moved the job to dead-letter storage.
	OperatorAction,
	/// The claim missed its heartbeat deadline with no retries left.
	ExecutionExpired,
}

impl DeadLetterReason {
	/// Returns the persisted text name of this reason.
	pub fn as_str(self) -> &'static str {
		match self {
			Self::MaxRetriesExceeded => c::QUEUE_DEAD_LETTER_REASON_MAX_RETRIES_EXCEEDED,
			Self::PermanentError => c::QUEUE_DEAD_LETTER_REASON_PERMANENT_ERROR,
			Self::OperatorAction => c::QUEUE_DEAD_LETTER_REASON_OPERATOR_ACTION,
			Self::ExecutionExpired => c::QUEUE_DEAD_LETTER_REASON_EXECUTION_EXPIRED,
		}
	}

	/// Encodes this reason as its PostgreSQL `int2` wire code.
	pub(crate) const fn to_code(self) -> i16 {
		match self {
			Self::MaxRetriesExceeded => c::QUEUE_DEAD_LETTER_REASON_CODE_MAX_RETRIES_EXCEEDED,
			Self::PermanentError => c::QUEUE_DEAD_LETTER_REASON_CODE_PERMANENT_ERROR,
			Self::OperatorAction => c::QUEUE_DEAD_LETTER_REASON_CODE_OPERATOR_ACTION,
			Self::ExecutionExpired => c::QUEUE_DEAD_LETTER_REASON_CODE_EXECUTION_EXPIRED,
		}
	}

	/// Decodes a PostgreSQL `int2` wire code into a dead-letter reason.
	pub(crate) const fn from_code(code: i16) -> Option<Self> {
		match code {
			c::QUEUE_DEAD_LETTER_REASON_CODE_MAX_RETRIES_EXCEEDED => Some(Self::MaxRetriesExceeded),
			c::QUEUE_DEAD_LETTER_REASON_CODE_PERMANENT_ERROR => Some(Self::PermanentError),
			c::QUEUE_DEAD_LETTER_REASON_CODE_OPERATOR_ACTION => Some(Self::OperatorAction),
			c::QUEUE_DEAD_LETTER_REASON_CODE_EXECUTION_EXPIRED => Some(Self::ExecutionExpired),
			_ => None,
		}
	}
}

/// Queue job loaded from dead-letter storage.
#[derive(Clone, Eq, PartialEq)]
#[non_exhaustive]
pub struct DeadLetterJob {
	/// Dead-letter row identifier.
	pub id: DeadLetterId,
	/// Original job identifier.
	pub original_job_id: JobId,
	/// Task name.
	pub task_name: TaskName,
	/// Serialized payload with its schema, representation version and format.
	pub payload: JobPayload,
	/// Scheduling priority.
	pub priority: JobPriority,
	/// Terminal disposition fixed when this job was enqueued.
	pub dead_letters: QueueDeadLetterPolicy,
	/// Error diagnostic captured at dead-letter time. Workers render messages containing NUL
	/// as labeled JSON strings.
	pub last_error_msg: String,
	/// Retry attempts consumed before dead-lettering.
	pub retry_count: u32,
	/// Maximum retry attempts configured on the original job.
	pub max_retries: u32,
	/// Execution timeout carried by the original job.
	pub timeout: JobTimeout,
	/// Dedupe key carried by the original job, when present.
	pub dedupe_key: Option<DedupeKey>,
	/// Why the job was dead-lettered.
	pub reason: DeadLetterReason,
	/// Dead-letter timestamp as Unix microseconds.
	pub dead_lettered_at_unix_micros: i64,
	/// Original job creation timestamp as Unix microseconds.
	pub created_at_unix_micros: i64,
}

impl fmt::Debug for DeadLetterJob {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("DeadLetterJob")
			.field("id", &self.id)
			.field("original_job_id", &self.original_job_id)
			.field("task_name", &self.task_name)
			.field("reason", &self.reason)
			.field("retry_count", &self.retry_count)
			.field("max_retries", &self.max_retries)
			.finish_non_exhaustive()
	}
}
