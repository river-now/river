//! Worker step wrappers and pure retry backoff and timing validation helpers.

use std::sync::Arc;
use std::time::Duration;

use primitives_rs::random::jitter::{JitterFraction, SymmetricJitter, jitter_duration_symmetric};
use primitives_rs::time::duration_from_clamped_secs_f64;

use crate::contract::constants as c;
use crate::db::{Tx, Write, run_bounded_write_transaction, run_bounded_write_transaction_or_stop};
use crate::error::ParanoidError;
use crate::installation::context::RuntimeContext;
use crate::installation::pending_grant::{PendingGrant, ReleaseOnAbandonment};
use crate::invalid_input::InvalidInputError;

use super::claim_token::WorkerClaimToken;
use super::constants::{
	MAX_CLAIM_BATCH, MAX_RETRY_BACKOFF, MAX_WORKER_CONCURRENCY, MIN_RETRY_BACKOFF,
};
use super::job_model::{ClaimReceipt, ClaimedJob, DeadLetterId, DeadLetterReason, OwnedJobUpdate};
use super::storage::{RetryConsumption, ReturnPendingFilter};
use super::validation::{is_error_msg_storable, validate_retry_schedule};
use super::worker::model::{JobFailure, RetryPolicy, RuntimeCancellationSignal};
use super::{TaskClaim, WorkerOwnerId};

pub(in crate::queue) struct OwnedRunningJobRetryPersistence<'a> {
	pub(in crate::queue) claimed_job: &'a ClaimedJob,
	pub(in crate::queue) new_retry_count: u32,
	pub(in crate::queue) retry_after: Duration,
	pub(in crate::queue) error_msg: &'a str,
}

pub(in crate::queue) struct OwnedRunningJobFailPersistence<'a> {
	pub(in crate::queue) claimed_job: &'a ClaimedJob,
	pub(in crate::queue) error_msg: &'a str,
	pub(in crate::queue) increment_retry_count: bool,
	pub(in crate::queue) reason: DeadLetterReason,
}

/// Only a pooled claim can transfer undelivered receipts to the runtime.
pub(in crate::queue) struct UndeliveredBatch {
	ctx: Arc<RuntimeContext>,
	receipts: Vec<ClaimReceipt>,
	database_operation_timeout: Option<Duration>,
}

impl UndeliveredBatch {
	pub(in crate::queue) fn arm(
		tx: &mut Tx<'_, Write>,
		ctx: &Arc<RuntimeContext>,
		jobs: &[ClaimedJob],
		database_operation_timeout: Option<Duration>,
	) -> PendingGrant<Self> {
		let work = ctx
			.lifecycle
			.enter_cleanup()
			.expect("the claim transaction holds a runtime guard");
		PendingGrant::arm(
			tx,
			work,
			Self {
				ctx: Arc::clone(ctx),
				receipts: jobs.iter().map(|job| job.receipt().clone()).collect(),
				database_operation_timeout,
			},
		)
	}
}

impl ReleaseOnAbandonment for UndeliveredBatch {
	async fn release_if_undelivered(&self) {
		let _ = return_available_owned_jobs_to_pending_batch(
			&self.ctx,
			&self.receipts,
			ReturnPendingFilter::Unstarted,
			self.database_operation_timeout,
		)
		.await;
	}
}

/// Batch-claims up to `claim_limit` due pending jobs in a single SQL statement and arms an
/// [`UndeliveredBatch`] guard in case `COMMIT` outcome is unknown or cancelled.
pub(in crate::queue) async fn claim_available_jobs_for_worker(
	ctx: &Arc<RuntimeContext>,
	registered_tasks: &[TaskClaim],
	claim_limit: u32,
	worker_owner_id: &WorkerOwnerId,
	timeout: Option<Duration>,
	shutdown: &RuntimeCancellationSignal,
) -> Result<Vec<ClaimedJob>, ParanoidError> {
	let effective_limit = claim_limit.min(MAX_CLAIM_BATCH);
	if registered_tasks.is_empty() || effective_limit == 0 {
		return Ok(Vec::new());
	}
	let mut tokens = Vec::with_capacity(effective_limit as usize);
	for _ in 0..effective_limit {
		tokens.push(WorkerClaimToken::generate()?);
	}
	let mut undelivered_claim = None;
	let result = run_bounded_write_transaction_or_stop(
		&ctx.app_pool,
		c::QUEUE_CLAIM_DUE_LABEL,
		timeout,
		async {
			shutdown.wait_until_cancellation_requested().await;
			Vec::new()
		},
		async |tx| {
			ctx.admit(tx).await?;
			let jobs = super::storage::write::claim_due(
				tx,
				ctx,
				registered_tasks,
				worker_owner_id,
				&tokens,
			)
			.await?;
			if !jobs.is_empty() {
				undelivered_claim = Some(UndeliveredBatch::arm(tx, ctx, &jobs, timeout));
			}
			Ok(jobs)
		},
	)
	.await;
	finish_claim_delivery(result, undelivered_claim)
}

