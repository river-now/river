//! Request and result types shared across Raw KV and Document KV operations.

use std::fmt;
use std::num::NonZeroU32;
use std::time::Duration;

use primitives_rs::id::time_sortable::SortableId;

use crate::invalid_input::InvalidInputError;
use crate::kv::raw::model::encryption::Namespace;
use crate::kv::{
	KeyLifetime, KeyPrefix, MAX_ACQUIRE_SLOT_CANDIDATES, MAX_DELETE_BATCH_SIZE, MAX_PAGE_LIMIT,
	StateTimestampMicros, Ttl,
};
use crate::records::{
	MAX_MANY_RECORD_ENTRIES, RawExpiredCleanupCommitted, RecordKey, RecordMetadata,
	RecordNamespace, check_many_record_keys,
};

// ---------------------------------------------------------------------------
// Point observations and write results
// ---------------------------------------------------------------------------

/// A live Raw record's bytes and metadata.
pub struct ObservedRawValue {
	bytes: Vec<u8>,
	metadata: RecordMetadata,
}

impl ObservedRawValue {
	pub(crate) fn new(bytes: Vec<u8>, metadata: RecordMetadata) -> Self {
		Self { bytes, metadata }
	}

	/// Returns the stored bytes.
	pub fn bytes(&self) -> &[u8] {
		&self.bytes
	}

	/// Returns the record's expiry and modification timestamps.
	pub fn metadata(&self) -> RecordMetadata {
		self.metadata
	}

	/// Consumes this value into its bytes and metadata.
	pub fn into_parts(self) -> (Vec<u8>, RecordMetadata) {
		(self.bytes, self.metadata)
	}
}

impl fmt::Debug for ObservedRawValue {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("ObservedRawValue")
			.field("byte_len", &self.bytes.len())
			.field("metadata", &self.metadata)
			.finish()
	}
}

/// Result of reading one Raw record: its live value, if any, and the database clock reading of
/// the statement.
#[derive(Debug)]
pub struct RawValueObservation {
	value: Option<ObservedRawValue>,
	observed_at: StateTimestampMicros,
}

impl RawValueObservation {
	pub(crate) fn new(value: Option<ObservedRawValue>, observed_at: StateTimestampMicros) -> Self {
		Self { value, observed_at }
	}

	/// Returns the live value, or `None` when the record is absent or expired.
	pub fn value(&self) -> Option<&ObservedRawValue> {
		self.value.as_ref()
	}

	/// Returns the database clock reading of the read.
	pub fn observed_at(&self) -> StateTimestampMicros {
		self.observed_at
	}

	/// Consumes this observation into its optional live value and database clock reading.
	pub fn into_parts(self) -> (Option<ObservedRawValue>, StateTimestampMicros) {
		(self.value, self.observed_at)
	}
}

/// Result of a Raw write: the database clock reading and stored metadata.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RawWriteResult {
	observed_at: StateTimestampMicros,
	metadata: RecordMetadata,
}

impl RawWriteResult {
	pub(crate) fn new(observed_at: StateTimestampMicros, metadata: RecordMetadata) -> Self {
		Self {
			observed_at,
			metadata,
		}
	}

	/// Returns the database time at which the write ran and computed expiration.
	pub fn observed_at(&self) -> StateTimestampMicros {
		self.observed_at
	}

	/// Returns the expiration and modification timestamps stored by the write.
	pub fn metadata(&self) -> RecordMetadata {
		self.metadata
	}
}

/// Result of a conditional write that writes only when a record is absent or expired.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConditionalRawWriteResult {
	/// The record was absent or expired, so Paranoid wrote the supplied value.
	Created(RawWriteResult),
	/// A live record already existed, so Paranoid kept it unchanged.
	Existing {
		/// Database clock reading at which the record was live.
		observed_at: StateTimestampMicros,
	},
}

