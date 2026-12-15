//! Operator and maintenance SQL statements for Queue tables (`paranoid_queue_jobs` and
//! `paranoid_counters` pause flags).

use crate::contract::constants as c;
use crate::db::audited_sql::{PgClockMicrosSql, PgStatementMicrosSql};
use crate::db::{AuditedSql, Tx, Write, owned_portable_query};
use crate::error::ParanoidError;
use crate::installation::QueueDeadLetterPolicy;
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::PgLayout;
use crate::installation::mode::RuntimeMode;

use super::{
	col, map_v1_job_change, maybe_lazy_migrate_active_dedupe, maybe_lazy_migrate_dead_letter,
	maybe_lazy_migrate_job, maybe_lazy_migrate_pauses, maybe_lazy_migrate_stale_running,
	pause_scope_key,
};
use crate::queue::constants::MAX_RECLAIM_BATCH;
use crate::queue::handle::{
	PauseChange, PgDeleteDeadLetterResult, PgJobChangeResult, PgQueueCleanupResult, PgQueuePause,
	PgQueuePauseTarget, PgRequeueDeadLetterResult, QueueCleanupPass,
};
use crate::queue::job_model::{DeadLetterId, JobId, JobRunAtOrAfter, JobStatus};

/// Deletes a pending job by ID in one SQL statement, failing closed on unsupported `format_version`.
pub(in crate::queue) async fn cancel_pending_job(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	job_id: JobId,
) -> Result<PgJobChangeResult, ParanoidError> {
	if let Some(outcome) = map_v1_job_change(
		crate::upgrade::from_v1::queue::cancel_pending_job_in_v1(tx, ctx, job_id.into_bytes())
			.await?,
	)? {
		return Ok(outcome);
	}
	maybe_lazy_migrate_job(tx, ctx, job_id).await?;

	let sql = cancel_pending_job_sql(&ctx.layout);
	let row = tx
		.fetch_optional(
			c::QUEUE_CANCEL_PENDING_LABEL,
			owned_portable_query(&sql).bind_validated(job_id.as_bytes().as_slice()),
		)
		.await
		.map_err(ParanoidError::from)?;

	let Some(row) = row else {
		return Ok(PgJobChangeResult::NotFound);
	};
	let format_version: i16 = col(&row, 0, c::QUEUE_CANCEL_PENDING_LABEL, sql.as_str())?;
	check_row_format_version(format_version)?;
	let deleted: bool = col(&row, 2, c::QUEUE_CANCEL_PENDING_LABEL, sql.as_str())?;
	if deleted {
		return Ok(PgJobChangeResult::Changed);
	}
	let status_code: i16 = col(&row, 1, c::QUEUE_CANCEL_PENDING_LABEL, sql.as_str())?;
	let actual = JobStatus::from_code(status_code).ok_or_else(|| {
		ParanoidError::invalid_state(format!("stored job status code {status_code} is invalid"))
	})?;
	Ok(PgJobChangeResult::StatusMismatch { actual })
}

/// Resets a failed job back to pending in one SQL statement, handling active-dedupe conflicts
/// without poisoning the transaction in the common case.
pub(in crate::queue) async fn retry_failed_job(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	job_id: JobId,
	run_at_or_after: Option<JobRunAtOrAfter>,
) -> Result<PgJobChangeResult, ParanoidError> {
	if let Some(outcome) = map_v1_job_change(
		crate::upgrade::from_v1::queue::retry_failed_job_in_v1(
			tx,
			ctx,
			job_id.into_bytes(),
			run_at_or_after.map(|at| at.as_unix_micros()),
		)
		.await?,
	)? {
		return Ok(outcome);
	}
	maybe_lazy_migrate_job(tx, ctx, job_id).await?;
	maybe_lazy_migrate_job_dedupe(
		tx,
		ctx,
		job_id.as_bytes(),
		false,
		c::QUEUE_RETRY_FAILED_LABEL,
	)
	.await?;

	let sql = retry_failed_job_sql(&ctx.layout);
	let row = tx
		.fetch_optional(
			c::QUEUE_RETRY_FAILED_LABEL,
			owned_portable_query(&sql)
				.bind_validated(job_id.as_bytes().as_slice())
				.bind_validated(run_at_or_after.map(|at| at.as_unix_micros())),
		)
		.await
		.map_err(ParanoidError::from)?;

	let Some(row) = row else {
		return Ok(PgJobChangeResult::NotFound);
	};
	let format_version: i16 = col(&row, 0, c::QUEUE_RETRY_FAILED_LABEL, sql.as_str())?;
	check_row_format_version(format_version)?;
	let updated: bool = col(&row, 2, c::QUEUE_RETRY_FAILED_LABEL, sql.as_str())?;
	if updated {
		return Ok(PgJobChangeResult::Changed);
	}
	let status_code: i16 = col(&row, 1, c::QUEUE_RETRY_FAILED_LABEL, sql.as_str())?;
	let actual = JobStatus::from_code(status_code).ok_or_else(|| {
		ParanoidError::invalid_state(format!("stored job status code {status_code} is invalid"))
	})?;
	if actual != JobStatus::Failed {
		return Ok(PgJobChangeResult::StatusMismatch { actual });
	}
	let dedupe_held: bool = col(&row, 3, c::QUEUE_RETRY_FAILED_LABEL, sql.as_str())?;
	if dedupe_held {
		return Err(ParanoidError::dedupe_key_held(false));
	}
	Err(ParanoidError::invalid_state(
		"retry_failed_job left a Failed row unchanged without a dedupe conflict",
	))
}

