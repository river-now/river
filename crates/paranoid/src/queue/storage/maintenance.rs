//! Operator and maintenance SQL statements for Queue tables (`paranoid_queue_jobs` and
//! `paranoid_counters` pause flags).

use crate::contract::constants as c;
use crate::db::audited_sql::{PgClockMicrosSql, PgStatementMicrosSql};
use crate::db::{AuditedSql, Database, Tx, Write, owned_portable_query};
use crate::error::ParanoidError;
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::PgLayout;
use crate::installation::mode::RuntimeMode;

use super::{
	map_v1_job_change, maybe_lazy_migrate_active_dedupe, maybe_lazy_migrate_dead_letter,
	maybe_lazy_migrate_job, maybe_lazy_migrate_pauses, maybe_lazy_migrate_stale_running,
	pause_scope_key,
};
use crate::queue::constants::MAX_RECLAIM_BATCH;
use crate::queue::handle::{
	PauseChange, PgDeleteDeadLetterResult, PgJobChangeResult, PgQueueCleanupResult, PgQueuePause,
	PgQueuePauseTarget, PgRequeueDeadLetterResult, QueueCleanupPass,
};
use crate::queue::job_model::{DeadLetterId, JobId, JobRunAtOrAfter, JobStatus};

/// Delete a pending job by ID, or report the status now occupying that ID.
pub(in crate::queue) async fn cancel_pending_job(
	database: impl Database<Write>,
	ctx: &RuntimeContext,
	job_id: JobId,
) -> Result<PgJobChangeResult, ParanoidError> {
	let query_fn = || {
		owned_portable_query(cancel_pending_job_sql(&ctx.layout))
			.bind_validated(job_id.as_bytes().as_slice())
	};
	ctx.write_single(
		database,
		c::QUEUE_CANCEL_PENDING_LABEL,
		async |tx| {
			if let Some(outcome) = map_v1_job_change(
				crate::upgrade::from_v1::queue::cancel_pending_job_in_v1(
					tx,
					ctx,
					job_id.into_bytes(),
				)
				.await?,
			)? {
				return Ok(Some(outcome));
			}
			maybe_lazy_migrate_job(tx, ctx, job_id).await?;
			Ok(None)
		},
		&query_fn,
		async |tx, row| {
			finish_job_change(
				tx,
				c::QUEUE_CANCEL_PENDING_LABEL,
				query_fn,
				row,
				JobStatus::Pending,
			)
			.await
		},
	)
	.await
}

type JobChangeRow = (Option<i16>, Option<i16>, Option<bool>, Option<bool>, bool);

// A waiting FOR UPDATE skips a row that the winner deleted. A plain lookup
// in the same statement still sees the old location. Retry only if the change
// had no effect and its source was visible in that snapshot. A fresh READ COMMITTED
// snapshot sees the winning transition, including another move or deletion.
async fn finish_job_change(
	tx: &mut Tx<'_, Write>,
	label: &'static str,
	query_fn: impl Fn() -> crate::db::PortableQuery,
	mut row: JobChangeRow,
	required: JobStatus,
) -> Result<PgJobChangeResult, ParanoidError> {
	let mut retries = super::QueueChangeRetries::after_first_attempt();
	while matches!(row, (None, _, _, _, true)) {
		retries.consume()?;
		row = RuntimeContext::write_admitted_point(tx, label, query_fn()).await?;
	}
	let (format, status, changed, dedupe_held, _) = row;
	let Some(format) = format else {
		return Ok(PgJobChangeResult::NotFound);
	};
	check_row_format_version(format)?;
	if changed == Some(true) {
		return Ok(PgJobChangeResult::Changed);
	}
	let code = status.ok_or_else(|| ParanoidError::invalid_state("missing job status"))?;
	let actual = JobStatus::from_code(code).ok_or_else(|| {
		ParanoidError::invalid_state(format!("stored job status code {code} is invalid"))
	})?;
	if actual != required {
		return Ok(PgJobChangeResult::StatusMismatch { actual });
	}
	if dedupe_held == Some(true) {
		return Err(ParanoidError::dedupe_key_held(false));
	}
	Err(ParanoidError::invalid_state(
		"queue transition left the locked job unchanged without a dedupe conflict",
	))
}