/// Value presented to a `mutate_live_or_init` decision and whether it came from storage or the
/// initializer callback.
pub enum RawLiveOrInitValue<V> {
	/// A live record existed and supplied this value.
	Existing {
		/// The live record's value.
		value: V,
	},
	/// The record was absent or expired and the initializer produced this value.
	Initialized {
		/// The initialized value.
		value: V,
	},
}

impl<V> fmt::Debug for RawLiveOrInitValue<V> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct(match self {
				Self::Existing { .. } => "Existing",
				Self::Initialized { .. } => "Initialized",
			})
			.finish_non_exhaustive()
	}
}

/// Result of `mutate_live_or_init` on [`PgRaw`](crate::kv::PgRaw).
#[derive(Debug)]
pub struct RawLiveOrInitMutationResult {
	/// The bytes observed by the decision callback: either existing or initialized.
	pub value_seen: RawLiveOrInitValue<Vec<u8>>,
	/// The applied mutation outcome.
	pub outcome: crate::kv::AtomicMutationOutcome,
}

/// Computes a live record's remaining lifetime from its metadata and observation time.
pub(crate) fn compute_lifetime(
	metadata: RecordMetadata,
	observed_at: StateTimestampMicros,
) -> Option<KeyLifetime> {
	if !metadata.is_live_at(observed_at) {
		return None;
	}
	Some(match metadata.expires_at {
		None => KeyLifetime::NoExpiration,
		Some(expires_at) => {
			let micros = i128::from(expires_at.as_i64()) - i128::from(observed_at.as_i64());
			KeyLifetime::ExpiresIn(Duration::from_micros(
				u64::try_from(micros).expect("live signed timestamp difference fits u64"),
			))
		}
	})
}

// ---------------------------------------------------------------------------
// Many-record requests and results
// ---------------------------------------------------------------------------

/// One entry of a many-record Raw write.
pub struct RawSetEntry {
	/// Record key.
	pub key: RecordKey,
	/// Replacement value bytes.
	pub value: Vec<u8>,
}

/// Validated request that reads multiple Raw records in one statement.
pub struct RawManyReadRequest {
	keys: Vec<RecordKey>,
}

impl RawManyReadRequest {
	/// Validates key uniqueness and batch size without database work.
	pub fn new(keys: Vec<RecordKey>) -> Result<Self, InvalidInputError> {
		check_many_record_keys(&keys, MAX_MANY_RECORD_ENTRIES)?;
		Ok(Self { keys })
	}

	/// Returns the keys in caller request order.
	pub fn keys(&self) -> &[RecordKey] {
		&self.keys
	}

	/// Returns whether this request contains no keys.
	pub fn is_empty(&self) -> bool {
		self.keys.is_empty()
	}
}

/// Result of [`PgRaw::get_many`](crate::kv::PgRaw::get_many).
#[derive(Debug)]
pub enum RawManyReadResult {
	/// The request had no keys, so Paranoid performed no database work.
	Empty,
	/// Paranoid read every requested key at one database time.
	Observed(RawManyObservation),
}

/// Records returned by [`PgRaw::get_many`](crate::kv::PgRaw::get_many) in caller request order.
#[derive(Debug)]
pub struct RawManyObservation {
	entries: Vec<RawManyReadEntry>,
	observed_at: StateTimestampMicros,
}

impl RawManyObservation {
	pub(crate) fn new(entries: Vec<RawManyReadEntry>, observed_at: StateTimestampMicros) -> Self {
		Self {
			entries,
			observed_at,
		}
	}

	/// Returns one entry per requested key in caller request order.
	pub fn entries(&self) -> &[RawManyReadEntry] {
		&self.entries
	}

	/// Returns the database time at which the statement read the records.
	pub fn observed_at(&self) -> StateTimestampMicros {
		self.observed_at
	}

	/// Consumes this observation into its entries and database timestamp.
	pub fn into_parts(self) -> (Vec<RawManyReadEntry>, StateTimestampMicros) {
		(self.entries, self.observed_at)
	}
}

/// One requested key and its live Raw value, if any.
pub struct RawManyReadEntry {
	key: RecordKey,
	value: Option<ObservedRawValue>,
}

