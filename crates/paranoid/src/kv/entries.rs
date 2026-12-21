//! Unified KV storage engine backing [`PgRaw`](crate::kv::PgRaw),
//! [`PgEncryptedRaw`](crate::kv::PgEncryptedRaw), and [`PgDocument`](crate::kv::PgDocument)
//! on the single `paranoid_kv` table with transparent `0.0.1-pre.14` online upgrade support.

use crate::installation::mode::RuntimeMode;
use std::sync::Arc;

use crate::contract::constants as c;
use crate::db::{AccessMode, PgQualifiedTableName, Tx, Write};
use crate::installation::context::RuntimeContext;
use crate::installation::layout::NativeCollection;
use crate::kv::Ttl;

use crate::kv::raw::model::types::{RecordContext, RecordDomain};
use crate::records::{
	RecordIdentity, RecordKey, RecordMetadata, RecordNamespace, StateTimestampMicros,
};
use crate::upgrade::from_v1::V1BridgeError;
use crate::upgrade::from_v1::kv::{V1KvRow, lazy_migrate_raw_key, lazy_migrate_raw_keys};

mod batch;
mod deletion;
mod point;
pub(crate) mod revision;

/// Storage domain discriminator stored in `paranoid_kv.domain`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum KvDomain {
	ScopedRaw,
	ScopedDocument,
	ScopedEncryptedRaw,
	ScopedEncryptedDocument,
	/// Raw bytes.
	Raw,
	/// Authenticated encrypted bytes.
	EncryptedRaw,
	/// Authenticated encrypted typed documents.
	EncryptedDocument,
	/// Typed versioned documents (`domain = 2`, `namespace = RecordNamespace::as_bytes()`).
	Document,
	/// A coalescing cache uses its name as the namespace and a bounded lease suffix or digest as the key.
	CacheEntry,
}

impl KvDomain {
	pub(crate) const fn as_i16(self) -> i16 {
		match self {
			Self::ScopedRaw => c::KV_DOMAIN_SCOPED_RAW,
			Self::Raw => c::KV_DOMAIN_RAW,
			Self::ScopedEncryptedRaw => c::KV_DOMAIN_SCOPED_ENCRYPTED_RAW,
			Self::EncryptedRaw => c::KV_DOMAIN_ENCRYPTED_RAW,
			Self::ScopedEncryptedDocument => c::KV_DOMAIN_SCOPED_ENCRYPTED_DOCUMENT,
			Self::EncryptedDocument => c::KV_DOMAIN_ENCRYPTED_DOCUMENT,
			Self::ScopedDocument => c::KV_DOMAIN_SCOPED_DOCUMENT,
			Self::Document => c::KV_DOMAIN_DOCUMENT,
			Self::CacheEntry => c::KV_DOMAIN_CACHE_ENTRY,
		}
	}
}

/// Operation labels emitted by [`Entries`] for one handle family (`PgRaw` or `PgDocument`).
pub(crate) struct EntryLabels {
	pub(crate) get: &'static str,
	pub(crate) exists: &'static str,
	pub(crate) get_header: &'static str,
	pub(crate) lifetime: &'static str,
	pub(crate) set: &'static str,
	pub(crate) set_if_absent: &'static str,
	pub(crate) delete: &'static str,
	pub(crate) delete_live: &'static str,
	pub(crate) touch: &'static str,
	pub(crate) set_ttl: &'static str,
	pub(crate) expire: &'static str,
	pub(crate) mutate: &'static str,
	pub(crate) get_many: &'static str,
	pub(crate) set_many: &'static str,
	pub(crate) delete_many: &'static str,
	pub(crate) count_live: &'static str,
	pub(crate) read_page: &'static str,
	pub(crate) acquire_slot: &'static str,
	pub(crate) cleanup_expired: &'static str,
}

pub(crate) static RAW_ENTRY_LABELS: EntryLabels = EntryLabels {
	get: c::KV_RAW_GET_BYTES_LABEL,
	exists: c::KV_RAW_EXISTS_LABEL,
	get_header: c::KV_RAW_GET_HEADER_LABEL,
	lifetime: c::KV_RAW_LIFETIME_LABEL,
	set: c::KV_RAW_SET_BYTES_LABEL,
	set_if_absent: c::KV_RAW_SET_BYTES_IF_ABSENT_LABEL,
	delete: c::KV_RAW_DELETE_LABEL,
	delete_live: c::KV_RAW_DELETE_LIVE_LABEL,
	touch: c::KV_RAW_TOUCH_LABEL,
	set_ttl: c::KV_RAW_SET_TTL_LABEL,
	expire: c::KV_RAW_EXPIRE_LABEL,
	mutate: c::KV_RAW_MUTATE_LABEL,
	get_many: c::KV_RAW_GET_MANY_LABEL,
	set_many: c::KV_RAW_SET_MANY_LABEL,
	delete_many: c::KV_RAW_DELETE_MANY_LABEL,
	count_live: c::KV_RAW_COUNT_LIVE_LABEL,
	read_page: c::KV_RAW_READ_PAGE_LABEL,
	acquire_slot: c::KV_RAW_ACQUIRE_SLOT_LABEL,
	cleanup_expired: c::KV_RAW_CLEANUP_EXPIRED_LABEL,
};

