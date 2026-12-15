//! Single-job execution lifecycle, heartbeat supervision, panic isolation, and shutdown cleanup.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use primitives_rs::time::sleep_for;
use tokio::runtime::Handle as RuntimeHandle;
use tokio::sync::oneshot;

use crate::TaskError;
use crate::contract::constants as c;
use crate::db::{Tx, Write, run_bounded_write_transaction, run_bounded_write_transaction_or_stop};
use crate::error::ParanoidError;
use crate::installation::context::RuntimeContext;
use crate::installation::lifecycle::return_after_claim_transaction;

use super::model::{
	JobCompletion, JobExecutionCtx, JobFailure, NewestJobHeartbeat, ProcessedJobOutcome,
	RetryPolicy, RuntimeCancellationSignal, WorkerRunLoopSummary, WorkerRuntime,
};
use crate::queue::constants::MAX_RETRIES;
use crate::queue::job_model::{
	ClaimReceipt, ClaimedJob, DeadLetterReason, HeartbeatOutcome, OwnedJobUpdate,
};
use crate::queue::runtime_helpers::{
	OwnedRunningJobFailPersistence, OwnedRunningJobRetryPersistence, compute_queue_retry_backoff,
	fail_or_dead_letter_owned_running_job, mark_owned_running_job_started,
	return_available_owned_jobs_to_pending_batch, return_owned_started_running_job_to_pending,
	schedule_owned_running_job_retry,
};
use crate::queue::storage::ReturnPendingFilter;

/// The joined result of one job task.
pub(super) type JoinedJob =
	Result<Result<ProcessedJobOutcome, ParanoidError>, tokio::task::JoinError>;

/// Tracks in-flight job tasks and unsettled claims that must be returned to pending on shutdown or
/// error.
pub(super) struct WorkerJobs {
	tasks: tokio::task::JoinSet<Result<ProcessedJobOutcome, ParanoidError>>,
	running: HashMap<tokio::task::Id, ClaimReceipt>,
	unsettled: Vec<ClaimReceipt>,
}

impl WorkerJobs {
	pub(super) fn new() -> Self {
		Self {
			tasks: tokio::task::JoinSet::new(),
			running: HashMap::new(),
			unsettled: Vec::new(),
		}
	}

	pub(super) fn running_count(&self) -> usize {
		self.tasks.len()
	}

	pub(super) fn accept(
		&mut self,
		runtime: &WorkerRuntime,
		summary: &mut WorkerRunLoopSummary,
		claims: Vec<ClaimedJob>,
	) -> Result<(), ParanoidError> {
		let counted = summary.record_claimed_count(claims.len());
		if counted.is_err() || runtime.worker_shutdown_signal.is_cancellation_requested() {
			self.unsettled
				.extend(claims.into_iter().map(|job| job.into_receipt()));
		} else {
			for claim in claims {
				self.spawn(runtime, claim);
			}
		}
		counted
	}

	pub(super) fn spawn(&mut self, runtime: &WorkerRuntime, claimed_job: ClaimedJob) {
		let receipt = claimed_job.receipt().clone();
		let task = self
			.tasks
			.spawn(process_claimed_queue_job(runtime.clone(), claimed_job));
		self.running.insert(task.id(), receipt);
	}

	pub(super) async fn join_next(&mut self) -> Option<JoinedJob> {
		let (task, joined) = match self.tasks.join_next_with_id().await? {
			Ok((task, result)) => (task, Ok(result)),
			Err(error) => (error.id(), Err(error)),
		};
		let claimed_job = self
			.running
			.remove(&task)
			.expect("each running job task has a tracked claim");
		if !matches!(joined, Ok(Ok(_))) {
			self.unsettled.push(claimed_job);
		}
		Some(joined)
	}

	pub(super) fn abort_all(&mut self) {
		self.tasks.abort_all();
	}

	pub(super) fn unsettled(&self) -> &[ClaimReceipt] {
		&self.unsettled
	}
}

