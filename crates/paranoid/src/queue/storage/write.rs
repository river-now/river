//! Single-statement V2 write operations for `paranoid_queue_jobs`.

use crate::contract::constants as c;
use crate::db::audited_sql::{PgClockMicrosSql, PgStatementMicrosSql};
use crate::db::bytea::Bytea;
use crate::db::{AuditedSql, Tx, Write, owned_portable_query};
use crate::error::ParanoidError;
use crate::installation::QueueDeadLetterPolicy;
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::PgLayout;
use crate::installation::mode::RuntimeMode;
use crate::queue::job_model::HeartbeatOutcome;

use super::{
	RetryConsumption, ReturnPendingFilter, col, decode_claimed_job_row, decode_sortable_id,
	map_v1_owned_update, maybe_lazy_migrate_active_dedupe, maybe_lazy_migrate_due_jobs,
	maybe_lazy_migrate_job, maybe_lazy_migrate_jobs, maybe_lazy_migrate_pauses,
	task_pause_scope_key, v1_job_to_claimed,
};
use crate::queue::claim_token::WorkerClaimToken;
use crate::queue::job_model::{
	ClaimReceipt, ClaimedJob, DeadLetterId, DeadLetterReason, EnqueueResult, JobId, OwnedJobUpdate,
};
use crate::queue::names::{TaskName, WorkerOwnerId};
use crate::queue::preparation::PreparedEnqueueRequest;

const MAX_ENQUEUE_DEDUPE_RACE_ATTEMPTS: usize = 8;

/// Enqueues one prepared job in a single SQL statement in steady-state `V2Native`.
pub(in crate::queue) async fn enqueue(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	request: &PreparedEnqueueRequest,
) -> Result<EnqueueResult, ParanoidError> {
	if tx.storage_mode() == RuntimeMode::V1Coexisting {
		let v1_timeout = match request.timeout.to_columns() {
			Ok((c::QUEUE_TIMEOUT_KIND_DURATION, Some(micros))) => {
				crate::upgrade::from_v1::codec::V1NewJobTimeout::ExpiresAfterMicros(micros)
			}
			Ok((c::QUEUE_TIMEOUT_KIND_NONE, None)) => {
				crate::upgrade::from_v1::codec::V1NewJobTimeout::NoTimeout
			}
			_ => {
				return Err(ParanoidError::invalid_state(
					"prepared job timeout is not storable",
				));
			}
		};
		match crate::upgrade::from_v1::queue::enqueue_in_v1(
			tx,
			ctx,
			request.task_name.as_str(),
			request.payload_json.as_bytes(),
			request.max_retries,
			v1_timeout,
			request.run_at_or_after.map(|at| at.as_unix_micros()),
			request.dedupe_key.as_ref().map(|dk| dk.as_str()),
		)
		.await
		.map_err(ParanoidError::from)?
		{
			crate::upgrade::from_v1::queue::V1EnqueueOutcome::Enqueued {
				job_id: job_id_bytes,
				deduplicated,
			} => {
				let job_id = decode_sortable_id(job_id_bytes.to_vec(), "v1 enqueued job id")?;
				return Ok(EnqueueResult {
					job_id,
					deduplicated,
				});
			}
			crate::upgrade::from_v1::queue::V1EnqueueOutcome::QueuePaused => {
				return Err(ParanoidError::queue_paused());
			}
			crate::upgrade::from_v1::queue::V1EnqueueOutcome::TaskPaused => {
				return Err(ParanoidError::task_paused());
			}
			crate::upgrade::from_v1::queue::V1EnqueueOutcome::Cutover => {}
		}
	}

	maybe_lazy_migrate_pauses(tx, ctx, [None, Some(request.task_name.as_str())]).await?;
	if let Some(dedupe_key) = &request.dedupe_key {
		maybe_lazy_migrate_active_dedupe(tx, ctx, request.task_name.as_str(), dedupe_key.as_str())
			.await?;
	}

	let (timeout_kind, timeout_micros) = request
		.timeout
		.to_columns()
		.map_err(|_| ParanoidError::invalid_state("prepared job timeout is not storable"))?;
	let max_retries = i32::try_from(request.max_retries)
		.map_err(|_| ParanoidError::invalid_state("prepared max_retries exceeds int4"))?;
	let run_at_or_after = request.run_at_or_after.map(|at| at.as_unix_micros());
	let task_pause_scope = task_pause_scope_key(&request.task_name);

	let Some(dedupe_key) = &request.dedupe_key else {
		let sql = enqueue_plain_sql(&ctx.layout);
		let rows = tx
			.fetch_all(
				c::QUEUE_ENQUEUE_LABEL,
				owned_portable_query(&sql)
					.bind_validated(c::QUEUE_PAUSE_GLOBAL_SCOPE_KEY)
					.bind_validated(task_pause_scope.as_str())
					.bind_validated(request.job_id.as_bytes().as_slice())
					.bind_validated(request.task_name.as_str())
					.bind_validated(request.payload_json.as_bytes())
					.bind_validated(run_at_or_after)
					.bind_validated(max_retries)
					.bind_validated(timeout_kind)
					.bind_validated(timeout_micros),
			)
			.await
			.map_err(ParanoidError::from)?;

		let mut saw_global_pause = false;
		let mut saw_task_pause = false;
		let mut inserted_id: Option<JobId> = None;

		for row in &rows {
			let kind: i16 = col(row, 0, c::QUEUE_ENQUEUE_LABEL, sql.as_str())?;
			let format_version: i16 = col(row, 2, c::QUEUE_ENQUEUE_LABEL, sql.as_str())?;
			check_row_format_version(format_version)?;
			match kind {
				0 => {
					let raw_id: Option<Bytea> = col(row, 1, c::QUEUE_ENQUEUE_LABEL, sql.as_str())?;
					let bytes = raw_id
						.ok_or_else(|| {
							ParanoidError::invalid_state("enqueue insert row missing id")
						})?
						.0;
					inserted_id = Some(decode_sortable_id(bytes, "enqueued job id")?);
				}
				1 => {
					let scope: Option<String> = col(row, 3, c::QUEUE_ENQUEUE_LABEL, sql.as_str())?;
					if scope.as_deref() == Some(c::QUEUE_PAUSE_GLOBAL_SCOPE_KEY) {
						saw_global_pause = true;
					} else {
						saw_task_pause = true;
					}
				}
				other => {
					return Err(ParanoidError::invalid_state(format!(
						"unexpected enqueue result kind {other}"
					)));
				}
			}
		}

		if saw_global_pause {
			return Err(ParanoidError::queue_paused());
		}
		if saw_task_pause {
			return Err(ParanoidError::task_paused());
		}
		let job_id = inserted_id.ok_or_else(|| {
			ParanoidError::invalid_state("plain enqueue returned neither job nor pause")
		})?;
		return Ok(EnqueueResult {
			job_id,
			deduplicated: false,
		});
	};

	let sql = enqueue_deduped_sql(&ctx.layout);
	for _ in 0..MAX_ENQUEUE_DEDUPE_RACE_ATTEMPTS {
		let rows = tx
			.fetch_all(
				c::QUEUE_ENQUEUE_LABEL,
				owned_portable_query(&sql)
					.bind_validated(c::QUEUE_PAUSE_GLOBAL_SCOPE_KEY)
					.bind_validated(task_pause_scope.as_str())
					.bind_validated(request.job_id.as_bytes().as_slice())
					.bind_validated(request.task_name.as_str())
					.bind_validated(request.payload_json.as_bytes())
					.bind_validated(dedupe_key.as_str())
					.bind_validated(run_at_or_after)
					.bind_validated(max_retries)
					.bind_validated(timeout_kind)
					.bind_validated(timeout_micros),
			)
			.await
			.map_err(ParanoidError::from)?;

		if rows.is_empty() {
			// Concurrent transaction inserted a conflicting active dedupe key after this
			// statement's snapshot began; retry the single-statement CTE cleanly.
			continue;
		}

		let mut saw_global_pause = false;
		let mut saw_task_pause = false;
		let mut outcome: Option<(JobId, bool)> = None;

		for row in &rows {
			let kind: i16 = col(row, 0, c::QUEUE_ENQUEUE_LABEL, sql.as_str())?;
			let format_version: i16 = col(row, 2, c::QUEUE_ENQUEUE_LABEL, sql.as_str())?;
			check_row_format_version(format_version)?;
			match kind {
				0 | 2 => {
					let raw_id: Option<Bytea> = col(row, 1, c::QUEUE_ENQUEUE_LABEL, sql.as_str())?;
					let bytes = raw_id
						.ok_or_else(|| {
							ParanoidError::invalid_state("deduped enqueue row missing id")
						})?
						.0;
					let id = decode_sortable_id(bytes, "enqueued job id")?;
					outcome = Some((id, kind == 2));
				}
				1 => {
					let scope: Option<String> = col(row, 3, c::QUEUE_ENQUEUE_LABEL, sql.as_str())?;
					if scope.as_deref() == Some(c::QUEUE_PAUSE_GLOBAL_SCOPE_KEY) {
						saw_global_pause = true;
					} else {
						saw_task_pause = true;
					}
				}
				other => {
					return Err(ParanoidError::invalid_state(format!(
						"unexpected deduped enqueue result kind {other}"
					)));
				}
			}
		}

		if saw_global_pause {
			return Err(ParanoidError::queue_paused());
		}
		if saw_task_pause {
			return Err(ParanoidError::task_paused());
		}
		if let Some((job_id, deduplicated)) = outcome {
			return Ok(EnqueueResult {
				job_id,
				deduplicated,
			});
		}
	}

	Err(ParanoidError::conflict(
		"concurrent queue operations exhausted retry attempts",
	))
}