pub(crate) static DOCUMENT_ENTRY_LABELS: EntryLabels = EntryLabels {
	get: c::KV_DOCUMENT_GET_LABEL,
	exists: c::KV_DOCUMENT_GET_LABEL,
	get_header: c::KV_DOCUMENT_GET_LABEL,
	lifetime: c::KV_DOCUMENT_GET_LABEL,
	set: c::KV_DOCUMENT_SET_LABEL,
	set_if_absent: c::KV_DOCUMENT_SET_IF_ABSENT_LABEL,
	delete: c::KV_DOCUMENT_DELETE_LABEL,
	delete_live: c::KV_DOCUMENT_DELETE_LABEL,
	touch: c::KV_DOCUMENT_UPDATE_METADATA_LABEL,
	set_ttl: c::KV_DOCUMENT_UPDATE_METADATA_LABEL,
	expire: c::KV_DOCUMENT_UPDATE_METADATA_LABEL,
	mutate: c::KV_DOCUMENT_MUTATE_LABEL,
	get_many: c::KV_DOCUMENT_GET_MANY_LABEL,
	set_many: c::KV_DOCUMENT_SET_MANY_LABEL,
	delete_many: c::KV_DOCUMENT_DELETE_LABEL,
	count_live: c::KV_DOCUMENT_GET_LABEL,
	read_page: c::KV_DOCUMENT_GET_LABEL,
	acquire_slot: c::KV_DOCUMENT_ACQUIRE_SLOT_LABEL,
	cleanup_expired: c::KV_DOCUMENT_CLEANUP_EXPIRED_LABEL,
};

/// Address space for one collection, including its protection mode.
#[derive(Clone)]
pub(crate) struct Entries {
	pub(crate) ctx: Arc<RuntimeContext>,
	pub(crate) reads: Option<primitives_rs::coherence::ReadCollector>,
	domain: RecordDomain,
	pub(crate) labels: &'static EntryLabels,
}
impl Entries {
	pub(crate) fn new(ctx: Arc<RuntimeContext>, domain: RecordDomain) -> Self {
		let labels = match domain {
			RecordDomain::ScopedRaw(_)
			| RecordDomain::ScopedEncryptedRaw(_)
			| RecordDomain::Raw(_)
			| RecordDomain::EncryptedRaw(_) => &RAW_ENTRY_LABELS,
			RecordDomain::ScopedDocument(_)
			| RecordDomain::ScopedEncryptedDocument(_)
			| RecordDomain::Document(_)
			| RecordDomain::EncryptedDocument(_) => &DOCUMENT_ENTRY_LABELS,
		};
		Self {
			ctx,
			reads: None,
			domain,
			labels,
		}
	}

	pub(crate) fn domain(&self) -> KvDomain {
		match self.domain {
			RecordDomain::ScopedRaw(_) => KvDomain::ScopedRaw,
			RecordDomain::Raw(_) => KvDomain::Raw,
			RecordDomain::ScopedEncryptedRaw(_) => KvDomain::ScopedEncryptedRaw,
			RecordDomain::EncryptedRaw(_) => KvDomain::EncryptedRaw,
			RecordDomain::ScopedDocument(_) => KvDomain::ScopedDocument,
			RecordDomain::Document(_) => KvDomain::Document,
			RecordDomain::ScopedEncryptedDocument(_) => KvDomain::ScopedEncryptedDocument,
			RecordDomain::EncryptedDocument(_) => KvDomain::EncryptedDocument,
		}
	}

	pub(crate) fn namespace(&self) -> &RecordNamespace {
		match &self.domain {
			RecordDomain::ScopedRaw(namespace)
			| RecordDomain::Raw(namespace)
			| RecordDomain::ScopedEncryptedRaw(namespace)
			| RecordDomain::EncryptedRaw(namespace)
			| RecordDomain::ScopedDocument(namespace)
			| RecordDomain::Document(namespace)
			| RecordDomain::ScopedEncryptedDocument(namespace)
			| RecordDomain::EncryptedDocument(namespace) => namespace,
		}
	}

	// Bound the complete physical key before any operation can write a
	// placeholder or reserve part of a batch. Existing unscoped collections
	// can contain larger compressible keys and must remain readable.
	fn validate_key(&self, key: &RecordKey) -> Result<(), crate::ParanoidError> {
		self.validate_key_bytes(key.as_bytes())
	}

	fn validate_selection(
		&self,
		selection: &crate::kv::RecordKeySelection,
	) -> Result<(), crate::ParanoidError> {
		if let Some(prefix) = selection.prefix() {
			self.validate_key_bytes(prefix.as_bytes())?;
		}
		Ok(())
	}