impl RawManyReadEntry {
	pub(crate) fn new(key: RecordKey, value: Option<ObservedRawValue>) -> Self {
		Self { key, value }
	}

	/// Returns the requested key.
	pub fn key(&self) -> &RecordKey {
		&self.key
	}

	/// Returns the live value, or `None` when absent or expired.
	pub fn value(&self) -> Option<&ObservedRawValue> {
		self.value.as_ref()
	}

	/// Consumes this entry into its key and optional live value.
	pub fn into_parts(self) -> (RecordKey, Option<ObservedRawValue>) {
		(self.key, self.value)
	}
}

impl fmt::Debug for RawManyReadEntry {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("RawManyReadEntry")
			.field("key", &self.key)
			.field("value", &self.value)
			.finish()
	}
}

/// Validated request that writes multiple Raw records in one set-based statement.
pub struct RawManySetRequest {
	keys: Vec<RecordKey>,
	values: Vec<Vec<u8>>,
	ttl: Ttl,
}

impl RawManySetRequest {
	/// Validates key uniqueness and batch size without database work.
	pub fn new(entries: Vec<RawSetEntry>, ttl: Ttl) -> Result<Self, InvalidInputError> {
		let (keys, values): (Vec<_>, Vec<_>) = entries
			.into_iter()
			.map(|entry| (entry.key, entry.value))
			.unzip();
		check_many_record_keys(&keys, MAX_MANY_RECORD_ENTRIES)?;
		Ok(Self { keys, values, ttl })
	}

	/// Returns the keys in caller request order.
	pub fn keys(&self) -> &[RecordKey] {
		&self.keys
	}

	/// Returns whether this request has no entries.
	pub fn is_empty(&self) -> bool {
		self.keys.is_empty()
	}

	/// Returns the TTL shared by every written entry.
	pub fn ttl(&self) -> Ttl {
		self.ttl
	}

	pub(crate) fn into_parts(self) -> (Vec<RecordKey>, Vec<Vec<u8>>, Ttl) {
		(self.keys, self.values, self.ttl)
	}
}

/// Result of [`PgRaw::set_many`](crate::kv::PgRaw::set_many).
#[derive(Debug)]
pub enum RawManyWriteResult {
	/// The request had no entries, so Paranoid performed no database work.
	Empty,
	/// Paranoid wrote every entry in one statement.
	Written {
		/// Number of written records.
		count: usize,
		/// Database clock reading and metadata shared by every written entry.
		outcome: RawWriteResult,
	},
}

// ---------------------------------------------------------------------------
// Prefix selection, live count, and paging
// ---------------------------------------------------------------------------

/// Count of live records in a selection observed in one statement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecordLiveCount {
	count: u64,
	observed_at: StateTimestampMicros,
}

impl RecordLiveCount {
	pub(crate) fn new(count: u64, observed_at: StateTimestampMicros) -> Self {
		Self { count, observed_at }
	}

	/// Returns the number of live records.
	pub fn count(&self) -> u64 {
		self.count
	}

	/// Returns the database time at which the count ran.
	pub fn observed_at(&self) -> StateTimestampMicros {
		self.observed_at
	}
}

/// Nonempty key prefix for Raw or Document range operations.
///
/// Use [`RecordKeySelection::All`] to address a whole namespace.
#[derive(Clone, Eq, PartialEq)]
pub struct RecordKeyPrefix(Vec<u8>);

impl RecordKeyPrefix {
	/// Constructs a key prefix from nonempty bytes.
	pub fn new(bytes: Vec<u8>) -> Result<Self, InvalidInputError> {
		if bytes.is_empty() {
			return Err(InvalidInputError::new(
				"prefix",
				"key prefix must not be empty; use RecordKeySelection::All for a whole namespace",
			));
		}
		Ok(Self(bytes))
	}

	/// Returns the prefix bytes.
	pub fn as_bytes(&self) -> &[u8] {
		&self.0
	}

