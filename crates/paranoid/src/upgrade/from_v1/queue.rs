//! Legacy `0.0.1-pre.14` Queue full coexistence and lazy-migration bridge.
//!
//! All `V1Coexisting` operations lock records in `0.0.1-pre.14`'s canonical `(namespace, key)`
//! order (`active_dedupe` < `dead_letter_originals` < `dead_letters` < `jobs` < `pauses`),
//! preserve `payload_encoding` and `timeout` wire variants, and maintain exact `index_fields`
//! projections so live `0.0.1-pre.14` instances can read and mutate every row seamlessly.

use crate::installation::mode::RuntimeMode;
use std::collections::BTreeMap;

use primitives_rs::id::time_sortable::SortableId;
use subtle::ConstantTimeEq;

use crate::contract::constants as c;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::bytea::Bytea;
use crate::db::{AccessMode, Tx, Write, owned_portable_query};
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::write_format_version;
use crate::installation::layout::V1LegacyLayout;
use crate::queue::QueueDeadLetterPolicy;
use crate::queue::claim_token::hash_claim_token;
use crate::queue::job_model::HeartbeatOutcome;
use crate::queue::storage::{ActiveDedupe, ReturnPendingFilter};
use crate::upgrade::from_v1::codec::{
	DecodedV1DeadLetter, DecodedV1Job, NewV1QueueJob, V1JobClaim, V1JobLifecycle,
	V1JobPayloadStorage, V1NewJobTimeout, decode_active_dedupe_body, decode_queue_dead_letter_body,
	decode_queue_job_body, decode_queue_job_payload_body, decode_queue_pause_body,
	encode_active_dedupe_body, encode_active_dedupe_key, encode_queue_dead_letter_body_and_index,
	encode_queue_dead_letter_original_body, encode_queue_job_body_and_index,
	encode_queue_pause_key, encode_queue_pause_key_body_and_index, encode_queue_pending_job,
	encode_queue_pending_job_with_wire, encode_v1_index_text, queue_job_payload_key,
	validate_queue_dead_letter_original,
};
use crate::upgrade::from_v1::v1_table::{
	delete_row, delete_row_returning_body, insert_migrated_counter_row, insert_permanent_row,
	lock_body, peek_body, reserve_and_lock_placeholder, update_permanent_row,
};
use crate::upgrade::from_v1::{V1BridgeError, read_statement_clock};

/// Outcome of attempting to enqueue one pending Queue job into legacy `paranoid_queue` during
/// `V1Coexisting`.
pub(crate) enum V1EnqueueOutcome {
	Enqueued {
		job_id: [u8; 16],
		deduplicated: bool,
	},
	QueuePaused,
	TaskPaused,
	Cutover,
}

/// Outcome of claiming due jobs in legacy `paranoid_queue` during `V1Coexisting`.
pub(crate) enum V1ClaimOutcome {
	Claimed(Vec<(DecodedV1Job, String)>),
	Cutover,
}

/// Outcome of a claim-authorized single-job update in legacy `paranoid_queue` during `V1Coexisting`.
pub(crate) enum V1OwnedUpdateOutcome {
	Applied,
	NotRunning,
	Cutover,
}

/// Outcome of terminally failing a claimed running job in legacy `paranoid_queue`.
pub(crate) enum V1FailOutcome {
	Applied(Option<[u8; 16]>),
	NotRunning,
	Cutover,
}

/// Outcome of an operator job change (`cancel_pending_job` or `retry_failed_job`) in v1 storage.
pub(crate) enum V1JobChangeOutcome {
	Changed,
	NotFound,
	StatusMismatch(i16),
	DedupeKeyHeld,
	Cutover,
}

/// Outcome of requeuing a dead letter in legacy `paranoid_queue`.
pub(crate) enum V1RequeueOutcome {
	Requeued,
	NotFound,
	DedupeKeyHeld,
	Cutover,
}

