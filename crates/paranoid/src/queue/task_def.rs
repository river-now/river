//! Shared Queue task definitions and execution policy types.

use super::{MAX_PAYLOAD_JSON_CONTAINER_DEPTH, MAX_PAYLOAD_SIZE_LIMIT, QueueDeadLetterPolicy};
use crate::contract::constants as c;
use crate::records::state_schema::{
	StateEncoder, StateRepresentationFormat, StateSchema, StateSchemaError, StateStep,
	StateVersion, WriterVersion,
};
use primitives_rs::serialization::json::{
	self, JsonError, JsonFormat, JsonLimits, SerializeOptions,
};
use serde::{Serialize, de::DeserializeOwned};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use crate::contract::constants::{QUEUE_TIMEOUT_KIND_DURATION, QUEUE_TIMEOUT_KIND_NONE};
use crate::invalid_input::InvalidInputError;

use super::constants::MAX_RETRIES;
use super::names::TaskName;

/// Execution timeout behavior recorded on a queued job.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JobTimeout {
	/// Run without a queue-enforced execution timeout.
	NoTimeout,
	/// Stop the job handler after this positive duration. Stored in whole microseconds (rounding
	/// fractional microseconds up to the next microsecond).
	ExpiresAfter(Duration),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct JobTimeoutColumns {
	pub(super) kind: i16,
	pub(super) micros: Option<i64>,
}

impl JobTimeout {
	/// Encodes this timeout into its PostgreSQL `(timeout_kind, timeout_micros)` column pair.
	pub(super) fn to_columns(self) -> Result<JobTimeoutColumns, InvalidInputError> {
		match self {
			Self::NoTimeout => Ok(JobTimeoutColumns {
				kind: QUEUE_TIMEOUT_KIND_NONE,
				micros: None,
			}),
			Self::ExpiresAfter(duration) => {
				let micros =
					primitives_rs::time::duration_to_ceil_micros_i64(duration).map_err(|_| {
						InvalidInputError::new(
							"timeout",
							"queue job timeout must be positive and fit in signed 64-bit microseconds",
						)
					})?;
				Ok(JobTimeoutColumns {
					kind: QUEUE_TIMEOUT_KIND_DURATION,
					micros: Some(micros),
				})
			}
		}
	}

	/// Decodes a PostgreSQL `(timeout_kind, timeout_micros)` column pair.
	pub(super) fn from_columns(columns: JobTimeoutColumns) -> Option<Self> {
		match (columns.kind, columns.micros) {
			(QUEUE_TIMEOUT_KIND_NONE, None) => Some(Self::NoTimeout),
			(QUEUE_TIMEOUT_KIND_DURATION, Some(value)) if value > 0 => Some(Self::ExpiresAfter(
				Duration::from_micros(value.cast_unsigned()),
			)),
			_ => None,
		}
	}

	/// Returns the timeout duration when an execution timeout is configured.
	pub const fn as_duration(self) -> Option<Duration> {
		match self {
			Self::NoTimeout => None,
			Self::ExpiresAfter(duration) => Some(duration),
		}
	}
}

/// Attempt budget and execution timeout recorded when a job is enqueued.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JobPolicy {
	/// Maximum number of retries after the first attempt.
	pub max_retries: u32,
	/// Execution timeout.
	pub timeout: JobTimeout,
	/// Terminal disposition retained through retries and dead-letter replay.
	pub dead_letters: QueueDeadLetterPolicy,
}

impl JobPolicy {
	/// Validates that a stored job row can represent this policy.
	pub(in crate::queue) fn require_storable(self) -> Result<(), InvalidInputError> {
		if self.max_retries > MAX_RETRIES {
			return Err(InvalidInputError::new(
				"max_retries",
				"queue max retries must fit into a non-negative PostgreSQL int4",
			));
		}
		let _ = self.timeout.to_columns()?;
		Ok(())
	}
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ReadablePayload {
	pub(super) version: i32,
	pub(super) format: i16,
}

/// Claim eligibility derived from a task’s registered decoders. A single batch may
/// include tasks with unrelated Rust payload types and different heartbeat windows.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskClaim {
	pub(super) name: TaskName,
	pub(super) schema_identifier: &'static str,
	pub(super) representations: Vec<ReadablePayload>,
	pub(super) stale_threshold_micros: i64,
}

impl TaskClaim {
	pub(super) fn reads_v1(&self) -> bool {
		self.schema_identifier == c::QUEUE_JSON_SCHEMA
			&& self.representations.contains(&ReadablePayload {
				version: c::QUEUE_JSON_VERSION.cast_signed(),
				format: c::STATE_FORMAT_JSON,
			})
	}
}

pub(super) use crate::records::state_schema::format_code;

