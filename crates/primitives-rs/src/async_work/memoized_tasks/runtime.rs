use crate::coherence::{
	Access, AccessPlan, Coherence, Freshness, ReadCollector, RuntimeTask, TaskInput, WriteCollector,
};
use crate::secret_bytes::SecretBytes;
use std::hash::{BuildHasher, Hash, Hasher, RandomState};
use std::ops::Deref;

use super::observation::{
	EventSender, ObservationOptions, ObservationOptionsError, TaskEvent, TaskEventKind,
};
use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use tokio::sync::broadcast;

use tokio_util::sync::CancellationToken;

/// Runtime resource limits. The default admits 4096 concurrent calls across
/// the runtime and memoizes up to 256 outcomes per scope. Size these counts
/// for the application's concurrency, dependency depth and result sizes.
#[derive(Clone, Copy, Debug)]
pub struct TaskLimits {
	/// Count every active call, including nested calls and waiters. Admission
	/// fails immediately at capacity because a parent may need a child to finish.
	pub pending_calls: NonZeroUsize,
	/// When a scope fills up, new results still reach their callers. The
	/// scope skips memoizing them until an entry is released.
	pub memoized_outcomes: NonZeroUsize,
}

impl Default for TaskLimits {
	fn default() -> Self {
		Self {
			pending_calls: NonZeroUsize::new(4096).unwrap(),
			memoized_outcomes: NonZeroUsize::new(256).unwrap(),
		}
	}
}

struct Admission {
	limits: TaskLimits,
	active: usize,
}

pub(super) struct ActiveCall<'a>(&'a Mutex<Admission>);

impl Drop for ActiveCall<'_> {
	fn drop(&mut self) {
		lock(self.0).active -= 1;
	}
}

pub(super) struct MemoizationBudget {
	remaining: Mutex<usize>,
}

impl MemoizationBudget {
	fn new(limit: NonZeroUsize) -> Arc<Self> {
		Arc::new(Self {
			remaining: Mutex::new(limit.get()),
		})
	}

	pub(super) fn reserve(self: &Arc<Self>) -> Option<MemoizedSlot> {
		let mut remaining = lock(&self.remaining);
		*remaining = remaining.checked_sub(1)?;
		Some(MemoizedSlot(self.clone()))
	}
}

pub(super) struct MemoizedSlot(Arc<MemoizationBudget>);

impl Drop for MemoizedSlot {
	fn drop(&mut self) {
		*lock(&self.0.remaining) += 1;
	}
}

/// Owner of the sharing lifetime for a group of task contexts, and holder of
/// the application state that task bodies read.
///
/// Clones share ownership. Contexts keep the runtime's shared work without
/// owning it, so dropping the last clone closes the runtime even while
/// contexts still exist.
pub struct TaskRuntime<State> {
	owner: Arc<RuntimeOwner<State>>,
}

impl<State> Clone for TaskRuntime<State> {
	fn clone(&self) -> Self {
		Self {
			owner: Arc::clone(&self.owner),
		}
	}
}

static NEXT_RUNTIME_ID: AtomicU64 = AtomicU64::new(1);

impl<State> TaskRuntime<State> {
	/// Creates a runtime that owns or shares the application state.
	/// Implement [`TrackedState`] to expose a reader to task bodies.
	///
	/// The runtime uses Tokio's clock to expire retained results, so a test
	/// can pause and advance time with `tokio::time`.
	pub fn new(state: impl Into<Arc<State>>) -> Self {
		Self::new_with_coherence(state, Coherence::new())
	}

	/// Attach a source of dependency invalidations. With an external provider,
	/// unconfigured top-level reads validate against the database. Local-only
	/// sources use process-local freshness. Nested reads inherit their caller's
	/// validation boundary and may request stronger guarantees.
	pub fn new_with_coherence(state: impl Into<Arc<State>>, coherence: Coherence) -> Self {
		Self::create(state.into(), None, coherence)
	}

	/// The dependency source shared by all contexts of this runtime.
	pub fn coherence(&self) -> &Coherence {
		&self.owner.state.coherence
	}