pub(super) async fn process_claimed_queue_job(
	runtime: WorkerRuntime,
	claimed_job: ClaimedJob,
) -> Result<ProcessedJobOutcome, ParanoidError> {
	let job = claimed_job.job();
	let registered_task = runtime
		.task_registry
		.registered_task(&job.task_name)
		.expect("worker claims only tasks present in its TaskRegistry");

	if job.retry_count > job.max_retries {
		return fail_or_dead_letter_running_job(
			&runtime,
			&claimed_job,
			c::QUEUE_MAX_RETRIES_EXCEEDED_ERROR_MESSAGE,
			false,
			DeadLetterReason::MaxRetriesExceeded,
		)
		.await;
	}

	let newest_heartbeat = NewestJobHeartbeat::new(tokio::time::Instant::now());
	match mark_owned_running_job_started(
		&runtime.ctx,
		&claimed_job,
		runtime.config.database_operation_timeout,
	)
	.await?
	{
		OwnedJobUpdate::Applied(()) => {}
		OwnedJobUpdate::NotRunning => return Ok(ProcessedJobOutcome::LostOwnership),
	}

	let job_cancellation_signal = RuntimeCancellationSignal::new();
	let ctx = JobExecutionCtx {
		ctx: Arc::clone(&runtime.ctx),

		claimed_job: claimed_job.clone(),
		worker_shutdown_signal: runtime.worker_shutdown_signal.clone(),
		job_cancellation_signal: job_cancellation_signal.clone(),
		database_operation_timeout: runtime.config.database_operation_timeout,
		newest_heartbeat: newest_heartbeat.clone(),
	};
	let handler_result = {
		let _heartbeat_registration = runtime.active_heartbeats.register(
			&claimed_job,
			newest_heartbeat.clone(),
			job_cancellation_signal.clone(),
		);
		run_queue_task_handler(
			(registered_task.handler)(ctx),
			&job_cancellation_signal,
			&newest_heartbeat,
			HandlerDeadlines {
				timeout: job.timeout.as_duration(),
				stale_threshold: runtime.config.stale_threshold,
			},
		)
		.await
	};

	if job_cancellation_signal.is_cancellation_requested() {
		Ok(ProcessedJobOutcome::LostOwnership)
	} else {
		match handler_result {
			Ok(completion) => {
				complete_processed_queue_job(
					&runtime,
					&claimed_job,
					&registered_task.retry_policy,
					completion,
				)
				.await
			}
			Err(error) => {
				handle_processed_queue_job_error(
					&runtime,
					&claimed_job,
					&registered_task.retry_policy,
					error,
				)
				.await
			}
		}
	}
}

struct HandlerDeadlines {
	timeout: Option<Duration>,
	stale_threshold: Duration,
}

async fn run_queue_task_handler(
	handler: impl Future<Output = Result<JobCompletion, JobFailure>>,
	job_cancellation_signal: &RuntimeCancellationSignal,
	newest_heartbeat: &NewestJobHeartbeat,
	deadlines: HandlerDeadlines,
) -> Result<JobCompletion, JobFailure> {
	let heartbeats_fail_for_stale_threshold = async {
		loop {
			let Some(stale_at) = newest_heartbeat
				.sent_at()
				.checked_add(deadlines.stale_threshold)
			else {
				return std::future::pending::<()>().await;
			};
			tokio::time::sleep_until(stale_at).await;
			if newest_heartbeat.sent_at().elapsed() >= deadlines.stale_threshold {
				return;
			}
		}
	};
	let timeout_passes = async {
		match deadlines.timeout {
			Some(timeout) => sleep_for(timeout).await,
			None => std::future::pending().await,
		}
	};
	let stale_failure = || JobFailure::retryable(c::QUEUE_HEARTBEAT_STALE_ERROR_MESSAGE);
	if newest_heartbeat.sent_at().elapsed() >= deadlines.stale_threshold {
		return Err(stale_failure());
	}
	// Arm the timeout before the handler's first poll. Once a stop condition
	// is ready, do not poll user code again, even if both woke together.
	tokio::select! {
		biased;
		() = job_cancellation_signal.wait_until_cancellation_requested() => {
			Err(JobFailure::retryable(c::QUEUE_JOB_OWNERSHIP_LOST_ERROR_MESSAGE))
		}
		() = heartbeats_fail_for_stale_threshold => Err(stale_failure()),
		() = timeout_passes => Err(JobFailure::retryable(c::QUEUE_JOB_TIMED_OUT_ERROR_MESSAGE)),
		result = queue_task_result_from_panic(handler) => result,
	}
}