/// Batch-claims up to `tokens.len()` due pending jobs matching `task_names` in one SQL statement.
pub(in crate::queue) async fn claim_due(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	task_names: &[TaskName],
	owner: &WorkerOwnerId,
	tokens: &[WorkerClaimToken],
) -> Result<Vec<ClaimedJob>, ParanoidError> {
	if task_names.is_empty() || tokens.is_empty() {
		return Ok(Vec::new());
	}

	if tx.storage_mode() == RuntimeMode::V1Coexisting {
		let task_name_strs: Vec<&str> = task_names.iter().map(TaskName::as_str).collect();
		match crate::upgrade::from_v1::queue::claim_due_in_v1(
			tx,
			ctx,
			&task_name_strs,
			owner,
			tokens,
		)
		.await
		.map_err(ParanoidError::from)?
		{
			crate::upgrade::from_v1::queue::V1ClaimOutcome::Claimed(items) => {
				let mut claimed = Vec::with_capacity(items.len());
				for (job, payload_json) in items {
					claimed.push(v1_job_to_claimed(job, payload_json)?);
				}
				return Ok(claimed);
			}
			crate::upgrade::from_v1::queue::V1ClaimOutcome::Cutover => {}
		}
	}

	maybe_lazy_migrate_pauses(
		tx,
		ctx,
		std::iter::once(None).chain(task_names.iter().map(|task| Some(task.as_str()))),
	)
	.await?;
	maybe_lazy_migrate_due_jobs(tx, ctx, task_names, tokens.len()).await?;

	let limit = i32::try_from(tokens.len())
		.map_err(|_| ParanoidError::invalid_state("claim batch limit exceeds int4"))?;
	let mut pause_scope_keys = Vec::with_capacity(task_names.len() + 1);
	pause_scope_keys.push(c::QUEUE_PAUSE_GLOBAL_SCOPE_KEY.to_owned());
	let mut task_name_strings = Vec::with_capacity(task_names.len());
	for task_name in task_names {
		pause_scope_keys.push(task_pause_scope_key(task_name));
		task_name_strings.push(task_name.as_str().to_owned());
	}
	let token_hashes: Vec<Vec<u8>> = tokens.iter().map(|t| t.hash().to_vec()).collect();

	let single_task = task_names.len() == 1;
	let sql = claim_due_sql(&ctx.layout, single_task);
	let query = owned_portable_query(&sql)
		.bind_validated(pause_scope_keys)
		.bind_validated(c::QUEUE_PAUSE_GLOBAL_SCOPE_KEY)
		.bind_validated(c::QUEUE_PAUSE_TASK_SCOPE_PREFIX);
	let query = if single_task {
		query.bind_validated(task_names[0].as_str())
	} else {
		query.bind_validated(task_name_strings)
	};
	let rows = tx
		.fetch_all(
			c::QUEUE_CLAIM_DUE_LABEL,
			query
				.bind_validated(limit)
				.bind_validated(owner.as_str())
				.bind_validated(token_hashes),
		)
		.await
		.map_err(ParanoidError::from)?;

	let mut claimed = Vec::with_capacity(rows.len());
	for row in &rows {
		let row_kind: i16 = col(row, 0, c::QUEUE_CLAIM_DUE_LABEL, sql.as_str())?;
		match row_kind {
			c::QUEUE_CLAIM_ROW_KIND_CLAIMED => {
				claimed.push(decode_claimed_job_row(
					row,
					1,
					tokens,
					c::QUEUE_CLAIM_DUE_LABEL,
					sql.as_str(),
				)?);
			}
			c::QUEUE_CLAIM_ROW_KIND_UNSUPPORTED_PAUSE | c::QUEUE_CLAIM_ROW_KIND_UNSUPPORTED_JOB => {
				let format_version: i16 = col(row, 2, c::QUEUE_CLAIM_DUE_LABEL, sql.as_str())?;
				check_row_format_version(format_version)?;
				return Err(ParanoidError::invalid_state(
					"claim_due reported an unsupported row marker with a supported format_version",
				));
			}
			other => {
				return Err(ParanoidError::invalid_state(format!(
					"unexpected claim_due row kind {other}"
				)));
			}
		}
	}
	Ok(claimed)
}

/// Marks a claimed running job as started in one SQL statement.
pub(in crate::queue) async fn start_execution(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	claim: &ClaimedJob,
) -> Result<OwnedJobUpdate<()>, ParanoidError> {
	if let Some(outcome) = map_v1_owned_update(
		crate::upgrade::from_v1::queue::start_execution_in_v1(
			tx,
			ctx,
			claim.job_id().into_bytes(),
			claim.claim_token().as_bytes(),
			claim.worker_owner_id().as_str(),
		)
		.await?,
	) {
		return Ok(outcome);
	}
	maybe_lazy_migrate_job(tx, ctx, claim.job_id()).await?;

	let sql = start_execution_sql(&ctx.layout);
	execute_owned_unit_update(tx, sql, c::QUEUE_START_EXECUTION_LABEL, claim).await
}

/// Refreshes a claimed running job's execution heartbeat monotonically in one SQL statement.
pub(in crate::queue) async fn heartbeat(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	claim: &ClaimedJob,
) -> Result<OwnedJobUpdate<()>, ParanoidError> {
	if let Some(outcome) = map_v1_owned_update(
		crate::upgrade::from_v1::queue::heartbeat_in_v1(
			tx,
			ctx,
			claim.job_id().into_bytes(),
			claim.claim_token().as_bytes(),
			claim.worker_owner_id().as_str(),
		)
		.await?,
	) {
		return Ok(outcome);
	}
	maybe_lazy_migrate_job(tx, ctx, claim.job_id()).await?;

	let sql = heartbeat_sql(&ctx.layout);
	execute_owned_unit_update(tx, sql, c::QUEUE_HEARTBEAT_LABEL, claim).await
}

/// Renews available claims and reports renewal, contention, or ownership loss for each claim.
pub(in crate::queue) async fn heartbeat_batch(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	claims: &[&ClaimReceipt],
) -> Result<Vec<HeartbeatOutcome>, ParanoidError> {
	if claims.is_empty() {
		return Ok(Vec::new());
	}
	let mut outcomes = vec![HeartbeatOutcome::NotHeld; claims.len()];
	if tx.storage_mode() != RuntimeMode::V2Native {
		let legacy_claims: Vec<_> = claims
			.iter()
			.map(|c| {
				(
					c.job_id().into_bytes(),
					*c.claim_token().as_bytes(),
					c.worker_owner_id().as_str(),
				)
			})
			.collect();
		if tx.storage_mode() == RuntimeMode::V1Coexisting {
			return Ok(crate::upgrade::from_v1::queue::heartbeat_available_jobs(
				tx,
				&ctx.v1_layout,
				&legacy_claims,
			)
			.await?);
		}
		if tx.storage_mode() == RuntimeMode::V2Migrating {
			outcomes = crate::upgrade::from_v1::queue::heartbeat_available_jobs(
				tx,
				&ctx.v1_layout,
				&legacy_claims,
			)
			.await?;
		}
	}
	let job_ids: Vec<Vec<u8>> = claims
		.iter()
		.map(|claim| claim.job_id().as_bytes().to_vec())
		.collect();
	let token_hashes: Vec<Vec<u8>> = claims
		.iter()
		.map(|claim| claim.claim_token().hash().to_vec())
		.collect();
	let owners: Vec<String> = claims
		.iter()
		.map(|claim| claim.worker_owner_id().as_str().to_owned())
		.collect();

	let sql = heartbeat_batch_sql(&ctx.layout);
	let rows = tx
		.fetch_all(
			c::QUEUE_HEARTBEAT_LABEL,
			owned_portable_query(&sql)
				.bind_validated(job_ids)
				.bind_validated(token_hashes)
				.bind_validated(owners),
		)
		.await
		.map_err(ParanoidError::from)?;

	for row in &rows {
		let kind: i16 = col(row, 0, c::QUEUE_HEARTBEAT_LABEL, sql.as_str())?;
		if kind == 1 {
			let format_version: i16 = col(row, 2, c::QUEUE_HEARTBEAT_LABEL, sql.as_str())?;
			check_row_format_version(format_version)?;
			return Err(ParanoidError::invalid_state(
				"batch heartbeat reported an unsupported row marker with a supported format_version",
			));
		}
		let request_ordinal: i64 = col(row, 1, c::QUEUE_HEARTBEAT_LABEL, sql.as_str())?;
		let index = request_ordinal
			.checked_sub(1)
			.and_then(|index| usize::try_from(index).ok())
			.ok_or_else(|| {
				ParanoidError::invalid_state("batch heartbeat returned out-of-range ordinality")
			})?;
		let slot = outcomes.get_mut(index).ok_or_else(|| {
			ParanoidError::invalid_state("batch heartbeat ordinality exceeded batch size")
		})?;
		*slot = match kind {
			0 => HeartbeatOutcome::Renewed,
			2 => HeartbeatOutcome::Contended,
			_ => {
				return Err(ParanoidError::invalid_state(
					"unrecognized batch heartbeat result",
				));
			}
		};
	}
	Ok(outcomes)
}