	/// Returns the smallest byte sequence strictly greater than every key with this prefix, if
	/// one exists.
	pub(crate) fn exclusive_upper_bound(&self) -> Option<Vec<u8>> {
		primitives_rs::bytes::prefix_range::exclusive_upper_bound(&self.0)
	}
}

impl From<&KeyPrefix> for RecordKeyPrefix {
	fn from(prefix: &KeyPrefix) -> Self {
		Self::new(prefix.as_str().as_bytes().to_vec()).expect("KeyPrefix is always nonempty")
	}
}

impl fmt::Debug for RecordKeyPrefix {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("RecordKeyPrefix")
			.field("byte_len", &self.0.len())
			.finish()
	}
}

/// Key selection covering either a whole namespace or keys starting with a nonempty prefix.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RecordKeySelection {
	/// Every key in the namespace.
	All,
	/// Every key starting with the given prefix.
	Prefix(RecordKeyPrefix),
}

impl RecordKeySelection {
	/// Returns whether this selection covers `key`.
	pub fn contains(&self, key: &RecordKey) -> bool {
		match self {
			Self::All => true,
			Self::Prefix(prefix) => key.as_bytes().starts_with(prefix.as_bytes()),
		}
	}

	/// Returns the selected prefix, or `None` for the whole namespace.
	pub fn prefix(&self) -> Option<&RecordKeyPrefix> {
		match self {
			Self::All => None,
			Self::Prefix(prefix) => Some(prefix),
		}
	}
}

/// Controls whether a page includes expired rows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordPageVisibility {
	/// Include only records that are live at the statement's database clock reading.
	Live,
	/// Include every stored record, both live and expired.
	AllValued,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum RecordDomain {
	Raw(Namespace),
	Document(RecordNamespace),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RecordContext {
	pub(crate) installation_id: SortableId,
	pub(crate) domain: RecordDomain,
}

/// Continuation position after the last examined key, even when every record expired.
///
/// A cursor is valid only for the same installation
/// and matching domain, namespace, selection, and visibility.
#[derive(Clone)]
pub struct RecordPageCursor {
	context: RecordContext,
	selection: RecordKeySelection,
	visibility: RecordPageVisibility,
	after: RecordKey,
}

impl RecordPageCursor {
	/// Returns the last key that the previous page examined.
	pub fn after_key(&self) -> &RecordKey {
		&self.after
	}
}

impl fmt::Debug for RecordPageCursor {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("RecordPageCursor")
			.field("visibility", &self.visibility)
			.finish_non_exhaustive()
	}
}

/// Validated request for one page of keys or raw values.
///
/// The candidate limit counts keys before the visibility filter. The payload
/// budget counts the bytes in returned keys and, for value pages, their values.
/// Metadata, cursor bytes, database work, and allocation overhead are separate.
/// A zero budget permits empty payloads. Either limit can change between pages.
/// Follow the cursor even on an empty page. Each page uses a new snapshot.
#[derive(Clone)]
pub struct RecordPageRequest {
	selection: RecordKeySelection,
	visibility: RecordPageVisibility,
	cursor: Option<RecordPageCursor>,
	limit: NonZeroU32,
	max_payload_size: usize,
}

impl RecordPageRequest {
	/// Validates selection, limit, and cursor compatibility without database work.
	pub fn new(
		selection: RecordKeySelection,
		visibility: RecordPageVisibility,
		cursor: Option<RecordPageCursor>,
		limit: NonZeroU32,
		max_payload_size: usize,
	) -> Result<Self, InvalidInputError> {
		if limit.get() > MAX_PAGE_LIMIT {
			return Err(InvalidInputError::new(
				"limit",
				format!(
					"page limit {} exceeds maximum of {MAX_PAGE_LIMIT}",
					limit.get()
				),
			));
		}
		if let Some(cursor) = &cursor {
			if cursor.selection != selection || cursor.visibility != visibility {
				return Err(InvalidInputError::new(
					"cursor",
					"page cursor came from another installation, namespace, selection, or visibility",
				));
			}
			if !selection.contains(&cursor.after) {
				return Err(InvalidInputError::new(
					"cursor",
					"page cursor is outside the requested prefix",
				));
			}
		}
		Ok(Self {
			selection,
			visibility,
			cursor,
			limit,
			max_payload_size,
		})
	}