/// Runs a handler future and turns panics into a sanitized permanent [`JobFailure`].
pub(in crate::queue) async fn queue_task_result_from_panic<R>(
	handler_future: impl Future<Output = Result<R, JobFailure>>,
) -> Result<R, JobFailure> {
	tokio::pin!(handler_future);
	match primitives_rs::future::CatchUnwind::new(handler_future).await {
		Ok(result) => result,
		Err(_payload) => Err(JobFailure::permanent(
			c::QUEUE_TASK_HANDLER_PANICKED_ERROR_MESSAGE,
		)),
	}
}

enum BatchHeartbeatOutcome {
	Renewed(Vec<HeartbeatOutcome>),
	Stopped,
}

/// Spawns the single worker-level heartbeat task renewing all active in-flight claims in one
/// `UNNEST` batch `UPDATE` statement per tick.
pub(super) fn start_worker_heartbeat_task(runtime: WorkerRuntime) -> WorkerHeartbeatTask {
	let (stop_sender, stop_receiver) = tokio::sync::oneshot::channel();
	WorkerHeartbeatTask::new(
		tokio::spawn(run_worker_heartbeat_loop(runtime, stop_receiver)),
		stop_sender,
	)
}

async fn run_worker_heartbeat_loop(
	runtime: WorkerRuntime,
	mut stop_receiver: oneshot::Receiver<()>,
) -> Result<(), ParanoidError> {
	loop {
		tokio::select! {
			biased;
			_ = &mut stop_receiver => return Ok(()),
			() = runtime.active_heartbeats.wait_until_non_empty() => {}
		}
		let period = runtime.config.execution_heartbeat_interval;
		let tick = sleep_for(period);
		tokio::pin!(tick);
		loop {
			tokio::select! {
				biased;
				_ = &mut stop_receiver => return Ok(()),
				() = runtime.active_heartbeats.wait_until_empty() => break,
				() = &mut tick => {
					// Count the database call toward the interval. After a delay,
					// send one heartbeat without a burst of missed ticks.
					tick.set(sleep_for(period));
					let snapshot = runtime.active_heartbeats.snapshot();
					if snapshot.is_empty() {
						break;
					}
					let claims: Vec<_> = snapshot
						.iter()
						.map(|entry| &entry.receipt)
						.collect();
					let sent_at = tokio::time::Instant::now();
					let batch_result = run_bounded_write_transaction_or_stop(
						&runtime.ctx.background_pool,
						c::QUEUE_HEARTBEAT_LABEL,
						runtime.config.database_operation_timeout,
						async {
							let _ = (&mut stop_receiver).await;
							BatchHeartbeatOutcome::Stopped
						},
						async |tx| {
							runtime.ctx.admit(tx).await?;
							super::super::storage::write::heartbeat_batch(
								tx,
								&runtime.ctx,
								&claims,
							)
							.await
							.map(BatchHeartbeatOutcome::Renewed)
						},
					)
					.await;
					match batch_result {
						Ok(BatchHeartbeatOutcome::Stopped) => return Ok(()),
						Ok(BatchHeartbeatOutcome::Renewed(renewed)) => {
							runtime
								.active_heartbeats
								.apply_batch_result(&snapshot, &renewed, sent_at);
						}
						Err(error) if !error.permits_worker_retry() => {
							// Returning Err triggers immediate worker abort in run_queue_worker_loop,
							// leaving still-owned in-flight claims unsettled for cleanup rather than
							// falsely marking them as LostOwnership.
							return Err(error);
						}
						Err(_) => {}
					}
				}
			}
		}
	}
}

pub(in crate::queue) struct WorkerHeartbeatTask {
	state: WorkerHeartbeatState,
}

