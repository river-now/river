//! Worker summary accounting.

use crate::error::ParanoidError;

use super::model::{ProcessedJobOutcome, WorkerRunLoopSummary};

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
