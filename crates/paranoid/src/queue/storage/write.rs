//! Single-statement V2 write operations for `paranoid_queue_jobs`.

use crate::contract::constants as c;
use crate::db::audited_sql::{PgClockMicrosSql, PgStatementMicrosSql};
use crate::db::bytea::Bytea;
use crate::db::{AuditedSql, BorrowedTx, Database, PortableQuery, Tx, Write, owned_portable_query};
use crate::error::ParanoidError;
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::PgLayout;
use crate::installation::mode::RuntimeMode;
use crate::queue::job_model::HeartbeatOutcome;
use crate::queue::task_def::format_code;
use crate::queue::{JobPriority, QueueDeadLetterPolicy, TaskClaim};
use crate::records::state_schema::StateRepresentationFormat;

use super::{
	RetryConsumption, ReturnPendingFilter, col, decode_claimed_job_row, decode_sortable_id,
	map_v1_owned_update, maybe_lazy_migrate_active_dedupe, maybe_lazy_migrate_due_jobs,
	maybe_lazy_migrate_job, maybe_lazy_migrate_jobs, maybe_lazy_migrate_pauses,
	task_pause_scope_key, v1_job_to_claimed,
};
use crate::queue::claim_token::WorkerClaimToken;
use crate::queue::job_model::{
	ClaimReceipt, ClaimedJob, DeadLetterId, DeadLetterReason, EnqueueResult, OwnedJobUpdate,
};
use crate::queue::names::WorkerOwnerId;
use crate::queue::preparation::PreparedEnqueueRequest;

type EnqueueRow = (
	Option<i16>,
	Option<i16>,
	Option<Bytea>,
	Option<i16>,
	Option<bool>,
);

/// Enqueues one prepared job in a single SQL statement in steady-state `V2Native`.
pub(in crate::queue) async fn enqueue(
	database: impl Database<Write>,
	ctx: &RuntimeContext,
	request: &PreparedEnqueueRequest,
) -> Result<EnqueueResult, ParanoidError> {
	let timeout = request
		.timeout
		.to_columns()
		.map_err(|_| ParanoidError::invalid_state("prepared job timeout is not storable"))?;
	let max_retries = i32::try_from(request.max_retries)
		.map_err(|_| ParanoidError::invalid_state("prepared max_retries exceeds int4"))?;
	let run_at_or_after = request.run_at_or_after.map(|at| at.as_unix_micros());
	let task_pause_scope = task_pause_scope_key(&request.task_name);

	let sql = enqueue_sql(&ctx.layout);

	let query = || {
		owned_portable_query(&sql)
			.bind_validated(c::QUEUE_PAUSE_GLOBAL_SCOPE_KEY)
			.bind_validated(task_pause_scope.as_str())
			.bind_validated(request.job_id.as_bytes().as_slice())
			.bind_validated(request.task_name.as_str())
			.bind_validated(request.payload.bytes.as_slice())
			.bind_validated(request.dedupe_key.as_ref().map(|key| key.as_str()))
			.bind_validated(run_at_or_after)
			.bind_validated(max_retries)
			.bind_validated(timeout.kind)
			.bind_validated(timeout.micros)
			.bind_validated(request.payload.schema_identifier.as_str())
			.bind_validated(request.payload.schema_version.cast_signed())
			.bind_validated(format_code(request.payload.format))
			.bind_validated(request.priority as i16)
			.bind_validated(request.dead_letters.to_code())
	};
	let prepare = async |tx: &mut Tx<'_, Write>| {
		if tx.storage_mode() == RuntimeMode::V1Coexisting {
			if request.payload.schema_identifier != c::QUEUE_JSON_SCHEMA
				|| request.payload.schema_version != c::QUEUE_JSON_VERSION
				|| request.payload.format != StateRepresentationFormat::Json
				|| request.priority != JobPriority::Normal
				|| request.dead_letters != tx.v1_queue_recovery().dead_letters()
			{
				return Err(ParanoidError::precondition_failed(
					"V1 queue writes require the initial JSON representation, normal priority and the recorded terminal policy until cutover",
				));
			}
			let v1_timeout = timeout.micros.map_or(
				crate::upgrade::from_v1::codec::V1NewJobTimeout::NoTimeout,
				crate::upgrade::from_v1::codec::V1NewJobTimeout::ExpiresAfterMicros,
			);
			match crate::upgrade::from_v1::queue::enqueue_in_v1(
				tx,
				ctx,
				request.task_name.as_str(),
				request.payload.bytes.as_slice(),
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
					return Ok(Some(EnqueueResult {
						job_id,
						deduplicated,
					}));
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
			maybe_lazy_migrate_active_dedupe(
				tx,
				ctx,
				super::ActiveDedupe {
					task_name: request.task_name.as_str(),
					dedupe_key: dedupe_key.as_str(),
				},
			)
			.await?;
		}

		Ok(None)
	};
	ctx.write_single(
		database,
		c::QUEUE_ENQUEUE_LABEL,
		prepare,
		query,
		async |tx, first: EnqueueRow| {
			// A concurrent winning insert may still be invisible in the
			// first snapshot. Retry only when no pause or winner was seen.
			let mut row = first;
			let mut retries = super::QueueChangeRetries::after_first_attempt();
			while matches!(row, (None, None, None, None, None)) {
				retries.consume()?;
				row = RuntimeContext::write_admitted_point(tx, c::QUEUE_ENQUEUE_LABEL, query())
					.await?;
			}
			let (global, task, id, format, deduplicated) = row;
			for found in [global, task, format].into_iter().flatten() {
				check_row_format_version(found)?;
			}
			if global.is_some() {
				return Err(ParanoidError::queue_paused());
			}
			if task.is_some() {
				return Err(ParanoidError::task_paused());
			}
			match (id, format, deduplicated) {
				(Some(Bytea(id)), Some(_), Some(deduplicated)) => Ok(EnqueueResult {
					job_id: decode_sortable_id(id, "enqueued job id")?,
					deduplicated,
				}),
				_ => Err(ParanoidError::invalid_state("incomplete enqueue outcome")),
			}
		},
	)
	.await
}

