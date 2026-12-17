//! Dedicated typed V2 PostgreSQL storage engine for Queue (`paranoid_queue_jobs` and
//! `paranoid_counters` pause flags).

pub(in crate::queue) mod maintenance;
pub(in crate::queue) mod read;
pub(in crate::queue) mod write;

use crate::installation::mode::RuntimeMode;

use crate::db::PgRow;

use crate::contract::constants as c;
use crate::db::bytea::Bytea;
use crate::db::{DatabaseError, Tx, Write};
use crate::error::ParanoidError;
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::check_row_format_version;

use super::claim_token::WorkerClaimToken;
use super::handle::PgQueuePauseTarget;
use super::job_model::{
	ClaimReceipt, ClaimedJob, DeadLetterId, DeadLetterJob, DeadLetterReason, Job, JobId,
	JobLifecycle, JobStatus, StoredJobLifecycleFields,
};
use super::names::{DedupeKey, TaskName, WorkerOwnerId};
use super::task_def::JobTimeoutColumns;
use super::{
	JobPayload, JobPriority, JobTimeout, QueueDeadLetterPolicy, TaskClaim, V1QueueRecovery,
};
use crate::records::state_schema::StateRepresentationFormat;

// Bound fresh-snapshot retries for invisible dedupe winners and job moves.
const MAX_QUEUE_CHANGE_ATTEMPTS: usize = 8;

struct QueueChangeRetries(std::ops::Range<usize>);
impl QueueChangeRetries {
	fn after_first_attempt() -> Self {
		Self(1..MAX_QUEUE_CHANGE_ATTEMPTS)
	}
	fn consume(&mut self) -> Result<(), ParanoidError> {
		self.0.next().map(|_| ()).ok_or_else(|| {
			ParanoidError::conflict("concurrent queue operations exhausted retry attempts")
		})
	}
}

/// Filter on `execution_started_at` when returning a running claim to pending.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReturnPendingFilter {
	/// Return regardless of whether handler execution started.
	Any,
	/// Return only if handler execution has not started (`execution_started_at IS NULL`).
	Unstarted,
	/// Return only if handler execution has started (`execution_started_at IS NOT NULL`).
	Started,
}

impl ReturnPendingFilter {
	pub(crate) fn accepts(self, started: bool) -> bool {
		match self {
			Self::Any => true,
			Self::Unstarted => !started,
			Self::Started => started,
		}
	}
}

/// Whether a terminal failure consumes one retry attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::queue) enum RetryConsumption {
	/// Keep `retry_count` unchanged (for example, permanent handler errors or already-exhausted jobs).
	KeepCount,
	/// Increment `retry_count` by 1.
	ConsumeAttempt,
}

/// Encodes a [`PgQueuePauseTarget`] into its pause counter string.
pub(crate) fn pause_scope_key(target: &PgQueuePauseTarget) -> String {
	match target {
		PgQueuePauseTarget::Queue => c::QUEUE_PAUSE_GLOBAL_SCOPE_KEY.to_owned(),
		PgQueuePauseTarget::Task(task) => task_pause_scope_key(task),
	}
}

/// Encodes a [`TaskName`] into its per-task pause counter string.
pub(crate) fn task_pause_scope_key(task: &TaskName) -> String {
	format!("{}{}", c::QUEUE_PAUSE_TASK_SCOPE_PREFIX, task.as_str())
}

/// Lazily migrates a single legacy v1 queue job into V2 tables when `mode == V2Migrating`.
pub(in crate::queue) async fn maybe_lazy_migrate_job(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	job_id: JobId,
) -> Result<(), ParanoidError> {
	if tx.storage_mode() == RuntimeMode::V2Migrating {
		crate::upgrade::from_v1::queue::lazy_migrate_queue_job(tx, ctx, job_id.into_bytes())
			.await?;
	}
	Ok(())
}

/// Lazily migrates a batch of legacy v1 queue jobs into V2 tables when `mode == V2Migrating`.
pub(in crate::queue) async fn maybe_lazy_migrate_jobs(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	claims: &[ClaimReceipt],
) -> Result<(), ParanoidError> {
	if tx.storage_mode() == RuntimeMode::V2Migrating {
		let mut ids: Vec<_> = claims.iter().map(ClaimReceipt::job_id).collect();
		ids.sort_unstable();
		for id in ids {
			crate::upgrade::from_v1::queue::lazy_migrate_queue_job(tx, ctx, id.into_bytes())
				.await?;
		}
	}
	Ok(())
}

