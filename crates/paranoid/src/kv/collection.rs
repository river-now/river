//! Shared collection operations never require reading, authenticating or decoding a value.
use crate::db::{Database, Pool, Read, Write};
use crate::installation::context::RuntimeContext;
use crate::kv::entries::{Entries, MetadataOp};
use crate::kv::raw::model::types::RecordDomain;
use crate::kv::{
	DocumentCodec, KeyLifetime, ParanoidError, PgDocument, RecordDeleteBatchRequest,
	RecordDeleteBatchResult, RecordExpiredCleanupRunRequest, RecordExpiredCleanupRunResult,
	RecordHeaderObservation, RecordKey, RecordKeyEntry, RecordKeySelection, RecordLiveCount,
	RecordMetadata, RecordNamespace, RecordPageOutcome, RecordPageRequest,
	RecordSelectionDeleteRequest, RecordSelectionDeleteResult, Ttl,
};
use primitives_rs::crypto::keysets::Keyset;
use std::{fmt, num::NonZeroU32, sync::Arc};

/// A collection of records in a single storage domain and namespace.
/// Operations here address keys regardless of the codec used to write them.
/// The keyset never changes which records are selected.
#[derive(Clone)]
pub struct PgRecords<Kind> {
	pub(crate) entries: Entries,
	pub(super) kind: Kind,
}

/// Plain byte storage.
#[derive(Clone)]
pub struct RawBytes;
/// Authenticated encrypted byte storage.
#[derive(Clone)]
pub struct EncryptedBytes(pub(super) Arc<Keyset>);
/// Plain document storage.
#[derive(Clone)]
pub struct Documents;
/// Authenticated encrypted document storage.
#[derive(Clone)]
pub struct EncryptedDocuments(pub(super) Arc<Keyset>);

/// A collection of uninterpreted bytes.
pub type PgRaw = PgRecords<RawBytes>;
/// A collection of encrypted bytes, independent of plaintext bytes.
pub type PgEncryptedRaw = PgRecords<EncryptedBytes>;
/// A collection of typed documents.
pub type PgDocuments = PgRecords<Documents>;
/// A collection of encrypted documents, independent of plaintext documents.
pub type PgEncryptedDocuments = PgRecords<EncryptedDocuments>;

impl<Kind> fmt::Debug for PgRecords<Kind> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgRecords")
			.field("namespace", self.namespace())
			.field("domain", &self.entries.domain())
			.finish_non_exhaustive()
	}
}

impl<Kind> PgRecords<Kind> {
	/// Returns the physical namespace, including scope framing when bound.
	/// The independent storage domain is also part of the address.
	pub fn namespace(&self) -> &RecordNamespace {
		self.entries.namespace()
	}