/// Claims due jobs in order. A contended multi-task batch can require several windows.
pub(in crate::queue) async fn claim_due(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	tasks: &[TaskClaim],
	owner: &WorkerOwnerId,
	tokens: &[WorkerClaimToken],
) -> Result<Vec<ClaimedJob>, ParanoidError> {
	if tasks.is_empty() || tokens.is_empty() {
		return Ok(Vec::new());
	}

	if tx.storage_mode() == RuntimeMode::V1Coexisting {
		let threshold = tx.v1_queue_recovery().stale_threshold_micros();
		if tasks
			.iter()
			.any(|task| task.reads_v1() && task.stale_threshold_micros != threshold)
		{
			return Err(ParanoidError::precondition_failed(
				"V1 claims must use the recorded heartbeat window until cutover",
			));
		}
		let task_name_strs: Vec<&str> = tasks
			.iter()
			.filter(|task| task.reads_v1())
			.map(|task| task.name.as_str())
			.collect();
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
					claimed.push(v1_job_to_claimed(
						job,
						payload_json,
						tx.v1_queue_recovery(),
					)?);
				}
				return Ok(claimed);
			}
			crate::upgrade::from_v1::queue::V1ClaimOutcome::Cutover => {}
		}
	}

	maybe_lazy_migrate_pauses(
		tx,
		ctx,
		std::iter::once(None).chain(tasks.iter().map(|task| Some(task.name.as_str()))),
	)
	.await?;

	let mut pause_scope_keys = vec![c::QUEUE_PAUSE_GLOBAL_SCOPE_KEY.to_owned()];
	let mut names = Vec::new();
	let mut schemas = Vec::new();
	let mut versions = Vec::new();
	let mut formats = Vec::new();
	let mut thresholds = Vec::new();
	for task in tasks {
		pause_scope_keys.push(task_pause_scope_key(&task.name));
		for representation in &task.representations {
			names.push(task.name.as_str().to_owned());
			schemas.push(task.schema_identifier.to_owned());
			versions.push(i64::from(representation.version));
			formats.push(i64::from(representation.format));
			thresholds.push(task.stale_threshold_micros);
		}
	}
	maybe_lazy_migrate_due_jobs(tx, ctx, tasks, &pause_scope_keys, tokens.len()).await?;
	let sql = claim_due_sql(&ctx.layout);
	let mut claimed = Vec::with_capacity(tokens.len());
	let mut after = None::<(i16, i64, Vec<u8>)>;
	let mut window = tokens.len();
	loop {
		let remaining = &tokens[claimed.len()..];
		let token_hashes: Vec<Vec<u8>> = remaining.iter().map(|t| t.hash().to_vec()).collect();
		let query = owned_portable_query(&sql)
			.bind_validated(pause_scope_keys.as_slice())
			.bind_validated(c::QUEUE_PAUSE_GLOBAL_SCOPE_KEY)
			.bind_validated(c::QUEUE_PAUSE_TASK_SCOPE_PREFIX)
			.bind_validated(names.as_slice())
			.bind_validated(i32::try_from(remaining.len()).expect("bounded claim count"))
			.bind_validated(owner.as_str())
			.bind_validated(token_hashes)
			.bind_validated(after.as_ref().map(|(_, due, _)| *due))
			.bind_validated(after.as_ref().map(|(_, _, id)| id.as_slice()))
			.bind_validated(i32::try_from(window).expect("bounded claim window"))
			.bind_validated(schemas.as_slice())
			.bind_validated(versions.as_slice())
			.bind_validated(formats.as_slice())
			.bind_validated(thresholds.as_slice())
			.bind_validated(after.as_ref().map(|(priority, _, _)| *priority));
		let rows = tx.fetch_all(c::QUEUE_CLAIM_DUE_LABEL, query).await?;
		let mut next = None;
		for row in &rows {
			let row_kind: i16 = col(row, 0, c::QUEUE_CLAIM_DUE_LABEL, sql.as_str())?;
			match row_kind {
				c::QUEUE_CLAIM_ROW_KIND_CLAIMED => {
					claimed.push(decode_claimed_job_row(
						row,
						1,
						remaining,
						c::QUEUE_CLAIM_DUE_LABEL,
						sql.as_str(),
					)?);
				}
				c::QUEUE_CLAIM_ROW_KIND_CONTINUE => {
					let Bytea(id) = col(row, 1, c::QUEUE_CLAIM_DUE_LABEL, sql.as_str())?;
					let due = col(row, 7, c::QUEUE_CLAIM_DUE_LABEL, sql.as_str())?;
					let priority = col(row, 23, c::QUEUE_CLAIM_DUE_LABEL, sql.as_str())?;
					next = Some((priority, due, id));
				}
				c::QUEUE_CLAIM_ROW_KIND_UNSUPPORTED_PAUSE
				| c::QUEUE_CLAIM_ROW_KIND_UNSUPPORTED_JOB => {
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
		if next.is_none() || claimed.len() == tokens.len() {
			return Ok(claimed);
		}
		after = next;
		window = (window * 2).min(crate::queue::MAX_CLAIM_BATCH as usize);
	}
}

/// Marks a claimed running job as started in one SQL statement.
pub(in crate::queue) async fn start_execution(
	database: impl Database<Write>,
	ctx: &RuntimeContext,
	claim: &ClaimedJob,
) -> Result<OwnedJobUpdate<()>, ParanoidError> {
	ctx.write_single(
		database,
		c::QUEUE_START_EXECUTION_LABEL,
		async |tx| {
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
				return Ok(Some(outcome));
			}
			maybe_lazy_migrate_job(tx, ctx, claim.job_id()).await?;
			Ok(None)
		},
		|| claim_query(renew_claim_sql(&ctx.layout, Renewal::StartExecution), claim),
		async |_, row| decode_owned_update_row(row),
	)
	.await
}

/// Refreshes a claimed running job's execution heartbeat monotonically in one SQL statement.
pub(in crate::queue) async fn heartbeat(
	database: impl Database<Write>,
	ctx: &RuntimeContext,
	claim: &ClaimedJob,
) -> Result<OwnedJobUpdate<()>, ParanoidError> {
	ctx.write_single(
		database,
		c::QUEUE_HEARTBEAT_LABEL,
		async |tx| {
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
				return Ok(Some(outcome));
			}
			maybe_lazy_migrate_job(tx, ctx, claim.job_id()).await?;
			Ok(None)
		},
		|| claim_query(renew_claim_sql(&ctx.layout, Renewal::Heartbeat), claim),
		async |_, row| decode_owned_update_row(row),
	)
	.await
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
	finalize_fn: impl AsyncFnOnce(BorrowedTx<'_, '_>) -> Result<R, E>,
) -> Result<R, crate::TaskError<E>> {
	match complete(&mut *tx, ctx, claim).await? {
		OwnedJobUpdate::NotRunning => Err(crate::TaskError::ClaimLost),
		OwnedJobUpdate::Applied(()) => {
			ctx.lifecycle.admit_callback(tx);
			finalize_fn(BorrowedTx(tx))
				.await
				.map_err(crate::TaskError::callback)
		}
	}
}

