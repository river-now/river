//! Shared record identity, timestamp, metadata, and versioned state schema types.

mod batch;
pub(crate) use batch::index_record_keys;
pub use batch::{MAX_MANY_RECORD_ENTRIES, check_many_record_keys};
pub mod key_parts;
pub mod state_schema;

pub use primitives_rs::db::records::{
	RecordIdentity, RecordIdentityError, RecordKey, RecordNamespace,
};

/// A signed Unix timestamp in microseconds derived from PostgreSQL's database clock.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct StateTimestampMicros(i64);

impl StateTimestampMicros {
	/// Constructs a timestamp from its signed Unix microsecond value.
	pub const fn new(value: i64) -> Self {
		Self(value)
	}

	/// Returns the signed Unix microsecond value.
	pub const fn as_i64(self) -> i64 {
		self.0
	}
}

/// A record's expiry and modification time stored beside its value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecordMetadata {
	/// The time at which the record expires, or `None` when the record does not expire. A record
	/// is live while the database clock is strictly less than `expires_at`.
	pub expires_at: Option<StateTimestampMicros>,
	/// The database time of the record's last write, `touch`, `set_ttl`, or `expire`.
	pub updated_at: StateTimestampMicros,
}

impl RecordMetadata {
	/// Returns whether this record is live at `timestamp`.
	pub(crate) fn is_live_at(self, timestamp: StateTimestampMicros) -> bool {
		self.expires_at.is_none_or(|expiry| timestamp < expiry)
	}
}

/// A record's metadata and the database clock at one read, without reading the value body.
///
/// An expired record still has its metadata until cleanup removes it. An absent record has no
/// metadata, and the observation still carries the database clock of the read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecordHeaderObservation {
	metadata: Option<RecordMetadata>,
	observed_at: StateTimestampMicros,
}

impl RecordHeaderObservation {
	pub(crate) fn new(metadata: Option<RecordMetadata>, observed_at: StateTimestampMicros) -> Self {
		Self {
			metadata,
			observed_at,
		}
	}

	/// Returns the record's metadata, including an expired record's metadata, or `None` when no
	/// row exists.
	pub fn metadata(&self) -> Option<RecordMetadata> {
		self.metadata
	}

	/// Returns the database clock of the read.
	pub fn observed_at(&self) -> StateTimestampMicros {
		self.observed_at
	}

	/// Returns whether the record was live at the read's database clock.
	pub fn is_live(&self) -> bool {
		self.metadata
			.is_some_and(|metadata| metadata.is_live_at(self.observed_at))
	}
}

/// Totals of committed batches during an expired-record cleanup run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecordExpiredCleanupCommitted {
	deleted_count: u64,
	batch_count: u64,
}

impl RecordExpiredCleanupCommitted {
	pub(crate) fn empty() -> Self {
		Self {
			deleted_count: 0,
			batch_count: 0,
		}
	}

	pub(crate) fn advance(self, deleted: usize) -> Option<Self> {
		Some(Self {
			deleted_count: self
				.deleted_count
				.checked_add(u64::try_from(deleted).ok()?)?,
			batch_count: self.batch_count.checked_add(1)?,
		})
	}

	/// Returns the total number of deleted records across committed batches.
	pub fn deleted_count(self) -> u64 {
		self.deleted_count
	}

	/// Returns the number of committed batches.
	pub fn batch_count(self) -> u64 {
		self.batch_count
	}
}