	/// Creates a runtime with bounded passive telemetry. No subscriber callback
	/// runs inside task execution. Subscribe before starting work to receive it.
	pub fn new_with_observation(
		state: impl Into<Arc<State>>,
		options: ObservationOptions,
	) -> Result<Self, ObservationOptionsError> {
		Self::new_with_coherence_and_observation(state, Coherence::new(), options)
	}

	/// Attach both a dependency source and a bounded observation channel.
	pub fn new_with_coherence_and_observation(
		state: impl Into<Arc<State>>,
		coherence: Coherence,
		options: ObservationOptions,
	) -> Result<Self, ObservationOptionsError> {
		let capacity = options.event_capacity.get();
		// Tokio rounds to a power of two and stores one synchronized slot
		// with a receiver count, sequence number, and optional event per item.
		type EventSlot = Mutex<(usize, u64, Option<TaskEvent>)>;
		if capacity
			.checked_next_power_of_two()
			.is_none_or(|slots| std::alloc::Layout::array::<EventSlot>(slots).is_err())
		{
			return Err(ObservationOptionsError);
		}
		let (sender, _) = broadcast::channel(capacity);
		Ok(Self::create(state.into(), Some(sender), coherence))
	}

	/// Subscribes to future events, or returns `None` when observation is disabled.
	/// A slow subscriber receives `RecvError::Lagged`; execution never waits for it.
	/// Runtime closure does not close this channel while task contexts still exist;
	/// context-local tasks can continue after shared execution has closed.
	pub fn subscribe_events(&self) -> Option<broadcast::Receiver<TaskEvent>> {
		self.owner
			.state
			.events
			.as_ref()
			.map(broadcast::Sender::subscribe)
	}

	fn create(state: Arc<State>, events: EventSender, coherence: Coherence) -> Self {
		Self {
			owner: Arc::new(RuntimeOwner {
				state: Arc::new(RuntimeState {
					coherence,
					id: allocate_id(&NEXT_RUNTIME_ID),
					admission: Mutex::new(Admission {
						limits: TaskLimits::default(),
						active: 0,
					}),
					input_hasher: RandomState::new(),
					cancel: CancellationToken::new(),
					next_run_id: AtomicU64::new(1),
					waits: Mutex::new(WaitGraph::default()),
					shared_caches: Arc::new(SharedCaches {
						caches: Mutex::new(SharedCachesState::Open(HashMap::new())),
						events: events.clone(),
					}),
					events,
					shared_admission: AtomicU8::new(SharedAdmissionState::Open as u8),
				}),
				app_state: state,
			}),
		}
	}

	/// Apply a new call limit to subsequent admissions and a new memoization
	/// limit to future scopes. Existing calls and scopes keep their resources.
	pub fn set_limits(&self, limits: TaskLimits) {
		lock(&self.owner.state.admission).limits = limits;
	}

	/// The application state that this runtime holds.
	pub fn state(&self) -> &Arc<State> {
		&self.owner.app_state
	}

	/// Creates an independent memoization context for one unit of work, such
	/// as a request. Clones of the context share its memoized outcomes.
	pub fn task_ctx(&self) -> TaskScope<State> {
		TaskScope(TaskCtx {
			state: CtxState::independent(
				&self.owner.state,
				&self.owner.app_state,
				ScopeSharing::ByInput,
			),
			role: CtxRole::Root,
			reads: self.coherence().collect(),
		})
	}

	/// Requests cancellation of shared runs and detaches the shared caches.
	/// Concurrent calls to `close` can return while the caller that detached
	/// the caches is still dropping retained entries. Closing twice has no
	/// further effect.
	///
	/// New task calls cannot start or join shared runs, but contexts can
	/// still reuse their own completed outcomes after the usual freshness
	/// checks. If a shared body finishes before shutdown but no caller has
	/// joined it yet, the callers still receive cancellation. Panics still
	/// propagate to waiting callers.
	pub fn close(&self) {
		self.owner.state.close();
	}
}

struct RuntimeOwner<State> {
	state: Arc<RuntimeState>,
	app_state: Arc<State>,
}

impl<State> Drop for RuntimeOwner<State> {
	fn drop(&mut self) {
		self.state.close();
	}
}

