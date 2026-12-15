//! Request and result types for [`PgDocument`](crate::kv::PgDocument) operations.

use crate::invalid_input::InvalidInputError;
use crate::kv::raw::model::types::RawSlotSelectionRequest;
use crate::kv::{StateTimestampMicros, Ttl};
use crate::records::{MAX_MANY_RECORD_ENTRIES, RecordKey, RecordMetadata, check_many_record_keys};

/// One decoded live document together with its metadata.
pub struct DocumentRead<T> {
	/// The stored representation version before decoding.
	pub schema_version: u32,
	/// Decoded document value.
	pub value: T,
	/// Record expiration and modification metadata.
	pub metadata: RecordMetadata,
}

/// Current live document presented to a [`PgDocument::mutate`](crate::kv::PgDocument::mutate)
/// decision callback.
pub struct DocumentMutationCurrent<'a, T> {
	/// Live document and its metadata, or `None` when absent or expired.
	pub live_document: Option<&'a DocumentRead<T>>,
	/// Database clock observed after locking the key.
	pub observed_at: StateTimestampMicros,
}

/// Mutation decision returned by a document mutation callback.
pub enum DocumentMutation<T> {
	/// Keep the existing record unchanged. After `mutate_live_or_init` initializes a document,
	/// Paranoid stores the initialized document with the initializer's TTL.
	KeepExisting,
	/// Physically delete the stored document, including an expired stored row.
	Delete,
	/// Store a replacement document with `ttl`.
	SetValue {
		/// Replacement document value.
		value: T,
		/// Replacement TTL counted from the database clock.
		ttl: Ttl,
	},
	/// Replace a live document while keeping its current expiration. After `mutate_live_or_init`
	/// initializes a document, Paranoid uses the initializer's TTL. When absent or expired,
	/// `mutate` fails with [`ParanoidErrorKind::NotFound`](crate::ParanoidErrorKind::NotFound).
	SetValuePreservingExpiration {
		/// Replacement document value.
		value: T,
	},
}

/// Result of [`PgDocument::set_if_absent`](crate::kv::PgDocument::set_if_absent).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DocumentConditionalWriteResult {
	/// The key was absent or expired, so Paranoid stored the document.
	Created {
		/// Stored record metadata.
		metadata: RecordMetadata,
	},
	/// A live document already existed and was left unchanged without decoding it.
	Existing {
		/// Database clock at which the existing document was live.
		observed_at: StateTimestampMicros,
	},
}

/// Outcome of a document write or mutation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DocumentMutationOutcome {
	/// The stored record was kept unchanged.
	Kept,
	/// The stored document was deleted (or remained absent).
	Deleted,
	/// A new document was written.
	Written {
		/// Stored record metadata.
		metadata: RecordMetadata,
	},
}

/// Result of [`PgDocument::mutate`](crate::kv::PgDocument::mutate).
pub struct DocumentMutationResult<T> {
	/// Live document passed to the decision callback, or `None`.
	pub previous_live_value: Option<T>,
	/// Mutation outcome.
	pub outcome: DocumentMutationOutcome,
}

/// Value observed by `mutate_live_or_init` and whether it came from storage or initialization.
pub enum DocumentLiveOrInitValue<V> {
	/// A live document existed under the key.
	Existing {
		/// Live document value.
		value: V,
		/// Live document metadata.
		metadata: RecordMetadata,
	},
	/// No live document existed and the initializer produced this value.
	Initialized {
		/// Initialized document value.
		value: V,
	},
}

/// Current live or initialized document presented to
/// [`PgDocument::mutate_live_or_init`](crate::kv::PgDocument::mutate_live_or_init).
pub struct DocumentLiveMutationCurrent<'a, T> {
	/// Live or initialized document value.
	pub value: DocumentLiveOrInitValue<&'a T>,
	/// Database clock observed after locking the key.
	pub observed_at: StateTimestampMicros,
}

/// Result of [`PgDocument::mutate_live_or_init`](crate::kv::PgDocument::mutate_live_or_init).
pub struct DocumentLiveOrInitMutationResult<T> {
	/// Document value observed by the decision callback.
	pub value_seen: DocumentLiveOrInitValue<T>,
	/// Mutation outcome.
	pub outcome: DocumentMutationOutcome,
}

// ---------------------------------------------------------------------------
// Many-document requests and results
// ---------------------------------------------------------------------------

/// Validated request reading multiple documents in one statement.
pub struct DocumentManyReadRequest {
	keys: Vec<RecordKey>,
}

impl DocumentManyReadRequest {
	/// Validates key uniqueness and batch size without database work.
	pub fn new(keys: Vec<RecordKey>) -> Result<Self, InvalidInputError> {
		check_many_record_keys(&keys, MAX_MANY_RECORD_ENTRIES)?;
		Ok(Self { keys })
	}

	/// Returns the requested keys in caller order.
	pub fn keys(&self) -> &[RecordKey] {
		&self.keys
	}

	/// Returns whether this request has no keys.
	pub fn is_empty(&self) -> bool {
		self.keys.is_empty()
	}
}

