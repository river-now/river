//! Input-keyed asynchronous work with memoization and explicit sharing.
//!
//! A [`Task`] is input-keyed work with an ordinary async function as its body.
//! Calls with equal input in one [`TaskCtx`] can share a run and reuse its
//! success or failure. By default, a task memoizes within each context only.
//! [`TaskSharing::InFlight`] lets concurrent calls in different contexts of
//! one [`TaskRuntime`] join one run.
//! [`TaskSharing::RetainResults`] also keeps successful results for later contexts,
//! with an expiry and a limit per task.
//!
//! A [`TaskRuntime`] holds the application state, and a task body reads it
//! from [`TaskCtx::state`]. Put caller-specific facts in the task's input.
//! Record dependencies on mutable data through [`TaskCtx::reads`] and
//! invalidate them after writes through [`TaskRuntime::coherence`]. Nested
//! calls propagate their dependencies. When a caller cannot validate a
//! current entry, the task runs separately without displacing that entry.
//!
//! Every run executes its body as its own Tokio task, in the tracing span of
//! the call that started the run, so independent runs can execute on separate
//! threads. A body that calls independent tasks runs them in parallel by
//! joining the calls, for example with `tokio::try_join!`. Dropping one
//! caller's future keeps the run for the others. The run stops when its
//! last caller leaves. If the body panics, all remaining callers unwind
//! without retrying the work. See [`Task::run`] for panic payloads.
//! Nested calls in a shared run use the first caller's context. Invalidation
//! prevents a run in progress from restoring a removed entry. A call that
//! would make runs wait on one another forever fails with [`Error::Cycle`].
//!
//! The runtime uses Tokio's clock to expire retained results, so a test can
//! pause and advance time with `tokio::time`. Each lookup or insertion removes
//! all locally expired results, even for other inputs.
//! Dropping a task releases its shared cache, including the results that it
//! retains, in every runtime. Long-lived contexts periodically discard
//! dropped tasks' local outcomes when new task definitions enter the context.
//! [`TaskRuntime::close`] and dropping the last runtime clone stop shared runs
//! and release retained results, even while task contexts still exist.
//!
//! [`TaskRuntime::new_with_observation`] enables a bounded event channel for
//! execution outcomes, cache selections, sharing, retention, and invalidation.
//! [`TaskRuntime::subscribe_events`] returns a Tokio broadcast receiver. Slow
//! receivers report lag without delaying task execution. Events include task
//! identities and definition locations, but no application inputs or results.

mod observation;
mod runtime;
mod shared_cache;
mod task;

pub use runtime::{TaskCtx, TaskRuntime};
pub use task::{
	Error, Result, RetentionLimit, RetentionTtl, SharedTaskPanic, Task, TaskSharing,
	TaskSharingError,
};

pub use observation::{
	ObservationOptions, ObservationOptionsError, ObservedOutcome, TaskEvent, TaskEventKind,
	TaskInfo,
};
