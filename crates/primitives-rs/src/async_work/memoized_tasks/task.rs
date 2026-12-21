use super::observation::{
	ObservationGuard, ObservationKind, ObservedOutcome, TaskEventKind, TaskInfo, emit,
};
use crate::coherence::{Access, AccessPlan, Freshness, PendingRead, ReadCollector, ReadSet, Reuse};
use std::any::Any;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::hash::Hash;
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, Location};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::{BoxFuture, FutureExt, Shared, WeakShared};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, Span};

use super::runtime::{
	ClearCache, CtxRole, CtxState, MemoizationBudget, MemoizedSlot, RunCtx, RunId, RunRole,
	RuntimeState, ScopeSharing, TaskCtx, TaskIdentity, TaskScope, WaitGuard, WaitPath, allocate_id,
	lock,
};
use super::shared_cache::{RetainedResultInsertion, SharedCache};

/// What a task body returns and what a task call resolves to.
pub type Result<Output, Failure> = std::result::Result<Output, Error<Failure>>;

/// A task body with its future boxed so that one task type holds any body.
type TaskBody<State, Input, Output, Failure> =
	Arc<dyn Fn(TaskCtx<State>, Input) -> BoxFuture<'static, Result<Output, Failure>> + Send + Sync>;

/// How long a shared task keeps a successful result after its run completes.
#[derive(Clone, Copy, Debug)]
pub enum RetentionTtl {
	/// Keeps the result for this positive duration after completion. An expiry
	/// beyond Tokio's clock range does not expire during that clock's lifetime.
	ExpiresAfter(Duration),
	/// Keeps the result until it is invalidated or evicted.
	Forever,
}

/// How task contexts in one runtime share work when the caller can validate
/// its freshness. Without a sharing policy, a task memoizes its outcomes
/// within each context only.
#[derive(Clone, Copy, Debug)]
pub enum TaskSharing {
	/// Concurrent calls in different contexts join one run. A completed
	/// outcome is not kept for later contexts.
	InFlight,
	/// Concurrent calls in different contexts join one run, and successful
	/// results are kept for later contexts.
	RetainResults {
		/// How long a successful result is kept after its run completes.
		ttl: RetentionTtl,
		/// Maximum successful results across all bindings of this task in one runtime.
		/// Insertion evicts the least recently used results when necessary.
		result_limit: NonZeroUsize,
	},
}

/// A sharing policy with a zero retention duration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskSharingError;

impl fmt::Display for TaskSharingError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str("task retention duration must be positive")
	}
}

impl std::error::Error for TaskSharingError {}

/// Panic payload for a waiter when another caller already received the
/// original payload from the same run. See [`Task::run`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SharedTaskPanic {
	/// The task definition for the shared run that panicked.
	pub task: TaskInfo,
}

/// A task failure or a reason that the runtime could not complete the call.
#[derive(Debug)]
pub enum Error<Failure> {
	/// The body failed. Every caller of the run receives the same failure.
	Failed(Arc<Failure>),
	/// The call was cancelled. A cancellation is never memoized or retained.
	Cancelled,
	/// The runtime reached its pending call limit. The body did not start for this call.
	AtCapacity,
	/// The call would make runs wait on one another forever.
	Cycle {
		/// Where the task that the rejected call tried to run was defined.
		task_location: &'static Location<'static>,
	},
}

impl<Failure> Clone for Error<Failure> {
	fn clone(&self) -> Self {
		match self {
			Self::Failed(error) => Self::Failed(Arc::clone(error)),
			Self::Cancelled => Self::Cancelled,
			Self::AtCapacity => Self::AtCapacity,
			Self::Cycle { task_location } => Self::Cycle { task_location },
		}
	}
}

impl<Failure> From<Failure> for Error<Failure> {
	fn from(error: Failure) -> Self {
		Self::Failed(Arc::new(error))
	}
}

impl<Failure> Error<Failure> {
	/// Reports whether this outcome is a cancellation.
	pub fn is_cancelled(&self) -> bool {
		matches!(self, Self::Cancelled)
	}
}

impl<Failure: fmt::Display> fmt::Display for Error<Failure> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Failed(error) => error.fmt(formatter),
			Self::Cancelled => formatter.write_str("task cancelled"),
			Self::AtCapacity => formatter.write_str("task runtime reached its pending call limit"),
			Self::Cycle { task_location } => write!(
				formatter,
				"task cycle detected while resolving the task defined at {task_location}"
			),
		}
	}
}

impl<Failure: fmt::Debug + fmt::Display> std::error::Error for Error<Failure> {}

/// Input-keyed asynchronous work. Calls with equal input in one task context
/// can share a run and reuse its outcome while the dependencies remain valid.
///
/// Before calling [`Task::run`], ensure that equal inputs within the scope's
/// binding authorize the same work, intermediate data, success and failure.
/// Include any remaining variation in the input. Use [`TaskScope::isolated`]
/// when equivalence is unknown. A body cannot undo an earlier join.
/// Read mutable data through [`TaskCtx::reader`]. The application must cover
/// captured handles and globals too.
///
/// A task is usually a static in a `std::sync::LazyLock`.
pub struct Task<State, Input, Output, Failure> {
	identity: Arc<TaskIdentity>,
	body_fn: TaskBody<State, Input, Output, Failure>,
	sharing: Option<TaskSharing>,
	freshness: Option<Freshness>,
	location: &'static Location<'static>,
}

static NEXT_TASK_ID: AtomicU64 = AtomicU64::new(1);