pub(in crate::queue) async fn complete_with<R, E>(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	claim: &ClaimedJob,
	finalize_fn: impl AsyncFnOnce(&mut Tx<'_, Write>) -> Result<R, E>,
) -> Result<R, crate::TaskError<E>> {
	match complete(tx, ctx, claim).await? {
		OwnedJobUpdate::NotRunning => Err(crate::TaskError::ClaimLost),
		OwnedJobUpdate::Applied(()) => finalize_fn(tx).await.map_err(crate::TaskError::callback),
	}
}

/// Marks a claimed running job completed in one SQL statement.
pub(in crate::queue) async fn complete(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	claim: &ClaimedJob,
) -> Result<OwnedJobUpdate<()>, ParanoidError> {
	if let Some(outcome) = map_v1_owned_update(
		crate::upgrade::from_v1::queue::complete_in_v1(
			tx,
			ctx,
			claim.job_id().into_bytes(),
			claim.job().task_name.as_str(),
			claim.job().dedupe_key.as_ref().map(|dk| dk.as_str()),
			claim.claim_token().as_bytes(),
			claim.worker_owner_id().as_str(),
		)
		.await?,
	) {
		return Ok(outcome);
	}
	maybe_lazy_migrate_job(tx, ctx, claim.job_id()).await?;

	let sql = complete_sql(&ctx.layout);
	execute_owned_unit_update(tx, sql, c::QUEUE_COMPLETE_LABEL, claim).await
}

/// Returns one claimed running job to `Pending` in one SQL statement.
pub(in crate::queue) async fn return_pending(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	claim: &ClaimedJob,
	filter: ReturnPendingFilter,
) -> Result<OwnedJobUpdate<()>, ParanoidError> {
	if let Some(outcome) = map_v1_owned_update(
		crate::upgrade::from_v1::queue::return_pending_in_v1(
			tx,
			ctx,
			claim.job_id().into_bytes(),
			claim.claim_token().as_bytes(),
			claim.worker_owner_id().as_str(),
			filter,
		)
		.await?,
	) {
		return Ok(outcome);
	}
	maybe_lazy_migrate_job(tx, ctx, claim.job_id()).await?;

	let sql = return_pending_sql(&ctx.layout, filter);
	execute_owned_unit_update(tx, sql, c::QUEUE_RETURN_PENDING_LABEL, claim).await
}

/// Returns a batch of claimed running jobs to `Pending` in one set-based SQL statement.
pub(in crate::queue) async fn return_claims_batch(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	claims: &[ClaimReceipt],
	filter: ReturnPendingFilter,
) -> Result<u64, ParanoidError> {
	if claims.is_empty() {
		return Ok(0);
	}
	if tx.storage_mode() == RuntimeMode::V1Coexisting {
		let v1_claims: Vec<([u8; 16], [u8; 32], &str)> = claims
			.iter()
			.map(|c| {
				(
					c.job_id().into_bytes(),
					*c.claim_token().as_bytes(),
					c.worker_owner_id().as_str(),
				)
			})
			.collect();
		if let Some(count) =
			crate::upgrade::from_v1::queue::return_claims_batch_in_v1(tx, ctx, &v1_claims, filter)
				.await?
		{
			return Ok(count);
		}
	}
	maybe_lazy_migrate_jobs(tx, ctx, claims).await?;

	let job_ids: Vec<Vec<u8>> = claims
		.iter()
		.map(|c| c.job_id().as_bytes().to_vec())
		.collect();
	let token_hashes: Vec<Vec<u8>> = claims
		.iter()
		.map(|c| c.claim_token().hash().to_vec())
		.collect();
	let owners: Vec<String> = claims
		.iter()
		.map(|c| c.worker_owner_id().as_str().to_owned())
		.collect();

	let sql = return_claims_batch_sql(&ctx.layout, filter);
	let rows = tx
		.fetch_all(
			c::QUEUE_RETURN_PENDING_LABEL,
			owned_portable_query(&sql)
				.bind_validated(job_ids)
				.bind_validated(token_hashes)
				.bind_validated(owners),
		)
		.await
		.map_err(ParanoidError::from)?;

	decode_batch_count_and_format_check(&rows, c::QUEUE_RETURN_PENDING_LABEL, sql.as_str())
}

/// Schedules a claimed running job for retry in one SQL statement.
pub(in crate::queue) async fn schedule_retry(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	claim: &ClaimedJob,
	new_retry_count: u32,
	delay_micros: i64,
	error_msg: &str,
) -> Result<OwnedJobUpdate<()>, ParanoidError> {
	let new_retry_count_i32 = i32::try_from(new_retry_count)
		.map_err(|_| ParanoidError::overflow("queue retry count overflowed int4"))?;
	if let Some(outcome) = map_v1_owned_update(
		crate::upgrade::from_v1::queue::schedule_retry_in_v1(
			tx,
			ctx,
			claim.job_id().into_bytes(),
			claim.claim_token().as_bytes(),
			claim.worker_owner_id().as_str(),
			new_retry_count_i32,
			delay_micros,
			error_msg,
		)
		.await?,
	) {
		return Ok(outcome);
	}
	maybe_lazy_migrate_job(tx, ctx, claim.job_id()).await?;

	let claim_token_hash = claim.claim_token().hash();
	let sql = schedule_retry_sql(&ctx.layout);
	let row = tx
		.fetch_optional(
			c::QUEUE_SCHEDULE_RETRY_LABEL,
			owned_portable_query(&sql)
				.bind_validated(claim.job_id().as_bytes().as_slice())
				.bind_validated(claim_token_hash.as_slice())
				.bind_validated(claim.worker_owner_id().as_str())
				.bind_validated(delay_micros)
				.bind_validated(new_retry_count_i32)
				.bind_validated(error_msg),
		)
		.await
		.map_err(ParanoidError::from)?;

	decode_owned_update_row(row, c::QUEUE_SCHEDULE_RETRY_LABEL, sql.as_str())
}

/// Terminally fails a claimed running job in one SQL statement:
/// - Under [`QueueDeadLetterPolicy::KeepFailed`]: marks `status = Failed` in `paranoid_queue_jobs`.
/// - Under [`QueueDeadLetterPolicy::MoveToDeadLetters`]: updates the row in place to
///   `status = DeadLetter` with a fresh `DeadLetterId` and `original_job_id = old_id`.
pub(in crate::queue) async fn fail(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	claim: &ClaimedJob,
	error_msg: &str,
	retry_consumption: RetryConsumption,
	dead_letter_reason: DeadLetterReason,
	dead_letter_id: Option<DeadLetterId>,
) -> Result<OwnedJobUpdate<Option<DeadLetterId>>, ParanoidError> {
	let increment_retry = matches!(retry_consumption, RetryConsumption::ConsumeAttempt);
	match crate::upgrade::from_v1::queue::fail_in_v1(
		tx,
		ctx,
		claim.job_id().into_bytes(),
		claim.job().task_name.as_str(),
		claim.job().dedupe_key.as_ref().map(|dk| dk.as_str()),
		claim.claim_token().as_bytes(),
		claim.worker_owner_id().as_str(),
		error_msg,
		increment_retry,
		dead_letter_reason.to_code(),
		dead_letter_id.map(DeadLetterId::into_bytes),
	)
	.await?
	{
		crate::upgrade::from_v1::queue::V1FailOutcome::Applied(dead_letter_bytes) => {
			let dead_letter = dead_letter_bytes
				.map(|bytes| decode_sortable_id(bytes.to_vec(), "v1 dead letter id"))
				.transpose()?;
			return Ok(OwnedJobUpdate::Applied(dead_letter));
		}
		crate::upgrade::from_v1::queue::V1FailOutcome::NotRunning => {
			return Ok(OwnedJobUpdate::NotRunning);
		}
		crate::upgrade::from_v1::queue::V1FailOutcome::Cutover => {}
	}
	maybe_lazy_migrate_job(tx, ctx, claim.job_id()).await?;

	let claim_token_hash = claim.claim_token().hash();
	match ctx.queue_recovery.dead_letters() {
		QueueDeadLetterPolicy::KeepFailed => {
			let sql = fail_keep_sql(&ctx.layout);
			let row = tx
				.fetch_optional(
					c::QUEUE_FAIL_LABEL,
					owned_portable_query(&sql)
						.bind_validated(claim.job_id().as_bytes().as_slice())
						.bind_validated(claim_token_hash.as_slice())
						.bind_validated(claim.worker_owner_id().as_str())
						.bind_validated(error_msg)
						.bind_validated(increment_retry),
				)
				.await
				.map_err(ParanoidError::from)?;
			match decode_owned_update_row(row, c::QUEUE_FAIL_LABEL, sql.as_str())? {
				OwnedJobUpdate::Applied(()) => Ok(OwnedJobUpdate::Applied(None)),
				OwnedJobUpdate::NotRunning => Ok(OwnedJobUpdate::NotRunning),
			}
		}
		QueueDeadLetterPolicy::MoveToDeadLetters => {
			let dead_letter_id = match dead_letter_id {
				Some(id) => id,
				None => DeadLetterId::generate().map_err(|error| {
					ParanoidError::internal_with_source(
						"queue dead-letter id generation failed",
						error,
					)
				})?,
			};
			let sql = fail_move_to_dead_letter_sql(&ctx.layout);
			let row = tx
				.fetch_optional(
					c::QUEUE_FAIL_LABEL,
					owned_portable_query(&sql)
						.bind_validated(claim.job_id().as_bytes().as_slice())
						.bind_validated(claim_token_hash.as_slice())
						.bind_validated(claim.worker_owner_id().as_str())
						.bind_validated(error_msg)
						.bind_validated(increment_retry)
						.bind_validated(dead_letter_id.as_bytes().as_slice())
						.bind_validated(dead_letter_reason.to_code()),
				)
				.await
				.map_err(ParanoidError::from)?;
			match decode_owned_update_row(row, c::QUEUE_FAIL_LABEL, sql.as_str())? {
				OwnedJobUpdate::Applied(()) => Ok(OwnedJobUpdate::Applied(Some(dead_letter_id))),
				OwnedJobUpdate::NotRunning => Ok(OwnedJobUpdate::NotRunning),
			}
		}
	}
}

async fn execute_owned_unit_update(
	tx: &mut Tx<'_, Write>,
	sql: AuditedSql,
	label: &'static str,
	claim: &ClaimedJob,
) -> Result<OwnedJobUpdate<()>, ParanoidError> {
	let claim_token_hash = claim.claim_token().hash();
	let row = tx
		.fetch_optional(
			label,
			owned_portable_query(&sql)
				.bind_validated(claim.job_id().as_bytes().as_slice())
				.bind_validated(claim_token_hash.as_slice())
				.bind_validated(claim.worker_owner_id().as_str()),
		)
		.await
		.map_err(ParanoidError::from)?;

	decode_owned_update_row(row, label, sql.as_str())
}

fn decode_owned_update_row(
	row: Option<sqlx::postgres::PgRow>,
	label: &'static str,
	statement: &str,
) -> Result<OwnedJobUpdate<()>, ParanoidError> {
	let Some(row) = row else {
		return Ok(OwnedJobUpdate::NotRunning);
	};
	let format_version: i16 = col(&row, 0, label, statement)?;
	check_row_format_version(format_version)?;
	let applied: bool = col(&row, 1, label, statement)?;
	if applied {
		Ok(OwnedJobUpdate::Applied(()))
	} else {
		Ok(OwnedJobUpdate::NotRunning)
	}
}

fn decode_batch_count_and_format_check(
	rows: &[sqlx::postgres::PgRow],
	label: &'static str,
	statement: &str,
) -> Result<u64, ParanoidError> {
	let mut count = 0_u64;
	for row in rows {
		let kind: i16 = col(row, 0, label, statement)?;
		if kind != 0 {
			let format_version: i16 = col(row, 2, label, statement)?;
			check_row_format_version(format_version)?;
			return Err(ParanoidError::invalid_state(
				"batch return reported an unsupported row marker with a supported format_version",
			));
		}
		let raw_count: i64 = col(row, 1, label, statement)?;
		count = u64::try_from(raw_count)
			.map_err(|_| ParanoidError::invalid_state("batch return count was negative"))?;
	}
	Ok(count)
}

// ---------------------------------------------------------------------------
// Audited SQL builders (pure, unit-testable)
// ---------------------------------------------------------------------------

pub(in crate::queue) fn enqueue_plain_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let pause_domain = c::COUNTER_DOMAIN_QUEUE_PAUSE;
	let pending_i2 = c::QUEUE_JOB_STATUS_CODE_PENDING;
	audited_sql!(
		"WITH now_ts AS (SELECT {clock} AS ts), \
		pause_rows AS (\
			SELECT key, format_version \
			FROM {counters} \
			WHERE domain OPERATOR(pg_catalog.=) {pause_domain} \
			  AND (key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			   OR key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $2::pg_catalog.text COLLATE pg_catalog.\"C\") \
			  AND ((value OPERATOR(pg_catalog.&) {operation}) OPERATOR(pg_catalog.<>) 0::pg_catalog.int8 \
			   OR format_version OPERATOR(pg_catalog.<) 1 \
			   OR format_version OPERATOR(pg_catalog.>) {max_format_version})\
		), \
		ins AS (\
			INSERT INTO {jobs} (\
				id, format_version, task_name, status, payload, dedupe_key, \
				run_at_or_after, retry_count, max_retries, timeout_kind, timeout_micros, \
				created_at, updated_at\
			) \
			SELECT \
				$3::pg_catalog.bytea, \
				{format_version}, \
				$4::pg_catalog.text, \
				{pending_i2}, \
				$5::pg_catalog.bytea, \
				NULL::pg_catalog.text, \
				COALESCE($6::pg_catalog.int8, now_ts.ts), \
				0::pg_catalog.int4, \
				$7::pg_catalog.int4, \
				$8::pg_catalog.int2, \
				$9::pg_catalog.int8, \
				now_ts.ts, \
				now_ts.ts \
			FROM now_ts \
			WHERE NOT EXISTS (SELECT 1 FROM pause_rows) \
			RETURNING id, format_version\
		) \
		SELECT 0::pg_catalog.int2 AS kind, id, format_version, NULL::pg_catalog.text AS pause_scope FROM ins \
		UNION ALL \
		SELECT 1::pg_catalog.int2 AS kind, NULL::pg_catalog.bytea AS id, format_version, key AS pause_scope FROM pause_rows",
		clock = &PgStatementMicrosSql,
		counters = &layout.counters,
		pause_domain = &pause_domain,
		operation = &c::QUEUE_PAUSE_ENQUEUE,
		max_format_version = &max_format_version,
		jobs = &layout.queue_jobs,
		format_version = &format_version,
		pending_i2 = &pending_i2,
	)
}

