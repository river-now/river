//! Worker startup orchestration combining the claim loop, runtime shutdown forwarding, optional
//! periodic stale-claim recovery, and optional lease-coordinated cleanup.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use primitives_rs::time::sleep_for;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::watch;

use crate::contract::constants as c;
use crate::db::run_bounded_write_transaction_or_stop;
use crate::error::{ParanoidError, ParanoidErrorKind};
use crate::fleet::LeaseKey;
use crate::fleet::lease::LeaseClaimBackend;
use crate::fleet::supervisor::{
	AcquireWaitPolicy, ClaimRenewalPolicy, TaskSupervisor, WaitingAcquireOutcome,
};
use crate::installation::context::RuntimeContext;
use crate::installation::lifecycle::RuntimeWorkGuard;

use super::job::queue_worker_run_loop_result_from_join_result;
use super::model::{
	ActiveHeartbeats, RuntimeCancellationSignal, TaskRegistry, ValidatedWorkerCleanup,
	ValidatedWorkerConfig, ValidatedWorkerReclaim, WorkerHandle, WorkerRunLoopSummary,
	WorkerRuntime, WorkerTaskState,
};
use crate::queue::handle::PgQueueCleanupResult;
use crate::queue::names::WorkerName;

/// Spawns the worker task on `tokio_handle`, holding `work_guard` until the worker and all
/// maintenance tasks drain cleanly.
pub(in crate::queue) fn spawn_worker(
	ctx: Arc<RuntimeContext>,
	tokio_handle: &TokioHandle,
	work_guard: RuntimeWorkGuard,
	worker_name: WorkerName,
	task_registry: TaskRegistry,
	config: ValidatedWorkerConfig,
) -> WorkerHandle {
	let worker_shutdown_signal = RuntimeCancellationSignal::new();
	let runtime_shutdown_rx = ctx.lifecycle.subscribe_shutdown();
	let runtime = WorkerRuntime {
		ctx: Arc::clone(&ctx),
		task_registry,
		worker_name,
		config: config.clone(),
		worker_shutdown_signal: worker_shutdown_signal.clone(),
		active_heartbeats: ActiveHeartbeats::new(),
	};
	let join_handle = tokio_handle.spawn(run_worker(
		work_guard,
		runtime_shutdown_rx,
		runtime,
		config.reclaim,
		config.cleanup,
	));
	WorkerHandle {
		worker_shutdown_signal,
		task: WorkerTaskState::Running(join_handle),
	}
}