impl<State, Input, Output, Failure> Task<State, Input, Output, Failure>
where
	State: Send + Sync + 'static,
	Input: Clone + Eq + Hash + Send + Sync + 'static,
	Output: Send + Sync + 'static,
	Failure: Send + Sync + 'static,
{
	/// Defines a task without starting work. The body receives the task
	/// context for nested task calls and the input. Cycle errors name the
	/// location of this call.
	#[track_caller]
	pub fn new<BodyFn, BodyFuture>(body_fn: BodyFn) -> Self
	where
		BodyFn: Fn(TaskCtx<State>, Input) -> BodyFuture + Send + Sync + 'static,
		BodyFuture: Future<Output = Result<Output, Failure>> + Send + 'static,
	{
		Self {
			identity: Arc::new(TaskIdentity::new(allocate_id(&NEXT_TASK_ID))),
			body_fn: Arc::new(move |ctx, input| body_fn(ctx, input).boxed()),
			sharing: None,
			freshness: None,
			location: Location::caller(),
		}
	}

	/// Choose a validation policy for this task. Without a policy, inherit
	/// the caller's boundary (local on a local runtime, database-verified
	/// on a provider-backed runtime). A stronger caller or child requirement
	/// still applies. A result inherits the policies of its task and its
	/// dependencies. The caller's policy applies only to this call. A caller
	/// that cannot validate a current entry runs independently and preserves
	/// that entry for callers that can validate it.
	pub fn set_freshness(mut self, freshness: Freshness) -> Self {
		self.identity = Arc::new(TaskIdentity::new(allocate_id(&NEXT_TASK_ID)));
		self.freshness = Some(freshness);
		self
	}

	/// Shares this task's work across the task contexts of a runtime.
	///
	/// This defines a fresh task identity. Neither local nor shared results
	/// from calls under an earlier policy are reused.
	///
	/// Returns [`TaskSharingError`] when a retention duration is zero.
	pub fn set_sharing(
		mut self,
		sharing: TaskSharing,
	) -> std::result::Result<Self, TaskSharingError> {
		if let TaskSharing::RetainResults {
			ttl: RetentionTtl::ExpiresAfter(ttl),
			..
		} = sharing
			&& ttl.is_zero()
		{
			return Err(TaskSharingError);
		}
		self.identity = Arc::new(TaskIdentity::new(allocate_id(&NEXT_TASK_ID)));
		self.sharing = Some(sharing);
		Ok(self)
	}

	/// Resolves an input by returning a memoized outcome, joining a run
	/// in progress, or starting a run. Each run executes as its
	/// own Tokio task in the tracing span of the call that started it.
	/// A caller can join a run only while its validation covers the run and
	/// every pending nested task. An observed source deadline prevents new
	/// joins until the result can be checked against the source clock.
	/// Callers that already joined continue to share the outcome.
	///
	/// Dropping the returned future ends this caller's part in the run, and
	/// the run stops when its last caller leaves. An interrupted call preserves
	/// the earliest source deadline observed by the run and its nested tasks
	/// as a retry hint without certifying the caller's result.
	///
	/// # Panics
	/// When the body panics, every caller still waiting on the run unwinds.
	/// One caller receives the original panic payload and the others receive
	/// [`SharedTaskPanic`]. Propagation does not invoke the panic hook again.
	/// The run is never cached or retried automatically. A new call can
	/// start another run even if the prior one performed effects before it
	/// panicked.
	pub async fn run(&self, ctx: &TaskCtx<State>, input: Input) -> Result<Arc<Output>, Failure> {
		let mut pending = ctx.reads().pending();
		let observation = ObservationGuard::new(
			&ctx.state.runtime.events,
			self.info(),
			ObservationKind::Call,
		);
		let Some(_active_call) = ctx.state.runtime.admit_call() else {
			if let Some(observation) = observation {
				observation.finish(ObservedOutcome::AtCapacity);
			}
			return Err(Error::AtCapacity);
		};
		// Keep the caller's input alive until both cache locks have been released.
		let input = SharedInput {
			scope: ctx.state.sharing.clone(),
			input,
		};
		let span = Span::current();
		let outcome = match &ctx.role {
			CtxRole::Root | CtxRole::Isolated => {
				self.select_local_run(ctx, &input, &span)
					.await
					.into_outcome(self.location, &mut pending)
					.await
			}
			CtxRole::Run(run) => {
				let selection = tokio::select! {
					biased;
					() = run.cancel.cancelled() => {
						if let Some(observation) = observation {
							observation.finish(ObservedOutcome::Cancelled);
						}
						return Err(Error::Cancelled);
					}
					selection = self.select_local_run(ctx, &input, &span) => selection,
				};
				// Polling the selection first starts a new run before cancellation is
				// observed, so the run's cleanup guard always exists.
				tokio::select! {
					biased;
					outcome = selection.into_outcome(self.location, &mut pending) => outcome,
					() = run.cancel.cancelled() => {
						if let Some(observation) = observation {
							observation.finish(ObservedOutcome::Cancelled);
						}
						return Err(Error::Cancelled);
					}
				}
			}
		};
		match outcome {
			RunOutcome::Settled(outcome, reads) => {
				if let Some(reads) = &reads {
					ctx.reads().inherit(reads);
				}
				if matches!(&ctx.role, CtxRole::Run(run) if run.cancel.is_cancelled()) {
					if let Some(observation) = observation {
						observation.finish(ObservedOutcome::Cancelled);
					}
					return Err(Error::Cancelled);
				}
				if reads.is_some() {
					pending.complete();
				}
				if let Some(observation) = observation {
					observation.finish(classify_outcome(&outcome));
				}
				outcome
			}
			RunOutcome::Panicked(panic) => {
				if let Some(observation) = observation {
					observation.finish(ObservedOutcome::Panicked);
				}
				panic.resume_for(self.info())
			}
		}
	}

	/// Returns process-local identity and source metadata for telemetry filtering.
	pub fn info(&self) -> TaskInfo {
		TaskInfo {
			id: self.identity.id,
			location: self.location,
		}
	}

	async fn prepare_access(
		&self,
		ctx: &TaskCtx<State>,
		input: &Input,
		cache: &LocalCache<Input, Output, Failure>,
	) -> Option<Access> {
		let freshness = match ctx.plan_access(self.freshness) {
			AccessPlan::Ready(access) => return Some(access),
			AccessPlan::Check(freshness) => freshness,
		};
		let runtime = &ctx.state.runtime;
		let mut check = std::pin::pin!(runtime.coherence.prepare_access(freshness));
		if self.sharing.is_some() {
			tokio::select! {
				biased;
				() = runtime.cancel.cancelled() => {}
				access = &mut check => return Some(access),
			}
			// Only a current local outcome can survive shutdown. Keep any
			// validation that can cover it, then recheck under the lock.
			if !matches!(
				lock(cache).entries.get(input),
				Some(LocalEntry::Done { reads, .. }) if runtime.coherence.can_validate(reads, freshness)
			) {
				return None;
			}
		}
		Some(check.await)
	}

	async fn select_local_run(
		&self,
		ctx: &TaskCtx<State>,
		shared_input: &SharedInput<Input>,
		span: &Span,
	) -> RunSelection<Output, Failure> {
		let input = &shared_input.input;
		let runtime = &ctx.state.runtime;
		let caller = ctx.role.run_id();
		let cache = ctx
			.state
			.caches
			.get_or_create::<LocalCache<Input, Output, Failure>>(&self.identity);
		let Some(access) = self.prepare_access(ctx, input, &cache).await else {
			return RunSelection::Cancelled;
		};
		// Application destructors may reenter this task. Release both locks first.
		let mut removed_shared = Vec::new();
		let removed_local;
		let mut local = lock(&cache);
		let shared_closed = self.sharing.is_some() && runtime.shared_execution_is_closed();
		if !shared_closed
			&& let Some(caller) = caller
			&& local.isolated.iter().any(|(&run_id, active)| {
				&active.input == input
					&& runtime.has_wait_path(WaitPath {
						from: run_id,
						to: caller,
					})
			}) {
			emit(&runtime.events, self.info(), TaskEventKind::CycleRejected);
			return RunSelection::Cycle(None);
		}
		let entry = local.entries.get(input);
		let mut isolated = matches!(access, Access::Bypass);
		if let Some(LocalEntry::Done { outcome, reads, .. }) = entry
			&& runtime.coherence.is_current(reads)
		{
			if access.covers(reads.freshness(), &runtime.coherence) {
				emit(&runtime.events, self.info(), TaskEventKind::MemoizedHit);
				return RunSelection::Outcome(outcome.clone(), reads.clone());
			}
			isolated = true;
		}
		if shared_closed {
			return RunSelection::Cancelled;
		}
		if let Some(LocalEntry::Running(entry)) = entry {
			match join_run(entry, runtime, caller, access) {
				Join::Selected(selection) => {
					emit(
						&runtime.events,
						self.info(),
						if matches!(selection, RunSelection::Cycle(_)) {
							TaskEventKind::CycleRejected
						} else {
							TaskEventKind::ContextRunJoined
						},
					);
					return selection;
				}
				Join::Unavailable => isolated = true,
				Join::Stale => {}
			}
		}
		let (run_id, wait) = runtime.new_run(caller);
		let request_only = matches!(shared_input.scope, ScopeSharing::RequestOnly);
		let shared = if let Some(sharing) = self.sharing.filter(|_| !request_only) {
			if isolated {
				None
			} else {
				self.select_shared(
					SharedCall {
						ctx,
						input: shared_input,
						span,
						access,
						run_id,
						sharing,
					},
					&mut removed_shared,
				)
			}
		} else {
			None
		};
		// Publish a local registration only after selecting the actual body.
		// Every joiner must observe changes to that body's live collector.
		let (reads, body) = match shared {
			Some(RunSelection::Outcome(outcome, reads)) => {
				// Replacing a stale outcome uses the slot that it already occupies.
				if let Some(LocalEntry::Done {
					outcome: previous_outcome,
					reads: previous_reads,
					..
				}) = local.entries.get_mut(input)
				{
					*previous_reads = reads.clone();
					let discarded = std::mem::replace(previous_outcome, outcome.clone());
					drop(local);
					drop(discarded);
				} else {
					removed_local = local.entries.remove_entry(input);
					if let Some(slot) = ctx.state.memoization.reserve() {
						local.entries.insert(
							input.clone(),
							LocalEntry::Done {
								outcome: outcome.clone(),
								reads: reads.clone(),
								_slot: slot,
							},
						);
					}
					drop(local);
					drop(removed_local);
				}
				return RunSelection::Outcome(outcome, reads);
			}
			Some(selection @ (RunSelection::Cycle(_) | RunSelection::Cancelled)) => {
				return selection;
			}
			Some(RunSelection::Wait { reads, run, wait }) => (reads, await_run(run, wait).boxed()),
			None => {
				isolated |= self.sharing.is_some() && !request_only;
				let reads = self.collect_reads(runtime, input, access);
				let body = spawn_body(
					BodyRun {
						task: self.info(),
						sharing: self.sharing,
						body_fn: Arc::clone(&self.body_fn),
						ctx: RunCtx {
							reads: reads.clone(),
							state: Arc::clone(&ctx.state),
							run: RunRole {
								access,
								run_id,
								cancel: if self.sharing.is_some() {
									runtime.cancel.child_token()
								} else {
									CancellationToken::new()
								},
							},
						},
						input: input.clone(),
						span: span.clone(),
					},
					|_| {},
				)
				.boxed();
				(reads, body)
			}
		};
		let registration = if isolated {
			LocalRegistration::Isolated
		} else {
			LocalRegistration::Memoize(input.clone())
		};
		let run = run_local(
			Arc::clone(&cache),
			ctx.state.memoization.clone(),
			run_id,
			registration,
			body,
		)
		.boxed();
		let (entry, selection) = start_run(run_id, wait, run, reads);
		if isolated {
			local.isolated.insert(
				run_id,
				IsolatedRun {
					input: input.clone(),
					reads: entry.reads,
				},
			);
		} else {
			removed_local = local.entries.remove_entry(input);
			local
				.entries
				.insert(input.clone(), LocalEntry::Running(entry));
			drop(local);
			drop(removed_local);
		}
		selection
	}

	fn collect_reads(
		&self,
		runtime: &RuntimeState,
		input: &Input,
		access: Access,
	) -> ReadCollector {
		let reads = runtime.coherence.collect();
		reads.start_task(
			runtime.task_input(&self.identity, input),
			access,
			self.freshness,
		);
		reads
	}

	fn select_shared(
		&self,
		call: SharedCall<'_, State, Input>,
		removed: &mut Vec<super::shared_cache::Removed<SharedInput<Input>, Output>>,
	) -> Option<RunSelection<Output, Failure>> {
		let runtime = &call.ctx.state.runtime;
		let input = call.input;
		let Some(cache) = runtime
			.shared_caches
			.get_or_create::<Mutex<RuntimeCache<Input, Output, Failure>>>(&self.identity)
		else {
			return Some(RunSelection::Cancelled);
		};
		let mut shared = lock(&cache);
		if runtime.shared_execution_is_closed() {
			return Some(RunSelection::Cancelled);
		}
		if matches!(call.sharing, TaskSharing::RetainResults { .. }) {
			let lookup = shared.get_retained(
				input,
				Instant::now(),
				call.access,
				&runtime.coherence,
				removed,
			);
			if lookup.expired_count > 0 {
				emit(
					&runtime.events,
					self.info(),
					TaskEventKind::ResultsExpired {
						count: lookup.expired_count,
					},
				);
			}
			if let Some(hit) = lookup.hit {
				emit(&runtime.events, self.info(), TaskEventKind::RetainedHit);
				return Some(RunSelection::Outcome(Ok(hit.value), hit.reads));
			}
			if shared.has_retained(input) {
				return None;
			}
		}
		if let Some(entry) = shared.running(input) {
			match join_run(entry, runtime, Some(call.run_id), call.access) {
				Join::Selected(selection) => {
					emit(
						&runtime.events,
						self.info(),
						if matches!(selection, RunSelection::Cycle(_)) {
							TaskEventKind::CycleRejected
						} else {
							TaskEventKind::RuntimeRunJoined
						},
					);
					return Some(selection);
				}
				Join::Unavailable => return None,
				Join::Stale => {}
			}
		}
		let (run_id, wait) = runtime.new_run(Some(call.run_id));
		let reads = self.collect_reads(runtime, &input.input, call.access);
		let future = run_shared(SharedRun {
			task: self.info(),
			cache: Arc::clone(&cache),
			ctx: RunCtx {
				reads: reads.clone(),
				state: CtxState::independent(
					runtime,
					&call.ctx.state.app_state,
					input.scope.clone(),
				),
				run: RunRole {
					access: call.access,
					run_id,
					cancel: runtime.cancel.child_token(),
				},
			},
			run_id,
			body_fn: Arc::clone(&self.body_fn),
			sharing: call.sharing,
			input: input.clone(),
			span: call.span.clone(),
		})
		.boxed();
		let (entry, selection) = start_run(run_id, wait, future, reads);
		removed.extend(shared.remove(input));
		shared.start_run(input.clone(), entry);
		Some(selection)
	}

	/// Invalidate this input and all derived results in every scope and binding
	/// of this runtime. An existing run can finish for its callers, but no
	/// subsequent lookup can reuse it. Other scopes drop stale entries lazily.
	pub fn invalidate(&self, ctx: &TaskScope<State>, input: &Input) {
		let runtime = &ctx.state.runtime;
		let key = runtime.task_input(&self.identity, input);
		self.invalidate_entries(ctx, |local, shared| {
			runtime.coherence.invalidate_task_input(key);
			(
				local.entries.remove_entry(input),
				local
					.isolated
					.extract_if(|_, active| &active.input == input)
					.collect::<Vec<_>>(),
				shared.map(|cache| {
					let mut removed = Vec::new();
					cache.remove_where(|key| &key.input == input, None, &mut removed);
					removed
				}),
			)
		});
	}

	/// Removes entries for which `predicate_fn` returns true. A run in
	/// progress may still finish for its callers, but it cannot store its
	/// result afterward. Derived results can outlive the child inputs needed
	/// to evaluate the predicate, so this invalidates every result derived
	/// from this task. Unselected entries in this scope and in shared
	/// storage stay available. Other scopes must recheck their local entries.
	/// An entry that the predicate could not inspect becomes stale.
	///
	/// The predicate runs once per distinct input under this task's cache
	/// locks. It must be cheap and must not call this task.
	pub fn invalidate_where(
		&self,
		ctx: &TaskScope<State>,
		mut predicate_fn: impl FnMut(&Input) -> bool,
	) {
		let runtime = &ctx.state.runtime;
		let mut selections = HashMap::new();
		let mut removed_shared = Vec::new();
		let mut removed_local = Vec::new();
		let mut removed_isolated = Vec::new();
		self.invalidate_entries(ctx, move |local, shared| {
			let invalidation = runtime
				.coherence
				.invalidate_task(runtime.task_key(&self.identity));
			let mut select_once = |input: &Input| {
				if let Some(&selected) = selections.get(input) {
					return selected;
				}
				let selected = predicate_fn(input);
				selections.insert(input.clone(), selected);
				selected
			};
			if let Some(shared) = shared {
				shared.remove_where(
					|key| select_once(&key.input),
					Some(invalidation),
					&mut removed_shared,
				);
			}
			removed_isolated.extend(local.isolated.extract_if(|_, active| {
				let selected = select_once(&active.input);
				if !selected {
					active.reads.preserve_origin(invalidation);
				}
				selected
			}));
			// Local keys are unique and visited last, so local-only inputs
			// need no copy in the selection map.
			removed_local.extend(local.entries.extract_if(|input, entry| {
				let selected = selections
					.get(input)
					.copied()
					.unwrap_or_else(|| predicate_fn(input));
				if !selected {
					match entry {
						LocalEntry::Done { reads, .. } => reads.preserve_origin(invalidation),
						LocalEntry::Running(running) => running.reads.preserve_origin(invalidation),
					}
				}
				selected
			}));
		});
	}

	/// Removes every input's entries for this task in the context and in the
	/// runtime.
	pub fn invalidate_all(&self, ctx: &TaskScope<State>) {
		let runtime = &ctx.state.runtime;
		self.invalidate_entries(ctx, |local, shared| {
			runtime
				.coherence
				.invalidate_task(runtime.task_key(&self.identity));
			(std::mem::take(local), shared.map(std::mem::take))
		});
	}

	// Selection and invalidation both lock the context before the runtime.
	// Neither a hit on a removed entry nor publication of a replacement can
	// intervene between the revision change and the cache edits.
	fn invalidate_entries<Removed>(
		&self,
		ctx: &TaskScope<State>,
		mut invalidate_fn: impl FnMut(
			&mut LocalEntries<Input, Output, Failure>,
			Option<&mut RuntimeCache<Input, Output, Failure>>,
		) -> Removed,
	) {
		let runtime = &ctx.state.runtime;
		let local = ctx
			.state
			.caches
			.get_or_create::<LocalCache<Input, Output, Failure>>(&self.identity);
		let shared = self.sharing.and_then(|_| {
			runtime
				.shared_caches
				.get_or_create::<Mutex<RuntimeCache<Input, Output, Failure>>>(&self.identity)
		});
		let removed = {
			let mut local = lock(&local);
			let mut shared = shared.as_ref().map(|cache| lock(cache));
			invalidate_fn(&mut local, shared.as_deref_mut())
		};
		// The predicate operation accumulates removed entries in its captures.
		// Keep the closure outside the locks even if a predicate unwinds.
		drop(invalidate_fn);
		drop(removed);
		emit(&runtime.events, self.info(), TaskEventKind::Invalidated);
	}
}

