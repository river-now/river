use super::{
	Coherence, DependencyKey, Invalidation, MAX_EVIDENCE_BYTES, ReadSet, lock, within_budget,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::{Notify, broadcast};
use tokio::time::Instant;

// A single slot per distinct changed key, with a conservative floor for
// discarded slots. Repeated hot writes never append permanent tombstones.
const MAX_CHANGES: usize = 8192;
const MAX_KEY_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Change {
	Key(DependencyKey),
	#[cfg(feature = "tasks")]
	Input(super::TaskInput),
	#[cfg(feature = "tasks")]
	Task(super::RuntimeTask),
}

impl Change {
	fn byte_len(&self) -> usize {
		match self {
			Self::Key(key) => key.as_bytes().len(),
			#[cfg(feature = "tasks")]
			_ => 0,
		}
	}
}

pub(super) struct SourceCheckpoint {
	pub bytes: Vec<u8>,
	pub source_micros: i64,
}

/// A local estimate of a source expiration. Every representable instant
/// precedes an expiration beyond the local clock's range.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum LocalDeadline {
	/// The local clock can represent this deadline.
	At(Instant),
	/// The source expiry exceeds the local clock's range. A later source
	/// check may bring it into range or invalidate the clock.
	BeyondRange,
}

impl LocalDeadline {
	/// Estimate a source deadline from the start of the clock check and
	/// the remaining lifetime that the source reported.
	pub fn after(checked_at: Instant, remaining: Duration) -> Self {
		checked_at
			.checked_add(remaining)
			.map_or(Self::BeyondRange, Self::At)
	}

	/// Whether the local clock has reached this exclusive deadline.
	pub fn has_elapsed(self) -> bool {
		Self::At(Instant::now()) >= self
	}

	/// The instant at which a Tokio timer can signal this deadline. A
	/// representable instant can still exceed the timer's range because
	/// Tokio rounds up to a whole millisecond. Keep checking the exact
	/// deadline and following source changes even when no timer fits.
	pub fn timer_instant(self) -> Option<Instant> {
		let Self::At(at) = self else {
			return None;
		};
		at.checked_add(Duration::from_millis(1)).map(|_| at)
	}
}

// A checkpoint can shorten the same deadline again before the next poll.
struct TrackedDeadline {
	expiry_micros: i64,
	limit: LocalDeadline,
	waiting: Option<Weak<ExpirationRegistration>>,
}

pub(super) struct ExpirationRegistration {
	source: Coherence,
	id: u64,
	pub changed: Notify,
}

impl Drop for ExpirationRegistration {
	fn drop(&mut self) {
		lock(&self.source.0.history).deadlines.remove(&self.id);
	}
}

/// A source-clock deadline with an optional local upper bound. Clones share one
/// registration. Dropping the last handle releases the registration.
#[derive(Clone)]
pub struct SourceExpiration {
	unix_micros: i64,
	state: ExpirationState,
}

#[derive(Clone)]
enum ExpirationState {
	Unavailable,
	Expired(Instant),
	Active {
		registration: Arc<ExpirationRegistration>,
		handle_limit: LocalDeadline,
	},
}

impl SourceExpiration {
	pub(super) fn track(source: &Coherence, unix_micros: i64, limit: Option<Instant>) -> Self {
		let mut history = lock(&source.0.history);
		let state = match history
			.source_expiration(unix_micros)
			.map(|estimate| limit.map_or(estimate, |at| estimate.min(LocalDeadline::At(at))))
		{
			None => ExpirationState::Unavailable,
			Some(LocalDeadline::At(at)) if at <= Instant::now() => ExpirationState::Expired(at),
			Some(limit) => {
				let id = increment(history.last_deadline_id);
				history.last_deadline_id = id;
				history.deadlines.insert(
					id,
					TrackedDeadline {
						expiry_micros: unix_micros,
						limit,
						waiting: None,
					},
				);
				ExpirationState::Active {
					registration: Arc::new(ExpirationRegistration {
						source: source.clone(),
						id,
						changed: Notify::new(),
					}),
					handle_limit: limit,
				}
			}
		};
		Self { unix_micros, state }
	}

	/// The requested source-clock expiration in Unix microseconds.
	pub fn unix_micros(&self) -> i64 {
		self.unix_micros
	}

	/// Tighten the local ceiling of this handle and its future clones.
	/// Existing clones keep their own ceilings and share the same clock updates.
	pub fn limit_to(&mut self, limit: Instant) {
		match &mut self.state {
			ExpirationState::Unavailable => {}
			ExpirationState::Expired(at) => *at = (*at).min(limit),
			ExpirationState::Active { handle_limit, .. } => {
				*handle_limit = (*handle_limit).min(LocalDeadline::At(limit));
			}
		}
	}

