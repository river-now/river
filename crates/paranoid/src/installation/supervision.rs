//! Lifecycle-owned worker execution. Each worker kind owns its admission,
//! recovery, and settlement rules, including what an aborted task means.
use super::lifecycle::{RuntimeLifecycle, RuntimeWorkGuard};
use crate::ParanoidError;
use primitives_rs::time::sleep_for;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::task::{JoinError, JoinHandle, JoinSet};

/// A graceful worker shutdown handle. Dropping the handle requests stop
/// without interrupting the runtime's drain or forgetting its work guard.
#[must_use = "keep the worker handle until shutdown or explicitly request a stop"]
pub struct WorkerHandle<S> {
	worker_shutdown_signal: RuntimeCancellationSignal,
	task: WorkerTaskState<S>,
}

enum WorkerTaskState<S> {
	Running(JoinHandle<Result<S, ParanoidError>>),
	Finished(Result<S, ParanoidError>),
	Consumed,
}

impl<S> WorkerHandle<S> {
	pub(crate) fn running(
		worker_shutdown_signal: RuntimeCancellationSignal,
		task: JoinHandle<Result<S, ParanoidError>>,
	) -> Self {
		Self {
			worker_shutdown_signal,
			task: WorkerTaskState::Running(task),
		}
	}

	pub(crate) fn start<F>(
		guard: RuntimeWorkGuard,
		shutdown: RuntimeCancellationSignal,
		work: F,
	) -> Self
	where
		S: Send + 'static,
		F: Future<Output = Result<S, ParanoidError>> + Send + 'static,
	{
		Self::running(shutdown, guard.spawn(work))
	}

	/// Requests graceful shutdown. Returns true only on the first request.
	pub fn request_stop(&self) -> bool {
		self.worker_shutdown_signal.request_cancellation()
	}

	/// Returns whether the worker task has finished.
	pub fn is_finished(&self) -> bool {
		match &self.task {
			WorkerTaskState::Running(task) => task.is_finished(),
			WorkerTaskState::Finished(_) | WorkerTaskState::Consumed => true,
		}
	}

	/// Waits for completion while retaining the result. Interrupting this
	/// wait keeps the handle available and the worker running.
	pub async fn wait_until_finished(&mut self) {
		if let WorkerTaskState::Running(task) = &mut self.task {
			let result = task.await.unwrap_or_else(|error| {
				Err(ParanoidError::internal_with_source(
					"worker supervisor failed to join",
					error,
				))
			});
			self.task = WorkerTaskState::Finished(result);
		}
	}

	/// Waits for completion and consumes the summary or terminal error.
	pub async fn wait(mut self) -> Result<S, ParanoidError> {
		self.wait_until_finished().await;
		match std::mem::replace(&mut self.task, WorkerTaskState::Consumed) {
			WorkerTaskState::Finished(result) => result,
			_ => unreachable!("worker retained its result"),
		}
	}

	/// Requests shutdown and observes its result. Dropping this wait
	/// leaves the worker draining on its owning executor.
	pub async fn stop_and_wait(self) -> Result<S, ParanoidError> {
		self.request_stop();
		self.wait().await
	}
}

impl<S> Drop for WorkerHandle<S> {
	fn drop(&mut self) {
		self.request_stop();
	}
}

#[derive(Clone)]
pub(crate) struct RuntimeCancellationSignal {
	state: tokio::sync::watch::Sender<CancellationState>,
	runtime: Option<Arc<RuntimeLifecycle>>,
}

#[derive(Clone, Copy)]
enum CancellationState {
	Available,
	Requested,
}

impl RuntimeCancellationSignal {
	pub(crate) fn new() -> Self {
		let (state, _) = tokio::sync::watch::channel(CancellationState::Available);
		Self {
			state,
			runtime: None,
		}
	}

	pub(crate) fn worker(runtime: &Arc<RuntimeLifecycle>) -> Self {
		Self {
			runtime: Some(runtime.clone()),
			..Self::new()
		}
	}

	pub(crate) fn request_cancellation(&self) -> bool {
		self.state.send_if_modified(|state| match state {
			CancellationState::Available => {
				*state = CancellationState::Requested;
				true
			}
			CancellationState::Requested => false,
		})
	}

	pub(crate) fn is_cancellation_requested(&self) -> bool {
		matches!(*self.state.borrow(), CancellationState::Requested)
			|| self
				.runtime
				.as_ref()
				.is_some_and(|lifecycle| !lifecycle.is_running())
	}

	pub(crate) async fn wait_until_cancellation_requested(&self) {
		let mut local = self.state.subscribe();
		let worker = local.wait_for(|state| matches!(state, CancellationState::Requested));
		if let Some(runtime) = &self.runtime {
			let mut shutdown = runtime.subscribe_shutdown();
			tokio::select! {
				_ = worker => {}
				_ = shutdown.wait_for(|stopping| *stopping) => {}
			}
		} else {
			let _ = worker.await;
		}
	}

	pub(crate) async fn wait_for_delay(&self, delay: Duration) -> bool {
		if delay.is_zero() {
			return !self.is_cancellation_requested();
		}
		tokio::select! {
			biased;
			() = self.wait_until_cancellation_requested() => false,
			() = sleep_for(delay) => true,
		}
	}
}

/// The owner remains available after panic or cancellation, through each
/// corresponding join. Only callers decide how to settle unfinished work.
pub(crate) struct WorkerTasks<T, Owner> {
	tasks: JoinSet<T>,
	owners: HashMap<tokio::task::Id, Owner>,
}

impl<T: Send + 'static, Owner> WorkerTasks<T, Owner> {
	pub(crate) fn new() -> Self {
		Self {
			tasks: JoinSet::new(),
			owners: HashMap::new(),
		}
	}
	pub(crate) fn len(&self) -> usize {
		self.tasks.len()
	}
	pub(crate) fn spawn(
		&mut self,
		lifecycle: &Arc<RuntimeLifecycle>,
		owner: Owner,
		task: impl Future<Output = T> + Send + 'static,
	) {
		let guard = lifecycle
			.enter_cleanup()
			.expect("supervisor guards its runtime until every task joins");
		self.spawn_on(lifecycle.executor(), owner, async move {
			let _guard = guard;
			task.await
		});
	}
	fn spawn_on(
		&mut self,
		executor: &tokio::runtime::Handle,
		owner: Owner,
		task: impl Future<Output = T> + Send + 'static,
	) {
		let handle = self.tasks.spawn_on(task, executor);
		self.owners.insert(handle.id(), owner);
	}
	pub(crate) async fn join_next(&mut self) -> Option<(Owner, Result<T, JoinError>)> {
		let (id, joined) = match self.tasks.join_next_with_id().await? {
			Ok((id, result)) => (id, Ok(result)),
			Err(error) => (error.id(), Err(error)),
		};
		Some((
			self.owners
				.remove(&id)
				.expect("each task has a tracked owner"),
			joined,
		))
	}
	pub(crate) fn abort_all(&mut self) {
		self.tasks.abort_all();
	}
}
