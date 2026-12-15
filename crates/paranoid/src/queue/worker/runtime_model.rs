//! Methods on [`JobFailure`], [`JobExecutionCtx`], [`RuntimeCancellationSignal`], and
//! [`TaskRegistry`].

use std::fmt;
use std::sync::Arc;

use primitives_rs::serialization::json::JsonDecodeFailureSummary;
use serde::de::DeserializeOwned;

use crate::db::{Pool, Write};
use crate::error::{ParanoidError, ParanoidErrorKind};
use crate::invalid_input::InvalidInputError;

use super::model::{
	CancellationState, JobCompletion, JobExecutionCtx, JobFailure, RegisteredTask, RetryPolicy,
	RuntimeCancellationSignal, TaskRegistry,
};
use crate::queue::job_model::JobId;
use crate::queue::names::{TaskName, WorkerOwnerId};
use crate::queue::runtime_helpers::{
	touch_owned_running_job_execution_heartbeat, validate_queue_retry_policy,
};
use crate::queue::task_def::TaskDef;

impl JobFailure {
	pub(in crate::queue) fn diagnostic(&self) -> std::borrow::Cow<'_, str> {
		if crate::queue::is_error_msg_storable(self.msg()) {
			return std::borrow::Cow::Borrowed(self.msg());
		}
		let quoted = serde_json::to_string(self.msg()).expect("a string can be encoded as JSON");
		std::borrow::Cow::Owned(format!(
			"{}{quoted}",
			crate::contract::constants::QUEUE_NUL_DIAGNOSTIC_PREFIX
		))
	}

	/// Creates a retryable job failure.
	pub fn retryable(msg: impl Into<String>) -> Self {
		Self {
			msg: msg.into(),
			permanent: false,
		}
	}

	/// Creates a permanent job failure that skips remaining retries.
	pub fn permanent(msg: impl Into<String>) -> Self {
		Self {
			msg: msg.into(),
			permanent: true,
		}
	}

	/// Returns the job failure message.
	pub fn msg(&self) -> &str {
		&self.msg
	}

	/// Returns whether this failure skips remaining retries.
	pub fn is_permanent(&self) -> bool {
		self.permanent
	}
}

impl fmt::Display for JobFailure {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str(&self.msg)
	}
}

impl std::error::Error for JobFailure {}

impl JobExecutionCtx {
	/// Returns the current job ID.
	pub fn job_id(&self) -> JobId {
		self.claimed_job.job_id()
	}

	/// Returns the current task name.
	pub fn task_name(&self) -> &TaskName {
		&self.claimed_job.job().task_name
	}

	/// Returns the observable worker owner label attached to this claim.
	pub fn worker_owner_id(&self) -> &WorkerOwnerId {
		self.claimed_job.worker_owner_id()
	}

	/// Returns the current retry count.
	pub fn retry_count(&self) -> u32 {
		self.claimed_job.job().retry_count
	}

	/// Returns the configured max retry count.
	pub fn max_retries(&self) -> u32 {
		self.claimed_job.job().max_retries
	}

	/// Returns the write pool of this worker's runtime.
	///
	/// Writes through this pool commit independently of job completion, so handlers must tolerate
	/// re-execution if a worker stops before recording completion.
	pub fn pool(&self) -> &Pool<Write> {
		&self.ctx.app_pool
	}

	/// Returns true when the owning worker has been asked to stop.
	pub fn is_worker_shutdown_requested(&self) -> bool {
		self.worker_shutdown_signal.is_cancellation_requested()
	}

	/// Waits until the owning worker has been asked to stop.
	pub async fn wait_until_worker_shutdown_requested(&self) {
		self.worker_shutdown_signal
			.wait_until_cancellation_requested()
			.await;
	}

	/// Returns true when this job should stop because claim ownership was lost.
	pub fn is_job_cancellation_requested(&self) -> bool {
		self.job_cancellation_signal.is_cancellation_requested()
	}

	/// Waits until this job should stop because claim ownership was lost.
	pub async fn wait_until_job_cancellation_requested(&self) {
		self.job_cancellation_signal
			.wait_until_cancellation_requested()
			.await;
	}

	/// Records an execution heartbeat for the current job if this worker still holds the claim.
	pub async fn touch_execution_heartbeat(&self) -> Result<(), ParanoidError> {
		if self.job_cancellation_signal.is_cancellation_requested() {
			return Err(ParanoidError::claim_lost(
				"claimed queue job is no longer running",
			));
		}
		let sent_at = tokio::time::Instant::now();
		let result = touch_owned_running_job_execution_heartbeat(
			&self.ctx,
			&self.claimed_job,
			self.database_operation_timeout,
		)
		.await;
		match &result {
			Ok(()) => self.newest_heartbeat.record(sent_at),
			Err(error) if error.kind() == ParanoidErrorKind::ClaimLost => {
				self.job_cancellation_signal.request_cancellation();
			}
			Err(_) => {}
		}
		result
	}
}

impl Default for RuntimeCancellationSignal {
	fn default() -> Self {
		Self::new()
	}
}

impl RuntimeCancellationSignal {
	pub(in crate::queue) fn new() -> Self {
		let (state, _) = tokio::sync::watch::channel(CancellationState::Available);
		Self { state }
	}