/// Requeues a dead-letter row into a new pending job in one SQL statement.
pub(in crate::queue) async fn requeue_dead_letter(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	dead_letter_id: DeadLetterId,
	new_job_id: JobId,
	run_at_or_after: Option<JobRunAtOrAfter>,
) -> Result<PgRequeueDeadLetterResult, ParanoidError> {
	match crate::upgrade::from_v1::queue::requeue_dead_letter_in_v1(
		tx,
		ctx,
		dead_letter_id.into_bytes(),
		new_job_id.into_bytes(),
		run_at_or_after.map(|at| at.as_unix_micros()),
	)
	.await?
	{
		crate::upgrade::from_v1::queue::V1RequeueOutcome::Requeued => {
			return Ok(PgRequeueDeadLetterResult::Requeued { job_id: new_job_id });
		}
		crate::upgrade::from_v1::queue::V1RequeueOutcome::NotFound => {
			return Ok(PgRequeueDeadLetterResult::NotFound);
		}
		crate::upgrade::from_v1::queue::V1RequeueOutcome::DedupeKeyHeld => {
			return Err(ParanoidError::dedupe_key_held(false));
		}
		crate::upgrade::from_v1::queue::V1RequeueOutcome::Cutover => {}
	}
	maybe_lazy_migrate_dead_letter(tx, ctx, dead_letter_id).await?;
	maybe_lazy_migrate_job_dedupe(
		tx,
		ctx,
		dead_letter_id.as_bytes(),
		true,
		c::QUEUE_REQUEUE_DEAD_LETTER_LABEL,
	)
	.await?;

	let sql = requeue_dead_letter_sql(&ctx.layout);
	let row = tx
		.fetch_optional(
			c::QUEUE_REQUEUE_DEAD_LETTER_LABEL,
			owned_portable_query(&sql)
				.bind_validated(dead_letter_id.as_bytes().as_slice())
				.bind_validated(new_job_id.as_bytes().as_slice())
				.bind_validated(run_at_or_after.map(|at| at.as_unix_micros())),
		)
		.await
		.map_err(ParanoidError::from)?;

	let Some(row) = row else {
		return Ok(PgRequeueDeadLetterResult::NotFound);
	};
	let format_version: i16 = col(&row, 0, c::QUEUE_REQUEUE_DEAD_LETTER_LABEL, sql.as_str())?;
	check_row_format_version(format_version)?;
	let requeued: bool = col(&row, 1, c::QUEUE_REQUEUE_DEAD_LETTER_LABEL, sql.as_str())?;
	if requeued {
		return Ok(PgRequeueDeadLetterResult::Requeued { job_id: new_job_id });
	}
	let dedupe_held: bool = col(&row, 2, c::QUEUE_REQUEUE_DEAD_LETTER_LABEL, sql.as_str())?;
	if dedupe_held {
		return Err(ParanoidError::dedupe_key_held(false));
	}
	Err(ParanoidError::invalid_state(
		"requeue_dead_letter left dead letter unchanged without a dedupe conflict",
	))
}

/// Deletes a dead letter by ID in one SQL statement, failing closed on unsupported `format_version`.
pub(in crate::queue) async fn delete_dead_letter(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	dead_letter_id: DeadLetterId,
) -> Result<PgDeleteDeadLetterResult, ParanoidError> {
	match crate::upgrade::from_v1::queue::delete_dead_letter_in_v1(
		tx,
		ctx,
		dead_letter_id.into_bytes(),
	)
	.await?
	{
		crate::upgrade::from_v1::queue::V1DeleteDeadLetterOutcome::Deleted => {
			return Ok(PgDeleteDeadLetterResult::Deleted);
		}
		crate::upgrade::from_v1::queue::V1DeleteDeadLetterOutcome::NotFound => {
			return Ok(PgDeleteDeadLetterResult::NotFound);
		}
		crate::upgrade::from_v1::queue::V1DeleteDeadLetterOutcome::Cutover => {}
	}
	maybe_lazy_migrate_dead_letter(tx, ctx, dead_letter_id).await?;

	let sql = delete_dead_letter_sql(&ctx.layout);
	let row = tx
		.fetch_optional(
			c::QUEUE_DELETE_DEAD_LETTER_LABEL,
			owned_portable_query(&sql).bind_validated(dead_letter_id.as_bytes().as_slice()),
		)
		.await
		.map_err(ParanoidError::from)?;

	let Some(row) = row else {
		return Ok(PgDeleteDeadLetterResult::NotFound);
	};
	let format_version: i16 = col(&row, 0, c::QUEUE_DELETE_DEAD_LETTER_LABEL, sql.as_str())?;
	check_row_format_version(format_version)?;
	let deleted: bool = col(&row, 1, c::QUEUE_DELETE_DEAD_LETTER_LABEL, sql.as_str())?;
	if deleted {
		Ok(PgDeleteDeadLetterResult::Deleted)
	} else {
		Ok(PgDeleteDeadLetterResult::NotFound)
	}
}