/// Maps a v1 owned-job update outcome into `Some(OwnedJobUpdate)` or `None` on cutover.
pub(in crate::queue) fn map_v1_owned_update(
	outcome: crate::upgrade::from_v1::queue::V1OwnedUpdateOutcome,
) -> Option<crate::queue::job_model::OwnedJobUpdate<()>> {
	match outcome {
		crate::upgrade::from_v1::queue::V1OwnedUpdateOutcome::Applied => {
			Some(crate::queue::job_model::OwnedJobUpdate::Applied(()))
		}
		crate::upgrade::from_v1::queue::V1OwnedUpdateOutcome::NotRunning => {
			Some(crate::queue::job_model::OwnedJobUpdate::NotRunning)
		}
		crate::upgrade::from_v1::queue::V1OwnedUpdateOutcome::Cutover => None,
	}
}

/// Maps a v1 job change outcome into `Some(PgJobChangeResult)` or `None` on cutover.
pub(in crate::queue) fn map_v1_job_change(
	outcome: crate::upgrade::from_v1::queue::V1JobChangeOutcome,
) -> Result<Option<crate::queue::handle::PgJobChangeResult>, ParanoidError> {
	match outcome {
		crate::upgrade::from_v1::queue::V1JobChangeOutcome::Changed => {
			Ok(Some(crate::queue::handle::PgJobChangeResult::Changed))
		}
		crate::upgrade::from_v1::queue::V1JobChangeOutcome::NotFound => {
			Ok(Some(crate::queue::handle::PgJobChangeResult::NotFound))
		}
		crate::upgrade::from_v1::queue::V1JobChangeOutcome::StatusMismatch(status_code) => {
			let actual = JobStatus::from_code(status_code).ok_or_else(|| {
				ParanoidError::invalid_state(format!(
					"stored v1 job status code {status_code} is invalid"
				))
			})?;
			Ok(Some(
				crate::queue::handle::PgJobChangeResult::StatusMismatch { actual },
			))
		}
		crate::upgrade::from_v1::queue::V1JobChangeOutcome::DedupeKeyHeld => {
			Err(ParanoidError::dedupe_key_held(false))
		}
		crate::upgrade::from_v1::queue::V1JobChangeOutcome::Cutover => Ok(None),
	}
}

/// Lazily migrates the relevant legacy v1 queue pauses into `paranoid_counters` (`COUNTER_DOMAIN_QUEUE_PAUSE`) when `mode == V2Migrating`.
pub(in crate::queue) async fn maybe_lazy_migrate_pauses<'a>(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	targets: impl IntoIterator<Item = Option<&'a str>>,
) -> Result<(), ParanoidError> {
	if tx.storage_mode() == RuntimeMode::V2Migrating {
		crate::upgrade::from_v1::queue::lazy_migrate_queue_pauses(tx, ctx, targets).await?;
	}
	Ok(())
}

/// Legacy and native deduplication scope a key to the task that owns it.
pub(crate) struct ActiveDedupe<'a> {
	pub(crate) task_name: &'a str,
	pub(crate) dedupe_key: &'a str,
}

/// Lazily migrates an active deduplication owner during `V2Migrating`.
pub(in crate::queue) async fn maybe_lazy_migrate_active_dedupe(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	owner: ActiveDedupe<'_>,
) -> Result<(), ParanoidError> {
	if tx.storage_mode() == RuntimeMode::V2Migrating {
		crate::upgrade::from_v1::queue::lazy_migrate_active_dedupe_job(tx, ctx, owner).await?;
	}
	Ok(())
}

/// Lazily migrates up to `limit` due pending jobs for `task_names` during `V2Migrating`.
pub(in crate::queue) async fn maybe_lazy_migrate_due_jobs(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	tasks: &[TaskClaim],
	pause_scope_keys: &[String],
	limit: usize,
) -> Result<(), ParanoidError> {
	if tx.storage_mode() == RuntimeMode::V2Migrating {
		let names: Vec<&TaskName> = tasks
			.iter()
			.filter(|task| task.reads_v1())
			.map(|task| &task.name)
			.collect();
		let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
		crate::upgrade::from_v1::queue::lazy_migrate_due_queue_jobs(
			tx,
			ctx,
			&names,
			pause_scope_keys,
			limit_i64,
		)
		.await?;
	}
	Ok(())
}

