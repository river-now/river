//! Core Queue worker types, task registry, execution context, and lifecycle handle.

use crate::queue::job_model::HeartbeatOutcome;
use std::collections::HashMap;
use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crate::db::{Tx, Write};
use crate::error::ParanoidError;
use crate::fleet::{ClaimDuration, PgAcquireRetryInterval};
use crate::installation::context::RuntimeContext;

use super::super::job_model::{ClaimReceipt, ClaimedJob};
use super::super::names::{TaskName, WorkerName};

/// Custom retry backoff function receiving the 1-based retry attempt count and the job failure.
pub type RetryBackoffFn = Arc<dyn Fn(u32, &JobFailure) -> Duration + Send + Sync + 'static>;

/// Retry delay policy for failed executions of a registered task.
///
/// Each variant accepts a symmetric `jitter_fraction` (`0.2` means +/- 20%). Computed waits are
/// clamped to at least [`MIN_RETRY_BACKOFF`](crate::queue::MIN_RETRY_BACKOFF) and at most
/// [`MAX_RETRY_BACKOFF`](crate::queue::MAX_RETRY_BACKOFF).
#[derive(Clone)]
pub enum RetryPolicy {
	/// Wait a constant delay before every retry.
	Fixed {
		/// Positive retry delay whose largest jittered value fits in `MAX_RETRY_BACKOFF`.
		delay: Duration,
		/// Symmetric jitter fraction between zero and one inclusive.
		jitter_fraction: f64,
	},
	/// Multiply the base delay by `multiplier` on each retry, capping at `max` before and after jitter.
	Exponential {
		/// Positive wait before the first retry (`initial <= max`).
		initial: Duration,
		/// Finite multiplier strictly greater than `1.0`.
		multiplier: f64,
		/// Longest wait (`MIN_RETRY_BACKOFF <= max <= MAX_RETRY_BACKOFF`).
		max: Duration,
		/// Symmetric jitter fraction between zero and one inclusive.
		jitter_fraction: f64,
	},
	/// Compute each retry delay via a caller-supplied function, clamped to `max`.
	Custom {
		/// Backoff function.
		backoff_fn: RetryBackoffFn,
		/// Longest wait (`MIN_RETRY_BACKOFF <= max <= MAX_RETRY_BACKOFF`).
		max: Duration,
		/// Symmetric jitter fraction between zero and one inclusive.
		jitter_fraction: f64,
	},
}

impl fmt::Debug for RetryPolicy {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Fixed {
				delay,
				jitter_fraction,
			} => formatter
				.debug_struct("Fixed")
				.field("delay", delay)
				.field("jitter_fraction", jitter_fraction)
				.finish(),
			Self::Exponential {
				initial,
				multiplier,
				max,
				jitter_fraction,
			} => formatter
				.debug_struct("Exponential")
				.field("initial", initial)
				.field("multiplier", multiplier)
				.field("max", max)
				.field("jitter_fraction", jitter_fraction)
				.finish(),
			Self::Custom {
				max,
				jitter_fraction,
				..
			} => formatter
				.debug_struct("Custom")
				.field("max", max)
				.field("jitter_fraction", jitter_fraction)
				.finish_non_exhaustive(),
		}
	}
}

/// Validated periodic stale-claim recovery settings for a worker.
#[derive(Clone, Copy, Debug)]
pub(in crate::queue) struct ValidatedWorkerReclaim {
	pub(in crate::queue) interval: Duration,
	pub(in crate::queue) batch_size: u32,
}

/// Validated periodic cleanup settings for a worker.
#[derive(Clone, Copy, Debug)]
pub(in crate::queue) struct ValidatedWorkerCleanup {
	pub(in crate::queue) interval: PgAcquireRetryInterval,
	pub(in crate::queue) pass: crate::queue::handle::QueueCleanupPass,
	pub(in crate::queue) delay_between_passes: Duration,
	pub(in crate::queue) lease_duration: ClaimDuration,
}