pub(in crate::queue) async fn change_pause(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	target: &PgQueuePauseTarget,
	change: PauseChange,
) -> Result<(), ParanoidError> {
	let task = match target {
		PgQueuePauseTarget::Queue => None,
		PgQueuePauseTarget::Task(task_name) => Some(task_name.as_str()),
	};
	if tx.storage_mode() == RuntimeMode::V1Coexisting {
		use crate::upgrade::from_v1::queue::{pause_in_v1, resume_in_v1};
		match change {
			PauseChange::Pause(PgQueuePause::Both) => pause_in_v1(tx, ctx, task).await?,
			PauseChange::Resume(PgQueuePause::Both) => resume_in_v1(tx, ctx, task).await?,
			_ => {
				return Err(ParanoidError::precondition_failed(
					"V1 supports only combined queue pauses. Wait for V2 cutover before changing enqueueing or claims independently.",
				));
			}
		}
		return Ok(());
	}
	maybe_lazy_migrate_pauses(tx, ctx, [task]).await?;
	let (sql, operations) = match change {
		PauseChange::Pause(ops) => (pause_sql(&ctx.layout), ops),
		PauseChange::Resume(ops) => (resume_sql(&ctx.layout), ops),
	};
	let scope = pause_scope_key(target);
	let query = || {
		owned_portable_query(&sql)
			.bind_validated(scope.as_str())
			.bind_validated(operations as i64)
	};
	let version: Option<i16> = tx
		.fetch_optional_scalar(c::QUEUE_PAUSE_LABEL, query())
		.await?;
	if let Some(version) = version {
		check_row_format_version(version)?;
	} else if matches!(change, PauseChange::Pause(_)) {
		// A concurrent insert can conflict without appearing in this statement's
		// snapshot. ON CONFLICT locked that row, so one fresh snapshot suffices.
		let version = tx.fetch_one_scalar(c::QUEUE_PAUSE_LABEL, query()).await?;
		check_row_format_version(version)?;
	}
	Ok(())
}

/// Reclaims up to `limit` running jobs with an `execution_heartbeat_at` older than the
/// installation's stale threshold, in set-based single-statement batches (1 statement for
/// `limit <= MAX_RECLAIM_BATCH`).
pub(in crate::queue) async fn reclaim_stale_running_jobs(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	limit: u32,
) -> Result<u32, ParanoidError> {
	if limit == 0 {
		return Ok(0);
	}
	if let Some(reclaimed) =
		crate::upgrade::from_v1::queue::reclaim_stale_running_jobs_in_v1(tx, ctx, limit).await?
	{
		return Ok(reclaimed);
	}
	maybe_lazy_migrate_stale_running(tx, ctx, limit).await?;

	let stale_threshold_micros = ctx.queue_recovery.stale_threshold_micros();
	let appended_error = format!(" | {}", c::QUEUE_STALE_EXECUTION_ERROR_MESSAGE);
	let mut total_reclaimed = 0_u32;

	match ctx.queue_recovery.dead_letters() {
		QueueDeadLetterPolicy::KeepFailed => {
			let sql = reclaim_stale_keep_sql(&ctx.layout);
			let rows = tx
				.fetch_all(
					c::QUEUE_RECLAIM_STALE_LABEL,
					owned_portable_query(&sql)
						.bind_validated(stale_threshold_micros)
						.bind_validated(i64::from(limit))
						.bind_validated(c::QUEUE_STALE_EXECUTION_ERROR_MESSAGE)
						.bind_validated(appended_error.as_str()),
				)
				.await
				.map_err(ParanoidError::from)?;
			total_reclaimed = decode_single_count_with_format_check(
				&rows,
				c::QUEUE_RECLAIM_STALE_LABEL,
				sql.as_str(),
			)?;
		}
		QueueDeadLetterPolicy::MoveToDeadLetters => {
			let sql = reclaim_stale_dead_letter_sql(&ctx.layout);
			let mut remaining = limit;
			while remaining > 0 {
				let chunk = remaining.min(MAX_RECLAIM_BATCH);
				let mut dead_letter_ids = Vec::with_capacity(chunk as usize);
				for _ in 0..chunk {
					let dead_letter_id = DeadLetterId::generate().map_err(|error| {
						ParanoidError::internal_with_source(
							"queue dead-letter id generation failed",
							error,
						)
					})?;
					dead_letter_ids.push(dead_letter_id.as_bytes().to_vec());
				}
				let rows = tx
					.fetch_all(
						c::QUEUE_RECLAIM_STALE_LABEL,
						owned_portable_query(&sql)
							.bind_validated(stale_threshold_micros)
							.bind_validated(i64::from(chunk))
							.bind_validated(c::QUEUE_STALE_EXECUTION_ERROR_MESSAGE)
							.bind_validated(appended_error.as_str())
							.bind_validated(dead_letter_ids),
					)
					.await
					.map_err(ParanoidError::from)?;
				let reclaimed = decode_single_count_with_format_check(
					&rows,
					c::QUEUE_RECLAIM_STALE_LABEL,
					sql.as_str(),
				)?;
				total_reclaimed = total_reclaimed.saturating_add(reclaimed);
				remaining -= chunk;
				if reclaimed < chunk {
					break;
				}
			}
		}
	}

	Ok(total_reclaimed)
}

/// Deletes expired completed jobs, failed jobs, and dead letters in a single set-based SQL
/// statement on `paranoid_queue_jobs`.
pub(in crate::queue) async fn cleanup(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	pass: QueueCleanupPass,
) -> Result<PgQueueCleanupResult, ParanoidError> {
	let QueueCleanupPass {
		completed_retention_micros,
		failed_retention_micros,
		dead_letter_retention_micros,
		max_deletions_per_category,
	} = pass;
	let limit = max_deletions_per_category.get();
	if let Some((completed_count, failed_count, dead_letter_count)) =
		crate::upgrade::from_v1::queue::cleanup_in_v1(
			tx,
			ctx,
			completed_retention_micros,
			failed_retention_micros,
			dead_letter_retention_micros,
			limit,
		)
		.await?
	{
		return Ok(PgQueueCleanupResult {
			completed_count,
			failed_count,
			dead_letter_count,
		});
	}

	let sql = cleanup_sql(&ctx.layout);
	let rows = tx
		.fetch_all(
			c::QUEUE_CLEANUP_LABEL,
			owned_portable_query(&sql)
				.bind_validated(completed_retention_micros)
				.bind_validated(failed_retention_micros)
				.bind_validated(dead_letter_retention_micros)
				.bind_validated(i64::from(limit)),
		)
		.await
		.map_err(ParanoidError::from)?;
	decode_cleanup_counts(&rows, c::QUEUE_CLEANUP_LABEL, sql.as_str())
}

