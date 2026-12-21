#[cfg(feature = "tasks")]
use super::{Access, Reuse, TaskInput, TaskInvalidation};
use super::{
	Coherence, DependencyKey, Domain, Freshness, MAX_DEPENDENCIES, MAX_EVIDENCE_BYTES, lock,
};
#[cfg(feature = "tasks")]
use std::collections::BTreeMap;
use std::collections::BTreeSet;
#[cfg(feature = "tasks")]
use std::ops::ControlFlow;
#[cfg(feature = "tasks")]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use tokio::time::Instant;

#[derive(Default)]
struct Dependencies {
	keys: BTreeSet<DependencyKey>,
	bytes: usize,
}

impl Dependencies {
	fn insert(&mut self, key: DependencyKey) -> bool {
		let size = key.as_bytes().len();
		if self.keys.insert(key) {
			self.bytes += size;
		}
		self.keys.len() <= MAX_DEPENDENCIES && self.bytes <= MAX_EVIDENCE_BYTES
	}
}

/// Per-operation record of committed writes. Clones share the same record.
/// The absence of an explicit commit, uncertainty, and overflow all prevent
/// a selective invalidation decision.
#[derive(Clone, Default)]
pub struct WriteCollector(Arc<Mutex<WriteState>>);

#[derive(Default)]
struct WriteState {
	pending: usize,
	writes: Writes,
}

/// One transaction still awaiting its final outcome. Dropping this guard
/// without an explicit resolution makes the complete outcome uncertain.
#[must_use]
pub struct PendingWrite(Option<WriteCollector>);

impl PendingWrite {
	/// Record the full set of committed dependencies and resolve this transaction.
	pub fn committed(mut self, keys: &[DependencyKey]) {
		let collector = self.0.take().expect("a transaction resolves once");
		collector.committed(keys);
		lock(&collector.0).pending -= 1;
	}

	/// Resolve a transaction that provably committed nothing.
	pub fn rolled_back(mut self) {
		let collector = self.0.take().expect("a transaction resolves once");
		lock(&collector.0).pending -= 1;
	}
}

impl Drop for PendingWrite {
	fn drop(&mut self) {
		if let Some(collector) = self.0.take() {
			let mut state = lock(&collector.0);
			state.pending -= 1;
			state.writes = Writes::Uncertain;
		}
	}
}

#[derive(Default)]
enum Writes {
	#[default]
	Unconfirmed,
	Committed(Dependencies),
	Uncertain,
}

impl WriteCollector {
	/// Whether two handles collect the same operation's writes.
	pub fn shares_collection(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.0, &other.0)
	}

	/// Start tracking an additional transaction before it can commit.
	pub fn pending(&self) -> PendingWrite {
		let mut state = lock(&self.0);
		state.pending = state
			.pending
			.checked_add(1)
			.expect("pending transaction count exhausted");
		PendingWrite(Some(self.clone()))
	}

	/// Record a complete committed batch, including an explicitly empty one.
	pub fn committed(&self, keys: &[DependencyKey]) {
		let state = &mut lock(&self.0).writes;
		if matches!(*state, Writes::Unconfirmed) {
			*state = Writes::Committed(Dependencies::default());
		}
		if let Writes::Committed(dependencies) = &mut *state
			&& !keys.iter().all(|key| dependencies.insert(key.clone()))
		{
			*state = Writes::Uncertain;
		}
	}

	/// Permanently disable selective invalidation for this operation.
	pub fn uncertain(&self) {
		lock(&self.0).writes = Writes::Uncertain;
	}

	/// Return the complete, deduplicated write set once all effects have settled.
	pub fn snapshot(&self) -> Option<Vec<DependencyKey>> {
		let state = lock(&self.0);
		if state.pending != 0 {
			return None;
		}
		match &state.writes {
			Writes::Committed(dependencies) => Some(dependencies.keys.iter().cloned().collect()),
			_ => None,
		}
	}
}

/// A bounded, shared collection of dependencies for one result. Recording
/// more than 256 distinct keys or 64 KiB of keys revokes the entire proof.
#[derive(Clone)]
pub struct ReadCollector {
	pub(super) source: Coherence,
	state: Arc<Mutex<ReadState>>,
	scope: Option<Arc<ReadScope>>,
}