/// Validated internal settings of a running Queue worker.
#[derive(Clone, Debug)]
pub(in crate::queue) struct ValidatedWorkerConfig {
	pub(in crate::queue) poll_interval: Duration,
	pub(in crate::queue) startup_jitter_max_delay: Duration,
	pub(in crate::queue) concurrency: u32,
	pub(in crate::queue) claim_batch_size: u32,
	pub(in crate::queue) stale_threshold: Duration,
	pub(in crate::queue) execution_heartbeat_interval: Duration,
	pub(in crate::queue) shutdown_grace_period: Duration,
	pub(in crate::queue) database_operation_timeout: Option<Duration>,
	pub(in crate::queue) claim_error_min_backoff: Duration,
	pub(in crate::queue) claim_error_max_backoff: Duration,
	pub(in crate::queue) reclaim: Option<ValidatedWorkerReclaim>,
	pub(in crate::queue) cleanup: Option<ValidatedWorkerCleanup>,
}

/// Failure outcome returned by a queue task handler, classifying whether the job may retry or
/// should fail permanently.
///
/// Retry policies see the original message. If it contains NUL, the worker records a labeled,
/// JSON-quoted diagnostic because PostgreSQL text cannot store NUL.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobFailure {
	pub(in crate::queue) msg: String,
	pub(in crate::queue) permanent: bool,
}

/// Context passed to a queue task handler while executing a claimed job.
#[derive(Clone)]
pub struct JobExecutionCtx {
	pub(in crate::queue) ctx: Arc<RuntimeContext>,
	pub(in crate::queue) claimed_job: ClaimedJob,
	pub(in crate::queue) worker_shutdown_signal: RuntimeCancellationSignal,
	pub(in crate::queue) job_cancellation_signal: RuntimeCancellationSignal,
	pub(in crate::queue) database_operation_timeout: Option<Duration>,
	pub(in crate::queue) newest_heartbeat: NewestJobHeartbeat,
}

/// Tracks the monotonic instant when the worker sent the newest confirmed heartbeat of a job.
#[derive(Clone)]
pub(in crate::queue) struct NewestJobHeartbeat {
	sent_at: Arc<std::sync::Mutex<tokio::time::Instant>>,
}

impl NewestJobHeartbeat {
	pub(in crate::queue) fn new(sent_at: tokio::time::Instant) -> Self {
		Self {
			sent_at: Arc::new(std::sync::Mutex::new(sent_at)),
		}
	}

	#[cfg(test)]
	pub(in crate::queue) fn new_now() -> Self {
		Self::new(tokio::time::Instant::now())
	}

	pub(in crate::queue) fn sent_at(&self) -> tokio::time::Instant {
		*self
			.sent_at
			.lock()
			.expect("heartbeat instant mutex is never poisoned")
	}

	pub(in crate::queue) fn record(&self, sent_at: tokio::time::Instant) {
		let mut newest = self
			.sent_at
			.lock()
			.expect("heartbeat instant mutex is never poisoned");
		*newest = (*newest).max(sent_at);
	}
}

pub(super) type JobFinalizer = Box<
	dyn for<'a, 'tx> FnOnce(
			&'a mut Tx<'tx, Write>,
		) -> futures_core::future::BoxFuture<'a, Result<(), JobFailure>>
		+ Send,
>;

pub(super) enum JobCompletion {
	Complete,
	Finalize(JobFinalizer),
}

pub(super) type TaskFuture =
	Pin<Box<dyn Future<Output = Result<JobCompletion, JobFailure>> + Send + 'static>>;

pub(super) type TaskHandler = Arc<dyn Fn(JobExecutionCtx) -> TaskFuture + Send + Sync + 'static>;

#[derive(Clone)]
pub(in crate::queue) struct RegisteredTask {
	pub(super) handler: TaskHandler,
	pub(in crate::queue) retry_policy: RetryPolicy,
}

/// Registered worker task handlers.
///
/// Handlers must be safe to repeat after a retry or recovery of a stale job.
#[derive(Clone, Default)]
pub struct TaskRegistry {
	pub(in crate::queue) tasks: Arc<HashMap<TaskName, RegisteredTask>>,
}

/// How a worker finished its in-flight job tasks after shutdown was requested.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WorkerShutdownOutcome {
	/// Every in-flight job task returned cleanly within the shutdown grace period.
	#[default]
	Drained,
	/// The shutdown grace period expired, so remaining in-flight job tasks were aborted and
	/// joined before unsettled claims were returned to pending.
	GracePeriodExpired {
		/// Number of job tasks confirmed cancelled when joined.
		cancelled_job_count: u32,
	},
}