async fn maybe_lazy_migrate_job_dedupe(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	id_bytes: &[u8],
	is_dead_letter: bool,
	label: &'static str,
) -> Result<(), ParanoidError> {
	if tx.storage_mode() != RuntimeMode::V2Migrating {
		return Ok(());
	}
	let dead_letter_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER);
	let peek_sql = if is_dead_letter {
		audited_sql!(
			"SELECT task_name, dedupe_key FROM {jobs} \
			WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			  AND status OPERATOR(pg_catalog.=) {dead_letter_i4}",
			jobs = &ctx.layout.queue_jobs,
			dead_letter_i4 = &dead_letter_i4,
		)
	} else {
		audited_sql!(
			"SELECT task_name, dedupe_key FROM {jobs} \
			WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			  AND status OPERATOR(pg_catalog.<>) {dead_letter_i4}",
			jobs = &ctx.layout.queue_jobs,
			dead_letter_i4 = &dead_letter_i4,
		)
	};
	if let Some((task_name, Some(dedupe_key))) = tx
		.fetch_optional_as::<(String, Option<String>)>(
			label,
			owned_portable_query(&peek_sql).bind_validated(id_bytes),
		)
		.await
		.map_err(ParanoidError::from)?
	{
		maybe_lazy_migrate_active_dedupe(tx, ctx, &task_name, &dedupe_key).await?;
	}
	Ok(())
}

fn decode_single_count_with_format_check(
	rows: &[sqlx::postgres::PgRow],
	label: &'static str,
	statement: &str,
) -> Result<u32, ParanoidError> {
	let mut count = 0_u32;
	for row in rows {
		let kind: i16 = col(row, 0, label, statement)?;
		if kind != 0 {
			let format_version: i16 = col(row, 2, label, statement)?;
			check_row_format_version(format_version)?;
			return Err(ParanoidError::invalid_state(
				"set-based queue maintenance reported an unsupported row marker with a supported format_version",
			));
		}
		let raw: i64 = col(row, 1, label, statement)?;
		count = u32::try_from(raw)
			.map_err(|_| ParanoidError::invalid_state("maintenance row count out of u32 range"))?;
	}
	Ok(count)
}

fn decode_cleanup_counts(
	rows: &[sqlx::postgres::PgRow],
	label: &'static str,
	statement: &str,
) -> Result<PgQueueCleanupResult, ParanoidError> {
	let mut completed_count = 0_u32;
	let mut failed_count = 0_u32;
	let mut dead_letter_count = 0_u32;
	for row in rows {
		let kind: i16 = col(row, 0, label, statement)?;
		if kind != 0 {
			let format_version: i16 = col(row, 4, label, statement)?;
			check_row_format_version(format_version)?;
			return Err(ParanoidError::invalid_state(
				"queue cleanup reported an unsupported row marker with a supported format_version",
			));
		}
		let raw_completed: i64 = col(row, 1, label, statement)?;
		let raw_failed: i64 = col(row, 2, label, statement)?;
		let raw_dead_letter: i64 = col(row, 3, label, statement)?;
		completed_count = u32::try_from(raw_completed).map_err(|_| {
			ParanoidError::invalid_state("completed cleanup count out of u32 range")
		})?;
		failed_count = u32::try_from(raw_failed)
			.map_err(|_| ParanoidError::invalid_state("failed cleanup count out of u32 range"))?;
		dead_letter_count = u32::try_from(raw_dead_letter).map_err(|_| {
			ParanoidError::invalid_state("dead-letter cleanup count out of u32 range")
		})?;
	}
	Ok(PgQueueCleanupResult {
		completed_count,
		failed_count,
		dead_letter_count,
	})
}

// ---------------------------------------------------------------------------
// Audited SQL builders (pure, unit-testable)
// ---------------------------------------------------------------------------

pub(in crate::queue) fn cancel_pending_job_sql(layout: &PgLayout) -> AuditedSql {
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let pending_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_PENDING);
	let dead_letter_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER);
	audited_sql!(
		"WITH target AS (\
			SELECT id, format_version, status \
			FROM {jobs} \
			WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			  AND status OPERATOR(pg_catalog.<>) {dead_letter_i4} \
			FOR UPDATE\
		), \
		del AS (\
			DELETE FROM {jobs} j \
			USING target t \
			WHERE j.id OPERATOR(pg_catalog.=) t.id \
			  AND t.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND t.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND t.status OPERATOR(pg_catalog.=) {pending_i4} \
			RETURNING j.id\
		) \
		SELECT t.format_version, t.status, EXISTS (SELECT 1 FROM del) AS deleted FROM target t",
		jobs = &layout.queue_jobs,
		max_format_version = &max_format_version,
		pending_i4 = &pending_i4,
		dead_letter_i4 = &dead_letter_i4,
	)
}