	/// Returns the key selection.
	pub fn selection(&self) -> &RecordKeySelection {
		&self.selection
	}

	/// Returns the visibility filter.
	pub fn visibility(&self) -> RecordPageVisibility {
		self.visibility
	}

	/// Returns the key after which this page resumes, if any.
	pub fn after_key(&self) -> Option<&RecordKey> {
		self.cursor.as_ref().map(RecordPageCursor::after_key)
	}

	/// Returns the maximum combined size of the returned keys and values in bytes.
	pub fn max_payload_size(&self) -> usize {
		self.max_payload_size
	}

	/// Returns the maximum number of keys to examine before applying the visibility filter.
	pub fn limit(&self) -> NonZeroU32 {
		self.limit
	}

	pub(crate) fn require_context(&self, context: &RecordContext) -> Result<(), InvalidInputError> {
		if self
			.cursor
			.as_ref()
			.is_some_and(|cursor| cursor.context != *context)
		{
			return Err(InvalidInputError::new(
				"cursor",
				"page cursor came from another installation, namespace, selection, or visibility",
			));
		}
		Ok(())
	}

	pub(crate) fn continuation(
		&self,
		context: RecordContext,
		after: RecordKey,
	) -> RecordPageCursor {
		RecordPageCursor {
			context,
			selection: self.selection.clone(),
			visibility: self.visibility,
			after,
		}
	}
}

/// A raw record with its key, bytes, and metadata.
pub struct RawValuePageEntry {
	key: RecordKey,
	bytes: Vec<u8>,
	metadata: RecordMetadata,
}

impl RawValuePageEntry {
	pub(crate) fn new(key: RecordKey, bytes: Vec<u8>, metadata: RecordMetadata) -> Self {
		Self {
			key,
			bytes,
			metadata,
		}
	}

	/// Returns the record key.
	pub fn key(&self) -> &RecordKey {
		&self.key
	}

	/// Returns the stored bytes.
	pub fn bytes(&self) -> &[u8] {
		&self.bytes
	}

	/// Returns the record metadata.
	pub fn metadata(&self) -> RecordMetadata {
		self.metadata
	}

	/// Consumes this entry into its key, bytes, and metadata.
	pub fn into_parts(self) -> (RecordKey, Vec<u8>, RecordMetadata) {
		(self.key, self.bytes, self.metadata)
	}
}

impl fmt::Debug for RawValuePageEntry {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("RawValuePageEntry")
			.field("key", &self.key)
			.finish_non_exhaustive()
	}
}

/// The result of a bounded page read.
#[derive(Debug)]
pub enum RecordPageOutcome<T> {
	/// The entries that fit both limits, in bytewise key order.
	Page(RecordPage<T>),
	/// The first visible record exceeds the entire budget. Retry the same
	/// cursor with a larger budget. A later snapshot can have different sizes.
	RecordDoesNotFit {
		/// The required key and value bytes, or key bytes for a key-only page.
		required_payload_size: usize,
	},
}

/// A key and its metadata without the value bytes.
#[derive(Debug)]
pub struct RecordKeyEntry {
	key: RecordKey,
	metadata: RecordMetadata,
}

impl RecordKeyEntry {
	pub(crate) fn new(key: RecordKey, metadata: RecordMetadata) -> Self {
		Self { key, metadata }
	}

	/// Returns the record key.
	pub fn key(&self) -> &RecordKey {
		&self.key
	}

	/// Returns the record metadata.
	pub fn metadata(&self) -> RecordMetadata {
		self.metadata
	}

	/// Consumes this entry into its key and metadata.
	pub fn into_parts(self) -> (RecordKey, RecordMetadata) {
		(self.key, self.metadata)
	}
}

/// One page of records in bytewise key order.
#[derive(Debug)]
pub struct RecordPage<T> {
	payload_size: usize,
	entries: Vec<T>,
	observed_at: StateTimestampMicros,
	continuation: Option<RecordPageCursor>,
}