/// Reset a failed job to pending without aborting the transaction on a dedupe conflict.
pub(in crate::queue) async fn retry_failed_job(
	database: impl Database<Write>,
	ctx: &RuntimeContext,
	job_id: JobId,
	run_at_or_after: Option<JobRunAtOrAfter>,
) -> Result<PgJobChangeResult, ParanoidError> {
	let query_fn = || {
		owned_portable_query(restore_job_sql(&ctx.layout))
			.bind_validated(job_id.as_bytes().as_slice())
			.bind_validated(None::<&[u8]>)
			.bind_validated(run_at_or_after.map(|at| at.as_unix_micros()))
	};
	ctx.write_single(
		database,
		c::QUEUE_RETRY_FAILED_LABEL,
		async |tx| {
			if let Some(outcome) = map_v1_job_change(
				crate::upgrade::from_v1::queue::retry_failed_job_in_v1(
					tx,
					ctx,
					job_id.into_bytes(),
					run_at_or_after.map(|at| at.as_unix_micros()),
				)
				.await?,
			)? {
				return Ok(Some(outcome));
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
			Ok(None)
		},
		&query_fn,
		async |tx, row| {
			finish_job_change(
				tx,
				c::QUEUE_RETRY_FAILED_LABEL,
				query_fn,
				row,
				JobStatus::Failed,
			)
			.await
		},
	)
	.await
}

/// Requeues a dead-letter row into a new pending job in one SQL statement.
pub(in crate::queue) async fn requeue_dead_letter(
	database: impl Database<Write>,
	ctx: &RuntimeContext,
	dead_letter_id: DeadLetterId,
	new_job_id: JobId,
	run_at_or_after: Option<JobRunAtOrAfter>,
) -> Result<PgRequeueDeadLetterResult, ParanoidError> {
	ctx.write_single(
		database,
		c::QUEUE_REQUEUE_DEAD_LETTER_LABEL,
		async |tx| {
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
					return Ok(Some(PgRequeueDeadLetterResult::Requeued {
						job_id: new_job_id,
					}));
				}
				crate::upgrade::from_v1::queue::V1RequeueOutcome::NotFound => {
					return Ok(Some(PgRequeueDeadLetterResult::NotFound));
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
			Ok(None)
		},
		|| {
			owned_portable_query(restore_job_sql(&ctx.layout))
				.bind_validated(dead_letter_id.as_bytes().as_slice())
				.bind_validated(new_job_id.as_bytes().as_slice())
				.bind_validated(run_at_or_after.map(|at| at.as_unix_micros()))
		},
		async |_, (format, _, requeued, dedupe_held, _): JobChangeRow| {
			let Some(format_version) = format else {
				return Ok(PgRequeueDeadLetterResult::NotFound);
			};
			check_row_format_version(format_version)?;
			if requeued == Some(true) {
				return Ok(PgRequeueDeadLetterResult::Requeued { job_id: new_job_id });
			}
			if dedupe_held == Some(true) {
				return Err(ParanoidError::dedupe_key_held(false));
			}
			Err(ParanoidError::invalid_state(
				"requeue_dead_letter left dead letter unchanged without a dedupe conflict",
			))
		},
	)
	.await
}

/// Deletes a dead letter by ID in one SQL statement, failing closed on unsupported `format_version`.
pub(in crate::queue) async fn delete_dead_letter(
	database: impl Database<Write>,
	ctx: &RuntimeContext,
	dead_letter_id: DeadLetterId,
) -> Result<PgDeleteDeadLetterResult, ParanoidError> {
	ctx.write_single(
		database,
		c::QUEUE_DELETE_DEAD_LETTER_LABEL,
		async |tx| {
			match crate::upgrade::from_v1::queue::delete_dead_letter_in_v1(
				tx,
				ctx,
				dead_letter_id.into_bytes(),
			)
			.await?
			{
				crate::upgrade::from_v1::queue::V1DeleteDeadLetterOutcome::Deleted => {
					return Ok(Some(PgDeleteDeadLetterResult::Deleted));
				}
				crate::upgrade::from_v1::queue::V1DeleteDeadLetterOutcome::NotFound => {
					return Ok(Some(PgDeleteDeadLetterResult::NotFound));
				}
				crate::upgrade::from_v1::queue::V1DeleteDeadLetterOutcome::Cutover => {}
			}
			maybe_lazy_migrate_dead_letter(tx, ctx, dead_letter_id).await?;
			Ok(None)
		},
		|| {
			owned_portable_query(delete_dead_letter_sql(&ctx.layout))
				.bind_validated(dead_letter_id.as_bytes().as_slice())
		},
		async |_, (format, deleted): (Option<i16>, bool)| {
			let Some(format_version) = format else {
				return Ok(PgDeleteDeadLetterResult::NotFound);
			};
			check_row_format_version(format_version)?;
			if deleted {
				Ok(PgDeleteDeadLetterResult::Deleted)
			} else {
				Ok(PgDeleteDeadLetterResult::NotFound)
			}
		},
	)
	.await
}

pub(in crate::queue) async fn change_pause(
	database: impl Database<Write>,
	ctx: &RuntimeContext,
	target: &PgQueuePauseTarget,
	change: PauseChange,
) -> Result<(), ParanoidError> {
	let task = match target {
		PgQueuePauseTarget::Queue => None,
		PgQueuePauseTarget::Task(task_name) => Some(task_name.as_str()),
	};
	let (sql, operations) = match change {
		PauseChange::Pause(ops) => (pause_sql(&ctx.layout), ops),
		PauseChange::Resume(ops) => (resume_sql(&ctx.layout), ops),
	};
	let scope = pause_scope_key(target);
	let query_fn = || {
		owned_portable_query(&sql)
			.bind_validated(scope.as_str())
			.bind_validated(operations as i64)
	};
	let prepare = async |tx: &mut Tx<'_, Write>| {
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
			return Ok(Some(()));
		}
		maybe_lazy_migrate_pauses(tx, ctx, [task]).await?;
		Ok(None)
	};
	ctx.write_single(
		database,
		c::QUEUE_PAUSE_LABEL,
		prepare,
		query_fn,
		async |tx, (version,): (Option<i16>,)| {
			if let Some(version) = version {
				check_row_format_version(version)?;
			} else if matches!(change, PauseChange::Pause(_)) {
				// A concurrent insert can conflict without appearing in this statement's
				// snapshot. ON CONFLICT locked that row, so one fresh snapshot suffices.
				let (version,): (i16,) =
					RuntimeContext::write_admitted_point(tx, c::QUEUE_PAUSE_LABEL, query_fn())
						.await?;
				check_row_format_version(version)?;
			}
			Ok(())
		},
	)
	.await
}