pub(in crate::queue) fn retry_failed_job_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let pending_i2 = c::QUEUE_JOB_STATUS_CODE_PENDING;
	let pending_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_PENDING);
	let running_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_RUNNING);
	let failed_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_FAILED);
	let dead_letter_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER);
	audited_sql!(
		"WITH target AS MATERIALIZED (\
			SELECT id, format_version, task_name, status, dedupe_key \
			FROM {jobs} \
			WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			  AND status OPERATOR(pg_catalog.<>) {dead_letter_i4} \
			FOR UPDATE\
		), \
		now_ts AS MATERIALIZED (SELECT {clock} AS ts FROM target), \
		dedupe_conflict AS (\
			SELECT EXISTS (\
				SELECT 1 \
				FROM target t \
				JOIN {jobs} other \
				  ON t.dedupe_key IS NOT NULL \
				 AND other.task_name COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) t.task_name COLLATE pg_catalog.\"C\" \
				 AND other.dedupe_key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) t.dedupe_key COLLATE pg_catalog.\"C\" \
				 AND (other.status OPERATOR(pg_catalog.=) {pending_i4} OR other.status OPERATOR(pg_catalog.=) {running_i4}) \
				 AND other.id OPERATOR(pg_catalog.<>) t.id\
			) AS held\
		), \
		updated_jobs AS (\
			UPDATE {jobs} j \
			SET format_version = {format_version}, \
			    status = {pending_i2}, \
			    retry_count = 0::pg_catalog.int4, \
			    run_at_or_after = COALESCE($2::pg_catalog.int8, now_ts.ts), \
			    worker_owner_id = NULL::pg_catalog.text, \
			    claim_token_hash = NULL::pg_catalog.bytea, \
			    claimed_at = NULL::pg_catalog.int8, \
			    execution_started_at = NULL::pg_catalog.int8, \
			    execution_heartbeat_at = NULL::pg_catalog.int8, \
			    finished_at = NULL::pg_catalog.int8, \
			    last_error = NULL::pg_catalog.text, \
			    updated_at = now_ts.ts \
			FROM target t \
			CROSS JOIN now_ts \
			WHERE j.id OPERATOR(pg_catalog.=) t.id \
			  AND t.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND t.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND t.status OPERATOR(pg_catalog.=) {failed_i4} \
			  AND NOT (SELECT held FROM dedupe_conflict) \
			RETURNING j.id\
		) \
		SELECT t.format_version, t.status, EXISTS (SELECT 1 FROM updated_jobs) AS updated, (SELECT held FROM dedupe_conflict) AS dedupe_held \
		FROM target t",
		clock = &PgClockMicrosSql,
		jobs = &layout.queue_jobs,
		format_version = &format_version,
		max_format_version = &max_format_version,
		pending_i2 = &pending_i2,
		pending_i4 = &pending_i4,
		running_i4 = &running_i4,
		failed_i4 = &failed_i4,
		dead_letter_i4 = &dead_letter_i4,
	)
}

pub(in crate::queue) fn requeue_dead_letter_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let pending_i2 = c::QUEUE_JOB_STATUS_CODE_PENDING;
	let pending_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_PENDING);
	let running_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_RUNNING);
	let dead_letter_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER);
	audited_sql!(
		"WITH target AS MATERIALIZED (\
			SELECT id, format_version, task_name, dedupe_key \
			FROM {jobs} \
			WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			  AND status OPERATOR(pg_catalog.=) {dead_letter_i4} \
			FOR UPDATE\
		), \
		now_ts AS MATERIALIZED (SELECT {clock} AS ts FROM target), \
		dedupe_conflict AS (\
			SELECT EXISTS (\
				SELECT 1 \
				FROM target t \
				JOIN {jobs} other \
				  ON t.dedupe_key IS NOT NULL \
				 AND other.task_name COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) t.task_name COLLATE pg_catalog.\"C\" \
				 AND other.dedupe_key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) t.dedupe_key COLLATE pg_catalog.\"C\" \
				 AND (other.status OPERATOR(pg_catalog.=) {pending_i4} OR other.status OPERATOR(pg_catalog.=) {running_i4})\
			) AS held\
		), \
		updated_jobs AS (\
			UPDATE {jobs} j \
			SET id = $2::pg_catalog.bytea, \
			    format_version = {format_version}, \
			    status = {pending_i2}, \
			    run_at_or_after = COALESCE($3::pg_catalog.int8, now_ts.ts), \
			    retry_count = 0::pg_catalog.int4, \
			    worker_owner_id = NULL::pg_catalog.text, \
			    claim_token_hash = NULL::pg_catalog.bytea, \
			    claimed_at = NULL::pg_catalog.int8, \
			    execution_started_at = NULL::pg_catalog.int8, \
			    execution_heartbeat_at = NULL::pg_catalog.int8, \
			    finished_at = NULL::pg_catalog.int8, \
			    last_error = NULL::pg_catalog.text, \
			    original_job_id = NULL::pg_catalog.bytea, \
			    dead_letter_reason = NULL::pg_catalog.int2, \
			    created_at = now_ts.ts, \
			    updated_at = now_ts.ts \
			FROM target t \
			CROSS JOIN now_ts \
			WHERE j.id OPERATOR(pg_catalog.=) t.id \
			  AND t.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND t.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND NOT (SELECT held FROM dedupe_conflict) \
			RETURNING j.id\
		) \
		SELECT t.format_version, EXISTS (SELECT 1 FROM updated_jobs) AS requeued, (SELECT held FROM dedupe_conflict) AS dedupe_held \
		FROM target t",
		clock = &PgClockMicrosSql,
		jobs = &layout.queue_jobs,
		format_version = &format_version,
		max_format_version = &max_format_version,
		pending_i2 = &pending_i2,
		pending_i4 = &pending_i4,
		running_i4 = &running_i4,
		dead_letter_i4 = &dead_letter_i4,
	)
}