/// Outcome of deleting a dead letter in legacy `paranoid_queue`.
pub(crate) enum V1DeleteDeadLetterOutcome {
	Deleted,
	NotFound,
	Cutover,
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn claim_token_matches(stored: Option<&[u8; 32]>, expected: &[u8; 32]) -> bool {
	stored.is_some_and(|token| bool::from(token.ct_eq(expected)))
}

fn decode_companion_payload(job_id: [u8; 16], bytes: &[u8]) -> Result<String, V1BridgeError> {
	let (payload_job_id, _created_at, payload_json) =
		decode_queue_job_payload_body(bytes).map_err(V1BridgeError::Decode)?;
	if payload_job_id != job_id {
		return Err(V1BridgeError::Decode(
			"v1 queue payload row job_id does not match job metadata id".to_owned(),
		));
	}
	Ok(payload_json)
}

async fn load_v1_job_payload(
	tx: &mut Tx<'_, impl AccessMode>,
	v1: &V1LegacyLayout,
	job: &DecodedV1Job,
	label: &'static str,
) -> Result<String, V1BridgeError> {
	if let V1JobPayloadStorage::Inline(payload_json) = &job.payload {
		return Ok(payload_json.clone());
	}
	let payload_key = queue_job_payload_key(&job.id);
	let bytes = peek_body(
		tx,
		&v1.queue,
		c::V1_NAMESPACE_QUEUE_JOBS,
		&payload_key,
		label,
	)
	.await?
	.ok_or_else(|| {
		V1BridgeError::Decode(
			"v1 version-2 queue job is missing its companion payload row".to_owned(),
		)
	})?;
	decode_companion_payload(job.id, &bytes)
}

async fn lock_owned_running_job(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	job_id: [u8; 16],
	claim_token: &[u8; 32],
	owner: &str,
	label: &'static str,
) -> Result<Option<DecodedV1Job>, V1BridgeError> {
	let Some(body) = lock_body(tx, &v1.queue, c::V1_NAMESPACE_QUEUE_JOBS, &job_id, label).await?
	else {
		return Ok(None);
	};
	let job = decode_queue_job_body(&job_id, &body).map_err(V1BridgeError::Decode)?;
	if !matches!(job.lifecycle, V1JobLifecycle::Running { .. })
		|| job.lifecycle.worker_owner_id() != Some(owner)
		|| !claim_token_matches(job.lifecycle.claim_token(), claim_token)
	{
		return Ok(None);
	}
	Ok(Some(job))
}

async fn update_v1_job_row(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	job: &DecodedV1Job,
	label: &'static str,
) -> Result<(), V1BridgeError> {
	let (body, index_fields) =
		encode_queue_job_body_and_index(job).map_err(V1BridgeError::Decode)?;
	update_permanent_row(
		tx,
		&v1.queue,
		c::V1_NAMESPACE_QUEUE_JOBS,
		&job.id,
		&body,
		job.updated_at,
		Some(&index_fields),
		label,
	)
	.await?;
	Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn insert_v1_pending_job_rows(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	job_id: [u8; 16],
	meta_body: &[u8],
	payload_body: Option<&[u8]>,
	index_fields: &serde_json::Value,
	now_micros: i64,
	label: &'static str,
) -> Result<(), V1BridgeError> {
	if let Some(payload_body) = payload_body {
		let payload_key = queue_job_payload_key(&job_id);
		insert_permanent_row(
			tx,
			&v1.queue,
			c::V1_NAMESPACE_QUEUE_JOBS,
			&payload_key,
			payload_body,
			now_micros,
			None,
			label,
		)
		.await?;
	}
	insert_permanent_row(
		tx,
		&v1.queue,
		c::V1_NAMESPACE_QUEUE_JOBS,
		&job_id,
		meta_body,
		now_micros,
		Some(index_fields),
		label,
	)
	.await
}

async fn delete_v1_job_rows(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	job_id: &[u8; 16],
	has_separate_payload: bool,
	label: &'static str,
) -> Result<(), V1BridgeError> {
	delete_row(tx, &v1.queue, c::V1_NAMESPACE_QUEUE_JOBS, job_id, label).await?;
	if has_separate_payload {
		let payload_key = queue_job_payload_key(job_id);
		delete_row(
			tx,
			&v1.queue,
			c::V1_NAMESPACE_QUEUE_JOBS,
			&payload_key,
			label,
		)
		.await?;
	}
	Ok(())
}

async fn delete_v1_dead_letter_original(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	dead_letter: &DecodedV1DeadLetter,
	label: &'static str,
) -> Result<(), V1BridgeError> {
	let body = delete_row_returning_body(
		tx,
		&v1.queue,
		c::V1_NAMESPACE_QUEUE_DEAD_LETTER_ORIGINALS,
		&dead_letter.original_job_id,
		label,
	)
	.await?
	.ok_or_else(|| V1BridgeError::Decode("v1 dead letter original mapping is missing".into()))?;
	validate_queue_dead_letter_original(dead_letter, &body).map_err(V1BridgeError::Decode)
}

async fn delete_v1_dead_letter_and_original(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	dead_letter: &DecodedV1DeadLetter,
	label: &'static str,
) -> Result<(), V1BridgeError> {
	delete_v1_dead_letter_original(tx, v1, dead_letter, label).await?;
	delete_row(
		tx,
		&v1.queue,
		c::V1_NAMESPACE_QUEUE_DEAD_LETTERS,
		&dead_letter.id,
		label,
	)
	.await
}

fn check_active_dedupe_owner(
	job: &DecodedV1Job,
	task_name: &str,
	dedupe_key: &str,
) -> Result<(), V1BridgeError> {
	if job.active_dedupe() != Some((task_name, dedupe_key)) {
		return Err(V1BridgeError::Decode(
			"v1 active dedupe mapping disagrees with owner job".into(),
		));
	}
	Ok(())
}

async fn reserve_and_lock_v1_active_dedupe(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	task_name: &str,
	dedupe_key: &str,
	label: &'static str,
) -> Result<(Vec<u8>, Option<[u8; 16]>), V1BridgeError> {
	let key = encode_active_dedupe_key(task_name, dedupe_key).map_err(V1BridgeError::Decode)?;
	let owner = match reserve_and_lock_placeholder(
		tx,
		&v1.queue,
		c::V1_NAMESPACE_QUEUE_ACTIVE_DEDUPE,
		&key,
		label,
	)
	.await?
	{
		Some(bytes) => {
			let owner_job_id =
				decode_active_dedupe_body(&key, &bytes).map_err(V1BridgeError::Decode)?;
			// Membership changes require the dedupe lock held above.
			let job_body = peek_body(
				tx,
				&v1.queue,
				c::V1_NAMESPACE_QUEUE_JOBS,
				&owner_job_id,
				label,
			)
			.await?
			.ok_or_else(|| V1BridgeError::Decode("v1 active dedupe owner is missing".into()))?;
			let job =
				decode_queue_job_body(&owner_job_id, &job_body).map_err(V1BridgeError::Decode)?;
			check_active_dedupe_owner(&job, task_name, dedupe_key)?;
			Some(owner_job_id)
		}
		None => None,
	};
	Ok((key, owner))
}

#[allow(clippy::too_many_arguments)]
async fn write_v1_active_dedupe_row(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	record_key: &[u8],
	task_name: &str,
	dedupe_key: &str,
	job_id: [u8; 16],
	now_micros: i64,
	label: &'static str,
) -> Result<(), V1BridgeError> {
	let dedupe_body =
		encode_active_dedupe_body(task_name, dedupe_key, job_id).map_err(V1BridgeError::Decode)?;
	let affected = update_permanent_row(
		tx,
		&v1.queue,
		c::V1_NAMESPACE_QUEUE_ACTIVE_DEDUPE,
		record_key,
		&dedupe_body,
		now_micros,
		None,
		label,
	)
	.await?;
	if affected != 1 {
		return Err(V1BridgeError::Decode(format!(
			"v1 active_dedupe write expected 1 updated row, got {affected}"
		)));
	}
	Ok(())
}

async fn lock_existing_v1_active_dedupe(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	task_name: &str,
	dedupe_key: Option<&str>,
	label: &'static str,
) -> Result<Option<(Vec<u8>, Option<[u8; 16]>)>, V1BridgeError> {
	let Some(dk) = dedupe_key else {
		return Ok(None);
	};
	let key = encode_active_dedupe_key(task_name, dk).map_err(V1BridgeError::Decode)?;
	// A failed job can become pending between the initial read and the job lock.
	// Reserve a missing key so a concurrent retry cannot recreate its mapping in that gap.
	let owner = match reserve_and_lock_placeholder(
		tx,
		&v1.queue,
		c::V1_NAMESPACE_QUEUE_ACTIVE_DEDUPE,
		&key,
		label,
	)
	.await?
	{
		Some(bytes) => {
			let id = decode_active_dedupe_body(&key, &bytes).map_err(V1BridgeError::Decode)?;
			Some(id)
		}
		None => None,
	};
	Ok(Some((key, owner)))
}

async fn delete_owned_v1_active_dedupe(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	locked_dedupe: Option<(Vec<u8>, Option<[u8; 16]>)>,
	job_id: [u8; 16],
	label: &'static str,
) -> Result<(), V1BridgeError> {
	if let Some((dedupe_key_bytes, owner_id)) = locked_dedupe {
		if owner_id != Some(job_id) {
			return Err(V1BridgeError::Decode(
				"v1 active job lacks its own dedupe mapping".into(),
			));
		}
		delete_row(
			tx,
			&v1.queue,
			c::V1_NAMESPACE_QUEUE_ACTIVE_DEDUPE,
			&dedupe_key_bytes,
			label,
		)
		.await?;
	}
	Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn move_v1_job_to_dead_letter(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	job: &DecodedV1Job,
	dead_letter_id: Option<[u8; 16]>,
	retry_count: i32,
	last_error: Option<String>,
	reason_code: i16,
	now_micros: i64,
	label: &'static str,
) -> Result<[u8; 16], V1BridgeError> {
	let dead_letter_id = match dead_letter_id {
		Some(id) => id,
		None => SortableId::generate()
			.map_err(|error| {
				V1BridgeError::Decode(format!("failed to generate dead letter ID: {error}"))
			})?
			.into_bytes(),
	};
	let payload_json = load_v1_job_payload(tx, v1, job, label).await?;
	delete_v1_job_rows(tx, v1, &job.id, job.has_separate_payload(), label).await?;
	let dead_letter = DecodedV1DeadLetter {
		id: dead_letter_id,
		original_job_id: job.id,
		task_name: job.task_name.clone(),
		payload_json,
		payload_encoding: job.payload_encoding.clone(),
		dedupe_key: job.dedupe_key.clone(),
		retry_count,
		max_retries: job.max_retries,
		timeout_kind: job.timeout_kind,
		timeout_micros: job.timeout_micros,
		raw_timeout: job.raw_timeout.clone(),
		last_error,
		reason_code,
		dead_lettered_at: now_micros,
		created_at: job.created_at,
	};
	let (dead_letter_body, dead_letter_index_fields) =
		encode_queue_dead_letter_body_and_index(&dead_letter, now_micros)
			.map_err(V1BridgeError::Decode)?;
	let original_body =
		encode_queue_dead_letter_original_body(dead_letter.original_job_id, dead_letter.id)
			.map_err(V1BridgeError::Decode)?;
	insert_permanent_row(
		tx,
		&v1.queue,
		c::V1_NAMESPACE_QUEUE_DEAD_LETTER_ORIGINALS,
		&dead_letter.original_job_id,
		&original_body,
		now_micros,
		None,
		label,
	)
	.await?;
	insert_permanent_row(
		tx,
		&v1.queue,
		c::V1_NAMESPACE_QUEUE_DEAD_LETTERS,
		&dead_letter.id,
		&dead_letter_body,
		now_micros,
		Some(&dead_letter_index_fields),
		label,
	)
	.await?;
	Ok(dead_letter_id)
}

fn append_stale_error(existing: Option<String>) -> String {
	match existing {
		None => c::QUEUE_STALE_EXECUTION_ERROR_MESSAGE.to_owned(),
		Some(prev) => format!("{prev} | {}", c::QUEUE_STALE_EXECUTION_ERROR_MESSAGE),
	}
}

// ---------------------------------------------------------------------------
// V1Coexisting write and worker operations
// ---------------------------------------------------------------------------

/// Enqueues one pending Queue job into legacy `paranoid_queue` during `V1Coexisting`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn enqueue_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	task_name: &str,
	payload_json: &[u8],
	max_retries: u32,
	timeout: V1NewJobTimeout,
	run_at_or_after: Option<i64>,
	dedupe_key: Option<&str>,
) -> Result<V1EnqueueOutcome, V1BridgeError> {
	let Some(control) = tx.v1_control() else {
		return Ok(V1EnqueueOutcome::Cutover);
	};

	let global_pause_key = encode_queue_pause_key(None);
	let task_pause_key = encode_queue_pause_key(Some(task_name));
	let pause_sql = audited_sql!(
		"SELECT key \
		 FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND (key OPERATOR(pg_catalog.=) $2 OR key OPERATOR(pg_catalog.=) $3) \
		   AND body IS NOT NULL",
		table = &ctx.v1_layout.queue,
	);
	let pause_rows: Vec<(Bytea,)> = tx
		.fetch_all_as(
			c::QUEUE_ENQUEUE_LABEL,
			owned_portable_query(pause_sql)
				.bind_validated(c::V1_NAMESPACE_QUEUE_PAUSES)
				.bind_validated(global_pause_key.as_slice())
				.bind_validated(task_pause_key.as_slice()),
		)
		.await?;
	if pause_rows
		.iter()
		.any(|(Bytea(k),)| k.as_slice() == global_pause_key.as_slice())
	{
		return Ok(V1EnqueueOutcome::QueuePaused);
	}
	if pause_rows
		.iter()
		.any(|(Bytea(k),)| k.as_slice() == task_pause_key.as_slice())
	{
		return Ok(V1EnqueueOutcome::TaskPaused);
	}

	let payload_str = std::str::from_utf8(payload_json)
		.map_err(|_| V1BridgeError::Decode("queue payload JSON is not valid UTF-8".to_owned()))?;
	let dedupe_record_key = if let Some(dk) = dedupe_key {
		let (key, existing_owner) = reserve_and_lock_v1_active_dedupe(
			tx,
			&ctx.v1_layout,
			task_name,
			dk,
			c::QUEUE_ENQUEUE_LABEL,
		)
		.await?;
		if let Some(existing_job_id) = existing_owner {
			return Ok(V1EnqueueOutcome::Enqueued {
				job_id: existing_job_id,
				deduplicated: true,
			});
		}
		Some((dk, key))
	} else {
		None
	};

	let job_id_bytes = SortableId::generate()
		.map_err(|error| V1BridgeError::Decode(format!("failed to generate job ID: {error}")))?
		.into_bytes();
	let now_micros = read_statement_clock(tx, c::QUEUE_ENQUEUE_LABEL).await?;
	let (meta_body, payload_body, index_fields) = encode_queue_pending_job(
		control.queue_job_writer_version,
		&NewV1QueueJob {
			id: job_id_bytes,
			task_name,
			payload_json: payload_str,
			max_retries,
			timeout,
			run_at_or_after: run_at_or_after.unwrap_or(now_micros),
			dedupe_key,
			now_micros,
		},
	)
	.map_err(V1BridgeError::Decode)?;
	insert_v1_pending_job_rows(
		tx,
		&ctx.v1_layout,
		job_id_bytes,
		&meta_body,
		payload_body.as_deref(),
		&index_fields,
		now_micros,
		c::QUEUE_ENQUEUE_LABEL,
	)
	.await?;
	if let Some((dk, key)) = dedupe_record_key {
		write_v1_active_dedupe_row(
			tx,
			&ctx.v1_layout,
			&key,
			task_name,
			dk,
			job_id_bytes,
			now_micros,
			c::QUEUE_ENQUEUE_LABEL,
		)
		.await?;
	}
	Ok(V1EnqueueOutcome::Enqueued {
		job_id: job_id_bytes,
		deduplicated: false,
	})
}

/// Claims up to `tokens.len()` due pending jobs for unpaused `task_names` from legacy
/// `paranoid_queue` during `V1Coexisting`.
pub(crate) async fn claim_due_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	task_names: &[&str],
	owner: &crate::queue::WorkerOwnerId,
	tokens: &[crate::queue::WorkerClaimToken],
) -> Result<V1ClaimOutcome, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(V1ClaimOutcome::Cutover);
	}
	if task_names.is_empty() || tokens.is_empty() {
		return Ok(V1ClaimOutcome::Claimed(Vec::new()));
	}

	let now_micros = read_statement_clock(tx, c::QUEUE_CLAIM_DUE_LABEL).await?;
	let hex_pending = encode_v1_index_text(c::QUEUE_JOB_STATUS_PENDING);
	let hex_tasks: Vec<String> = task_names.iter().map(|n| encode_v1_index_text(n)).collect();
	let global_pause_key = encode_queue_pause_key(None);
	let task_pause_prefix = [
		c::V1_QUEUE_PAUSE_KEY_VERSION,
		c::V1_QUEUE_PAUSE_KEY_TASK_TAG,
	];
	let limit = i64::try_from(tokens.len()).unwrap_or(i64::MAX);

	let select_sql = audited_sql!(
		"SELECT job.key, job.body, job.index_fields OPERATOR(pg_catalog.->) $6::pg_catalog.text \
		        OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text \
		 FROM {table} AS job \
		 WHERE job.namespace OPERATOR(pg_catalog.=) $1 \
		   AND job.body IS NOT NULL \
		   AND (job.index_fields OPERATOR(pg_catalog.->) $2::pg_catalog.text \
		       OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text) \
		       COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text \
		   AND ((job.index_fields OPERATOR(pg_catalog.->) $4::pg_catalog.text \
		       OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text))::pg_catalog.int8 \
		       OPERATOR(pg_catalog.<=) $5::pg_catalog.int8 \
		   AND (job.index_fields OPERATOR(pg_catalog.->) $6::pg_catalog.text \
		       OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text) \
		       COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) ANY($7::pg_catalog.text[]) \
		   AND NOT EXISTS (\
		       SELECT 1 FROM {table} AS pause \
		       WHERE pause.namespace OPERATOR(pg_catalog.=) $8 \
		         AND pause.body IS NOT NULL \
		         AND (pause.key OPERATOR(pg_catalog.=) $9 \
		             OR pause.key OPERATOR(pg_catalog.=) ($10 \
		                 OPERATOR(pg_catalog.||) pg_catalog.decode(\
		                     job.index_fields OPERATOR(pg_catalog.->) $6::pg_catalog.text \
		                         OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text, \
		                     'hex')))) \
		 ORDER BY ((job.index_fields OPERATOR(pg_catalog.->) $4::pg_catalog.text \
		     OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text))::pg_catalog.int8 ASC, \
		     job.key ASC \
		 LIMIT $11::pg_catalog.int8 \
		 FOR UPDATE OF job SKIP LOCKED",
		table = &ctx.v1_layout.queue,
	);
	let rows: Vec<(Bytea, Bytea, String)> = tx
		.fetch_all_as(
			c::QUEUE_CLAIM_DUE_LABEL,
			owned_portable_query(select_sql)
				.bind_validated(c::V1_NAMESPACE_QUEUE_JOBS)
				.bind_validated(c::V1_QUEUE_FIELD_STATUS_HEX)
				.bind_validated(hex_pending.as_str())
				.bind_validated(c::V1_QUEUE_FIELD_RUN_AT_OR_AFTER_HEX)
				.bind_validated(now_micros)
				.bind_validated(c::V1_QUEUE_FIELD_TASK_NAME_HEX)
				.bind_validated(hex_tasks)
				.bind_validated(c::V1_NAMESPACE_QUEUE_PAUSES)
				.bind_validated(global_pause_key.as_slice())
				.bind_validated(task_pause_prefix.as_slice())
				.bind_validated(limit),
		)
		.await?;

	let mut claimed = Vec::with_capacity(rows.len());
	for ((Bytea(key), Bytea(body), indexed_task), token) in rows.into_iter().zip(tokens.iter()) {
		let mut job = decode_queue_job_body(&key, &body).map_err(V1BridgeError::Decode)?;
		if encode_v1_index_text(&job.task_name) != indexed_task {
			return Err(V1BridgeError::Decode(
				"v1 job task disagrees with its index".into(),
			));
		}
		if !matches!(job.lifecycle, V1JobLifecycle::Pending) || job.run_at_or_after > now_micros {
			continue;
		}
		let payload_json =
			load_v1_job_payload(tx, &ctx.v1_layout, &job, c::QUEUE_CLAIM_DUE_LABEL).await?;
		job.lifecycle = V1JobLifecycle::Running {
			worker_owner_id: owner.clone(),
			claim: V1JobClaim::NativePrivate(token.clone()),
			claimed_at: now_micros,
			execution_started_at: None,
			execution_heartbeat_at: now_micros,
		};
		job.updated_at = now_micros;
		update_v1_job_row(tx, &ctx.v1_layout, &job, c::QUEUE_CLAIM_DUE_LABEL).await?;
		claimed.push((job, payload_json));
	}
	Ok(V1ClaimOutcome::Claimed(claimed))
}