pub(in crate::queue) fn enqueue_deduped_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let pause_domain = c::COUNTER_DOMAIN_QUEUE_PAUSE;
	let pending_i2 = c::QUEUE_JOB_STATUS_CODE_PENDING;
	let pending_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_PENDING);
	let running_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_RUNNING);
	audited_sql!(
		"WITH now_ts AS (SELECT {clock} AS ts), \
		pause_rows AS (\
			SELECT key, format_version \
			FROM {counters} \
			WHERE domain OPERATOR(pg_catalog.=) {pause_domain} \
			  AND (key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			   OR key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $2::pg_catalog.text COLLATE pg_catalog.\"C\") \
			  AND ((value OPERATOR(pg_catalog.&) {operation}) OPERATOR(pg_catalog.<>) 0::pg_catalog.int8 \
			   OR format_version OPERATOR(pg_catalog.<) 1 \
			   OR format_version OPERATOR(pg_catalog.>) {max_format_version})\
		), \
		ins AS (\
			INSERT INTO {jobs} (\
				id, format_version, task_name, status, payload, dedupe_key, \
				run_at_or_after, retry_count, max_retries, timeout_kind, timeout_micros, \
				created_at, updated_at\
			) \
			SELECT \
				$3::pg_catalog.bytea, \
				{format_version}, \
				$4::pg_catalog.text, \
				{pending_i2}, \
				$5::pg_catalog.bytea, \
				$6::pg_catalog.text, \
				COALESCE($7::pg_catalog.int8, now_ts.ts), \
				0::pg_catalog.int4, \
				$8::pg_catalog.int4, \
				$9::pg_catalog.int2, \
				$10::pg_catalog.int8, \
				now_ts.ts, \
				now_ts.ts \
			FROM now_ts \
			WHERE NOT EXISTS (SELECT 1 FROM pause_rows) \
			ON CONFLICT (task_name COLLATE pg_catalog.\"C\", dedupe_key COLLATE pg_catalog.\"C\") \
			WHERE dedupe_key IS NOT NULL AND (status OPERATOR(pg_catalog.=) {pending_i4} OR status OPERATOR(pg_catalog.=) {running_i4}) \
			DO NOTHING \
			RETURNING id, format_version\
		) \
		SELECT 0::pg_catalog.int2 AS kind, id, format_version, NULL::pg_catalog.text AS pause_scope FROM ins \
		UNION ALL \
		SELECT 1::pg_catalog.int2 AS kind, NULL::pg_catalog.bytea AS id, format_version, key AS pause_scope FROM pause_rows \
		UNION ALL \
		SELECT 2::pg_catalog.int2 AS kind, id, format_version, NULL::pg_catalog.text AS pause_scope \
		FROM {jobs} \
		WHERE NOT EXISTS (SELECT 1 FROM pause_rows) \
		  AND NOT EXISTS (SELECT 1 FROM ins) \
		  AND task_name COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $4::pg_catalog.text COLLATE pg_catalog.\"C\" \
		  AND dedupe_key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $6::pg_catalog.text COLLATE pg_catalog.\"C\" \
		  AND (status OPERATOR(pg_catalog.=) {pending_i4} OR status OPERATOR(pg_catalog.=) {running_i4})",
		clock = &PgStatementMicrosSql,
		counters = &layout.counters,
		pause_domain = &pause_domain,
		operation = &c::QUEUE_PAUSE_ENQUEUE,
		max_format_version = &max_format_version,
		jobs = &layout.queue_jobs,
		format_version = &format_version,
		pending_i2 = &pending_i2,
		pending_i4 = &pending_i4,
		running_i4 = &running_i4,
	)
}

