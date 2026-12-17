use super::{DependencyKey, Invalidation, MAX_EVIDENCE_BYTES, ReadSet, within_budget};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tokio::sync::broadcast;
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
	pub source_micros: Option<i64>,
	pub issued_request: u64,
	pub verified_request: u64,
}

impl History {
	pub fn current(&self, reads: &ReadSet, as_child: bool) -> bool {
		if reads.since < self.floor
			|| reads.expires_at().is_some_and(|at| at <= Instant::now())
			|| reads
				.expires_at_source_micros()
				.is_some_and(|at| self.source_micros.is_none_or(|now| now >= at))
			|| reads
				.keys()
				.iter()
				.any(|key| self.changed(&Change::Key(key.clone()), reads.since))
		{
			return false;
		}
		#[cfg(feature = "tasks")]
		for (input, last_task_check) in reads.tasks.iter().map(|&input| (input, reads.since)).chain(
			reads
				.origin
				.iter()
				.filter(|_| as_child)
				.map(|origin| (origin.input, origin.last_task_check())),
		) {
			if self.changed(&Change::Input(input), reads.since)
				|| self.changed(&Change::Task(input.task), last_task_check)
			{
				return false;
			}
		}
		#[cfg(not(feature = "tasks"))]
		let _ = as_child;
		true
	}

	fn changed(&self, change: &Change, since: u64) -> bool {
		self.changes.get(change).is_some_and(|at| *at > since)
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

	pub fn reset(&mut self) {
		self.forget_changes();
		self.verified_request = 0;
		self.checked_at = None;
		self.checkpoint = None;
		self.source_micros = None;
	}

	fn forget_changes(&mut self) {
		self.changes.clear();
		self.by_revision.clear();
		self.key_bytes = 0;
		self.revision = increment(self.revision);
		self.floor = self.revision;
	}

	pub fn advance(
		&mut self,
		checked_at: Instant,
		keys: &[DependencyKey],
		proof: Option<SourceCheckpoint>,
		events: &broadcast::Sender<Invalidation>,
	) {
		if checked_at > Instant::now() || self.checked_at.is_some_and(|prev| checked_at < prev) {
			self.reset();
			let _ = events.send(Invalidation::Reset);
			return;
		}
		if let (Some(previous), Some(next)) = (self.source_micros, &proof)
			&& next.source_micros < previous
		{
			self.reset();
			let _ = events.send(Invalidation::Reset);
		}
		self.invalidate(keys, events);
		self.checked_at = Some(checked_at);
		self.source_micros = proof.as_ref().map(|proof| proof.source_micros);
		self.checkpoint = proof.and_then(|SourceCheckpoint { bytes, .. }| {
			(!bytes.is_empty() && bytes.len() <= MAX_EVIDENCE_BYTES).then(|| bytes.into())
		});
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