impl<T> RecordPage<T> {
	pub(crate) fn new(
		payload_size: usize,
		entries: Vec<T>,
		observed_at: StateTimestampMicros,
		continuation: Option<RecordPageCursor>,
	) -> Self {
		Self {
			payload_size,
			entries,
			observed_at,
			continuation,
		}
	}

	/// Returns the combined size of the returned keys and values in bytes.
	pub fn payload_size(&self) -> usize {
		self.payload_size
	}

	/// Returns the page entries in key order.
	pub fn entries(&self) -> &[T] {
		&self.entries
	}

	/// Returns the database time at which the page was read.
	pub fn observed_at(&self) -> StateTimestampMicros {
		self.observed_at
	}

	/// Returns a cursor if the page reached the candidate limit or another
	/// visible record did not fit. The next page can be empty.
	pub fn continuation(&self) -> Option<&RecordPageCursor> {
		self.continuation.as_ref()
	}

	/// Consumes this page into its entries, timestamp, and optional cursor.
	pub fn into_parts(self) -> (Vec<T>, StateTimestampMicros, Option<RecordPageCursor>) {
		(self.entries, self.observed_at, self.continuation)
	}
}

// ---------------------------------------------------------------------------
// Bounded slot requests and results
// ---------------------------------------------------------------------------

/// Validated candidate keys (canonical byte order) and expiring TTL for slot acquisition.
pub struct RawSlotSelectionRequest {
	sorted_keys: Vec<RecordKey>,
	input_indexes: Vec<usize>,
	ttl: Ttl,
}

impl RawSlotSelectionRequest {
	/// Validates candidate uniqueness, count limit, and positive expiring TTL without database
	/// work.
	pub fn new(candidates: Vec<RecordKey>, ttl: Ttl) -> Result<Self, InvalidInputError> {
		let indexed =
			crate::records::index_record_keys(candidates.into_iter(), MAX_ACQUIRE_SLOT_CANDIDATES)?;
		ttl.positive_micros().ok_or_else(|| {
			InvalidInputError::new("ttl", "slot TTL must be positive and expiring")
		})?;
		let (sorted_keys, input_indexes) = indexed.into_iter().unzip();
		Ok(Self {
			sorted_keys,
			input_indexes,
			ttl,
		})
	}

	/// Returns whether this request has no candidates.
	pub fn is_empty(&self) -> bool {
		self.sorted_keys.is_empty()
	}

	/// Returns the expiring TTL.
	pub fn ttl(&self) -> Ttl {
		self.ttl
	}

	pub(crate) fn sorted_keys(&self) -> &[RecordKey] {
		&self.sorted_keys
	}

	pub(crate) fn input_index(&self, key: &RecordKey) -> Option<usize> {
		self.sorted_keys
			.binary_search(key)
			.ok()
			.map(|pos| self.input_indexes[pos])
	}
}

/// Validated Raw slot acquisition request.
pub struct RawSlotRequest {
	selection: RawSlotSelectionRequest,
	value: Vec<u8>,
}

impl RawSlotRequest {
	/// Validates candidates and expiring TTL without database work.
	pub fn new(
		candidates: Vec<RecordKey>,
		value: Vec<u8>,
		ttl: Ttl,
	) -> Result<Self, InvalidInputError> {
		let selection = RawSlotSelectionRequest::new(candidates, ttl)?;
		Ok(Self { selection, value })
	}

	/// Returns whether this request has no candidates.
	pub fn is_empty(&self) -> bool {
		self.selection.is_empty()
	}

	pub(crate) fn into_parts(self) -> (RawSlotSelectionRequest, Vec<u8>) {
		(self.selection, self.value)
	}
}