/// The application defines the read operations that a tracked computation
/// can use. Bind each reader to `reads` and the runtime's source. Record all
/// mutable dependencies, including absences, before releasing the result.
/// Keep raw state, writes and the ability to change collectors private.
pub trait TrackedState {
	/// A read-only adapter for one computation.
	type Reader<'a>
	where
		Self: 'a;

	/// Construct a reader without observing mutable data outside the collector.
	fn reader<'a>(&'a self, reads: &'a ReadCollector) -> Self::Reader<'a>;
}

/// One request's memoized tasks, validation boundary and transaction outcomes.
/// A scope can start tasks. A task body receives only a [`TaskCtx`].
pub struct TaskScope<State>(TaskCtx<State>);

impl<State> Clone for TaskScope<State> {
	fn clone(&self) -> Self {
		Self(self.0.clone())
	}
}

impl<State> Deref for TaskScope<State> {
	type Target = TaskCtx<State>;

	fn deref(&self) -> &Self::Target {
		&self.0
	}
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum ScopeSharing {
	RequestOnly,
	ByInput,
	Bound(TaskBinding),
}

/// A namespace for one authorization policy. Each new domain separates
/// its callers from those of every other policy in the same runtime.
#[derive(Default, Clone)]
pub struct TaskBindingDomain(Arc<()>);

/// An exact identifier for callers who may share task executions.
#[derive(Clone)]
pub struct TaskBinding {
	domain: TaskBindingDomain,
	identity: Arc<SecretBytes>,
}

impl TaskBindingDomain {
	/// Include all visibility inputs in one to 4096 bytes. Keep credentials
	/// out of this identifier. An invalid identity cannot authorize sharing.
	pub fn bind(&self, identity: Arc<SecretBytes>) -> Option<TaskBinding> {
		(1..=4096).contains(&identity.len()).then(|| TaskBinding {
			domain: self.clone(),
			identity,
		})
	}
}

impl PartialEq for TaskBinding {
	fn eq(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.domain.0, &other.domain.0)
			&& self.identity.constant_time_eq(&other.identity)
	}
}

impl Eq for TaskBinding {}

impl Hash for TaskBinding {
	fn hash<H: Hasher>(&self, state: &mut H) {
		Arc::as_ptr(&self.domain.0).hash(state);
		self.identity.expose_secret().hash(state);
	}
}

/// A tracked computation can read through its adapter and call nested tasks.
/// Keeping a context or collector beyond the body prevents reuse.
pub struct TaskCtx<State> {
	pub(crate) state: Arc<CtxState<State>>,
	pub(crate) role: CtxRole,
	reads: ReadCollector,
}

impl<State> Clone for TaskCtx<State> {
	fn clone(&self) -> Self {
		Self {
			state: Arc::clone(&self.state),
			role: self.role.clone(),
			reads: self.reads.clone(),
		}
	}
}

impl<State> TaskCtx<State> {
	/// Dependencies of this task or top-level operation. Record reads here
	/// even for missing values. Nested task outcomes propagate automatically.
	pub fn reads(&self) -> &ReadCollector {
		&self.reads
	}

	/// Access the application's read-only adapter for this computation.
	pub fn reader(&self) -> State::Reader<'_>
	where
		State: TrackedState,
	{
		self.state.app_state.reader(&self.reads)
	}

	/// Revoke reuse before accessing an external input without coverage.
	/// All callers that already joined must still be entitled to the outcome.
	pub fn untracked<T>(&self, read_fn: impl FnOnce() -> T) -> T {
		self.reads.unprovable();
		read_fn()
	}

	pub(super) fn plan_access(&self, policy: Option<Freshness>) -> AccessPlan {
		let inherited = match &self.role {
			CtxRole::Root => *lock(&self.state.boundary),
			CtxRole::Isolated => Some(Access::Bypass),
			CtxRole::Run(run) => Some(run.access),
		};
		self.state.runtime.coherence.plan_access(inherited, policy)
	}
}

impl<State> TaskScope<State> {
	/// Give an invocation a scope that prevents a snapshot until the
	/// invocation releases every clone of the scope or its collector.
	pub fn scoped(&self) -> Self {
		let mut scope = self.clone();
		scope.0.reads = self.reads.scoped();
		scope
	}

