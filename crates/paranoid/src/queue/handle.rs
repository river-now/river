//! Public Queue handles ([`PgQueue`], [`PgClaimedJob`], and [`PgQueueReader`]) and request/result
//! types backed by dedicated typed V2 PostgreSQL tables.

use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;

use crate::TaskError;
use crate::contract::constants as c;
use crate::db::{Database, Pool, Read, Tx, Write};
use crate::error::ParanoidError;
use crate::fleet::ClaimDuration;
use crate::installation::QueueDeadLetterPolicy;
use crate::installation::context::RuntimeContext;
use crate::installation::layout::{PgLayout, V1LegacyLayout};
use crate::installation::lifecycle::RuntimeLifecycle;
use crate::installation::mode::SharedRuntimeMode;

use super::claim_token::WorkerClaimToken;
use super::constants::{
	MAX_CLAIM_BATCH, MAX_PAYLOAD_JSON_SIZE_LIMIT, MAX_RECLAIM_BATCH, MAX_RETRIES,
};
use super::job_model::{
	ClaimedJob, DeadLetterId, DeadLetterJob, DeadLetterReason, EnqueueOptions, EnqueueResult, Job,
	JobId, JobRunAtOrAfter, JobStatus, OwnedJobUpdate,
};
use super::names::{TaskName, WorkerName, WorkerOwnerId};
use super::preparation::prepare_enqueue_request;
use super::storage::{RetryConsumption, ReturnPendingFilter};
use super::task_def::TaskDef;
use super::validation::{is_error_msg_storable, validate_retry_schedule};
use super::worker::model::{TaskRegistry, ValidatedWorkerConfig, WorkerHandle};

/// Handle to the durable Queue of a [`Paranoid`](crate::runtime::Paranoid).
#[derive(Clone)]
pub struct PgQueue {
	ctx: Arc<RuntimeContext>,
	payload_json_size_limit: usize,
}

impl fmt::Debug for PgQueue {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgQueue")
			.field("schema", &self.ctx.layout.schema().as_str())
			.field("payload_json_size_limit", &self.payload_json_size_limit)
			.finish()
	}
}

impl PgQueue {
	/// Builds a Queue handle backed by `ctx` with a validated JSON payload size limit.
	pub(crate) fn new(
		ctx: Arc<RuntimeContext>,
		payload_json_size_limit: usize,
	) -> Result<Self, ParanoidError> {
		if payload_json_size_limit == 0 || payload_json_size_limit > MAX_PAYLOAD_JSON_SIZE_LIMIT {
			return Err(ParanoidError::invalid_input(
				"payload_json_size_limit",
				format!(
					"queue payload JSON size limit must be between 1 and {MAX_PAYLOAD_JSON_SIZE_LIMIT} bytes"
				),
			));
		}
		Ok(Self {
			ctx,
			payload_json_size_limit,
		})
	}

	/// Returns a read-only handle sharing this runtime's storage and lifecycle.
	pub fn reader(&self) -> PgQueueReader {
		PgQueueReader::from_runtime(&self.ctx)
	}