/// Marks a claimed running job completed in one SQL statement.
pub(in crate::queue) async fn complete(
	database: impl Database<Write>,
	ctx: &RuntimeContext,
	claim: &ClaimedJob,
) -> Result<OwnedJobUpdate<()>, ParanoidError> {
	ctx.write_single(
		database,
		c::QUEUE_COMPLETE_LABEL,
		async |tx| {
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
				return Ok(Some(outcome));
			}
			maybe_lazy_migrate_job(tx, ctx, claim.job_id()).await?;
			Ok(None)
		},
		|| settlement_query(ctx, claim, Settlement::Complete),
		async |_, row| decode_owned_update_row(row),
	)
	.await
}

/// Returns one claimed running job to `Pending` in one SQL statement.
pub(in crate::queue) async fn return_pending(
	database: impl Database<Write>,
	ctx: &RuntimeContext,
	claim: &ClaimedJob,
	filter: ReturnPendingFilter,
) -> Result<OwnedJobUpdate<()>, ParanoidError> {
	ctx.write_single(
		database,
		c::QUEUE_RETURN_PENDING_LABEL,
		async |tx| {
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
				return Ok(Some(outcome));
			}
			maybe_lazy_migrate_job(tx, ctx, claim.job_id()).await?;
			Ok(None)
		},
		|| claim_query(return_pending_sql(&ctx.layout, filter), claim),
		async |_, row| decode_owned_update_row(row),
	)
	.await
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
	database: impl Database<Write>,
	ctx: &RuntimeContext,
	claim: &ClaimedJob,
	new_retry_count: u32,
	delay_micros: i64,
	error_msg: &str,
) -> Result<OwnedJobUpdate<()>, ParanoidError> {
	let new_retry_count_i32 = i32::try_from(new_retry_count)
		.map_err(|_| ParanoidError::overflow("queue retry count overflowed int4"))?;
	ctx.write_single(
		database,
		c::QUEUE_SCHEDULE_RETRY_LABEL,
		async |tx| {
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
				return Ok(Some(outcome));
			}
			maybe_lazy_migrate_job(tx, ctx, claim.job_id()).await?;
			Ok(None)
		},
		|| {
			claim_query(schedule_retry_sql(&ctx.layout), claim)
				.bind_validated(delay_micros)
				.bind_validated(new_retry_count_i32)
				.bind_validated(error_msg)
		},
		async |_, row| decode_owned_update_row(row),
	)
	.await
}