/// A task keeps its identity, deduplication scope, and pause state across payload versions.
/// Use a distinct version for every incompatible change. Keep a decoder for every version
/// that may still run, including delayed jobs, retries, and dead letters. Workers skip
/// unsupported versions. Malformed payloads of a supported version fail permanently.
///
/// Job settings are fixed on enqueue. Choose the recovery window separately
/// when creating a [`TaskReader`] for a worker.
pub struct TaskDef<T, E = JsonError> {
	name: TaskName,
	policy: JobPolicy,
	pub(super) schema: Arc<StateSchema<T, E>>,
	pub(super) writer: WriterVersion,
}

impl<T, E> TaskDef<T, E> {
	/// Select a writer and register all readers in the schema.
	/// Before writing, the queue validates encoded payloads with that version's
	/// decoder. Use pure codecs. To write version one of
	/// [`QUEUE_JSON_SCHEMA`](super::QUEUE_JSON_SCHEMA), use [`TaskDef::json`] or
	/// build a schema with [`JsonTaskSchema::initial`].
	/// The combination of task, schema identifier, version, and format must have
	/// the same meaning in every application release, including rollback versions.
	pub fn new(
		name: TaskName,
		policy: JobPolicy,
		schema: Arc<StateSchema<T, E>>,
		writer_version: u32,
	) -> Result<Self, InvalidInputError> {
		validate_queue_schema(&schema)?;
		if schema.identifier() == c::QUEUE_JSON_SCHEMA && writer_version == c::QUEUE_JSON_VERSION {
			return Err(InvalidInputError::new(
				"writer_version",
				"initial JSON jobs require TaskDef::json or JsonTaskSchema::initial",
			));
		}
		Self::with_writer(name, policy, schema, writer_version)
	}

	fn with_writer(
		name: TaskName,
		policy: JobPolicy,
		schema: Arc<StateSchema<T, E>>,
		writer_version: u32,
	) -> Result<Self, InvalidInputError> {
		policy.require_storable()?;
		let writer = WriterVersion::new(&schema, writer_version)?;
		Ok(Self {
			name,
			policy,
			schema,
			writer,
		})
	}

	/// Returns this task’s stable identity.
	pub fn name(&self) -> &TaskName {
		&self.name
	}

	/// Returns the policy for new jobs.
	pub fn policy(&self) -> JobPolicy {
		self.policy
	}

	/// Uses this task’s decoder set and a worker-specific stale threshold.
	pub fn reader(&self, stale_threshold: Duration) -> Result<TaskReader<T, E>, InvalidInputError> {
		TaskReader::new(self.name.clone(), Arc::clone(&self.schema), stale_threshold)
	}
}

fn validate_queue_schema<T, E>(schema: &StateSchema<T, E>) -> Result<(), InvalidInputError> {
	if schema.identifier().len() > super::MAX_SCHEMA_IDENTIFIER_LEN
		|| schema.identifier().contains('\0')
	{
		return Err(InvalidInputError::new(
			"schema",
			"queue schema identifier must fit the task index and contain no NUL",
		));
	}

	if schema.identifier() == c::QUEUE_JSON_SCHEMA
		&& schema
			.capabilities()
			.representation(c::QUEUE_JSON_VERSION)
			.is_some_and(|cap| cap.format != StateRepresentationFormat::Json)
	{
		return Err(InvalidInputError::new(
			"schema",
			"the initial queue JSON representation must be JSON",
		));
	}
	crate::records::state_schema::validate_schema(schema)
}

/// A worker's readable payloads and recovery window for a task. No encoder,
/// retry budget, or terminal policy is needed. Each new claim records this
/// threshold. Changing it cannot alter an outstanding claim. Until cutover,
/// readers of the initial JSON representation must use the V1 threshold.
pub struct TaskReader<T, E = JsonError> {
	name: TaskName,
	pub(super) schema: Arc<StateSchema<T, E>>,
	stale_threshold_micros: i64,
}

impl<T, E> TaskReader<T, E> {
	/// Registers every readable representation. The stale threshold must be
	/// positive and fit in signed 64-bit microseconds after rounding up.
	pub fn new(
		name: TaskName,
		schema: Arc<StateSchema<T, E>>,
		stale_threshold: Duration,
	) -> Result<Self, InvalidInputError> {
		validate_queue_schema(&schema)?;
		let stale_threshold_micros =
			primitives_rs::time::duration_to_ceil_micros_i64(stale_threshold).map_err(|_| {
				InvalidInputError::new(
					"stale_threshold",
					"a queue stale threshold must be positive and fit in signed 64-bit microseconds",
				)
			})?;
		Ok(Self {
			name,
			schema,
			stale_threshold_micros,
		})
	}

	/// Returns the task identity used for claim, pause, and deduplication.
	pub fn name(&self) -> &TaskName {
		&self.name
	}

	/// Returns the recovery window recorded for claims by this reader.
	pub fn stale_threshold(&self) -> Duration {
		Duration::from_micros(self.stale_threshold_micros.cast_unsigned())
	}

