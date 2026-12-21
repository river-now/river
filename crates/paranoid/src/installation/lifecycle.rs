//! Explicit runtime lifecycle state machine and graceful shutdown coordination.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use primitives_rs::id::time_sortable::SortableId;
use tokio::runtime::Handle;
use tokio::sync::{Notify, oneshot, watch};

use crate::ParanoidError;
use crate::db::{AccessMode, Database, Pool, Tx, Write};
use crate::installation::instances::delete_instance;
use crate::installation::layout::PgLayout;

/// Maximum duration to wait for a runtime shutdown step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PgRuntimeShutdownWaitOptions {
	/// Maximum duration to wait before returning a pending timeout error.
	pub timeout: Duration,
}

/// Outcome of a completed runtime shutdown.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PgRuntimeShutdownOutcome {
	/// Active runtime work drained, the background supervisor exited, and the instance row was
	/// removed from `paranoid_instances`.
	Unregistered,
	/// Active runtime work drained, but deleting the `paranoid_instances` row failed; the row
	/// will expire automatically after its 60-second TTL.
	UnregisterFailed {
		/// Diagnostic summary of the database error that prevented immediate unregistration.
		message: String,
	},
	/// The shutdown task ended before it could drain work and unregister the instance.
	ShutdownInterrupted,
}

/// Explicit lifecycle state machine of a [`Paranoid`](crate::runtime::Paranoid) runtime.
enum LifecycleState {
	Running { active_work: usize },
	ShuttingDown { active_work: usize },
	Unregistering,
	Stopped { outcome: PgRuntimeShutdownOutcome },
}

pub(crate) struct RuntimeLifecycle {
	executor: Handle,
	state: Mutex<LifecycleState>,
	work_drained: Notify,
	stopped: Notify,
	shutdown_tx: watch::Sender<bool>,
	supervisor_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
	background_pool: Pool<Write>,
	layout: PgLayout,
	instance_id: SortableId,
}

/// Only a runtime that owns the outer transaction can admit callbacks
/// for the rest of that transaction. A storage admission on an application
/// transaction does not grant permission to start more work during shutdown.
struct AdmittedCallback(Arc<RuntimeLifecycle>);

impl RuntimeLifecycle {
	pub(crate) fn admit_callback(self: &Arc<Self>, tx: &mut Tx<'_, Write>) {
		assert!(
			tx.retained::<RuntimeWorkGuard>()
				.any(|guard| guard.belongs_to(self)),
			"a draining callback requires a transaction guard for this runtime"
		);
		tx.retain_resource(AdmittedCallback(self.clone()));
	}

	/// Reuse the callback's work guard only on the same transaction and runtime.
	pub(crate) fn enter_database_work<M: AccessMode>(
		self: &Arc<Self>,
		database: &impl Database<M>,
	) -> Result<Option<RuntimeWorkGuard>, ParanoidError> {
		if database.retains::<AdmittedCallback>(|owner| Arc::ptr_eq(self, &owner.0)) {
			return Ok(None);
		}
		self.enter_work()
			.map(Some)
			.ok_or_else(ParanoidError::runtime_stopped)
	}

	pub(crate) fn new(
		executor: Handle,
		background_pool: Pool<Write>,
		layout: PgLayout,
		instance_id: SortableId,
		shutdown_tx: watch::Sender<bool>,
	) -> Arc<Self> {
		Arc::new(Self {
			executor,
			state: Mutex::new(LifecycleState::Running { active_work: 0 }),
			work_drained: Notify::new(),
			stopped: Notify::new(),
			shutdown_tx,
			supervisor_task: Mutex::new(None),
			background_pool,
			layout,
			instance_id,
		})
	}

	/// Background activity stays on the executor that owns this lifecycle,
	/// even when the operation initiating it runs on a temporary runtime.
	pub(crate) fn executor(&self) -> &Handle {
		&self.executor
	}

	/// Registers the single runtime-owned background supervisor task so graceful shutdown awaits
	/// its exit.
	pub(crate) fn set_supervisor_task(&self, task: tokio::task::JoinHandle<()>) {
		let mut guard = self
			.supervisor_task
			.lock()
			.expect("supervisor_task mutex poisoned");
		debug_assert!(guard.is_none(), "supervisor task registered more than once");
		*guard = Some(task);
	}