/// Lazily migrates up to `limit` stale running jobs during `V2Migrating`.
pub(in crate::queue) async fn maybe_lazy_migrate_stale_running(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	limit: u32,
) -> Result<(), ParanoidError> {
	if tx.storage_mode() == RuntimeMode::V2Migrating {
		crate::upgrade::from_v1::queue::lazy_migrate_stale_running_jobs(
			tx,
			ctx,
			tx.v1_queue_recovery().stale_threshold_micros(),
			i64::from(limit),
		)
		.await?;
	}
	Ok(())
}

/// Lazily migrates one dead letter (and any active dedupe conflict for its key) during `V2Migrating`.
pub(in crate::queue) async fn maybe_lazy_migrate_dead_letter(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	dead_letter_id: DeadLetterId,
) -> Result<(), ParanoidError> {
	if tx.storage_mode() == RuntimeMode::V2Migrating {
		crate::upgrade::from_v1::queue::lazy_migrate_dead_letter(
			tx,
			ctx,
			dead_letter_id.into_bytes(),
		)
		.await?;
	}
	Ok(())
}

/// Converts a decoded `0.0.1-pre.14` job + payload JSON into a public [`Job`].
pub(in crate::queue) fn v1_job_to_public(
	job: crate::upgrade::from_v1::codec::DecodedV1Job,
	payload_json: String,
	recovery: V1QueueRecovery,
) -> Result<Job, ParanoidError> {
	let id = decode_sortable_id(job.id.to_vec(), "v1 job id")?;
	let task_name = TaskName::new(job.task_name)
		.map_err(|_| ParanoidError::invalid_state("stored v1 task_name is invalid"))?;
	let dedupe_key = job
		.dedupe_key
		.map(|text| {
			DedupeKey::new(text)
				.map_err(|_| ParanoidError::invalid_state("stored v1 dedupe_key is invalid"))
		})
		.transpose()?;
	let retry_count = decode_non_negative_u32(job.retry_count, "v1 retry_count")?;
	let max_retries = decode_non_negative_u32(job.max_retries, "v1 max_retries")?;
	let timeout = JobTimeout::from_columns(JobTimeoutColumns {
		kind: job.timeout_kind,
		micros: job.timeout_micros,
	})
	.ok_or_else(|| {
		ParanoidError::invalid_state(format!(
			"stored v1 timeout ({}, {:?}) is invalid",
			job.timeout_kind, job.timeout_micros
		))
	})?;
	let lifecycle = job.lifecycle.into_public(recovery.stale_threshold());
	Ok(Job {
		id,
		task_name,
		payload: JobPayload::from_v1(payload_json),
		dead_letters: recovery.dead_letters(),
		priority: JobPriority::Normal,
		lifecycle,
		run_at_or_after_unix_micros: job.run_at_or_after,
		last_error_msg: job.last_error,
		retry_count,
		max_retries,
		timeout,
		dedupe_key,
		created_at_unix_micros: job.created_at,
		updated_at_unix_micros: job.updated_at,
	})
}

/// Converts a claimed `0.0.1-pre.14` running job + payload JSON into a [`ClaimedJob`].
pub(in crate::queue) fn v1_job_to_claimed(
	job: crate::upgrade::from_v1::codec::DecodedV1Job,
	payload_json: String,
	recovery: V1QueueRecovery,
) -> Result<ClaimedJob, ParanoidError> {
	let claim_token_bytes =
		job.lifecycle.claim_token().copied().ok_or_else(|| {
			ParanoidError::invalid_state("claimed v1 running job lacks claim_token")
		})?;
	let claim_token = WorkerClaimToken::from_persisted_bytes(claim_token_bytes);
	let public_job = v1_job_to_public(job, payload_json, recovery)?;
	let worker_owner_id = match &public_job.lifecycle {
		JobLifecycle::Running {
			worker_owner_id, ..
		} => worker_owner_id.clone(),
		_ => {
			return Err(ParanoidError::invalid_state(
				"claimed v1 job is not in Running lifecycle state",
			));
		}
	};
	Ok(ClaimedJob::new(public_job, worker_owner_id, claim_token))
}