pub(in crate::queue) fn delete_dead_letter_sql(layout: &PgLayout) -> AuditedSql {
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let dead_letter_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER);
	audited_sql!(
		"WITH target AS (\
			SELECT id, format_version \
			FROM {jobs} \
			WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			  AND status OPERATOR(pg_catalog.=) {dead_letter_i4} \
			FOR UPDATE\
		), \
		del AS (\
			DELETE FROM {jobs} j \
			USING target t \
			WHERE j.id OPERATOR(pg_catalog.=) t.id \
			  AND t.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND t.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			RETURNING j.id\
		) \
		SELECT t.format_version, EXISTS (SELECT 1 FROM del) AS deleted FROM target t",
		jobs = &layout.queue_jobs,
		max_format_version = &max_format_version,
		dead_letter_i4 = &dead_letter_i4,
	)
}

pub(in crate::queue) fn pause_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let domain = c::COUNTER_DOMAIN_QUEUE_PAUSE;
	audited_sql!(
		"WITH ins AS (\
			INSERT INTO {counters} AS tbl (domain, key, format_version, value, updated_at) \
			VALUES ({domain}, $1::pg_catalog.text, {format_version}, $2::pg_catalog.int8, {clock}) \
			ON CONFLICT (domain, key) DO UPDATE SET \
				format_version = EXCLUDED.format_version, \
				value = tbl.value OPERATOR(pg_catalog.|) EXCLUDED.value, \
				updated_at = EXCLUDED.updated_at \
			WHERE (tbl.value OPERATOR(pg_catalog.&) EXCLUDED.value) OPERATOR(pg_catalog.<>) EXCLUDED.value \
			  AND tbl.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND tbl.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			RETURNING format_version\
		) \
		SELECT format_version FROM ins \
		UNION ALL \
		SELECT format_version FROM {counters} \
		WHERE NOT EXISTS (SELECT 1 FROM ins) \
		  AND domain OPERATOR(pg_catalog.=) {domain} \
		  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\"",
		counters = &layout.counters,
		domain = &domain,
		format_version = &format_version,
		max_format_version = &max_format_version,
		clock = &PgStatementMicrosSql,
	)
}

pub(in crate::queue) fn resume_sql(layout: &PgLayout) -> AuditedSql {
	// Lock before choosing between a partial update and a delete. The two
	// mutations are disjoint even when another operator just changed the row.
	audited_sql!(
		"WITH target AS MATERIALIZED (\
			SELECT domain, key, format_version, value, \
				value OPERATOR(pg_catalog.&) (OPERATOR(pg_catalog.~) $2::pg_catalog.int8) AS remaining \
			FROM {counters} WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			FOR UPDATE\
		), changed AS (\
			SELECT * FROM target WHERE value OPERATOR(pg_catalog.<>) remaining \
			  AND format_version OPERATOR(pg_catalog.>=) 1 \
			  AND format_version OPERATOR(pg_catalog.<=) {max_format_version}\
		), partial AS (\
			UPDATE {counters} p SET value = t.remaining, updated_at = {clock} FROM changed t \
			WHERE p.domain OPERATOR(pg_catalog.=) t.domain AND p.key OPERATOR(pg_catalog.=) t.key \
			  AND t.remaining OPERATOR(pg_catalog.<>) 0\
		), cleared AS (\
			DELETE FROM {counters} p USING changed t \
			WHERE p.domain OPERATOR(pg_catalog.=) t.domain AND p.key OPERATOR(pg_catalog.=) t.key \
			  AND t.remaining OPERATOR(pg_catalog.=) 0\
		) SELECT format_version FROM target",
		counters = &layout.counters,
		domain = &c::COUNTER_DOMAIN_QUEUE_PAUSE,
		max_format_version = &c::MAX_SUPPORTED_FORMAT_VERSION,
		clock = &PgClockMicrosSql,
	)
}