	/// Returns a watch receiver that becomes `true` as soon as shutdown is initiated.
	pub(crate) fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
		self.shutdown_tx.subscribe()
	}

	/// Returns whether the runtime is accepting new operations.
	pub(crate) fn is_running(&self) -> bool {
		matches!(
			*self.state.lock().expect("runtime lifecycle mutex poisoned"),
			LifecycleState::Running { .. }
		)
	}

	/// Returns whether the runtime has finished shutting down and reached `Stopped`.
	pub(crate) fn is_stopped(&self) -> bool {
		matches!(
			*self.state.lock().expect("runtime lifecycle mutex poisoned"),
			LifecycleState::Stopped { .. }
		)
	}

	/// Enters a tracked runtime operation if the runtime is still `Running`.
	pub(crate) fn enter_work(self: &Arc<Self>) -> Option<RuntimeWorkGuard> {
		let mut state = self.state.lock().expect("runtime lifecycle mutex poisoned");
		match &mut *state {
			LifecycleState::Running { active_work } => {
				*active_work += 1;
				Some(RuntimeWorkGuard {
					lifecycle: Arc::clone(self),
				})
			}
			LifecycleState::ShuttingDown { .. }
			| LifecycleState::Unregistering
			| LifecycleState::Stopped { .. } => None,
		}
	}

	/// Enters a tracked cleanup or lease-release operation while the runtime is `Running` or
	/// `ShuttingDown`. The shutdown driver closes admission before it unregisters.
	pub(crate) fn enter_cleanup(self: &Arc<Self>) -> Option<RuntimeWorkGuard> {
		let mut state = self.state.lock().expect("runtime lifecycle mutex poisoned");
		match &mut *state {
			LifecycleState::Running { active_work }
			| LifecycleState::ShuttingDown { active_work } => {
				*active_work += 1;
				Some(RuntimeWorkGuard {
					lifecycle: Arc::clone(self),
				})
			}
			LifecycleState::Unregistering | LifecycleState::Stopped { .. } => None,
		}
	}

	/// Initiates shutdown idempotently and spawns the completion driver once.
	pub(crate) fn initiate_shutdown(self: &Arc<Self>) -> PgRuntimeShutdown {
		let should_spawn_driver = {
			let mut state = self.state.lock().expect("runtime lifecycle mutex poisoned");
			match *state {
				LifecycleState::Running { active_work } => {
					*state = LifecycleState::ShuttingDown { active_work };
					true
				}
				LifecycleState::ShuttingDown { .. }
				| LifecycleState::Unregistering
				| LifecycleState::Stopped { .. } => false,
			}
		};

		if should_spawn_driver {
			self.shutdown_tx.send_replace(true);
			let driver = ShutdownDriver {
				lifecycle: Arc::clone(self),
			};
			self.executor.spawn(driver.run());
		}

		PgRuntimeShutdown {
			lifecycle: Arc::clone(self),
		}
	}

	async fn finish_shutdown(&self) {
		// 1. Wait for all active runtime operations to release their guards.
		loop {
			let notified = self.work_drained.notified();
			let done = {
				let mut state = self.state.lock().expect("runtime lifecycle mutex poisoned");
				match *state {
					LifecycleState::ShuttingDown { active_work: 0 } => {
						*state = LifecycleState::Unregistering;
						true
					}
					LifecycleState::ShuttingDown { .. } => false,
					_ => return,
				}
			};
			if done {
				break;
			}
			notified.await;
		}

		// 2. Wait for the background supervisor task to exit.
		let task = self
			.supervisor_task
			.lock()
			.expect("supervisor_task mutex poisoned")
			.take();
		if let Some(task) = task {
			let _ = task.await;
		}

		// 3. Delete our row from `paranoid_instances`.
		let outcome =
			match delete_instance(&self.background_pool, &self.layout, self.instance_id).await {
				Ok(()) => PgRuntimeShutdownOutcome::Unregistered,
				Err(error) => PgRuntimeShutdownOutcome::UnregisterFailed {
					message: error.to_string(),
				},
			};

		self.mark_stopped(outcome);
	}

	fn mark_stopped(&self, outcome: PgRuntimeShutdownOutcome) {
		let mut state = self.state.lock().expect("runtime lifecycle mutex poisoned");
		if matches!(*state, LifecycleState::Stopped { .. }) {
			return;
		}
		*state = LifecycleState::Stopped { outcome };
		drop(state);
		self.stopped.notify_waiters();
	}

	fn stopped_outcome(&self) -> Option<PgRuntimeShutdownOutcome> {
		let state = self.state.lock().expect("runtime lifecycle mutex poisoned");
		match &*state {
			LifecycleState::Stopped { outcome } => Some(outcome.clone()),
			LifecycleState::Running { .. }
			| LifecycleState::ShuttingDown { .. }
			| LifecycleState::Unregistering => None,
		}
	}
}