/// Apply the job’s original failure policy and release its active dedupe key atomically.
pub(in crate::queue) async fn fail(
	database: impl Database<Write>,
	ctx: &RuntimeContext,
	claim: &ClaimedJob,
	error_msg: &str,
	retry_consumption: RetryConsumption,
	dead_letter_reason: DeadLetterReason,
	dead_letter_id: Option<DeadLetterId>,
) -> Result<OwnedJobUpdate<Option<DeadLetterId>>, ParanoidError> {
	let increment_retry = matches!(retry_consumption, RetryConsumption::ConsumeAttempt);
	let id = match (claim.job().dead_letters, dead_letter_id) {
		(QueueDeadLetterPolicy::KeepFailed, _) => None,
		(QueueDeadLetterPolicy::MoveToDeadLetters, Some(id)) => Some(id),
		(QueueDeadLetterPolicy::MoveToDeadLetters, None) => {
			Some(DeadLetterId::generate().map_err(|error| {
				ParanoidError::internal_with_source("queue dead-letter id generation failed", error)
			})?)
		}
	};
	ctx.write_single(
		database,
		c::QUEUE_FAIL_LABEL,
		async |tx| {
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
					return Ok(Some(OwnedJobUpdate::Applied(dead_letter)));
				}
				crate::upgrade::from_v1::queue::V1FailOutcome::NotRunning => {
					return Ok(Some(OwnedJobUpdate::NotRunning));
				}
				crate::upgrade::from_v1::queue::V1FailOutcome::Cutover => {}
			}
			maybe_lazy_migrate_job(tx, ctx, claim.job_id()).await?;

			Ok(None)
		},
		|| {
			settlement_query(
				ctx,
				claim,
				Settlement::Fail {
					error_msg,
					increment_retry,
					dead_letter_reason,
					id,
				},
			)
		},
		async |_, row| {
			Ok(match decode_owned_update_row(row)? {
				OwnedJobUpdate::NotRunning => OwnedJobUpdate::NotRunning,
				OwnedJobUpdate::Applied(()) => OwnedJobUpdate::Applied(id),
			})
		},
	)
	.await
}

enum Settlement<'a> {
	Complete,
	Fail {
		error_msg: &'a str,
		increment_retry: bool,
		dead_letter_reason: DeadLetterReason,
		id: Option<DeadLetterId>,
	},
}

fn settlement_query(
	ctx: &RuntimeContext,
	claim: &ClaimedJob,
	settlement: Settlement<'_>,
) -> PortableQuery {
	let (error_msg, increment_retry, id, reason) = match settlement {
		Settlement::Complete => (None, false, None, None),
		Settlement::Fail {
			error_msg,
			increment_retry,
			dead_letter_reason,
			id,
		} => (
			Some(error_msg),
			increment_retry,
			id,
			id.map(|_| dead_letter_reason.to_code()),
		),
	};
	claim_query(settle_claim_sql(&ctx.layout), claim)
		.bind_validated(error_msg)
		.bind_validated(increment_retry)
		.bind_validated(id.as_ref().map(|id| id.as_bytes().as_slice()))
		.bind_validated(reason)
}

fn claim_query(sql: AuditedSql, claim: &ClaimedJob) -> PortableQuery {
	owned_portable_query(&sql)
		.bind_validated(claim.job_id().as_bytes().as_slice())
		.bind_validated(claim.claim_token().hash().as_slice())
		.bind_validated(claim.worker_owner_id().as_str())
}

fn decode_owned_update_row(
	(format, applied): (Option<i16>, bool),
) -> Result<OwnedJobUpdate<()>, ParanoidError> {
	if let Some(found) = format {
		check_row_format_version(found)?;
	}
	if applied && format.is_some() {
		Ok(OwnedJobUpdate::Applied(()))
	} else {
		Ok(OwnedJobUpdate::NotRunning)
	}
}

