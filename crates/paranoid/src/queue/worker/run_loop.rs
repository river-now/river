//! Claim-and-dispatch run loop and graceful shutdown drain for a Queue worker.

use std::ops::ControlFlow;
use std::time::Duration;

use primitives_rs::random::jitter::generate_random_unit_f64;
use primitives_rs::time::{duration_from_clamped_secs_f64, sleep_for};

use crate::error::ParanoidError;

use super::job::{
	JoinedJob, WorkerHeartbeatTask, WorkerJobs, abort_and_collect_in_flight_jobs,
	combine_worker_heartbeat_and_cleanup_results, start_worker_heartbeat_task,
	worker_runtime_error_after_in_flight_abort_and_claimed_job_cleanup,
	worker_runtime_shutdown_timeout_result_after_in_flight_abort_and_claimed_job_cleanup,
};
use super::model::{
	RuntimeCancellationSignal, ValidatedWorkerConfig, WorkerRunLoopSummary, WorkerRuntime,
	WorkerShutdownOutcome,
};
use crate::queue::job_model::ClaimedJob;
use crate::queue::runtime_helpers::{
	claim_available_jobs_for_worker, return_available_owned_jobs_to_pending_batch,
};
use crate::queue::storage::ReturnPendingFilter;
use crate::queue::{TaskClaim, WorkerOwnerId};

pub(super) async fn run_queue_worker_loop(
	runtime: WorkerRuntime,
) -> Result<WorkerRunLoopSummary, ParanoidError> {
	if !wait_for_queue_worker_startup_jitter_before_run_loop(
		&runtime.worker_shutdown_signal,
		runtime.config.startup_jitter_max_delay,
	)
	.await?
	{
		return Ok(WorkerRunLoopSummary::default());
	}

	let mut jobs = WorkerJobs::new();
	let mut summary = WorkerRunLoopSummary::default();
	let mut heartbeat = start_worker_heartbeat_task(runtime.clone());
	let run_result = tokio::select! {
		biased;
		heartbeat_error = heartbeat.wait_unexpected_exit() => Err(heartbeat_error),
		result = run_claims(&runtime, &mut jobs, &mut summary) => result,
	};
	if let Err(error) = run_result {
		let (in_flight_errors, cleanup) =
			handle_queue_worker_runtime_error(&runtime, &mut jobs, &mut heartbeat).await;
		return Err(
			worker_runtime_error_after_in_flight_abort_and_claimed_job_cleanup(
				error,
				in_flight_errors,
				cleanup,
			),
		);
	}
	runtime.worker_shutdown_signal.request_cancellation();
	finish_queue_worker_shutdown(runtime, jobs, heartbeat, summary).await
}

#[derive(Clone, Copy)]
enum ClaimSchedule {
	Poll,
	RetryAfter(Duration),
}

impl ClaimSchedule {
	fn after_failure(self, config: &ValidatedWorkerConfig) -> Self {
		Self::RetryAfter(match self {
			Self::Poll => config.claim_error_min_backoff,
			Self::RetryAfter(delay) => delay.saturating_mul(2).min(config.claim_error_max_backoff),
		})
	}

	async fn wait(
		self,
		runtime: &WorkerRuntime,
		jobs: &mut WorkerJobs,
		summary: &mut WorkerRunLoopSummary,
	) -> Result<(), ParanoidError> {
		let delay = match self {
			Self::Poll => runtime.config.poll_interval,
			Self::RetryAfter(delay) => delay,
		};
		let timer =
			wait_for_worker_claim_retry_backoff_or_shutdown(&runtime.worker_shutdown_signal, delay);
		tokio::pin!(timer);
		loop {
			tokio::select! {
				biased;
				() = &mut timer => return Ok(()),
				Some(joined) = jobs.join_next() => {
					if self.after_join(summary, joined)?.is_break() {
						return Ok(());
					}
				}
			}
		}
	}

	fn after_join(
		self,
		summary: &mut WorkerRunLoopSummary,
		joined: JoinedJob,
	) -> Result<ControlFlow<()>, ParanoidError> {
		record_joined_job_outcome(summary, joined)?;
		Ok(match self {
			Self::Poll => ControlFlow::Break(()),
			Self::RetryAfter(_) => ControlFlow::Continue(()),
		})
	}
}