/// There is no suspension between disarming and returning ownership. On an
/// uncertain commit the guard must still attempt capability-checked cleanup.
pub(in crate::queue) fn finish_claim_delivery(
	result: Result<Vec<ClaimedJob>, ParanoidError>,
	undelivered_claim: Option<PendingGrant<UndeliveredBatch>>,
) -> Result<Vec<ClaimedJob>, ParanoidError> {
	let commit_outcome_unknown = result
		.as_ref()
		.err()
		.is_some_and(ParanoidError::commit_outcome_is_unknown);
	if !commit_outcome_unknown && let Some(release) = undelivered_claim {
		release.disarm();
	}
	result
}

pub(in crate::queue) async fn mark_owned_running_job_started(
	ctx: &RuntimeContext,
	claimed_job: &ClaimedJob,
	timeout: Option<Duration>,
) -> Result<OwnedJobUpdate<()>, ParanoidError> {
	run_bounded_write_transaction(
		&ctx.app_pool,
		c::QUEUE_START_EXECUTION_LABEL,
		timeout,
		async |tx| {
			ctx.admit(tx).await?;
			super::storage::write::start_execution(tx, ctx, claimed_job).await
		},
	)
	.await
}

pub(in crate::queue) async fn touch_owned_running_job_execution_heartbeat(
	ctx: &RuntimeContext,
	claimed_job: &ClaimedJob,
	timeout: Option<Duration>,
) -> Result<(), ParanoidError> {
	run_bounded_write_transaction(
		&ctx.background_pool,
		c::QUEUE_HEARTBEAT_LABEL,
		timeout,
		async |tx| {
			ctx.admit(tx).await?;
			match super::storage::write::heartbeat(tx, ctx, claimed_job).await? {
				OwnedJobUpdate::Applied(()) => Ok(()),
				OwnedJobUpdate::NotRunning => Err(ParanoidError::claim_lost(
					"claimed queue job is no longer running",
				)),
			}
		},
	)
	.await
}

pub(in crate::queue) async fn schedule_owned_running_job_retry(
	ctx: &RuntimeContext,
	retry: OwnedRunningJobRetryPersistence<'_>,
	timeout: Option<Duration>,
) -> Result<OwnedJobUpdate<()>, ParanoidError> {
	let delay_micros = validate_retry_schedule(retry.retry_after, retry.error_msg)?;
	run_bounded_write_transaction(
		&ctx.app_pool,
		c::QUEUE_SCHEDULE_RETRY_LABEL,
		timeout,
		async |tx| {
			ctx.admit(tx).await?;
			super::storage::write::schedule_retry(
				tx,
				ctx,
				retry.claimed_job,
				retry.new_retry_count,
				delay_micros,
				retry.error_msg,
			)
			.await
		},
	)
	.await
}

pub(in crate::queue) async fn fail_or_dead_letter_owned_running_job(
	ctx: &RuntimeContext,
	persistence: OwnedRunningJobFailPersistence<'_>,
	timeout: Option<Duration>,
) -> Result<OwnedJobUpdate<Option<DeadLetterId>>, ParanoidError> {
	if !is_error_msg_storable(persistence.error_msg) {
		return Err(ParanoidError::invalid_input(
			"error_msg",
			"queue error message must not contain null bytes",
		));
	}
	let retry_consumption = if persistence.increment_retry_count {
		RetryConsumption::ConsumeAttempt
	} else {
		RetryConsumption::KeepCount
	};
	run_bounded_write_transaction(&ctx.app_pool, c::QUEUE_FAIL_LABEL, timeout, async |tx| {
		ctx.admit(tx).await?;
		super::storage::write::fail(
			tx,
			ctx,
			persistence.claimed_job,
			persistence.error_msg,
			retry_consumption,
			persistence.reason,
			None,
		)
		.await
	})
	.await
}

pub(in crate::queue) async fn return_owned_started_running_job_to_pending(
	ctx: &RuntimeContext,
	claimed_job: &ClaimedJob,
	timeout: Option<Duration>,
) -> Result<OwnedJobUpdate<()>, ParanoidError> {
	run_bounded_write_transaction(
		&ctx.background_pool,
		c::QUEUE_RETURN_PENDING_LABEL,
		timeout,
		async |tx| {
			ctx.admit(tx).await?;
			super::storage::write::return_pending(
				tx,
				ctx,
				claimed_job,
				ReturnPendingFilter::Started,
			)
			.await
		},
	)
	.await
}

pub(in crate::queue) async fn return_available_owned_jobs_to_pending_batch(
	ctx: &RuntimeContext,
	claimed_jobs: &[ClaimReceipt],
	filter: ReturnPendingFilter,
	timeout: Option<Duration>,
) -> Result<u64, ParanoidError> {
	if claimed_jobs.is_empty() {
		return Ok(0);
	}
	run_bounded_write_transaction(
		&ctx.background_pool,
		c::QUEUE_RETURN_PENDING_LABEL,
		timeout,
		async |tx| {
			ctx.admit(tx).await?;
			super::storage::write::return_claims_batch(tx, ctx, claimed_jobs, filter).await
		},
	)
	.await
}