/// A read that must finish before any caller can certify a result.
/// Dropping the guard without completing the read revokes the evidence.
#[must_use]
pub struct PendingRead(Option<PendingObservation>);

struct PendingObservation {
	state: Arc<Mutex<ReadState>>,
	#[cfg(feature = "tasks")]
	task: Option<Arc<Mutex<ReadState>>>,
}

impl PendingRead {
	/// Complete the read after recording all dependencies and deadlines.
	pub fn complete(mut self) {
		self.resolve();
	}

	#[cfg(feature = "tasks")]
	pub(crate) fn track_task(&mut self, task: ReadCollector) {
		let observation = self.0.as_mut().expect("a read is pending until resolved");
		assert!(observation.task.is_none(), "one task per pending read");
		let mut state = lock(&observation.state);
		let child = state
			.pending_tasks
			.entry(Arc::as_ptr(&task.state).addr())
			.or_insert_with(|| PendingChild {
				state: Arc::downgrade(&task.state),
				waiter_count: 0,
			});
		child.waiter_count = child
			.waiter_count
			.checked_add(1)
			.expect("waiter count fits usize");
		observation.task = Some(task.state);
	}

	fn resolve(&mut self) {
		let Some(observation) = self.0.take() else {
			return;
		};
		let mut state = lock(&observation.state);
		#[cfg(feature = "tasks")]
		if let Some(task) = &observation.task {
			state.detach_task(task);
		}
		state.pending -= 1;
	}
}

impl Drop for PendingRead {
	fn drop(&mut self) {
		let Some(observation) = self.0.take() else {
			return;
		};
		#[cfg(feature = "tasks")]
		let deadline = observation
			.task
			.as_ref()
			.and_then(ReadState::source_expiry_micros);
		let mut state = lock(&observation.state);
		#[cfg(feature = "tasks")]
		if let Some(task) = &observation.task {
			limit_deadline(&mut state.expires_at_source_micros, deadline);
			state.detach_task(task);
		}
		state.tracking = Tracking::Unprovable;
		state.pending -= 1;
	}
}

struct ReadScope(PendingRead);

impl Drop for ReadScope {
	fn drop(&mut self) {
		if !std::thread::panicking() {
			self.0.resolve();
		}
	}
}

enum Tracking {
	Collecting(Reads),
	Unprovable,
}

struct ReadState {
	tracking: Tracking,
	// Pending reads can still shorten the retry deadline after proof loss.
	pending: usize,
	expires_at_source_micros: Option<i64>,
	#[cfg(feature = "tasks")]
	pending_tasks: BTreeMap<usize, PendingChild>,
}

#[cfg(feature = "tasks")]
struct PendingChild {
	state: Weak<Mutex<ReadState>>,
	waiter_count: usize,
}

#[cfg(feature = "tasks")]
impl ReadState {
	fn detach_task(&mut self, task: &Arc<Mutex<Self>>) {
		let id = Arc::as_ptr(task).addr();
		let child = self
			.pending_tasks
			.get_mut(&id)
			.expect("task is pending until detached");
		child.waiter_count -= 1;
		if child.waiter_count == 0 {
			self.pending_tasks.remove(&id);
		}
	}

	fn source_expiry_micros(root: &Arc<Mutex<Self>>) -> Option<i64> {
		let mut deadline = None;
		Self::visit_pending_tasks(root, |state| {
			limit_deadline(&mut deadline, state.expires_at_source_micros);
			ControlFlow::Continue(())
		});
		deadline
	}

	// A caller can join or leave before a spawned body finishes its nested waits.
	// Each collector records the child's evidence or revocation before detaching
	// the edge. Capture both under one lock, then walk shared descendants once
	// without locking two collectors or recursing through application-defined depth.
	fn visit_pending_tasks(
		root: &Arc<Mutex<Self>>,
		mut visit_fn: impl FnMut(&Self) -> ControlFlow<()>,
	) {
		let mut pending = Vec::new();
		let mut visited = BTreeMap::new();
		let mut current = root.clone();
		loop {
			{
				let state = lock(&current);
				if visit_fn(&state).is_break() {
					return;
				}
				for (&id, child) in &state.pending_tasks {
					visited.entry(id).or_insert_with(|| {
						pending.push(
							child
								.state
								.upgrade()
								.expect("a pending read owns its child"),
						);
						// Keep the allocation's address unique until the walk ends.
						child.state.clone()
					});
				}
			}
			let Some(next) = pending.pop() else {
				return;
			};
			current = next;
		}
	}
}