/// Marks a claimed running job as started in legacy `paranoid_queue` during `V1Coexisting`.
pub(crate) async fn start_execution_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	job_id: [u8; 16],
	claim_token: &[u8; 32],
	owner: &str,
) -> Result<V1OwnedUpdateOutcome, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(V1OwnedUpdateOutcome::Cutover);
	}
	let Some(mut job) = lock_owned_running_job(
		tx,
		&ctx.v1_layout,
		job_id,
		claim_token,
		owner,
		c::QUEUE_START_EXECUTION_LABEL,
	)
	.await?
	else {
		return Ok(V1OwnedUpdateOutcome::NotRunning);
	};
	let now_micros = read_statement_clock(tx, c::QUEUE_START_EXECUTION_LABEL).await?;
	if let V1JobLifecycle::Running {
		execution_started_at,
		execution_heartbeat_at,
		..
	} = &mut job.lifecycle
	{
		*execution_started_at = Some(now_micros);
		*execution_heartbeat_at = (*execution_heartbeat_at).max(now_micros);
	}
	job.updated_at = now_micros;
	update_v1_job_row(tx, &ctx.v1_layout, &job, c::QUEUE_START_EXECUTION_LABEL).await?;
	Ok(V1OwnedUpdateOutcome::Applied)
}

async fn apply_heartbeat_in_v1_locked(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	job_id: [u8; 16],
	claim_token: &[u8; 32],
	owner: &str,
	now_micros: i64,
) -> Result<bool, V1BridgeError> {
	let Some(mut job) =
		lock_owned_running_job(tx, v1, job_id, claim_token, owner, c::QUEUE_HEARTBEAT_LABEL)
			.await?
	else {
		return Ok(false);
	};
	if let V1JobLifecycle::Running {
		execution_heartbeat_at,
		..
	} = &mut job.lifecycle
	{
		*execution_heartbeat_at = (*execution_heartbeat_at).max(now_micros);
	}
	job.updated_at = now_micros;
	update_v1_job_row(tx, v1, &job, c::QUEUE_HEARTBEAT_LABEL).await?;
	Ok(true)
}

/// Refreshes a claimed running job's heartbeat monotonically in legacy `paranoid_queue`.
pub(crate) async fn heartbeat_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	job_id: [u8; 16],
	claim_token: &[u8; 32],
	owner: &str,
) -> Result<V1OwnedUpdateOutcome, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(V1OwnedUpdateOutcome::Cutover);
	}
	let now_micros = read_statement_clock(tx, c::QUEUE_HEARTBEAT_LABEL).await?;
	Ok(
		if apply_heartbeat_in_v1_locked(tx, &ctx.v1_layout, job_id, claim_token, owner, now_micros)
			.await?
		{
			V1OwnedUpdateOutcome::Applied
		} else {
			V1OwnedUpdateOutcome::NotRunning
		},
	)
}

/// Renews available legacy rows and reports rows that another transaction has locked.
/// The caller pins legacy storage for this transaction.
pub(crate) async fn heartbeat_available_jobs(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	claims: &[([u8; 16], [u8; 32], &str)],
) -> Result<Vec<HeartbeatOutcome>, V1BridgeError> {
	let ids: Vec<Vec<u8>> = claims.iter().map(|claim| claim.0.to_vec()).collect();
	let sql = audited_sql!(
		"WITH locked AS MATERIALIZED (SELECT key, body FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 AND key OPERATOR(pg_catalog.=) ANY($2::pg_catalog.bytea[]) \
		 ORDER BY key FOR UPDATE SKIP LOCKED) \
		 SELECT requested_jobs.request_ordinal, locked.key IS NULL, CASE WHEN locked.key IS NULL THEN seen.body ELSE locked.body END, {clock} \
		 FROM pg_catalog.unnest($2::pg_catalog.bytea[]) WITH ORDINALITY AS requested_jobs(key,request_ordinal) \
		 LEFT JOIN {table} seen ON seen.namespace OPERATOR(pg_catalog.=) $1 AND seen.key OPERATOR(pg_catalog.=) requested_jobs.key \
		 LEFT JOIN locked ON locked.key OPERATOR(pg_catalog.=) requested_jobs.key ORDER BY requested_jobs.request_ordinal",
		table = &v1.queue,
		clock = &PgStatementMicrosSql,
	);
	let rows: Vec<(i64, bool, Option<Bytea>, i64)> = tx
		.fetch_all_as(
			c::QUEUE_HEARTBEAT_LABEL,
			owned_portable_query(sql)
				.bind_validated(c::V1_NAMESPACE_QUEUE_JOBS)
				.bind_validated(ids),
		)
		.await?;
	let mut outcomes = Vec::with_capacity(rows.len());
	for ((_, contended, body, now), (job_id, token, owner)) in rows.into_iter().zip(claims) {
		let Some(Bytea(body)) = body else {
			outcomes.push(HeartbeatOutcome::NotHeld);
			continue;
		};
		let mut job = decode_queue_job_body(job_id, &body).map_err(V1BridgeError::Decode)?;
		if job.lifecycle.worker_owner_id() != Some(*owner)
			|| !claim_token_matches(job.lifecycle.claim_token(), token)
		{
			outcomes.push(HeartbeatOutcome::NotHeld);
			continue;
		}
		if let V1JobLifecycle::Running {
			execution_heartbeat_at,
			..
		} = &mut job.lifecycle
		{
			if contended {
				outcomes.push(HeartbeatOutcome::Contended);
				continue;
			}
			*execution_heartbeat_at = (*execution_heartbeat_at).max(now);
			job.updated_at = now;
			update_v1_job_row(tx, v1, &job, c::QUEUE_HEARTBEAT_LABEL).await?;
			outcomes.push(HeartbeatOutcome::Renewed);
		} else {
			outcomes.push(HeartbeatOutcome::NotHeld);
		}
	}
	Ok(outcomes)
}

/// Completes a claimed running job and releases any active dedupe row in legacy `paranoid_queue`.
pub(crate) async fn complete_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	job_id: [u8; 16],
	task_name: &str,
	dedupe_key: Option<&str>,
	claim_token: &[u8; 32],
	owner: &str,
) -> Result<V1OwnedUpdateOutcome, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(V1OwnedUpdateOutcome::Cutover);
	}
	// Lock `active_dedupe` before `jobs` to match `0.0.1-pre.14` canonical `(namespace, key)` order.
	let locked_dedupe = lock_existing_v1_active_dedupe(
		tx,
		&ctx.v1_layout,
		task_name,
		dedupe_key,
		c::QUEUE_COMPLETE_LABEL,
	)
	.await?;
	let Some(mut job) = lock_owned_running_job(
		tx,
		&ctx.v1_layout,
		job_id,
		claim_token,
		owner,
		c::QUEUE_COMPLETE_LABEL,
	)
	.await?
	else {
		return Ok(V1OwnedUpdateOutcome::NotRunning);
	};
	let now_micros = read_statement_clock(tx, c::QUEUE_COMPLETE_LABEL).await?;
	delete_owned_v1_active_dedupe(
		tx,
		&ctx.v1_layout,
		locked_dedupe,
		job.id,
		c::QUEUE_COMPLETE_LABEL,
	)
	.await?;
	job.lifecycle = V1JobLifecycle::Completed {
		finished_at: now_micros,
	};
	job.updated_at = now_micros;
	update_v1_job_row(tx, &ctx.v1_layout, &job, c::QUEUE_COMPLETE_LABEL).await?;
	Ok(V1OwnedUpdateOutcome::Applied)
}

async fn apply_return_pending_in_v1_locked(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	job_id: [u8; 16],
	claim_token: &[u8; 32],
	owner: &str,
	filter: ReturnPendingFilter,
	now_micros: i64,
) -> Result<bool, V1BridgeError> {
	let Some(mut job) = lock_owned_running_job(
		tx,
		v1,
		job_id,
		claim_token,
		owner,
		c::QUEUE_RETURN_PENDING_LABEL,
	)
	.await?
	else {
		return Ok(false);
	};
	let started = job.lifecycle.execution_started_at().is_some();
	if !filter.accepts(started) {
		return Ok(false);
	}
	job.lifecycle = V1JobLifecycle::Pending;
	job.updated_at = now_micros;
	update_v1_job_row(tx, v1, &job, c::QUEUE_RETURN_PENDING_LABEL).await?;
	Ok(true)
}

/// Returns one claimed running job to `Pending` in legacy `paranoid_queue`.
pub(crate) async fn return_pending_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	job_id: [u8; 16],
	claim_token: &[u8; 32],
	owner: &str,
	filter: ReturnPendingFilter,
) -> Result<V1OwnedUpdateOutcome, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(V1OwnedUpdateOutcome::Cutover);
	}
	let now_micros = read_statement_clock(tx, c::QUEUE_RETURN_PENDING_LABEL).await?;
	Ok(
		if apply_return_pending_in_v1_locked(
			tx,
			&ctx.v1_layout,
			job_id,
			claim_token,
			owner,
			filter,
			now_micros,
		)
		.await?
		{
			V1OwnedUpdateOutcome::Applied
		} else {
			V1OwnedUpdateOutcome::NotRunning
		},
	)
}

/// Returns a batch of claimed running jobs to `Pending` in legacy `paranoid_queue`.
pub(crate) async fn return_claims_batch_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	claims: &[([u8; 16], [u8; 32], &str)],
	filter: ReturnPendingFilter,
) -> Result<Option<u64>, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(None);
	}
	if claims.is_empty() {
		return Ok(Some(0));
	}
	let mut ordered: Vec<usize> = (0..claims.len()).collect();
	ordered.sort_by_key(|&index| claims[index].0);
	let now_micros = read_statement_clock(tx, c::QUEUE_RETURN_PENDING_LABEL).await?;
	let mut returned = 0_u64;
	for index in ordered {
		let (job_id, token, owner) = claims[index];
		if apply_return_pending_in_v1_locked(
			tx,
			&ctx.v1_layout,
			job_id,
			&token,
			owner,
			filter,
			now_micros,
		)
		.await?
		{
			returned += 1;
		}
	}
	Ok(Some(returned))
}

/// Schedules a claimed running job for retry in legacy `paranoid_queue`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn schedule_retry_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	job_id: [u8; 16],
	claim_token: &[u8; 32],
	owner: &str,
	new_retry_count: i32,
	delay_micros: i64,
	error_msg: &str,
) -> Result<V1OwnedUpdateOutcome, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(V1OwnedUpdateOutcome::Cutover);
	}
	let Some(mut job) = lock_owned_running_job(
		tx,
		&ctx.v1_layout,
		job_id,
		claim_token,
		owner,
		c::QUEUE_SCHEDULE_RETRY_LABEL,
	)
	.await?
	else {
		return Ok(V1OwnedUpdateOutcome::NotRunning);
	};
	let now_micros = read_statement_clock(tx, c::QUEUE_SCHEDULE_RETRY_LABEL).await?;
	let next_run_at = now_micros.checked_add(delay_micros).ok_or_else(|| {
		V1BridgeError::Decode("v1 retry run_at_or_after overflowed i64".to_owned())
	})?;
	job.lifecycle = V1JobLifecycle::Pending;
	job.run_at_or_after = next_run_at;
	job.retry_count = new_retry_count;
	job.last_error = Some(error_msg.to_owned());
	job.updated_at = now_micros;
	update_v1_job_row(tx, &ctx.v1_layout, &job, c::QUEUE_SCHEDULE_RETRY_LABEL).await?;
	Ok(V1OwnedUpdateOutcome::Applied)
}

