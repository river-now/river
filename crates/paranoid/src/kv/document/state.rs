//! Request and result types for [`PgDocument`](crate::kv::PgDocument) operations.

use crate::kv::{StateTimestampMicros, Ttl};
use crate::records::RecordMetadata;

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