	fn validate_key_bytes(&self, key: &[u8]) -> Result<(), crate::ParanoidError> {
		if matches!(
			self.domain(),
			KvDomain::ScopedRaw
				| KvDomain::ScopedDocument
				| KvDomain::ScopedEncryptedRaw
				| KvDomain::ScopedEncryptedDocument
		) && key.len().saturating_add(self.namespace_bytes().len()) > crate::kv::MAX_KEY_LEN
		{
			return Err(crate::ParanoidError::invalid_input(
				"key",
				"combined scoped namespace and record key exceed the key length limit",
			));
		}
		Ok(())
	}

	pub(crate) fn namespace_bytes(&self) -> &[u8] {
		self.namespace().as_bytes()
	}

	pub(crate) fn record_identity(&self, key: &RecordKey) -> Option<RecordIdentity> {
		Some(RecordIdentity::new(self.namespace().clone(), key.clone()))
	}

	pub(crate) fn native_collection(&self) -> NativeCollection<'_> {
		NativeCollection {
			domain: self.domain().as_i16(),
			namespace: self.namespace_bytes(),
		}
	}

	pub(crate) fn record_context(&self) -> RecordContext {
		RecordContext {
			installation_id: self.ctx.installation_id,
			domain: self.domain.clone(),
		}
	}

	pub(crate) fn v1_target(&self) -> (&PgQualifiedTableName, &[u8]) {
		(&self.ctx.v1_layout.core, c::V1_NAMESPACE_RAW_KV)
	}

	pub(crate) fn has_legacy_scope(&self) -> bool {
		crate::upgrade::from_v1::kv::has_v1_raw_records(self.domain(), self.namespace_bytes())
	}

	pub(crate) fn uses_v1(
		&self,
		tx: &Tx<'_, impl AccessMode>,
	) -> Result<bool, crate::error::ParanoidError> {
		if !self.has_legacy_scope() {
			tx.storage_mode().require_v2_storage()?;
		}
		Ok(tx.storage_mode() == RuntimeMode::V1Coexisting)
	}

	pub(crate) async fn maybe_lazy_migrate_key(
		&self,
		tx: &mut Tx<'_, Write>,
		key: &RecordKey,
	) -> Result<(), V1BridgeError> {
		if tx.storage_mode() != RuntimeMode::V2Migrating {
			return Ok(());
		}
		if self.has_legacy_scope() {
			lazy_migrate_raw_key(tx, &self.ctx, key.as_bytes()).await?;
		}
		Ok(())
	}

	pub(crate) async fn maybe_lazy_migrate_keys(
		&self,
		tx: &mut Tx<'_, Write>,
		keys: &[RecordKey],
	) -> Result<(), V1BridgeError> {
		if tx.storage_mode() != RuntimeMode::V2Migrating {
			return Ok(());
		}
		self.lazy_migrate_keys(tx, keys).await
	}

	pub(crate) async fn lazy_migrate_keys(
		&self,
		tx: &mut Tx<'_, Write>,
		keys: &[RecordKey],
	) -> Result<(), V1BridgeError> {
		if self.has_legacy_scope() {
			lazy_migrate_raw_keys(tx, &self.ctx, keys).await?;
		}
		Ok(())
	}

	pub(crate) fn decode_v1_row(row: V1KvRow) -> StoredEntry {
		StoredEntry {
			schema_version: None,
			body: row.body,
			metadata: RecordMetadata {
				expires_at: row.expires_at.map(StateTimestampMicros::new),
				updated_at: StateTimestampMicros::new(row.updated_at),
			},
		}
	}
}

/// Decoded storage row returned by [`Entries`].
pub(crate) struct StoredEntry {
	pub(crate) schema_version: Option<i32>,
	pub(crate) body: Vec<u8>,
	pub(crate) metadata: RecordMetadata,
}

/// Metadata mutation kind for [`Entries::update_metadata`].
#[derive(Clone, Copy)]
pub(crate) enum MetadataOp {
	Touch,
	SetTtl(Ttl),
	Expire,
}

/// Absent-key locking behavior for [`Entries::run_mutation`].
#[derive(Clone, Copy)]
pub(crate) enum MissingKeyPolicy {
	/// Insert an uncommitted absent-key placeholder so concurrent first writes serialize.
	Reserve,
	/// Lock an existing row without creating a placeholder when the key is absent.
	Observe,
}

/// Locked entry observation supplied to [`Entries::run_mutation`] callbacks.
pub(crate) struct LockedEntry {
	pub(crate) row: Option<StoredEntry>,
	pub(crate) observed_at: StateTimestampMicros,
}

impl LockedEntry {
	pub(crate) fn live_row(&self) -> Option<&StoredEntry> {
		self.row
			.as_ref()
			.filter(|entry| entry.metadata.is_live_at(self.observed_at))
	}

	pub(crate) fn has_stored_row(&self) -> bool {
		self.row.is_some()
	}
}

/// Storage write applied after a [`Entries::run_mutation`] callback decides.
pub(crate) enum LockedWrite {
	KeepExisting,
	Delete,
	Set {
		schema_version: Option<i32>,
		body: Vec<u8>,
		metadata: RecordMetadata,
	},
}