/// Terminally fails a claimed running job in legacy `paranoid_queue`, either marking it `Failed`
/// (`KeepFailed`) or moving it into `dead_letters` + `dead_letter_originals` (`MoveToDeadLetters`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn fail_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	job_id: [u8; 16],
	task_name: &str,
	dedupe_key: Option<&str>,
	claim_token: &[u8; 32],
	owner: &str,
	error_msg: &str,
	increment_retry: bool,
	dead_letter_reason_code: i16,
	dead_letter_id: Option<[u8; 16]>,
) -> Result<V1FailOutcome, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(V1FailOutcome::Cutover);
	}
	// Canonical lock order: `active_dedupe` before `jobs`.
	let locked_dedupe = lock_existing_v1_active_dedupe(
		tx,
		&ctx.v1_layout,
		task_name,
		dedupe_key,
		c::QUEUE_FAIL_LABEL,
	)
	.await?;
	let Some(mut job) = lock_owned_running_job(
		tx,
		&ctx.v1_layout,
		job_id,
		claim_token,
		owner,
		c::QUEUE_FAIL_LABEL,
	)
	.await?
	else {
		return Ok(V1FailOutcome::NotRunning);
	};
	let now_micros = read_statement_clock(tx, c::QUEUE_FAIL_LABEL).await?;
	let updated_retry_count = if increment_retry && job.retry_count < i32::MAX {
		job.retry_count + 1
	} else {
		job.retry_count
	};
	delete_owned_v1_active_dedupe(
		tx,
		&ctx.v1_layout,
		locked_dedupe,
		job.id,
		c::QUEUE_FAIL_LABEL,
	)
	.await?;

	match tx.v1_queue_recovery().dead_letters() {
		QueueDeadLetterPolicy::KeepFailed => {
			job.lifecycle = V1JobLifecycle::Failed {
				finished_at: now_micros,
			};
			job.retry_count = updated_retry_count;
			job.last_error = Some(error_msg.to_owned());
			job.updated_at = now_micros;
			update_v1_job_row(tx, &ctx.v1_layout, &job, c::QUEUE_FAIL_LABEL).await?;
			Ok(V1FailOutcome::Applied(None))
		}
		QueueDeadLetterPolicy::MoveToDeadLetters => {
			let dead_letter_id = move_v1_job_to_dead_letter(
				tx,
				&ctx.v1_layout,
				&job,
				dead_letter_id,
				updated_retry_count,
				Some(error_msg.to_owned()),
				dead_letter_reason_code,
				now_micros,
				c::QUEUE_FAIL_LABEL,
			)
			.await?;
			Ok(V1FailOutcome::Applied(Some(dead_letter_id)))
		}
	}
}

// ---------------------------------------------------------------------------
// V1Coexisting / V2Migrating read operations
// ---------------------------------------------------------------------------

fn decode_job_with_payload(
	(Bytea(key), Bytea(job_body), payload_body): (Bytea, Bytea, Option<Bytea>),
) -> Result<(DecodedV1Job, String), V1BridgeError> {
	let job = decode_queue_job_body(&key, &job_body).map_err(V1BridgeError::Decode)?;
	let payload_json = match &job.payload {
		V1JobPayloadStorage::SeparateRow => {
			let Some(Bytea(payload_bytes)) = payload_body else {
				return Err(V1BridgeError::Decode(
					"v1 version-2 queue job is missing its companion payload row".to_owned(),
				));
			};
			decode_companion_payload(job.id, &payload_bytes)?
		}
		V1JobPayloadStorage::Inline(json) => json.clone(),
	};
	Ok((job, payload_json))
}

/// Reads one Queue job by ID from legacy `paranoid_queue`.
pub(crate) async fn get_job_in_v1(
	tx: &mut Tx<'_, impl AccessMode>,
	v1: &V1LegacyLayout,
	job_id: [u8; 16],
) -> Result<Option<(DecodedV1Job, String)>, V1BridgeError> {
	let sql = audited_sql!(
		"SELECT job.key, job.body, payload.body FROM {table} AS job \
		 LEFT JOIN {table} AS payload ON payload.namespace OPERATOR(pg_catalog.=) job.namespace \
		   AND payload.key OPERATOR(pg_catalog.=) ($2 OPERATOR(pg_catalog.||) job.key) \
		 WHERE job.namespace OPERATOR(pg_catalog.=) $1 AND job.key OPERATOR(pg_catalog.=) $3 AND job.body IS NOT NULL",
		table = &v1.queue,
	);
	let row: Option<(Bytea, Bytea, Option<Bytea>)> = tx
		.fetch_optional_as(
			c::QUEUE_READ_JOBS_LABEL,
			owned_portable_query(sql)
				.bind_validated(c::V1_NAMESPACE_QUEUE_JOBS)
				.bind_validated(c::V1_QUEUE_JOB_PAYLOAD_KEY_PREFIX)
				.bind_validated(job_id.as_slice()),
		)
		.await?;
	row.map(decode_job_with_payload).transpose()
}

/// Lists up to `fetch_limit` Queue jobs from legacy `paranoid_queue` in ascending `id` order.
pub(crate) async fn list_jobs_in_v1(
	tx: &mut Tx<'_, impl AccessMode>,
	v1: &V1LegacyLayout,
	status_strs: &[&str],
	task_name: Option<&str>,
	cursor_id: Option<[u8; 16]>,
	fetch_limit: i64,
) -> Result<Vec<(DecodedV1Job, String)>, V1BridgeError> {
	if status_strs.is_empty() {
		return Ok(Vec::new());
	}
	let hex_statuses: Vec<String> = status_strs
		.iter()
		.map(|s| encode_v1_index_text(s))
		.collect();
	let hex_task = task_name.map(encode_v1_index_text);
	let sql = audited_sql!(
		"SELECT job.key, job.body, payload.body \
		 FROM {table} AS job \
		 LEFT JOIN {table} AS payload \
		   ON payload.namespace OPERATOR(pg_catalog.=) $1 \
		  AND payload.key OPERATOR(pg_catalog.=) ($2 OPERATOR(pg_catalog.||) job.key) \
		  AND payload.body IS NOT NULL \
		 WHERE job.namespace OPERATOR(pg_catalog.=) $1 \
		   AND job.body IS NOT NULL \
		   AND (job.index_fields OPERATOR(pg_catalog.->) $3::pg_catalog.text \
		       OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text) \
		       COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) ANY($4::pg_catalog.text[]) \
		   AND ($5::pg_catalog.text IS NULL \
		       OR (job.index_fields OPERATOR(pg_catalog.->) $6::pg_catalog.text \
		           OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text) \
		           COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $5::pg_catalog.text) \
		   AND ($7::pg_catalog.bytea IS NULL OR job.key OPERATOR(pg_catalog.>) $7::pg_catalog.bytea) \
		 ORDER BY job.key ASC \
		 LIMIT $8::pg_catalog.int8",
		table = &v1.queue,
	);
	let rows: Vec<(Bytea, Bytea, Option<Bytea>)> = tx
		.fetch_all_as(
			c::QUEUE_READ_JOBS_LABEL,
			owned_portable_query(sql)
				.bind_validated(c::V1_NAMESPACE_QUEUE_JOBS)
				.bind_validated(c::V1_QUEUE_JOB_PAYLOAD_KEY_PREFIX)
				.bind_validated(c::V1_QUEUE_FIELD_STATUS_HEX)
				.bind_validated(hex_statuses)
				.bind_validated(hex_task)
				.bind_validated(c::V1_QUEUE_FIELD_TASK_NAME_HEX)
				.bind_validated(cursor_id.as_ref().map(|id| id.as_slice()))
				.bind_validated(fetch_limit),
		)
		.await?;
	rows.into_iter().map(decode_job_with_payload).collect()
}

/// Reads one dead letter by ID from legacy `paranoid_queue`.
pub(crate) async fn get_dead_letter_in_v1(
	tx: &mut Tx<'_, impl AccessMode>,
	v1: &V1LegacyLayout,
	dead_letter_id: [u8; 16],
) -> Result<Option<DecodedV1DeadLetter>, V1BridgeError> {
	let Some(body) = peek_body(
		tx,
		&v1.queue,
		c::V1_NAMESPACE_QUEUE_DEAD_LETTERS,
		&dead_letter_id,
		c::QUEUE_LIST_DEAD_LETTERS_LABEL,
	)
	.await?
	else {
		return Ok(None);
	};
	decode_queue_dead_letter_body(&dead_letter_id, &body)
		.map(Some)
		.map_err(V1BridgeError::Decode)
}

/// Lists up to `fetch_limit` dead letters from legacy `paranoid_queue` in ascending `id` order.
pub(crate) async fn list_dead_letters_in_v1(
	tx: &mut Tx<'_, impl AccessMode>,
	v1: &V1LegacyLayout,
	cursor_id: Option<[u8; 16]>,
	fetch_limit: i64,
) -> Result<Vec<DecodedV1DeadLetter>, V1BridgeError> {
	let sql = audited_sql!(
		"SELECT key, body FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND body IS NOT NULL \
		   AND ($2::pg_catalog.bytea IS NULL OR key OPERATOR(pg_catalog.>) $2::pg_catalog.bytea) \
		 ORDER BY key ASC \
		 LIMIT $3::pg_catalog.int8",
		table = &v1.queue,
	);
	let rows: Vec<(Bytea, Bytea)> = tx
		.fetch_all_as(
			c::QUEUE_LIST_DEAD_LETTERS_LABEL,
			owned_portable_query(sql)
				.bind_validated(c::V1_NAMESPACE_QUEUE_DEAD_LETTERS)
				.bind_validated(cursor_id.as_ref().map(|id| id.as_slice()))
				.bind_validated(fetch_limit),
		)
		.await?;
	rows.into_iter()
		.map(|(Bytea(key), Bytea(body))| {
			decode_queue_dead_letter_body(&key, &body).map_err(V1BridgeError::Decode)
		})
		.collect()
}

/// Checks whether a global or per-task pause row exists in legacy `paranoid_queue`.
pub(crate) async fn is_paused_in_v1(
	tx: &mut Tx<'_, impl AccessMode>,
	v1: &V1LegacyLayout,
	task_name: Option<&str>,
) -> Result<bool, V1BridgeError> {
	let key = encode_queue_pause_key(task_name);
	Ok(peek_body(
		tx,
		&v1.queue,
		c::V1_NAMESPACE_QUEUE_PAUSES,
		&key,
		c::QUEUE_PAUSE_LABEL,
	)
	.await?
	.is_some())
}

// ---------------------------------------------------------------------------
// V1Coexisting operator and maintenance operations
// ---------------------------------------------------------------------------