fn decode_batch_count_and_format_check(
	rows: &[crate::db::PgRow],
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

pub(in crate::queue) fn enqueue_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let pause_domain = c::COUNTER_DOMAIN_QUEUE_PAUSE;
	let pending_i2 = c::QUEUE_JOB_STATUS_CODE_PENDING;
	let pending_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_PENDING);
	let running_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_RUNNING);
	audited_sql!(
		"now_ts AS (SELECT {clock} AS ts FROM eligible), \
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
				created_at, updated_at, schema_identifier, schema_version, payload_format, priority, dead_letter_policy\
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
				now_ts.ts, $11::pg_catalog.text, $12::pg_catalog.int4, $13::pg_catalog.int2, $14::pg_catalog.int2, $15::pg_catalog.int2 \
			FROM now_ts \
			WHERE NOT EXISTS (SELECT 1 FROM pause_rows) \
			ON CONFLICT (task_name COLLATE pg_catalog.\"C\", dedupe_key COLLATE pg_catalog.\"C\") \
			WHERE dedupe_key IS NOT NULL \
			DO NOTHING \
			RETURNING id, format_version\
		) \
		, outcome AS (\
		SELECT id, format_version, FALSE AS deduplicated FROM ins \
		UNION ALL SELECT id, format_version, TRUE AS deduplicated \
		FROM {jobs} \
		WHERE NOT EXISTS (SELECT 1 FROM pause_rows) \
		  AND NOT EXISTS (SELECT 1 FROM ins) \
		  AND task_name COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $4::pg_catalog.text COLLATE pg_catalog.\"C\" \
		  AND dedupe_key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $6::pg_catalog.text COLLATE pg_catalog.\"C\" \
		  AND (status OPERATOR(pg_catalog.=) {pending_i4} OR status OPERATOR(pg_catalog.=) {running_i4})) \
		SELECT (SELECT format_version FROM pause_rows WHERE key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1), \
		(SELECT format_version FROM pause_rows WHERE key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $2), \
		outcome.id,outcome.format_version,outcome.deduplicated,admission.* FROM admission LEFT JOIN outcome ON TRUE",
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

pub(in crate::queue) fn claim_due_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let pause_domain = c::COUNTER_DOMAIN_QUEUE_PAUSE;
	let pending_i4 = i32::from(c::QUEUE_JOB_STATUS_CODE_PENDING);
	let running_i2 = c::QUEUE_JOB_STATUS_CODE_RUNNING;
	let row_kind_claimed = c::QUEUE_CLAIM_ROW_KIND_CLAIMED;
	let row_kind_unsupported_pause = c::QUEUE_CLAIM_ROW_KIND_UNSUPPORTED_PAUSE;
	let row_kind_unsupported_job = c::QUEUE_CLAIM_ROW_KIND_UNSUPPORTED_JOB;
	// At most the first N jobs per eligible task, representation and priority can appear in the first
	// N jobs overall. Merge those candidates before taking any row locks.
	// If contention consumes a window, seek past it in the same transaction.
	audited_sql!(
		"WITH now_ts AS (SELECT {clock} AS ts), \
		pause_rows AS MATERIALIZED (\
			SELECT key, format_version FROM {counters} \
			WHERE domain OPERATOR(pg_catalog.=) {pause_domain} \
			AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) ANY($1::pg_catalog.text[]) \
			AND ((value OPERATOR(pg_catalog.&) {operation}) OPERATOR(pg_catalog.<>) 0::pg_catalog.int8 \
				OR format_version OPERATOR(pg_catalog.<) 1 \
				OR format_version OPERATOR(pg_catalog.>) {max_format_version}) \
		), eligible AS MATERIALIZED (\
			SELECT t.* FROM ROWS FROM (pg_catalog.unnest($4::pg_catalog.text[]), pg_catalog.unnest($11::pg_catalog.text[]), \
				pg_catalog.unnest($12::pg_catalog.int8[]), pg_catalog.unnest($13::pg_catalog.int8[]), pg_catalog.unnest($14::pg_catalog.int8[])) \
				AS t(name, schema_identifier, schema_version, payload_format, stale_threshold_micros) \
			WHERE NOT EXISTS (SELECT 1 FROM pause_rows p \
				WHERE p.key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $2::pg_catalog.text COLLATE pg_catalog.\"C\" \
				OR p.key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) ($3::pg_catalog.text OPERATOR(pg_catalog.||) t.name) COLLATE pg_catalog.\"C\" \
				OR p.format_version OPERATOR(pg_catalog.<) 1 \
				OR p.format_version OPERATOR(pg_catalog.>) {max_format_version}) \
		), candidates AS MATERIALIZED (\
			SELECT candidate.id, candidate.run_at_or_after, priority.rank AS priority, t.stale_threshold_micros FROM eligible t \
			CROSS JOIN (VALUES ({high}), ({normal}), ({low})) AS priority(rank) \
			CROSS JOIN LATERAL ( \
				SELECT j.id, j.run_at_or_after FROM {jobs} j \
				WHERE j.status OPERATOR(pg_catalog.=) {pending_i4} \
				AND j.task_name COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) t.name COLLATE pg_catalog.\"C\" \
				AND j.schema_identifier COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) t.schema_identifier COLLATE pg_catalog.\"C\" \
				AND j.schema_version OPERATOR(pg_catalog.=) t.schema_version::pg_catalog.int4 \
				AND j.payload_format OPERATOR(pg_catalog.=) t.payload_format::pg_catalog.int2 \
				AND j.priority OPERATOR(pg_catalog.=) priority.rank \
				AND j.run_at_or_after OPERATOR(pg_catalog.<=) (SELECT ts FROM now_ts) \
				AND (j.run_at_or_after, j.id) OPERATOR(pg_catalog.>) \
					(CASE WHEN priority.rank OPERATOR(pg_catalog.=) $15::pg_catalog.int2 THEN $8::pg_catalog.int8 ELSE {minimum} END, \
					CASE WHEN priority.rank OPERATOR(pg_catalog.=) $15::pg_catalog.int2 THEN $9::pg_catalog.bytea ELSE ''::pg_catalog.bytea END) \
				ORDER BY j.run_at_or_after, j.id LIMIT $10::pg_catalog.int4 \
			) candidate WHERE $15::pg_catalog.int2 IS NULL OR priority.rank OPERATOR(pg_catalog.>=) $15::pg_catalog.int2 \
			ORDER BY priority.rank, candidate.run_at_or_after, candidate.id LIMIT $10::pg_catalog.int4 \
		), locked AS (\
			SELECT j.id, j.format_version, j.run_at_or_after, j.priority, o.stale_threshold_micros FROM candidates o \
			JOIN {jobs} j ON j.id OPERATOR(pg_catalog.=) o.id \
			AND j.status OPERATOR(pg_catalog.=) {pending_i4} \
			AND j.run_at_or_after OPERATOR(pg_catalog.=) o.run_at_or_after \
			ORDER BY j.priority, j.run_at_or_after, j.id LIMIT $5::pg_catalog.int4 \
			FOR UPDATE OF j SKIP LOCKED \
		), \
		unsupported_locked AS (\
			SELECT format_version \
			FROM locked \
			WHERE format_version OPERATOR(pg_catalog.<) 1 \
			   OR format_version OPERATOR(pg_catalog.>) {max_format_version}\
		), \
		numbered AS (\
			SELECT id, stale_threshold_micros, pg_catalog.row_number() OVER (ORDER BY priority, run_at_or_after, id) AS rn \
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
			RETURNING j.*, n.rn AS token_ordinality, n.stale_threshold_micros, t.token_hash \
		), claimed AS (\
			INSERT INTO {claims}(id, format_version, worker_owner_id, claim_token_hash, claimed_at, execution_heartbeat_at, stale_threshold_micros) \
			SELECT id, format_version, $6::pg_catalog.text, token_hash, updated_at, updated_at, stale_threshold_micros FROM updated \
			RETURNING id, worker_owner_id, claimed_at, execution_started_at, execution_heartbeat_at \
		) \
		SELECT \
			{row_kind_claimed} AS row_kind, \
			updated.id, format_version, task_name, status, payload, dedupe_key, \
			run_at_or_after, retry_count, max_retries, timeout_kind, timeout_micros, \
			worker_owner_id, claimed_at, execution_started_at, execution_heartbeat_at, \
			NULL::pg_catalog.int8 AS finished_at, last_error, created_at, updated_at, schema_identifier, schema_version, payload_format, priority, dead_letter_policy, \
			stale_threshold_micros, token_ordinality \
		FROM updated JOIN claimed ON claimed.id OPERATOR(pg_catalog.=) updated.id \
		UNION ALL \
		SELECT \
			{row_kind_unsupported_pause} AS row_kind, \
			NULL::pg_catalog.bytea, format_version, NULL::pg_catalog.text, NULL::pg_catalog.int2, \
			NULL::pg_catalog.bytea, NULL::pg_catalog.text, NULL::pg_catalog.int8, \
			NULL::pg_catalog.int4, NULL::pg_catalog.int4, NULL::pg_catalog.int2, \
			NULL::pg_catalog.int8, NULL::pg_catalog.text, NULL::pg_catalog.int8, \
			NULL::pg_catalog.int8, NULL::pg_catalog.int8, NULL::pg_catalog.int8, \
			NULL::pg_catalog.text, NULL::pg_catalog.int8, NULL::pg_catalog.int8, \
			NULL::pg_catalog.text, NULL::pg_catalog.int4, NULL::pg_catalog.int2, NULL::pg_catalog.int2, NULL::pg_catalog.int2, \
			NULL::pg_catalog.int8, NULL::pg_catalog.int8 \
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
			NULL::pg_catalog.text, NULL::pg_catalog.int4, NULL::pg_catalog.int2, NULL::pg_catalog.int2, NULL::pg_catalog.int2, \
			NULL::pg_catalog.int8, NULL::pg_catalog.int8 \
		FROM unsupported_locked \
		UNION ALL \
		SELECT {row_kind_continue} AS row_kind, last_candidate.id, NULL::pg_catalog.int2, NULL::pg_catalog.text, NULL::pg_catalog.int2, \
			NULL::pg_catalog.bytea, NULL::pg_catalog.text, last_candidate.run_at_or_after, \
			NULL::pg_catalog.int4, NULL::pg_catalog.int4, NULL::pg_catalog.int2, \
			NULL::pg_catalog.int8, NULL::pg_catalog.text, NULL::pg_catalog.int8, \
			NULL::pg_catalog.int8, NULL::pg_catalog.int8, NULL::pg_catalog.int8, \
			NULL::pg_catalog.text, NULL::pg_catalog.int8, NULL::pg_catalog.int8, NULL::pg_catalog.text, NULL::pg_catalog.int4, NULL::pg_catalog.int2, last_candidate.priority, NULL::pg_catalog.int2, \
			NULL::pg_catalog.int8, NULL::pg_catalog.int8 \
		FROM (SELECT id, priority, run_at_or_after FROM candidates ORDER BY priority DESC, run_at_or_after DESC, id DESC LIMIT 1) last_candidate \
		WHERE (SELECT pg_catalog.count(*) FROM candidates) OPERATOR(pg_catalog.=) $10::pg_catalog.int4 \
			AND (SELECT pg_catalog.count(*) FROM locked) OPERATOR(pg_catalog.<) $5::pg_catalog.int4 \
		ORDER BY row_kind DESC, priority, run_at_or_after, id",
		claims = &layout.queue_claims,
		high = &c::QUEUE_PRIORITY_HIGH,
		normal = &c::QUEUE_PRIORITY_NORMAL,
		low = &c::QUEUE_PRIORITY_LOW,
		minimum = &i64::MIN,
		clock = &PgStatementMicrosSql,
		counters = &layout.counters,
		pause_domain = &pause_domain,
		operation = &c::QUEUE_PAUSE_CLAIMS,
		row_kind_continue = &c::QUEUE_CLAIM_ROW_KIND_CONTINUE,
		jobs = &layout.queue_jobs,
		pending_i4 = &pending_i4,
		format_version = &format_version,
		max_format_version = &max_format_version,
		running_i2 = &running_i2,
		row_kind_claimed = &row_kind_claimed,
		row_kind_unsupported_pause = &row_kind_unsupported_pause,
		row_kind_unsupported_job = &row_kind_unsupported_job,
	)
}