	/// The earliest observed local estimate, including a deadline that had
	/// already passed at registration. Clock unavailability returns `None`.
	pub fn deadline(&self) -> Option<LocalDeadline> {
		match &self.state {
			ExpirationState::Unavailable => None,
			ExpirationState::Expired(at) => Some(LocalDeadline::At(*at)),
			ExpirationState::Active {
				registration,
				handle_limit,
			} => {
				let history = lock(&registration.source.0.history);
				let entry = history.deadlines.get(&registration.id)?;
				Some(entry.limit.min(*handle_limit))
			}
		}
	}

	/// Wait for expiration or loss of the source clock without refreshing it.
	/// When no local timer can represent the deadline, only a source update
	/// can wake this wait. Check authority again before using any protected result.
	pub async fn wait(self) {
		let ExpirationState::Active {
			registration,
			handle_limit,
		} = self.state
		else {
			return;
		};
		loop {
			// Register before checking the deadline. Any intervening update
			// either shortens the deadline here or wakes this wait.
			let changed = registration.changed.notified();
			let limit = {
				let mut history = lock(&registration.source.0.history);
				let Some(entry) = history.deadlines.get_mut(&registration.id) else {
					return;
				};
				entry
					.waiting
					.get_or_insert_with(|| Arc::downgrade(&registration));
				entry.limit.min(handle_limit)
			};
			if limit.has_elapsed() {
				return;
			}
			if let Some(at) = limit.timer_instant() {
				if tokio::time::timeout_at(at, changed).await.is_err() {
					return;
				}
			} else {
				changed.await;
			}
		}
	}
}

struct ClockSample {
	checked_at: Instant,
	unix_micros: i64,
}

impl ClockSample {
	fn estimate(&self, expiry_micros: i64) -> LocalDeadline {
		if expiry_micros <= self.unix_micros {
			return LocalDeadline::At(self.checked_at);
		}
		let remaining_micros = expiry_micros.abs_diff(self.unix_micros);
		LocalDeadline::after(self.checked_at, Duration::from_micros(remaining_micros))
	}
}

#[derive(Default)]
pub(super) struct History {
	pub revision: u64,
	#[cfg(feature = "tasks")]
	pub barrier: u64,
	floor: u64,
	changes: HashMap<Change, u64>,
	by_revision: BTreeMap<u64, Change>,
	key_bytes: usize,
	pub checked_at: Option<Instant>,
	pub checkpoint: Option<Arc<[u8]>>,
	pub checkpoint_order: u64,
	source_micros: Option<i64>,
	// Checkpoint order can come from a child without an expiry. Only a
	// source-clock dependency requires continuity through the entire read.
	pub clock_epoch: u64,
	last_deadline_id: u64,
	deadlines: BTreeMap<u64, TrackedDeadline>,
	pub issued_request: u64,
	pub verified_request: u64,
}

impl History {
	pub fn source_expiration(&self, unix_micros: i64) -> Option<LocalDeadline> {
		let sample = ClockSample {
			checked_at: self.checked_at?,
			unix_micros: self.source_micros?,
		};
		Some(sample.estimate(unix_micros))
	}

	fn shorten_deadlines(&mut self, sample: ClockSample) -> Vec<Weak<ExpirationRegistration>> {
		let mut wake = Vec::new();
		for wait in self.deadlines.values_mut() {
			let deadline = sample.estimate(wait.expiry_micros);
			if deadline < wait.limit {
				wait.limit = deadline;
				if let Some(active) = wait.waiting.take() {
					wake.push(active);
				}
			}
		}
		wake
	}

	fn expire_all(&mut self) -> Vec<Weak<ExpirationRegistration>> {
		std::mem::take(&mut self.deadlines)
			.into_values()
			.filter_map(|wait| wait.waiting)
			.collect()
	}

	pub fn current(&self, reads: &ReadSet) -> bool {
		let invalidated = reads.since < self.floor
			|| reads.expires_at().is_some_and(|at| at <= Instant::now())
			|| reads
				.expires_at_source_micros()
				.is_some_and(|expiry_micros| {
					reads.clock_epoch != self.clock_epoch
						|| self
							.source_micros
							.is_none_or(|now_micros| now_micros >= expiry_micros)
				})
			|| self.keys_changed(reads.keys(), reads.since);
		#[cfg(feature = "tasks")]
		let invalidated = invalidated
			|| reads
				.tasks
				.iter()
				.map(|&input| (input, reads.since))
				.chain(
					reads
						.origin
						.iter()
						.map(|origin| (origin.input, origin.last_task_check())),
				)
				.any(|(input, last_task_check)| {
					self.changed(&Change::Input(input), reads.since)
						|| self.changed(&Change::Task(input.task), last_task_check)
				});
		!invalidated
	}

