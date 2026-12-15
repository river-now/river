//! Durable PostgreSQL-backed Queue handle ([`PgQueue`]), read-only observer handle
//! ([`PgQueueReader`]), task definitions, job models, and workers.
//!
//! A [`TaskDef`] specifies the task name, payload type, and [`JobPolicy`] shared by producers and
//! workers. Pass a [`&Pool<Write>`](crate::db::Pool) to run Queue operations in their own
//! transaction, or pass a [`&mut Tx<Write>`](crate::db::Tx) to commit Queue writes atomically
//! with application state. Scheduled `run_at_or_after` timestamps, retry delays, stale-claim
//! thresholds, and cleanup retention ages are evaluated against PostgreSQL's database clock.
//!
//! ```rust,no_run
//! # async fn example(
//! #     runtime: &paranoid::runtime::Paranoid,
//! #     pool: &paranoid::db::Pool<paranoid::db::Write>,
//! # ) -> Result<(), Box<dyn std::error::Error>> {
//! use paranoid::queue::{EnqueueOptions, JobPolicy, JobTimeout, TaskDef, TaskName};
//!
//! const BILLING_ROLLUP: TaskDef<String> = TaskDef::new(
//!     TaskName::from_static("billing.rollup.v1"),
//!     JobPolicy {
//!         max_retries: 5,
//!         timeout: JobTimeout::NoTimeout,
//!     },
//! );
//!
//! let queue = runtime.queue(1 << 20)?;
//! let result = queue
//!     .enqueue(
//!         pool,
//!         &BILLING_ROLLUP,
//!         &"acct_123".to_owned(),
//!         EnqueueOptions {
//!             run_at_or_after: None,
//!             dedupe_key: None,
//!         },
//!     )
//!     .await?;
//! assert!(!result.deduplicated);
//! # Ok(())
//! # }
//! ```

pub(crate) mod claim_token;
pub(crate) mod constants;
mod handle;
pub(crate) mod job_model;
mod names;
pub(crate) mod preparation;
pub(crate) mod runtime_helpers;
pub(crate) mod storage;
mod task_def;
pub(crate) mod validation;
pub(crate) mod worker;

pub use crate::error::{ParanoidError, ParanoidErrorKind};
pub use crate::installation::{QueueDeadLetterPolicy, QueueRecoveryPolicy};
pub use crate::invalid_input::InvalidInputError;
pub use claim_token::{WORKER_CLAIM_TOKEN_LEN, WorkerClaimToken};
pub use constants::{
	JOB_ID_LEN, MAX_CLAIM_BATCH, MAX_DEDUPE_KEY_LEN, MAX_PAYLOAD_JSON_CONTAINER_DEPTH,
	MAX_PAYLOAD_JSON_SIZE_LIMIT, MAX_QUEUE_WORKER_NAME_LEN, MAX_RETRIES, MAX_RETRY_BACKOFF,
	MAX_RUN_AT_OR_AFTER_UNIX_MICROS, MAX_TASK_NAME_LEN, MAX_WORKER_CONCURRENCY,
	MAX_WORKER_DATABASE_OPERATION_TIMEOUT, MAX_WORKER_OWNER_ID_LEN, MIN_RETRY_BACKOFF,
};
pub use handle::{
	PgClaimDueRequest, PgClaimedJob, PgDeleteDeadLetterResult, PgJobChangeResult, PgJobTaskFilter,
	PgListDeadLettersOptions, PgListDeadLettersResult, PgListJobsOptions, PgListJobsResult,
	PgQueue, PgQueueCleanupOptions, PgQueueCleanupResult, PgQueuePause, PgQueuePauseTarget,
	PgQueueReader, PgRequeueDeadLetterResult, PgWorkerCleanup, PgWorkerCleanupConfig,
	PgWorkerConfig, PgWorkerReclaimConfig,
};
pub use job_model::{
	DeadLetterId, DeadLetterJob, DeadLetterReason, EnqueueOptions, EnqueueResult, Job,
	JobExecution, JobId, JobLifecycle, JobRunAtOrAfter, JobStatus, OwnedJobUpdate,
};
pub use names::{DedupeKey, TaskName, WorkerName, WorkerOwnerId};
pub use runtime_helpers::compute_queue_retry_backoff;
pub use task_def::{JobPolicy, JobTimeout, TaskDef};
pub use validation::is_error_msg_storable;
pub use worker::model::{
	JobExecutionCtx, JobFailure, RetryBackoffFn, RetryPolicy, TaskRegistry, WorkerHandle,
	WorkerRunLoopSummary, WorkerShutdownOutcome,
};