pub(in crate::queue) fn resolve_queue_worker_concurrency(
	concurrency: u32,
) -> Result<u32, InvalidInputError> {
	if concurrency == 0 {
		return Err(InvalidInputError::new(
			"concurrency",
			"queue worker concurrency must be positive",
		));
	}
	if concurrency > MAX_WORKER_CONCURRENCY {
		return Err(InvalidInputError::new(
			"concurrency",
			format!(
				"queue worker concurrency is {concurrency}, maximum is {MAX_WORKER_CONCURRENCY}"
			),
		));
	}
	Ok(concurrency)
}

pub(in crate::queue) fn validate_queue_retry_policy(
	retry_policy: &RetryPolicy,
) -> Result<JitterFraction, InvalidInputError> {
	let jitter_fraction = match retry_policy {
		RetryPolicy::Fixed {
			jitter_fraction, ..
		}
		| RetryPolicy::Exponential {
			jitter_fraction, ..
		}
		| RetryPolicy::Custom {
			jitter_fraction, ..
		} => *jitter_fraction,
	};
	let fraction = JitterFraction::new(jitter_fraction).map_err(|error| {
		InvalidInputError::new("jitter_fraction", format!("queue retry {error}"))
	})?;

	match retry_policy {
		RetryPolicy::Fixed { delay, .. } => {
			if delay.is_zero() {
				return Err(InvalidInputError::new(
					"delay",
					"queue retry fixed delay must be positive",
				));
			}
			let jitter = SymmetricJitter {
				base: *delay,
				fraction,
				max: Duration::MAX,
			};
			if jitter.upper_bound() > MAX_RETRY_BACKOFF {
				return Err(InvalidInputError::new(
					"delay",
					format!(
						"queue retry fixed delay {delay:?} with jitter fraction {jitter_fraction} can exceed the maximum backoff {MAX_RETRY_BACKOFF:?}"
					),
				));
			}
		}
		RetryPolicy::Exponential {
			initial,
			multiplier,
			max,
			..
		} => {
			if !multiplier.is_finite() || *multiplier <= 1.0 {
				return Err(InvalidInputError::new(
					"multiplier",
					"queue retry exponential multiplier must be finite and greater than one",
				));
			}
			if initial.is_zero() {
				return Err(InvalidInputError::new(
					"initial",
					"queue retry initial backoff must be positive",
				));
			}
			validate_retry_max_backoff(*max)?;
			if initial > max {
				return Err(InvalidInputError::new(
					"initial",
					"queue retry initial backoff must not exceed the max backoff",
				));
			}
		}
		RetryPolicy::Custom { max, .. } => validate_retry_max_backoff(*max)?,
	}

	Ok(fraction)
}

fn validate_retry_max_backoff(max: Duration) -> Result<(), InvalidInputError> {
	if max.is_zero() {
		return Err(InvalidInputError::new(
			"max",
			"queue retry max backoff must be positive",
		));
	}
	if max < MIN_RETRY_BACKOFF {
		return Err(InvalidInputError::new(
			"max",
			format!("queue retry max backoff must be at least {MIN_RETRY_BACKOFF:?}"),
		));
	}
	if max > MAX_RETRY_BACKOFF {
		return Err(InvalidInputError::new(
			"max",
			format!("queue retry max backoff is {max:?}, maximum is {MAX_RETRY_BACKOFF:?}"),
		));
	}
	Ok(())
}

/// Computes the retry delay for attempt `retry_count` (`1` for the first retry).
///
/// Validates the policy as task registration does, before calling a custom
/// backoff function or requesting randomness.
pub fn compute_queue_retry_backoff(
	retry_policy: &RetryPolicy,
	retry_count: u32,
	error: &JobFailure,
) -> Result<Duration, ParanoidError> {
	let fraction = validate_queue_retry_policy(retry_policy)?;
	let (base, max) = match retry_policy {
		RetryPolicy::Fixed { delay, .. } => (*delay, MAX_RETRY_BACKOFF),
		RetryPolicy::Custom {
			backoff_fn, max, ..
		} => (
			backoff_fn(retry_count, error).clamp(MIN_RETRY_BACKOFF, *max),
			*max,
		),
		RetryPolicy::Exponential {
			initial,
			multiplier,
			max,
			..
		} => {
			let base = if retry_count <= 1 || initial == max {
				*initial
			} else {
				let secs = initial.as_secs_f64() * multiplier.powf(f64::from(retry_count - 1));
				duration_from_clamped_secs_f64(secs, *max)
			};
			(base, *max)
		}
	};
	let jitter = SymmetricJitter {
		base,
		fraction,
		max,
	};
	if jitter.upper_bound() <= MIN_RETRY_BACKOFF {
		return Ok(MIN_RETRY_BACKOFF);
	}
	let delay = jitter_duration_symmetric(jitter).map_err(|error| {
		ParanoidError::internal_with_source("queue retry jitter randomness failed", error)
	})?;
	Ok(delay.max(MIN_RETRY_BACKOFF))
}
