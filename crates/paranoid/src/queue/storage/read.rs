//! Single-statement V2 read operations for [`PgQueueReader`](crate::queue::PgQueueReader).

use crate::installation::mode::RuntimeMode;
use std::collections::BTreeMap;
use std::num::NonZeroU32;

use crate::contract::constants as c;
use crate::db::{AuditedSql, AuditedSqlBuilder, Read, Tx, owned_portable_query};
use crate::error::ParanoidError;
use crate::installation::format_fence::check_row_format_version;
use crate::installation::layout::{PgLayout, V1LegacyLayout};

use super::{
	col, decode_dead_letter_row, decode_job_row, pause_scope_key, v1_dead_letter_to_public,
	v1_job_to_public,
};
use crate::queue::handle::{
	PgJobTaskFilter, PgListDeadLettersResult, PgListJobsResult, PgQueuePause, PgQueuePauseTarget,
};
use crate::queue::job_model::{DeadLetterId, DeadLetterJob, Job, JobId, JobStatus};

/// Reads one job by ID in a single `SELECT` in steady-state `V2Native`.
pub(in crate::queue) async fn get_job(
	tx: &mut Tx<'_, Read>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
	job_id: JobId,
) -> Result<Option<Job>, ParanoidError> {
	if tx.storage_mode() == RuntimeMode::V1Coexisting {
		let found =
			crate::upgrade::from_v1::queue::get_job_in_v1(tx, v1_layout, job_id.into_bytes())
				.await
				.map_err(ParanoidError::from)?;
		return found
			.map(|(job, payload_json)| v1_job_to_public(job, payload_json, tx.v1_queue_recovery()))
			.transpose();
	}

	if tx.storage_mode() == RuntimeMode::V2Migrating {
		let found =
			crate::upgrade::from_v1::queue::get_job_in_v1(tx, v1_layout, job_id.into_bytes())
				.await
				.map_err(ParanoidError::from)?;
		if let Some((job, payload_json)) = found {
			return v1_job_to_public(job, payload_json, tx.v1_queue_recovery()).map(Some);
		}
	}
	let sql = get_job_sql(layout);
	let row = tx
		.fetch_optional(
			c::QUEUE_READ_JOBS_LABEL,
			owned_portable_query(&sql).bind_validated(job_id.as_bytes().as_slice()),
		)
		.await
		.map_err(ParanoidError::from)?;
	if let Some(row) = row {
		return decode_job_row(&row, 0, c::QUEUE_READ_JOBS_LABEL, sql.as_str()).map(Some);
	}

	Ok(None)
}