/// Recovers expired heartbeat deadlines using each claim’s own window and job’s terminal policy, in set-based single-statement batches (1 statement for
/// `limit <= MAX_RECLAIM_BATCH`).
pub(in crate::queue) async fn reclaim_stale_running_jobs(
	database: impl Database<Write>,
	ctx: &RuntimeContext,
	limit: u32,
) -> Result<u32, ParanoidError> {
	if limit == 0 {
		return Ok(0);
	}
	let label = c::QUEUE_RECLAIM_STALE_LABEL;
	let first = limit.min(MAX_RECLAIM_BATCH);
	let ids = dead_letter_ids(first)?;
	let sql = reclaim_stale_sql(&ctx.layout);
	let appended_error = format!(" | {}", c::QUEUE_STALE_EXECUTION_ERROR_MESSAGE);
	let query_fn = |chunk: u32, ids: &[Vec<u8>]| {
		owned_portable_query(&sql)
			.bind_validated(i64::from(chunk))
			.bind_validated(c::QUEUE_STALE_EXECUTION_ERROR_MESSAGE)
			.bind_validated(appended_error.as_str())
			.bind_validated(ids)
	};
	ctx.write_single(
		database,
		label,
		async |tx| {
			if let Some(reclaimed) =
				crate::upgrade::from_v1::queue::reclaim_stale_running_jobs_in_v1(tx, ctx, limit)
					.await?
			{
				return Ok(Some(reclaimed));
			}
			maybe_lazy_migrate_stale_running(tx, ctx, limit).await?;
			Ok(None)
		},
		|| query_fn(first, &ids),
		async |tx, row| {
			let mut chunk = first;
			let mut result = row;
			let mut total = 0;
			loop {
				let (count, unsupported): (i64, Option<i16>) = result;
				check_window_format(unsupported)?;
				let count = bounded_count(count, chunk)?;
				total += count;
				if count < chunk || total == limit {
					return Ok(total);
				}
				chunk = (limit - total).min(MAX_RECLAIM_BATCH);
				let ids = dead_letter_ids(chunk)?;
				result =
					RuntimeContext::write_admitted_point(tx, label, query_fn(chunk, &ids)).await?;
			}
		},
	)
	.await
}