	/// Returns whether `key` holds a live value without reading its body.
	pub async fn exists(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<bool, ParanoidError> {
		let pending = self.entries.pending_read();
		pending.finish(self.entries.exists(database, key).await)
	}

	/// Reads a record's metadata and the database clock without reading its body.
	pub async fn get_header(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<RecordHeaderObservation, ParanoidError> {
		let pending = self.entries.pending_read();
		pending.finish(self.entries.get_header(database, key).await)
	}

	/// Returns the remaining lifetime of a live record, or `None` when absent or expired.
	pub async fn lifetime(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<Option<KeyLifetime>, ParanoidError> {
		let pending = self.entries.pending_read();
		pending.finish(self.entries.lifetime(database, key).await)
	}

	/// Deletes `key` (whether live or expired) and returns whether a row was removed.
	pub async fn delete(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<bool, ParanoidError> {
		self.entries.delete(database, key).await
	}

	/// Deletes `key` only when it holds a live value, failing with
	/// [`ParanoidErrorKind::NotFound`](crate::ParanoidErrorKind::NotFound) otherwise.
	pub async fn delete_live(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<(), ParanoidError> {
		self.entries.delete_live(database, key).await
	}

	/// Updates `updated_at` on a live record without changing its bytes or expiration.
	pub async fn touch(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<RecordMetadata, ParanoidError> {
		self.entries
			.update_metadata(database, key, MetadataOp::Touch)
			.await
	}

	/// Replaces a live record's expiration with `ttl` counted from the database clock.
	pub async fn set_ttl(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		ttl: Ttl,
	) -> Result<RecordMetadata, ParanoidError> {
		self.entries
			.update_metadata(database, key, MetadataOp::SetTtl(ttl))
			.await
	}

	/// Marks a live record expired at the current database clock while keeping its stored bytes
	/// until cleanup or deletion removes the row.
	pub async fn expire(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<RecordMetadata, ParanoidError> {
		self.entries
			.update_metadata(database, key, MetadataOp::Expire)
			.await
	}

	/// Deletes every listed key (live or expired) in one set-based statement and returns the
	/// number of removed rows.
	pub async fn delete_many(
		&self,
		database: impl Database<Write>,
		keys: &[RecordKey],
	) -> Result<u64, ParanoidError> {
		self.entries.delete_many(database, keys).await
	}

	/// Counts live records matching `selection` in one statement.
	pub async fn count_live(
		&self,
		database: impl Database<Read>,
		selection: &RecordKeySelection,
	) -> Result<RecordLiveCount, ParanoidError> {
		let pending = self.entries.pending_read();
		pending.finish(self.entries.count_live(database, selection).await)
	}

	/// Reads one page of keys and metadata (without values) in bytewise key order. An empty page may have a continuation.
	pub async fn read_key_page(
		&self,
		database: impl Database<Read>,
		request: &RecordPageRequest,
	) -> Result<RecordPageOutcome<RecordKeyEntry>, ParanoidError> {
		let pending = self.entries.pending_read();
		pending.finish(self.entries.read_key_page(database, request).await)
	}

	/// Examines up to the requested number of expired rows. A zero count
	/// can mean that all examined rows were locked. Use the installation
	/// cleanup cursor to continue past locked windows.
	pub async fn cleanup_expired(
		&self,
		database: impl Database<Write>,
		limit: NonZeroU32,
	) -> Result<u64, ParanoidError> {
		self.entries.cleanup_expired(database, limit).await
	}

	/// Examines one bounded window. Follow the next request even when the
	/// batch deletes nothing. During migration a second statement can check
	/// keys that moved while Paranoid waited for locks.
	pub async fn delete_batch(
		&self,
		database: impl Database<Write>,
		request: &RecordDeleteBatchRequest,
	) -> Result<RecordDeleteBatchResult, ParanoidError> {
		self.entries.delete_batch(database, request).await
	}

	/// Scans forward in one transaction. Locks accumulate until the transaction
	/// ends. Concurrent inserts behind the cursor can survive the scan.
	pub async fn delete_selection(
		&self,
		database: impl Database<Write>,
		request: &RecordSelectionDeleteRequest,
	) -> Result<RecordSelectionDeleteResult, ParanoidError> {
		self.entries.delete_selection(database, request).await
	}

	/// Each step commits separately. Shutdown interrupts the delay between steps.
	/// On failure, inspect [`ParanoidError::committed_prefix`] for completed work.
	pub async fn cleanup_expired_with_delay(
		&self,
		pool: &Pool<Write>,
		request: &RecordExpiredCleanupRunRequest,
	) -> Result<RecordExpiredCleanupRunResult, ParanoidError> {
		self.entries.cleanup_expired_with_delay(pool, request).await
	}
}
impl<S: crate::StorageScope> crate::ScopedStorage<'_, S> {
	/// Open plaintext bytes within this scope. Local keys remain unchanged.
	pub fn raw(&self, namespace: RecordNamespace) -> Result<PgRaw, crate::InvalidInputError> {
		Ok(PgRecords {
			entries: Entries::new(
				self.context(),
				RecordDomain::ScopedRaw(self.namespace(&namespace)?),
			),
			kind: RawBytes,
		})
	}

	/// Open authenticated bytes bound to this scope and collection.
	pub fn encrypted_raw(
		&self,
		namespace: RecordNamespace,
		keyset: Arc<Keyset>,
	) -> Result<PgEncryptedRaw, crate::InvalidInputError> {
		Ok(PgRecords {
			entries: Entries::new(
				self.context(),
				RecordDomain::ScopedEncryptedRaw(self.namespace(&namespace)?),
			),
			kind: EncryptedBytes(keyset),
		})
	}

	/// Open documents within this scope. Typed and encoded views keep the same address.
	pub fn documents(
		&self,
		namespace: RecordNamespace,
	) -> Result<PgDocuments, crate::InvalidInputError> {
		Ok(PgRecords {
			entries: Entries::new(
				self.context(),
				RecordDomain::ScopedDocument(self.namespace(&namespace)?),
			),
			kind: Documents,
		})
	}

	/// Open authenticated documents bound to this scope and collection.
	pub fn encrypted_documents(
		&self,
		namespace: RecordNamespace,
		keyset: Arc<Keyset>,
	) -> Result<PgEncryptedDocuments, crate::InvalidInputError> {
		Ok(PgRecords {
			entries: Entries::new(
				self.context(),
				RecordDomain::ScopedEncryptedDocument(self.namespace(&namespace)?),
			),
			kind: EncryptedDocuments(keyset),
		})
	}
}

impl PgRaw {
	pub(crate) fn new(ctx: Arc<RuntimeContext>, namespace: RecordNamespace) -> Self {
		Self {
			entries: Entries::new(ctx, RecordDomain::Raw(namespace)),
			kind: RawBytes,
		}
	}
}
impl PgEncryptedRaw {
	pub(crate) fn new(
		ctx: Arc<RuntimeContext>,
		namespace: RecordNamespace,
		keyset: Arc<Keyset>,
	) -> Self {
		Self {
			entries: Entries::new(ctx, RecordDomain::EncryptedRaw(namespace)),
			kind: EncryptedBytes(keyset),
		}
	}
	/// Authenticates one live record under its lock and, if necessary, encrypts
	/// its exact bytes under the current key. Preserves absolute expiration
	/// and representation without invoking a decoder.
	pub async fn reencrypt(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<crate::kv::RecordReencryption, ParanoidError> {
		self.entries.reencrypt(database, key, &self.kind.0).await
	}
}
impl PgDocuments {
	pub(crate) fn new(ctx: Arc<RuntimeContext>, namespace: RecordNamespace) -> Self {
		Self {
			entries: Entries::new(ctx, RecordDomain::Document(namespace)),
			kind: Documents,
		}
	}
	/// Reads exact encoded payloads without application decoders. The
	/// resulting handle cannot write. Encryption checks still apply.
	pub fn encoded(&self) -> crate::kv::PgEncodedDocuments {
		crate::kv::PgEncodedDocuments::new(self.entries.clone(), None)
	}
	/// Uses this codec for values. Keys, metadata and deletion always belong to
	/// the collection. A different codec does not select a different collection.
	pub fn using<T, C, Mode: Copy>(
		&self,
		codec: &DocumentCodec<T, C, Mode>,
	) -> PgDocument<T, C, Mode> {
		PgDocument::new(self.entries.clone(), codec.clone(), None)
	}
}
impl PgEncryptedDocuments {
	pub(crate) fn new(
		ctx: Arc<RuntimeContext>,
		namespace: RecordNamespace,
		keyset: Arc<Keyset>,
	) -> Self {
		Self {
			entries: Entries::new(ctx, RecordDomain::EncryptedDocument(namespace)),
			kind: EncryptedDocuments(keyset),
		}
	}
	/// Reads exact encoded payloads without application decoders. The
	/// resulting handle cannot write. Encryption checks still apply.
	pub fn encoded(&self) -> crate::kv::PgEncodedDocuments {
		crate::kv::PgEncodedDocuments::new(self.entries.clone(), Some(Arc::clone(&self.kind.0)))
	}
	/// Uses this codec for values. Keys, metadata and deletion always belong to
	/// the collection. A different codec does not select a different collection.
	pub fn using<T, C, Mode: Copy>(
		&self,
		codec: &DocumentCodec<T, C, Mode>,
	) -> PgDocument<T, C, Mode> {
		PgDocument::new(
			self.entries.clone(),
			codec.clone(),
			Some(Arc::clone(&self.kind.0)),
		)
	}
	/// Authenticates one live record under its lock and, if necessary, encrypts
	/// its exact bytes under the current key. Preserves absolute expiration
	/// and representation without invoking a decoder.
	pub async fn reencrypt(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
	) -> Result<crate::kv::RecordReencryption, ParanoidError> {
		self.entries.reencrypt(database, key, &self.kind.0).await
	}
}

/// Result of authenticating and rotating one record under lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordReencryption {
	/// No live record existed at the lock observation.
	Missing,
	/// Already authenticated with the current key.
	Unchanged,
	/// Authenticated with an older key and replaced under the current key.
	Reencrypted,
}

impl Entries {
	async fn reencrypt(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		keyset: &Keyset,
	) -> Result<RecordReencryption, ParanoidError> {
		use crate::kv::document::representation::Representation;
		use crate::kv::entries::{KvDomain, LockedWrite, MissingKeyPolicy};
		use crate::kv::raw::model::encryption::RecordEncryption;
		use primitives_rs::crypto::encryption::ReencryptResult;
		self.run_mutation(database, key, MissingKeyPolicy::Observe, |slot| {
			let Some(entry) = slot.live_row() else {
				return Ok((LockedWrite::KeepExisting, RecordReencryption::Missing));
			};
			let (header, envelope, cipher) = match self.domain() {
				KvDomain::ScopedEncryptedRaw | KvDomain::EncryptedRaw => (
					[].as_slice(),
					entry.body.as_slice(),
					RecordEncryption::raw(
						keyset,
						self.ctx.installation_id,
						self.native_collection(),
						key,
					)?,
				),
				KvDomain::ScopedEncryptedDocument | KvDomain::EncryptedDocument => {
					let document = Representation::parse(self, key, entry)?;
					(
						document.header,
						document.payload,
						RecordEncryption::document(
							keyset,
							self.ctx.installation_id,
							self.native_collection(),
							key,
							document.header,
							document.version,
						)?,
					)
				}
				_ => unreachable!("only encrypted collections support rotation"),
			};
			match cipher.reencrypt(envelope)? {
				ReencryptResult::Unchanged => {
					Ok((LockedWrite::KeepExisting, RecordReencryption::Unchanged))
				}
				ReencryptResult::Reencrypted(body) => {
					let body = if header.is_empty() {
						body
					} else {
						[header, body.as_slice()].concat()
					};
					Ok((
						LockedWrite::Set {
							body,
							schema_version: entry.schema_version,
							metadata: RecordMetadata {
								updated_at: slot.observed_at,
								..entry.metadata
							},
						},
						RecordReencryption::Reencrypted,
					))
				}
			}
		})
		.await
	}
}