async fn run_worker(
	work_guard: RuntimeWorkGuard,
	mut runtime_shutdown_rx: watch::Receiver<bool>,
	runtime: WorkerRuntime,
	reclaim: Option<ValidatedWorkerReclaim>,
	cleanup: Option<ValidatedWorkerCleanup>,
) -> Result<WorkerRunLoopSummary, ParanoidError> {
	let shutdown = runtime.worker_shutdown_signal.clone();
	let ctx = Arc::clone(&runtime.ctx);
	let database_operation_timeout = runtime.config.database_operation_timeout;

	let mut runtime_shutdown_forwarded = *runtime_shutdown_rx.borrow();
	if runtime_shutdown_forwarded {
		shutdown.request_cancellation();
	}

	let mut worker_task = tokio::spawn(super::run_loop::run_queue_worker_loop(runtime));

	let recovery_fut = {
		let ctx = Arc::clone(&ctx);
		let shutdown = shutdown.clone();
		async move {
			let result =
				run_recovery_loop(ctx, reclaim, database_operation_timeout, shutdown.clone()).await;
			if result.is_err() {
				shutdown.request_cancellation();
			}
			result
		}
	};
	let cleanup_fut = {
		let ctx = Arc::clone(&ctx);
		let shutdown = shutdown.clone();
		async move {
			let result =
				run_cleanup_loop(ctx, cleanup, database_operation_timeout, shutdown.clone()).await;
			if result.is_err() {
				shutdown.request_cancellation();
			}
			result
		}
	};
	// Cooperatively join both maintenance loops so a failure in one requests cancellation and
	// lets the other cleanly release any held lease before returning.
	let maintenance = async {
		let (recovery_result, cleanup_result) = tokio::join!(recovery_fut, cleanup_fut);
		match (recovery_result, cleanup_result) {
			(Ok(()), Ok(())) => Ok(()),
			(Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
			(Err(recovery_error), Err(cleanup_error)) => Err(ParanoidError::multiple(
				"queue worker recovery and cleanup loops both failed",
				vec![recovery_error, cleanup_error],
			)),
		}
	};
	tokio::pin!(maintenance);

	let (joined_worker, maintenance_result) = loop {
		tokio::select! {
			biased;
			shutting_down = wait_for_runtime_shutdown(&mut runtime_shutdown_rx),
				if !runtime_shutdown_forwarded =>
			{
				runtime_shutdown_forwarded = true;
				if shutting_down {
					shutdown.request_cancellation();
				}
			}
			joined = &mut worker_task => {
				shutdown.request_cancellation();
				break (joined, maintenance.await);
			}
			result = &mut maintenance => {
				shutdown.request_cancellation();
				break (worker_task.await, result);
			}
		}
	};

	// Drop the runtime work guard only after the worker loop and maintenance tasks have exited.
	drop(work_guard);

	let worker_result = queue_worker_run_loop_result_from_join_result(joined_worker);
	match (worker_result, maintenance_result) {
		(Err(worker_error), Err(maintenance_error)) => Err(ParanoidError::multiple(
			"queue worker loop and maintenance loop both failed",
			vec![worker_error, maintenance_error],
		)),
		(result, Ok(_)) => result,
		(Ok(_), Err(maintenance_error)) => Err(maintenance_error),
	}
}

async fn wait_for_runtime_shutdown(runtime_shutdown_rx: &mut watch::Receiver<bool>) -> bool {
	runtime_shutdown_rx
		.wait_for(|shutting_down| *shutting_down)
		.await
		.is_ok()
}

async fn run_recovery_loop(
	ctx: Arc<RuntimeContext>,
	reclaim: Option<ValidatedWorkerReclaim>,
	database_operation_timeout: Option<Duration>,
	shutdown: RuntimeCancellationSignal,
) -> Result<(), ParanoidError> {
	let Some(reclaim) = reclaim else {
		shutdown.wait_until_cancellation_requested().await;
		return Ok(());
	};
	loop {
		tokio::select! {
			biased;
			() = shutdown.wait_until_cancellation_requested() => return Ok(()),
			() = sleep_for(reclaim.interval) => {}
		}
		let result = run_bounded_write_transaction_or_stop(
			&ctx.app_pool,
			c::QUEUE_RECLAIM_STALE_LABEL,
			database_operation_timeout,
			async {
				shutdown.wait_until_cancellation_requested().await;
				0
			},
			async |tx| {
				ctx.admit(tx).await?;
				crate::queue::storage::maintenance::reclaim_stale_running_jobs(
					tx,
					&ctx,
					reclaim.batch_size,
				)
				.await
			},
		)
		.await;
		match result {
			Ok(_) => {}
			Err(error) if error.permits_worker_retry() => {}
			Err(error) => return Err(error),
		}
	}
}

async fn run_cleanup_loop(
	ctx: Arc<RuntimeContext>,
	cleanup: Option<ValidatedWorkerCleanup>,
	database_operation_timeout: Option<Duration>,
	shutdown: RuntimeCancellationSignal,
) -> Result<(), ParanoidError> {
	let Some(cleanup) = cleanup else {
		shutdown.wait_until_cancellation_requested().await;
		return Ok(());
	};
	let lease_key = LeaseKey::from_parts([c::QUEUE_CLEANUP_LEASE_KEY])
		.expect("queue cleanup lease key is valid");
	let heartbeat_interval =
		(cleanup.lease_duration.as_duration() / 2).max(Duration::from_micros(1));
	let renewal_policy = ClaimRenewalPolicy::Renew {
		heartbeat_interval,
		max_consecutive_failures: NonZeroU32::new(1).expect("1 is non-zero"),
	};
	let supervisor = TaskSupervisor::new(
		LeaseClaimBackend::new_on_background_pool(
			Arc::clone(&ctx),
			lease_key,
			cleanup.lease_duration,
			renewal_policy,
		),
		Arc::clone(&ctx.lifecycle),
	);

	loop {
		if shutdown.is_cancellation_requested() {
			return Ok(());
		}

		let guard = match supervisor
			.acquire_until_stopped(
				AcquireWaitPolicy::FixedWithHint {
					interval: cleanup.interval,
				},
				shutdown.wait_until_cancellation_requested(),
			)
			.await
		{
			Ok(WaitingAcquireOutcome::Acquired(guard)) => guard,
			Ok(WaitingAcquireOutcome::Stopped) => return Ok(()),
			Ok(WaitingAcquireOutcome::Rejected(never)) => match never {},
			Err(error)
				if error.kind() == ParanoidErrorKind::RuntimeStopped
					|| shutdown.is_cancellation_requested()
					|| !ctx.lifecycle.is_running() =>
			{
				return Ok(());
			}
			Err(error) => {
				if error.permits_worker_retry() {
					tokio::select! {
						biased;
						() = shutdown.wait_until_cancellation_requested() => return Ok(()),
						() = sleep_for(cleanup.interval.as_duration()) => continue,
					}
				}
				return Err(error);
			}
		};

		let loss_signal = guard.loss_signal();
		let mut fatal_error: Option<ParanoidError> = None;
		loop {
			if shutdown.is_cancellation_requested() || loss_signal.is_lost() {
				break;
			}

			let pass_result = run_bounded_write_transaction_or_stop(
				&ctx.app_pool,
				c::QUEUE_CLEANUP_LABEL,
				database_operation_timeout,
				async {
					tokio::select! {
						biased;
						() = shutdown.wait_until_cancellation_requested() => {}
						() = loss_signal.wait_until_lost() => {}
					}
					PgQueueCleanupResult::default()
				},
				async |tx| {
					ctx.admit(tx).await?;
					crate::queue::storage::maintenance::cleanup(tx, &ctx, cleanup.pass).await
				},
			)
			.await;

			if shutdown.is_cancellation_requested() || loss_signal.is_lost() {
				break;
			}

			match pass_result {
				Ok(counts) => {
					if counts.completed_count < cleanup.pass.max_deletions_per_category.get()
						&& counts.failed_count < cleanup.pass.max_deletions_per_category.get()
						&& counts.dead_letter_count < cleanup.pass.max_deletions_per_category.get()
					{
						break;
					}
					if !cleanup.delay_between_passes.is_zero() {
						tokio::select! {
							biased;
							() = shutdown.wait_until_cancellation_requested() => break,
							() = loss_signal.wait_until_lost() => break,
							() = sleep_for(cleanup.delay_between_passes) => {}
						}
					}
				}
				Err(error) => {
					if !error.permits_worker_retry() {
						fatal_error = Some(error);
					}
					break;
				}
			}
		}

		let _ = guard.release().await;
		if let Some(error) = fatal_error {
			return Err(error);
		}
		if shutdown.is_cancellation_requested() {
			return Ok(());
		}
		tokio::select! {
			biased;
			() = shutdown.wait_until_cancellation_requested() => return Ok(()),
			() = sleep_for(cleanup.interval.as_duration()) => {}
		}
	}
}