pub(in crate::queue) fn claim_due_sql(layout: &PgLayout, single_task: bool) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let pause_domain = c::COUNTER_DOMAIN_QUEUE_PAUSE;
	let pending_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_PENDING);
	let running_i2 = c::QUEUE_JOB_STATUS_CODE_RUNNING;
	let row_kind_claimed = c::QUEUE_CLAIM_ROW_KIND_CLAIMED;
	let row_kind_unsupported_pause = c::QUEUE_CLAIM_ROW_KIND_UNSUPPORTED_PAUSE;
	let row_kind_unsupported_job = c::QUEUE_CLAIM_ROW_KIND_UNSUPPORTED_JOB;
	if single_task {
		return audited_sql!(
			"WITH now_ts AS (SELECT {clock} AS ts), \
			pause_rows AS (\
				SELECT key, format_version \
				FROM {counters} \
				WHERE domain OPERATOR(pg_catalog.=) {pause_domain} \
				  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) ANY($1::pg_catalog.text[]) \
				  AND ((value OPERATOR(pg_catalog.&) {operation}) OPERATOR(pg_catalog.<>) 0::pg_catalog.int8 \
				   OR format_version OPERATOR(pg_catalog.<) 1 \
				   OR format_version OPERATOR(pg_catalog.>) {max_format_version})\
			), \
			locked AS (\
				SELECT j.id, j.format_version, j.run_at_or_after \
				FROM {jobs} j \
				WHERE NOT EXISTS (\
					SELECT 1 FROM pause_rows p \
					WHERE p.key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $2::pg_catalog.text COLLATE pg_catalog.\"C\" \
					   OR p.key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) ($3::pg_catalog.text OPERATOR(pg_catalog.||) $4::pg_catalog.text) COLLATE pg_catalog.\"C\" \
					   OR p.format_version OPERATOR(pg_catalog.<) 1 \
					   OR p.format_version OPERATOR(pg_catalog.>) {max_format_version}\
				) \
				  AND j.status OPERATOR(pg_catalog.=) {pending_i4} \
				  AND j.task_name COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $4::pg_catalog.text COLLATE pg_catalog.\"C\" \
				  AND j.run_at_or_after OPERATOR(pg_catalog.<=) (SELECT ts FROM now_ts) \
				ORDER BY j.run_at_or_after ASC, j.id ASC \
				LIMIT $5::pg_catalog.int4 \
				FOR UPDATE OF j SKIP LOCKED\
			), \
			unsupported_locked AS (\
				SELECT format_version \
				FROM locked \
				WHERE format_version OPERATOR(pg_catalog.<) 1 \
				   OR format_version OPERATOR(pg_catalog.>) {max_format_version}\
			), \
			numbered AS (\
				SELECT id, pg_catalog.row_number() OVER (ORDER BY run_at_or_after ASC, id ASC) AS rn \
				FROM locked\
			), \
			tokens AS (\
				SELECT token_hash, ordinality AS rn \
				FROM pg_catalog.unnest($7::pg_catalog.bytea[]) WITH ORDINALITY AS t(token_hash, ordinality)\
			), \
			updated AS (\
				UPDATE {jobs} j \
				SET status = {running_i2}, \
				    format_version = {format_version}, \
				    worker_owner_id = $6::pg_catalog.text, \
				    claim_token_hash = t.token_hash, \
				    claimed_at = now_ts.ts, \
				    execution_started_at = NULL::pg_catalog.int8, \
				    execution_heartbeat_at = now_ts.ts, \
				    finished_at = NULL::pg_catalog.int8, \
				    updated_at = now_ts.ts \
				FROM numbered n \
				JOIN tokens t ON t.rn OPERATOR(pg_catalog.=) n.rn \
				CROSS JOIN now_ts \
				WHERE j.id OPERATOR(pg_catalog.=) n.id \
				  AND NOT EXISTS (SELECT 1 FROM unsupported_locked) \
				  AND NOT EXISTS (\
					SELECT 1 FROM pause_rows p \
					WHERE p.format_version OPERATOR(pg_catalog.<) 1 \
					   OR p.format_version OPERATOR(pg_catalog.>) {max_format_version}\
				) \
				RETURNING \
					j.id, j.format_version, j.task_name, j.status, j.payload, j.dedupe_key, \
					j.run_at_or_after, j.retry_count, j.max_retries, j.timeout_kind, j.timeout_micros, \
					j.worker_owner_id, j.claimed_at, j.execution_started_at, j.execution_heartbeat_at, \
					j.finished_at, j.last_error, j.created_at, j.updated_at, n.rn AS token_ordinality\
			) \
			SELECT \
				{row_kind_claimed} AS row_kind, \
				id, format_version, task_name, status, payload, dedupe_key, \
				run_at_or_after, retry_count, max_retries, timeout_kind, timeout_micros, \
				worker_owner_id, claimed_at, execution_started_at, execution_heartbeat_at, \
				finished_at, last_error, created_at, updated_at, token_ordinality \
			FROM updated \
			UNION ALL \
			SELECT \
				{row_kind_unsupported_pause} AS row_kind, \
				NULL::pg_catalog.bytea, format_version, NULL::pg_catalog.text, NULL::pg_catalog.int2, \
				NULL::pg_catalog.bytea, NULL::pg_catalog.text, NULL::pg_catalog.int8, \
				NULL::pg_catalog.int4, NULL::pg_catalog.int4, NULL::pg_catalog.int2, \
				NULL::pg_catalog.int8, NULL::pg_catalog.text, NULL::pg_catalog.int8, \
				NULL::pg_catalog.int8, NULL::pg_catalog.int8, NULL::pg_catalog.int8, \
				NULL::pg_catalog.text, NULL::pg_catalog.int8, NULL::pg_catalog.int8, \
				NULL::pg_catalog.int8 \
			FROM pause_rows \
			WHERE format_version OPERATOR(pg_catalog.<) 1 \
			   OR format_version OPERATOR(pg_catalog.>) {max_format_version} \
			UNION ALL \
			SELECT \
				{row_kind_unsupported_job} AS row_kind, \
				NULL::pg_catalog.bytea, format_version, NULL::pg_catalog.text, NULL::pg_catalog.int2, \
				NULL::pg_catalog.bytea, NULL::pg_catalog.text, NULL::pg_catalog.int8, \
				NULL::pg_catalog.int4, NULL::pg_catalog.int4, NULL::pg_catalog.int2, \
				NULL::pg_catalog.int8, NULL::pg_catalog.text, NULL::pg_catalog.int8, \
				NULL::pg_catalog.int8, NULL::pg_catalog.int8, NULL::pg_catalog.int8, \
				NULL::pg_catalog.text, NULL::pg_catalog.int8, NULL::pg_catalog.int8, \
				NULL::pg_catalog.int8 \
			FROM unsupported_locked \
			ORDER BY row_kind DESC, run_at_or_after ASC, id ASC",
			clock = &PgStatementMicrosSql,
			counters = &layout.counters,
			pause_domain = &pause_domain,
			operation = &c::QUEUE_PAUSE_CLAIMS,
			jobs = &layout.queue_jobs,
			format_version = &format_version,
			max_format_version = &max_format_version,
			pending_i4 = &pending_i4,
			running_i2 = &running_i2,
			row_kind_claimed = &row_kind_claimed,
			row_kind_unsupported_pause = &row_kind_unsupported_pause,
			row_kind_unsupported_job = &row_kind_unsupported_job,
		);
	}
	audited_sql!(
		"WITH now_ts AS (SELECT {clock} AS ts), \
		pause_rows AS (\
			SELECT key, format_version \
			FROM {counters} \
			WHERE domain OPERATOR(pg_catalog.=) {pause_domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) ANY($1::pg_catalog.text[]) \
			  AND ((value OPERATOR(pg_catalog.&) {operation}) OPERATOR(pg_catalog.<>) 0::pg_catalog.int8 \
			   OR format_version OPERATOR(pg_catalog.<) 1 \
			   OR format_version OPERATOR(pg_catalog.>) {max_format_version})\
		), \
		locked AS (\
			SELECT j.id, j.format_version, j.run_at_or_after \
			FROM {jobs} j \
			WHERE NOT EXISTS (\
				SELECT 1 FROM pause_rows p \
				WHERE p.key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $2::pg_catalog.text COLLATE pg_catalog.\"C\" \
				   OR p.format_version OPERATOR(pg_catalog.<) 1 \
				   OR p.format_version OPERATOR(pg_catalog.>) {max_format_version}\
			) \
			  AND j.status OPERATOR(pg_catalog.=) {pending_i4} \
			  AND j.run_at_or_after OPERATOR(pg_catalog.<=) (SELECT ts FROM now_ts) \
			  AND j.task_name COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) ANY($4::pg_catalog.text[]) \
			  AND NOT EXISTS (\
				SELECT 1 FROM pause_rows p \
				WHERE p.key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) ($3::pg_catalog.text OPERATOR(pg_catalog.||) j.task_name) COLLATE pg_catalog.\"C\"\
			) \
			ORDER BY j.run_at_or_after ASC, j.id ASC \
			LIMIT $5::pg_catalog.int4 \
			FOR UPDATE OF j SKIP LOCKED\
		), \
		unsupported_locked AS (\
			SELECT format_version \
			FROM locked \
			WHERE format_version OPERATOR(pg_catalog.<) 1 \
			   OR format_version OPERATOR(pg_catalog.>) {max_format_version}\
		), \
		numbered AS (\
			SELECT id, pg_catalog.row_number() OVER (ORDER BY run_at_or_after ASC, id ASC) AS rn \
			FROM locked\
		), \
		tokens AS (\
			SELECT token_hash, ordinality AS rn \
			FROM pg_catalog.unnest($7::pg_catalog.bytea[]) WITH ORDINALITY AS t(token_hash, ordinality)\
		), \
		updated AS (\
			UPDATE {jobs} j \
			SET status = {running_i2}, \
			    format_version = {format_version}, \
			    worker_owner_id = $6::pg_catalog.text, \
			    claim_token_hash = t.token_hash, \
			    claimed_at = now_ts.ts, \
			    execution_started_at = NULL::pg_catalog.int8, \
			    execution_heartbeat_at = now_ts.ts, \
			    finished_at = NULL::pg_catalog.int8, \
			    updated_at = now_ts.ts \
			FROM numbered n \
			JOIN tokens t ON t.rn OPERATOR(pg_catalog.=) n.rn \
			CROSS JOIN now_ts \
			WHERE j.id OPERATOR(pg_catalog.=) n.id \
			  AND NOT EXISTS (SELECT 1 FROM unsupported_locked) \
			  AND NOT EXISTS (\
				SELECT 1 FROM pause_rows p \
				WHERE p.format_version OPERATOR(pg_catalog.<) 1 \
				   OR p.format_version OPERATOR(pg_catalog.>) {max_format_version}\
			) \
			RETURNING \
				j.id, j.format_version, j.task_name, j.status, j.payload, j.dedupe_key, \
				j.run_at_or_after, j.retry_count, j.max_retries, j.timeout_kind, j.timeout_micros, \
				j.worker_owner_id, j.claimed_at, j.execution_started_at, j.execution_heartbeat_at, \
				j.finished_at, j.last_error, j.created_at, j.updated_at, n.rn AS token_ordinality\
		) \
		SELECT \
			{row_kind_claimed} AS row_kind, \
			id, format_version, task_name, status, payload, dedupe_key, \
			run_at_or_after, retry_count, max_retries, timeout_kind, timeout_micros, \
			worker_owner_id, claimed_at, execution_started_at, execution_heartbeat_at, \
			finished_at, last_error, created_at, updated_at, token_ordinality \
		FROM updated \
		UNION ALL \
		SELECT \
			{row_kind_unsupported_pause} AS row_kind, \
			NULL::pg_catalog.bytea, format_version, NULL::pg_catalog.text, NULL::pg_catalog.int2, \
			NULL::pg_catalog.bytea, NULL::pg_catalog.text, NULL::pg_catalog.int8, \
			NULL::pg_catalog.int4, NULL::pg_catalog.int4, NULL::pg_catalog.int2, \
			NULL::pg_catalog.int8, NULL::pg_catalog.text, NULL::pg_catalog.int8, \
			NULL::pg_catalog.int8, NULL::pg_catalog.int8, NULL::pg_catalog.int8, \
			NULL::pg_catalog.text, NULL::pg_catalog.int8, NULL::pg_catalog.int8, \
			NULL::pg_catalog.int8 \
		FROM pause_rows \
		WHERE format_version OPERATOR(pg_catalog.<) 1 \
		   OR format_version OPERATOR(pg_catalog.>) {max_format_version} \
		UNION ALL \
		SELECT \
			{row_kind_unsupported_job} AS row_kind, \
			NULL::pg_catalog.bytea, format_version, NULL::pg_catalog.text, NULL::pg_catalog.int2, \
			NULL::pg_catalog.bytea, NULL::pg_catalog.text, NULL::pg_catalog.int8, \
			NULL::pg_catalog.int4, NULL::pg_catalog.int4, NULL::pg_catalog.int2, \
			NULL::pg_catalog.int8, NULL::pg_catalog.text, NULL::pg_catalog.int8, \
			NULL::pg_catalog.int8, NULL::pg_catalog.int8, NULL::pg_catalog.int8, \
			NULL::pg_catalog.text, NULL::pg_catalog.int8, NULL::pg_catalog.int8, \
			NULL::pg_catalog.int8 \
		FROM unsupported_locked \
		ORDER BY row_kind DESC, run_at_or_after ASC, id ASC",
		clock = &PgStatementMicrosSql,
		counters = &layout.counters,
		pause_domain = &pause_domain,
		operation = &c::QUEUE_PAUSE_CLAIMS,
		jobs = &layout.queue_jobs,
		format_version = &format_version,
		max_format_version = &max_format_version,
		pending_i4 = &pending_i4,
		running_i2 = &running_i2,
		row_kind_claimed = &row_kind_claimed,
		row_kind_unsupported_pause = &row_kind_unsupported_pause,
		row_kind_unsupported_job = &row_kind_unsupported_job,
	)
}

