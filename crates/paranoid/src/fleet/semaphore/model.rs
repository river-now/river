use crate::fleet::supervisor::ClaimContext;
use crate::fleet::{HolderId, SemaphoreKey};

/// A cloneable, non-secret description of an acquired Semaphore slot.
///
/// A guarded task receives this snapshot instead of the private capability so that the task
/// cannot release the slot prematurely.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SemaphoreClaimSnapshot {
	pub(super) semaphore_key: SemaphoreKey,
	pub(super) slot_index: u32,
	pub(super) holder_id: HolderId,
}

/// Current Semaphore status at one database clock reading.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SemaphoreStatus {
	pub(super) current_count: u64,
	pub(super) capacity: u32,
}

impl SemaphoreClaimSnapshot {
	/// Returns the semaphore key.
	pub fn semaphore_key(&self) -> &SemaphoreKey {
		&self.semaphore_key
	}

	/// Returns the zero-based slot index.
	pub fn slot_index(&self) -> u32 {
		self.slot_index
	}

	/// Returns the diagnostic holder identifier.
	pub fn holder_id(&self) -> &HolderId {
		&self.holder_id
	}
}

impl ClaimContext<SemaphoreClaimSnapshot> {
	/// Returns the diagnostic slot and holder snapshot (grants no authority).
	pub fn snapshot(&self) -> &SemaphoreClaimSnapshot {
		self.claim()
	}
}

impl SemaphoreStatus {
	/// Returns the current count of live slots.
	pub fn current_count(&self) -> u64 {
		self.current_count
	}

	/// Returns the configured maximum slot count.
	pub fn capacity(&self) -> u32 {
		self.capacity
	}
}
