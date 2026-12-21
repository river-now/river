//! Explicit, bounded evidence for reusing work across calls.
//!
//! A [`Coherence`] represents one source of changes. Start collection
//! **before** reading, record absences and membership as well as present values,
//! and invalidate after each committed change. An earlier database transaction
//! snapshot cannot be certified by a collector started later. Mark unsupported
//! reads, including uncertain outcomes, with [`ReadCollector::unprovable`].
//!
//! History is bounded. Overwriting evidence, resetting a provider, or exceeding
//! the collection budget causes conservative misses. A change sequence orders
//! observations in this process only. A provider must prove visibility of
//! committed writes independently, including across storage or policy changes.

mod collector;
mod history;
mod key;

pub use collector::{PendingRead, PendingWrite, ReadCollector, ReadSet, WakeHints, WriteCollector};
pub use history::{LocalDeadline, SourceExpiration};
pub use key::{DependencyKey, DependencyKeyError};

use history::{History, SourceCheckpoint};

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::{Mutex as AsyncMutex, broadcast};
use tokio::time::Instant;

// Bound both the number of tree entries and the bytes captured by one
// collector, checkpoint, or notification. Overflow is never a partial proof.
/// Largest identity (excluding namespace and protocol framing) in bytes.
pub const MAX_DEPENDENCY_IDENTITY_BYTES: usize = 4096;

/// Maximum number of distinct dependencies in a single bounded observation.
pub const MAX_DEPENDENCIES: usize = 256;
/// Maximum bytes in one source checkpoint or in all keys of one observation.
pub const MAX_EVIDENCE_BYTES: usize = 64 * 1024;
const NOTIFICATION_CAPACITY: usize = 128;

/// How recent a proof must be for reuse. All variants observe local changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Freshness {
	/// Only changes applied to this process are visible. Use for local data.
	Local,
	/// Require a successful source snapshot within the requested interval.
	Fleet {
		/// Maximum elapsed time since starting the check. Zero forces a check.
		max_lag: Duration,
	},
	/// Verify against a new authoritative snapshot for this read or batch.
	Database,
}

impl Freshness {
	fn stricter(self, other: Self) -> Self {
		match (self, other) {
			(Self::Database, _) | (_, Self::Database) => Self::Database,
			(Self::Local, other) | (other, Self::Local) => other,
			(Self::Fleet { max_lag }, Self::Fleet { max_lag: other }) => Self::Fleet {
				max_lag: max_lag.min(other),
			},
		}
	}

	fn requires_database(self) -> bool {
		matches!(self, Self::Database)
			|| matches!(self, Self::Fleet { max_lag } if max_lag.is_zero())
	}
}

/// The evidence that a provider must validate for one read.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct CheckpointRead<'a> {
	/// Provider-issued evidence for the source snapshot.
	pub checkpoint: &'a [u8],
	/// The exact dependencies read from that snapshot.
	pub keys: &'a [DependencyKey],
	/// Exclusive expiry in microseconds since the Unix epoch on the source clock, if any.
	pub expires_at_source_micros: Option<i64>,
}

/// A provider of complete, ordered changes. Implementations must not own a
/// strong reference back to the [`Coherence`] that owns them.
pub trait RefreshCoherence: Send + Sync {
	/// Whether complete writer coverage is established for this exact key.
	/// Reject unknown namespaces and unsupported versions without database I/O.
	/// Before coverage ends, stop accepting affected keys, then invalidate
	/// existing evidence through [`Coherence::invalidate`] or [`Coherence::reset`].
	/// Reject portable checkpoints across any gap, even after coverage resumes.
	fn supports(&self, key: &DependencyKey) -> bool;

	/// Start a fresh source snapshot after entry, apply all newly visible
	/// changes via [`Coherence::advance`] or [`Coherence::advance_with_checkpoint`],
	/// and only then return true. If there may be a gap, reset before advancing.
	fn refresh(&self) -> Pin<Box<dyn Future<Output = bool> + Send + '_>>;

	/// Validate one batch against a fresh snapshot. Verify each source,
	/// version, visibility interval, and source-clock expiry independently.
	/// Return one decision per read in input order. Providers without
	/// portable checkpoints reject every read.
	fn validate_checkpoints<'a>(
		&'a self,
		reads: &'a [CheckpointRead<'a>],
	) -> Pin<Box<dyn Future<Output = Vec<bool>> + Send + 'a>> {
		Box::pin(async move { vec![false; reads.len()] })
	}
}