/// Result of acquiring a bounded Raw slot.
#[derive(Debug)]
pub enum RawSlotResult {
	/// The request had no candidates, so Paranoid performed no database work.
	Empty,
	/// Every candidate held a live record or was locked by another transaction.
	Unavailable {
		/// Database clock reading of the attempt.
		observed_at: StateTimestampMicros,
	},
	/// Paranoid claimed and wrote one candidate key.
	Acquired {
		/// The selected key.
		key: RecordKey,
		/// Database time and stored metadata of the write.
		outcome: RawWriteResult,
	},
}

// ---------------------------------------------------------------------------
// Bounded batch deletion and paced expired-record cleanup
// ---------------------------------------------------------------------------

/// Which records a deletion batch removes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordDeleteKind {
	/// Only expired records, skipping rows locked by concurrent transactions.
	Expired,
	/// All stored records (live and expired).
	AllValued {
		/// Lock-contention handling for concurrent row locks.
		contention: RecordDeleteContention,
	},
}

/// Contention behavior for [`RecordDeleteKind::AllValued`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordDeleteContention {
	/// Skip locked rows (`FOR UPDATE SKIP LOCKED`).
	SkipLocked,
	/// Wait for locked rows (`FOR UPDATE`).
	Wait,
}

/// A single deletion step. The limit bounds candidates, including locked rows
/// and live records in an expired-prefix scan. Paranoid can read one extra
/// key to determine whether the scan should continue. Expiration scans
/// use the first step's database time as an upper bound.
#[derive(Clone, Debug)]
pub struct RecordDeleteBatchRequest {
	selection: RecordKeySelection,
	kind: RecordDeleteKind,
	limit: NonZeroU32,
	pub(crate) cursor: Option<DeleteCursor>,
}

#[derive(Clone)]
pub(crate) struct DeleteCursor {
	pub(crate) context: RecordContext,
	pub(crate) position: DeleteBound,
	pub(crate) cutoff: i64,
}

impl fmt::Debug for DeleteCursor {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("DeleteCursor").finish_non_exhaustive()
	}
}

#[derive(Clone)]
pub(crate) enum DeleteBound {
	Key(RecordKey),
	Expiry(i64, RecordKey),
}

impl RecordDeleteBatchRequest {
	/// Validates the candidate limit without database work.
	pub fn new(
		selection: RecordKeySelection,
		kind: RecordDeleteKind,
		limit: NonZeroU32,
	) -> Result<Self, InvalidInputError> {
		if limit.get() > MAX_DELETE_BATCH_SIZE {
			return Err(InvalidInputError::new(
				"limit",
				format!("deletion batch size exceeds maximum of {MAX_DELETE_BATCH_SIZE}"),
			));
		}
		Ok(Self {
			selection,
			kind,
			limit,
			cursor: None,
		})
	}

	/// Returns the key selection.
	pub fn selection(&self) -> &RecordKeySelection {
		&self.selection
	}

	/// Returns the deletion kind.
	pub fn kind(&self) -> RecordDeleteKind {
		self.kind
	}

	/// Expiration cleanup always skips locked rows.
	pub fn contention(&self) -> RecordDeleteContention {
		match self.kind {
			RecordDeleteKind::Expired => RecordDeleteContention::SkipLocked,
			RecordDeleteKind::AllValued { contention } => contention,
		}
	}

	/// Returns the maximum number of candidates per step.
	pub fn limit(&self) -> NonZeroU32 {
		self.limit
	}
}

/// Result of one deletion step. Follow the continuation even if the step
/// deleted nothing. A later pass can revisit skipped locks and new records.
#[derive(Debug)]
pub struct RecordDeleteBatchResult {
	pub(crate) observed_at: StateTimestampMicros,
	pub(crate) deleted: Vec<RecordKey>,
	pub(crate) examined: usize,
	pub(crate) next: Option<RecordDeleteBatchRequest>,
}

impl RecordDeleteBatchResult {
	/// Returns the database time that the batch used. Expiration scans cap
	/// this time at the first step’s database time.
	pub fn observed_at(&self) -> StateTimestampMicros {
		self.observed_at
	}

	/// Returns the deleted keys in bytewise order.
	pub fn deleted_keys(&self) -> &[RecordKey] {
		&self.deleted
	}