/// Cancels a pending job in legacy `paranoid_queue`.
pub(crate) async fn cancel_pending_job_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	job_id: [u8; 16],
) -> Result<V1JobChangeOutcome, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(V1JobChangeOutcome::Cutover);
	}
	// Peek first to lock `active_dedupe` before `jobs` in canonical order.
	let Some(peeked) = peek_body(
		tx,
		&ctx.v1_layout.queue,
		c::V1_NAMESPACE_QUEUE_JOBS,
		&job_id,
		c::QUEUE_CANCEL_PENDING_LABEL,
	)
	.await?
	else {
		return Ok(V1JobChangeOutcome::NotFound);
	};
	let peeked_job = decode_queue_job_body(&job_id, &peeked).map_err(V1BridgeError::Decode)?;
	let locked_dedupe = lock_existing_v1_active_dedupe(
		tx,
		&ctx.v1_layout,
		&peeked_job.task_name,
		peeked_job.dedupe_key.as_deref(),
		c::QUEUE_CANCEL_PENDING_LABEL,
	)
	.await?;
	let Some(body) = lock_body(
		tx,
		&ctx.v1_layout.queue,
		c::V1_NAMESPACE_QUEUE_JOBS,
		&job_id,
		c::QUEUE_CANCEL_PENDING_LABEL,
	)
	.await?
	else {
		return Ok(V1JobChangeOutcome::NotFound);
	};
	let job = decode_queue_job_body(&job_id, &body).map_err(V1BridgeError::Decode)?;
	if !matches!(job.lifecycle, V1JobLifecycle::Pending) {
		return Ok(V1JobChangeOutcome::StatusMismatch(
			job.lifecycle.status_code(),
		));
	}
	delete_owned_v1_active_dedupe(
		tx,
		&ctx.v1_layout,
		locked_dedupe,
		job.id,
		c::QUEUE_CANCEL_PENDING_LABEL,
	)
	.await?;
	delete_v1_job_rows(
		tx,
		&ctx.v1_layout,
		&job.id,
		job.has_separate_payload(),
		c::QUEUE_CANCEL_PENDING_LABEL,
	)
	.await?;
	Ok(V1JobChangeOutcome::Changed)
}

/// Resets a failed job back to `Pending` in legacy `paranoid_queue`.
pub(crate) async fn retry_failed_job_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	job_id: [u8; 16],
	run_at_or_after: Option<i64>,
) -> Result<V1JobChangeOutcome, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(V1JobChangeOutcome::Cutover);
	}
	let Some(peeked) = peek_body(
		tx,
		&ctx.v1_layout.queue,
		c::V1_NAMESPACE_QUEUE_JOBS,
		&job_id,
		c::QUEUE_RETRY_FAILED_LABEL,
	)
	.await?
	else {
		return Ok(V1JobChangeOutcome::NotFound);
	};
	let peeked_job = decode_queue_job_body(&job_id, &peeked).map_err(V1BridgeError::Decode)?;
	let reserved_dedupe = if let Some(dk) = peeked_job.dedupe_key.as_deref() {
		Some(
			reserve_and_lock_v1_active_dedupe(
				tx,
				&ctx.v1_layout,
				&peeked_job.task_name,
				dk,
				c::QUEUE_RETRY_FAILED_LABEL,
			)
			.await?,
		)
	} else {
		None
	};
	let Some(body) = lock_body(
		tx,
		&ctx.v1_layout.queue,
		c::V1_NAMESPACE_QUEUE_JOBS,
		&job_id,
		c::QUEUE_RETRY_FAILED_LABEL,
	)
	.await?
	else {
		return Ok(V1JobChangeOutcome::NotFound);
	};
	let mut job = decode_queue_job_body(&job_id, &body).map_err(V1BridgeError::Decode)?;
	if !matches!(job.lifecycle, V1JobLifecycle::Failed { .. }) {
		return Ok(V1JobChangeOutcome::StatusMismatch(
			job.lifecycle.status_code(),
		));
	}
	if let Some((_, Some(owner_id))) = &reserved_dedupe
		&& *owner_id != job.id
	{
		return Ok(V1JobChangeOutcome::DedupeKeyHeld);
	}
	let now_micros = read_statement_clock(tx, c::QUEUE_RETRY_FAILED_LABEL).await?;
	job.lifecycle = V1JobLifecycle::Pending;
	job.retry_count = 0;
	job.run_at_or_after = run_at_or_after.unwrap_or(now_micros);
	job.last_error = None;
	job.updated_at = now_micros;
	update_v1_job_row(tx, &ctx.v1_layout, &job, c::QUEUE_RETRY_FAILED_LABEL).await?;
	if let (Some((dedupe_record_key, _)), Some(dk)) = (&reserved_dedupe, job.dedupe_key.as_deref())
	{
		write_v1_active_dedupe_row(
			tx,
			&ctx.v1_layout,
			dedupe_record_key,
			&job.task_name,
			dk,
			job.id,
			now_micros,
			c::QUEUE_RETRY_FAILED_LABEL,
		)
		.await?;
	}
	Ok(V1JobChangeOutcome::Changed)
}

/// Atomically deletes a dead letter (+ `dead_letter_originals`) and inserts a new pending job
/// into legacy `paranoid_queue`.
pub(crate) async fn requeue_dead_letter_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	dead_letter_id: [u8; 16],
	new_job_id: [u8; 16],
	run_at_or_after: Option<i64>,
) -> Result<V1RequeueOutcome, V1BridgeError> {
	let Some(control) = tx.v1_control() else {
		return Ok(V1RequeueOutcome::Cutover);
	};
	let Some(peeked) = peek_body(
		tx,
		&ctx.v1_layout.queue,
		c::V1_NAMESPACE_QUEUE_DEAD_LETTERS,
		&dead_letter_id,
		c::QUEUE_REQUEUE_DEAD_LETTER_LABEL,
	)
	.await?
	else {
		return Ok(V1RequeueOutcome::NotFound);
	};
	let peeked_dead_letter =
		decode_queue_dead_letter_body(&dead_letter_id, &peeked).map_err(V1BridgeError::Decode)?;
	// Canonical lock order: `active_dedupe` -> `dead_letter_originals` -> `dead_letters`.
	let reserved_dedupe = if let Some(dk) = peeked_dead_letter.dedupe_key.as_deref() {
		Some(
			reserve_and_lock_v1_active_dedupe(
				tx,
				&ctx.v1_layout,
				&peeked_dead_letter.task_name,
				dk,
				c::QUEUE_REQUEUE_DEAD_LETTER_LABEL,
			)
			.await?,
		)
	} else {
		None
	};
	let _ = lock_body(
		tx,
		&ctx.v1_layout.queue,
		c::V1_NAMESPACE_QUEUE_DEAD_LETTER_ORIGINALS,
		&peeked_dead_letter.original_job_id,
		c::QUEUE_REQUEUE_DEAD_LETTER_LABEL,
	)
	.await?;
	let Some(body) = lock_body(
		tx,
		&ctx.v1_layout.queue,
		c::V1_NAMESPACE_QUEUE_DEAD_LETTERS,
		&dead_letter_id,
		c::QUEUE_REQUEUE_DEAD_LETTER_LABEL,
	)
	.await?
	else {
		return Ok(V1RequeueOutcome::NotFound);
	};
	let dead_letter =
		decode_queue_dead_letter_body(&dead_letter_id, &body).map_err(V1BridgeError::Decode)?;
	if matches!(reserved_dedupe, Some((_, Some(_)))) {
		return Ok(V1RequeueOutcome::DedupeKeyHeld);
	}
	let now_micros = read_statement_clock(tx, c::QUEUE_REQUEUE_DEAD_LETTER_LABEL).await?;
	let max_retries = u32::try_from(dead_letter.max_retries)
		.map_err(|_| V1BridgeError::Decode("v1 dead letter max_retries is negative".to_owned()))?;
	let (meta_body, payload_body, index_fields) = encode_queue_pending_job_with_wire(
		control.queue_job_writer_version,
		new_job_id,
		&dead_letter.task_name,
		&dead_letter.payload_json,
		dead_letter.payload_encoding.clone(),
		max_retries,
		dead_letter.raw_timeout.clone(),
		run_at_or_after.unwrap_or(now_micros),
		dead_letter.dedupe_key.as_deref(),
		now_micros,
	)
	.map_err(V1BridgeError::Decode)?;

	delete_v1_dead_letter_and_original(
		tx,
		&ctx.v1_layout,
		&dead_letter,
		c::QUEUE_REQUEUE_DEAD_LETTER_LABEL,
	)
	.await?;
	insert_v1_pending_job_rows(
		tx,
		&ctx.v1_layout,
		new_job_id,
		&meta_body,
		payload_body.as_deref(),
		&index_fields,
		now_micros,
		c::QUEUE_REQUEUE_DEAD_LETTER_LABEL,
	)
	.await?;
	if let (Some((dedupe_record_key, _)), Some(dk)) =
		(&reserved_dedupe, dead_letter.dedupe_key.as_deref())
	{
		write_v1_active_dedupe_row(
			tx,
			&ctx.v1_layout,
			dedupe_record_key,
			&dead_letter.task_name,
			dk,
			new_job_id,
			now_micros,
			c::QUEUE_REQUEUE_DEAD_LETTER_LABEL,
		)
		.await?;
	}
	Ok(V1RequeueOutcome::Requeued)
}

/// Deletes a dead letter (and its companion `dead_letter_originals` mapping) from legacy
/// `paranoid_queue`.
pub(crate) async fn delete_dead_letter_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	dead_letter_id: [u8; 16],
) -> Result<V1DeleteDeadLetterOutcome, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(V1DeleteDeadLetterOutcome::Cutover);
	}
	let Some(peeked) = peek_body(
		tx,
		&ctx.v1_layout.queue,
		c::V1_NAMESPACE_QUEUE_DEAD_LETTERS,
		&dead_letter_id,
		c::QUEUE_DELETE_DEAD_LETTER_LABEL,
	)
	.await?
	else {
		return Ok(V1DeleteDeadLetterOutcome::NotFound);
	};
	let peeked_dead_letter =
		decode_queue_dead_letter_body(&dead_letter_id, &peeked).map_err(V1BridgeError::Decode)?;
	let _ = lock_body(
		tx,
		&ctx.v1_layout.queue,
		c::V1_NAMESPACE_QUEUE_DEAD_LETTER_ORIGINALS,
		&peeked_dead_letter.original_job_id,
		c::QUEUE_DELETE_DEAD_LETTER_LABEL,
	)
	.await?;
	let Some(body) = lock_body(
		tx,
		&ctx.v1_layout.queue,
		c::V1_NAMESPACE_QUEUE_DEAD_LETTERS,
		&dead_letter_id,
		c::QUEUE_DELETE_DEAD_LETTER_LABEL,
	)
	.await?
	else {
		return Ok(V1DeleteDeadLetterOutcome::NotFound);
	};
	let dead_letter =
		decode_queue_dead_letter_body(&dead_letter_id, &body).map_err(V1BridgeError::Decode)?;
	delete_v1_dead_letter_and_original(
		tx,
		&ctx.v1_layout,
		&dead_letter,
		c::QUEUE_DELETE_DEAD_LETTER_LABEL,
	)
	.await?;
	Ok(V1DeleteDeadLetterOutcome::Deleted)
}

/// Idempotently pauses the whole queue or a task in legacy `paranoid_queue`.
pub(crate) async fn pause_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	task_name: Option<&str>,
) -> Result<(), V1BridgeError> {
	let (key, body, index_fields) =
		encode_queue_pause_key_body_and_index(task_name).map_err(V1BridgeError::Decode)?;
	let now_micros = read_statement_clock(tx, c::QUEUE_PAUSE_LABEL).await?;
	let sql = audited_sql!(
		"INSERT INTO {table} AS p (namespace, key, body, expires_at, updated_at, index_fields) \
		 VALUES ($1, $2, $3, NULL::pg_catalog.int8, $4, $5) \
		 ON CONFLICT (namespace, key) DO UPDATE \
		 SET body = COALESCE(p.body, EXCLUDED.body), \
		     expires_at = NULL::pg_catalog.int8, \
		     updated_at = COALESCE(p.updated_at, EXCLUDED.updated_at), \
		     index_fields = CASE WHEN p.body IS NULL THEN EXCLUDED.index_fields ELSE p.index_fields END",
		table = &ctx.v1_layout.queue,
	);
	tx.exec(
		c::QUEUE_PAUSE_LABEL,
		owned_portable_query(sql)
			.bind_validated(c::V1_NAMESPACE_QUEUE_PAUSES)
			.bind_validated(key.as_slice())
			.bind_validated(body.as_slice())
			.bind_validated(now_micros)
			.bind_validated(&index_fields),
	)
	.await?;
	Ok(())
}

