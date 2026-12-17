//! Key-value storage in `paranoid_kv`: byte values and key-addressed typed documents.
//!
//! Every collection has a [`RecordNamespace`] and a fixed kind and protection mode.
//! [`PgRaw`], [`PgEncryptedRaw`], plain documents and encrypted documents each
//! address disjoint storage even when the namespace and key bytes match.
//! Choosing another handle never converts or falls back to an existing value.
//! Encrypted collections authenticate the installation, domain, namespace
//! and key. Typed encryption binds the schema identifier and version as well.
//! [`PgDocument`] validates writes with the registered decoder.
//!
//! Every handle addresses values by a [`RecordKey`] of arbitrary bytes. Applications can construct
//! structured text keys with [`Key`], convert a [`Key`] into a [`RecordKey`] with
//! `RecordKey::from(&key)`, and build structured key prefixes with [`KeyPrefix`].
//!
//! A [`Ttl`] counts from PostgreSQL's database clock, and every timestamp in a result comes from
//! PostgreSQL's database clock. An operation on a pool runs in its own transaction, while an
//! operation on a caller's transaction commits or rolls back with that transaction.
//! Expiration counts from the operation's clock reading. Lock waits, application work and
//! commit latency can consume part or all of the TTL before another transaction sees the value.
//! Use a Fleet lease when work requires exclusive ownership and renewal.

use std::time::Duration;

pub use crate::error::{ParanoidError, ParanoidErrorKind, TaskError};
pub use crate::invalid_input::InvalidInputError;
pub use crate::records::key_parts::{KEY_SEPARATOR, Key, KeyPrefix, MAX_KEY_LEN};

/// Minimum accepted positive KV TTL.
pub const MIN_TTL: Duration = Duration::from_secs(1);
/// Largest TTL that Paranoid can add to every supported database timestamp.
pub const MAX_TTL: Duration = crate::contract::constants::MAX_DATABASE_DELAY;

pub use crate::installation::expiry::MAX_DELETE_BATCH_SIZE;

/// Largest page limit of a Raw page request or a document query.
pub const MAX_PAGE_LIMIT: u32 = 10_000;

/// Maximum number of candidate keys accepted by one slot acquisition.
pub(crate) const MAX_ACQUIRE_SLOT_CANDIDATES: usize = 10_000;

/// Validated KV TTL.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ttl {
	micros: Option<std::num::NonZeroI64>,
}

/// Remaining lifetime of a live KV key at the database clock reading of the statement that read
/// the key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyLifetime {
	/// The key has no expiration.
	NoExpiration,
	/// The key expires after this duration, measured from the statement's database clock reading
	/// to the key's stored expiration.
	ExpiresIn(Duration),
}

pub use crate::records::StateTimestampMicros;

/// Current live value presented to an atomic mutation decision.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct AtomicMutationCurrent<'a> {
	live_value: Option<&'a [u8]>,
	observed_at: StateTimestampMicros,
}

/// Current live value presented to an existing-key atomic mutation decision.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct AtomicLiveMutationCurrent<'a> {
	live_value: &'a [u8],
	observed_at: StateTimestampMicros,
}

/// Mutation to apply after locking a Raw key.
#[derive(Clone, Eq, PartialEq)]
pub enum AtomicMutation {
	/// Keep the loaded live value, or keep absence when no live value exists. After
	/// `mutate_live_or_init` initializes a value, Paranoid stores the initial value with the
	/// initial TTL.
	KeepExisting,
	/// Store replacement bytes with the supplied TTL.
	SetBytes {
		/// Replacement value bytes.
		value: Vec<u8>,
		/// Replacement TTL.
		ttl: Ttl,
	},
	/// Store replacement bytes while preserving the locked row's current expiration. After
	/// `mutate_live_or_init` initializes a value, Paranoid uses the initial TTL. When the record
	/// is absent or expired, `mutate` fails with [`ParanoidErrorKind::NotFound`].
	SetBytesPreservingExpiration {
		/// Replacement value bytes.
		value: Vec<u8>,
	},
	/// Physically delete the key row, including an expired stored row.
	Delete,
}