	/// Returns the number of deleted records.
	pub fn deleted_count(&self) -> usize {
		self.deleted.len()
	}

	/// Returns the candidate count before filtering or skipping locks.
	pub fn examined_count(&self) -> usize {
		self.examined
	}

	/// Returns a request that continues after the last examined candidate.
	pub fn next_request(&self) -> Option<&RecordDeleteBatchRequest> {
		self.next.as_ref()
	}
}

/// A complete forward scan in one transaction. The batch size limits each
/// statement. The transaction retains locks from every step until it ends.
/// Concurrent inserts behind the cursor can survive the scan.
#[derive(Clone, Debug)]
pub struct RecordSelectionDeleteRequest {
	batch: RecordDeleteBatchRequest,
}

impl RecordSelectionDeleteRequest {
	/// Validates the batch size without database work.
	pub fn new(
		selection: RecordKeySelection,
		batch_size: NonZeroU32,
	) -> Result<Self, InvalidInputError> {
		let batch = RecordDeleteBatchRequest::new(
			selection,
			RecordDeleteKind::AllValued {
				contention: RecordDeleteContention::Wait,
			},
			batch_size,
		)?;
		Ok(Self { batch })
	}

	/// Returns the key selection.
	pub fn selection(&self) -> &RecordKeySelection {
		self.batch.selection()
	}

	/// Returns the maximum number of candidates per batch.
	pub fn batch_size(&self) -> NonZeroU32 {
		self.batch.limit()
	}

	pub(crate) fn batch(&self) -> &RecordDeleteBatchRequest {
		&self.batch
	}
}

/// Result of deleting a selection in one transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecordSelectionDeleteResult {
	deleted_count: u64,
	batch_count: u64,
}

impl RecordSelectionDeleteResult {
	pub(crate) fn new(deleted_count: u64, batch_count: u64) -> Self {
		Self {
			deleted_count,
			batch_count,
		}
	}

	/// Returns the total number of deleted records.
	pub fn deleted_count(&self) -> u64 {
		self.deleted_count
	}

	/// Returns the number of batches. During migration, a batch can use two statements.
	pub fn batch_count(&self) -> u64 {
		self.batch_count
	}
}

/// Validated request for a paced multi-batch expired-record cleanup run on a pool.
#[derive(Clone, Debug)]
pub struct RawExpiredCleanupRunRequest {
	batch: RecordDeleteBatchRequest,
	delay_between_full_batches: Duration,
}

impl RawExpiredCleanupRunRequest {
	/// Validates batch size without database work.
	pub fn new(
		selection: RecordKeySelection,
		candidate_limit: NonZeroU32,
		delay_between_full_batches: Duration,
	) -> Result<Self, InvalidInputError> {
		let batch =
			RecordDeleteBatchRequest::new(selection, RecordDeleteKind::Expired, candidate_limit)?;
		Ok(Self {
			batch,
			delay_between_full_batches,
		})
	}

	/// Returns the per-batch deletion request.
	pub fn batch(&self) -> &RecordDeleteBatchRequest {
		&self.batch
	}

	/// Returns the delay between committed batches when another batch remains.
	pub fn delay_between_full_batches(&self) -> Duration {
		self.delay_between_full_batches
	}
}

/// Result of a completed paced expired-record cleanup run.
#[derive(Debug)]
pub struct RawExpiredCleanupRunResult {
	committed: RawExpiredCleanupCommitted,
	last_batch: RecordDeleteBatchResult,
}

impl RawExpiredCleanupRunResult {
	pub(crate) fn new(
		committed: RawExpiredCleanupCommitted,
		last_batch: RecordDeleteBatchResult,
	) -> Self {
		Self {
			committed,
			last_batch,
		}
	}

	/// Returns the cumulative totals across all committed batches.
	pub fn committed(&self) -> RawExpiredCleanupCommitted {
		self.committed
	}

	/// Returns the result of the final batch.
	pub fn last_batch(&self) -> &RecordDeleteBatchResult {
		&self.last_batch
	}
}
