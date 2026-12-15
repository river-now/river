//! Validation of [`PgWorkerConfig`](crate::queue::PgWorkerConfig) against installation recovery
//! settings.

use std::time::Duration;

use primitives_rs::time::Deadline;

use crate::fleet::PgAcquireRetryInterval;
use crate::installation::QueueRecoveryPolicy;
use crate::invalid_input::InvalidInputError;

use super::model::{ValidatedWorkerCleanup, ValidatedWorkerConfig, ValidatedWorkerReclaim};
use crate::queue::constants::{MAX_CLAIM_BATCH, MAX_WORKER_DATABASE_OPERATION_TIMEOUT};
use crate::queue::handle::{PgWorkerCleanup, PgWorkerConfig};
use crate::queue::runtime_helpers::resolve_queue_worker_concurrency;

fn local_wait(field: &'static str, duration: Duration) -> Result<Duration, InvalidInputError> {
	Deadline::new_after(duration).map_err(|_| {
		InvalidInputError::new(
			field,
			format!("queue worker {field} exceeds the local monotonic clock domain"),
		)
	})?;
	Ok(duration)
}

fn positive_local_wait(
	field: &'static str,
	duration: Duration,
) -> Result<Duration, InvalidInputError> {
	if duration.is_zero() {
		return Err(InvalidInputError::new(
			field,
			format!("queue worker {field} must be positive"),
		));
	}
	local_wait(field, duration)
}

impl ValidatedWorkerConfig {
	/// Validates `config` and combines it with the installation's recorded `recovery` policy.
	pub(in crate::queue) fn from_pg_config(
		config: &PgWorkerConfig,
		recovery: QueueRecoveryPolicy,
	) -> Result<Self, InvalidInputError> {
		let poll_interval = positive_local_wait("poll_interval", config.poll_interval)?;
		let startup_jitter_max_delay =
			local_wait("startup_jitter_max_delay", config.startup_jitter_max_delay)?;
		let concurrency = resolve_queue_worker_concurrency(config.concurrency)?;
		let claim_batch_size = match config.claim_batch_size {
			Some(limit) => {
				if limit.get() > MAX_CLAIM_BATCH {
					return Err(InvalidInputError::new(
						"claim_batch_size",
						format!(
							"queue worker claim batch size is {}, maximum is {MAX_CLAIM_BATCH}",
							limit.get()
						),
					));
				}
				limit.get()
			}
			None => concurrency.min(MAX_CLAIM_BATCH),
		};
		let stale_threshold = positive_local_wait("stale_threshold", recovery.stale_threshold())?;
		let execution_heartbeat_interval = positive_local_wait(
			"execution_heartbeat_interval",
			config.execution_heartbeat_interval,
		)?;
		if execution_heartbeat_interval >= stale_threshold {
			return Err(InvalidInputError::new(
				"execution_heartbeat_interval",
				"queue worker execution heartbeat interval must be less than the stale threshold",
			));
		}
		let shutdown_grace_period =
			local_wait("shutdown_grace_period", config.shutdown_grace_period)?;
		let database_operation_timeout = match config.database_operation_timeout {
			Some(timeout) => {
				if timeout > MAX_WORKER_DATABASE_OPERATION_TIMEOUT {
					return Err(InvalidInputError::new(
						"database_operation_timeout",
						format!(
							"queue worker database operation timeout is {timeout:?}, maximum is {MAX_WORKER_DATABASE_OPERATION_TIMEOUT:?}"
						),
					));
				}
				Some(positive_local_wait("database_operation_timeout", timeout)?)
			}
			None => None,
		};
		let claim_error_min_backoff =
			positive_local_wait("claim_error_min_backoff", config.claim_error_min_backoff)?;
		let claim_error_max_backoff =
			local_wait("claim_error_max_backoff", config.claim_error_max_backoff)?;
		if claim_error_max_backoff < claim_error_min_backoff {
			return Err(InvalidInputError::new(
				"claim_error_max_backoff",
				"queue worker claim error maximum backoff must be at least the claim error minimum backoff",
			));
		}

		let reclaim = match config.reclaim {
			Some(reclaim) => {
				let interval = positive_local_wait("reclaim.interval", reclaim.interval)?;
				Some(ValidatedWorkerReclaim {
					interval,
					batch_size: reclaim.batch_size.get(),
				})
			}
			None => None,
		};

		let cleanup = match config.cleanup {
			PgWorkerCleanup::Disabled => None,
			PgWorkerCleanup::Periodic(cleanup) => {
				local_wait(
					"cleanup.lease_duration",
					cleanup.lease_duration.as_duration(),
				)?;
				let interval = PgAcquireRetryInterval::new(cleanup.interval).map_err(|error| {
					InvalidInputError::new(
						"cleanup.interval",
						format!("queue worker cleanup {error}"),
					)
				})?;
				Some(ValidatedWorkerCleanup {
					interval,
					pass: cleanup.options.validated()?,
					delay_between_passes: local_wait(
						"cleanup.delay_between_passes",
						cleanup.delay_between_passes,
					)?,
					lease_duration: cleanup.lease_duration,
				})
			}
		};

		Ok(Self {
			poll_interval,
			startup_jitter_max_delay,
			concurrency,
			claim_batch_size,
			stale_threshold,
			execution_heartbeat_interval,
			shutdown_grace_period,
			database_operation_timeout,
			claim_error_min_backoff,
			claim_error_max_backoff,
			reclaim,
			cleanup,
		})
	}
}