type Outcome<Output, Failure> = Result<Arc<Output>, Failure>;
type Run<Output, Failure> = Shared<BoxFuture<'static, RunOutcome<Output, Failure>>>;

/// How a run ended, as observed by every caller waiting on it.
enum RunOutcome<Output, Failure> {
	Settled(Outcome<Output, Failure>, Option<ReadSet>),
	Panicked(Arc<PanicPayload>),
}

impl<Output, Failure> Clone for RunOutcome<Output, Failure> {
	fn clone(&self) -> Self {
		match self {
			Self::Settled(outcome, reads) => Self::Settled(outcome.clone(), reads.clone()),
			Self::Panicked(panic) => Self::Panicked(Arc::clone(panic)),
		}
	}
}

/// Rust panic payloads need not be cloneable. Only one waiter can take the original.
struct PanicPayload(Mutex<PanicPayloadState>);

enum PanicPayloadState {
	Available(Box<dyn Any + Send>),
	Claimed,
}

impl PanicPayload {
	fn new(payload: Box<dyn Any + Send>) -> Arc<Self> {
		Arc::new(Self(Mutex::new(PanicPayloadState::Available(payload))))
	}

	fn resume_for(&self, task: TaskInfo) -> ! {
		let payload = std::mem::replace(&mut *lock(&self.0), PanicPayloadState::Claimed);
		std::panic::resume_unwind(match payload {
			PanicPayloadState::Available(original) => original,
			PanicPayloadState::Claimed => Box::new(SharedTaskPanic { task }),
		})
	}
}