pub(in crate::queue) fn start_execution_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let running_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_RUNNING);
	audited_sql!(
		"WITH target AS MATERIALIZED (\
			SELECT id, format_version, status, worker_owner_id, claim_token_hash \
			FROM {jobs} \
			WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			FOR UPDATE\
		), \
		now_ts AS MATERIALIZED (SELECT {clock} AS ts FROM target), \
		updated_jobs AS (\
			UPDATE {jobs} j \
			SET format_version = {format_version}, \
			    execution_started_at = now_ts.ts, \
			    execution_heartbeat_at = CASE \
			        WHEN j.execution_heartbeat_at IS NULL OR j.execution_heartbeat_at OPERATOR(pg_catalog.<) now_ts.ts \
			        THEN now_ts.ts \
			        ELSE j.execution_heartbeat_at END, \
			    updated_at = now_ts.ts \
			FROM target t \
			CROSS JOIN now_ts \
			WHERE j.id OPERATOR(pg_catalog.=) t.id \
			  AND t.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND t.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND t.status OPERATOR(pg_catalog.=) {running_i4} \
			  AND t.claim_token_hash OPERATOR(pg_catalog.=) $2::pg_catalog.bytea \
			  AND t.worker_owner_id COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text COLLATE pg_catalog.\"C\" \
			RETURNING j.id\
		) \
		SELECT t.format_version, EXISTS (SELECT 1 FROM updated_jobs) AS applied FROM target t",
		clock = &PgClockMicrosSql,
		jobs = &layout.queue_jobs,
		format_version = &format_version,
		max_format_version = &max_format_version,
		running_i4 = &running_i4,
	)
}

pub(in crate::queue) fn heartbeat_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let running_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_RUNNING);
	audited_sql!(
		"WITH target AS MATERIALIZED (\
			SELECT id, format_version, status, worker_owner_id, claim_token_hash \
			FROM {jobs} \
			WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			FOR UPDATE\
		), \
		now_ts AS MATERIALIZED (SELECT {clock} AS ts FROM target), \
		updated_jobs AS (\
			UPDATE {jobs} j \
			SET format_version = {format_version}, \
			    execution_heartbeat_at = CASE \
			        WHEN j.execution_heartbeat_at IS NULL OR j.execution_heartbeat_at OPERATOR(pg_catalog.<) now_ts.ts \
			        THEN now_ts.ts \
			        ELSE j.execution_heartbeat_at END, \
			    updated_at = now_ts.ts \
			FROM target t \
			CROSS JOIN now_ts \
			WHERE j.id OPERATOR(pg_catalog.=) t.id \
			  AND t.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND t.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND t.status OPERATOR(pg_catalog.=) {running_i4} \
			  AND t.claim_token_hash OPERATOR(pg_catalog.=) $2::pg_catalog.bytea \
			  AND t.worker_owner_id COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text COLLATE pg_catalog.\"C\" \
			RETURNING j.id\
		) \
		SELECT t.format_version, EXISTS (SELECT 1 FROM updated_jobs) AS applied FROM target t",
		clock = &PgClockMicrosSql,
		jobs = &layout.queue_jobs,
		format_version = &format_version,
		max_format_version = &max_format_version,
		running_i4 = &running_i4,
	)
}