#[derive(PartialEq, Eq)]
enum EvidenceUse {
	Committed,
	HintsOnly,
}

struct Reads {
	usage: EvidenceUse,
	since: u64,
	clock_epoch: u64,
	checkpoint: Option<Arc<[u8]>>,
	checkpoint_order: u64,
	dependencies: Dependencies,
	expires_at: Option<Instant>,
	freshness: Freshness,
	#[cfg(feature = "tasks")]
	barrier: u64,
	#[cfg(feature = "tasks")]
	tasks: BTreeSet<TaskInput>,
	#[cfg(feature = "tasks")]
	origin: Option<Arc<TaskOrigin>>,
}

// A running task, its retained result, and local memoized copies share one
// origin. A predicate that excludes its input preserves the origin only.
// All keys and inherited tasks keep their original observation boundary.
#[cfg(feature = "tasks")]
pub(super) struct TaskOrigin {
	pub(super) input: TaskInput,
	last_task_check: AtomicU64,
}

#[cfg(feature = "tasks")]
impl TaskOrigin {
	pub(super) fn last_task_check(&self) -> u64 {
		self.last_task_check.load(Ordering::Relaxed)
	}

	fn preserve(&self, invalidation: TaskInvalidation) {
		if self.last_task_check() >= invalidation.previous {
			self.last_task_check
				.fetch_max(invalidation.revision, Ordering::Relaxed);
		}
	}
}