	/// Expose the restricted context to a tracked computation.
	pub fn into_reader(mut self) -> TaskCtx<State> {
		self.0.reads = self.reads.scoped();
		self.0
	}

	/// Run a computation and every nested call independently when the application
	/// cannot establish that equal inputs permit sharing. This also disables reuse.
	pub fn isolated(&self) -> TaskCtx<State> {
		let mut ctx = self.clone().into_reader();
		ctx.reads.unprovable();
		ctx.role = CtxRole::Isolated;
		ctx
	}

	/// Confine sharing to this request before admitting any calls.
	pub fn request_only(self) -> Self {
		self.with_sharing(ScopeSharing::RequestOnly)
	}

	/// Start a fresh memoization scope for the authorized caller. A task
	/// can share across scopes only with an identical binding and input.
	pub fn bound(self, binding: TaskBinding) -> Self {
		self.with_sharing(ScopeSharing::Bound(binding))
	}

	fn with_sharing(mut self, sharing: ScopeSharing) -> Self {
		let state = &self.state;
		let boundary = *lock(&state.boundary);
		self.0.state = Arc::new(CtxState {
			runtime: state.runtime.clone(),
			app_state: state.app_state.clone(),
			caches: TaskCaches::default(),
			sharing,
			memoization: state.runtime.memoization_budget(),
			writes: state.writes.clone(),
			boundary: Mutex::new(boundary),
		});
		self
	}

	/// The operation's transaction outcomes. Perform writes outside shared
	/// task bodies because a single run can serve multiple callers.
	pub fn writes(&self) -> &WriteCollector {
		&self.state.writes
	}

	/// The source shared with the runtime and its other contexts.
	pub fn coherence(&self) -> &Coherence {
		&self.state.runtime.coherence
	}

	/// Isolate the reads for one top-level result. The new context shares the
	/// request's task memoization, validation boundary, and committed writes.
	pub fn fork_reads(&self) -> Self {
		let mut ctx = self.clone();
		ctx.0.reads = self.coherence().collect();
		ctx
	}

	/// Establish a common validation boundary for a batch of top-level calls
	/// in this request. Database freshness refers to this snapshot or later.
	/// Call again after an external write. On failure, calls bypass reuse.
	pub async fn prepare_reads(&self, freshness: Freshness) -> bool {
		let access = self.coherence().prepare_access(freshness).await;
		*lock(&self.state.boundary) = Some(access);
		matches!(access, Access::Prepared(_))
	}

	/// Access raw state outside a task. This revokes the scope's read proof.
	pub fn untracked_state(&self) -> &Arc<State> {
		self.untracked(|| &self.state.app_state)
	}
}

/// Whether a context belongs to a unit of work or to the body of one run.
#[derive(Clone)]
pub(crate) enum CtxRole {
	/// A context from [`TaskRuntime::task_ctx`]. Nothing cancels it.
	Root,
	/// The caller cannot establish equivalence before executing the body.
	Isolated,
	/// The context that a run's body receives.
	Run(RunRole),
}

impl CtxRole {
	/// The run that waits for calls made through this context, if any.
	pub(crate) fn run_id(&self) -> Option<RunId> {
		match self {
			Self::Root | Self::Isolated => None,
			Self::Run(run) => Some(run.run_id),
		}
	}
}

/// A run's identity and the cancellation that stops it.
#[derive(Clone)]
pub(crate) struct RunRole {
	pub(crate) access: Access,
	pub(crate) run_id: RunId,
	pub(crate) cancel: CancellationToken,
}

/// A local run uses its caller's memoization context. A shared run owns
/// an independent context for the duration of that run.
pub(crate) struct RunCtx<State> {
	pub(crate) reads: ReadCollector,
	pub(crate) state: Arc<CtxState<State>>,
	pub(crate) run: RunRole,
}

impl<State> RunCtx<State> {
	/// The context that the run's body receives.
	pub(crate) fn into_task_ctx(self) -> TaskCtx<State> {
		TaskCtx {
			state: self.state,
			role: CtxRole::Run(self.run),
			reads: self.reads.scoped(),
		}
	}
}