fn dead_letter_ids(count: u32) -> Result<Vec<Vec<u8>>, ParanoidError> {
	(0..count)
		.map(|_| {
			DeadLetterId::generate()
				.map(|id| id.into_bytes().to_vec())
				.map_err(|error| {
					ParanoidError::internal_with_source(
						"queue dead-letter id generation failed",
						error,
					)
				})
		})
		.collect()
}

fn check_window_format(unsupported: Option<i16>) -> Result<(), ParanoidError> {
	if let Some(found) = unsupported {
		check_row_format_version(found)?;
		return Err(ParanoidError::invalid_state(
			"queue maintenance reported a supported row as unsupported",
		));
	}
	Ok(())
}

fn bounded_count(count: i64, limit: u32) -> Result<u32, ParanoidError> {
	u32::try_from(count)
		.ok()
		.filter(|&n| n <= limit)
		.ok_or_else(|| {
			ParanoidError::invalid_state("queue maintenance count exceeds its bounded window")
		})
}

/// Deletes expired completed jobs, failed jobs, and dead letters in a single set-based SQL
/// statement on retained queue history.
pub(in crate::queue) async fn cleanup(
	database: impl Database<Write>,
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
	ctx.write_single(
		database,
		c::QUEUE_CLEANUP_LABEL,
		async |tx| {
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
				return Ok(Some(PgQueueCleanupResult {
					completed_count,
					failed_count,
					dead_letter_count,
				}));
			}

			Ok(None)
		},
		|| {
			owned_portable_query(cleanup_sql(&ctx.layout))
				.bind_validated(completed_retention_micros)
				.bind_validated(failed_retention_micros)
				.bind_validated(dead_letter_retention_micros)
				.bind_validated(i64::from(limit))
		},
		async |_, (completed, failed, letters, unsupported)| {
			check_window_format(unsupported)?;
			Ok(PgQueueCleanupResult {
				completed_count: bounded_count(completed, limit)?,
				failed_count: bounded_count(failed, limit)?,
				dead_letter_count: bounded_count(letters, limit)?,
			})
		},
	)
	.await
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
			jobs = &ctx.layout.queue_history,
			dead_letter_i4 = &dead_letter_i4,
		)
	} else {
		audited_sql!(
			"SELECT task_name, dedupe_key FROM {jobs} \
			WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			  AND status OPERATOR(pg_catalog.<>) {dead_letter_i4}",
			jobs = &ctx.layout.queue_history,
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
		maybe_lazy_migrate_active_dedupe(
			tx,
			ctx,
			super::ActiveDedupe {
				task_name: &task_name,
				dedupe_key: &dedupe_key,
			},
		)
		.await?;
	}
	Ok(())
}

pub(in crate::queue) fn cancel_pending_job_sql(layout: &PgLayout) -> AuditedSql {
	audited_sql!(
		"target AS MATERIALIZED (\
			SELECT id,format_version,status FROM {jobs} WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea AND EXISTS (SELECT 1 FROM eligible) FOR UPDATE\
		), cancelled AS (\
			DELETE FROM {jobs} j USING target t WHERE j.id OPERATOR(pg_catalog.=) t.id \
			AND t.format_version OPERATOR(pg_catalog.<=) {maximum} AND t.status OPERATOR(pg_catalog.=) {pending} RETURNING j.id\
		), outcome AS (SELECT format_version,status,EXISTS(SELECT 1 FROM cancelled) FROM target \
		UNION ALL SELECT format_version,status,FALSE FROM {history} WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			AND status OPERATOR(pg_catalog.<>) {letter} AND NOT EXISTS (SELECT 1 FROM target)) \
		SELECT outcome.*,FALSE,CASE WHEN outcome.format_version IS NULL THEN EXISTS (\
			SELECT 1 FROM {jobs} WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea) ELSE FALSE END, admission.* \
		FROM admission LEFT JOIN outcome ON TRUE",
		jobs = &layout.queue_jobs,
		history = &layout.queue_history,
		maximum = &c::MAX_SUPPORTED_FORMAT_VERSION,
		pending = &c::QUEUE_JOB_STATUS_CODE_PENDING,
		letter = &c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER,
	)
}