impl ReadCollector {
	/// Whether two handles contribute to the exact same result.
	pub fn shares_collection(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.state, &other.state)
	}

	pub(super) fn new(source: Coherence) -> Self {
		let reads = {
			let history = lock(&source.0.history);
			Reads {
				usage: EvidenceUse::Committed,
				since: history.revision,
				clock_epoch: history.clock_epoch,
				checkpoint_order: history.checkpoint_order,
				checkpoint: history.checkpoint.clone(),
				dependencies: Dependencies::default(),
				expires_at: None,
				freshness: Freshness::Local,
				#[cfg(feature = "tasks")]
				barrier: history.barrier,
				#[cfg(feature = "tasks")]
				tasks: BTreeSet::new(),
				#[cfg(feature = "tasks")]
				origin: None,
			}
		};
		Self {
			source,
			state: Arc::new(Mutex::new(ReadState {
				tracking: Tracking::Collecting(reads),
				pending: 0,
				expires_at_source_micros: None,
				#[cfg(feature = "tasks")]
				pending_tasks: BTreeMap::new(),
			})),
			scope: None,
		}
	}

	/// Start a read before polling it or exposing any observation to a caller.
	pub fn pending(&self) -> PendingRead {
		let mut state = lock(&self.state);
		state.pending = state
			.pending
			.checked_add(1)
			.expect("pending read count exhausted");
		PendingRead(Some(PendingObservation {
			state: self.state.clone(),
			#[cfg(feature = "tasks")]
			task: None,
		}))
	}

	/// Give a computation a collector that keeps the read pending until the
	/// computation releases every clone. Each operation must still use
	/// [`Self::pending`] to report failure or cancellation.
	pub fn scoped(&self) -> Self {
		let mut reader = self.clone();
		reader.scope = Some(Arc::new(ReadScope(self.pending())));
		reader
	}

	#[cfg(feature = "tasks")]
	pub(crate) fn observe_snapshot(&self) -> impl Fn() -> Option<ReadSet> + use<> {
		let observer = Self {
			source: self.source.clone(),
			state: self.state.clone(),
			scope: None,
		};
		move || observer.snapshot()
	}

	/// Record a dependency whether the requested value was present or absent.
	pub fn record(&self, key: DependencyKey) {
		if self
			.source
			.0
			.provider
			.as_ref()
			.is_some_and(|provider| !provider.supports(&key))
		{
			self.unprovable();
			return;
		}
		self.update(|reads| reads.dependencies.insert(key));
	}

	/// Restrict reuse to instants strictly before this deadline. The earliest
	/// deadline wins, including deadlines inherited from nested reads.
	pub fn expire_at(&self, deadline: Instant) {
		self.update(|reads| {
			limit_deadline(&mut reads.expires_at, Some(deadline));
			true
		});
	}

	/// Require a fresh source clock check before reuse. Reject snapshots
	/// taken at or after this deadline in Unix microseconds.
	pub fn expire_at_source_micros(&self, unix_micros: i64) {
		self.update_with_expiry(Some(unix_micros), |reads| {
			reads.freshness = Freshness::Database;
			true
		});
	}

	/// A provisional observation can prompt a retry but cannot certify reuse.
	/// Apply this restriction before reading from a transaction.
	pub fn hints_only(&self) {
		self.update(|reads| {
			reads.usage = EvidenceUse::HintsOnly;
			true
		});
	}

	/// Prevent export of the source proof without disabling process-local use.
	pub fn local_only(&self) {
		self.update(|reads| {
			reads.checkpoint = None;
			true
		});
	}

	/// Mark this result and every dependent result unsafe to reuse.
	pub fn unprovable(&self) {
		lock(&self.state).tracking = Tracking::Unprovable;
	}

	fn update(&self, update_fn: impl FnOnce(&mut Reads) -> bool) {
		self.update_with_expiry(None, update_fn);
	}

	fn update_with_expiry(
		&self,
		source_expiry_micros: Option<i64>,
		update_fn: impl FnOnce(&mut Reads) -> bool,
	) {
		let mut state = lock(&self.state);
		limit_deadline(&mut state.expires_at_source_micros, source_expiry_micros);
		if let Tracking::Collecting(reads) = &mut state.tracking
			&& !update_fn(reads)
		{
			state.tracking = Tracking::Unprovable;
		}
	}

	/// Inherit another result's full proof. Its original boundary must still
	/// be valid when merged. A newer parent checkpoint cannot hide a write.
	pub fn inherit(&self, child: &ReadSet) {
		if !self.source.is_current(child) {
			let source_expiry_micros = child
				.expires_at_source_micros
				.filter(|_| child.source.ptr_eq(&Arc::downgrade(&self.source.0)));
			self.update_with_expiry(source_expiry_micros, |_| false);
			return;
		}
		self.update_with_expiry(child.expires_at_source_micros, |reads| {
			limit_deadline(&mut reads.expires_at, child.expires_at);
			reads.freshness = reads.freshness.stricter(child.freshness);
			if child.checkpoint.is_none() || !child.has_portable_dependencies() {
				reads.checkpoint = None;
			} else if reads.checkpoint.is_some() && child.checkpoint_order < reads.checkpoint_order
			{
				reads.checkpoint = child.checkpoint.clone();
				reads.checkpoint_order = child.checkpoint_order;
			}
			#[cfg(feature = "tasks")]
			{
				reads.tasks.extend(child.tasks.iter().copied());
				if let Some(origin) = &child.origin {
					reads.tasks.insert(origin.input);
				}
				if reads.tasks.len() > MAX_DEPENDENCIES {
					return false;
				}
			}
			child
				.keys
				.iter()
				.all(|key| reads.dependencies.insert(key.clone()))
		});
	}

	/// Freeze the complete evidence after the work has finished. Returns
	/// `None` for expired, incomplete, or already invalidated results.
	pub fn snapshot(&self) -> Option<ReadSet> {
		let reads = self.observations(EvidenceUse::Committed)?;
		self.source.is_current(&reads).then_some(reads)
	}

	/// Return observations that can prompt another attempt. Missing or
	/// incomplete observations require a timed recheck. Never use a hint
	/// as evidence of a committed value or a transactional precondition.
	/// If an intervening change invalidates the proof, the complete set of
	/// keys can still prompt an earlier timed retry. An expiry alone can
	/// still bound retries after overflow or an interrupted read once all
	/// pending reads have settled.
	pub fn wake_hints(&self) -> Option<WakeHints> {
		if let Some(reads) = self.observations(EvidenceUse::HintsOnly)
			&& !reads.keys.is_empty()
		{
			return Some(WakeHints {
				observation: Some((reads.source.clone(), reads.since)),
				checkpoint: reads
					.portable_checkpoint()
					.filter(|_| self.source.is_current(&reads))
					.cloned(),
				keys: reads.keys,
				expires_at: reads.expires_at,
				expires_at_source_micros: reads.expires_at_source_micros,
			});
		}
		let state = lock(&self.state);
		if state.pending != 0 {
			return None;
		}
		state
			.expires_at_source_micros
			.map(WakeHints::at_source_micros)
	}

	fn observations(&self, usage: EvidenceUse) -> Option<ReadSet> {
		let state = lock(&self.state);
		let Tracking::Collecting(reads) = &state.tracking else {
			return None;
		};
		if state.pending != 0
			|| (usage == EvidenceUse::Committed && reads.usage == EvidenceUse::HintsOnly)
		{
			return None;
		}
		Some(ReadSet {
			clock_epoch: reads.clock_epoch,
			checkpoint_order: reads.checkpoint_order,
			source: Arc::downgrade(&self.source.0),
			since: reads.since,
			keys: reads.dependencies.keys.iter().cloned().collect(),
			checkpoint: reads.checkpoint.clone(),
			expires_at: reads.expires_at,
			expires_at_source_micros: state.expires_at_source_micros,
			freshness: reads.freshness,
			#[cfg(feature = "tasks")]
			tasks: reads.tasks.iter().copied().collect(),
			#[cfg(feature = "tasks")]
			origin: reads.origin.clone(),
		})
	}

	#[cfg(feature = "tasks")]
	pub(crate) fn start_task(&self, input: TaskInput, access: Access, policy: Option<Freshness>) {
		self.update(|reads| match access {
			Access::Bypass => false,
			Access::Prepared(_) => {
				reads.freshness = policy.unwrap_or(Freshness::Local);
				reads.origin = Some(Arc::new(TaskOrigin {
					input,
					last_task_check: AtomicU64::new(reads.since),
				}));
				true
			}
		});
	}

	#[cfg(feature = "tasks")]
	pub(crate) fn preserve_origin(&self, invalidation: TaskInvalidation) {
		if let Tracking::Collecting(reads) = &lock(&self.state).tracking
			&& let Some(origin) = &reads.origin
		{
			origin.preserve(invalidation);
		}
	}

	#[cfg(feature = "tasks")]
	pub(crate) fn joinability(&self, access: Access) -> Reuse {
		let mut reuse = Reuse::Current;
		ReadState::visit_pending_tasks(&self.state, |state| {
			let Tracking::Collecting(reads) = &state.tracking else {
				reuse = Reuse::Stale;
				return ControlFlow::Break(());
			};
			let covered = access.covers(reads.freshness, &self.source);
			let history = lock(&self.source.0.history);
			// Keys may be declared after the read. A join across *any* change
			// could expose unwitnessed old data to a caller arriving after it.
			if reads.usage == EvidenceUse::HintsOnly
				|| reads.since != history.revision
				|| reads.barrier != history.barrier
				|| reads.expires_at.is_some_and(|at| at <= Instant::now())
			{
				reuse = Reuse::Stale;
				return ControlFlow::Break(());
			}
			if !covered || state.expires_at_source_micros.is_some() {
				reuse = Reuse::Unavailable;
			}
			ControlFlow::Continue(())
		});
		reuse
	}
}