enum WorkerHeartbeatState {
	Running {
		join: tokio::task::JoinHandle<Result<(), ParanoidError>>,
		stop: tokio::sync::oneshot::Sender<()>,
	},
	StopRequested(tokio::task::JoinHandle<Result<(), ParanoidError>>),
	Stopped,
}

impl WorkerHeartbeatTask {
	pub(in crate::queue) fn new(
		join_handle: tokio::task::JoinHandle<Result<(), ParanoidError>>,
		stop_sender: tokio::sync::oneshot::Sender<()>,
	) -> Self {
		Self {
			state: WorkerHeartbeatState::Running {
				join: join_handle,
				stop: stop_sender,
			},
		}
	}

	/// Waits for the heartbeat task to exit unexpectedly before stop has been requested.
	pub(super) async fn wait_unexpected_exit(&mut self) -> ParanoidError {
		let WorkerHeartbeatState::Running { join, .. } = &mut self.state else {
			return std::future::pending().await;
		};
		let result = join.await;
		self.state = WorkerHeartbeatState::Stopped;
		match result {
			Ok(Err(error)) => error,
			Ok(Ok(())) => {
				ParanoidError::internal("queue worker heartbeat task exited unexpectedly")
			}
			Err(error) => ParanoidError::internal_with_source(
				"queue worker heartbeat task failed to join",
				error,
			),
		}
	}

	fn request_stop(&mut self) {
		self.state = match std::mem::replace(&mut self.state, WorkerHeartbeatState::Stopped) {
			WorkerHeartbeatState::Running { join, stop } => {
				let _ = stop.send(());
				WorkerHeartbeatState::StopRequested(join)
			}
			state => state,
		};
	}

	pub(in crate::queue) async fn stop_and_await(&mut self) -> Result<(), ParanoidError> {
		self.request_stop();
		let WorkerHeartbeatState::StopRequested(join) = &mut self.state else {
			return Ok(());
		};
		let result = join.await;
		self.state = WorkerHeartbeatState::Stopped;
		result.map_err(|error| {
			ParanoidError::internal_with_source("queue worker heartbeat task failed to join", error)
		})?
	}
}

impl Drop for WorkerHeartbeatTask {
	fn drop(&mut self) {
		self.request_stop();
		if let WorkerHeartbeatState::StopRequested(join) = &self.state {
			join.abort();
		}
	}
}

async fn complete_processed_queue_job(
	runtime: &WorkerRuntime,
	claimed_job: &ClaimedJob,
	retry_policy: &RetryPolicy,
	completion: JobCompletion,
) -> Result<ProcessedJobOutcome, ParanoidError> {
	let result = run_bounded_write_transaction(
		&runtime.ctx.app_pool,
		c::QUEUE_COMPLETE_LABEL,
		runtime.config.database_operation_timeout,
		async |tx| {
			runtime.ctx.admit(tx).await?;
			crate::queue::storage::write::complete_with(tx, &runtime.ctx, claimed_job, async |tx| {
				match completion {
					JobCompletion::Complete => Ok(()),
					JobCompletion::Finalize(finalize) => {
						queue_task_result_from_panic(async move { finalize(tx).await }).await
					}
				}
			})
			.await
		},
	)
	.await;
	let persisted = match result {
		Ok(()) => Ok(OwnedJobUpdate::Applied(())),
		Err(TaskError::ClaimLost) => Ok(OwnedJobUpdate::NotRunning),
		Err(TaskError::Task {
			error,
			rollback_error: None,
			..
		}) => {
			return handle_processed_queue_job_error(runtime, claimed_job, retry_policy, error)
				.await;
		}
		Err(TaskError::Task {
			rollback_error: Some(error),
			..
		}) => Err(error.into()),
		Err(TaskError::Paranoid(error)) => Err(error),
	};
	settle_processed_queue_job(runtime, claimed_job, persisted, |()| {
		ProcessedJobOutcome::Succeeded
	})
	.await
}