pub(in crate::queue) fn reclaim_stale_keep_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let pending_i2 = c::QUEUE_JOB_STATUS_CODE_PENDING;
	let running_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_RUNNING);
	let failed_i2 = c::QUEUE_JOB_STATUS_CODE_FAILED;
	let max_retries_i4 = i32::MAX;
	audited_sql!(
		"WITH now_ts AS (SELECT {clock} AS ts), \
		locked AS (\
			SELECT j.id, j.format_version, j.execution_started_at, j.retry_count, j.max_retries \
			FROM {jobs} j \
			WHERE j.status OPERATOR(pg_catalog.=) {running_i4} \
			  AND j.execution_heartbeat_at OPERATOR(pg_catalog.<) ((SELECT ts FROM now_ts) OPERATOR(pg_catalog.-) $1::pg_catalog.int8) \
			ORDER BY j.execution_heartbeat_at ASC, j.id ASC \
			LIMIT $2::pg_catalog.int8 \
			FOR UPDATE OF j SKIP LOCKED\
		), \
		unsupported AS (\
			SELECT format_version FROM locked \
			WHERE format_version OPERATOR(pg_catalog.<) 1 \
			   OR format_version OPERATOR(pg_catalog.>) {max_format_version}\
		), \
		updated_jobs AS (\
			UPDATE {jobs} j \
			SET format_version = {format_version}, \
			    status = CASE \
			        WHEN l.execution_started_at IS NOT NULL AND l.retry_count OPERATOR(pg_catalog.>=) l.max_retries \
			        THEN {failed_i2} \
			        ELSE {pending_i2} END, \
			    retry_count = CASE \
			        WHEN l.execution_started_at IS NOT NULL AND l.retry_count OPERATOR(pg_catalog.<) {max_retries_i4} \
			        THEN l.retry_count OPERATOR(pg_catalog.+) 1::pg_catalog.int4 \
			        ELSE l.retry_count END, \
			    last_error = CASE \
			        WHEN l.execution_started_at IS NOT NULL THEN \
			            CASE WHEN j.last_error IS NULL THEN $3::pg_catalog.text \
			                 ELSE j.last_error OPERATOR(pg_catalog.||) $4::pg_catalog.text END \
			        ELSE j.last_error END, \
			    finished_at = CASE \
			        WHEN l.execution_started_at IS NOT NULL AND l.retry_count OPERATOR(pg_catalog.>=) l.max_retries \
			        THEN now_ts.ts \
			        ELSE NULL::pg_catalog.int8 END, \
			    worker_owner_id = NULL::pg_catalog.text, \
			    claim_token_hash = NULL::pg_catalog.bytea, \
			    claimed_at = NULL::pg_catalog.int8, \
			    execution_started_at = NULL::pg_catalog.int8, \
			    execution_heartbeat_at = NULL::pg_catalog.int8, \
			    updated_at = now_ts.ts \
			FROM locked l \
			CROSS JOIN now_ts \
			WHERE j.id OPERATOR(pg_catalog.=) l.id \
			  AND NOT EXISTS (SELECT 1 FROM unsupported) \
			RETURNING j.id\
		) \
		SELECT 0::pg_catalog.int2 AS kind, COALESCE(pg_catalog.sum(1::pg_catalog.int4), 0::pg_catalog.int8) AS reclaimed_count, 0::pg_catalog.int2 AS format_version FROM updated_jobs \
		UNION ALL \
		SELECT 1::pg_catalog.int2 AS kind, 0::pg_catalog.int8, format_version FROM unsupported",
		clock = &PgStatementMicrosSql,
		jobs = &layout.queue_jobs,
		format_version = &format_version,
		max_format_version = &max_format_version,
		pending_i2 = &pending_i2,
		running_i4 = &running_i4,
		failed_i2 = &failed_i2,
		max_retries_i4 = &max_retries_i4,
	)
}

pub(in crate::queue) fn reclaim_stale_dead_letter_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let pending_i2 = c::QUEUE_JOB_STATUS_CODE_PENDING;
	let running_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_RUNNING);
	let dead_letter_i2 = c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER;
	let reason_expired = c::QUEUE_DEAD_LETTER_REASON_CODE_EXECUTION_EXPIRED;
	let max_retries_i4 = i32::MAX;
	audited_sql!(
		"WITH now_ts AS (SELECT {clock} AS ts), \
		locked AS (\
			SELECT j.id, j.format_version, j.execution_started_at, j.retry_count, j.max_retries \
			FROM {jobs} j \
			WHERE j.status OPERATOR(pg_catalog.=) {running_i4} \
			  AND j.execution_heartbeat_at OPERATOR(pg_catalog.<) ((SELECT ts FROM now_ts) OPERATOR(pg_catalog.-) $1::pg_catalog.int8) \
			ORDER BY j.execution_heartbeat_at ASC, j.id ASC \
			LIMIT $2::pg_catalog.int8 \
			FOR UPDATE OF j SKIP LOCKED\
		), \
		unsupported AS (\
			SELECT format_version FROM locked \
			WHERE format_version OPERATOR(pg_catalog.<) 1 \
			   OR format_version OPERATOR(pg_catalog.>) {max_format_version}\
		), \
		classified AS (\
			SELECT \
				l.id, \
				l.execution_started_at, \
				l.retry_count, \
				(l.execution_started_at IS NOT NULL AND l.retry_count OPERATOR(pg_catalog.>=) l.max_retries) AS to_dead_letter, \
				pg_catalog.row_number() OVER (\
					PARTITION BY (l.execution_started_at IS NOT NULL AND l.retry_count OPERATOR(pg_catalog.>=) l.max_retries) \
					ORDER BY l.id ASC\
				) AS dead_letter_row_number \
			FROM locked l\
		), \
		dead_letter_ids AS (\
			SELECT dead_letter_id, ordinality AS row_number \
			FROM pg_catalog.unnest($5::pg_catalog.bytea[]) WITH ORDINALITY AS u(dead_letter_id, ordinality)\
		), \
		updated_jobs AS (\
			UPDATE {jobs} j \
			SET id = CASE WHEN c.to_dead_letter THEN u.dead_letter_id ELSE j.id END, \
			    format_version = {format_version}, \
			    status = CASE WHEN c.to_dead_letter THEN {dead_letter_i2} ELSE {pending_i2} END, \
			    original_job_id = CASE WHEN c.to_dead_letter THEN c.id ELSE NULL::pg_catalog.bytea END, \
			    dead_letter_reason = CASE WHEN c.to_dead_letter THEN {reason_expired} ELSE NULL::pg_catalog.int2 END, \
			    retry_count = CASE \
			        WHEN c.execution_started_at IS NOT NULL AND c.retry_count OPERATOR(pg_catalog.<) {max_retries_i4} \
			        THEN c.retry_count OPERATOR(pg_catalog.+) 1::pg_catalog.int4 \
			        ELSE c.retry_count END, \
			    last_error = CASE \
			        WHEN c.execution_started_at IS NOT NULL THEN \
			            CASE WHEN j.last_error IS NULL THEN $3::pg_catalog.text \
			                 ELSE j.last_error OPERATOR(pg_catalog.||) $4::pg_catalog.text END \
			        ELSE j.last_error END, \
			    finished_at = CASE WHEN c.to_dead_letter THEN now_ts.ts ELSE NULL::pg_catalog.int8 END, \
			    worker_owner_id = NULL::pg_catalog.text, \
			    claim_token_hash = NULL::pg_catalog.bytea, \
			    claimed_at = NULL::pg_catalog.int8, \
			    execution_started_at = NULL::pg_catalog.int8, \
			    execution_heartbeat_at = NULL::pg_catalog.int8, \
			    updated_at = now_ts.ts \
			FROM classified c \
			LEFT JOIN dead_letter_ids u ON c.to_dead_letter AND u.row_number OPERATOR(pg_catalog.=) c.dead_letter_row_number \
			CROSS JOIN now_ts \
			WHERE j.id OPERATOR(pg_catalog.=) c.id \
			  AND NOT EXISTS (SELECT 1 FROM unsupported) \
			RETURNING j.id\
		) \
		SELECT 0::pg_catalog.int2 AS kind, COALESCE(pg_catalog.sum(1::pg_catalog.int4), 0::pg_catalog.int8) AS reclaimed_count, 0::pg_catalog.int2 AS format_version FROM updated_jobs \
		UNION ALL \
		SELECT 1::pg_catalog.int2 AS kind, 0::pg_catalog.int8, format_version FROM unsupported",
		clock = &PgStatementMicrosSql,
		jobs = &layout.queue_jobs,
		format_version = &format_version,
		max_format_version = &max_format_version,
		pending_i2 = &pending_i2,
		running_i4 = &running_i4,
		dead_letter_i2 = &dead_letter_i2,
		reason_expired = &reason_expired,
		max_retries_i4 = &max_retries_i4,
	)
}