fn limit_deadline<T: Ord>(current: &mut Option<T>, limit: Option<T>) {
	if let Some(limit) = limit
		&& current.as_ref().is_none_or(|deadline| limit < *deadline)
	{
		*current = Some(limit);
	}
}

/// Bounded observations for retry scheduling. These may include
/// uncommitted values. A wakeup requires a new check in a new transaction.
pub struct WakeHints {
	observation: Option<(Weak<Domain>, u64)>,
	keys: Arc<[DependencyKey]>,
	checkpoint: Option<Arc<[u8]>>,
	expires_at: Option<Instant>,
	expires_at_source_micros: Option<i64>,
}

impl WakeHints {
	/// Schedule a retry using only the source clock, without a change feed.
	pub fn at_source_micros(unix_micros: i64) -> Self {
		Self {
			observation: None,
			keys: Arc::from([]),
			checkpoint: None,
			expires_at: None,
			expires_at_source_micros: Some(unix_micros),
		}
	}

	/// Changes to these dependencies can affect the next attempt.
	pub fn keys(&self) -> &[DependencyKey] {
		&self.keys
	}

	/// Check whether the local source observed a change to a watched key
	/// since collection began. A positive result warrants an immediate retry.
	/// A negative result cannot rule out a change or replace a timed retry.
	pub fn has_observed_change(&self) -> bool {
		self.observation.as_ref().is_some_and(|(source, since)| {
			source
				.upgrade()
				.is_some_and(|source| lock(&source.history).keys_changed(&self.keys, *since))
		})
	}