	/// Enqueues one job for `def`'s task with `def`'s retry and timeout policy.
	///
	/// When `options.dedupe_key` matches an active pending or running job of the same task, this
	/// returns that existing job's identifier with `deduplicated == true`. Active dedupe keys are
	/// scoped per `(task_name, dedupe_key)`, so different tasks may reuse the same dedupe key
	/// independently. If the queue or task pauses enqueueing, this call inserts nothing and fails with
	/// [`ParanoidErrorKind::QueuePaused`](crate::ParanoidErrorKind::QueuePaused) or
	/// [`ParanoidErrorKind::TaskPaused`](crate::ParanoidErrorKind::TaskPaused).
	///
	/// The serialized JSON payload must have at most 100 nested arrays or objects along any path
	/// and at most this handle's `payload_json_size_limit` bytes.
	pub async fn enqueue<T: Serialize>(
		&self,
		database: impl Database<Write>,
		def: &TaskDef<T>,
		payload: &T,
		options: EnqueueOptions,
	) -> Result<EnqueueResult, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let request = prepare_enqueue_request(def, payload, options, self.payload_json_size_limit)?;
		self.ctx
			.write(database, c::QUEUE_ENQUEUE_LABEL, async |tx| {
				super::storage::write::enqueue(tx, &self.ctx, &request).await
			})
			.await
	}

	/// Claims the earliest due pending jobs matching `request.task_names`, up to
	/// `request.limit` capped at [`MAX_CLAIM_BATCH`]. Native storage uses one claim statement.
	/// In a caller's transaction a savepoint protects the whole batch if decoding fails
	/// after PostgreSQL updates the rows.
	///
	/// Accepts either a [`&Pool<Write>`](crate::db::Pool) (running in its own transaction) or
	/// a caller's [`&mut Tx<Write>`](crate::db::Tx). The queue skips tasks with paused claims.
	pub async fn claim_due(
		&self,
		database: impl Database<Write>,
		request: PgClaimDueRequest<'_>,
	) -> Result<Vec<PgClaimedJob>, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		if request.task_names.is_empty() {
			return Ok(Vec::new());
		}
		let effective_limit = request.limit.get().min(MAX_CLAIM_BATCH);
		let owner = WorkerOwnerId::generate(request.worker_name)?;
		let mut tokens = Vec::with_capacity(effective_limit as usize);
		for _ in 0..effective_limit {
			tokens.push(WorkerClaimToken::generate()?);
		}
		let claimed = self
			.ctx
			.write_with_savepoint(database, c::QUEUE_CLAIM_DUE_LABEL, async |tx| {
				super::storage::write::claim_due(tx, &self.ctx, request.task_names, &owner, &tokens)
					.await
			})
			.await?;
		Ok(claimed
			.into_iter()
			.map(|claim| PgClaimedJob {
				ctx: Arc::clone(&self.ctx),
				claim,
			})
			.collect())
	}

	/// Deletes the pending job with `job_id`, preventing any worker from claiming it.
	pub async fn cancel_pending_job(
		&self,
		database: impl Database<Write>,
		job_id: JobId,
	) -> Result<PgJobChangeResult, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		self.ctx
			.write(database, c::QUEUE_CANCEL_PENDING_LABEL, async |tx| {
				super::storage::maintenance::cancel_pending_job(tx, &self.ctx, job_id).await
			})
			.await
	}

	/// Resets a failed job to pending with `retry_count = 0`, due at `run_at_or_after` (or at the
	/// database clock when `None`). Fails with
	/// [`ParanoidErrorKind::DedupeKeyHeld`](crate::ParanoidErrorKind::DedupeKeyHeld) if another
	/// active job holds the same dedupe key.
	pub async fn retry_failed_job(
		&self,
		database: impl Database<Write>,
		job_id: JobId,
		run_at_or_after: Option<JobRunAtOrAfter>,
	) -> Result<PgJobChangeResult, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		self.ctx
			.write(database, c::QUEUE_RETRY_FAILED_LABEL, async |tx| {
				super::storage::maintenance::retry_failed_job(
					tx,
					&self.ctx,
					job_id,
					run_at_or_after,
				)
				.await
			})
			.await
	}

	/// Atomically deletes `dead_letter_id` and inserts a new pending job with the dead letter's
	/// task, payload, retry budget, timeout, and dedupe key. Fails with
	/// [`ParanoidErrorKind::DedupeKeyHeld`](crate::ParanoidErrorKind::DedupeKeyHeld) if another
	/// active job holds the same dedupe key.
	pub async fn requeue_dead_letter(
		&self,
		database: impl Database<Write>,
		dead_letter_id: DeadLetterId,
		run_at_or_after: Option<JobRunAtOrAfter>,
	) -> Result<PgRequeueDeadLetterResult, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let new_job_id = JobId::generate().map_err(|error| {
			ParanoidError::internal_with_source("queue job id generation failed", error)
		})?;
		self.ctx
			.write(database, c::QUEUE_REQUEUE_DEAD_LETTER_LABEL, async |tx| {
				super::storage::maintenance::requeue_dead_letter(
					tx,
					&self.ctx,
					dead_letter_id,
					new_job_id,
					run_at_or_after,
				)
				.await
			})
			.await
	}

	/// Deletes the dead letter with `dead_letter_id`.
	pub async fn delete_dead_letter(
		&self,
		database: impl Database<Write>,
		dead_letter_id: DeadLetterId,
	) -> Result<PgDeleteDeadLetterResult, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		self.ctx
			.write(database, c::QUEUE_DELETE_DEAD_LETTER_LABEL, async |tx| {
				super::storage::maintenance::delete_dead_letter(tx, &self.ctx, dead_letter_id).await
			})
			.await
	}

	/// Pauses the selected operations without changing any other pause.
	/// A pause applies to statements that see its commit. It does not cancel
	/// work that a worker already claimed. V1 coexistence requires `Both`.
	pub async fn pause(
		&self,
		database: impl Database<Write>,
		target: &PgQueuePauseTarget,
		operations: PgQueuePause,
	) -> Result<(), ParanoidError> {
		self.change_pause(database, target, PauseChange::Pause(operations))
			.await
	}

	/// Resumes the selected operations for this target. A queue pause and a
	/// task pause apply independently. V1 coexistence requires `Both`.
	pub async fn resume(
		&self,
		database: impl Database<Write>,
		target: &PgQueuePauseTarget,
		operations: PgQueuePause,
	) -> Result<(), ParanoidError> {
		self.change_pause(database, target, PauseChange::Resume(operations))
			.await
	}

	async fn change_pause(
		&self,
		database: impl Database<Write>,
		target: &PgQueuePauseTarget,
		change: PauseChange,
	) -> Result<(), ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		self.ctx
			.write(database, c::QUEUE_PAUSE_LABEL, async |tx| {
				super::storage::maintenance::change_pause(tx, &self.ctx, target, change).await
			})
			.await
	}

	/// Returns the operations that this target pauses, or `None` if it pauses neither.
	pub async fn pause_state(
		&self,
		database: impl Database<Read>,
		target: &PgQueuePauseTarget,
	) -> Result<Option<PgQueuePause>, ParanoidError> {
		self.reader().pause_state(database, target).await
	}

	/// Reclaims up to `limit` running jobs with an `execution_heartbeat_at` older than the
	/// installation's stale threshold, oldest heartbeat first.
	///
	/// Unstarted claims return to pending without consuming a retry. Started claims consume one
	/// retry and return to pending when retries remain, or mark failed / move to dead-letter
	/// storage (`ExecutionExpired`) according to the installation's
	/// [`QueueDeadLetterPolicy`](crate::installation::QueueDeadLetterPolicy).
	pub async fn reclaim_stale_running_jobs(
		&self,
		database: impl Database<Write>,
		limit: NonZeroU32,
	) -> Result<u32, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let reclaim = async |tx: &mut Tx<'_, Write>| {
			super::storage::maintenance::reclaim_stale_running_jobs(tx, &self.ctx, limit.get())
				.await
		};
		let label = c::QUEUE_RECLAIM_STALE_LABEL;
		// Dead-letter recovery generates IDs in chunks. A later chunk can encounter
		// an unsupported format after earlier chunks have changed jobs.
		if self.ctx.queue_recovery.dead_letters() == QueueDeadLetterPolicy::MoveToDeadLetters
			&& limit.get() > MAX_RECLAIM_BATCH
		{
			self.ctx
				.write_with_savepoint(database, label, reclaim)
				.await
		} else {
			self.ctx.write(database, label, reclaim).await
		}
	}

	/// Deletes completed jobs, failed jobs, and dead letters older than their configured
	/// retention durations according to the PostgreSQL database clock, bounded by
	/// `options.max_deletions_per_category`.
	pub async fn cleanup(
		&self,
		database: impl Database<Write>,
		options: PgQueueCleanupOptions,
	) -> Result<PgQueueCleanupResult, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let pass = options.validated()?;
		self.ctx
			.write(database, c::QUEUE_CLEANUP_LABEL, async |tx| {
				super::storage::maintenance::cleanup(tx, &self.ctx, pass).await
			})
			.await
	}

	/// Starts a long-running worker on this runtime's pools.
	///
	/// The worker automatically observes [`Paranoid::initiate_shutdown`](crate::runtime::Paranoid::initiate_shutdown)
	/// and holds a runtime work guard until its in-flight jobs and maintenance tasks drain cleanly.
	pub fn start_worker(&self, config: PgWorkerConfig) -> Result<WorkerHandle, ParanoidError> {
		let work_guard = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let validated = ValidatedWorkerConfig::from_pg_config(&config, self.ctx.queue_recovery)?;
		let tokio_handle = tokio::runtime::Handle::try_current().map_err(|_| {
			ParanoidError::internal("queue worker requires an active Tokio runtime")
		})?;
		Ok(super::worker::steps::spawn_worker(
			Arc::clone(&self.ctx),
			&tokio_handle,
			work_guard,
			config.worker_name,
			config.task_registry,
			validated,
		))
	}
}