pub(crate) struct CtxState<State> {
	pub(crate) runtime: Arc<RuntimeState>,
	pub(crate) app_state: Arc<State>,
	pub(crate) caches: TaskCaches,
	pub(super) sharing: ScopeSharing,
	pub(super) memoization: Arc<MemoizationBudget>,
	writes: WriteCollector,
	boundary: Mutex<Option<Access>>,
}

impl<State> CtxState<State> {
	pub(super) fn independent(
		runtime: &Arc<RuntimeState>,
		app_state: &Arc<State>,
		sharing: ScopeSharing,
	) -> Arc<Self> {
		Arc::new(Self {
			runtime: Arc::clone(runtime),
			app_state: Arc::clone(app_state),
			caches: TaskCaches::default(),
			sharing,
			memoization: runtime.memoization_budget(),
			writes: WriteCollector::default(),
			boundary: Mutex::new(None),
		})
	}
}

pub(crate) struct RuntimeState {
	admission: Mutex<Admission>,
	pub(crate) coherence: Coherence,
	id: u64,
	input_hasher: RandomState,
	pub(crate) events: EventSender,
	shared_admission: AtomicU8,
	pub(crate) cancel: CancellationToken,
	next_run_id: AtomicU64,
	waits: Mutex<WaitGraph>,
	pub(crate) shared_caches: Arc<SharedCaches>,
}

#[derive(Clone, Copy)]
#[repr(u8)]
enum SharedAdmissionState {
	Open,
	Closed,
}

impl RuntimeState {
	fn memoization_budget(&self) -> Arc<MemoizationBudget> {
		MemoizationBudget::new(lock(&self.admission).limits.memoized_outcomes)
	}