/// Result of [`PgDocument::get_many`](crate::kv::PgDocument::get_many).
pub enum DocumentManyReadResult<T> {
	/// The request had no keys, so Paranoid performed no database work.
	Empty,
	/// Paranoid read every requested key at one database time.
	Observed(DocumentManyObservation<T>),
}

/// Documents returned by [`PgDocument::get_many`](crate::kv::PgDocument::get_many) in caller
/// request order.
pub struct DocumentManyObservation<T> {
	entries: Vec<DocumentManyReadEntry<T>>,
	observed_at: StateTimestampMicros,
}

impl<T> DocumentManyObservation<T> {
	pub(crate) fn new(
		entries: Vec<DocumentManyReadEntry<T>>,
		observed_at: StateTimestampMicros,
	) -> Self {
		Self {
			entries,
			observed_at,
		}
	}

	/// Returns one entry per requested key in caller request order.
	pub fn entries(&self) -> &[DocumentManyReadEntry<T>] {
		&self.entries
	}

	/// Returns the database time of the read.
	pub fn observed_at(&self) -> StateTimestampMicros {
		self.observed_at
	}

	/// Consumes this observation into its entries and database timestamp.
	pub fn into_parts(self) -> (Vec<DocumentManyReadEntry<T>>, StateTimestampMicros) {
		(self.entries, self.observed_at)
	}
}

/// One requested key and its decoded live document, if any.
pub struct DocumentManyReadEntry<T> {
	key: RecordKey,
	value: Option<DocumentRead<T>>,
}

impl<T> DocumentManyReadEntry<T> {
	pub(crate) fn new(key: RecordKey, value: Option<DocumentRead<T>>) -> Self {
		Self { key, value }
	}

	/// Returns the requested key.
	pub fn key(&self) -> &RecordKey {
		&self.key
	}

	/// Returns the decoded live document, or `None` when absent or expired.
	pub fn value(&self) -> Option<&DocumentRead<T>> {
		self.value.as_ref()
	}

	/// Consumes this entry into its key and optional live document.
	pub fn into_parts(self) -> (RecordKey, Option<DocumentRead<T>>) {
		(self.key, self.value)
	}
}

/// One key-document pair in a [`DocumentManySetRequest`].
pub struct DocumentSetEntry<T> {
	/// Record key within the document namespace.
	pub key: RecordKey,
	/// Document value to encode and store.
	pub value: T,
}

/// Validated request writing multiple documents in one statement.
pub struct DocumentManySetRequest<T> {
	keys: Vec<RecordKey>,
	values: Vec<T>,
	ttl: Ttl,
}

impl<T> DocumentManySetRequest<T> {
	/// Validates key uniqueness and batch size without database work or encoding.
	pub fn new(entries: Vec<DocumentSetEntry<T>>, ttl: Ttl) -> Result<Self, InvalidInputError> {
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

	/// Returns the TTL shared by every entry.
	pub fn ttl(&self) -> Ttl {
		self.ttl
	}

	pub(crate) fn into_parts(self) -> (Vec<RecordKey>, Vec<T>, Ttl) {
		(self.keys, self.values, self.ttl)
	}
}

/// Result of [`PgDocument::set_many`](crate::kv::PgDocument::set_many).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DocumentManyWriteResult {
	/// The request had no entries, so Paranoid performed no database work.
	Empty,
	/// Paranoid wrote every entry with the same database timestamp and metadata.
	Written {
		/// Number of written documents.
		count: usize,
		/// Metadata shared by every written document.
		metadata: RecordMetadata,
	},
}

// ---------------------------------------------------------------------------
// Document slot requests and results
// ---------------------------------------------------------------------------

/// Validated request claiming one free candidate key for a document.
pub struct DocumentSlotRequest<'value, T> {
	selection: RawSlotSelectionRequest,
	value: &'value T,
}

impl<'value, T> DocumentSlotRequest<'value, T> {
	/// Validates candidate uniqueness, count limit, and positive expiring TTL without database
	/// work or encoding.
	pub fn new(
		candidates: Vec<RecordKey>,
		value: &'value T,
		ttl: Ttl,
	) -> Result<Self, InvalidInputError> {
		let selection = RawSlotSelectionRequest::new(candidates, ttl)?;
		Ok(Self { selection, value })
	}

	/// Returns whether this request has no candidates.
	pub fn is_empty(&self) -> bool {
		self.selection.is_empty()
	}

	pub(crate) fn selection(&self) -> &RawSlotSelectionRequest {
		&self.selection
	}

	pub(crate) fn value(&self) -> &'value T {
		self.value
	}
}

/// Result of [`PgDocument::acquire_slot`](crate::kv::PgDocument::acquire_slot).
#[derive(Debug)]
pub enum DocumentSlotResult {
	/// The request had no candidates, so Paranoid performed no database work.
	Empty,
	/// Every candidate held a live document or was locked by another transaction.
	Unavailable {
		/// Database clock reading of the attempt.
		observed_at: StateTimestampMicros,
	},
	/// Paranoid claimed and wrote one candidate key.
	Written {
		/// Selected candidate key.
		key: RecordKey,
		/// Stored metadata.
		metadata: RecordMetadata,
	},
}