type LocalCache<Input, Output, Failure> = Mutex<LocalEntries<Input, Output, Failure>>;

struct LocalEntries<Input, Output, Failure> {
	entries: HashMap<Input, LocalEntry<Output, Failure>>,
	// Calls that cannot reuse or replace an entry still participate in
	// cycle detection until they settle or their input is invalidated.
	isolated: HashMap<RunId, IsolatedRun<Input>>,
}

struct IsolatedRun<Input> {
	input: Input,
	reads: ReadCollector,
}

impl<Input, Output, Failure> Default for LocalEntries<Input, Output, Failure> {
	fn default() -> Self {
		Self {
			entries: HashMap::new(),
			isolated: HashMap::new(),
		}
	}
}

enum LocalEntry<Output, Failure> {
	Running(RunningEntry<Output, Failure>),
	Done {
		outcome: Outcome<Output, Failure>,
		reads: ReadSet,
		_slot: MemoizedSlot,
	},
}

/// A cache's weak registration for a run. Shared future ownership determines
/// whether a caller can join it; an expired registration requires replacement.
pub(super) struct RunningEntry<Output, Failure> {
	pub(super) run_id: RunId,
	pub(super) reads: ReadCollector,
	run: WeakShared<BoxFuture<'static, RunOutcome<Output, Failure>>>,
}