/// Changes for local consumers. A lagged receiver must treat lag as a reset.
#[derive(Clone, Debug)]
pub enum Invalidation {
	/// A batch of changed keys.
	Keys(Arc<[DependencyKey]>),
	/// Recheck every active subscription. Prior evidence may be unavailable.
	Reset,
}

/// A shared, source-local invalidation history and optional refresh provider.
#[derive(Clone)]
pub struct Coherence(Arc<Domain>);

struct Domain {
	history: Mutex<History>,
	events: broadcast::Sender<Invalidation>,
	provider: Option<Arc<dyn RefreshCoherence>>,
	refresh: AsyncMutex<()>,
}

impl Default for Coherence {
	fn default() -> Self {
		Self::new()
	}
}

impl Coherence {
	/// Create a process-local source. Database validation is unavailable.
	pub fn new() -> Self {
		Self::create(None)
	}

	/// Create a source with a provider that can verify changes outside this process.
	pub fn with_refresh(provider: Arc<dyn RefreshCoherence>) -> Self {
		Self::create(Some(provider))
	}

	fn create(provider: Option<Arc<dyn RefreshCoherence>>) -> Self {
		Self(Arc::new(Domain {
			history: Mutex::new(History::default()),
			events: broadcast::channel(NOTIFICATION_CAPACITY).0,
			provider,
			refresh: AsyncMutex::new(()),
		}))
	}

	/// The strongest policy supported by this source. A configured provider
	/// remains authoritative even when a particular refresh fails.
	pub fn authoritative_freshness(&self) -> Freshness {
		if self.0.provider.is_some() {
			Freshness::Database
		} else {
			Freshness::Local
		}
	}

	/// Estimate the local wakeup for a source-clock expiration, counting
	/// from the start of the source snapshot so network or processing time
	/// never extends the wait. Only an unavailable source clock returns
	/// `None`. Recheck authority before any reuse.
	pub fn source_expiration(&self, unix_micros: i64) -> Option<LocalDeadline> {
		lock(&self.0.history).source_expiration(unix_micros)
	}

	/// Track a source expiration through waits and delivery. Each checkpoint
	/// may shorten the local estimate, but cannot extend it past an earlier
	/// estimate or the supplied limit. Without a local limit, a deadline
	/// beyond local range still tracks source-clock changes and loss.
	pub fn track_source_expiration(
		&self,
		unix_micros: i64,
		limit: Option<Instant>,
	) -> SourceExpiration {
		SourceExpiration::track(self, unix_micros, limit)
	}

	/// Capture the starting boundary for a new read, before accessing data.
	pub fn collect(&self) -> ReadCollector {
		ReadCollector::new(self.clone())
	}

	/// Whether a collector can represent reads from this source.
	pub fn owns(&self, collector: &ReadCollector) -> bool {
		Arc::ptr_eq(&self.0, &collector.source.0)
	}

	/// Subscribe before checking existing proofs to avoid a check/subscribe gap.
	/// Receivers share a bounded ring. Revalidate on lag and on reset.
	pub fn subscribe(&self) -> broadcast::Receiver<Invalidation> {
		self.0.events.subscribe()
	}

	/// Apply committed changes immediately without advancing fleet freshness.
	pub fn invalidate(&self, keys: &[DependencyKey]) {
		lock(&self.0.history).invalidate(keys, &self.0.events);
	}

	/// Forget every earlier proof, including joins to in-flight work.
	pub fn reset(&self) {
		let waits = lock(&self.0.history).reset();
		let _ = self.0.events.send(Invalidation::Reset);
		for waiter in waits.iter().filter_map(std::sync::Weak::upgrade) {
			waiter.changed.notify_waiters();
		}
	}

	/// Apply all changes since the previous successful check atomically.
	/// Pass the instant *before* taking the source snapshot. Providers must
	/// serialize advances and call [`Self::reset`] on any gap. An advance without
	/// a source clock invalidates earlier evidence with a source expiration.
	pub fn advance(&self, checked_at: Instant, keys: &[DependencyKey]) {
		self.apply_snapshot(checked_at, keys, None);
	}

