use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;
use std::sync::Arc;

use tokio::time::Instant;

use super::runtime::RunId;
use super::task::{RetentionLimit, RunningEntry};

/// Running work and retained successful results for one task in one runtime.
///
/// Each lookup and each insertion first removes every result that has expired,
/// so an expired result leaves without a lookup of its own input. A result
/// enters and leaves the expiry index once, so the removal adds logarithmic
/// work for each result to the lookup or insertion that removes it.
pub(super) struct SharedCache<Input, Output, Failure> {
	values: HashMap<Arc<Input>, SharedEntry<Output, Failure>>,
	by_use: BTreeMap<u64, Arc<Input>>,
	by_expiry: BTreeMap<ExpiryKey, Arc<Input>>,
	next_use: u64,
}

/// Orders results by expiry. The insertion's use number makes the key unique.
type ExpiryKey = (Instant, u64);

struct RetainedResult<Output> {
	value: Arc<Output>,
	expiry_key: Option<ExpiryKey>,
	used_at: u64,
}

/// Retention replaces the running registration atomically. Subsequent
/// expiration or eviction cannot expose the completed run as joinable again.
enum SharedEntry<Output, Failure> {
	Running(RunningEntry<Output, Failure>),
	Retained(RetainedResult<Output>),
}

/// Discard application keys and results only after releasing the cache lock.
/// Their destructors may access tasks in the same runtime.
pub(super) type Removed<Input, Output> = (Arc<Input>, Option<Arc<Output>>);

impl<Output, Failure> SharedEntry<Output, Failure> {
	fn unlink<Input>(
		self,
		key: Arc<Input>,
		by_use: &mut BTreeMap<u64, Arc<Input>>,
		by_expiry: &mut BTreeMap<ExpiryKey, Arc<Input>>,
	) -> Removed<Input, Output> {
		let value = match self {
			Self::Retained(retained) => {
				by_use.remove(&retained.used_at);
				if let Some(expiry_key) = retained.expiry_key {
					by_expiry.remove(&expiry_key);
				}
				Some(retained.value)
			}
			Self::Running(_) => None,
		};
		(key, value)
	}
}

impl<Input: Eq + Hash, Output, Failure> SharedCache<Input, Output, Failure> {
	pub(crate) fn new() -> Self {
		Self {
			values: HashMap::new(),
			by_use: BTreeMap::new(),
			by_expiry: BTreeMap::new(),
			next_use: 0,
		}
	}

	pub(super) fn get_retained(
		&mut self,
		input: &Input,
		now: Instant,
		removed: &mut Vec<Removed<Input, Output>>,
	) -> (Option<Arc<Output>>, usize) {
		let expired = self.remove_expired(now, removed);
		let Some(SharedEntry::Retained(entry)) = self.values.get_mut(input) else {
			return (None, expired);
		};
		let used_at = self.next_use;
		self.next_use = used_at
			.checked_add(1)
			.expect("retention use identifiers exhausted");
		let key = self
			.by_use
			.remove(&entry.used_at)
			.expect("retained result has a recency entry");
		entry.used_at = used_at;
		self.by_use.insert(used_at, key);
		(Some(Arc::clone(&entry.value)), expired)
	}

	pub(super) fn retain_result(
		&mut self,
		run_id: RunId,
		insertion: RetainedResultInsertion<'_, Input, Output>,
		removed: &mut Vec<Removed<Input, Output>>,
	) -> Option<(usize, usize)> {
		let RetainedResultInsertion {
			input,
			value,
			now,
			expires_at,
			limit,
		} = insertion;
		let (key, SharedEntry::Running(running)) = self.values.get_key_value(input)? else {
			return None;
		};
		if running.run_id != run_id {
			return None;
		}
		let key = Arc::clone(key);
		let expired = self.remove_expired(now, removed);
		let used_at = self.next_use;
		self.next_use = used_at
			.checked_add(1)
			.expect("retention use identifiers exhausted");
		let expiry_key = expires_at.map(|expiry| (expiry, used_at));
		*self
			.values
			.get_mut(input)
			.expect("running entries do not expire") = SharedEntry::Retained(RetainedResult {
			value,
			expiry_key,
			used_at,
		});
		if let Some(expiry) = expiry_key {
			self.by_expiry.insert(expiry, Arc::clone(&key));
		}
		self.by_use.insert(used_at, key);
		let mut evicted = 0;
		if let RetentionLimit::Bounded(limit) = limit {
			while self.by_use.len() > limit.get() {
				let oldest = Arc::clone(
					self.by_use
						.first_key_value()
						.expect("nonempty recency index")
						.1,
				);
				removed.push(self.remove(&oldest).expect("recency entry has a result"));
				evicted += 1;
			}
		}
		Some((expired, evicted))
	}

	pub(super) fn remove(&mut self, input: &Input) -> Option<Removed<Input, Output>> {
		let (key, entry) = self.values.remove_entry(input)?;
		Some(entry.unlink(key, &mut self.by_use, &mut self.by_expiry))
	}

	pub(super) fn remove_where(
		&mut self,
		mut predicate_fn: impl FnMut(&Input) -> bool,
		removed: &mut Vec<Removed<Input, Output>>,
	) {
		// Complete each removal before invoking the predicate again, even
		// when a later predicate invocation unwinds.
		for (key, entry) in self.values.extract_if(|input, _| predicate_fn(input)) {
			removed.push(entry.unlink(key, &mut self.by_use, &mut self.by_expiry));
		}
	}

	pub(super) fn running(&self, input: &Input) -> Option<&RunningEntry<Output, Failure>> {
		match self.values.get(input)? {
			SharedEntry::Running(running) => Some(running),
			SharedEntry::Retained(_) => None,
		}
	}

	pub(super) fn start_run(&mut self, input: Input, running: RunningEntry<Output, Failure>) {
		let prior = self
			.values
			.insert(Arc::new(input), SharedEntry::Running(running));
		debug_assert!(!matches!(prior, Some(SharedEntry::Retained(_))));
	}

	pub(super) fn remove_running(
		&mut self,
		input: &Input,
		run_id: RunId,
	) -> Option<Removed<Input, Output>> {
		if self.running(input)?.run_id == run_id {
			self.remove(input)
		} else {
			None
		}
	}

	fn remove_expired(&mut self, now: Instant, removed: &mut Vec<Removed<Input, Output>>) -> usize {
		let mut count = 0;
		while let Some(((expires_at, _), input)) = self.by_expiry.first_key_value()
			&& *expires_at <= now
		{
			let input = Arc::clone(input);
			removed.push(self.remove(&input).expect("expiry entry has a result"));
			count += 1;
		}
		count
	}
}

/// A result to retain, and the clock reading and limit that apply to it.
pub(crate) struct RetainedResultInsertion<'a, Input, Output> {
	pub(crate) input: &'a Input,
	pub(crate) value: Arc<Output>,
	pub(crate) now: Instant,
	/// `None` when the result never expires.
	pub(crate) expires_at: Option<Instant>,
	pub(crate) limit: RetentionLimit,
}