impl<Input: Clone + Eq + Hash, Output, Failure> Default for SharedCache<Input, Output, Failure> {
	fn default() -> Self {
		Self::new()
	}
}

impl<Input: Clone + Eq + Hash, Output, Failure> ClearCache
	for Mutex<SharedCache<Input, Output, Failure>>
{
	fn clear(&self) {
		let removed = std::mem::take(&mut *lock(self));
		drop(removed);
	}
}

enum RunSelection<Output, Failure> {
	Outcome(Outcome<Output, Failure>, ReadSet),
	Wait {
		run: Run<Output, Failure>,
		wait: Option<WaitGuard>,
		reads: ReadCollector,
	},
	Cycle(Option<Run<Output, Failure>>),
	Cancelled,
}

impl<Output, Failure> RunSelection<Output, Failure> {
	async fn into_outcome(
		self,
		task_location: &'static Location<'static>,
		pending: &mut PendingRead,
	) -> RunOutcome<Output, Failure> {
		match self {
			Self::Outcome(outcome, reads) => RunOutcome::Settled(outcome, Some(reads)),
			Self::Cancelled => RunOutcome::Settled(Err(Error::Cancelled), None),
			Self::Wait { run, wait, reads } => {
				pending.track_task(reads);
				await_run(run, wait).await
			}
			Self::Cycle(run) => {
				drop(run);
				RunOutcome::Settled(Err(Error::Cycle { task_location }), None)
			}
		}
	}
}