/// Lists jobs matching `options` in ascending `id` order in a single `SELECT`.
pub(in crate::queue) async fn list_jobs(
	tx: &mut Tx<'_, Read>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
	options: &crate::queue::PgListJobsOptions,
) -> Result<PgListJobsResult, ParanoidError> {
	let mut status_codes = Vec::with_capacity(4);
	let mut status_strs = Vec::with_capacity(4);
	for status in JobStatus::ALL {
		if options.statuses.contains(&status) {
			status_codes.push(status.to_code());
			status_strs.push(status.as_str());
		}
	}
	if status_codes.is_empty() {
		return Ok(PgListJobsResult {
			jobs: Vec::new(),
			next_cursor_id: None,
		});
	}
	let task_name = match &options.task {
		PgJobTaskFilter::AllTasks => None,
		PgJobTaskFilter::Task(name) => Some(name.as_str()),
	};
	let cursor_array = options.cursor_id.map(JobId::into_bytes);
	let fetch_limit = i64::from(options.limit.get()) + 1;
	let page_limit = options.limit.get() as usize;

	if tx.storage_mode() == RuntimeMode::V1Coexisting {
		let rows = crate::upgrade::from_v1::queue::list_jobs_in_v1(
			tx,
			v1_layout,
			&status_strs,
			task_name,
			cursor_array,
			fetch_limit,
		)
		.await
		.map_err(ParanoidError::from)?;
		let has_more = rows.len() > page_limit;
		let mut jobs = Vec::with_capacity(rows.len().min(page_limit));
		for (job, payload_json) in rows.into_iter().take(page_limit) {
			jobs.push(v1_job_to_public(job, payload_json, tx.v1_queue_recovery())?);
		}
		let next_cursor_id = has_more.then(|| jobs.last().map(|job| job.id)).flatten();
		return Ok(PgListJobsResult {
			jobs,
			next_cursor_id,
		});
	}

	let legacy_rows = if tx.storage_mode() == RuntimeMode::V2Migrating {
		Some(
			crate::upgrade::from_v1::queue::list_jobs_in_v1(
				tx,
				v1_layout,
				&status_strs,
				task_name,
				cursor_array,
				fetch_limit,
			)
			.await
			.map_err(ParanoidError::from)?,
		)
	} else {
		None
	};

	let cursor_bytes = options
		.cursor_id
		.as_ref()
		.map(|id| id.as_bytes().as_slice());

	let sql = list_jobs_sql(
		layout,
		&status_codes,
		task_name.is_some(),
		cursor_bytes.is_some(),
	);
	let mut query = owned_portable_query(&sql);
	if let Some(task_name) = task_name {
		query = query.bind_validated(task_name);
	}
	if let Some(cursor_bytes) = cursor_bytes {
		query = query.bind_validated(cursor_bytes);
	}
	let rows = tx
		.fetch_all(c::QUEUE_READ_JOBS_LABEL, query.bind_validated(fetch_limit))
		.await
		.map_err(ParanoidError::from)?;

	if let Some(v1_rows) = legacy_rows {
		let mut merged: BTreeMap<JobId, Job> = BTreeMap::new();
		for row in &rows {
			let job = decode_job_row(row, 0, c::QUEUE_READ_JOBS_LABEL, sql.as_str())?;
			merged.entry(job.id).or_insert(job);
		}

		for (job, payload_json) in v1_rows {
			let job = v1_job_to_public(job, payload_json, tx.v1_queue_recovery())?;
			merged.entry(job.id).or_insert(job);
		}
		let has_more = merged.len() > page_limit;
		let jobs: Vec<Job> = merged.into_values().take(page_limit).collect();
		let next_cursor_id = has_more.then(|| jobs.last().map(|job| job.id)).flatten();
		return Ok(PgListJobsResult {
			jobs,
			next_cursor_id,
		});
	}

	let has_more = rows.len() > page_limit;
	let mut jobs = Vec::with_capacity(rows.len().min(page_limit));
	for (index, row) in rows.iter().enumerate() {
		let job = decode_job_row(row, 0, c::QUEUE_READ_JOBS_LABEL, sql.as_str())?;
		if index < page_limit {
			jobs.push(job);
		}
	}
	let next_cursor_id = if has_more {
		jobs.last().map(|job| job.id)
	} else {
		None
	};
	Ok(PgListJobsResult {
		jobs,
		next_cursor_id,
	})
}

/// Reads one dead letter by ID in a single `SELECT`.
pub(in crate::queue) async fn get_dead_letter(
	tx: &mut Tx<'_, Read>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
	dead_letter_id: DeadLetterId,
) -> Result<Option<DeadLetterJob>, ParanoidError> {
	if tx.storage_mode() == RuntimeMode::V1Coexisting {
		let found = crate::upgrade::from_v1::queue::get_dead_letter_in_v1(
			tx,
			v1_layout,
			dead_letter_id.into_bytes(),
		)
		.await
		.map_err(ParanoidError::from)?;
		return found
			.map(|job| v1_dead_letter_to_public(job, tx.v1_queue_recovery()))
			.transpose();
	}

	if tx.storage_mode() == RuntimeMode::V2Migrating {
		let found = crate::upgrade::from_v1::queue::get_dead_letter_in_v1(
			tx,
			v1_layout,
			dead_letter_id.into_bytes(),
		)
		.await
		.map_err(ParanoidError::from)?;
		if let Some(job) = found {
			return v1_dead_letter_to_public(job, tx.v1_queue_recovery()).map(Some);
		}
	}
	let sql = get_dead_letter_sql(layout);
	let row = tx
		.fetch_optional(
			c::QUEUE_LIST_DEAD_LETTERS_LABEL,
			owned_portable_query(&sql).bind_validated(dead_letter_id.as_bytes().as_slice()),
		)
		.await
		.map_err(ParanoidError::from)?;
	if let Some(row) = row {
		return decode_dead_letter_row(&row, c::QUEUE_LIST_DEAD_LETTERS_LABEL, sql.as_str())
			.map(Some);
	}

	Ok(None)
}