pub(in crate::queue) enum Renewal {
	StartExecution,
	Heartbeat,
}

pub(in crate::queue) fn renew_claim_sql(layout: &PgLayout, renewal: Renewal) -> AuditedSql {
	audited_sql!(
		"target AS MATERIALIZED (\
			SELECT id, format_version, worker_owner_id, claim_token_hash FROM {claims} \
			WHERE id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea AND EXISTS (SELECT 1 FROM eligible) FOR UPDATE\
		), now_ts AS MATERIALIZED (SELECT {clock} AS ts FROM target), updated AS (\
			UPDATE {claims} c SET format_version = {format_version}, \
				execution_started_at = CASE WHEN {start} THEN COALESCE(c.execution_started_at, now_ts.ts) ELSE c.execution_started_at END, \
				execution_heartbeat_at = GREATEST(c.execution_heartbeat_at, now_ts.ts) \
			FROM target t CROSS JOIN now_ts \
			WHERE c.id OPERATOR(pg_catalog.=) t.id \
				AND t.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
				AND t.claim_token_hash OPERATOR(pg_catalog.=) $2::pg_catalog.bytea \
				AND t.worker_owner_id COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text COLLATE pg_catalog.\"C\" \
			RETURNING c.id\
		) SELECT t.format_version, EXISTS (SELECT 1 FROM updated) AS applied, admission.* FROM admission LEFT JOIN target t ON TRUE",
		claims = &layout.queue_claims,
		clock = &PgClockMicrosSql,
		start = &matches!(renewal, Renewal::StartExecution),
		format_version = &write_format_version(),
		max_format_version = &c::MAX_SUPPORTED_FORMAT_VERSION,
	)
}