	/// Declares this definition’s readable representations and stale threshold to a
	/// manual worker. Automatic workers derive this from their task registry.
	pub fn claim(&self) -> TaskClaim {
		let mut representations = Vec::new();
		self.schema
			.capabilities()
			.for_each_representation(|version, cap| {
				representations.push(ReadablePayload {
					version: i32::try_from(version).expect("validated version"),
					format: format_code(cap.format),
				});
			});
		TaskClaim {
			name: self.name.clone(),
			schema_identifier: self.schema.identifier(),
			representations,
			stale_threshold_micros: self.stale_threshold_micros,
		}
	}
}

impl<T, E> Clone for TaskReader<T, E> {
	fn clone(&self) -> Self {
		Self {
			name: self.name.clone(),
			schema: Arc::clone(&self.schema),
			stale_threshold_micros: self.stale_threshold_micros,
		}
	}
}

impl<T, E> fmt::Debug for TaskReader<T, E> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("TaskReader")
			.field("name", &self.name)
			.field("schema", &self.schema.identifier())
			.field("stale_threshold", &self.stale_threshold())
			.finish()
	}
}

const JSON_LIMITS: JsonLimits = JsonLimits {
	max_size: MAX_PAYLOAD_SIZE_LIMIT,
	max_depth: MAX_PAYLOAD_JSON_CONTAINER_DEPTH,
};

fn initial_json_schema<T: DeserializeOwned, E: From<JsonError>>(
	encoder: Option<StateEncoder<T, E>>,
) -> StateSchema<T, E> {
	StateSchema::new(
		c::QUEUE_JSON_SCHEMA,
		StateVersion {
			version: c::QUEUE_JSON_VERSION,
			format: StateRepresentationFormat::Json,
			decoder: |bytes| json::deserialize_slice(bytes, JSON_LIMITS).map_err(E::from),
			encoder,
		},
	)
	.unwrap_or_else(|_| unreachable!("one positive JSON version"))
}

impl<T: DeserializeOwned> TaskReader<T> {
	/// Reads initial JSON jobs, including pre.14 jobs, without registering any writer.
	pub fn json(name: TaskName, stale_threshold: Duration) -> Result<Self, InvalidInputError> {
		Self::new(name, Arc::new(initial_json_schema(None)), stale_threshold)
	}
}

impl<T: Serialize + DeserializeOwned> TaskDef<T> {
	/// Use the initial JSON encoding for this task, including pre.14 jobs.
	/// To add versions under the same name, start with [`JsonTaskSchema::initial`].
	pub fn json(name: TaskName, policy: JobPolicy) -> Result<Self, InvalidInputError> {
		JsonTaskSchema::initial().task(name, policy, c::QUEUE_JSON_VERSION)
	}
}

/// Retain the initial JSON codec while adding new payload versions.
///
/// Select the initial writer while older workers or rollback binaries must
/// read new jobs. The queue rejects a job before enqueueing it if a downgrade
/// cannot preserve its value. Once no worker or job needs the initial version,
/// start a [`StateSchema`] at the first retained version and use [`TaskDef::new`].
pub struct JsonTaskSchema<T, E = JsonError>(StateSchema<T, E>);

impl<T: Serialize + DeserializeOwned, E: From<JsonError>> JsonTaskSchema<T, E> {
	/// Start with the same JSON codec as [`TaskDef::json`].
	pub fn initial() -> Self {
		Self(initial_json_schema(Some(|value| {
			json::serialize_to_vec(
				value,
				SerializeOptions {
					limits: JSON_LIMITS,
					format: JsonFormat::Compact,
				},
			)
			.map_err(E::from)
		})))
	}
}

impl<T, E> JsonTaskSchema<T, E> {
	/// Add a new payload version without changing the schema identifier.
	pub fn extend<Next: 'static>(
		self,
		next: StateVersion<Next, E>,
		step: StateStep<T, Next, E>,
	) -> Result<JsonTaskSchema<Next, E>, StateSchemaError<E>>
	where
		T: 'static,
		E: 'static,
	{
		self.0.extend(next, step).map(JsonTaskSchema)
	}

	/// Select a single writer and register all retained readers.
	pub fn task(
		self,
		name: TaskName,
		policy: JobPolicy,
		writer_version: u32,
	) -> Result<TaskDef<T, E>, InvalidInputError> {
		TaskDef::with_writer(name, policy, Arc::new(self.0), writer_version)
	}

	/// Extract the complete schema for inspection or registration with [`TaskReader`].
	pub fn into_schema(self) -> StateSchema<T, E> {
		self.0
	}
}

impl<T, E> Clone for TaskDef<T, E> {
	fn clone(&self) -> Self {
		Self {
			name: self.name.clone(),
			policy: self.policy,
			schema: Arc::clone(&self.schema),
			writer: self.writer,
		}
	}
}

impl<T, E> fmt::Debug for TaskDef<T, E> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("TaskDef")
			.field("name", &self.name)
			.field("policy", &self.policy)
			.field("schema", &self.schema.identifier())
			.field("writer_version", &self.writer.version())
			.finish()
	}
}
