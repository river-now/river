//! Request preparation and payload JSON size/depth validation for Queue enqueue.

use primitives_rs::serialization::json;
use primitives_rs::serialization::json::{JsonError, JsonFormat, JsonLimits, SerializeOptions};
use serde::Serialize;

use crate::error::ParanoidError;

use super::constants::MAX_PAYLOAD_JSON_CONTAINER_DEPTH;
use super::job_model::{EnqueueOptions, JobId, JobRunAtOrAfter};
use super::names::{DedupeKey, TaskName};
use super::task_def::{JobTimeout, TaskDef};

/// Validated enqueue request ready to persist in V2 `paranoid_queue_jobs` or legacy v1 storage.
pub(crate) struct PreparedEnqueueRequest {
	pub(crate) job_id: JobId,
	pub(crate) task_name: TaskName,
	pub(crate) payload_json: String,
	pub(crate) run_at_or_after: Option<JobRunAtOrAfter>,
	pub(crate) max_retries: u32,
	pub(crate) timeout: JobTimeout,
	pub(crate) dedupe_key: Option<DedupeKey>,
}

/// Validates a task's policy and serializes its payload with strict size and depth bounds.
pub(crate) fn prepare_enqueue_request<T: Serialize>(
	def: &TaskDef<T>,
	payload: &T,
	options: EnqueueOptions,
	payload_json_size_limit: usize,
) -> Result<PreparedEnqueueRequest, ParanoidError> {
	def.policy().require_storable()?;
	let payload_json = serialize_payload_json(payload, payload_json_size_limit)?;
	let job_id = JobId::generate().map_err(|error| {
		ParanoidError::internal_with_source("queue job id generation failed", error)
	})?;
	let policy = def.policy();
	Ok(PreparedEnqueueRequest {
		job_id,
		task_name: def.name().clone(),
		payload_json,
		run_at_or_after: options.run_at_or_after,
		max_retries: policy.max_retries,
		timeout: policy.timeout,
		dedupe_key: options.dedupe_key,
	})
}

fn serialize_payload_json<T: Serialize + ?Sized>(
	payload: &T,
	payload_json_size_limit: usize,
) -> Result<String, ParanoidError> {
	match json::serialize_to_string(
		payload,
		SerializeOptions {
			limits: JsonLimits {
				max_size: payload_json_size_limit,
				max_depth: MAX_PAYLOAD_JSON_CONTAINER_DEPTH,
			},
			format: JsonFormat::Compact,
		},
	) {
		Ok(text) => Ok(text),
		Err(JsonError::TooLarge {
			actual_minimum,
			max,
		}) => Err(ParanoidError::invalid_input(
			"payload",
			format!("queue payload JSON is at least {actual_minimum} bytes, maximum is {max}"),
		)),
		Err(_) => Err(ParanoidError::invalid_input(
			"payload",
			"queue payload could not be encoded as JSON",
		)),
	}
}