pub(in crate::queue) fn heartbeat_batch_sql(layout: &PgLayout) -> AuditedSql {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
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
			SELECT j.id, j.format_version, j.claim_token_hash, j.worker_owner_id \
			FROM {claims} j \
			WHERE j.id OPERATOR(pg_catalog.=) ANY($1::pg_catalog.bytea[]) \
			ORDER BY j.id ASC \
			FOR UPDATE SKIP LOCKED\
		), \
		unavailable AS MATERIALIZED (\
			SELECT r.request_ordinal, seen.format_version, \
				seen.claim_token_hash OPERATOR(pg_catalog.=) r.claim_token_hash \
				AND seen.worker_owner_id COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) r.worker_owner_id COLLATE pg_catalog.\"C\" AS still_owned \
			FROM requested_jobs r JOIN {claims} seen ON seen.id OPERATOR(pg_catalog.=) r.job_id \
			WHERE NOT EXISTS (SELECT 1 FROM target WHERE target.id OPERATOR(pg_catalog.=) r.job_id)\
		), unsupported AS (\
			SELECT format_version FROM (SELECT format_version FROM target UNION ALL SELECT format_version FROM unavailable) versions \
			WHERE format_version OPERATOR(pg_catalog.<) 1 \
			   OR format_version OPERATOR(pg_catalog.>) {max_format_version}\
		), \
		renewed AS (\
			UPDATE {claims} j \
			SET format_version = {format_version}, \
			    execution_heartbeat_at = GREATEST(j.execution_heartbeat_at, now_ts.ts) \
			FROM target t \
			CROSS JOIN now_ts \
			WHERE j.id OPERATOR(pg_catalog.=) t.id \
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
		FROM renewed u \
		JOIN requested_jobs r \
		  ON r.job_id OPERATOR(pg_catalog.=) u.id \
		 AND r.claim_token_hash OPERATOR(pg_catalog.=) u.claim_token_hash \
		 AND r.worker_owner_id COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) u.worker_owner_id COLLATE pg_catalog.\"C\" \
		UNION ALL \
		SELECT 1::pg_catalog.int2 AS kind, 0::pg_catalog.int8 AS request_ordinal, format_version FROM unsupported \
		UNION ALL \
		SELECT 2::pg_catalog.int2, request_ordinal, 0::pg_catalog.int2 FROM unavailable WHERE still_owned",
		clock = &PgStatementMicrosSql,
		claims = &layout.queue_claims,
		format_version = &format_version,
		max_format_version = &max_format_version,
	)
}