/// Inputs for [`PgQueue::claim_due`].
pub struct PgClaimDueRequest<'a> {
	/// Tasks that the caller can execute.
	pub task_names: &'a [TaskName],
	/// Logical worker name prefixing the diagnostic `WorkerOwnerId` label.
	pub worker_name: &'a WorkerName,
	/// Maximum number of due pending jobs to claim in this statement (capped at [`MAX_CLAIM_BATCH`]).
	pub limit: NonZeroU32,
}

/// One claimed running job holding its private 32-byte claim capability.
///
/// A missed heartbeat makes the job eligible for recovery. The holder retains
/// authority until recovery or another transition revokes the claim.
///
/// Shutdown prevents new execution. During shutdown, callers may settle existing work
/// until the runtime drains its last operation and closes cleanup admission.
/// Every state transition checks the exact claim token, so an operation after another worker has
/// reclaimed the job fails with
/// [`ParanoidErrorKind::ClaimLost`](crate::ParanoidErrorKind::ClaimLost) without modifying the row.
pub struct PgClaimedJob {
	ctx: Arc<RuntimeContext>,
	claim: ClaimedJob,
}

impl fmt::Debug for PgClaimedJob {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgClaimedJob")
			.field("job", self.claim.job())
			.field("worker_owner_id", self.claim.worker_owner_id())
			.finish()
	}
}

