//! Queue size limits, scheduling bounds, and worker timing limits.

use std::time::Duration;

use primitives_rs::id::time_sortable as id;

/// Size, in bytes, of queue job and dead-letter identifiers.
pub const JOB_ID_LEN: usize = id::SORTABLE_ID_LEN;

/// Maximum task name length in bytes.
pub const MAX_TASK_NAME_LEN: usize = 128;

/// Maximum schema identifier length in bytes in the task-leading index.
pub const MAX_SCHEMA_IDENTIFIER_LEN: usize = 512;

/// Maximum active dedupe key length in bytes.
pub const MAX_DEDUPE_KEY_LEN: usize = 512;

/// Maximum worker owner ID length in bytes.
pub const MAX_WORKER_OWNER_ID_LEN: usize = 512;

/// Maximum logical worker name length in bytes.
pub const MAX_QUEUE_WORKER_NAME_LEN: usize =
	MAX_WORKER_OWNER_ID_LEN - QUEUE_WORKER_OWNER_ID_SUFFIX_LEN;

pub(in crate::queue) use crate::contract::constants::QUEUE_WORKER_OWNER_ID_SEPARATOR;
pub(in crate::queue) const QUEUE_WORKER_OWNER_ID_SUFFIX_LEN: usize = 1 + id::SORTABLE_ID_TEXT_LEN;

/// Maximum configurable serialized payload size per queued job.
pub const MAX_PAYLOAD_SIZE_LIMIT: usize = 16 << 20;

/// Maximum nested JSON array or object depth permitted along any path in a queued payload.
pub const MAX_PAYLOAD_JSON_CONTAINER_DEPTH: usize = 100;

/// Maximum accepted queued-job schedule time, as Unix microseconds (`9999-12-31T23:59:59.999999Z`).
pub const MAX_RUN_AT_OR_AFTER_UNIX_MICROS: i64 =
	crate::contract::constants::LATEST_SUPPORTED_DATABASE_TIME_MICROS;

/// Maximum number of retries after the first attempt that a stored job can record.
pub const MAX_RETRIES: u32 = i32::MAX as u32;

/// Maximum number of due pending jobs claimed in one single `claim_due` statement.
pub const MAX_CLAIM_BATCH: u32 = 100;

/// Maximum number of jobs per statement when recovery can create dead letters.
pub const MAX_RECLAIM_BATCH: u32 = 256;

/// Maximum number of concurrent in-flight jobs processed by one worker.
pub const MAX_WORKER_CONCURRENCY: u32 = 1000;

/// Minimum retry backoff returned by queue retry policies.
pub const MIN_RETRY_BACKOFF: Duration = Duration::from_millis(1);

/// Longest retry backoff that a retry policy can produce (`i64::MAX` microseconds minus
/// [`MAX_RUN_AT_OR_AFTER_UNIX_MICROS`]).
pub const MAX_RETRY_BACKOFF: Duration = crate::contract::constants::MAX_DATABASE_DELAY;

/// Longest database operation timeout accepted by a worker (`2,147,483,647` milliseconds,
/// matching PostgreSQL's maximum `statement_timeout`).
pub const MAX_WORKER_DATABASE_OPERATION_TIMEOUT: Duration = Duration::from_millis(2_147_483_647);
