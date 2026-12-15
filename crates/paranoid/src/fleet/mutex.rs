//! Distributed mutex built on [`PgLease`] and [`TaskSupervisor`].

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use crate::db::Database;
use crate::error::ParanoidError;
use crate::fleet::lease::{
	LeaseClaimBackend, PgLease, PgLeaseAcquireWaitOptions, PgLeaseClaim, PgLeaseHolder,
	PgLeaseRunOptions,
};
use crate::fleet::namespace_keys::mutex_lease_key;
use crate::fleet::supervisor::{
	ClaimContext, RunUntilStoppedResult, TaskResult, TaskSupervisor, TryRunResult,
};
use crate::fleet::{LeaseKey, MutexKey};
use crate::installation::context::RuntimeContext;

/// One distributed mutex backed by `paranoid_leases`.
///
/// A run holds the mutex's lease while its task executes and renews it automatically on the
/// runtime's background pool. If leadership is lost (due to failed renewals, expiry, or runtime
/// shutdown), the task is signaled through [`ClaimContext::wait_until_lost`] and the loss is
/// reported in [`TaskResult::hold`].
#[derive(Clone)]
pub struct PgMutex {
	ctx: Arc<RuntimeContext>,
	key: MutexKey,
	lease_key: LeaseKey,
	lease_options: PgLeaseRunOptions,
}

impl PgMutex {
	pub(crate) fn new(
		ctx: Arc<RuntimeContext>,
		key: MutexKey,
		lease_options: PgLeaseRunOptions,
	) -> Self {
		let lease_key = mutex_lease_key(&key);
		Self {
			ctx,
			key,
			lease_key,
			lease_options,
		}
	}

	/// Returns the mutex's key.
	pub fn key(&self) -> &MutexKey {
		&self.key
	}

	/// Fetches the current live holder at the database clock reading, if any.
	///
	/// The returned snapshot is diagnostic only and grants no authority.
	pub async fn fetch_live_holder(
		&self,
		database: impl Database,
	) -> Result<Option<PgLeaseHolder>, ParanoidError> {
		PgLease::new(Arc::clone(&self.ctx), self.lease_key.clone())
			.fetch_live_holder(database)
			.await
	}

	/// Attempts once to acquire the mutex, runs `task_fn`, and releases the mutex.
	pub fn try_run_task<T, E, TaskFn>(
		&self,
		task_fn: TaskFn,
	) -> impl Future<Output = Result<TryRunResult<TaskResult<T, E>>, ParanoidError>>
	where
		TaskFn: AsyncFnOnce(ClaimContext<PgLeaseHolder>) -> Result<T, E>,
	{
		let supervisor = self.supervisor();
		let task_fn = Box::new(task_fn);
		async move {
			supervisor
				.try_run_release_boxed(PgLeaseClaim::to_holder, task_fn)
				.await
		}
	}

	/// Waits using `wait_options` until this run holds the mutex, runs `task_fn`, and releases
	/// the mutex.
	pub fn run_task<T, E, TaskFn>(
		&self,
		wait_options: PgLeaseAcquireWaitOptions,
		task_fn: TaskFn,
	) -> impl Future<Output = Result<TaskResult<T, E>, ParanoidError>>
	where
		TaskFn: AsyncFnOnce(ClaimContext<PgLeaseHolder>) -> Result<T, E>,
	{
		let supervisor = self.supervisor();
		let task_fn = Box::new(task_fn);
		async move {
			supervisor
				.run_waiting_release_boxed(
					wait_options.wait_policy(),
					PgLeaseClaim::to_holder,
					task_fn,
				)
				.await
		}
	}

	/// Waits using `wait_options` until this run holds the mutex or `stop_signal` resolves, then
	/// runs `task_fn` and releases the mutex.
	///
	/// `stop_signal` applies only while waiting to acquire. Once acquired, `task_fn` runs to
	/// completion before the mutex is released.
	pub fn run_task_until_stopped<T, E, StopSignal, TaskFn>(
		&self,
		wait_options: PgLeaseAcquireWaitOptions,
		stop_signal: StopSignal,
		task_fn: TaskFn,
	) -> impl Future<Output = Result<RunUntilStoppedResult<TaskResult<T, E>>, ParanoidError>>
	where
		StopSignal: Future<Output = ()>,
		TaskFn: AsyncFnOnce(ClaimContext<PgLeaseHolder>) -> Result<T, E>,
	{
		let supervisor = self.supervisor();
		let task_fn = Box::new(task_fn);
		async move {
			supervisor
				.run_until_stopped_release_boxed(
					wait_options.wait_policy(),
					stop_signal,
					PgLeaseClaim::to_holder,
					task_fn,
				)
				.await
		}
	}

	fn supervisor(&self) -> TaskSupervisor<LeaseClaimBackend> {
		TaskSupervisor::new(
			LeaseClaimBackend::new(
				Arc::clone(&self.ctx),
				self.lease_key.clone(),
				self.lease_options,
			),
			Arc::clone(&self.ctx.lifecycle),
		)
	}
}

impl fmt::Debug for PgMutex {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgMutex")
			.field("key", &self.key)
			.finish()
	}
}