impl PgClaimedJob {
	/// Returns the claimed job snapshot.
	pub fn job(&self) -> &Job {
		self.claim.job()
	}

	/// Returns the claimed job identifier.
	pub fn job_id(&self) -> JobId {
		self.claim.job_id()
	}

	/// Returns the observable worker owner label attached to this claim.
	pub fn worker_owner_id(&self) -> &WorkerOwnerId {
		self.claim.worker_owner_id()
	}

	/// Records that handler execution has started.
	pub async fn start_execution(
		&self,
		database: impl Database<Write>,
	) -> Result<(), ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let update = self
			.ctx
			.write(database, c::QUEUE_START_EXECUTION_LABEL, async |tx| {
				super::storage::write::start_execution(tx, &self.ctx, &self.claim).await
			})
			.await?;
		require_applied(update)
	}

	/// Refreshes the running job's execution heartbeat monotonically.
	pub async fn heartbeat(&self, database: impl Database<Write>) -> Result<(), ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_cleanup()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let update = self
			.ctx
			.write(database, c::QUEUE_HEARTBEAT_LABEL, async |tx| {
				super::storage::write::heartbeat(tx, &self.ctx, &self.claim).await
			})
			.await?;
		require_applied(update)
	}

	/// Marks the running job completed and releases its claim.
	pub async fn complete(&self, database: impl Database<Write>) -> Result<(), ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_cleanup()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let update = self
			.ctx
			.write(database, c::QUEUE_COMPLETE_LABEL, async |tx| {
				super::storage::write::complete(tx, &self.ctx, &self.claim).await
			})
			.await?;
		require_applied(update)
	}

	/// Commits completion and the callback's database writes in one transaction.
	///
	/// Paranoid checks the claim and locks the job before invoking the callback.
	/// If recovery won the race, this returns [`TaskError::ClaimLost`] without
	/// invoking the callback. A callback error rolls back both completion and
	/// its writes. Keep the callback short and perform external work separately.
	/// If the commit outcome is unknown, Paranoid reports it without retrying.
	pub async fn complete_with<R, E>(
		&self,
		pool: &Pool<Write>,
		finalize_fn: impl AsyncFnOnce(&mut Tx<'_, Write>) -> Result<R, E>,
	) -> Result<R, TaskError<E>> {
		let _work = self
			.ctx
			.lifecycle
			.enter_cleanup()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		self.ctx
			.write(pool, c::QUEUE_COMPLETE_LABEL, async |tx| {
				super::storage::write::complete_with(tx, &self.ctx, &self.claim, finalize_fn).await
			})
			.await
	}

	/// Returns the claimed job (whether started or unstarted) to pending without consuming a retry.
	pub async fn return_pending(
		&self,
		database: impl Database<Write>,
	) -> Result<(), ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_cleanup()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let update = self
			.ctx
			.write(database, c::QUEUE_RETURN_PENDING_LABEL, async |tx| {
				super::storage::write::return_pending(
					tx,
					&self.ctx,
					&self.claim,
					ReturnPendingFilter::Any,
				)
				.await
			})
			.await?;
		require_applied(update)
	}

	/// Returns the job to pending due after `retry_after`, consumes one retry, records
	/// `error_msg`, and releases the claim. Fractional microseconds round up.
	pub async fn schedule_retry(
		&self,
		database: impl Database<Write>,
		retry_after: Duration,
		error_msg: String,
	) -> Result<(), ParanoidError> {
		let new_retry_count = self
			.claim
			.job()
			.retry_count
			.checked_add(1)
			.filter(|&count| count <= MAX_RETRIES)
			.ok_or_else(|| ParanoidError::overflow("queue retry count overflowed int4"))?;
		let delay_micros = validate_retry_schedule(retry_after, &error_msg)?;
		let _work = self
			.ctx
			.lifecycle
			.enter_cleanup()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let update = self
			.ctx
			.write(database, c::QUEUE_SCHEDULE_RETRY_LABEL, async |tx| {
				super::storage::write::schedule_retry(
					tx,
					&self.ctx,
					&self.claim,
					new_retry_count,
					delay_micros,
					&error_msg,
				)
				.await
			})
			.await?;
		require_applied(update)
	}

	/// Terminally fails the running job, consuming one attempt and releasing the claim.
	///
	/// Under [`QueueDeadLetterPolicy::MoveToDeadLetters`](crate::installation::QueueDeadLetterPolicy::MoveToDeadLetters),
	/// this atomically marks the job dead-lettered in `paranoid_queue_jobs` with a fresh
	/// [`DeadLetterId`] and [`DeadLetterReason::PermanentError`] in a single SQL statement.
	pub async fn fail(
		&self,
		database: impl Database<Write>,
		error_msg: String,
	) -> Result<(), ParanoidError> {
		if !is_error_msg_storable(&error_msg) {
			return Err(ParanoidError::invalid_input(
				"error_msg",
				"queue error message must not contain null bytes",
			));
		}
		let _work = self
			.ctx
			.lifecycle
			.enter_cleanup()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let update = self
			.ctx
			.write(database, c::QUEUE_FAIL_LABEL, async |tx| {
				super::storage::write::fail(
					tx,
					&self.ctx,
					&self.claim,
					&error_msg,
					RetryConsumption::ConsumeAttempt,
					DeadLetterReason::PermanentError,
					None,
				)
				.await
			})
			.await?;
		match update {
			OwnedJobUpdate::Applied(_) => Ok(()),
			OwnedJobUpdate::NotRunning => Err(ParanoidError::claim_lost(
				"claimed queue job is no longer running",
			)),
		}
	}
}

