//! Distributed periodic cron coordinator built on [`PgLease`] and [`TaskSupervisor`].

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use primitives_rs::time::sleep_for;

use crate::db::Database;
use crate::error::{ClaimRelease, ParanoidError, ParanoidErrorKind, TaskError};
use crate::fleet::lease::{
	LeaseClaimBackend, PgLease, PgLeaseAcquireWaitOptions, PgLeaseHolder, PgLeaseRunOptions,
};
use crate::fleet::namespace_keys::cron_lease_key;
use crate::fleet::supervisor::{
	ActiveClaimGuard, ClaimContext, TaskSupervisor, WaitingAcquireOutcome,
};
use crate::fleet::{CronKey, LeaseKey};
use crate::installation::context::RuntimeContext;

/// Configuration for [`PgCron`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PgCronConfig {
	/// Positive interval between the end of one task run and the start of the next.
	pub interval: Duration,
	/// Lease claim and automatic renewal options while holding leadership.
	pub lease_options: PgLeaseRunOptions,
	/// Retry delays while contending for leadership.
	pub acquire_wait_options: PgLeaseAcquireWaitOptions,
}

/// One distributed cron coordinator backed by `paranoid_leases`.
///
/// Runs a periodic task on whichever process holds leadership, renewing the lease automatically
/// on the runtime's background pool and re-contending cleanly after transient errors or loss.
#[derive(Clone)]
pub struct PgCron {
	ctx: Arc<RuntimeContext>,
	key: CronKey,
	lease_key: LeaseKey,
	config: PgCronConfig,
}

impl PgCron {
	pub(crate) fn new(ctx: Arc<RuntimeContext>, key: CronKey, config: PgCronConfig) -> Self {
		let lease_key = cron_lease_key(&key);
		Self {
			ctx,
			key,
			lease_key,
			config,
		}
	}

	/// Returns the cron's key.
	pub fn key(&self) -> &CronKey {
		&self.key
	}

	/// Fetches the current live leader at the database clock reading, if any.
	///
	/// The returned snapshot is diagnostic only and grants no authority.
	pub async fn fetch_live_leader(
		&self,
		database: impl Database,
	) -> Result<Option<PgLeaseHolder>, ParanoidError> {
		PgLease::new(Arc::clone(&self.ctx), self.lease_key.clone())
			.fetch_live_holder(database)
			.await
	}

	/// Runs `task_fn` periodically whenever this process holds leadership, until `stop_signal`
	/// resolves, the runtime shuts down, or `on_task_error` returns [`PgCronTaskErrorAction::Stop`].
	///
	/// A stop request lets an in-flight invocation finish. A successful return confirms that
	/// this process has stopped running the cron. Lease release is best effort, so a successor
	/// may need to wait for expiry. When a task error stops the cron, [`TaskError::Task`]
	/// reports whether release was confirmed.
	pub fn run_until_stopped<E, StopSignal, TaskFn, TaskFuture, OnTaskError>(
		&self,
		stop_signal: StopSignal,
		task_fn: TaskFn,
		on_task_error: OnTaskError,
	) -> impl Future<Output = Result<(), TaskError<E>>>
	where
		StopSignal: Future<Output = ()>,
		TaskFn: FnMut(ClaimContext<PgLeaseHolder>) -> TaskFuture,
		TaskFuture: Future<Output = Result<(), E>>,
		OnTaskError: FnMut(&E) -> PgCronTaskErrorAction,
	{
		self.run_until_stopped_boxed(stop_signal, Box::new(task_fn), on_task_error)
	}