	/// Advance with portable visibility evidence. Supply the source clock
	/// at that snapshot in microseconds since the Unix epoch. Empty or
	/// oversized evidence disables export.
	pub fn advance_with_checkpoint(
		&self,
		checked_at: Instant,
		keys: &[DependencyKey],
		checkpoint: Vec<u8>,
		source_micros: i64,
	) {
		self.apply_snapshot(
			checked_at,
			keys,
			Some(SourceCheckpoint {
				bytes: checkpoint,
				source_micros,
			}),
		);
	}

	fn apply_snapshot(
		&self,
		checked_at: Instant,
		keys: &[DependencyKey],
		checkpoint: Option<SourceCheckpoint>,
	) {
		// Keep clock changes out of the bounded key stream so that clock
		// checks cannot cause receiver lag.
		let waits = lock(&self.0.history).advance(checked_at, keys, checkpoint, &self.0.events);
		for waiter in waits.iter().filter_map(std::sync::Weak::upgrade) {
			waiter.changed.notify_waiters();
		}
	}

	/// Validate local history and expiration only. For a database or fleet
	/// guarantee, first prepare the batch or use [`Self::validate`].
	pub fn is_current(&self, reads: &ReadSet) -> bool {
		reads.source.ptr_eq(&Arc::downgrade(&self.0)) && lock(&self.0.history).current(reads)
	}

	/// Verify a batch of complete local read sets with at most one source
	/// check, including stronger guarantees inherited from nested reads.
	pub async fn validate(&self, sets: &[ReadSet], freshness: Freshness) -> Vec<bool> {
		if sets.is_empty() {
			return Vec::new();
		}
		let required = sets
			.iter()
			.fold(freshness, |policy, set| policy.stricter(set.freshness()));
		if !self.prepare(required).await {
			return vec![false; sets.len()];
		}
		let history = lock(&self.0.history);
		sets.iter()
			.map(|set| set.source.ptr_eq(&Arc::downgrade(&self.0)) && history.current(set))
			.collect()
	}

	/// Validate authenticated, unexpired portable evidence. Callers must
	/// verify their own identity, build, request inputs, and token deadlines.
	/// Local task invalidations have no meaning on another instance. Portable
	/// mutable inputs must always be backed by provider-visible dependencies.
	/// Return one decision per read in input order.
	pub async fn validate_checkpoints(&self, reads: &[CheckpointRead<'_>]) -> Vec<bool> {
		let Some(provider) = &self.0.provider else {
			return vec![false; reads.len()];
		};
		let mut accepted = vec![false; reads.len()];
		let (indices, batch): (Vec<_>, Vec<_>) = reads
			.iter()
			.copied()
			.enumerate()
			.filter(|(_, read)| {
				!read.checkpoint.is_empty()
					&& read.checkpoint.len() <= MAX_EVIDENCE_BYTES
					&& !read.keys.is_empty()
					&& within_budget(read.keys)
					&& read.keys.iter().all(|key| provider.supports(key))
			})
			.unzip();
		if !batch.is_empty() {
			let result = provider.validate_checkpoints(&batch).await;
			if result.len() == indices.len() {
				for (index, valid) in indices.into_iter().zip(result) {
					accepted[index] = valid;
				}
			}
		}
		accepted
	}

	/// Establish a validation boundary. False means reuse is unavailable.
	/// For a bounded fleet policy a recent successful check needs no I/O.
	pub async fn prepare(&self, freshness: Freshness) -> bool {
		if self.recent(freshness) {
			return true;
		}
		self.refresh().await && (freshness.requires_database() || self.recent(freshness))
	}

	/// Check the database after this call begins. Requests that arrived
	/// before a queued check started share that check. Later arrivals never
	/// use an already running snapshot as their causal boundary.
	pub async fn refresh(&self) -> bool {
		let Some(provider) = &self.0.provider else {
			return false;
		};
		let request = lock(&self.0.history).request_refresh();
		let _permit = self.0.refresh.lock().await;
		let issued = {
			let history = lock(&self.0.history);
			if history.verified_request >= request {
				return true;
			}
			history.issued_request
		};
		let started = Instant::now();
		if !provider.refresh().await {
			return false;
		}
		lock(&self.0.history).verify_refresh(issued, started)
	}

	fn recent(&self, freshness: Freshness) -> bool {
		match freshness {
			Freshness::Local => true,
			Freshness::Fleet { max_lag } if !max_lag.is_zero() => lock(&self.0.history)
				.checked_at
				.is_some_and(|at| at.elapsed() <= max_lag),
			_ => false,
		}
	}
}

fn within_budget(keys: &[DependencyKey]) -> bool {
	keys.len() <= MAX_DEPENDENCIES
		&& keys.iter().map(|key| key.as_bytes().len()).sum::<usize>() <= MAX_EVIDENCE_BYTES
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
	mutex
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(feature = "tasks")]
pub(crate) use tasks::{Access, AccessPlan, Reuse, RuntimeTask, TaskInput, TaskInvalidation};

#[cfg(feature = "tasks")]
mod tasks {
	use super::history::Change;
	use super::{Coherence, Freshness, Invalidation, ReadSet, lock};

