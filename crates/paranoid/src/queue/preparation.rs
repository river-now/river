//! Validate policy and encode a job exactly once before entering a transaction.

use crate::{error::ParanoidError, records::state_schema::StateRepresentationFormat};
use primitives_rs::serialization::json::{self, JsonLimits};

use super::{
	DedupeKey, EnqueueOptions, JobId, JobPayload, JobPriority, JobRunAtOrAfter, JobTimeout,
	MAX_PAYLOAD_JSON_CONTAINER_DEPTH, QueueDeadLetterPolicy, StateWriteError, TaskDef, TaskName,
};

/// Validated enqueue request ready to persist in V2 `paranoid_queue_jobs` or legacy v1 storage.
pub(crate) struct PreparedEnqueueRequest {
	pub(crate) job_id: JobId,
	pub(crate) task_name: TaskName,
	pub(crate) payload: JobPayload,
	pub(crate) priority: JobPriority,
	pub(crate) dead_letters: QueueDeadLetterPolicy,
	pub(crate) run_at_or_after: Option<JobRunAtOrAfter>,
	pub(crate) max_retries: u32,
	pub(crate) timeout: JobTimeout,
	pub(crate) dedupe_key: Option<DedupeKey>,
}

/// Validates a task's policy and serializes its payload with strict size and depth bounds.
pub(crate) fn prepare_enqueue_request<T, E: std::error::Error + Send + Sync + 'static>(
	def: &TaskDef<T, E>,
	payload: &T,
	options: EnqueueOptions,
	payload_size_limit: usize,
) -> Result<PreparedEnqueueRequest, ParanoidError> {
	let schema_version = def.writer.version();
	let format = def
		.schema
		.capabilities()
		.representation(schema_version)
		.expect("validated writer")
		.format;
	let bytes = def
		.schema
		.encode_checked(schema_version, payload, |bytes| {
			if bytes.len() > payload_size_limit {
				return Err(ParanoidError::invalid_input(
					"payload",
					format!(
						"queue payload is {} bytes, maximum is {payload_size_limit}",
						bytes.len()
					),
				));
			}
			if format == StateRepresentationFormat::Json {
				std::str::from_utf8(bytes).map_err(|_| {
					ParanoidError::invalid_input("payload", "queue JSON must be UTF-8")
				})?;
				json::deserialize_slice::<serde::de::IgnoredAny>(
					bytes,
					JsonLimits {
						max_size: payload_size_limit,
						max_depth: MAX_PAYLOAD_JSON_CONTAINER_DEPTH,
					},
				)
				.map_err(|_| {
					ParanoidError::invalid_input(
						"payload",
						"queue encoder produced invalid or excessively nested JSON",
					)
				})?;
			}
			Ok(())
		})
		.map_err(|error| match error {
			StateWriteError::Schema(error) => ParanoidError::codec(error, None, None, None),
			StateWriteError::Rejected(error) => error,
		})?;
	let job_id = JobId::generate().map_err(|error| {
		ParanoidError::internal_with_source("queue job id generation failed", error)
	})?;
	let policy = def.policy();
	Ok(PreparedEnqueueRequest {
		job_id,
		task_name: def.name().clone(),
		payload: JobPayload {
			schema_identifier: def.schema.identifier().into(),
			schema_version,
			format,
			bytes,
		},
		priority: options.priority,
		dead_letters: policy.dead_letters,
		run_at_or_after: options.run_at_or_after,
		max_retries: policy.max_retries,
		timeout: policy.timeout,
		dedupe_key: options.dedupe_key,
	})
}