pub(in crate::queue) fn heartbeat_batch_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let running_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_RUNNING);
	audited_sql!(
		"WITH now_ts AS (SELECT {clock} AS ts), \
		requested_jobs AS (\
			SELECT u.job_id, u.claim_token_hash, u.worker_owner_id, u.request_ordinal \
			FROM ROWS FROM (\
				pg_catalog.unnest($1::pg_catalog.bytea[]), \
				pg_catalog.unnest($2::pg_catalog.bytea[]), \
				pg_catalog.unnest($3::pg_catalog.text[])\
			) WITH ORDINALITY AS u(job_id, claim_token_hash, worker_owner_id, request_ordinal)\
		), \
		target AS (\
			SELECT j.id, j.format_version, j.status, j.claim_token_hash, j.worker_owner_id \
			FROM {jobs} j \
			WHERE j.id OPERATOR(pg_catalog.=) ANY($1::pg_catalog.bytea[]) \
			ORDER BY j.id ASC \
			FOR UPDATE SKIP LOCKED\
		), \
		unsupported AS (\
			SELECT format_version FROM target \
			WHERE format_version OPERATOR(pg_catalog.<) 1 \
			   OR format_version OPERATOR(pg_catalog.>) {max_format_version}\
		), \
		updated_jobs AS (\
			UPDATE {jobs} j \
			SET format_version = {format_version}, \
			    execution_heartbeat_at = CASE \
			        WHEN j.execution_heartbeat_at IS NULL OR j.execution_heartbeat_at OPERATOR(pg_catalog.<) now_ts.ts \
			        THEN now_ts.ts \
			        ELSE j.execution_heartbeat_at END, \
			    updated_at = now_ts.ts \
			FROM target t \
			CROSS JOIN now_ts \
			WHERE j.id OPERATOR(pg_catalog.=) t.id \
			  AND t.status OPERATOR(pg_catalog.=) {running_i4} \
			  AND NOT EXISTS (SELECT 1 FROM unsupported) \
			  AND EXISTS (\
				SELECT 1 FROM requested_jobs r \
				WHERE r.job_id OPERATOR(pg_catalog.=) t.id \
				  AND r.claim_token_hash OPERATOR(pg_catalog.=) t.claim_token_hash \
				  AND r.worker_owner_id COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) t.worker_owner_id COLLATE pg_catalog.\"C\"\
			) \
			RETURNING j.id, t.claim_token_hash, t.worker_owner_id\
		) \
		SELECT 0::pg_catalog.int2 AS kind, r.request_ordinal, 0::pg_catalog.int2 AS format_version \
		FROM updated_jobs u \
		JOIN requested_jobs r \
		  ON r.job_id OPERATOR(pg_catalog.=) u.id \
		 AND r.claim_token_hash OPERATOR(pg_catalog.=) u.claim_token_hash \
		 AND r.worker_owner_id COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) u.worker_owner_id COLLATE pg_catalog.\"C\" \
		UNION ALL \
		SELECT 1::pg_catalog.int2 AS kind, 0::pg_catalog.int8 AS request_ordinal, format_version FROM unsupported \
		UNION ALL \
		SELECT 2::pg_catalog.int2, r.request_ordinal, 0::pg_catalog.int2 FROM requested_jobs r \
		JOIN {jobs} seen ON seen.id OPERATOR(pg_catalog.=) r.job_id \
		WHERE NOT EXISTS (SELECT 1 FROM target WHERE target.id OPERATOR(pg_catalog.=) r.job_id)",
		clock = &PgStatementMicrosSql,
		jobs = &layout.queue_jobs,
		format_version = &format_version,
		max_format_version = &max_format_version,
		running_i4 = &running_i4,
	)
}

pub(in crate::queue) fn complete_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let running_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_RUNNING);
	let completed_i2 = c::QUEUE_JOB_STATUS_CODE_COMPLETED;
	audited_sql!(
		"WITH target AS MATERIALIZED (\
			SELECT id, format_version, status, worker_owner_id, claim_token_hash \
			FROM {jobs} \
			WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			FOR UPDATE\
		), \
		now_ts AS MATERIALIZED (SELECT {clock} AS ts FROM target), \
		updated_jobs AS (\
			UPDATE {jobs} j \
			SET format_version = {format_version}, \
			    status = {completed_i2}, \
			    worker_owner_id = NULL::pg_catalog.text, \
			    claim_token_hash = NULL::pg_catalog.bytea, \
			    claimed_at = NULL::pg_catalog.int8, \
			    execution_started_at = NULL::pg_catalog.int8, \
			    execution_heartbeat_at = NULL::pg_catalog.int8, \
			    finished_at = now_ts.ts, \
			    updated_at = now_ts.ts \
			FROM target t \
			CROSS JOIN now_ts \
			WHERE j.id OPERATOR(pg_catalog.=) t.id \
			  AND t.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND t.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND t.status OPERATOR(pg_catalog.=) {running_i4} \
			  AND t.claim_token_hash OPERATOR(pg_catalog.=) $2::pg_catalog.bytea \
			  AND t.worker_owner_id COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text COLLATE pg_catalog.\"C\" \
			RETURNING j.id\
		) \
		SELECT t.format_version, EXISTS (SELECT 1 FROM updated_jobs) AS applied FROM target t",
		clock = &PgClockMicrosSql,
		jobs = &layout.queue_jobs,
		format_version = &format_version,
		max_format_version = &max_format_version,
		running_i4 = &running_i4,
		completed_i2 = &completed_i2,
	)
}

pub(in crate::queue) fn return_pending_sql(
	layout: &PgLayout,
	filter: ReturnPendingFilter,
) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let pending_i2 = c::QUEUE_JOB_STATUS_CODE_PENDING;
	let running_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_RUNNING);
	audited_sql!(
		"WITH target AS MATERIALIZED (\
			SELECT id, format_version, status, worker_owner_id, claim_token_hash, execution_started_at \
			FROM {jobs} \
			WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			FOR UPDATE\
		), \
		now_ts AS MATERIALIZED (SELECT {clock} AS ts FROM target), \
		updated_jobs AS (\
			UPDATE {jobs} j \
			SET format_version = {format_version}, \
			    status = {pending_i2}, \
			    worker_owner_id = NULL::pg_catalog.text, \
			    claim_token_hash = NULL::pg_catalog.bytea, \
			    claimed_at = NULL::pg_catalog.int8, \
			    execution_started_at = NULL::pg_catalog.int8, \
			    execution_heartbeat_at = NULL::pg_catalog.int8, \
			    updated_at = now_ts.ts \
			FROM target t \
			CROSS JOIN now_ts \
			WHERE j.id OPERATOR(pg_catalog.=) t.id \
			  AND t.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND t.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND t.status OPERATOR(pg_catalog.=) {running_i4} \
			  AND ({allow_started} OR t.execution_started_at IS NULL) \
			  AND ({allow_unstarted} OR t.execution_started_at IS NOT NULL) \
			  AND t.claim_token_hash OPERATOR(pg_catalog.=) $2::pg_catalog.bytea \
			  AND t.worker_owner_id COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text COLLATE pg_catalog.\"C\" \
			RETURNING j.id\
		) \
		SELECT t.format_version, EXISTS (SELECT 1 FROM updated_jobs) AS applied FROM target t",
		allow_started = &(filter.accepts(true)),
		allow_unstarted = &(filter.accepts(false)),
		clock = &PgClockMicrosSql,
		jobs = &layout.queue_jobs,
		format_version = &format_version,
		max_format_version = &max_format_version,
		pending_i2 = &pending_i2,
		running_i4 = &running_i4,
	)
}