	pub(super) fn admit_call(&self) -> Option<ActiveCall<'_>> {
		let mut admission = lock(&self.admission);
		if admission.active >= admission.limits.pending_calls.get() {
			return None;
		}
		admission.active += 1;
		Some(ActiveCall(&self.admission))
	}

	pub(super) fn task_key(&self, task: &TaskIdentity) -> RuntimeTask {
		RuntimeTask {
			runtime_id: self.id,
			task_id: task.id,
		}
	}

	pub(super) fn task_input(&self, task: &TaskIdentity, input: &impl Hash) -> TaskInput {
		TaskInput {
			task: self.task_key(task),
			input_hash: self.input_hasher.hash_one(input),
		}
	}

	fn close(&self) {
		let first_close = self
			.shared_admission
			.compare_exchange(
				SharedAdmissionState::Open as u8,
				SharedAdmissionState::Closed as u8,
				Ordering::AcqRel,
				Ordering::Acquire,
			)
			.is_ok();
		// Every closer ensures cancellation has been requested and the caches
		// are detached before returning. Only the caller that detaches them
		// drops retained entries outside the locks. Other callers need not wait.
		self.cancel.cancel();
		self.shared_caches.close();
		if first_close && let Some(sender) = &self.events {
			let _ = sender.send(TaskEvent {
				at: tokio::time::Instant::now(),
				task: None,
				kind: TaskEventKind::RuntimeClosed,
			});
		}
	}

	pub(crate) fn shared_execution_is_closed(&self) -> bool {
		match self.shared_admission.load(Ordering::Acquire) {
			value if value == SharedAdmissionState::Open as u8 => false,
			value if value == SharedAdmissionState::Closed as u8 => true,
			_ => unreachable!("shared admission states are Open and Closed"),
		}
	}

	pub(super) fn new_run(self: &Arc<Self>, caller: Option<RunId>) -> (RunId, Option<WaitGuard>) {
		// Register the incoming edge before choosing a shared dependency.
		// That dependency may already be waiting for this caller.
		let run_id = RunId(allocate_id(&self.next_run_id));
		let wait = self
			.start_wait(caller, run_id)
			.unwrap_or_else(|()| unreachable!("a new run waits on nothing"));
		(run_id, wait)
	}

	pub(super) fn has_wait_path(&self, path: WaitPath) -> bool {
		lock(&self.waits).reaches(path)
	}

	pub(crate) fn start_wait(
		self: &Arc<Self>,
		caller: Option<RunId>,
		target: RunId,
	) -> std::result::Result<Option<WaitGuard>, ()> {
		let Some(caller) = caller else {
			return Ok(None);
		};
		let mut graph = lock(&self.waits);
		if graph.reaches(WaitPath {
			from: target,
			to: caller,
		}) {
			return Err(());
		}
		graph
			.edges
			.entry(caller)
			.or_default()
			.entry(target)
			.and_modify(|count| *count = count.checked_add(1).expect("waiter count fits usize"))
			.or_insert(NonZeroUsize::new(1).expect("one is nonzero"));
		Ok(Some(WaitGuard {
			runtime: Arc::clone(self),
			caller,
			target,
		}))
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RunId(pub(crate) u64);

pub(super) struct WaitPath {
	pub(super) from: RunId,
	pub(super) to: RunId,
}

#[derive(Default)]
struct WaitGraph {
	edges: HashMap<RunId, HashMap<RunId, NonZeroUsize>>,
}

impl WaitGraph {
	fn reaches(&self, path: WaitPath) -> bool {
		if path.from == path.to {
			return true;
		}
		let Some(first_targets) = self.edges.get(&path.from) else {
			return false;
		};
		if first_targets.contains_key(&path.to) {
			return true;
		}
		let mut visited = HashSet::new();
		visited.insert(path.from);
		let mut pending: Vec<RunId> = first_targets.keys().copied().collect();
		while let Some(run) = pending.pop() {
			if run == path.to {
				return true;
			}
			if visited.insert(run)
				&& let Some(targets) = self.edges.get(&run)
			{
				pending.extend(targets.keys().copied());
			}
		}
		false
	}
}

pub(crate) struct WaitGuard {
	runtime: Arc<RuntimeState>,
	caller: RunId,
	target: RunId,
}

impl Drop for WaitGuard {
	fn drop(&mut self) {
		let mut graph = lock(&self.runtime.waits);
		if let Some(targets) = graph.edges.get_mut(&self.caller) {
			if let Some(count) = targets.get_mut(&self.target) {
				match NonZeroUsize::new(count.get() - 1) {
					Some(remaining) => *count = remaining,
					None => {
						targets.remove(&self.target);
					}
				}
			}
			if targets.is_empty() {
				graph.edges.remove(&self.caller);
			}
		}
	}
}

type ErasedCache = Arc<dyn Any + Send + Sync>;

#[derive(Default)]
pub(crate) struct TaskCaches(Mutex<LocalCaches>);

#[derive(Default)]
struct LocalCaches {
	entries: HashMap<u64, (Weak<TaskIdentity>, ErasedCache)>,
	prune_at: usize,
}

impl TaskCaches {
	pub(crate) fn get_or_create<Cache: Default + Send + Sync + 'static>(
		&self,
		task: &Arc<TaskIdentity>,
	) -> Arc<Cache> {
		// Prune in the context itself, so every request using a static task
		// avoids registering with a process-wide collection of live contexts.
		// Doubling the threshold amortizes the scan over new definitions.
		let mut removed = Vec::new();
		let mut local = lock(&self.0);
		let cache = if let Some((_, cache)) = local.entries.get(&task.id) {
			Arc::clone(cache)
		} else {
			if local.entries.len() >= local.prune_at {
				removed.extend(
					local
						.entries
						.extract_if(|_, (task, _)| task.strong_count() == 0),
				);
				local.prune_at = local.entries.len().saturating_mul(2).max(1);
			}
			let cache: ErasedCache = Arc::new(Cache::default());
			local
				.entries
				.insert(task.id, (Arc::downgrade(task), Arc::clone(&cache)));
			cache
		};
		drop(local);
		drop(removed);
		cache
			.downcast()
			.unwrap_or_else(|_| unreachable!("one task identity has one cache type"))
	}
}

pub(crate) trait ClearCache {
	fn clear(&self);
}

struct SharedCacheEntry {
	cache: ErasedCache,
	clear_fn: fn(&dyn Any),
}