async fn run_claims(
	runtime: &WorkerRuntime,
	jobs: &mut WorkerJobs,
	summary: &mut WorkerRunLoopSummary,
) -> Result<(), ParanoidError> {
	let registrations: Vec<_> = runtime
		.task_registry
		.tasks
		.values()
		.map(|task| task.claim.clone())
		.collect();
	let mut schedule = ClaimSchedule::Poll;
	while !runtime.worker_shutdown_signal.is_cancellation_requested() {
		let running_count = jobs.running_count();
		let capacity = runtime
			.config
			.concurrency
			.saturating_sub(u32::try_from(running_count).expect("worker concurrency fits u32"));
		let batch_limit = capacity.min(runtime.config.claim_batch_size);
		let mut fill_immediately = false;
		match claim_up_to_batch(runtime, &registrations, batch_limit).await {
			Ok(claims) => {
				let claimed_len = claims.len();
				jobs.accept(runtime, summary, claims)?;
				schedule = ClaimSchedule::Poll;
				if batch_limit > 0
					&& claimed_len as u32 == batch_limit
					&& (jobs.running_count() as u32) < runtime.config.concurrency
				{
					fill_immediately = true;
				}
			}
			Err(error) if !error.permits_worker_retry() => {
				return Err(error);
			}
			Err(_) => schedule = schedule.after_failure(&runtime.config),
		}
		if fill_immediately {
			continue;
		}
		schedule.wait(runtime, jobs, summary).await?;
	}
	Ok(())
}

async fn claim_up_to_batch(
	runtime: &WorkerRuntime,
	registrations: &[TaskClaim],
	batch_limit: u32,
) -> Result<Vec<ClaimedJob>, ParanoidError> {
	if batch_limit == 0 || registrations.is_empty() {
		return Ok(Vec::new());
	}
	let owner = WorkerOwnerId::generate(&runtime.worker_name)?;
	claim_available_jobs_for_worker(
		&runtime.ctx,
		registrations,
		batch_limit,
		&owner,
		runtime.config.database_operation_timeout,
		&runtime.worker_shutdown_signal,
	)
	.await
}

pub(in crate::queue) async fn wait_for_queue_worker_startup_jitter_before_run_loop(
	worker_shutdown_signal: &RuntimeCancellationSignal,
	startup_jitter_max_delay: Duration,
) -> Result<bool, ParanoidError> {
	let startup_jitter_delay = compute_queue_worker_startup_jitter_delay(startup_jitter_max_delay)?;
	Ok(wait_for_queue_worker_startup_jitter_delay_or_shutdown(
		worker_shutdown_signal,
		startup_jitter_delay,
	)
	.await)
}

pub(in crate::queue) async fn wait_for_queue_worker_startup_jitter_delay_or_shutdown(
	worker_shutdown_signal: &RuntimeCancellationSignal,
	startup_jitter_delay: Duration,
) -> bool {
	if startup_jitter_delay.is_zero() {
		return !worker_shutdown_signal.is_cancellation_requested();
	}
	tokio::select! {
		_ = worker_shutdown_signal.wait_until_cancellation_requested() => false,
		_ = sleep_for(startup_jitter_delay) => true,
	}
}

pub(in crate::queue) fn compute_queue_worker_startup_jitter_delay(
	startup_jitter_max_delay: Duration,
) -> Result<Duration, ParanoidError> {
	if startup_jitter_max_delay.is_zero() {
		return Ok(Duration::ZERO);
	}
	let unit = generate_random_unit_f64().map_err(|error| {
		ParanoidError::internal_with_source("queue worker startup jitter randomness failed", error)
	})?;
	Ok(duration_from_clamped_secs_f64(
		startup_jitter_max_delay.as_secs_f64() * unit,
		startup_jitter_max_delay,
	))
}

pub(in crate::queue) async fn wait_for_worker_claim_retry_backoff_or_shutdown(
	worker_shutdown_signal: &RuntimeCancellationSignal,
	backoff: Duration,
) {
	tokio::select! {
		_ = worker_shutdown_signal.wait_until_cancellation_requested() => {}
		_ = sleep_for(backoff) => {}
	}
}