pub(in crate::queue) fn return_claims_batch_sql(
	layout: &PgLayout,
	filter: ReturnPendingFilter,
) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let pending_i2 = c::QUEUE_JOB_STATUS_CODE_PENDING;
	let running_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_RUNNING);
	audited_sql!(
		"WITH requested_jobs AS (\
			SELECT u.job_id, u.claim_token_hash, u.worker_owner_id \
			FROM ROWS FROM (\
				pg_catalog.unnest($1::pg_catalog.bytea[]), \
				pg_catalog.unnest($2::pg_catalog.bytea[]), \
				pg_catalog.unnest($3::pg_catalog.text[])\
			) AS u(job_id, claim_token_hash, worker_owner_id)\
		), \
		target AS MATERIALIZED (\
			SELECT j.id, j.format_version, j.status, j.claim_token_hash, j.worker_owner_id, j.execution_started_at \
			FROM {jobs} j \
			WHERE j.id OPERATOR(pg_catalog.=) ANY($1::pg_catalog.bytea[]) \
			ORDER BY j.id ASC \
			FOR UPDATE\
		), \
		now_ts AS MATERIALIZED (\
			SELECT {clock} AS ts \
			FROM (SELECT 1) AS _one \
			WHERE EXISTS (SELECT 1 FROM target)\
		), \
		unsupported AS (\
			SELECT format_version FROM target \
			WHERE format_version OPERATOR(pg_catalog.<) 1 \
			   OR format_version OPERATOR(pg_catalog.>) {max_format_version}\
		), \
		updated_jobs AS (\
			UPDATE {jobs} j \
			SET format_version = {format_version}, \
			    status = {pending_i2}, \
			    worker_owner_id = NULL::pg_catalog.text, \
			    claim_token_hash = NULL::pg_catalog.bytea, \
			    claimed_at = NULL::pg_catalog.int8, \
			    execution_started_at = NULL::pg_catalog.int8, \
			    execution_heartbeat_at = NULL::pg_catalog.int8, \
			    updated_at = now_ts.ts \
			FROM target t \
			CROSS JOIN now_ts \
			WHERE j.id OPERATOR(pg_catalog.=) t.id \
			  AND t.status OPERATOR(pg_catalog.=) {running_i4} \
			  AND ({allow_started} OR t.execution_started_at IS NULL) \
			  AND ({allow_unstarted} OR t.execution_started_at IS NOT NULL) \
			  AND NOT EXISTS (SELECT 1 FROM unsupported) \
			  AND EXISTS (\
				SELECT 1 FROM requested_jobs r \
				WHERE r.job_id OPERATOR(pg_catalog.=) t.id \
				  AND r.claim_token_hash OPERATOR(pg_catalog.=) t.claim_token_hash \
				  AND r.worker_owner_id COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) t.worker_owner_id COLLATE pg_catalog.\"C\"\
			) \
			RETURNING j.id\
		) \
		SELECT 0::pg_catalog.int2 AS kind, COALESCE(pg_catalog.sum(1::pg_catalog.int4), 0::pg_catalog.int8) AS returned_count, 0::pg_catalog.int2 AS format_version FROM updated_jobs \
		UNION ALL \
		SELECT 1::pg_catalog.int2 AS kind, 0::pg_catalog.int8, format_version FROM unsupported",
		allow_started = &(filter.accepts(true)),
		allow_unstarted = &(filter.accepts(false)),
		clock = &PgClockMicrosSql,
		jobs = &layout.queue_jobs,
		format_version = &format_version,
		max_format_version = &max_format_version,
		pending_i2 = &pending_i2,
		running_i4 = &running_i4,
	)
}

pub(in crate::queue) fn schedule_retry_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let pending_i2 = c::QUEUE_JOB_STATUS_CODE_PENDING;
	let running_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_RUNNING);
	audited_sql!(
		"WITH target AS MATERIALIZED (\
			SELECT id, format_version, status, worker_owner_id, claim_token_hash \
			FROM {jobs} \
			WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			FOR UPDATE\
		), \
		now_ts AS MATERIALIZED (SELECT {clock} AS ts FROM target), \
		updated_jobs AS (\
			UPDATE {jobs} j \
			SET format_version = {format_version}, \
			    status = {pending_i2}, \
			    run_at_or_after = now_ts.ts OPERATOR(pg_catalog.+) $4::pg_catalog.int8, \
			    retry_count = $5::pg_catalog.int4, \
			    last_error = $6::pg_catalog.text, \
			    worker_owner_id = NULL::pg_catalog.text, \
			    claim_token_hash = NULL::pg_catalog.bytea, \
			    claimed_at = NULL::pg_catalog.int8, \
			    execution_started_at = NULL::pg_catalog.int8, \
			    execution_heartbeat_at = NULL::pg_catalog.int8, \
			    updated_at = now_ts.ts \
			FROM target t \
			CROSS JOIN now_ts \
			WHERE j.id OPERATOR(pg_catalog.=) t.id \
			  AND t.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND t.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND t.status OPERATOR(pg_catalog.=) {running_i4} \
			  AND t.claim_token_hash OPERATOR(pg_catalog.=) $2::pg_catalog.bytea \
			  AND t.worker_owner_id COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text COLLATE pg_catalog.\"C\" \
			RETURNING j.id\
		) \
		SELECT t.format_version, EXISTS (SELECT 1 FROM updated_jobs) AS applied FROM target t",
		clock = &PgClockMicrosSql,
		jobs = &layout.queue_jobs,
		format_version = &format_version,
		max_format_version = &max_format_version,
		pending_i2 = &pending_i2,
		running_i4 = &running_i4,
	)
}

pub(in crate::queue) fn fail_keep_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let running_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_RUNNING);
	let failed_i2 = c::QUEUE_JOB_STATUS_CODE_FAILED;
	let max_retries_i4 = i32::MAX;
	audited_sql!(
		"WITH target AS MATERIALIZED (\
			SELECT id, format_version, status, worker_owner_id, claim_token_hash \
			FROM {jobs} \
			WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			FOR UPDATE\
		), \
		now_ts AS MATERIALIZED (SELECT {clock} AS ts FROM target), \
		updated_jobs AS (\
			UPDATE {jobs} j \
			SET format_version = {format_version}, \
			    status = {failed_i2}, \
			    retry_count = CASE WHEN $5::pg_catalog.bool AND j.retry_count OPERATOR(pg_catalog.<) {max_retries_i4} \
			        THEN j.retry_count OPERATOR(pg_catalog.+) 1::pg_catalog.int4 \
			        ELSE j.retry_count END, \
			    last_error = $4::pg_catalog.text, \
			    worker_owner_id = NULL::pg_catalog.text, \
			    claim_token_hash = NULL::pg_catalog.bytea, \
			    claimed_at = NULL::pg_catalog.int8, \
			    execution_started_at = NULL::pg_catalog.int8, \
			    execution_heartbeat_at = NULL::pg_catalog.int8, \
			    finished_at = now_ts.ts, \
			    updated_at = now_ts.ts \
			FROM target t \
			CROSS JOIN now_ts \
			WHERE j.id OPERATOR(pg_catalog.=) t.id \
			  AND t.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND t.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND t.status OPERATOR(pg_catalog.=) {running_i4} \
			  AND t.claim_token_hash OPERATOR(pg_catalog.=) $2::pg_catalog.bytea \
			  AND t.worker_owner_id COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text COLLATE pg_catalog.\"C\" \
			RETURNING j.id\
		) \
		SELECT t.format_version, EXISTS (SELECT 1 FROM updated_jobs) AS applied FROM target t",
		clock = &PgClockMicrosSql,
		jobs = &layout.queue_jobs,
		format_version = &format_version,
		max_format_version = &max_format_version,
		running_i4 = &running_i4,
		failed_i2 = &failed_i2,
		max_retries_i4 = &max_retries_i4,
	)
}

pub(in crate::queue) fn fail_move_to_dead_letter_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let running_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_RUNNING);
	let dead_letter_i2 = c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER;
	let max_retries_i4 = i32::MAX;
	audited_sql!(
		"WITH target AS MATERIALIZED (\
			SELECT id, format_version, status, worker_owner_id, claim_token_hash \
			FROM {jobs} \
			WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			FOR UPDATE\
		), \
		now_ts AS MATERIALIZED (SELECT {clock} AS ts FROM target), \
		updated_jobs AS (\
			UPDATE {jobs} j \
			SET id = $6::pg_catalog.bytea, \
			    format_version = {format_version}, \
			    status = {dead_letter_i2}, \
			    original_job_id = t.id, \
			    dead_letter_reason = $7::pg_catalog.int2, \
			    retry_count = CASE WHEN $5::pg_catalog.bool AND j.retry_count OPERATOR(pg_catalog.<) {max_retries_i4} \
			        THEN j.retry_count OPERATOR(pg_catalog.+) 1::pg_catalog.int4 \
			        ELSE j.retry_count END, \
			    last_error = $4::pg_catalog.text, \
			    worker_owner_id = NULL::pg_catalog.text, \
			    claim_token_hash = NULL::pg_catalog.bytea, \
			    claimed_at = NULL::pg_catalog.int8, \
			    execution_started_at = NULL::pg_catalog.int8, \
			    execution_heartbeat_at = NULL::pg_catalog.int8, \
			    finished_at = now_ts.ts, \
			    updated_at = now_ts.ts \
			FROM target t \
			CROSS JOIN now_ts \
			WHERE j.id OPERATOR(pg_catalog.=) t.id \
			  AND t.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND t.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND t.status OPERATOR(pg_catalog.=) {running_i4} \
			  AND t.claim_token_hash OPERATOR(pg_catalog.=) $2::pg_catalog.bytea \
			  AND t.worker_owner_id COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text COLLATE pg_catalog.\"C\" \
			RETURNING j.id\
		) \
		SELECT t.format_version, EXISTS (SELECT 1 FROM updated_jobs) AS applied FROM target t",
		clock = &PgClockMicrosSql,
		jobs = &layout.queue_jobs,
		format_version = &format_version,
		max_format_version = &max_format_version,
		running_i4 = &running_i4,
		dead_letter_i2 = &dead_letter_i2,
		max_retries_i4 = &max_retries_i4,
	)
}