/// Summary returned after a long-running worker stops cleanly.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct WorkerRunLoopSummary {
	/// Whether in-flight job tasks drained or exceeded the shutdown grace period.
	pub shutdown: WorkerShutdownOutcome,
	/// Total jobs claimed by this worker.
	pub claimed_count: u64,
	/// Jobs completed successfully.
	pub succeeded_count: u64,
	/// Jobs scheduled for retry.
	pub retried_count: u64,
	/// Jobs marked failed without moving to dead-letter storage.
	pub failed_count: u64,
	/// Jobs moved to dead-letter storage.
	pub dead_lettered_count: u64,
	/// Jobs that lost claim ownership before a terminal update.
	pub lost_ownership_count: u64,
}

#[cfg(test)]
impl WorkerRunLoopSummary {
	pub(in crate::queue) fn for_tests(
		claimed_count: u64,
		succeeded_count: u64,
		retried_count: u64,
		failed_count: u64,
		dead_lettered_count: u64,
		lost_ownership_count: u64,
	) -> Self {
		Self {
			shutdown: WorkerShutdownOutcome::Drained,
			claimed_count,
			succeeded_count,
			retried_count,
			failed_count,
			dead_lettered_count,
			lost_ownership_count,
		}
	}
}

/// Handle controlling and observing a running Queue worker.
///
/// Dropping the handle requests a graceful stop without waiting for completion. Call
/// [`stop_and_wait`](Self::stop_and_wait) or [`wait`](Self::wait) to observe the worker's summary
/// or terminal error.
#[must_use = "call stop_and_wait or request_stop followed by wait so the worker lifecycle is observed"]
pub struct WorkerHandle {
	pub(in crate::queue) worker_shutdown_signal: RuntimeCancellationSignal,
	pub(in crate::queue) task: WorkerTaskState,
}

pub(in crate::queue) enum WorkerTaskState {
	Running(tokio::task::JoinHandle<Result<WorkerRunLoopSummary, ParanoidError>>),
	Finished(Result<WorkerRunLoopSummary, ParanoidError>),
	Consumed,
}

#[cfg(test)]
impl WorkerHandle {
	pub(in crate::queue) fn from_signal_and_join_handle(
		worker_shutdown_signal: RuntimeCancellationSignal,
		join_handle: tokio::task::JoinHandle<Result<WorkerRunLoopSummary, ParanoidError>>,
	) -> Self {
		Self {
			worker_shutdown_signal,
			task: WorkerTaskState::Running(join_handle),
		}
	}
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::queue) enum ProcessedJobOutcome {
	Succeeded,
	Retried,
	Failed,
	DeadLettered,
	LostOwnership,
}

#[derive(Clone)]
pub(in crate::queue) struct WorkerRuntime {
	pub(in crate::queue) ctx: Arc<RuntimeContext>,
	pub(in crate::queue) task_registry: TaskRegistry,
	pub(in crate::queue) worker_name: WorkerName,
	pub(in crate::queue) config: ValidatedWorkerConfig,
	pub(in crate::queue) worker_shutdown_signal: RuntimeCancellationSignal,
	pub(in crate::queue) active_heartbeats: ActiveHeartbeats,
}

/// Shared registry of active in-flight job executions renewed in one worker-level batch heartbeat
/// query per tick.
#[derive(Clone)]
pub(in crate::queue) struct ActiveHeartbeats {
	inner: Arc<ActiveHeartbeatsInner>,
}

struct ActiveHeartbeatsInner {
	state: std::sync::Mutex<ActiveHeartbeatsState>,
	has_active: tokio::sync::watch::Sender<bool>,
}

struct ActiveHeartbeatsState {
	next_id: u64,
	entries: Vec<ActiveHeartbeatEntry>,
}

#[derive(Clone)]
pub(in crate::queue) struct ActiveHeartbeatEntry {
	pub(in crate::queue) id: u64,
	pub(in crate::queue) receipt: ClaimReceipt,
	pub(in crate::queue) newest_heartbeat: NewestJobHeartbeat,
	pub(in crate::queue) job_cancellation_signal: RuntimeCancellationSignal,
}