// A replay has a new ID and creation time. Operator retry retains both. Lock
// history first and remove it only after successful acquisition of the active
// deduplication key, including races invisible in the statement snapshot.
pub(in crate::queue) fn restore_job_sql(layout: &PgLayout) -> AuditedSql {
	audited_sql!(
		"target AS MATERIALIZED (\
			SELECT * FROM {history} WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
				AND ((status OPERATOR(pg_catalog.=) {letter}) OPERATOR(pg_catalog.=) ($2::pg_catalog.bytea IS NOT NULL)) AND EXISTS (SELECT 1 FROM eligible) FOR UPDATE\
		), now_ts AS MATERIALIZED (SELECT {clock} AS ts FROM target), restored AS (\
			INSERT INTO {jobs}(id, format_version, task_name, status, schema_identifier, schema_version, payload_format, priority, dead_letter_policy, \
				payload, dedupe_key, run_at_or_after, retry_count, max_retries, timeout_kind, timeout_micros, created_at, updated_at) \
			SELECT COALESCE($2::pg_catalog.bytea,id), {version}, task_name, {pending}, schema_identifier, schema_version, payload_format, priority, dead_letter_policy, \
				payload, dedupe_key, COALESCE($3::pg_catalog.int8, ts), 0, max_retries, timeout_kind, timeout_micros, \
				CASE WHEN $2::pg_catalog.bytea IS NULL THEN created_at ELSE ts END, ts \
			FROM target CROSS JOIN now_ts WHERE format_version OPERATOR(pg_catalog.<=) {maximum} \
				AND (status OPERATOR(pg_catalog.=) {failed} OR status OPERATOR(pg_catalog.=) {letter}) \
			ON CONFLICT (task_name COLLATE pg_catalog.\"C\", dedupe_key COLLATE pg_catalog.\"C\") WHERE dedupe_key IS NOT NULL \
			DO NOTHING RETURNING id\
		), released AS (\
			DELETE FROM {history} WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea AND EXISTS (SELECT 1 FROM restored) RETURNING id\
		), outcome AS (SELECT format_version,status,EXISTS (SELECT 1 FROM released),NOT EXISTS (SELECT 1 FROM restored) FROM target \
		UNION ALL SELECT format_version,status,FALSE,FALSE FROM {jobs} WHERE $2::pg_catalog.bytea IS NULL \
			AND id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea AND NOT EXISTS (SELECT 1 FROM target)) \
		SELECT outcome.*,CASE WHEN $2::pg_catalog.bytea IS NULL AND outcome.format_version IS NULL THEN EXISTS (\
			SELECT 1 FROM {history} WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			  AND status OPERATOR(pg_catalog.<>) {letter}) ELSE FALSE END, admission.* \
		FROM admission LEFT JOIN outcome ON TRUE",
		clock = &PgClockMicrosSql,
		jobs = &layout.queue_jobs,
		history = &layout.queue_history,
		version = &write_format_version(),
		maximum = &c::MAX_SUPPORTED_FORMAT_VERSION,
		pending = &c::QUEUE_JOB_STATUS_CODE_PENDING,
		failed = &c::QUEUE_JOB_STATUS_CODE_FAILED,
		letter = &c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER,
	)
}

pub(in crate::queue) fn delete_dead_letter_sql(layout: &PgLayout) -> AuditedSql {
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let dead_letter_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER);
	audited_sql!(
		"target AS (\
			SELECT id, format_version \
			FROM {jobs} \
			WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			  AND status OPERATOR(pg_catalog.=) {dead_letter_i4} \
			AND EXISTS (SELECT 1 FROM eligible) FOR UPDATE\
		), \
		del AS (\
			DELETE FROM {jobs} j \
			USING target t \
			WHERE j.id OPERATOR(pg_catalog.=) t.id \
			  AND t.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND t.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			RETURNING j.id\
		) \
		SELECT t.format_version, EXISTS (SELECT 1 FROM del) AS deleted, admission.* FROM admission LEFT JOIN target t ON TRUE",
		jobs = &layout.queue_history,
		max_format_version = &max_format_version,
		dead_letter_i4 = &dead_letter_i4,
	)
}