async fn await_run<Output, Failure>(
	run: Run<Output, Failure>,
	wait: Option<WaitGuard>,
) -> RunOutcome<Output, Failure> {
	let outcome = run.await;
	drop(wait);
	outcome
}

enum Join<Output, Failure> {
	Selected(RunSelection<Output, Failure>),
	Unavailable,
	Stale,
}

fn join_run<Output, Failure>(
	entry: &RunningEntry<Output, Failure>,
	runtime: &Arc<RuntimeState>,
	caller: Option<RunId>,
	access: Access,
) -> Join<Output, Failure> {
	// Do not upgrade the weak reference until the caller owns a wait or
	// must report a cycle. The last strong reference runs cache cleanup.
	let wait = runtime.start_wait(caller, entry.run_id);
	if wait.is_ok() {
		match entry.reads.joinability(access) {
			Reuse::Current => {}
			Reuse::Unavailable => return Join::Unavailable,
			Reuse::Stale => return Join::Stale,
		}
	}
	let Some(run) = entry.run.upgrade() else {
		return Join::Stale;
	};
	Join::Selected(match wait {
		Ok(wait) => RunSelection::Wait {
			run,
			wait,
			reads: entry.reads.clone(),
		},
		Err(()) => RunSelection::Cycle(Some(run)),
	})
}

fn start_run<Output, Failure>(
	run_id: RunId,
	wait: Option<WaitGuard>,
	future: BoxFuture<'static, RunOutcome<Output, Failure>>,
	reads: ReadCollector,
) -> (RunningEntry<Output, Failure>, RunSelection<Output, Failure>) {
	let run = future.shared();
	let entry = RunningEntry {
		reads: reads.clone(),
		run_id,
		run: run.downgrade().expect("an unpolled run has not completed"),
	};
	(entry, RunSelection::Wait { run, wait, reads })
}

enum LocalRegistration<Input> {
	Memoize(Input),
	Isolated,
}

async fn run_local<Input: Eq + Hash, Output, Failure>(
	cache: Arc<LocalCache<Input, Output, Failure>>,
	memoization: Arc<MemoizationBudget>,
	run_id: RunId,
	registration: LocalRegistration<Input>,
	body: BoxFuture<'static, RunOutcome<Output, Failure>>,
) -> RunOutcome<Output, Failure> {
	let guard = LocalRunGuard {
		cache,
		run_id,
		registration,
	};
	let outcome = body.await;
	if let LocalRegistration::Memoize(input) = &guard.registration
		&& let RunOutcome::Settled(settled, Some(reads)) = &outcome
		&& !matches!(
			settled,
			Err(Error::Cancelled | Error::AtCapacity | Error::Cycle { .. })
		) {
		let mut local = lock(&guard.cache);
		if let Some(entry) = local.entries.get_mut(input)
			&& matches!(entry, LocalEntry::Running(current) if current.run_id == run_id)
			&& let Some(slot) = memoization.reserve()
		{
			*entry = LocalEntry::Done {
				outcome: settled.clone(),
				reads: reads.clone(),
				_slot: slot,
			};
		}
	}
	outcome
}

#[derive(Clone, Eq, PartialEq, Hash)]
struct SharedInput<Input> {
	scope: ScopeSharing,
	input: Input,
}