/// Lists dead letters in ascending `id` order in a single `SELECT`.
pub(in crate::queue) async fn list_dead_letters(
	tx: &mut Tx<'_, Read>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
	limit: NonZeroU32,
	cursor_id: Option<DeadLetterId>,
) -> Result<PgListDeadLettersResult, ParanoidError> {
	let cursor_array = cursor_id.map(DeadLetterId::into_bytes);
	let fetch_limit = i64::from(limit.get()) + 1;
	let page_limit = limit.get() as usize;

	if tx.storage_mode() == RuntimeMode::V1Coexisting {
		let rows = crate::upgrade::from_v1::queue::list_dead_letters_in_v1(
			tx,
			v1_layout,
			cursor_array,
			fetch_limit,
		)
		.await
		.map_err(ParanoidError::from)?;
		let has_more = rows.len() > page_limit;
		let mut dead_letters = Vec::with_capacity(rows.len().min(page_limit));
		for dead_letter in rows.into_iter().take(page_limit) {
			dead_letters.push(v1_dead_letter_to_public(
				dead_letter,
				tx.v1_queue_recovery(),
			)?);
		}
		let next_cursor_id = has_more
			.then(|| dead_letters.last().map(|item| item.id))
			.flatten();
		return Ok(PgListDeadLettersResult {
			dead_letters,
			next_cursor_id,
		});
	}

	let legacy_rows = if tx.storage_mode() == RuntimeMode::V2Migrating {
		Some(
			crate::upgrade::from_v1::queue::list_dead_letters_in_v1(
				tx,
				v1_layout,
				cursor_array,
				fetch_limit,
			)
			.await
			.map_err(ParanoidError::from)?,
		)
	} else {
		None
	};

	let cursor_bytes = cursor_id.as_ref().map(|id| id.as_bytes().as_slice());

	let sql = list_dead_letters_sql(layout, cursor_bytes.is_some());
	let mut query = owned_portable_query(&sql);
	if let Some(cursor_bytes) = cursor_bytes {
		query = query.bind_validated(cursor_bytes);
	}
	let rows = tx
		.fetch_all(
			c::QUEUE_LIST_DEAD_LETTERS_LABEL,
			query.bind_validated(fetch_limit),
		)
		.await
		.map_err(ParanoidError::from)?;

	if let Some(v1_rows) = legacy_rows {
		let mut merged: BTreeMap<DeadLetterId, DeadLetterJob> = BTreeMap::new();
		for row in &rows {
			let item = decode_dead_letter_row(row, c::QUEUE_LIST_DEAD_LETTERS_LABEL, sql.as_str())?;
			merged.entry(item.id).or_insert(item);
		}

		for dead_letter in v1_rows {
			let item = v1_dead_letter_to_public(dead_letter, tx.v1_queue_recovery())?;
			merged.entry(item.id).or_insert(item);
		}
		let has_more = merged.len() > page_limit;
		let dead_letters: Vec<DeadLetterJob> = merged.into_values().take(page_limit).collect();
		let next_cursor_id = has_more
			.then(|| dead_letters.last().map(|item| item.id))
			.flatten();
		return Ok(PgListDeadLettersResult {
			dead_letters,
			next_cursor_id,
		});
	}

	let has_more = rows.len() > page_limit;
	let mut dead_letters = Vec::with_capacity(rows.len().min(page_limit));
	for (index, row) in rows.iter().enumerate() {
		let item = decode_dead_letter_row(row, c::QUEUE_LIST_DEAD_LETTERS_LABEL, sql.as_str())?;
		if index < page_limit {
			dead_letters.push(item);
		}
	}
	let next_cursor_id = if has_more {
		dead_letters.last().map(|item| item.id)
	} else {
		None
	};
	Ok(PgListDeadLettersResult {
		dead_letters,
		next_cursor_id,
	})
}