/// Converts a decoded `0.0.1-pre.14` dead letter into a public [`DeadLetterJob`].
pub(in crate::queue) fn v1_dead_letter_to_public(
	dead_letter: crate::upgrade::from_v1::codec::DecodedV1DeadLetter,
	recovery: V1QueueRecovery,
) -> Result<DeadLetterJob, ParanoidError> {
	let id: DeadLetterId = decode_sortable_id(dead_letter.id.to_vec(), "v1 dead-letter id")?;
	let original_job_id = decode_sortable_id(
		dead_letter.original_job_id.to_vec(),
		"v1 dead-letter original_job_id",
	)?;
	let task_name = TaskName::new(dead_letter.task_name)
		.map_err(|_| ParanoidError::invalid_state("stored v1 dead-letter task_name is invalid"))?;
	let dedupe_key = dead_letter
		.dedupe_key
		.map(|text| {
			DedupeKey::new(text).map_err(|_| {
				ParanoidError::invalid_state("stored v1 dead-letter dedupe_key is invalid")
			})
		})
		.transpose()?;
	let retry_count =
		decode_non_negative_u32(dead_letter.retry_count, "v1 dead-letter retry_count")?;
	let max_retries =
		decode_non_negative_u32(dead_letter.max_retries, "v1 dead-letter max_retries")?;
	let timeout = JobTimeout::from_columns(JobTimeoutColumns {
		kind: dead_letter.timeout_kind,
		micros: dead_letter.timeout_micros,
	})
	.ok_or_else(|| {
		ParanoidError::invalid_state(format!(
			"stored v1 dead-letter timeout ({}, {:?}) is invalid",
			dead_letter.timeout_kind, dead_letter.timeout_micros
		))
	})?;
	let reason = DeadLetterReason::from_code(dead_letter.reason_code).ok_or_else(|| {
		ParanoidError::invalid_state(format!(
			"stored v1 dead-letter reason code {} is invalid",
			dead_letter.reason_code
		))
	})?;
	Ok(DeadLetterJob {
		id,
		original_job_id,
		task_name,
		payload: JobPayload::from_v1(dead_letter.payload_json),
		dead_letters: recovery.dead_letters(),
		priority: JobPriority::Normal,
		last_error_msg: dead_letter.last_error.unwrap_or_default(),
		retry_count,
		max_retries,
		timeout,
		dedupe_key,
		reason,
		dead_lettered_at_unix_micros: dead_letter.dead_lettered_at,
		created_at_unix_micros: dead_letter.created_at,
	})
}

pub(in crate::queue) fn col<T>(
	row: &PgRow,
	index: usize,
	label: &'static str,
	statement: &str,
) -> Result<T, ParanoidError>
where
	T: postgres_types::FromSqlOwned,
{
	row.try_get(index).map_err(|error| {
		ParanoidError::database(DatabaseError::for_statement(label, statement, error))
	})
}

pub(in crate::queue) fn decode_sortable_id(
	bytes: Vec<u8>,
	field: &'static str,
) -> Result<JobId, ParanoidError> {
	JobId::from_bytes(&bytes)
		.map_err(|_| ParanoidError::invalid_state(format!("stored {field} is not 16 bytes")))
}

pub(in crate::queue) fn decode_non_negative_u32(
	value: i32,
	field: &'static str,
) -> Result<u32, ParanoidError> {
	u32::try_from(value)
		.map_err(|_| ParanoidError::invalid_state(format!("stored {field} ({value}) is negative")))
}

fn decode_payload(
	row: &PgRow,
	offset: usize,
	bytes: Vec<u8>,
	label: &'static str,
	statement: &str,
) -> Result<(JobPayload, JobPriority, QueueDeadLetterPolicy), ParanoidError> {
	let schema_identifier = col::<String>(row, offset, label, statement)?;
	let version = col::<i32>(row, offset + 1, label, statement)?;
	if version <= 0
		|| schema_identifier.is_empty()
		|| schema_identifier.len() > super::MAX_SCHEMA_IDENTIFIER_LEN
	{
		return Err(ParanoidError::invalid_state(
			"stored queue schema identity is invalid",
		));
	}
	let format = match col::<i16>(row, offset + 2, label, statement)? {
		c::STATE_FORMAT_JSON => {
			std::str::from_utf8(&bytes)
				.map_err(|_| ParanoidError::invalid_state("stored JSON payload is not UTF-8"))?;
			StateRepresentationFormat::Json
		}
		c::STATE_FORMAT_BYTES => StateRepresentationFormat::Bytes,
		_ => {
			return Err(ParanoidError::invalid_state(
				"unknown stored queue payload format",
			));
		}
	};
	let priority = JobPriority::from_code(col(row, offset + 3, label, statement)?)
		.ok_or_else(|| ParanoidError::invalid_state("unknown stored job priority"))?;
	let policy = QueueDeadLetterPolicy::from_code(col(row, offset + 4, label, statement)?)
		.ok_or_else(|| ParanoidError::invalid_state("unknown stored terminal failure policy"))?;
	Ok((
		JobPayload {
			schema_identifier,
			schema_version: version.cast_unsigned(),
			format,
			bytes,
		},
		priority,
		policy,
	))
}