fn require_applied<T>(update: OwnedJobUpdate<T>) -> Result<T, ParanoidError> {
	match update {
		OwnedJobUpdate::Applied(value) => Ok(value),
		OwnedJobUpdate::NotRunning => Err(ParanoidError::claim_lost(
			"claimed queue job is no longer running",
		)),
	}
}

/// Read-only Queue handle for inspecting jobs, dead letters, and pause states without granting
/// mutation authority.
#[derive(Clone)]
pub struct PgQueueReader {
	layout: PgLayout,
	v1_layout: V1LegacyLayout,
	mode: SharedRuntimeMode,
	lifecycle: Option<Arc<RuntimeLifecycle>>,
}

impl fmt::Debug for PgQueueReader {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgQueueReader")
			.field("schema", &self.layout.schema().as_str())
			.finish()
	}
}

impl PgQueueReader {
	/// Constructs a detached read-only Queue reader for
	/// [`DetachedObserver`](crate::runtime::DetachedObserver).
	pub(crate) fn from_observer(
		layout: PgLayout,
		v1_layout: V1LegacyLayout,
		mode: SharedRuntimeMode,
	) -> Self {
		Self {
			layout,
			v1_layout,
			mode,
			lifecycle: None,
		}
	}

	/// Constructs a Queue reader bound to a live [`RuntimeContext`].
	pub(crate) fn from_runtime(ctx: &Arc<RuntimeContext>) -> Self {
		Self {
			layout: ctx.layout.clone(),
			v1_layout: ctx.v1_layout.clone(),
			mode: ctx.mode.clone(),
			lifecycle: Some(Arc::clone(&ctx.lifecycle)),
		}
	}