	fn changed(&self, change: &Change, since: u64) -> bool {
		self.changes.get(change).is_some_and(|at| *at > since)
	}

	pub(super) fn keys_changed(&self, keys: &[DependencyKey], since: u64) -> bool {
		keys.iter()
			.any(|key| self.changed(&Change::Key(key.clone()), since))
	}

	pub fn request_refresh(&mut self) -> u64 {
		self.issued_request = increment(self.issued_request);
		self.issued_request
	}

	pub fn verify_refresh(&mut self, issued: u64, started: Instant) -> bool {
		if self.checked_at.is_none_or(|at| at < started) {
			return false;
		}
		self.verified_request = issued;
		#[cfg(feature = "tasks")]
		{
			self.barrier = increment(self.barrier);
		}
		true
	}

	pub fn reset(&mut self) -> Vec<Weak<ExpirationRegistration>> {
		self.forget_changes();
		self.verified_request = 0;
		self.checked_at = None;
		self.checkpoint = None;
		self.source_micros = None;
		self.expire_all()
	}

	fn forget_changes(&mut self) {
		self.changes.clear();
		self.by_revision.clear();
		self.key_bytes = 0;
		self.revision = increment(self.revision);
		self.floor = self.revision;
	}

	// Wake tasks only after releasing the history lock.
	pub fn advance(
		&mut self,
		checked_at: Instant,
		keys: &[DependencyKey],
		proof: Option<SourceCheckpoint>,
		events: &broadcast::Sender<Invalidation>,
	) -> Vec<Weak<ExpirationRegistration>> {
		if checked_at > Instant::now() || self.checked_at.is_some_and(|prev| checked_at < prev) {
			let wake = self.reset();
			let _ = events.send(Invalidation::Reset);
			return wake;
		}
		let wake = match (self.checked_at.zip(self.source_micros), &proof) {
			(Some(_), None) => {
				self.clock_epoch = increment(self.clock_epoch);
				self.expire_all()
			}
			(Some((_, previous_micros)), Some(next)) if next.source_micros < previous_micros => {
				let wake = self.reset();
				let _ = events.send(Invalidation::Reset);
				wake
			}
			(Some((previous_check, previous_micros)), Some(next))
				if checked_at.duration_since(previous_check)
					< Duration::from_micros(next.source_micros.abs_diff(previous_micros)) =>
			{
				self.shorten_deadlines(ClockSample {
					checked_at,
					unix_micros: next.source_micros,
				})
			}
			_ => Vec::new(),
		};
		self.invalidate(keys, events);
		self.checked_at = Some(checked_at);
		self.source_micros = proof.as_ref().map(|proof| proof.source_micros);
		// Two source checks can have identical times and no intervening local changes.
		self.checkpoint_order = increment(self.checkpoint_order);
		self.checkpoint = proof.and_then(|SourceCheckpoint { bytes, .. }| {
			(!bytes.is_empty() && bytes.len() <= MAX_EVIDENCE_BYTES).then(|| bytes.into())
		});
		wake
	}

	pub fn invalidate(&mut self, keys: &[DependencyKey], events: &broadcast::Sender<Invalidation>) {
		if keys.is_empty() {
			return;
		}
		if !within_budget(keys) {
			self.forget_changes();
			let _ = events.send(Invalidation::Reset);
			return;
		}
		for key in keys {
			self.record(Change::Key(key.clone()));
		}
		if events.receiver_count() != 0 {
			let _ = events.send(Invalidation::Keys(keys.into()));
		}
	}

	pub fn record(&mut self, change: Change) -> u64 {
		self.revision = increment(self.revision);
		let previous = self.changes.insert(change.clone(), self.revision);
		if let Some(previous) = previous {
			self.by_revision.remove(&previous);
		} else {
			self.key_bytes += change.byte_len();
		}
		self.by_revision.insert(self.revision, change);
		while self.changes.len() > MAX_CHANGES || self.key_bytes > MAX_KEY_BYTES {
			let (revision, removed) = self.by_revision.pop_first().expect("nonempty history");
			self.key_bytes -= removed.byte_len();
			self.changes.remove(&removed);
			self.floor = revision;
		}
		previous.unwrap_or_default()
	}
}

fn increment(current: u64) -> u64 {
	current
		.checked_add(1)
		.expect("coherence revision space exhausted")
}