pub(in crate::queue) async fn pause_state(
	tx: &mut Tx<'_, Read>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
	target: &PgQueuePauseTarget,
) -> Result<Option<PgQueuePause>, ParanoidError> {
	if tx.storage_mode() != RuntimeMode::V2Native {
		let task = match target {
			PgQueuePauseTarget::Queue => None,
			PgQueuePauseTarget::Task(task) => Some(task.as_str()),
		};
		let paused = crate::upgrade::from_v1::queue::is_paused_in_v1(tx, v1_layout, task).await?;
		if paused || tx.storage_mode() == RuntimeMode::V1Coexisting {
			return Ok(paused.then_some(PgQueuePause::Both));
		}
	}
	let scope_key = pause_scope_key(target);
	let sql = pause_state_sql(layout);
	let row = tx
		.fetch_optional(
			c::QUEUE_PAUSE_LABEL,
			owned_portable_query(&sql).bind_validated(scope_key.as_str()),
		)
		.await
		.map_err(ParanoidError::from)?;
	if let Some(row) = row {
		let format_version: i16 = col(&row, 0, c::QUEUE_PAUSE_LABEL, sql.as_str())?;
		check_row_format_version(format_version)?;
		let value: i64 = col(&row, 1, c::QUEUE_PAUSE_LABEL, sql.as_str())?;
		return Ok(Some(match value {
			c::QUEUE_PAUSE_ENQUEUE => PgQueuePause::Enqueue,
			c::QUEUE_PAUSE_CLAIMS => PgQueuePause::Claims,
			c::QUEUE_PAUSE_BOTH => PgQueuePause::Both,
			_ => return Err(ParanoidError::invalid_state("unrecognized queue pause")),
		}));
	}
	Ok(None)
}

// ---------------------------------------------------------------------------
// Audited SQL builders (pure, unit-testable)
// ---------------------------------------------------------------------------

pub(in crate::queue) fn get_job_sql(layout: &PgLayout) -> AuditedSql {
	let mut query = AuditedSqlBuilder::new();
	push_job_source(&mut query, layout, true);
	query.push_text(" WHERE j.id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea UNION ALL ");
	push_job_source(&mut query, layout, false);
	query.push_text(
		" WHERE j.id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea AND j.status OPERATOR(pg_catalog.<>) ",
	);
	query.push_argument(&c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER);
	query.finish()
}

// The same projection is used for point reads and each ordered listing branch.
// A left join makes a malformed running row fail decoding rather than disappear.
fn push_job_source(builder: &mut AuditedSqlBuilder, layout: &PgLayout, active: bool) {
	builder.push_text("SELECT j.id, ");
	builder.push_text(if active {
		"GREATEST(j.format_version, claim.format_version) AS format_version, "
	} else {
		"j.format_version, "
	});
	builder.push_text("j.task_name, j.status, j.payload, j.dedupe_key, j.run_at_or_after, j.retry_count, j.max_retries, j.timeout_kind, j.timeout_micros, ");
	builder.push_text(if active {
		"claim.worker_owner_id, claim.claimed_at, claim.execution_started_at, claim.execution_heartbeat_at, NULL::pg_catalog.int8 AS finished_at, \
		j.last_error, j.created_at, GREATEST(j.updated_at, claim.execution_heartbeat_at) AS updated_at, "
	} else {
		"NULL::pg_catalog.text, NULL::pg_catalog.int8, NULL::pg_catalog.int8, NULL::pg_catalog.int8, j.finished_at, j.last_error, j.created_at, j.updated_at, "
	});
	builder.push_text(
		"j.schema_identifier, j.schema_version, j.payload_format, j.priority, j.dead_letter_policy, ",
	);
	if active {
		builder.push_text("claim.stale_threshold_micros FROM ");
		builder.push_argument(&layout.queue_jobs);
		builder.push_text(" j LEFT JOIN ");
		builder.push_argument(&layout.queue_claims);
		builder.push_text(" claim ON claim.id OPERATOR(pg_catalog.=) j.id");
	} else {
		builder.push_text("NULL::pg_catalog.int8 FROM ");
		builder.push_argument(&layout.queue_history);
		builder.push_text(" j");
	}
}