	/// The same task definition can run in independent runtimes.
	#[derive(Clone, Copy, Hash, Eq, PartialEq, Ord, PartialOrd)]
	pub(crate) struct RuntimeTask {
		pub runtime_id: u64,
		pub task_id: u64,
	}

	/// Hash collisions can only cause extra misses, never return a different value.
	#[derive(Clone, Copy, Hash, Eq, PartialEq, Ord, PartialOrd)]
	pub(crate) struct TaskInput {
		pub task: RuntimeTask,
		pub input_hash: u64,
	}

	/// The two task-wide revisions around one predicate. A survivor must
	/// already cover the previous revision before it can cover the new one.
	#[derive(Clone, Copy)]
	pub(crate) struct TaskInvalidation {
		pub(super) previous: u64,
		pub(super) revision: u64,
	}

	#[derive(Clone, Copy)]
	pub(crate) enum Access {
		Bypass,
		Prepared(Freshness),
	}

	pub(crate) enum AccessPlan {
		Ready(Access),
		Check(Freshness),
	}

	/// Only stale work can be replaced. A caller that lacks a required
	/// freshness check cannot displace work that others can still use.
	pub(crate) enum Reuse {
		Current,
		Unavailable,
		Stale,
	}

	impl Access {
		pub(crate) fn covers(self, required: Freshness, source: &Coherence) -> bool {
			let Self::Prepared(verified) = self else {
				return false;
			};
			verified.requires_database() || source.recent(verified.stricter(required))
		}
	}

	impl Coherence {
		pub(crate) fn plan_access(
			&self,
			inherited: Option<Access>,
			policy: Option<Freshness>,
		) -> AccessPlan {
			let required = match inherited {
				Some(Access::Bypass) => return AccessPlan::Ready(Access::Bypass),
				Some(Access::Prepared(verified)) => {
					if verified.requires_database() {
						return AccessPlan::Ready(Access::Prepared(verified));
					}
					verified.stricter(policy.unwrap_or(Freshness::Local))
				}
				None => policy.unwrap_or_else(|| self.authoritative_freshness()),
			};
			if self.recent(required) {
				AccessPlan::Ready(Access::Prepared(required))
			} else {
				AccessPlan::Check(required)
			}
		}

		pub(crate) async fn prepare_access(&self, required: Freshness) -> Access {
			if self.prepare(required).await {
				Access::Prepared(required)
			} else {
				Access::Bypass
			}
		}

		// A bounded fleet check can satisfy a shorter lag if it completes
		// quickly enough, but never grants a database validation boundary.
		pub(crate) fn can_validate(&self, reads: &ReadSet, check: Freshness) -> bool {
			(check.requires_database() || !reads.freshness().requires_database())
				&& self.is_current(reads)
		}

		pub(crate) fn invalidate_task_input(&self, input: TaskInput) {
			self.invalidate_task_dependency(Change::Input(input));
		}

		pub(crate) fn invalidate_task(&self, task: RuntimeTask) -> TaskInvalidation {
			self.invalidate_task_dependency(Change::Task(task))
		}

		fn invalidate_task_dependency(&self, change: Change) -> TaskInvalidation {
			let invalidation = {
				let mut history = lock(&self.0.history);
				let previous = history.record(change);
				TaskInvalidation {
					previous,
					revision: history.revision,
				}
			};
			let _ = self.0.events.send(Invalidation::Reset);
			invalidation
		}
	}
}