/// Idempotently resumes the whole queue or a task in legacy `paranoid_queue`.
pub(crate) async fn resume_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	task_name: Option<&str>,
) -> Result<(), V1BridgeError> {
	let key = encode_queue_pause_key(task_name);
	delete_row(
		tx,
		&ctx.v1_layout.queue,
		c::V1_NAMESPACE_QUEUE_PAUSES,
		&key,
		c::QUEUE_PAUSE_LABEL,
	)
	.await?;
	Ok(())
}

/// Reclaims up to `limit` stale running jobs in legacy `paranoid_queue`.
pub(crate) async fn reclaim_stale_running_jobs_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	limit: u32,
) -> Result<Option<u32>, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(None);
	}
	if limit == 0 {
		return Ok(Some(0));
	}
	let now_micros = read_statement_clock(tx, c::QUEUE_RECLAIM_STALE_LABEL).await?;
	let cutoff = now_micros.saturating_sub(tx.v1_queue_recovery().stale_threshold_micros());
	let hex_running = encode_v1_index_text(c::QUEUE_JOB_STATUS_RUNNING);

	// Phase 1: Peek candidate stale running jobs without taking row locks so we can acquire locks
	// in `0.0.1-pre.14`'s canonical `(namespace, key)` order (`active_dedupe` < `jobs`).
	let peek_sql = audited_sql!(
		"SELECT key, body FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND body IS NOT NULL \
		   AND (index_fields OPERATOR(pg_catalog.->) $2::pg_catalog.text \
		       OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text) \
		       COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text \
		   AND ((index_fields OPERATOR(pg_catalog.->) $4::pg_catalog.text \
		       OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text))::pg_catalog.int8 \
		       OPERATOR(pg_catalog.<) $5::pg_catalog.int8 \
		 ORDER BY ((index_fields OPERATOR(pg_catalog.->) $4::pg_catalog.text \
		     OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text))::pg_catalog.int8 ASC, \
		     key ASC \
		 LIMIT $6::pg_catalog.int8",
		table = &ctx.v1_layout.queue,
	);
	let peek_rows: Vec<(Bytea, Bytea)> = tx
		.fetch_all_as(
			c::QUEUE_RECLAIM_STALE_LABEL,
			owned_portable_query(peek_sql)
				.bind_validated(c::V1_NAMESPACE_QUEUE_JOBS)
				.bind_validated(c::V1_QUEUE_FIELD_STATUS_HEX)
				.bind_validated(hex_running.as_str())
				.bind_validated(c::V1_QUEUE_FIELD_EXECUTION_HEARTBEAT_AT_HEX)
				.bind_validated(cutoff)
				.bind_validated(i64::from(limit)),
		)
		.await?;
	if peek_rows.is_empty() {
		return Ok(Some(0));
	}

	let mut candidate_job_keys = Vec::with_capacity(peek_rows.len());
	let mut dedupe_keys = Vec::new();
	for (Bytea(key), Bytea(body)) in peek_rows {
		let job = decode_queue_job_body(&key, &body).map_err(V1BridgeError::Decode)?;
		if !matches!(
			job.lifecycle,
			V1JobLifecycle::Running {
				execution_heartbeat_at: heartbeat_at,
				..
			} if heartbeat_at < cutoff
		) {
			continue;
		}
		candidate_job_keys.push(key);
		if let Some(dk) = job.dedupe_key.as_deref() {
			dedupe_keys
				.push(encode_active_dedupe_key(&job.task_name, dk).map_err(V1BridgeError::Decode)?);
		}
	}
	if candidate_job_keys.is_empty() {
		return Ok(Some(0));
	}
	candidate_job_keys.sort();
	candidate_job_keys.dedup();
	dedupe_keys.sort();
	dedupe_keys.dedup();

	// Phase 2: Lock candidate `active_dedupe` rows in bytewise ascending key order before `jobs`.
	let mut locked_dedupe: BTreeMap<Vec<u8>, [u8; 16]> = BTreeMap::new();
	if !dedupe_keys.is_empty() {
		let lock_dedupe_sql = audited_sql!(
			"SELECT key, body FROM {table} \
			 WHERE namespace OPERATOR(pg_catalog.=) $1 \
			   AND key OPERATOR(pg_catalog.=) ANY($2::pg_catalog.bytea[]) \
			 ORDER BY key ASC \
			 FOR UPDATE",
			table = &ctx.v1_layout.queue,
		);
		let dedupe_rows: Vec<(Bytea, Option<Bytea>)> = tx
			.fetch_all_as(
				c::QUEUE_RECLAIM_STALE_LABEL,
				owned_portable_query(lock_dedupe_sql)
					.bind_validated(c::V1_NAMESPACE_QUEUE_ACTIVE_DEDUPE)
					.bind_validated(dedupe_keys),
			)
			.await?;
		for (Bytea(key), body) in dedupe_rows {
			if let Some(Bytea(bytes)) = body {
				let owner_id =
					decode_active_dedupe_body(&key, &bytes).map_err(V1BridgeError::Decode)?;
				locked_dedupe.insert(key, owner_id);
			}
		}
	}

	// Phase 3: Lock candidate `jobs` rows in bytewise ascending key order with `SKIP LOCKED`.
	let lock_jobs_sql = audited_sql!(
		"SELECT key, body FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) ANY($2::pg_catalog.bytea[]) \
		   AND body IS NOT NULL \
		 ORDER BY key ASC \
		 FOR UPDATE SKIP LOCKED",
		table = &ctx.v1_layout.queue,
	);
	let rows: Vec<(Bytea, Bytea)> = tx
		.fetch_all_as(
			c::QUEUE_RECLAIM_STALE_LABEL,
			owned_portable_query(lock_jobs_sql)
				.bind_validated(c::V1_NAMESPACE_QUEUE_JOBS)
				.bind_validated(candidate_job_keys),
		)
		.await?;

	let mut reclaimed = 0_u32;
	for (Bytea(key), Bytea(body)) in rows {
		let mut job = decode_queue_job_body(&key, &body).map_err(V1BridgeError::Decode)?;
		let V1JobLifecycle::Running {
			execution_started_at,
			execution_heartbeat_at: heartbeat_at,
			..
		} = job.lifecycle
		else {
			continue;
		};
		if heartbeat_at >= cutoff {
			continue;
		}
		let started = execution_started_at.is_some();
		let exhausted = started && job.retry_count >= job.max_retries;
		if started && job.retry_count < i32::MAX {
			job.retry_count += 1;
		}
		if started {
			job.last_error = Some(append_stale_error(job.last_error.take()));
		}
		if !exhausted {
			job.lifecycle = V1JobLifecycle::Pending;
			job.updated_at = now_micros;
			update_v1_job_row(tx, &ctx.v1_layout, &job, c::QUEUE_RECLAIM_STALE_LABEL).await?;
		} else {
			if let Some(dk) = job.dedupe_key.as_deref() {
				let dedupe_key_bytes =
					encode_active_dedupe_key(&job.task_name, dk).map_err(V1BridgeError::Decode)?;
				let owner = locked_dedupe.get(&dedupe_key_bytes).copied();
				delete_owned_v1_active_dedupe(
					tx,
					&ctx.v1_layout,
					Some((dedupe_key_bytes, owner)),
					job.id,
					c::QUEUE_RECLAIM_STALE_LABEL,
				)
				.await?;
			}
			match tx.v1_queue_recovery().dead_letters() {
				QueueDeadLetterPolicy::KeepFailed => {
					job.lifecycle = V1JobLifecycle::Failed {
						finished_at: now_micros,
					};
					job.updated_at = now_micros;
					update_v1_job_row(tx, &ctx.v1_layout, &job, c::QUEUE_RECLAIM_STALE_LABEL)
						.await?;
				}
				QueueDeadLetterPolicy::MoveToDeadLetters => {
					let _ = move_v1_job_to_dead_letter(
						tx,
						&ctx.v1_layout,
						&job,
						None,
						job.retry_count,
						job.last_error.clone(),
						c::QUEUE_DEAD_LETTER_REASON_CODE_EXECUTION_EXPIRED,
						now_micros,
						c::QUEUE_RECLAIM_STALE_LABEL,
					)
					.await?;
				}
			}
		}
		reclaimed = reclaimed.saturating_add(1);
	}
	Ok(Some(reclaimed))
}

/// Deletes expired completed jobs, failed jobs, and dead letters from legacy `paranoid_queue`.
pub(crate) async fn cleanup_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	completed_retention_micros: i64,
	failed_retention_micros: i64,
	dead_letter_retention_micros: i64,
	limit: u32,
) -> Result<Option<(u32, u32, u32)>, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(None);
	}
	if limit == 0 {
		return Ok(Some((0, 0, 0)));
	}
	let now_micros = read_statement_clock(tx, c::QUEUE_CLEANUP_LABEL).await?;
	let limit_i64 = i64::from(limit);

	// Clean up dead letters before finished jobs to obey canonical lock order
	// (`dead_letter_originals` < `dead_letters` < `jobs`).
	let dead_letter_cutoff = now_micros.saturating_sub(dead_letter_retention_micros);
	let peek_dead_letter_sql = audited_sql!(
		"SELECT key, body FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND body IS NOT NULL \
		   AND ((index_fields OPERATOR(pg_catalog.->) $2::pg_catalog.text \
		       OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text))::pg_catalog.int8 \
		       OPERATOR(pg_catalog.<) $3::pg_catalog.int8 \
		 ORDER BY ((index_fields OPERATOR(pg_catalog.->) $2::pg_catalog.text \
		     OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text))::pg_catalog.int8 ASC, \
		     key ASC \
		 LIMIT $4::pg_catalog.int8",
		table = &ctx.v1_layout.queue,
	);
	let peek_dead_letter_rows: Vec<(Bytea, Bytea)> = tx
		.fetch_all_as(
			c::QUEUE_CLEANUP_LABEL,
			owned_portable_query(peek_dead_letter_sql)
				.bind_validated(c::V1_NAMESPACE_QUEUE_DEAD_LETTERS)
				.bind_validated(c::V1_QUEUE_FIELD_DEAD_LETTERED_AT_HEX)
				.bind_validated(dead_letter_cutoff)
				.bind_validated(limit_i64),
		)
		.await?;
	let mut dead_letter_count = 0_u32;
	if !peek_dead_letter_rows.is_empty() {
		let mut original_keys = Vec::with_capacity(peek_dead_letter_rows.len());
		let mut dead_letter_keys = Vec::with_capacity(peek_dead_letter_rows.len());
		for (Bytea(key), Bytea(body)) in peek_dead_letter_rows {
			let dead_letter =
				decode_queue_dead_letter_body(&key, &body).map_err(V1BridgeError::Decode)?;
			if dead_letter.dead_lettered_at < dead_letter_cutoff {
				original_keys.push(dead_letter.original_job_id.to_vec());
				dead_letter_keys.push(dead_letter.id.to_vec());
			}
		}
		original_keys.sort();
		original_keys.dedup();
		dead_letter_keys.sort();
		dead_letter_keys.dedup();

		if !original_keys.is_empty() {
			let lock_original_sql = audited_sql!(
				"SELECT 1::pg_catalog.int4 FROM {table} \
				 WHERE namespace OPERATOR(pg_catalog.=) $1 \
				   AND key OPERATOR(pg_catalog.=) ANY($2::pg_catalog.bytea[]) \
				 ORDER BY key ASC \
				 FOR UPDATE",
				table = &ctx.v1_layout.queue,
			);
			let _ = tx
				.fetch_all(
					c::QUEUE_CLEANUP_LABEL,
					owned_portable_query(lock_original_sql)
						.bind_validated(c::V1_NAMESPACE_QUEUE_DEAD_LETTER_ORIGINALS)
						.bind_validated(original_keys),
				)
				.await?;
		}
		if !dead_letter_keys.is_empty() {
			let lock_dead_letter_sql = audited_sql!(
				"SELECT key, body FROM {table} \
				 WHERE namespace OPERATOR(pg_catalog.=) $1 \
				   AND key OPERATOR(pg_catalog.=) ANY($2::pg_catalog.bytea[]) \
				   AND body IS NOT NULL \
				 ORDER BY key ASC \
				 FOR UPDATE SKIP LOCKED",
				table = &ctx.v1_layout.queue,
			);
			let dead_letter_rows: Vec<(Bytea, Bytea)> = tx
				.fetch_all_as(
					c::QUEUE_CLEANUP_LABEL,
					owned_portable_query(lock_dead_letter_sql)
						.bind_validated(c::V1_NAMESPACE_QUEUE_DEAD_LETTERS)
						.bind_validated(dead_letter_keys),
				)
				.await?;
			for (Bytea(key), Bytea(body)) in dead_letter_rows {
				let dead_letter =
					decode_queue_dead_letter_body(&key, &body).map_err(V1BridgeError::Decode)?;
				if dead_letter.dead_lettered_at >= dead_letter_cutoff {
					continue;
				}
				delete_v1_dead_letter_and_original(
					tx,
					&ctx.v1_layout,
					&dead_letter,
					c::QUEUE_CLEANUP_LABEL,
				)
				.await?;
				dead_letter_count = dead_letter_count.saturating_add(1);
			}
		}
	}

	let completed_count = cleanup_finished_status_in_v1(
		tx,
		&ctx.v1_layout,
		c::QUEUE_JOB_STATUS_COMPLETED,
		now_micros.saturating_sub(completed_retention_micros),
		limit,
	)
	.await?;
	let failed_count = cleanup_finished_status_in_v1(
		tx,
		&ctx.v1_layout,
		c::QUEUE_JOB_STATUS_FAILED,
		now_micros.saturating_sub(failed_retention_micros),
		limit,
	)
	.await?;
	Ok(Some((completed_count, failed_count, dead_letter_count)))
}

