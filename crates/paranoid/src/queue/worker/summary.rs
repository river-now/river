//! Worker summary accounting and [`WorkerHandle`] lifecycle methods.

use crate::error::ParanoidError;

use super::job::queue_worker_run_loop_result_from_join_result;
use super::model::{ProcessedJobOutcome, WorkerHandle, WorkerRunLoopSummary, WorkerTaskState};

impl WorkerRunLoopSummary {
	pub(in crate::queue) fn record_claimed_count(
		&mut self,
		claimed_count: usize,
	) -> Result<(), ParanoidError> {
		let claimed_count: u64 = claimed_count
			.try_into()
			.expect("worker claim batch size fits u64");
		self.claimed_count = self
			.claimed_count
			.checked_add(claimed_count)
			.ok_or_else(|| {
				ParanoidError::overflow("queue worker summary counter overflowed u64")
			})?;
		Ok(())
	}

	pub(in crate::queue) fn record_processed_job_outcome(
		&mut self,
		outcome: ProcessedJobOutcome,
	) -> Result<(), ParanoidError> {
		let counter = match outcome {
			ProcessedJobOutcome::Succeeded => &mut self.succeeded_count,
			ProcessedJobOutcome::Retried => &mut self.retried_count,
			ProcessedJobOutcome::Failed => &mut self.failed_count,
			ProcessedJobOutcome::DeadLettered => &mut self.dead_lettered_count,
			ProcessedJobOutcome::LostOwnership => &mut self.lost_ownership_count,
		};
		*counter = counter.checked_add(1).ok_or_else(|| {
			ParanoidError::overflow("queue worker summary counter overflowed u64")
		})?;
		Ok(())
	}
}

impl WorkerHandle {
	/// Requests graceful worker shutdown. Returns `true` if shutdown had not already been requested.
	pub fn request_stop(&self) -> bool {
		self.worker_shutdown_signal.request_cancellation()
	}

	/// Returns whether the worker task has finished.
	pub fn is_finished(&self) -> bool {
		match &self.task {
			WorkerTaskState::Running(join_handle) => join_handle.is_finished(),
			WorkerTaskState::Finished(_) | WorkerTaskState::Consumed => true,
		}
	}

	/// Waits until the worker task finishes and caches its result for [`wait`](Self::wait) or
	/// [`stop_and_wait`](Self::stop_and_wait).
	pub async fn wait_until_finished(&mut self) {
		if let WorkerTaskState::Running(join_handle) = &mut self.task {
			let join_result = join_handle.await;
			self.task = WorkerTaskState::Finished(queue_worker_run_loop_result_from_join_result(
				join_result,
			));
		}
	}

	/// Waits for the worker task to finish and returns its summary or terminal error.
	pub async fn wait(mut self) -> Result<WorkerRunLoopSummary, ParanoidError> {
		self.wait_until_finished().await;
		match std::mem::replace(&mut self.task, WorkerTaskState::Consumed) {
			WorkerTaskState::Finished(result) => result,
			WorkerTaskState::Running(_) | WorkerTaskState::Consumed => {
				unreachable!("worker task has finished and retained its result")
			}
		}
	}

	/// Requests graceful worker shutdown, then waits for the worker task to finish.
	pub async fn stop_and_wait(self) -> Result<WorkerRunLoopSummary, ParanoidError> {
		self.request_stop();
		self.wait().await
	}
}

impl Drop for WorkerHandle {
	fn drop(&mut self) {
		let _ = self.worker_shutdown_signal.request_cancellation();
	}
}