pub(super) async fn handle_processed_queue_job_error(
	runtime: &WorkerRuntime,
	claimed_job: &ClaimedJob,
	retry_policy: &RetryPolicy,
	error: JobFailure,
) -> Result<ProcessedJobOutcome, ParanoidError> {
	let job = claimed_job.job();
	if error.is_permanent() || job.retry_count >= job.max_retries {
		let reason = if error.is_permanent() {
			DeadLetterReason::PermanentError
		} else {
			DeadLetterReason::MaxRetriesExceeded
		};
		return fail_or_dead_letter_running_job(
			runtime,
			claimed_job,
			&error.diagnostic(),
			!error.is_permanent(),
			reason,
		)
		.await;
	}
	let Some(next_retry_count) = job
		.retry_count
		.checked_add(1)
		.filter(|&count| count <= MAX_RETRIES)
	else {
		return settle_processed_queue_job::<()>(
			runtime,
			claimed_job,
			Err(ParanoidError::overflow("queue retry count overflowed int4")),
			|()| ProcessedJobOutcome::Failed,
		)
		.await;
	};

	let retry_after = compute_queue_retry_backoff(retry_policy, next_retry_count, &error)?;
	let persisted = schedule_owned_running_job_retry(
		&runtime.ctx,
		OwnedRunningJobRetryPersistence {
			claimed_job,
			new_retry_count: next_retry_count,
			retry_after,
			error_msg: &error.diagnostic(),
		},
		runtime.config.database_operation_timeout,
	)
	.await;
	settle_processed_queue_job(runtime, claimed_job, persisted, |()| {
		ProcessedJobOutcome::Retried
	})
	.await
}

pub(super) async fn fail_or_dead_letter_running_job(
	runtime: &WorkerRuntime,
	claimed_job: &ClaimedJob,
	error_msg: &str,
	increment_retry_count: bool,
	reason: DeadLetterReason,
) -> Result<ProcessedJobOutcome, ParanoidError> {
	let persisted = fail_or_dead_letter_owned_running_job(
		&runtime.ctx,
		OwnedRunningJobFailPersistence {
			claimed_job,
			error_msg,
			increment_retry_count,
			reason,
		},
		runtime.config.database_operation_timeout,
	)
	.await;
	settle_processed_queue_job(runtime, claimed_job, persisted, |dead_letter_id| {
		if dead_letter_id.is_some() {
			ProcessedJobOutcome::DeadLettered
		} else {
			ProcessedJobOutcome::Failed
		}
	})
	.await
}

async fn settle_processed_queue_job<T>(
	runtime: &WorkerRuntime,
	claimed_job: &ClaimedJob,
	persisted: Result<OwnedJobUpdate<T>, ParanoidError>,
	outcome_fn: impl FnOnce(T) -> ProcessedJobOutcome,
) -> Result<ProcessedJobOutcome, ParanoidError> {
	match persisted {
		Ok(OwnedJobUpdate::Applied(value)) => Ok(outcome_fn(value)),
		Ok(OwnedJobUpdate::NotRunning) => Ok(ProcessedJobOutcome::LostOwnership),
		Err(error) => {
			let requeue_result = requeue_started_job_after_worker_persistence_failure(
				&runtime.ctx,
				claimed_job,
				runtime.config.database_operation_timeout,
			)
			.await;
			Err(worker_job_persistence_error_after_requeue(
				error,
				requeue_result,
			))
		}
	}
}

async fn requeue_started_job_after_worker_persistence_failure(
	ctx: &RuntimeContext,

	claimed_job: &ClaimedJob,
	database_operation_timeout: Option<Duration>,
) -> Result<(), ParanoidError> {
	match return_owned_started_running_job_to_pending(ctx, claimed_job, database_operation_timeout)
		.await
	{
		Ok(OwnedJobUpdate::Applied(()) | OwnedJobUpdate::NotRunning) => Ok(()),
		Err(error) => Err(error),
	}
}

pub(in crate::queue) fn worker_job_persistence_error_after_requeue(
	persistence_error: ParanoidError,
	requeue_result: Result<(), ParanoidError>,
) -> ParanoidError {
	match requeue_result {
		Ok(()) => persistence_error,
		Err(requeue_error) => ParanoidError::multiple(
			"queue job persistence failed and returning the job to pending also failed",
			vec![persistence_error, requeue_error],
		),
	}
}