/// What identifies a task in the shared caches of every runtime that it has
/// used. When the last holder drops the identity, which is the task together
/// with every run of it, the identity removes the task's shared cache from
/// each of those runtimes.
pub(crate) struct TaskIdentity {
	pub(crate) id: u64,
	runtimes: Mutex<UsedRuntimes>,
}

/// The runtimes with shared-cache entries for one task.
struct UsedRuntimes {
	caches: Vec<Weak<SharedCaches>>,
	/// The length at which the next registration first removes the runtimes
	/// that no longer exist so that the removal costs a constant amount for
	/// each registration.
	prune_at: usize,
}

const MIN_PRUNE_LENGTH: usize = 8;

impl TaskIdentity {
	pub(crate) fn new(id: u64) -> Self {
		Self {
			id,
			runtimes: Mutex::new(UsedRuntimes {
				caches: Vec::new(),
				prune_at: MIN_PRUNE_LENGTH,
			}),
		}
	}

	fn register(&self, caches: Weak<SharedCaches>) {
		let mut used = lock(&self.runtimes);
		if used.caches.len() >= used.prune_at {
			used.caches.retain(|caches| caches.strong_count() > 0);
			used.prune_at = used.caches.len().saturating_mul(2).max(MIN_PRUNE_LENGTH);
		}
		used.caches.push(caches);
	}
}

impl Drop for TaskIdentity {
	fn drop(&mut self) {
		let used = std::mem::take(&mut lock(&self.runtimes).caches);
		for caches in used.iter().filter_map(Weak::upgrade) {
			caches.remove(self.id);
		}
	}
}

enum SharedCachesState {
	Open(HashMap<u64, SharedCacheEntry>),
	Closed,
}

pub(crate) struct SharedCaches {
	caches: Mutex<SharedCachesState>,
	events: EventSender,
}

impl SharedCaches {
	pub(crate) fn get_or_create<Cache: ClearCache + Default + Send + Sync + 'static>(
		self: &Arc<Self>,
		task: &TaskIdentity,
	) -> Option<Arc<Cache>> {
		let cache = {
			let mut guard = lock(&self.caches);
			let SharedCachesState::Open(caches) = &mut *guard else {
				return None;
			};
			Arc::clone(
				&caches
					.entry(task.id)
					.or_insert_with(|| {
						task.register(Arc::downgrade(self));
						SharedCacheEntry {
							cache: Arc::new(Cache::default()),
							clear_fn: |cache| {
								cache
									.downcast_ref::<Cache>()
									.expect("registered cache type")
									.clear()
							},
						}
					})
					.cache,
			)
		};
		Some(
			cache
				.downcast()
				.unwrap_or_else(|_| unreachable!("one task identity has one shared cache type")),
		)
	}

	/// Removes a task's cache without clearing it so that a run in progress
	/// keeps the cache that it holds.
	fn remove(&self, id: u64) {
		let removed = match &mut *lock(&self.caches) {
			SharedCachesState::Open(caches) => caches.remove(&id),
			SharedCachesState::Closed => None,
		};
		if removed.is_some()
			&& let Some(sender) = &self.events
		{
			let _ = sender.send(TaskEvent {
				at: tokio::time::Instant::now(),
				task: None,
				kind: TaskEventKind::TaskCacheRemoved { task_id: id },
			});
		}
		drop(removed);
	}

	fn close(&self) {
		let entries = match std::mem::replace(&mut *lock(&self.caches), SharedCachesState::Closed) {
			SharedCachesState::Open(entries) => entries,
			SharedCachesState::Closed => return,
		};
		for entry in entries.into_values() {
			(entry.clear_fn)(entry.cache.as_ref());
		}
	}
}

pub(crate) fn lock<Value>(mutex: &Mutex<Value>) -> MutexGuard<'_, Value> {
	mutex
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn allocate_id(counter: &AtomicU64) -> u64 {
	let mut current = counter.load(Ordering::Relaxed);
	loop {
		let next = current
			.checked_add(1)
			.expect("task identifier space exhausted");
		match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
			Ok(_) => return current,
			Err(observed) => current = observed,
		}
	}
}