	fn enter_runtime_work(
		&self,
	) -> Result<Option<crate::installation::lifecycle::RuntimeWorkGuard>, ParanoidError> {
		match &self.lifecycle {
			Some(lifecycle) => lifecycle
				.enter_work()
				.map(Some)
				.ok_or_else(ParanoidError::runtime_stopped),
			None => Ok(None),
		}
	}

	/// Fetches the job with `job_id`, or `None` if absent.
	pub async fn get_job(
		&self,
		database: impl Database<Read>,
		job_id: JobId,
	) -> Result<Option<Job>, ParanoidError> {
		let _work = self.enter_runtime_work()?;
		self.mode
			.read(
				database,
				c::QUEUE_READ_JOBS_LABEL,
				&self.layout,
				&self.v1_layout,
				async |tx| {
					super::storage::read::get_job(tx, &self.layout, &self.v1_layout, job_id).await
				},
			)
			.await
	}

	/// Lists jobs matching `options.statuses` and `options.task` in ascending job-ID order.
	pub async fn list_jobs(
		&self,
		database: impl Database<Read>,
		options: PgListJobsOptions,
	) -> Result<PgListJobsResult, ParanoidError> {
		let _work = self.enter_runtime_work()?;
		if options.statuses.is_empty() {
			return Err(ParanoidError::invalid_input(
				"statuses",
				"queue job listing requires at least one status filter",
			));
		}
		self.mode
			.read(
				database,
				c::QUEUE_READ_JOBS_LABEL,
				&self.layout,
				&self.v1_layout,
				async |tx| {
					super::storage::read::list_jobs(tx, &self.layout, &self.v1_layout, &options)
						.await
				},
			)
			.await
	}

	/// Fetches the dead letter with `dead_letter_id`, or `None` if absent.
	pub async fn get_dead_letter(
		&self,
		database: impl Database<Read>,
		dead_letter_id: DeadLetterId,
	) -> Result<Option<DeadLetterJob>, ParanoidError> {
		let _work = self.enter_runtime_work()?;
		self.mode
			.read(
				database,
				c::QUEUE_LIST_DEAD_LETTERS_LABEL,
				&self.layout,
				&self.v1_layout,
				async |tx| {
					super::storage::read::get_dead_letter(
						tx,
						&self.layout,
						&self.v1_layout,
						dead_letter_id,
					)
					.await
				},
			)
			.await
	}

	/// Lists dead letters in ascending dead-letter-ID order.
	pub async fn list_dead_letters(
		&self,
		database: impl Database<Read>,
		options: PgListDeadLettersOptions,
	) -> Result<PgListDeadLettersResult, ParanoidError> {
		let _work = self.enter_runtime_work()?;
		self.mode
			.read(
				database,
				c::QUEUE_LIST_DEAD_LETTERS_LABEL,
				&self.layout,
				&self.v1_layout,
				async |tx| {
					super::storage::read::list_dead_letters(
						tx,
						&self.layout,
						&self.v1_layout,
						options.limit,
						options.cursor_id,
					)
					.await
				},
			)
			.await
	}

	/// Returns the operations that this target pauses, or `None` if it pauses neither.
	///
	/// Queue pauses and task pauses are independent, so checking
	/// [`PgQueuePauseTarget::Task`] inspects only that task's pause row.
	pub async fn pause_state(
		&self,
		database: impl Database<Read>,
		target: &PgQueuePauseTarget,
	) -> Result<Option<PgQueuePause>, ParanoidError> {
		let _work = self.enter_runtime_work()?;
		self.mode
			.read(
				database,
				c::QUEUE_PAUSE_LABEL,
				&self.layout,
				&self.v1_layout,
				async |tx| {
					super::storage::read::pause_state(tx, &self.layout, &self.v1_layout, target)
						.await
				},
			)
			.await
	}
}

// ---------------------------------------------------------------------------
// Options, filters, and results
// ---------------------------------------------------------------------------

/// Which tasks' jobs a listing returns.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PgJobTaskFilter {
	/// Jobs of every task.
	AllTasks,
	/// Jobs of one specific task.
	Task(TaskName),
}

/// Filters and page bounds for [`PgQueueReader::list_jobs`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PgListJobsOptions {
	/// Statuses to include. Must be non-empty.
	pub statuses: Vec<JobStatus>,
	/// Task filter.
	pub task: PgJobTaskFilter,
	/// Maximum number of jobs returned in one page.
	pub limit: NonZeroU32,
	/// Cursor job ID after which the page starts, or `None` to start from the first job.
	pub cursor_id: Option<JobId>,
}