type RuntimeCache<Input, Output, Failure> = SharedCache<SharedInput<Input>, Output, Failure>;

struct SharedCall<'a, State, Input> {
	ctx: &'a TaskCtx<State>,
	input: &'a SharedInput<Input>,
	span: &'a Span,
	run_id: RunId,
	access: Access,
	sharing: TaskSharing,
}

struct SharedRun<State, Input: Eq + Hash, Output, Failure> {
	task: TaskInfo,
	cache: Arc<Mutex<RuntimeCache<Input, Output, Failure>>>,
	ctx: RunCtx<State>,
	run_id: RunId,
	body_fn: TaskBody<State, Input, Output, Failure>,
	sharing: TaskSharing,
	input: SharedInput<Input>,
	span: Span,
}

async fn run_shared<State, Input, Output, Failure>(
	run: SharedRun<State, Input, Output, Failure>,
) -> RunOutcome<Output, Failure>
where
	State: Send + Sync + 'static,
	Input: Clone + Eq + Hash + Send + Sync + 'static,
	Output: Send + Sync + 'static,
	Failure: Send + Sync + 'static,
{
	let registration = SharedRunGuard {
		cache: run.cache,
		input: run.input,
		run_id: run.run_id,
	};
	let runtime = Arc::clone(&run.ctx.state.runtime);
	spawn_body(
		BodyRun {
			task: run.task,
			sharing: Some(run.sharing),
			body_fn: run.body_fn,
			ctx: run.ctx,
			input: registration.input.input.clone(),
			span: run.span,
		},
		move |outcome| {
			// The body can finish while every waiter is suspended. End sharing
			// or publish the retained result before another scope can join it.
			if let (
				TaskSharing::RetainResults { result_limit, .. },
				RunOutcome::Settled(Ok(value), Some(reads)),
			) = (run.sharing, outcome)
			{
				let mut removed = Vec::new();
				let mut cache = lock(&registration.cache);
				let now = Instant::now();
				if !runtime.shared_execution_is_closed()
					&& runtime.coherence.is_current(reads)
					&& let Some(counts) = cache.retain_result(
						registration.run_id,
						RetainedResultInsertion {
							input: &registration.input,
							value: Arc::clone(value),
							now,
							reads: reads.clone(),
							limit: result_limit,
						},
						&mut removed,
					) {
					if counts.expired_count > 0 {
						emit(
							&runtime.events,
							run.task,
							TaskEventKind::ResultsExpired {
								count: counts.expired_count,
							},
						);
					}
					emit(&runtime.events, run.task, TaskEventKind::ResultRetained);
					if counts.evicted_count > 0 {
						emit(
							&runtime.events,
							run.task,
							TaskEventKind::ResultsEvicted {
								count: counts.evicted_count,
							},
						);
					}
				}
			}
		},
	)
	.await
}

/// One execution of a body: its context, its input, and the tracing span of
/// the call that started the run.
struct BodyRun<State, Input, Output, Failure> {
	task: TaskInfo,
	sharing: Option<TaskSharing>,
	body_fn: TaskBody<State, Input, Output, Failure>,
	ctx: RunCtx<State>,
	input: Input,
	span: Span,
}

/// Runs the body as its own Tokio task so that independent runs can execute
/// on separate threads.
async fn spawn_body<State, Input, Output, Failure>(
	run: BodyRun<State, Input, Output, Failure>,
	finish_fn: impl FnOnce(&RunOutcome<Output, Failure>) + Send + 'static,
) -> RunOutcome<Output, Failure>
where
	State: Send + Sync + 'static,
	Input: Send + 'static,
	Output: Send + Sync + 'static,
	Failure: Send + Sync + 'static,
{
	let shared_runtime = run.sharing.map(|_| Arc::clone(&run.ctx.state.runtime));
	let cancel_on_abort = run.ctx.run.cancel.clone();
	let reads = run.ctx.reads.clone();
	let span = run.span.clone();
	let owned = BodyExecution {
		state: BodyExecutionState::Running {
			join: tokio::spawn(
				async move {
					let outcome = execute_body(run).await;
					finish_fn(&outcome);
					outcome
				}
				.instrument(span),
			),
			cancel: cancel_on_abort,
		},
	};
	// Shutdown can occur after the body finishes but before its first
	// waiter joins it, even when validation forced an isolated execution.
	// Catch a panic dropping the discarded result here so that every
	// waiter receives the panic and the shared future is never poisoned.
	let panic = match owned.join().await {
		Ok(outcome @ RunOutcome::Settled(..))
			if shared_runtime.is_some_and(|runtime| runtime.shared_execution_is_closed()) =>
		{
			match std::panic::catch_unwind(AssertUnwindSafe(|| drop(outcome))) {
				Ok(()) => return RunOutcome::Settled(Err(Error::Cancelled), None),
				Err(payload) => payload,
			}
		}
		Ok(outcome) => return outcome,
		Err(error) if error.is_panic() => error.into_panic(),
		Err(_) => return RunOutcome::Settled(Err(Error::Cancelled), None),
	};
	reads.unprovable();
	RunOutcome::Panicked(PanicPayload::new(panic))
}

/// A cancelled body can panic in its destructor outside the guarded poll,
/// even after the last caller has left and no one will join the Tokio task.
struct RevokeReadsOnPanic<'a> {
	reads: &'a ReadCollector,
}

impl Drop for RevokeReadsOnPanic<'_> {
	fn drop(&mut self) {
		if std::thread::panicking() {
			self.reads.unprovable();
		}
	}
}