pub(in crate::queue) fn list_jobs_sql(
	layout: &PgLayout,
	status_codes: &[i16],
	has_task: bool,
	has_cursor: bool,
) -> AuditedSql {
	let mut next_param = 1_usize;
	let task_param = has_task.then(|| {
		let param_index = next_param;
		next_param += 1;
		param_index
	});
	let cursor_param = has_cursor.then(|| {
		let param_index = next_param;
		next_param += 1;
		param_index
	});
	let limit_param = next_param;

	let mut sql = AuditedSqlBuilder::new();
	let push_status_branch = |builder: &mut AuditedSqlBuilder, status_code: i16| {
		let status_i4 = i32::from(status_code);
		push_job_source(
			builder,
			layout,
			matches!(
				status_code,
				c::QUEUE_JOB_STATUS_CODE_PENDING | c::QUEUE_JOB_STATUS_CODE_RUNNING
			),
		);
		builder.push_text(" WHERE ");
		if let Some(task_p) = task_param {
			builder.push_text("task_name COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) ");
			builder.push_parameter(task_p);
			builder.push_text("::pg_catalog.text COLLATE pg_catalog.\"C\" AND ");
		}
		builder.push_text("status OPERATOR(pg_catalog.=) ");
		builder.push_argument(&status_i4);
		if let Some(cursor_p) = cursor_param {
			builder.push_text(" AND j.id OPERATOR(pg_catalog.>) ");
			builder.push_parameter(cursor_p);
			builder.push_text("::pg_catalog.bytea");
		}
		builder.push_text(" ORDER BY j.id USING OPERATOR(pg_catalog.<) LIMIT ");
		builder.push_parameter(limit_param);
		builder.push_text("::pg_catalog.int8");
	};

	// Case 1: Single status -> direct ordered index scan on `(status, id)` or `(task_name, status, id)`.
	if status_codes.len() == 1 {
		push_status_branch(&mut sql, status_codes[0]);
		return sql.finish();
	}

	// Case 2: Multiple statuses -> per-status bounded ordered index scans merged by `id` (never
	// scans dead-letter rows with `status = 4`).
	sql.push_text("SELECT * FROM (");
	for (index, &status_code) in status_codes.iter().enumerate() {
		if index > 0 {
			sql.push_text(" UNION ALL ");
		}
		sql.push_text("(");
		push_status_branch(&mut sql, status_code);
		sql.push_text(")");
	}
	sql.push_text(") AS merged ORDER BY id USING OPERATOR(pg_catalog.<) LIMIT ");
	sql.push_parameter(limit_param);
	sql.push_text("::pg_catalog.int8");
	sql.finish()
}

pub(in crate::queue) fn get_dead_letter_sql(layout: &PgLayout) -> AuditedSql {
	let dead_letter_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER);
	audited_sql!(
		"SELECT \
			id, format_version, original_job_id, task_name, payload, dedupe_key, \
			retry_count, max_retries, timeout_kind, timeout_micros, \
			last_error, dead_letter_reason, finished_at, created_at, schema_identifier, schema_version, payload_format, priority, dead_letter_policy \
		FROM {jobs} \
		WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
		  AND status OPERATOR(pg_catalog.=) {dead_letter_i4}",
		jobs = &layout.queue_history,
		dead_letter_i4 = &dead_letter_i4,
	)
}

pub(in crate::queue) fn list_dead_letters_sql(layout: &PgLayout, has_cursor: bool) -> AuditedSql {
	let dead_letter_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER);
	if has_cursor {
		audited_sql!(
			"SELECT \
				id, format_version, original_job_id, task_name, payload, dedupe_key, \
				retry_count, max_retries, timeout_kind, timeout_micros, \
				last_error, dead_letter_reason, finished_at, created_at, schema_identifier, schema_version, payload_format, priority, dead_letter_policy \
			FROM {jobs} \
			WHERE status OPERATOR(pg_catalog.=) {dead_letter_i4} \
			  AND id OPERATOR(pg_catalog.>) $1::pg_catalog.bytea \
			ORDER BY id USING OPERATOR(pg_catalog.<) \
			LIMIT $2::pg_catalog.int8",
			jobs = &layout.queue_history,
			dead_letter_i4 = &dead_letter_i4,
		)
	} else {
		audited_sql!(
			"SELECT \
				id, format_version, original_job_id, task_name, payload, dedupe_key, \
				retry_count, max_retries, timeout_kind, timeout_micros, \
				last_error, dead_letter_reason, finished_at, created_at, schema_identifier, schema_version, payload_format, priority, dead_letter_policy \
			FROM {jobs} \
			WHERE status OPERATOR(pg_catalog.=) {dead_letter_i4} \
			ORDER BY id USING OPERATOR(pg_catalog.<) \
			LIMIT $1::pg_catalog.int8",
			jobs = &layout.queue_history,
			dead_letter_i4 = &dead_letter_i4,
		)
	}
}

pub(in crate::queue) fn pause_state_sql(layout: &PgLayout) -> AuditedSql {
	let domain = c::COUNTER_DOMAIN_QUEUE_PAUSE;
	audited_sql!(
		"SELECT format_version, value \
		FROM {counters} \
		WHERE domain OPERATOR(pg_catalog.=) {domain} \
		  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\"",
		counters = &layout.counters,
		domain = &domain,
	)
}