fn record_joined_job_outcome(
	summary: &mut WorkerRunLoopSummary,
	joined: JoinedJob,
) -> Result<(), ParanoidError> {
	match joined {
		Ok(Ok(outcome)) => summary.record_processed_job_outcome(outcome),
		Ok(Err(error)) => Err(error),
		Err(error) => Err(ParanoidError::internal_with_source(
			"queue job task failed to join",
			error,
		)),
	}
}

pub(super) async fn handle_queue_worker_runtime_error(
	runtime: &WorkerRuntime,
	in_flight_jobs: &mut WorkerJobs,
	heartbeat: &mut WorkerHeartbeatTask,
) -> (Vec<ParanoidError>, Result<(), ParanoidError>) {
	runtime.worker_shutdown_signal.request_cancellation();
	let mut aborted = abort_and_collect_in_flight_jobs(in_flight_jobs, None).await;
	if let Err(heartbeat_error) = heartbeat.stop_and_await().await {
		aborted.errors.push(heartbeat_error);
	}
	let cleanup_result = in_flight_jobs.return_unsettled(runtime).await;
	(aborted.errors, cleanup_result)
}

pub(super) async fn finish_queue_worker_shutdown(
	runtime: WorkerRuntime,
	mut in_flight_jobs: WorkerJobs,
	mut heartbeat: WorkerHeartbeatTask,
	mut summary: WorkerRunLoopSummary,
) -> Result<WorkerRunLoopSummary, ParanoidError> {
	let unspawned = in_flight_jobs.take_unspawned();
	let mut return_result = None;
	let drain = async {
		// A row lock can delay this return beyond the grace period. Keep polling
		// the heartbeat and handlers, and stop this attempt when the drain ends.
		let early_return = return_available_owned_jobs_to_pending_batch(
			&runtime.ctx,
			&unspawned,
			ReturnPendingFilter::Unstarted,
			runtime.config.database_operation_timeout,
		);
		tokio::pin!(early_return);
		while in_flight_jobs.running_count() > 0 {
			tokio::select! {
				biased;
				heartbeat_error = heartbeat.wait_unexpected_exit() => return Err(heartbeat_error),
				result = &mut early_return, if return_result.is_none() => return_result = Some(result),
				Some(joined) = in_flight_jobs.join_next() => {
					record_joined_job_outcome(&mut summary, joined)?;
				}
			}
		}
		Ok::<(), ParanoidError>(())
	};

	let drained = tokio::time::timeout(runtime.config.shutdown_grace_period, drain).await;
	in_flight_jobs.record_unspawned_return(unspawned, return_result);
	match drained {
		Ok(Ok(())) => {}
		Ok(Err(worker_error)) => {
			let (in_flight_errors, cleanup_result) =
				handle_queue_worker_runtime_error(&runtime, &mut in_flight_jobs, &mut heartbeat)
					.await;
			return Err(
				worker_runtime_error_after_in_flight_abort_and_claimed_job_cleanup(
					worker_error,
					in_flight_errors,
					cleanup_result,
				),
			);
		}
		Err(_) => {
			let mut aborted =
				abort_and_collect_in_flight_jobs(&mut in_flight_jobs, Some(&mut summary)).await;
			summary.shutdown = WorkerShutdownOutcome::GracePeriodExpired {
				cancelled_job_count: aborted.cancelled_job_count,
			};
			if let Err(heartbeat_error) = heartbeat.stop_and_await().await {
				aborted.errors.push(heartbeat_error);
			}
			let cleanup_result = in_flight_jobs.return_unsettled(&runtime).await;
			return worker_runtime_shutdown_timeout_result_after_in_flight_abort_and_claimed_job_cleanup(
				summary,
				aborted.errors,
				cleanup_result,
			);
		}
	};

	let heartbeat_result = heartbeat.stop_and_await().await;
	let cleanup_result = in_flight_jobs.return_unsettled(&runtime).await;
	combine_worker_heartbeat_and_cleanup_results(summary, heartbeat_result, cleanup_result)
}