async fn execute_body<State, Input, Output, Failure>(
	run: BodyRun<State, Input, Output, Failure>,
) -> RunOutcome<Output, Failure>
where
	State: Send + Sync + 'static,
	Input: Send + 'static,
	Output: Send + Sync + 'static,
	Failure: Send + Sync + 'static,
{
	if run.ctx.run.cancel.is_cancelled() {
		return RunOutcome::Settled(Err(Error::Cancelled), None);
	}
	let observation = ObservationGuard::new(
		&run.ctx.state.runtime.events,
		run.task,
		ObservationKind::Execution {
			run_id: run.ctx.run.run_id.0,
		},
	);
	let BodyRun {
		body_fn,
		sharing,
		ctx,
		input,
		..
	} = run;
	let cancel = ctx.run.cancel.clone();
	let reads = ctx.reads.clone();
	let _revoke_on_panic = RevokeReadsOnPanic { reads: &reads };
	let ctx = ctx.into_task_ctx();
	// The body's state is discarded after a panic, and the run's caches use
	// poison-tolerant locks, so observing the unwind cannot expose broken state.
	// The body function is called inside the guarded future, so a panic before
	// it returns its future is captured as well.
	let outcome = tokio::select! {
		biased;
		() = cancel.cancelled() => return RunOutcome::Settled(Err(Error::Cancelled), None),
		outcome = AssertUnwindSafe(async move { body_fn(ctx, input).await }).catch_unwind() => outcome,
	};
	let outcome = match outcome {
		Err(payload) => {
			reads.unprovable();
			RunOutcome::Panicked(PanicPayload::new(payload))
		}
		Ok(discarded) if cancel.is_cancelled() => {
			// A destructor can panic. Dispose of the result before reporting cancellation.
			drop(discarded);
			RunOutcome::Settled(Err(Error::Cancelled), None)
		}
		Ok(outcome) => {
			// A local waiter can still join through the live collector before
			// the first waiter stores the outcome. Apply the same deadline to
			// the collector and to every parent that inherits its proof.
			if outcome.is_ok()
				&& let Some(TaskSharing::RetainResults {
					ttl: RetentionTtl::ExpiresAfter(ttl),
					..
				}) = sharing
				&& let Some(deadline) = Instant::now().checked_add(ttl)
			{
				reads.expire_at(deadline);
			}
			let proof = match &outcome {
				Err(Error::AtCapacity | Error::Cancelled | Error::Cycle { .. }) => None,
				_ => reads.snapshot(),
			};
			if proof.is_none() {
				reads.unprovable();
			}
			RunOutcome::Settled(outcome.map(Arc::new), proof)
		}
	};
	if let Some(observation) = observation {
		observation.finish(match &outcome {
			RunOutcome::Panicked(_) => ObservedOutcome::Panicked,
			RunOutcome::Settled(result, _) => classify_outcome(result),
		});
	}
	outcome
}

struct BodyExecution<Output> {
	state: BodyExecutionState<Output>,
}

enum BodyExecutionState<Output> {
	Running {
		join: JoinHandle<Output>,
		cancel: CancellationToken,
	},
	Joined,
}

impl<Output> BodyExecution<Output> {
	async fn join(mut self) -> std::result::Result<Output, tokio::task::JoinError> {
		let BodyExecutionState::Running { join, .. } = &mut self.state else {
			unreachable!("a task body is joined once");
		};
		let joined = join.await;
		self.state = BodyExecutionState::Joined;
		joined
	}
}

impl<Output> Drop for BodyExecution<Output> {
	fn drop(&mut self) {
		if let BodyExecutionState::Running { join, cancel } = &self.state {
			cancel.cancel();
			join.abort();
		}
	}
}

struct LocalRunGuard<Input: Eq + Hash, Output, Failure> {
	cache: Arc<LocalCache<Input, Output, Failure>>,
	run_id: RunId,
	registration: LocalRegistration<Input>,
}

impl<Input: Eq + Hash, Output, Failure> Drop for LocalRunGuard<Input, Output, Failure> {
	fn drop(&mut self) {
		let mut local = lock(&self.cache);
		match &self.registration {
			LocalRegistration::Isolated => {
				let removed = local.isolated.remove(&self.run_id);
				drop(local);
				drop(removed);
			}
			LocalRegistration::Memoize(input) => {
				if matches!(
					local.entries.get(input),
					Some(LocalEntry::Running(entry)) if entry.run_id == self.run_id
				) {
					let removed = local.entries.remove_entry(input);
					drop(local);
					drop(removed);
				}
			}
		}
	}
}

struct SharedRunGuard<Input: Clone + Eq + Hash, Output, Failure> {
	cache: Arc<Mutex<SharedCache<Input, Output, Failure>>>,
	input: Input,
	run_id: RunId,
}

impl<Input: Clone + Eq + Hash, Output, Failure> Drop for SharedRunGuard<Input, Output, Failure> {
	fn drop(&mut self) {
		let removed = lock(&self.cache).remove_running(&self.input, self.run_id);
		drop(removed);
	}
}

fn classify_outcome<T, E>(outcome: &Result<T, E>) -> ObservedOutcome {
	match outcome {
		Ok(_) => ObservedOutcome::Succeeded,
		Err(Error::Failed(_)) => ObservedOutcome::Failed,
		Err(Error::Cancelled) => ObservedOutcome::Cancelled,
		Err(Error::AtCapacity) => ObservedOutcome::AtCapacity,
		Err(Error::Cycle { .. }) => ObservedOutcome::Cycle,
	}
}