async fn cleanup_finished_status_in_v1(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	status_str: &str,
	cutoff_micros: i64,
	limit: u32,
) -> Result<u32, V1BridgeError> {
	let hex_status = encode_v1_index_text(status_str);
	let select_sql = audited_sql!(
		"SELECT key, body FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND body IS NOT NULL \
		   AND (index_fields OPERATOR(pg_catalog.->) $2::pg_catalog.text \
		       OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text) \
		       COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text \
		   AND ((index_fields OPERATOR(pg_catalog.->) $4::pg_catalog.text \
		       OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text))::pg_catalog.int8 \
		       OPERATOR(pg_catalog.<) $5::pg_catalog.int8 \
		 ORDER BY ((index_fields OPERATOR(pg_catalog.->) $4::pg_catalog.text \
		     OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text))::pg_catalog.int8 ASC, \
		     key ASC \
		 LIMIT $6::pg_catalog.int8 \
		 FOR UPDATE SKIP LOCKED",
		table = &v1.queue,
	);
	let rows: Vec<(Bytea, Bytea)> = tx
		.fetch_all_as(
			c::QUEUE_CLEANUP_LABEL,
			owned_portable_query(select_sql)
				.bind_validated(c::V1_NAMESPACE_QUEUE_JOBS)
				.bind_validated(c::V1_QUEUE_FIELD_STATUS_HEX)
				.bind_validated(hex_status.as_str())
				.bind_validated(c::V1_QUEUE_FIELD_FINISHED_AT_HEX)
				.bind_validated(cutoff_micros)
				.bind_validated(i64::from(limit)),
		)
		.await?;
	let mut deleted = 0_u32;
	for (Bytea(key), Bytea(body)) in rows {
		let job = decode_queue_job_body(&key, &body).map_err(V1BridgeError::Decode)?;
		if job.lifecycle.status_str() != status_str
			|| job
				.lifecycle
				.finished_at()
				.is_none_or(|finished| finished >= cutoff_micros)
		{
			return Err(V1BridgeError::Decode(
				"v1 job is ineligible for the indexed cleanup".into(),
			));
		}
		delete_v1_job_rows(
			tx,
			v1,
			&job.id,
			job.has_separate_payload(),
			c::QUEUE_CLEANUP_LABEL,
		)
		.await?;
		deleted = deleted.saturating_add(1);
	}
	Ok(deleted)
}

// ---------------------------------------------------------------------------
// V2Migrating lazy-migration helpers
// ---------------------------------------------------------------------------

async fn lazy_migrate_job_keys(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	keys: Vec<(Bytea,)>,
) -> Result<(), V1BridgeError> {
	for (Bytea(key),) in keys {
		if let Ok(job_id) = <[u8; 16]>::try_from(key.as_slice()) {
			lazy_migrate_queue_job(tx, ctx, job_id).await?;
		}
	}
	Ok(())
}

/// Atomically moves one Queue job (including its companion `[1] || id` payload record when v2 and
/// its companion `active_dedupe` entry if active) from legacy `paranoid_queue` into
/// `paranoid_queue_jobs`.
pub(crate) async fn lazy_migrate_queue_job(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	job_id: [u8; 16],
) -> Result<(), V1BridgeError> {
	if let Some(job) = take_legacy_job(tx, ctx, job_id).await? {
		migrate_decoded_queue_job(tx, ctx, job).await?;
	}
	Ok(())
}

async fn take_legacy_job(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	job_id: [u8; 16],
) -> Result<Option<DecodedV1Job>, V1BridgeError> {
	delete_row_returning_body(
		tx,
		&ctx.v1_layout.queue,
		c::V1_NAMESPACE_QUEUE_JOBS,
		&job_id,
		c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
	)
	.await?
	.map(|body| decode_queue_job_body(&job_id, &body).map_err(V1BridgeError::Decode))
	.transpose()
}

/// Migrates any remaining `active_dedupe` owner for this task and key from `paranoid_queue`
/// to `paranoid_queue_jobs` so that V2 can enforce uniqueness.
pub(crate) async fn lazy_migrate_active_dedupe_job(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	ActiveDedupe {
		task_name,
		dedupe_key,
	}: ActiveDedupe<'_>,
) -> Result<(), V1BridgeError> {
	let key = encode_active_dedupe_key(task_name, dedupe_key).map_err(V1BridgeError::Decode)?;
	let Some(body) = peek_body(
		tx,
		&ctx.v1_layout.queue,
		c::V1_NAMESPACE_QUEUE_ACTIVE_DEDUPE,
		&key,
		c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
	)
	.await?
	else {
		return Ok(());
	};
	let owner_job_id = decode_active_dedupe_body(&key, &body).map_err(V1BridgeError::Decode)?;
	if let Some(job) = take_legacy_job(tx, ctx, owner_job_id).await? {
		check_active_dedupe_owner(&job, task_name, dedupe_key)?;
		return migrate_decoded_queue_job(tx, ctx, job).await;
	}
	// A concurrent move can win the job lock after our first read. It must
	// have removed the mapping in the same transaction as the job.
	if peek_body(
		tx,
		&ctx.v1_layout.queue,
		c::V1_NAMESPACE_QUEUE_ACTIVE_DEDUPE,
		&key,
		c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
	)
	.await?
	.is_some()
	{
		return Err(V1BridgeError::Decode(
			"v1 active dedupe owner is missing".into(),
		));
	}
	Ok(())
}

/// Lazily migrates up to `limit` due pending jobs matching `task_names` from legacy
/// `paranoid_queue` into `paranoid_queue_jobs`.
pub(crate) async fn lazy_migrate_due_queue_jobs(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	task_names: &[&crate::queue::TaskName],
	pause_scope_keys: &[String],
	limit: i64,
) -> Result<(), crate::ParanoidError> {
	if task_names.is_empty() || limit <= 0 {
		return Ok(());
	}
	let hex_pending = encode_v1_index_text(c::QUEUE_JOB_STATUS_PENDING);
	let hex_tasks: Vec<String> = task_names
		.iter()
		.map(|n| encode_v1_index_text(n.as_str()))
		.collect();
	let task_scopes: Vec<String> = task_names
		.iter()
		.map(|name| crate::queue::storage::task_pause_scope_key(name))
		.collect();
	let select_sql = audited_sql!(
		"WITH pauses AS MATERIALIZED ( \
			SELECT key, format_version FROM {counters} \
			WHERE domain OPERATOR(pg_catalog.=) {pause_domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) ANY($8::pg_catalog.text[]) \
			  AND ((value OPERATOR(pg_catalog.&) {claims}) OPERATOR(pg_catalog.<>) 0 \
				OR format_version OPERATOR(pg_catalog.<) 1 OR format_version OPERATOR(pg_catalog.>) {max_format}) \
		 ), unsupported AS MATERIALIZED ( \
			SELECT format_version FROM pauses WHERE format_version OPERATOR(pg_catalog.<) 1 OR format_version OPERATOR(pg_catalog.>) {max_format} \
		 ), eligible AS MATERIALIZED ( \
			SELECT encoded FROM ROWS FROM (pg_catalog.unnest($6::pg_catalog.text[]), pg_catalog.unnest($9::pg_catalog.text[])) tasks(encoded, scope) \
			WHERE NOT EXISTS (SELECT 1 FROM unsupported) AND NOT EXISTS ( \
				SELECT 1 FROM pauses WHERE key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $10::pg_catalog.text COLLATE pg_catalog.\"C\" \
				OR key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) tasks.scope COLLATE pg_catalog.\"C\") \
		 ), due AS ( \
			SELECT key FROM {table} \
			WHERE EXISTS (SELECT 1 FROM eligible) AND namespace OPERATOR(pg_catalog.=) $1 \
			  AND body IS NOT NULL \
			  AND (index_fields OPERATOR(pg_catalog.->) $2::pg_catalog.text \
			      OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text) \
			      COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text \
			  AND ((index_fields OPERATOR(pg_catalog.->) $4::pg_catalog.text \
			      OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text))::pg_catalog.int8 \
			      OPERATOR(pg_catalog.<=) {clock} \
			  AND (index_fields OPERATOR(pg_catalog.->) $5::pg_catalog.text \
			      OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text) \
			      COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) ANY(ARRAY(SELECT encoded FROM eligible)) \
			ORDER BY ((index_fields OPERATOR(pg_catalog.->) $4::pg_catalog.text \
			    OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text))::pg_catalog.int8 ASC, \
			    key ASC \
			LIMIT $7::pg_catalog.int8 \
			FOR UPDATE SKIP LOCKED \
		 ) SELECT key, NULL::pg_catalog.int2 FROM due \
		 UNION ALL SELECT NULL::pg_catalog.bytea, format_version FROM unsupported",
		counters = &ctx.layout.counters,
		pause_domain = &c::COUNTER_DOMAIN_QUEUE_PAUSE,
		claims = &c::QUEUE_PAUSE_CLAIMS,
		max_format = &c::MAX_SUPPORTED_FORMAT_VERSION,
		table = &ctx.v1_layout.queue,
		clock = &PgStatementMicrosSql,
	);
	let rows: Vec<(Option<Bytea>, Option<i16>)> = tx
		.fetch_all_as(
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			owned_portable_query(select_sql)
				.bind_validated(c::V1_NAMESPACE_QUEUE_JOBS)
				.bind_validated(c::V1_QUEUE_FIELD_STATUS_HEX)
				.bind_validated(hex_pending.as_str())
				.bind_validated(c::V1_QUEUE_FIELD_RUN_AT_OR_AFTER_HEX)
				.bind_validated(c::V1_QUEUE_FIELD_TASK_NAME_HEX)
				.bind_validated(hex_tasks)
				.bind_validated(limit)
				.bind_validated(pause_scope_keys)
				.bind_validated(task_scopes)
				.bind_validated(c::QUEUE_PAUSE_GLOBAL_SCOPE_KEY),
		)
		.await?;
	let mut keys = Vec::with_capacity(rows.len());
	for (key, unsupported) in rows {
		if let Some(format) = unsupported {
			crate::installation::format_fence::check_row_format_version(format)?;
		}
		keys.push((
			key.ok_or_else(|| crate::ParanoidError::invalid_state("legacy due job key missing"))?,
		));
	}
	Ok(lazy_migrate_job_keys(tx, ctx, keys).await?)
}