/// Outcome of an atomic Raw mutation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AtomicMutationOutcome {
	/// A live value existed and was kept.
	KeptLiveValue,
	/// No live value existed and absence was kept.
	KeptAbsent,
	/// Replacement bytes were stored.
	SetBytes,
	/// Replacement bytes were stored without changing the previous expiration.
	SetBytesPreservingExpiration,
	/// A live value existed and was deleted.
	DeletedLiveValue,
	/// No live value existed and the key was left absent.
	DeletedAbsent,
}

/// Result returned after applying an atomic Raw mutation.
#[derive(Clone, Eq, PartialEq)]
#[non_exhaustive]
pub struct AtomicMutationResult {
	/// Live value observed while the key lock was held.
	pub previous_live_value: Option<Vec<u8>>,
	/// Mutation outcome.
	pub outcome: AtomicMutationOutcome,
}

mod collection;
pub use collection::{
	Documents, EncryptedBytes, EncryptedDocuments, PgDocuments, PgEncryptedDocuments,
	PgEncryptedRaw, PgRaw, PgRecords, RawBytes, RecordReencryption,
};
pub(crate) mod document;
pub(crate) mod entries;
mod mutation;
pub(crate) mod raw;
mod scan;

pub use crate::records::state_schema::{
	StateDecoder, StateEncoder, StateRepresentationFormat, StateSchema, StateSchemaError,
	StateStep, StateVersion, StateWriteError,
};
pub use crate::records::{
	MAX_MANY_RECORD_ENTRIES, RecordExpiredCleanupCommitted, RecordHeaderObservation,
	RecordIdentity, RecordIdentityError, RecordKey, RecordMetadata, RecordNamespace,
};

pub use document::schema::{DocumentCodec, DocumentReader, DocumentWriter};
pub use document::state::{
	DocumentLiveMutationCurrent, DocumentLiveOrInitMutationResult, DocumentLiveOrInitValue,
	DocumentMutation, DocumentMutationCurrent, DocumentMutationOutcome, DocumentMutationResult,
	DocumentRead,
};
pub use document::{
	PgDocument,
	lookup::DocumentLookup,
	representation::{EncodedDocument, PgEncodedDocuments},
};
pub use entries::revision::{RecordChange, RecordRevision, RecordSnapshot, RevisionOutcome};

pub use raw::model::encryption::{
	DecryptedRawLiveMutationCurrent, DecryptedRawLiveOrInitMutationResult,
	DecryptedRawMutationCurrent, DecryptedRawMutationResult, DecryptedRawValue,
	EncryptedRawMutation,
};
pub use raw::model::types::{
	ConditionalRecordWriteResult, ObservedRawValue, RawLiveOrInitMutationResult,
	RawLiveOrInitValue, RecordDeleteBatchRequest, RecordDeleteBatchResult, RecordDeleteContention,
	RecordDeleteKind, RecordExpiredCleanupRunRequest, RecordExpiredCleanupRunResult,
	RecordKeyEntry, RecordKeyPrefix, RecordKeySelection, RecordLiveCount, RecordManyObservation,
	RecordManyReadEntry, RecordManyReadRequest, RecordManyReadResult, RecordManySetRequest,
	RecordManyWriteResult, RecordObservation, RecordPage, RecordPageCursor, RecordPageOutcome,
	RecordPageRequest, RecordPageVisibility, RecordSelectionDeleteRequest,
	RecordSelectionDeleteResult, RecordSetEntry, RecordSlotRequest, RecordSlotResult,
	RecordValuePageEntry, RecordWriteResult,
};

/// The ordinary raw namespace that includes the installation-wide bytes
/// from V1. This namespace is available throughout the online upgrade.
/// Other namespaces and encrypted collections require cutover.
pub fn core_raw_namespace() -> RecordNamespace {
	RecordNamespace::new(crate::contract::constants::CORE_RAW_NAMESPACE.to_vec())
		.expect("nonempty core namespace")
}