pub(in crate::queue) fn decode_job_row(
	row: &PgRow,
	offset: usize,
	label: &'static str,
	statement: &str,
) -> Result<Job, ParanoidError> {
	let format_version: i16 = col(row, offset + 1, label, statement)?;
	check_row_format_version(format_version)?;

	let Bytea(id_bytes): Bytea = col(row, offset, label, statement)?;
	let id = decode_sortable_id(id_bytes, "job id")?;
	let task_name_raw: String = col(row, offset + 2, label, statement)?;
	let task_name = TaskName::new(task_name_raw)
		.map_err(|_| ParanoidError::invalid_state("stored task_name is invalid"))?;
	let status_code: i16 = col(row, offset + 3, label, statement)?;
	let status = JobStatus::from_code(status_code).ok_or_else(|| {
		ParanoidError::invalid_state(format!("stored job status code {status_code} is invalid"))
	})?;
	let Bytea(payload_bytes): Bytea = col(row, offset + 4, label, statement)?;
	let (payload, priority, dead_letters) =
		decode_payload(row, offset + 19, payload_bytes, label, statement)?;
	let dedupe_key_raw: Option<String> = col(row, offset + 5, label, statement)?;
	let dedupe_key = dedupe_key_raw
		.map(|text| {
			DedupeKey::new(text)
				.map_err(|_| ParanoidError::invalid_state("stored dedupe_key is invalid"))
		})
		.transpose()?;
	let run_at_or_after_unix_micros: i64 = col(row, offset + 6, label, statement)?;
	let retry_count =
		decode_non_negative_u32(col(row, offset + 7, label, statement)?, "retry_count")?;
	let max_retries =
		decode_non_negative_u32(col(row, offset + 8, label, statement)?, "max_retries")?;
	let timeout_kind: i16 = col(row, offset + 9, label, statement)?;
	let timeout_micros: Option<i64> = col(row, offset + 10, label, statement)?;
	let timeout = JobTimeout::from_columns(JobTimeoutColumns {
		kind: timeout_kind,
		micros: timeout_micros,
	})
	.ok_or_else(|| {
		ParanoidError::invalid_state(format!(
			"stored timeout ({timeout_kind}, {timeout_micros:?}) is invalid"
		))
	})?;
	let worker_owner_raw: Option<String> = col(row, offset + 11, label, statement)?;
	let worker_owner_id = worker_owner_raw
		.map(|text| {
			WorkerOwnerId::from_validated_text(text)
				.map_err(|_| ParanoidError::invalid_state("stored worker_owner_id is invalid"))
		})
		.transpose()?;
	let claimed_at: Option<i64> = col(row, offset + 12, label, statement)?;
	let started_at: Option<i64> = col(row, offset + 13, label, statement)?;
	let heartbeat_at: Option<i64> = col(row, offset + 14, label, statement)?;
	let finished_at: Option<i64> = col(row, offset + 15, label, statement)?;
	let last_error_msg: Option<String> = col(row, offset + 16, label, statement)?;
	let created_at_unix_micros: i64 = col(row, offset + 17, label, statement)?;
	let updated_at_unix_micros: i64 = col(row, offset + 18, label, statement)?;

	let lifecycle = JobLifecycle::from_stored_fields(
		StoredJobLifecycleFields {
			status,
			worker_owner_id,
			claimed_at,
			started_at,
			heartbeat_at,
			finished_at,
		},
		col(row, offset + 24, label, statement)?,
	)
	.ok_or_else(|| {
		ParanoidError::invalid_state("stored job lifecycle columns do not match status")
	})?;

	Ok(Job {
		id,
		task_name,
		payload,
		priority,
		dead_letters,
		lifecycle,
		run_at_or_after_unix_micros,
		last_error_msg,
		retry_count,
		max_retries,
		timeout,
		dedupe_key,
		created_at_unix_micros,
		updated_at_unix_micros,
	})
}