/// Lazily migrates up to `limit` stale running jobs from legacy `paranoid_queue` into
/// `paranoid_queue_jobs` during `V2Migrating`.
pub(crate) async fn lazy_migrate_stale_running_jobs(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	stale_threshold_micros: i64,
	limit: i64,
) -> Result<(), V1BridgeError> {
	if limit <= 0 {
		return Ok(());
	}
	let hex_running = encode_v1_index_text(c::QUEUE_JOB_STATUS_RUNNING);
	let select_sql = audited_sql!(
		"SELECT key FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND body IS NOT NULL \
		   AND (index_fields OPERATOR(pg_catalog.->) $2::pg_catalog.text \
		       OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text) \
		       COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text \
		   AND ((index_fields OPERATOR(pg_catalog.->) $4::pg_catalog.text \
		       OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text))::pg_catalog.int8 \
		       OPERATOR(pg_catalog.<) ({clock} OPERATOR(pg_catalog.-) $5::pg_catalog.int8) \
		 ORDER BY ((index_fields OPERATOR(pg_catalog.->) $4::pg_catalog.text \
		     OPERATOR(pg_catalog.->>) 'value'::pg_catalog.text))::pg_catalog.int8 ASC, \
		     key ASC \
		 LIMIT $6::pg_catalog.int8 \
		 FOR UPDATE SKIP LOCKED",
		table = &ctx.v1_layout.queue,
		clock = &PgStatementMicrosSql,
	);
	let keys: Vec<(Bytea,)> = tx
		.fetch_all_as(
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			owned_portable_query(select_sql)
				.bind_validated(c::V1_NAMESPACE_QUEUE_JOBS)
				.bind_validated(c::V1_QUEUE_FIELD_STATUS_HEX)
				.bind_validated(hex_running.as_str())
				.bind_validated(c::V1_QUEUE_FIELD_EXECUTION_HEARTBEAT_AT_HEX)
				.bind_validated(stale_threshold_micros)
				.bind_validated(limit),
		)
		.await?;
	lazy_migrate_job_keys(tx, ctx, keys).await
}

/// Atomically moves one dead letter (and cleans up its companion `dead_letter_originals` entry)
/// from legacy `paranoid_queue` into `paranoid_queue_jobs` (`status = DeadLetter`) during
/// `V2Migrating`.
pub(crate) async fn lazy_migrate_dead_letter(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	dead_letter_id: [u8; 16],
) -> Result<(), V1BridgeError> {
	let Some(bytes) = delete_row_returning_body(
		tx,
		&ctx.v1_layout.queue,
		c::V1_NAMESPACE_QUEUE_DEAD_LETTERS,
		&dead_letter_id,
		c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
	)
	.await?
	else {
		return Ok(());
	};
	let dead_letter =
		decode_queue_dead_letter_body(&dead_letter_id, &bytes).map_err(V1BridgeError::Decode)?;
	migrate_decoded_queue_dead_letter(tx, ctx, &dead_letter).await?;
	Ok(())
}

/// Validate and remove the original-job mapping before inserting the native dead letter.
pub(crate) async fn migrate_decoded_queue_dead_letter(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	dead_letter: &DecodedV1DeadLetter,
) -> Result<(), V1BridgeError> {
	delete_v1_dead_letter_original(
		tx,
		&ctx.v1_layout,
		dead_letter,
		c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
	)
	.await?;
	let format_version = write_format_version();
	let dead_letter_i2 = c::QUEUE_JOB_STATUS_CODE_DEAD_LETTER;
	let insert_sql = audited_sql!(
		"INSERT INTO {table} (\
			id, format_version, task_name, status, payload, dedupe_key, run_at_or_after, \
			retry_count, max_retries, timeout_kind, timeout_micros, finished_at, last_error, \
			original_job_id, dead_letter_reason, created_at, updated_at, schema_identifier, schema_version, payload_format, priority, dead_letter_policy\
		) VALUES (\
			$1, {format_version}, $2, {dead_letter_i2}, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, {schema_version}, {json}, {normal}, {policy}\
		)",
		table = &ctx.layout.queue_history,
		schema_version = &c::QUEUE_JSON_VERSION.cast_signed(),
		json = &c::STATE_FORMAT_JSON,
		normal = &c::QUEUE_PRIORITY_NORMAL,
		policy = &tx.v1_queue_recovery().dead_letters().to_code(),
		format_version = &format_version,
		dead_letter_i2 = &dead_letter_i2,
	);
	tx.exec(
		c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
		owned_portable_query(insert_sql)
			.bind_validated(dead_letter.id.as_slice())
			.bind_validated(dead_letter.task_name.as_str())
			.bind_validated(dead_letter.payload_json.as_bytes())
			.bind_validated(dead_letter.dedupe_key.as_deref())
			.bind_validated(dead_letter.created_at)
			.bind_validated(dead_letter.retry_count)
			.bind_validated(dead_letter.max_retries)
			.bind_validated(dead_letter.timeout_kind)
			.bind_validated(dead_letter.timeout_micros)
			.bind_validated(dead_letter.dead_lettered_at)
			.bind_validated(dead_letter.last_error.as_deref())
			.bind_validated(dead_letter.original_job_id.as_slice())
			.bind_validated(dead_letter.reason_code)
			.bind_validated(dead_letter.created_at)
			.bind_validated(dead_letter.dead_lettered_at)
			.bind_validated(c::QUEUE_JSON_SCHEMA),
	)
	.await
	.map(|_| ())
	.map_err(V1BridgeError::Database)
}

/// Completes moving one already-deleted legacy job metadata record by joining any companion
/// `[1] || id` payload row, cleaning up any `active_dedupe` row, and inserting into
/// `paranoid_queue_jobs`.
pub(crate) async fn migrate_decoded_queue_job(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	job: DecodedV1Job,
) -> Result<(), V1BridgeError> {
	let payload_json = match &job.payload {
		V1JobPayloadStorage::SeparateRow => {
			let payload_key = queue_job_payload_key(&job.id);
			let payload_bytes = delete_row_returning_body(
				tx,
				&ctx.v1_layout.queue,
				c::V1_NAMESPACE_QUEUE_JOBS,
				&payload_key,
				c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			)
			.await?
			.ok_or_else(|| {
				V1BridgeError::Decode(
					"v1 version-2 queue job is missing its companion payload row".to_owned(),
				)
			})?;
			decode_companion_payload(job.id, &payload_bytes)?
		}
		V1JobPayloadStorage::Inline(payload_json) => payload_json.clone(),
	};

	if let Some((task_name, dedupe_key)) = job.active_dedupe() {
		let key = encode_active_dedupe_key(task_name, dedupe_key).map_err(V1BridgeError::Decode)?;
		let body = delete_row_returning_body(
			tx,
			&ctx.v1_layout.queue,
			c::V1_NAMESPACE_QUEUE_ACTIVE_DEDUPE,
			&key,
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
		)
		.await?
		.ok_or_else(|| V1BridgeError::Decode("v1 active job's dedupe mapping is missing".into()))?;
		if decode_active_dedupe_body(&key, &body).map_err(V1BridgeError::Decode)? != job.id {
			return Err(V1BridgeError::Decode(
				"v1 active dedupe mapping belongs to a different job".into(),
			));
		}
	}

	let format_version = write_format_version();
	let claim_token_hash = job.lifecycle.claim_token().map(hash_claim_token);
	let recovery = tx.v1_queue_recovery();
	let insert_sql = audited_sql!(
		"WITH active AS (\
			INSERT INTO {jobs}(id, format_version, task_name, status, payload, dedupe_key, run_at_or_after, \
				retry_count, max_retries, timeout_kind, timeout_micros, last_error, created_at, updated_at, \
				schema_identifier, schema_version, payload_format, priority, dead_letter_policy) \
			SELECT $1, {format_version}, $2, $3, $4, $5, $6, $7, $8, $9, $10, $17, $18, $19, $20, {schema_version}, {json}, {normal}, {policy} \
			WHERE $16::pg_catalog.int8 IS NULL RETURNING id, status\
		), claimed AS (\
			INSERT INTO {claims}(id, format_version, worker_owner_id, claim_token_hash, claimed_at, execution_started_at, execution_heartbeat_at, stale_threshold_micros) \
			SELECT id, {format_version}, $11, $12, $13, $14, $15, {threshold} FROM active WHERE status OPERATOR(pg_catalog.=) {running}\
		) INSERT INTO {history}(id, format_version, task_name, status, payload, dedupe_key, run_at_or_after, \
			retry_count, max_retries, timeout_kind, timeout_micros, finished_at, last_error, created_at, updated_at, \
			schema_identifier, schema_version, payload_format, priority, dead_letter_policy) \
		SELECT $1, {format_version}, $2, $3, $4, $5, $6, $7, $8, $9, $10, $16, $17, $18, $19, $20, {schema_version}, {json}, {normal}, {policy} \
		WHERE $16::pg_catalog.int8 IS NOT NULL",
		jobs = &ctx.layout.queue_jobs,
		claims = &ctx.layout.queue_claims,
		history = &ctx.layout.queue_history,
		format_version = &format_version,
		schema_version = &c::QUEUE_JSON_VERSION.cast_signed(),
		policy = &recovery.dead_letters().to_code(),
		threshold = &recovery.stale_threshold_micros(),
		json = &c::STATE_FORMAT_JSON,
		normal = &c::QUEUE_PRIORITY_NORMAL,
		running = &c::QUEUE_JOB_STATUS_CODE_RUNNING,
	);
	tx.exec(
		c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
		owned_portable_query(insert_sql)
			.bind_validated(job.id.as_slice())
			.bind_validated(job.task_name.as_str())
			.bind_validated(job.lifecycle.status_code())
			.bind_validated(payload_json.as_bytes())
			.bind_validated(job.dedupe_key.as_deref())
			.bind_validated(job.run_at_or_after)
			.bind_validated(job.retry_count)
			.bind_validated(job.max_retries)
			.bind_validated(job.timeout_kind)
			.bind_validated(job.timeout_micros)
			.bind_validated(job.lifecycle.worker_owner_id())
			.bind_validated(claim_token_hash.as_ref().map(|bytes| bytes.as_slice()))
			.bind_validated(job.lifecycle.claimed_at())
			.bind_validated(job.lifecycle.execution_started_at())
			.bind_validated(job.lifecycle.execution_heartbeat_at())
			.bind_validated(job.lifecycle.finished_at())
			.bind_validated(job.last_error.as_deref())
			.bind_validated(job.created_at)
			.bind_validated(job.updated_at)
			.bind_validated(c::QUEUE_JSON_SCHEMA),
	)
	.await
	.map(|_| ())
	.map_err(V1BridgeError::Database)
}

/// Migrates only the pause keys that this operation needs.
pub(crate) async fn lazy_migrate_queue_pauses<'a>(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	targets: impl IntoIterator<Item = Option<&'a str>>,
) -> Result<(), V1BridgeError> {
	let keys: Vec<_> = targets.into_iter().map(encode_queue_pause_key).collect();
	let delete_sql = audited_sql!(
		"DELETE FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) ANY($2::pg_catalog.bytea[]) \
		 RETURNING key, body, updated_at",
		table = &ctx.v1_layout.queue,
	);
	let rows: Vec<(Bytea, Option<Bytea>, Option<i64>)> = tx
		.fetch_all_as(
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			owned_portable_query(delete_sql)
				.bind_validated(c::V1_NAMESPACE_QUEUE_PAUSES)
				.bind_validated(keys),
		)
		.await?;
	for (Bytea(key), body, updated_at) in rows {
		let Some(Bytea(body)) = body else {
			continue;
		};
		let paused_at = updated_at.ok_or_else(|| {
			V1BridgeError::Decode("v1 queue pause row with body has NULL updated_at".to_owned())
		})?;
		let scope_key = decode_queue_pause_body(&key, &body).map_err(V1BridgeError::Decode)?;
		insert_migrated_counter_row(
			tx,
			ctx,
			c::COUNTER_DOMAIN_QUEUE_PAUSE,
			&scope_key,
			c::QUEUE_PAUSE_BOTH,
			paused_at,
		)
		.await?;
	}
	Ok(())
}