/// Drop guard that unregisters one in-flight job execution from [`ActiveHeartbeats`].
pub(in crate::queue) struct ActiveHeartbeatRegistration {
	registry: ActiveHeartbeats,
	id: u64,
}

impl ActiveHeartbeats {
	pub(in crate::queue) fn new() -> Self {
		let (has_active, _) = tokio::sync::watch::channel(false);
		Self {
			inner: Arc::new(ActiveHeartbeatsInner {
				state: std::sync::Mutex::new(ActiveHeartbeatsState {
					next_id: 0,
					entries: Vec::new(),
				}),
				has_active,
			}),
		}
	}

	pub(in crate::queue) fn register(
		&self,
		claimed_job: &ClaimedJob,
		newest_heartbeat: NewestJobHeartbeat,
		job_cancellation_signal: RuntimeCancellationSignal,
	) -> ActiveHeartbeatRegistration {
		let mut state = self
			.inner
			.state
			.lock()
			.expect("active heartbeats mutex is never poisoned");
		let id = state.next_id;
		state.next_id = state.next_id.wrapping_add(1);
		state.entries.push(ActiveHeartbeatEntry {
			id,
			receipt: claimed_job.receipt().clone(),
			newest_heartbeat,
			job_cancellation_signal,
		});
		self.inner.has_active.send_if_modified(|active| {
			if *active {
				false
			} else {
				*active = true;
				true
			}
		});
		ActiveHeartbeatRegistration {
			registry: self.clone(),
			id,
		}
	}

	fn unregister(&self, id: u64) {
		let mut state = self
			.inner
			.state
			.lock()
			.expect("active heartbeats mutex is never poisoned");
		state.entries.retain(|entry| entry.id != id);
		if state.entries.is_empty() {
			self.inner.has_active.send_if_modified(|active| {
				if *active {
					*active = false;
					true
				} else {
					false
				}
			});
		}
	}

	pub(in crate::queue) async fn wait_until_non_empty(&self) {
		let _ = self
			.inner
			.has_active
			.subscribe()
			.wait_for(|&active| active)
			.await;
	}

	pub(in crate::queue) async fn wait_until_empty(&self) {
		let _ = self
			.inner
			.has_active
			.subscribe()
			.wait_for(|&active| !active)
			.await;
	}

	pub(in crate::queue) fn snapshot(&self) -> Vec<ActiveHeartbeatEntry> {
		let state = self
			.inner
			.state
			.lock()
			.expect("active heartbeats mutex is never poisoned");
		state
			.entries
			.iter()
			.filter(|entry| !entry.job_cancellation_signal.is_cancellation_requested())
			.cloned()
			.collect()
	}

	pub(in crate::queue) fn apply_batch_result(
		&self,
		snapshot: &[ActiveHeartbeatEntry],
		renewed: &[HeartbeatOutcome],
		sent_at: tokio::time::Instant,
	) {
		let mut to_cancel = Vec::new();
		{
			let mut state = self
				.inner
				.state
				.lock()
				.expect("active heartbeats mutex is never poisoned");
			for (entry, &outcome) in snapshot.iter().zip(renewed.iter()) {
				if outcome == HeartbeatOutcome::NotHeld
					&& let Some(pos) = state.entries.iter().position(|e| e.id == entry.id)
				{
					let removed = state.entries.swap_remove(pos);
					to_cancel.push(removed.job_cancellation_signal);
				}
			}
			if state.entries.is_empty() {
				self.inner.has_active.send_if_modified(|active| {
					if *active {
						*active = false;
						true
					} else {
						false
					}
				});
			}
		}

		for (entry, &outcome) in snapshot.iter().zip(renewed.iter()) {
			if outcome == HeartbeatOutcome::Renewed {
				entry.newest_heartbeat.record(sent_at);
			}
		}
		for signal in to_cancel {
			signal.request_cancellation();
		}
	}
}

impl Drop for ActiveHeartbeatRegistration {
	fn drop(&mut self) {
		self.registry.unregister(self.id);
	}
}

#[derive(Clone)]
pub(in crate::queue) struct RuntimeCancellationSignal {
	pub(in crate::queue) state: tokio::sync::watch::Sender<CancellationState>,
}

#[derive(Clone, Copy)]
pub(in crate::queue) enum CancellationState {
	Available,
	Requested,
}