/// Pair the claimed row with its private capability by the returned 1-based ordinal.
pub(in crate::queue) fn decode_claimed_job_row(
	row: &PgRow,
	offset: usize,
	tokens: &[WorkerClaimToken],
	label: &'static str,
	statement: &str,
) -> Result<ClaimedJob, ParanoidError> {
	let job = decode_job_row(row, offset, label, statement)?;
	let token_ordinality: Option<i64> = col(row, offset + 25, label, statement)?;
	let ordinality = token_ordinality.ok_or_else(|| {
		ParanoidError::invalid_state("claimed running job lacks token ordinality")
	})?;
	let token_index = ordinality
		.checked_sub(1)
		.and_then(|index| usize::try_from(index).ok())
		.ok_or_else(|| {
			ParanoidError::invalid_state("claimed running job token ordinality is out of range")
		})?;
	let claim_token = tokens
		.get(token_index)
		.ok_or_else(|| {
			ParanoidError::invalid_state("claimed running job token ordinality exceeds batch size")
		})?
		.clone();
	let worker_owner_id = match &job.lifecycle {
		JobLifecycle::Running {
			worker_owner_id, ..
		} => worker_owner_id.clone(),
		_ => {
			return Err(ParanoidError::invalid_state(
				"claimed job row is not in Running lifecycle state",
			));
		}
	};
	Ok(ClaimedJob::new(job, worker_owner_id, claim_token))
}

pub(in crate::queue) fn decode_dead_letter_row(
	row: &PgRow,
	label: &'static str,
	statement: &str,
) -> Result<DeadLetterJob, ParanoidError> {
	let format_version: i16 = col(row, 1, label, statement)?;
	check_row_format_version(format_version)?;

	let Bytea(id_bytes): Bytea = col(row, 0, label, statement)?;
	let id: DeadLetterId = decode_sortable_id(id_bytes, "dead-letter id")?;
	let original_job_id_bytes = col::<Option<Bytea>>(row, 2, label, statement)?
		.ok_or_else(|| ParanoidError::invalid_state("stored dead-letter lacks original_job_id"))?
		.0;
	let original_job_id = decode_sortable_id(original_job_id_bytes, "dead-letter original_job_id")?;
	let task_name_raw: String = col(row, 3, label, statement)?;
	let task_name = TaskName::new(task_name_raw)
		.map_err(|_| ParanoidError::invalid_state("stored dead-letter task_name is invalid"))?;
	let Bytea(payload_bytes): Bytea = col(row, 4, label, statement)?;
	let (payload, priority, dead_letters) =
		decode_payload(row, 14, payload_bytes, label, statement)?;
	let dedupe_key_raw: Option<String> = col(row, 5, label, statement)?;
	let dedupe_key = dedupe_key_raw
		.map(|text| {
			DedupeKey::new(text).map_err(|_| {
				ParanoidError::invalid_state("stored dead-letter dedupe_key is invalid")
			})
		})
		.transpose()?;
	let retry_count = decode_non_negative_u32(col(row, 6, label, statement)?, "retry_count")?;
	let max_retries = decode_non_negative_u32(col(row, 7, label, statement)?, "max_retries")?;
	let timeout_kind: i16 = col(row, 8, label, statement)?;
	let timeout_micros: Option<i64> = col(row, 9, label, statement)?;
	let timeout = JobTimeout::from_columns(JobTimeoutColumns {
		kind: timeout_kind,
		micros: timeout_micros,
	})
	.ok_or_else(|| {
		ParanoidError::invalid_state(format!(
			"stored dead-letter timeout ({timeout_kind}, {timeout_micros:?}) is invalid"
		))
	})?;
	let last_error_msg: Option<String> = col(row, 10, label, statement)?;
	let reason_code = col::<Option<i16>>(row, 11, label, statement)?
		.ok_or_else(|| ParanoidError::invalid_state("stored dead-letter lacks reason code"))?;
	let reason = DeadLetterReason::from_code(reason_code).ok_or_else(|| {
		ParanoidError::invalid_state(format!(
			"stored dead-letter reason code {reason_code} is invalid"
		))
	})?;
	let dead_lettered_at_unix_micros = col::<Option<i64>>(row, 12, label, statement)?
		.ok_or_else(|| ParanoidError::invalid_state("stored dead-letter lacks finished_at"))?;
	let created_at_unix_micros: i64 = col(row, 13, label, statement)?;

	Ok(DeadLetterJob {
		id,
		original_job_id,
		task_name,
		payload,
		priority,
		dead_letters,
		last_error_msg: last_error_msg.unwrap_or_default(),
		retry_count,
		max_retries,
		timeout,
		dedupe_key,
		reason,
		dead_lettered_at_unix_micros,
		created_at_unix_micros,
	})
}