pub(in crate::queue) fn combine_worker_heartbeat_and_cleanup_results(
	summary: WorkerRunLoopSummary,
	heartbeat_result: Result<(), ParanoidError>,
	cleanup_result: Result<(), ParanoidError>,
) -> Result<WorkerRunLoopSummary, ParanoidError> {
	match (heartbeat_result, cleanup_result) {
		(Ok(()), Ok(())) => Ok(summary),
		(Err(heartbeat_error), Ok(())) => Err(heartbeat_error),
		(Ok(()), Err(cleanup_error)) => Err(cleanup_error),
		(Err(heartbeat_error), Err(cleanup_error)) => Err(ParanoidError::multiple(
			"queue worker heartbeat and claim cleanup both failed",
			vec![heartbeat_error, cleanup_error],
		)),
	}
}

pub(in crate::queue) fn worker_runtime_error_after_claimed_job_cleanup(
	worker_error: ParanoidError,
	cleanup_result: Result<(), ParanoidError>,
) -> ParanoidError {
	match cleanup_result {
		Ok(()) => worker_error,
		Err(cleanup_error) => ParanoidError::multiple(
			"queue worker failed and claimed job cleanup also failed",
			vec![worker_error, cleanup_error],
		),
	}
}

pub(in crate::queue) fn worker_runtime_error_after_in_flight_abort_and_claimed_job_cleanup(
	worker_error: ParanoidError,
	mut in_flight_errors: Vec<ParanoidError>,
	cleanup_result: Result<(), ParanoidError>,
) -> ParanoidError {
	let primary_error =
		worker_runtime_error_after_claimed_job_cleanup(worker_error, cleanup_result);
	if in_flight_errors.is_empty() {
		return primary_error;
	}

	let mut failures = Vec::with_capacity(in_flight_errors.len() + 1);
	failures.push(primary_error);
	failures.append(&mut in_flight_errors);
	ParanoidError::multiple("multiple queue worker failures occurred", failures)
}

pub(in crate::queue) fn worker_runtime_shutdown_timeout_result_after_in_flight_abort_and_claimed_job_cleanup(
	summary: WorkerRunLoopSummary,
	mut in_flight_errors: Vec<ParanoidError>,
	cleanup_result: Result<(), ParanoidError>,
) -> Result<WorkerRunLoopSummary, ParanoidError> {
	match (cleanup_result, in_flight_errors.len()) {
		(Ok(()), 0) => Ok(summary),
		(Err(cleanup_error), 0) => Err(cleanup_error),
		(Ok(()), 1) => Err(in_flight_errors.remove(0)),
		(Err(cleanup_error), _) => {
			let mut failures = Vec::with_capacity(in_flight_errors.len() + 1);
			failures.push(cleanup_error);
			failures.append(&mut in_flight_errors);
			Err(ParanoidError::multiple(
				"multiple queue worker shutdown failures occurred",
				failures,
			))
		}
		(Ok(()), _) => Err(ParanoidError::multiple(
			"multiple queue worker shutdown failures occurred",
			in_flight_errors,
		)),
	}
}

pub(super) struct WorkerJobAbortOutcome {
	pub(super) cancelled_job_count: u32,
	pub(super) errors: Vec<ParanoidError>,
}

pub(super) async fn abort_and_collect_in_flight_jobs(
	in_flight_jobs: &mut WorkerJobs,
	mut summary: Option<&mut WorkerRunLoopSummary>,
) -> WorkerJobAbortOutcome {
	in_flight_jobs.abort_all();
	let mut cancelled_job_count = 0;
	let mut errors = Vec::new();
	while let Some(joined) = in_flight_jobs.join_next().await {
		match joined {
			Ok(Ok(outcome)) => {
				if let Some(summary) = summary.as_deref_mut()
					&& let Err(error) = summary.record_processed_job_outcome(outcome)
				{
					errors.push(error);
				}
			}
			Err(error) if error.is_cancelled() => {
				cancelled_job_count += 1;
			}
			joined => {
				if let Some(error) =
					worker_runtime_error_from_joined_in_flight_job_after_abort(joined)
				{
					errors.push(error);
				}
			}
		}
	}
	WorkerJobAbortOutcome {
		cancelled_job_count,
		errors,
	}
}