// Deleting the active job cascades to exactly its claim. History has independent
// storage and indexes, so retention never adds to claim or heartbeat scans.
pub(in crate::queue) fn settle_claim_sql(layout: &PgLayout) -> AuditedSql {
	audited_sql!(
		"target AS MATERIALIZED (\
			SELECT j.id, GREATEST(j.format_version, c.format_version) AS format_version, c.claim_token_hash, c.worker_owner_id \
			FROM {claims} c JOIN {jobs} j ON j.id OPERATOR(pg_catalog.=) c.id \
			WHERE j.id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea AND j.status OPERATOR(pg_catalog.=) {running} \
			AND EXISTS (SELECT 1 FROM eligible) FOR UPDATE OF c, j\
		), now_ts AS MATERIALIZED (SELECT {clock} AS ts FROM target), settled AS (\
			DELETE FROM {jobs} j USING target t WHERE j.id OPERATOR(pg_catalog.=) t.id \
				AND t.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
				AND t.claim_token_hash OPERATOR(pg_catalog.=) $2::pg_catalog.bytea \
				AND t.worker_owner_id COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text COLLATE pg_catalog.\"C\" \
			RETURNING j.*\
		), archived AS (\
			INSERT INTO {history}(id,format_version,task_name,status,schema_identifier,schema_version,payload_format,priority,dead_letter_policy, \
				payload,dedupe_key,run_at_or_after,retry_count,max_retries,timeout_kind,timeout_micros,last_error,created_at,updated_at, \
				finished_at,original_job_id,dead_letter_reason) \
			SELECT COALESCE($6::pg_catalog.bytea,id), {format_version}, task_name, \
				CASE WHEN $4::pg_catalog.text IS NULL THEN {completed} WHEN $6::pg_catalog.bytea IS NULL THEN {failed} ELSE {letter} END, \
				schema_identifier,schema_version,payload_format,priority,dead_letter_policy,payload,dedupe_key,run_at_or_after, \
				CASE WHEN $5::pg_catalog.bool AND retry_count OPERATOR(pg_catalog.<) {maximum} THEN retry_count OPERATOR(pg_catalog.+) 1 ELSE retry_count END, \
				max_retries,timeout_kind,timeout_micros,COALESCE($4::pg_catalog.text,last_error),created_at,ts,ts, \
				CASE WHEN $6::pg_catalog.bytea IS NOT NULL THEN id END, $7::pg_catalog.int2 \
			FROM settled CROSS JOIN now_ts RETURNING id\
		) SELECT t.format_version,EXISTS(SELECT 1 FROM archived), admission.* FROM admission LEFT JOIN target t ON TRUE",
		jobs = &layout.queue_jobs,
		claims = &layout.queue_claims,
		history = &layout.queue_history,
		clock = &PgClockMicrosSql,
		format_version = &write_format_version(),
		max_format_version = &c::MAX_SUPPORTED_FORMAT_VERSION,
		running = &c::QUEUE_JOB_STATUS_CODE_RUNNING,
		completed = &c::QUEUE_JOB_STATUS_CODE_COMPLETED,
		failed = &c::QUEUE_JOB_STATUS_CODE_FAILED,
		letter = &c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER,
		maximum = &i32::MAX,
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
		"target AS MATERIALIZED (\
			SELECT j.id, GREATEST(j.format_version,c.format_version) AS format_version, j.status, c.worker_owner_id, c.claim_token_hash, c.execution_started_at \
			FROM {claims} c JOIN {jobs} j ON j.id OPERATOR(pg_catalog.=) c.id \
			WHERE j.id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			AND EXISTS (SELECT 1 FROM eligible) FOR UPDATE\
		), \
		now_ts AS MATERIALIZED (SELECT {clock} AS ts FROM target), \
		updated_jobs AS (\
			UPDATE {jobs} j \
			SET format_version = {format_version}, \
			    status = {pending_i2}, \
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
		), released AS (\
			DELETE FROM {claims} c USING updated_jobs j WHERE c.id OPERATOR(pg_catalog.=) j.id RETURNING c.id\
		) \
		SELECT t.format_version, EXISTS (SELECT 1 FROM released) AS applied, admission.* FROM admission LEFT JOIN target t ON TRUE",
		allow_started = &(filter.accepts(true)),
		allow_unstarted = &(filter.accepts(false)),
		clock = &PgClockMicrosSql,
		jobs = &layout.queue_jobs,
		claims = &layout.queue_claims,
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
			SELECT j.id, GREATEST(j.format_version,c.format_version) AS format_version, j.status, c.claim_token_hash, c.worker_owner_id, c.execution_started_at \
			FROM {claims} c JOIN {jobs} j ON j.id OPERATOR(pg_catalog.=) c.id \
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
		), released AS (\
			DELETE FROM {claims} c USING updated_jobs j WHERE c.id OPERATOR(pg_catalog.=) j.id RETURNING c.id\
		) \
		SELECT 0::pg_catalog.int2 AS kind, COALESCE(pg_catalog.sum(1::pg_catalog.int4), 0::pg_catalog.int8) AS returned_count, 0::pg_catalog.int2 AS format_version FROM released \
		UNION ALL \
		SELECT 1::pg_catalog.int2 AS kind, 0::pg_catalog.int8, format_version FROM unsupported",
		allow_started = &(filter.accepts(true)),
		allow_unstarted = &(filter.accepts(false)),
		clock = &PgClockMicrosSql,
		jobs = &layout.queue_jobs,
		claims = &layout.queue_claims,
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
		"target AS MATERIALIZED (\
			SELECT j.id, GREATEST(j.format_version,c.format_version) AS format_version, j.status, c.worker_owner_id, c.claim_token_hash, c.execution_started_at \
			FROM {claims} c JOIN {jobs} j ON j.id OPERATOR(pg_catalog.=) c.id \
			WHERE j.id OPERATOR(pg_catalog.=) $1::pg_catalog.bytea \
			AND EXISTS (SELECT 1 FROM eligible) FOR UPDATE\
		), \
		now_ts AS MATERIALIZED (SELECT {clock} AS ts FROM target), \
		updated_jobs AS (\
			UPDATE {jobs} j \
			SET format_version = {format_version}, \
			    status = {pending_i2}, \
			    run_at_or_after = now_ts.ts OPERATOR(pg_catalog.+) $4::pg_catalog.int8, \
			    retry_count = $5::pg_catalog.int4, \
			    last_error = $6::pg_catalog.text, \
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
		), released AS (\
			DELETE FROM {claims} c USING updated_jobs j WHERE c.id OPERATOR(pg_catalog.=) j.id RETURNING c.id\
		) \
		SELECT t.format_version, EXISTS (SELECT 1 FROM released) AS applied, admission.* FROM admission LEFT JOIN target t ON TRUE",
		clock = &PgClockMicrosSql,
		jobs = &layout.queue_jobs,
		claims = &layout.queue_claims,
		format_version = &format_version,
		max_format_version = &max_format_version,
		pending_i2 = &pending_i2,
		running_i4 = &running_i4,
	)
}