struct ShutdownDriver {
	lifecycle: Arc<RuntimeLifecycle>,
}

impl ShutdownDriver {
	async fn run(self) {
		self.lifecycle.finish_shutdown().await;
	}
}

impl Drop for ShutdownDriver {
	fn drop(&mut self) {
		self.lifecycle
			.mark_stopped(PgRuntimeShutdownOutcome::ShutdownInterrupted);
	}
}

/// RAII guard keeping shutdown waiting until one runtime operation finishes.
pub(crate) struct RuntimeWorkGuard {
	lifecycle: Arc<RuntimeLifecycle>,
}

impl RuntimeWorkGuard {
	pub(crate) fn lifecycle(&self) -> &RuntimeLifecycle {
		&self.lifecycle
	}

	/// Transfer the guard together with the work so shutdown cannot finish
	/// before this task or its cancellation has released all resources.
	pub(crate) fn spawn<F>(self, work: F) -> tokio::task::JoinHandle<F::Output>
	where
		F: Future + Send + 'static,
		F::Output: Send,
	{
		let executor = self.lifecycle.executor().clone();
		executor.spawn(async move {
			let _guard = self;
			work.await
		})
	}

	pub(super) fn belongs_to(&self, lifecycle: &Arc<RuntimeLifecycle>) -> bool {
		Arc::ptr_eq(&self.lifecycle, lifecycle)
	}
}

impl Drop for RuntimeWorkGuard {
	fn drop(&mut self) {
		let mut state = self
			.lifecycle
			.state
			.lock()
			.expect("runtime lifecycle mutex poisoned");
		match &mut *state {
			LifecycleState::Running { active_work } => {
				*active_work = active_work.saturating_sub(1);
			}
			LifecycleState::ShuttingDown { active_work } => {
				*active_work = active_work.saturating_sub(1);
				if *active_work == 0 {
					drop(state);
					self.lifecycle.work_drained.notify_waiters();
				}
			}
			LifecycleState::Unregistering | LifecycleState::Stopped { .. } => {}
		}
	}
}

/// Handle observing an initiated runtime shutdown.
#[derive(Clone)]
pub struct PgRuntimeShutdown {
	lifecycle: Arc<RuntimeLifecycle>,
}

impl PgRuntimeShutdown {
	/// Waits up to `options.timeout` for active operations to drain, the background supervisor to
	/// stop, and the `paranoid_instances` row to be removed. Returns an interrupted outcome if the
	/// shutdown task ends early, including when the Tokio runtime stops.
	pub async fn wait_until_finished(
		&self,
		options: PgRuntimeShutdownWaitOptions,
	) -> Result<PgRuntimeShutdownOutcome, ParanoidError> {
		if options.timeout.is_zero() {
			return Err(ParanoidError::invalid_input(
				"timeout",
				"shutdown wait timeout must be positive",
			));
		}
		if let Some(outcome) = self.lifecycle.stopped_outcome() {
			return Ok(outcome);
		}
		let deadline = crate::invalid_input::local_deadline("timeout", options.timeout)?;
		let wait_fut = async {
			loop {
				let notified = self.lifecycle.stopped.notified();
				if let Some(outcome) = self.lifecycle.stopped_outcome() {
					return outcome;
				}
				notified.await;
			}
		};
		tokio::time::timeout_at(deadline, wait_fut)
			.await
			.map_err(|_| ParanoidError::timeout("runtime shutdown is still draining active work"))
	}
}

/// Release claims that PostgreSQL has already committed even if its reply never arrives.
/// If the transaction was pending before that release, repeat it after the transaction ends.
pub(crate) async fn return_after_claim_transaction<F: Future<Output = ()>>(
	mut ended: oneshot::Receiver<()>,
	release_fn: impl Fn() -> F,
) {
	let was_pending = matches!(ended.try_recv(), Err(oneshot::error::TryRecvError::Empty));
	release_fn().await;
	if was_pending {
		let _ = ended.await;
		release_fn().await;
	}
}
