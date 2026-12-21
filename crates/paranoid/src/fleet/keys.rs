use crate::contract::constants as c;
use crate::invalid_input::InvalidInputError;

use super::{KvKeyPrefix, LeaseKey};

/// Validated Fleet mutex key.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct MutexKey(pub(super) String);

/// Validated Fleet counter key.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CounterKey(pub(super) String);

/// Validated Fleet coalescing cache key.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CoalescingCacheKey(pub(super) String);

/// Validated Fleet topic key.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct TopicKey(pub(super) String);

/// Validated Fleet subscription key.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SubscriptionKey(pub(super) String);

/// Validated Fleet cron key.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CronKey(pub(super) String);

/// Validated Fleet semaphore key.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SemaphoreKey(pub(super) String);

/// Validated Fleet throttler key.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ThrottlerKey(pub(super) String);

/// Validated Fleet run-once key.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct OnceKey(pub(super) String);

impl MutexKey {
	/// Validates and copies a Fleet mutex key.
	pub fn new(input: impl AsRef<str>) -> Result<Self, InvalidInputError> {
		let input = input.as_ref();
		LeaseKey::from_parts([c::MUTEX_LEASE_KEY_PREFIX, input])?;
		Ok(Self(input.to_owned()))
	}

	/// Returns the validated mutex key text.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl CounterKey {
	/// Validates and copies a Fleet counter key.
	pub fn new(input: impl AsRef<str>) -> Result<Self, InvalidInputError> {
		let input = input.as_ref();
		KvKeyPrefix::from_parts([input])?;
		Ok(Self(input.to_owned()))
	}

	/// Returns the validated counter key text.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl CoalescingCacheKey {
	pub(super) fn scoped_name(&self) -> Option<&str> {
		self.0.strip_prefix(c::KEY_SEPARATOR)
	}

	/// Validates and copies a Fleet coalescing cache key.
	pub fn new(input: impl AsRef<str>) -> Result<Self, InvalidInputError> {
		let input = input.as_ref();
		KvKeyPrefix::from_parts([input])?;
		Ok(Self(input.to_owned()))
	}

	/// Returns the validated cache key text.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl TopicKey {
	pub(crate) fn scoped(storage_name: String) -> Self {
		debug_assert!(storage_name.starts_with(c::KEY_SEPARATOR));
		Self(storage_name)
	}

	/// Validates and copies a Fleet topic key.
	pub fn new(input: impl AsRef<str>) -> Result<Self, InvalidInputError> {
		let input = input.as_ref();
		KvKeyPrefix::from_parts([input])?;
		Ok(Self(input.to_owned()))
	}

	/// Returns the validated topic key text.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl SubscriptionKey {
	/// Validates and copies a Fleet subscription key.
	pub fn new(input: impl AsRef<str>) -> Result<Self, InvalidInputError> {
		let input = input.as_ref();
		KvKeyPrefix::from_parts([input])?;
		Ok(Self(input.to_owned()))
	}

	/// Returns the validated subscription key text.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl CronKey {
	/// Validates and copies a Fleet cron key.
	pub fn new(input: impl AsRef<str>) -> Result<Self, InvalidInputError> {
		let input = input.as_ref();
		LeaseKey::from_parts([c::CRON_LEASE_KEY_PREFIX, input])?;
		Ok(Self(input.to_owned()))
	}

	/// Returns the validated cron key text.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl SemaphoreKey {
	/// Validates and copies a Fleet semaphore key.
	pub fn new(input: impl AsRef<str>) -> Result<Self, InvalidInputError> {
		let input = input.as_ref();
		KvKeyPrefix::from_parts([input])?;
		Ok(Self(input.to_owned()))
	}

	/// Returns the validated semaphore key text.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl ThrottlerKey {
	/// Validates and copies a Fleet throttler key.
	pub fn new(input: impl AsRef<str>) -> Result<Self, InvalidInputError> {
		let input = input.as_ref();
		KvKeyPrefix::from_parts([input])?;
		Ok(Self(input.to_owned()))
	}

	/// Returns the validated throttler key text.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl OnceKey {
	/// Validates and copies a Fleet run-once key.
	pub fn new(input: impl AsRef<str>) -> Result<Self, InvalidInputError> {
		let input = input.as_ref();
		KvKeyPrefix::from_parts([input])?;
		Ok(Self(input.to_owned()))
	}

	/// Returns the validated run-once key text.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}