pub(in crate::queue) fn pause_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let domain = c::COUNTER_DOMAIN_QUEUE_PAUSE;
	audited_sql!(
		"ins AS (\
			INSERT INTO {counters} AS tbl (domain, key, format_version, value, updated_at) \
			SELECT {domain}, $1::pg_catalog.text, {format_version}, $2::pg_catalog.int8, {clock} FROM eligible \
			ON CONFLICT (domain, key) DO UPDATE SET \
				format_version = EXCLUDED.format_version, \
				value = tbl.value OPERATOR(pg_catalog.|) EXCLUDED.value, \
				updated_at = EXCLUDED.updated_at \
			WHERE (tbl.value OPERATOR(pg_catalog.&) EXCLUDED.value) OPERATOR(pg_catalog.<>) EXCLUDED.value \
			  AND tbl.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND tbl.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			RETURNING format_version\
		) \
		SELECT (SELECT format_version FROM ins \
		UNION ALL \
		SELECT format_version FROM {counters} \
		WHERE NOT EXISTS (SELECT 1 FROM ins) \
		  AND domain OPERATOR(pg_catalog.=) {domain} \
		  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\"), admission.* FROM admission",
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
		"target AS MATERIALIZED (\
			SELECT domain, key, format_version, value, \
				value OPERATOR(pg_catalog.&) (OPERATOR(pg_catalog.~) $2::pg_catalog.int8) AS remaining \
			FROM {counters} WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			AND EXISTS (SELECT 1 FROM eligible) FOR UPDATE\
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
		) SELECT (SELECT format_version FROM target), admission.* FROM admission",
		counters = &layout.counters,
		domain = &c::COUNTER_DOMAIN_QUEUE_PAUSE,
		max_format_version = &c::MAX_SUPPORTED_FORMAT_VERSION,
		clock = &PgClockMicrosSql,
	)
}