/// One page returned by [`PgQueueReader::list_jobs`].
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct PgListJobsResult {
	/// Listed jobs ordered by ascending job ID.
	pub jobs: Vec<Job>,
	/// Cursor to fetch the next page, present when additional matching jobs exist.
	pub next_cursor_id: Option<JobId>,
}

/// Page bounds for [`PgQueueReader::list_dead_letters`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PgListDeadLettersOptions {
	/// Maximum number of dead letters returned in one page.
	pub limit: NonZeroU32,
	/// Cursor dead-letter ID after which the page starts, or `None` to start from the first row.
	pub cursor_id: Option<DeadLetterId>,
}

/// One page returned by [`PgQueueReader::list_dead_letters`].
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct PgListDeadLettersResult {
	/// Listed dead letters ordered by ascending dead-letter ID.
	pub dead_letters: Vec<DeadLetterJob>,
	/// Cursor to fetch the next page, present when additional dead letters exist.
	pub next_cursor_id: Option<DeadLetterId>,
}

/// Retention ages and batch limit for [`PgQueue::cleanup`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PgQueueCleanupOptions {
	/// Delete completed jobs with a `finished_at` timestamp older than this duration.
	pub completed_jobs_older_than: Duration,
	/// Delete failed jobs with a `finished_at` timestamp older than this duration.
	pub failed_jobs_older_than: Duration,
	/// Delete dead letters with a `dead_lettered_at` timestamp older than this duration.
	pub dead_letter_jobs_older_than: Duration,
	/// Maximum number of records deleted per category (completed, failed, dead letters).
	pub max_deletions_per_category: NonZeroU32,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct QueueCleanupPass {
	pub(super) completed_retention_micros: i64,
	pub(super) failed_retention_micros: i64,
	pub(super) dead_letter_retention_micros: i64,
	pub(super) max_deletions_per_category: NonZeroU32,
}

impl PgQueueCleanupOptions {
	pub(super) fn validated(self) -> Result<QueueCleanupPass, crate::InvalidInputError> {
		// Age is integral in microseconds. A strict age > threshold comparison is
		// equivalent to age > floor(threshold), even for a sub-microsecond fraction.
		let micros = |field: &'static str, duration: Duration| {
			i64::try_from(duration.as_micros()).map_err(|_| {
				crate::InvalidInputError::new(
					field,
					"queue cleanup retention duration exceeds signed 64-bit microseconds",
				)
			})
		};
		Ok(QueueCleanupPass {
			completed_retention_micros: micros(
				"completed_jobs_older_than",
				self.completed_jobs_older_than,
			)?,
			failed_retention_micros: micros("failed_jobs_older_than", self.failed_jobs_older_than)?,
			dead_letter_retention_micros: micros(
				"dead_letter_jobs_older_than",
				self.dead_letter_jobs_older_than,
			)?,
			max_deletions_per_category: self.max_deletions_per_category,
		})
	}
}

/// Number of records deleted by one [`PgQueue::cleanup`] pass.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct PgQueueCleanupResult {
	/// Completed jobs deleted.
	pub completed_count: u32,
	/// Failed jobs deleted.
	pub failed_count: u32,
	/// Dead letters deleted.
	pub dead_letter_count: u32,
}

/// Outcome of an operator job state change targeting one job ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PgJobChangeResult {
	/// The job changed as requested.
	Changed,
	/// No job exists with that identifier.
	NotFound,
	/// The job's status did not match what the operation required, so nothing changed.
	StatusMismatch {
		/// Observed job status.
		actual: JobStatus,
	},
}

/// Outcome of [`PgQueue::requeue_dead_letter`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PgRequeueDeadLetterResult {
	/// The dead letter was deleted and replaced with a new pending job.
	Requeued {
		/// Identifier of the new pending job.
		job_id: JobId,
	},
	/// No dead letter exists with that identifier.
	NotFound,
}

/// Outcome of [`PgQueue::delete_dead_letter`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PgDeleteDeadLetterResult {
	/// The dead letter was deleted.
	Deleted,
	/// No dead letter exists with that identifier.
	NotFound,
}