	/// Earliest local time at which an observation can expire.
	pub fn expires_at(&self) -> Option<Instant> {
		self.expires_at
	}

	/// Earliest expiry on the source clock, in Unix microseconds.
	pub fn expires_at_source_micros(&self) -> Option<i64> {
		self.expires_at_source_micros
	}

	/// Source position before the observations. Without a portable position,
	/// durable waits require timed reevaluation.
	pub fn checkpoint(&self) -> Option<&[u8]> {
		self.checkpoint.as_deref()
	}
}

/// Immutable evidence for one result. The originating process validates
/// this with [`Coherence::validate`]. Export only authenticated checkpoints.
#[derive(Clone)]
pub struct ReadSet {
	pub(super) source: Weak<Domain>,
	pub(super) since: u64,
	pub(super) clock_epoch: u64,
	keys: Arc<[DependencyKey]>,
	checkpoint: Option<Arc<[u8]>>,
	checkpoint_order: u64,
	expires_at: Option<Instant>,
	expires_at_source_micros: Option<i64>,
	freshness: Freshness,
	#[cfg(feature = "tasks")]
	pub(super) tasks: Arc<[TaskInput]>,
	#[cfg(feature = "tasks")]
	pub(super) origin: Option<Arc<TaskOrigin>>,
}

impl ReadSet {
	#[cfg(feature = "tasks")]
	pub(crate) fn preserve_origin(&self, invalidation: TaskInvalidation) {
		if let Some(origin) = &self.origin {
			origin.preserve(invalidation);
		}
	}

	/// Unique dependencies in canonical byte order.
	pub fn keys(&self) -> &[DependencyKey] {
		&self.keys
	}

	/// Earliest exclusive local deadline for this result, if any. Tokens
	/// derived from this result must not outlive that deadline.
	pub fn expires_at(&self) -> Option<Instant> {
		self.expires_at
	}

	/// Earliest exclusive source-clock deadline in Unix microseconds.
	pub fn expires_at_source_micros(&self) -> Option<i64> {
		self.expires_at_source_micros
	}

	/// Strongest validation policy required by this result and its children.
	pub fn freshness(&self) -> Freshness {
		self.freshness
	}

	fn has_portable_dependencies(&self) -> bool {
		// A parent may still export after inheriting an empty middleware
		// footprint, but a child depending only on a local task cannot
		// convert that task invalidation into a provider checkpoint.
		#[cfg(feature = "tasks")]
		{
			!self.keys.is_empty() || (self.origin.is_none() && self.tasks.is_empty())
		}
		#[cfg(not(feature = "tasks"))]
		{
			true
		}
	}

	/// Opaque source evidence captured before the read. A local-only result
	/// or one with no domain dependencies has no portable checkpoint.
	/// Local monotonic deadlines cannot safely be transferred between hosts.
	pub fn checkpoint(&self) -> Option<&[u8]> {
		self.portable_checkpoint().map(AsRef::as_ref)
	}

	fn portable_checkpoint(&self) -> Option<&Arc<[u8]>> {
		if self.keys.is_empty() || self.expires_at.is_some() {
			return None;
		}
		self.checkpoint.as_ref()
	}
}