pub(in crate::queue) fn worker_runtime_error_from_joined_in_flight_job_after_abort(
	joined: JoinedJob,
) -> Option<ParanoidError> {
	match joined {
		Ok(Ok(_)) => None,
		Ok(Err(error)) => Some(error),
		Err(error) if error.is_cancelled() => None,
		Err(error) => Some(ParanoidError::internal_with_source(
			"queue job task failed to join",
			error,
		)),
	}
}

/// All handlers have joined. No unsettled claim can still start execution,
/// so one token-checked batch can return both started and unstarted jobs.
pub(super) async fn return_claimed_jobs_after_worker_task_failure(
	ctx: &RuntimeContext,

	claimed_jobs: &[ClaimReceipt],
	database_operation_timeout: Option<Duration>,
) -> Result<(), ParanoidError> {
	if claimed_jobs.is_empty() {
		return Ok(());
	}
	return_available_owned_jobs_to_pending_batch(
		ctx,
		claimed_jobs,
		ReturnPendingFilter::Any,
		database_operation_timeout,
	)
	.await?;
	Ok(())
}

/// Releases the exact batch of undelivered claims in the background if dropped while armed (for
/// example, when `claim_due` is dropped or fails with an unknown `COMMIT` outcome).
pub(in crate::queue) struct UndeliveredClaimRelease {
	release: Option<UndeliveredClaim>,
}

struct UndeliveredClaim {
	transaction_ended: oneshot::Receiver<()>,
	ctx: Arc<RuntimeContext>,
	_cleanup: crate::installation::lifecycle::RuntimeWorkGuard,
	runtime_handle: RuntimeHandle,
	receipts: Vec<ClaimReceipt>,
	database_operation_timeout: Option<Duration>,
}

impl UndeliveredClaimRelease {
	pub(in crate::queue) fn arm(
		tx: &mut Tx<'_, Write>,
		ctx: &Arc<RuntimeContext>,
		jobs: &[ClaimedJob],
		database_operation_timeout: Option<Duration>,
	) -> Self {
		let (until_transaction_ends, transaction_ended) = oneshot::channel();
		tx.retain_resource(until_transaction_ends);
		Self {
			release: Some(UndeliveredClaim {
				transaction_ended,
				ctx: Arc::clone(ctx),
				_cleanup: ctx
					.lifecycle
					.enter_cleanup()
					.expect("the claim transaction holds a runtime guard"),
				runtime_handle: RuntimeHandle::current(),
				receipts: jobs.iter().map(|job| job.receipt().clone()).collect(),
				database_operation_timeout,
			}),
		}
	}

	pub(in crate::queue) fn disarm(&mut self) {
		self.release = None;
	}
}

impl Drop for UndeliveredClaimRelease {
	fn drop(&mut self) {
		let Some(claim) = self.release.take() else {
			return;
		};
		claim.runtime_handle.clone().spawn(async move {
			let _cleanup = claim._cleanup;
			return_after_claim_transaction(claim.transaction_ended, || async {
				let _ = return_available_owned_jobs_to_pending_batch(
					&claim.ctx,
					&claim.receipts,
					ReturnPendingFilter::Unstarted,
					claim.database_operation_timeout,
				)
				.await;
			})
			.await;
		});
	}
}

/// Maps a Tokio task join result into a worker run result.
pub(in crate::queue) fn queue_worker_run_loop_result_from_join_result(
	join_result: Result<Result<WorkerRunLoopSummary, ParanoidError>, tokio::task::JoinError>,
) -> Result<WorkerRunLoopSummary, ParanoidError> {
	match join_result {
		Ok(result) => result,
		Err(error) => Err(ParanoidError::internal_with_source(
			"queue worker task failed to join",
			error,
		)),
	}
}