/// Operations that an operator can pause independently.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
pub enum PgQueuePause {
	/// Reject producer calls to [`PgQueue::enqueue`]. Workers can drain
	/// pending jobs. Retries and explicit dead-letter recovery remain available.
	Enqueue = c::QUEUE_PAUSE_ENQUEUE,
	/// Stop workers from claiming pending jobs. Producers can still enqueue.
	Claims = c::QUEUE_PAUSE_CLAIMS,
	/// Pause both enqueueing and claiming.
	Both = c::QUEUE_PAUSE_BOTH,
}

pub(super) enum PauseChange {
	Pause(PgQueuePause),
	Resume(PgQueuePause),
}

/// Scope targeted by [`PgQueue::pause`], [`PgQueue::resume`], and [`PgQueueReader::pause_state`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PgQueuePauseTarget {
	/// The entire queue.
	Queue,
	/// One specific task.
	Task(TaskName),
}

// ---------------------------------------------------------------------------
// Worker configuration
// ---------------------------------------------------------------------------

/// Periodic stale-claim recovery schedule run alongside a Queue worker.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PgWorkerReclaimConfig {
	/// Positive interval between stale-claim recovery passes.
	pub interval: Duration,
	/// Maximum number of stale running jobs reclaimed per pass.
	pub batch_size: NonZeroU32,
}

/// Periodic finished-job and dead-letter cleanup configuration for a Queue worker.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PgWorkerCleanup {
	/// This worker does not run periodic cleanup.
	Disabled,
	/// This worker competes for the installation's Queue cleanup lease and runs bounded cleanup
	/// passes periodically while holding it.
	Periodic(PgWorkerCleanupConfig),
}

/// Schedule, retention ages, and lease duration for periodic worker cleanup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PgWorkerCleanupConfig {
	/// Positive interval between completed cleanup cycles. Cleanup lease acquisition
	/// applies ±25% jitter, so the full range must fit the local monotonic clock.
	pub interval: Duration,
	/// Retention ages and per-category deletion limit for each cleanup pass.
	pub options: PgQueueCleanupOptions,
	/// Delay inserted between consecutive full-limit passes within one cleanup cycle.
	pub delay_between_passes: Duration,
	/// Lease duration acquired on `background_pool` while running cleanup.
	pub lease_duration: ClaimDuration,
}

/// Configuration for [`PgQueue::start_worker`].
///
/// Local waits and timeouts must fit the platform monotonic clock when the worker starts.
/// PostgreSQL evaluates retention ages and retry schedules against its own clock.
pub struct PgWorkerConfig {
	/// Logical worker name prefixing diagnostic `WorkerOwnerId` labels.
	pub worker_name: WorkerName,
	/// Registered task handlers executed by this worker.
	pub task_registry: TaskRegistry,
	/// Positive interval between idle polls for due jobs.
	pub poll_interval: Duration,
	/// Maximum random startup delay before the first claim (`Duration::ZERO` disables jitter).
	/// The maximum must fit the local monotonic clock.
	pub startup_jitter_max_delay: Duration,
	/// Maximum concurrent in-flight jobs (`1..=MAX_WORKER_CONCURRENCY`).
	pub concurrency: u32,
	/// Optional per-query claim batch cap (`1..=MAX_CLAIM_BATCH`). Defaults to
	/// `concurrency.min(MAX_CLAIM_BATCH)`.
	pub claim_batch_size: Option<NonZeroU32>,
	/// Positive interval between execution heartbeats; must be strictly less than the
	/// installation's `queue_recovery.stale_threshold()`.
	pub execution_heartbeat_interval: Duration,
	/// Maximum duration to wait for in-flight jobs to drain after shutdown before aborting
	/// remaining job tasks and returning unsettled claims to pending.
	pub shutdown_grace_period: Duration,
	/// Optional timeout enforced locally and via transaction-local PostgreSQL `statement_timeout`
	/// on each worker-owned database operation.
	pub database_operation_timeout: Option<Duration>,
	/// Positive backoff after the first retryable claim error.
	pub claim_error_min_backoff: Duration,
	/// Maximum backoff after consecutive retryable claim errors (must be at least
	/// `claim_error_min_backoff`).
	pub claim_error_max_backoff: Duration,
	/// Optional periodic stale-claim recovery schedule.
	pub reclaim: Option<PgWorkerReclaimConfig>,
	/// Periodic finished-job and dead-letter cleanup configuration.
	pub cleanup: PgWorkerCleanup,
}