pub(in crate::queue) fn cleanup_sql(layout: &PgLayout) -> AuditedSql {
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let completed_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_COMPLETED);
	let failed_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_FAILED);
	let dead_letter_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER);
	audited_sql!(
		"WITH now_ts AS (SELECT {clock} AS ts), \
		completed_candidates AS (\
			SELECT id, format_version, status \
			FROM {jobs} \
			WHERE status OPERATOR(pg_catalog.=) {completed_i4} \
			  AND finished_at OPERATOR(pg_catalog.<) ((SELECT ts FROM now_ts) OPERATOR(pg_catalog.-) $1::pg_catalog.int8) \
			ORDER BY finished_at ASC, id ASC \
			LIMIT $4::pg_catalog.int8 \
			FOR UPDATE SKIP LOCKED\
		), \
		failed_candidates AS (\
			SELECT id, format_version, status \
			FROM {jobs} \
			WHERE status OPERATOR(pg_catalog.=) {failed_i4} \
			  AND finished_at OPERATOR(pg_catalog.<) ((SELECT ts FROM now_ts) OPERATOR(pg_catalog.-) $2::pg_catalog.int8) \
			ORDER BY finished_at ASC, id ASC \
			LIMIT $4::pg_catalog.int8 \
			FOR UPDATE SKIP LOCKED\
		), \
		dead_letter_candidates AS (\
			SELECT id, format_version, status \
			FROM {jobs} \
			WHERE status OPERATOR(pg_catalog.=) {dead_letter_i4} \
			  AND finished_at OPERATOR(pg_catalog.<) ((SELECT ts FROM now_ts) OPERATOR(pg_catalog.-) $3::pg_catalog.int8) \
			ORDER BY finished_at ASC, id ASC \
			LIMIT $4::pg_catalog.int8 \
			FOR UPDATE SKIP LOCKED\
		), \
		all_candidates AS (\
			SELECT id, format_version, status FROM completed_candidates \
			UNION ALL \
			SELECT id, format_version, status FROM failed_candidates \
			UNION ALL \
			SELECT id, format_version, status FROM dead_letter_candidates\
		), \
		unsupported AS (\
			SELECT format_version FROM all_candidates \
			WHERE format_version OPERATOR(pg_catalog.<) 1 \
			   OR format_version OPERATOR(pg_catalog.>) {max_format_version}\
		), \
		deleted AS (\
			DELETE FROM {jobs} j \
			USING all_candidates c \
			WHERE j.id OPERATOR(pg_catalog.=) c.id \
			  AND NOT EXISTS (SELECT 1 FROM unsupported) \
			RETURNING j.status\
		) \
		SELECT \
			0::pg_catalog.int2 AS kind, \
			COALESCE(pg_catalog.sum(CASE WHEN status OPERATOR(pg_catalog.=) {completed_i4} THEN 1::pg_catalog.int4 ELSE 0::pg_catalog.int4 END), 0::pg_catalog.int8) AS completed_count, \
			COALESCE(pg_catalog.sum(CASE WHEN status OPERATOR(pg_catalog.=) {failed_i4} THEN 1::pg_catalog.int4 ELSE 0::pg_catalog.int4 END), 0::pg_catalog.int8) AS failed_count, \
			COALESCE(pg_catalog.sum(CASE WHEN status OPERATOR(pg_catalog.=) {dead_letter_i4} THEN 1::pg_catalog.int4 ELSE 0::pg_catalog.int4 END), 0::pg_catalog.int8) AS dead_letter_count, \
			0::pg_catalog.int2 AS format_version \
		FROM deleted \
		UNION ALL \
		SELECT 1::pg_catalog.int2 AS kind, 0::pg_catalog.int8, 0::pg_catalog.int8, 0::pg_catalog.int8, format_version FROM unsupported",
		clock = &PgStatementMicrosSql,
		jobs = &layout.queue_jobs,
		max_format_version = &max_format_version,
		completed_i4 = &completed_i4,
		failed_i4 = &failed_i4,
		dead_letter_i4 = &dead_letter_i4,
	)
}
