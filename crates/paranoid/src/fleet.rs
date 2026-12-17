//! The distributed coordination handles that a [`Paranoid`](crate::runtime::Paranoid) builds
//! (Counters, leases, Mutexes, Crons, Once, coalescing caches, Semaphores, Throttlers, keyed
//! rate limiters, and Topics) along with their keys, durations, tokens, settings, and outcomes.
//!
//! A key such as [`MutexKey`] or [`CounterKey`] names one shared record, so every process that
//! shares the record must use the same key text. Two processes that spell a key differently use
//! two different records.
//!
//! # Work that commits on its own
//!
//! A task run (`run_task` and `try_run_task` of a Mutex, Once, Semaphore, or Throttler), a
//! Cron's loop, and a coalescing cache's `fetch_or_compute` take no transaction of the
//! application. Each of them commits its claims, renewals, releases, and stored state in
//! transactions of its own. If the application rolls back a transaction that it holds, that
//! committed work stays, and so do the effects that a task had outside the database.
//! [`PgOnce::try_run_task_atomically`] composes caller SQL into the same transaction that records
//! completion and releases the lease, and [`PgLease`] point operations accept both
//! `&Pool<Write>` and caller `&mut Tx<'_, Write>`.
//!
//! # Claims, expiry, and fencing
//!
//! A lease expires after its [`ClaimDuration`] unless a renewal extends it. A semaphore slot
//! has a fixed [`max_hold_duration`](ConcurrencyLimit::max_hold_duration). A rate limit alone
//! charges the admission once and has no lease to renew.
//!
//! Paranoid checks local authority before calling a managed task. If the deadline passed
//! during acquisition, the call fails with [`ClaimLost`](crate::ParanoidErrorKind::ClaimLost).
//! If shutdown has begun, the call can fail with [`RuntimeStopped`](crate::ParanoidErrorKind::RuntimeStopped).
//! A task that has already started can continue after loss and overlap the next holder.
//! The task can use [`ClaimContext::wait_until_lost`] to stop its own work.
//!
//! An external resource can use a lease's [`FencingToken`] to reject writes from older
//! holders once it has seen a newer token. The token alone cannot prove that a claim is
//! live. Semaphore and throttler slots have no fencing token.
//!
//! # Status reads
//!
//! A holder or status read, such as a [`SemaphoreStatus`] or a [`ThrottlerStatus`], describes
//! the state at the time of the read. It reserves nothing, and the state can change before the
//! application acts on it, so the application must not treat it as permission to proceed. To
//! proceed, the application must hold a claim.

use crate::kv::KeyPrefix as KvKeyPrefix;
use std::fmt;
use std::time::Duration;

mod acquire_retry_interval;
pub(crate) mod acquire_retry_jitter;
pub(crate) mod acquisition_capability;
pub(crate) mod cache;
mod concurrency;
mod constants;
pub(crate) mod counter;
pub(crate) mod cron;
pub(crate) mod gates;
mod keys;
pub(crate) mod lease;
pub(crate) mod mutex;
pub(crate) mod namespace_keys;
pub(crate) mod once;
pub(crate) mod rate;
pub(crate) mod rate_limiter;
pub(crate) mod semaphore;
pub(crate) mod supervisor;
pub(crate) mod throttler;
pub(crate) mod topic;

pub use crate::error::ClaimRelease;
pub use acquire_retry_interval::PgAcquireRetryInterval;
pub use cache::{
	CacheReader, CacheWriter, PgCoalescingCache, PgCoalescingCacheComputeResult,
	PgCoalescingCacheComputeTimeout, PgCoalescingCacheConfig, PgCoalescingCacheFetchResult,
	PgCoalescingCacheOptions, PgCoalescingCachePublication,
};
pub use concurrency::ConcurrencyLimit;
pub use constants::{MAX_SETTINGS_DURATION, MAX_SLOT_COUNT};
pub use counter::{CappedIncrement, PgCounter};
pub use cron::{PgCron, PgCronConfig, PgCronTaskErrorAction};
pub use gates::policy::{MAX_GATE_GROUP_NAME_LEN, PgGateGroup, PgGatePolicy};
pub use keys::{
	CoalescingCacheKey, CounterKey, CronKey, MutexKey, OnceKey, SemaphoreKey, SubscriptionKey,
	ThrottlerKey, TopicKey,
};
pub use lease::{
	ClaimDuration, FencingToken, HolderId, HolderPrefix, LeaseKey, MAX_CLAIM_DURATION,
	MAX_HOLDER_PREFIX_LEN, MIN_CLAIM_DURATION, PgLease, PgLeaseAcquireWaitOptions, PgLeaseClaim,
	PgLeaseHolder, PgLeaseRunOptions,
};
pub use mutex::PgMutex;
pub use once::{
	PgOnce, PgOnceCompletion, PgOnceCompletionResult, PgOnceRunTaskResult,
	PgOnceRunUntilStoppedResult, PgOnceTaskResult, PgOnceTryRunTaskResult,
};
pub use rate::RateLimit;
pub use rate_limiter::{
	MAX_RATE_LIMIT_KEY_LEN, PgRateLimitCharge, PgRateLimitInput, PgRateLimitResult, PgRateLimiter,
};
pub use semaphore::{PgSemaphore, SemaphoreClaimSnapshot, SemaphoreStatus};
pub use supervisor::{
	ClaimContext, ClaimHold, ClaimStatus, RunUntilStoppedResult, TaskResult, TryRunResult,
};
pub use throttler::{
	CircuitState, PgThrottler, ThrottlerCircuitSettings, ThrottlerDenial, ThrottlerSettings,
	ThrottlerSettlement, ThrottlerStatus, ThrottlerTaskResult,
};
pub use topic::{
	PgTopic, PgTopicConfig, PgTopicEvent, PgTopicPublication, PgTopicReadOptions,
	PgTopicReadResult, PgTopicSubscription,
};

pub(crate) use acquire_retry_jitter::generate_jittered_acquire_retry_delay;
pub(crate) use constants::*;