	pub(in crate::queue) fn request_cancellation(&self) -> bool {
		self.state.send_if_modified(|state| match state {
			CancellationState::Available => {
				*state = CancellationState::Requested;
				true
			}
			CancellationState::Requested => false,
		})
	}

	pub(in crate::queue) fn is_cancellation_requested(&self) -> bool {
		matches!(*self.state.borrow(), CancellationState::Requested)
	}

	pub(in crate::queue) async fn wait_until_cancellation_requested(&self) {
		self.state
			.subscribe()
			.wait_for(|state| matches!(state, CancellationState::Requested))
			.await
			.expect("cancellation signal retains a sender");
	}
}

impl TaskRegistry {
	/// Creates an empty task registry.
	pub fn new() -> Self {
		Self::default()
	}

	/// Registers a task handler and retry policy for `def`.
	///
	/// Payloads that cannot be decoded as `T` fail permanently without invoking `handler`, and
	/// the stored error message summarizes only the decode kind and position without quoting the
	/// payload.
	pub fn register<T, F, Fut>(
		&mut self,
		def: &TaskDef<T>,
		retry_policy: RetryPolicy,
		handler: F,
	) -> Result<(), InvalidInputError>
	where
		T: DeserializeOwned + Send + 'static,
		F: Fn(JobExecutionCtx, T) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = Result<(), JobFailure>> + Send + 'static,
	{
		self.register_task(def, retry_policy, handler, |()| JobCompletion::Complete)
	}

	/// Runs the handler outside a transaction. If it succeeds and the worker
	/// still owns the job, Paranoid passes its output to `finalize_fn` and
	/// commits the finalizer's writes and job completion in one transaction.
	///
	/// Use `|tx, output| Box::pin(async move { ... })` for the finalizer.
	/// Use the supplied transaction for all database writes. Keep this step
	/// short because it holds the job lock and shares the database operation
	/// timeout. A finalizer error rolls back both changes and follows the
	/// task's failure policy. A retry runs the handler again, so external
	/// effects in the handler must be safe to repeat.
	pub fn register_with_finalizer<T, F, Fut, O>(
		&mut self,
		def: &TaskDef<T>,
		retry_policy: RetryPolicy,
		handler: F,
		finalize_fn: impl for<'a, 'tx> Fn(
			&'a mut crate::db::Tx<'tx, Write>,
			O,
		)
			-> futures_core::future::BoxFuture<'a, Result<(), JobFailure>>
		+ Send
		+ Sync
		+ 'static,
	) -> Result<(), InvalidInputError>
	where
		T: DeserializeOwned + Send + 'static,
		F: Fn(JobExecutionCtx, T) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = Result<O, JobFailure>> + Send + 'static,
		O: Send + 'static,
	{
		let finalize_fn = Arc::new(finalize_fn);
		self.register_task(def, retry_policy, handler, move |output| {
			let finalize_fn = Arc::clone(&finalize_fn);
			JobCompletion::Finalize(Box::new(move |tx| finalize_fn(tx, output)))
		})
	}

	fn register_task<T, F, Fut, O>(
		&mut self,
		def: &TaskDef<T>,
		retry_policy: RetryPolicy,
		handler: F,
		completion_fn: impl Fn(O) -> JobCompletion + Send + Sync + 'static,
	) -> Result<(), InvalidInputError>
	where
		T: DeserializeOwned + Send + 'static,
		F: Fn(JobExecutionCtx, T) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = Result<O, JobFailure>> + Send + 'static,
	{
		let policy = def.policy();
		policy.require_storable()?;
		validate_queue_retry_policy(&retry_policy)?;
		if self.tasks.contains_key(def.name()) {
			return Err(InvalidInputError::new(
				"task_name",
				"queue task is already registered",
			));
		}

		let task = Arc::new((handler, completion_fn));
		Arc::make_mut(&mut self.tasks).insert(
			def.name().clone(),
			RegisteredTask {
				handler: Arc::new(move |ctx| {
					let task = Arc::clone(&task);
					Box::pin(async move {
						let json = &ctx.claimed_job.job().payload_json;
						let payload = serde_json::from_str::<T>(json).map_err(|source| {
							let summary = JsonDecodeFailureSummary::from(&source);
							JobFailure::permanent(format!(
								"queue payload could not be decoded: {summary}"
							))
						})?;
						let (handler, completion_fn) = &*task;
						handler(ctx, payload).await.map(completion_fn)
					})
				}),
				retry_policy,
			},
		);
		Ok(())
	}

	/// Returns true when no task handlers are registered.
	pub fn is_empty(&self) -> bool {
		self.tasks.is_empty()
	}

	/// Returns the number of registered task handlers.
	pub fn registered_task_count(&self) -> usize {
		self.tasks.len()
	}

	/// Returns registered task names sorted ascending.
	pub fn registered_task_names(&self) -> Vec<TaskName> {
		let mut task_names = self.tasks.keys().cloned().collect::<Vec<_>>();
		task_names.sort();
		task_names
	}

	pub(in crate::queue) fn registered_task(
		&self,
		task_name: &TaskName,
	) -> Option<&RegisteredTask> {
		self.tasks.get(task_name)
	}
}