pub(in crate::queue) fn reclaim_stale_sql(layout: &PgLayout) -> AuditedSql {
	audited_sql!(
		"now_ts AS MATERIALIZED (SELECT {clock} AS ts FROM eligible), locked AS MATERIALIZED (\
			SELECT c.id, GREATEST(c.format_version,j.format_version) AS format_version, \
				c.execution_started_at IS NOT NULL AS started, j.retry_count, j.max_retries, j.dead_letter_policy \
			FROM {claims} c JOIN {jobs} j ON j.id OPERATOR(pg_catalog.=) c.id \
			WHERE c.recover_after OPERATOR(pg_catalog.<) (SELECT ts FROM now_ts) \
				AND j.status OPERATOR(pg_catalog.=) {running} \
			ORDER BY c.recover_after,c.id LIMIT $1::pg_catalog.int8 FOR UPDATE OF c,j SKIP LOCKED\
		), unsupported AS (\
			SELECT format_version FROM locked WHERE format_version OPERATOR(pg_catalog.>) {maximum}\
		), decisions AS MATERIALIZED (\
			SELECT l.id, l.started AND l.retry_count OPERATOR(pg_catalog.>=) l.max_retries AS terminal, \
				l.dead_letter_policy OPERATOR(pg_catalog.=) {move_policy} AS to_letter, \
				CASE WHEN l.started AND l.retry_count OPERATOR(pg_catalog.<) {max_count} THEN l.retry_count OPERATOR(pg_catalog.+) 1 ELSE l.retry_count END AS retries, \
				CASE WHEN NOT l.started THEN j.last_error \
					WHEN j.last_error IS NULL THEN $2::pg_catalog.text \
					WHEN j.last_error COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $2::pg_catalog.text COLLATE pg_catalog.\"C\" \
					  OR pg_catalog.right(j.last_error,pg_catalog.length($3::pg_catalog.text)) COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text COLLATE pg_catalog.\"C\" THEN j.last_error \
					ELSE j.last_error OPERATOR(pg_catalog.||) $3::pg_catalog.text END AS diagnostic, \
				pg_catalog.row_number() OVER (ORDER BY l.id) AS ordinal \
			FROM locked l JOIN {jobs} j ON j.id OPERATOR(pg_catalog.=) l.id WHERE NOT EXISTS(SELECT 1 FROM unsupported)\
		), retried AS (\
			UPDATE {jobs} j SET format_version={version},status={pending},retry_count=d.retries,last_error=d.diagnostic,updated_at=ts \
			FROM decisions d CROSS JOIN now_ts WHERE j.id OPERATOR(pg_catalog.=) d.id AND NOT d.terminal RETURNING j.id\
		), released AS (\
			DELETE FROM {claims} c USING retried r WHERE c.id OPERATOR(pg_catalog.=) r.id RETURNING c.id\
		), finished AS (\
			DELETE FROM {jobs} j USING decisions d WHERE j.id OPERATOR(pg_catalog.=) d.id AND d.terminal \
			RETURNING j.*,d.retries,d.diagnostic,d.to_letter,d.ordinal\
		), archived AS (\
			INSERT INTO {history}(id,format_version,task_name,status,schema_identifier,schema_version,payload_format,priority,dead_letter_policy, \
				payload,dedupe_key,run_at_or_after,retry_count,max_retries,timeout_kind,timeout_micros,last_error,created_at,updated_at, \
				finished_at,original_job_id,dead_letter_reason) \
			SELECT CASE WHEN to_letter THEN ids.letter_id ELSE id END,{version},task_name,CASE WHEN to_letter THEN {letter} ELSE {failed} END, \
				schema_identifier,schema_version,payload_format,priority,dead_letter_policy,payload,dedupe_key,run_at_or_after, \
				retries,max_retries,timeout_kind,timeout_micros,diagnostic,created_at,ts,ts, \
				CASE WHEN to_letter THEN id END,CASE WHEN to_letter THEN {reason} END \
			FROM finished LEFT JOIN pg_catalog.unnest($4::pg_catalog.bytea[]) WITH ORDINALITY AS ids(letter_id,ordinal) ON ids.ordinal OPERATOR(pg_catalog.=) finished.ordinal \
			CROSS JOIN now_ts RETURNING id\
		) SELECT (SELECT pg_catalog.count(*) FROM released) OPERATOR(pg_catalog.+) (SELECT pg_catalog.count(*) FROM archived), \
			(SELECT format_version FROM unsupported LIMIT 1), admission.* FROM admission",
		clock = &PgStatementMicrosSql,
		claims = &layout.queue_claims,
		jobs = &layout.queue_jobs,
		history = &layout.queue_history,
		maximum = &c::MAX_SUPPORTED_FORMAT_VERSION,
		version = &write_format_version(),
		max_count = &i32::MAX,
		pending = &c::QUEUE_JOB_STATUS_CODE_PENDING,
		running = &c::QUEUE_JOB_STATUS_CODE_RUNNING,
		failed = &c::QUEUE_JOB_STATUS_CODE_FAILED,
		letter = &c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER,
		move_policy = &c::QUEUE_DEAD_LETTER_POLICY_MOVE_TO_DEAD_LETTERS,
		reason = &c::QUEUE_DEAD_LETTER_REASON_CODE_EXECUTION_EXPIRED,
	)
}

pub(in crate::queue) fn cleanup_sql(layout: &PgLayout) -> AuditedSql {
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let completed_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_COMPLETED);
	let failed_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_FAILED);
	let dead_letter_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER);
	audited_sql!(
		"now_ts AS MATERIALIZED (SELECT {clock} AS ts FROM eligible), \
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
		SELECT totals.*, (SELECT format_version FROM unsupported LIMIT 1), admission.* \
		FROM admission CROSS JOIN (SELECT \
			pg_catalog.count(*) FILTER (WHERE status OPERATOR(pg_catalog.=) {completed_i4}), \
			pg_catalog.count(*) FILTER (WHERE status OPERATOR(pg_catalog.=) {failed_i4}), \
			pg_catalog.count(*) FILTER (WHERE status OPERATOR(pg_catalog.=) {dead_letter_i4}) FROM deleted) totals",
		clock = &PgStatementMicrosSql,
		jobs = &layout.queue_history,
		max_format_version = &max_format_version,
		completed_i4 = &completed_i4,
		failed_i4 = &failed_i4,
		dead_letter_i4 = &dead_letter_i4,
	)
}