	async fn run_until_stopped_boxed<E, StopSignal, TaskFn, TaskFuture, OnTaskError>(
		&self,
		stop_signal: StopSignal,
		mut task_fn: Box<TaskFn>,
		mut on_task_error: OnTaskError,
	) -> Result<(), TaskError<E>>
	where
		StopSignal: Future<Output = ()>,
		TaskFn: FnMut(ClaimContext<PgLeaseHolder>) -> TaskFuture,
		TaskFuture: Future<Output = Result<(), E>>,
		OnTaskError: FnMut(&E) -> PgCronTaskErrorAction,
	{
		if self.config.interval.is_zero() {
			return Err(TaskError::Paranoid(ParanoidError::invalid_input(
				"interval",
				"the cron interval must be positive",
			)));
		}
		if primitives_rs::time::Deadline::new_after(self.config.interval).is_err() {
			return Err(TaskError::Paranoid(ParanoidError::invalid_input(
				"interval",
				"the cron interval exceeds the local monotonic clock domain",
			)));
		}

		tokio::pin!(stop_signal);
		let mut shutdown_rx = self.ctx.lifecycle.subscribe_shutdown();
		let supervisor = TaskSupervisor::new(
			LeaseClaimBackend::new(
				Arc::clone(&self.ctx),
				self.lease_key.clone(),
				self.config.lease_options,
			),
			Arc::clone(&self.ctx.lifecycle),
		);

		let initial = self.config.acquire_wait_options.wait_policy();
		let mut transient_backoff = initial;
		loop {
			if *shutdown_rx.borrow() {
				return Ok(());
			}
			let acquired = supervisor
				.acquire_until_stopped(
					self.config.acquire_wait_options.wait_policy(),
					stop_signal.as_mut(),
				)
				.await;

			let delay = match acquired {
				Ok(WaitingAcquireOutcome::Acquired(guard)) => {
					match self
						.run_tenure(
							guard,
							&mut stop_signal,
							&mut shutdown_rx,
							&mut task_fn,
							&mut on_task_error,
						)
						.await
					{
						TenureEnd::Stopped => return Ok(()),
						TenureEnd::TaskStopped { error, release } => {
							return Err(TaskError::task_with_release(error, release));
						}
						TenureEnd::Ended => {
							transient_backoff = initial;
							self.config
								.acquire_wait_options
								.wait_policy()
								.retry_delay(None)?
						}
					}
				}
				Ok(WaitingAcquireOutcome::Stopped) => return Ok(()),
				Ok(WaitingAcquireOutcome::Rejected(never)) => match never {},
				Err(error) if error.kind() == ParanoidErrorKind::RuntimeStopped => return Ok(()),
				Err(error) if error.is_transient() => transient_backoff.retry_delay(None)?,
				Err(error) => return Err(TaskError::Paranoid(error)),
			};

			tokio::select! {
				biased;
				() = &mut stop_signal => return Ok(()),
				changed = shutdown_rx.changed() => {
					if changed.is_err() || *shutdown_rx.borrow() {
						return Ok(());
					}
				}
				() = sleep_for(delay) => {}
			}
		}
	}

	async fn run_tenure<E, StopSignal, TaskFn, TaskFuture, OnTaskError>(
		&self,
		guard: ActiveClaimGuard<LeaseClaimBackend>,
		stop_signal: &mut std::pin::Pin<&mut StopSignal>,
		shutdown_rx: &mut tokio::sync::watch::Receiver<bool>,
		task_fn: &mut TaskFn,
		on_task_error: &mut OnTaskError,
	) -> TenureEnd<E>
	where
		StopSignal: Future<Output = ()>,
		TaskFn: FnMut(ClaimContext<PgLeaseHolder>) -> TaskFuture,
		TaskFuture: Future<Output = Result<(), E>>,
		OnTaskError: FnMut(&E) -> PgCronTaskErrorAction,
	{
		let loss = guard.loss_signal();
		let end = loop {
			let task_ctx = tokio::select! {
				biased;
				() = stop_signal.as_mut() => break TenureEnd::Stopped,
				() = loss.wait_until_lost() => break TenureEnd::Ended,
				context = guard.context(|claim| claim.to_holder()) => match context {
					Ok(context) => context,
					Err(_) => break TenureEnd::Ended,
				},
			};
			if !self.ctx.lifecycle.is_running() {
				break TenureEnd::Stopped;
			}
			if loss.is_lost() {
				break TenureEnd::Ended;
			}
			if let Err(error) = Box::pin(task_fn(task_ctx)).await {
				match on_task_error(&error) {
					PgCronTaskErrorAction::Continue => {}
					PgCronTaskErrorAction::ReleaseLeadership => break TenureEnd::Ended,
					PgCronTaskErrorAction::Stop => {
						let settlement = guard.release().await;
						return TenureEnd::TaskStopped {
							error,
							release: settlement.release,
						};
					}
				}
			}
			if loss.is_lost() {
				break TenureEnd::Ended;
			}
			tokio::select! {
				biased;
				() = stop_signal.as_mut() => break TenureEnd::Stopped,
				changed = shutdown_rx.changed() => {
					if changed.is_err() || *shutdown_rx.borrow() {
						break TenureEnd::Stopped;
					}
				}
				() = loss.wait_until_lost() => break TenureEnd::Ended,
				() = sleep_for(self.config.interval) => {}
			}
		};

		let _ = guard.release().await;
		end
	}
}

impl fmt::Debug for PgCron {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgCron")
			.field("key", &self.key)
			.field("interval", &self.config.interval)
			.finish()
	}
}

enum TenureEnd<E> {
	Stopped,
	TaskStopped { error: E, release: ClaimRelease },
	Ended,
}

/// Action taken by [`PgCron`] after a task execution returns an error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PgCronTaskErrorAction {
	/// Keep leadership and execute again after the configured interval.
	Continue,
	/// Release leadership and contend again.
	ReleaseLeadership,
	/// Release leadership and stop the cron with the task's error.
	Stop,
}
