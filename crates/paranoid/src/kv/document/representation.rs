//! A document body carries its schema identity and format outside the encoded
//! payload. Readers authenticate those exact bytes and the version column before
//! codec dispatch. Rotation needs no registry of application decoders.

use crate::kv::entries::{Entries, StoredEntry};
use crate::kv::{ParanoidError, RecordKey, StateRepresentationFormat};
use crate::records::state_schema::format_code;

pub(super) fn header(
	identifier: &str,
	format: StateRepresentationFormat,
) -> Result<Vec<u8>, ParanoidError> {
	let length = u32::try_from(identifier.len()).map_err(|_| {
		ParanoidError::invalid_input(
			"schema_identifier",
			"identifier exceeds the document length domain",
		)
	})?;
	let mut bytes = Vec::with_capacity(6 + identifier.len());
	bytes.extend_from_slice(&length.to_be_bytes());
	bytes.extend_from_slice(identifier.as_bytes());
	bytes.extend_from_slice(&format_code(format).to_be_bytes());
	Ok(bytes)
}

pub(in crate::kv) struct Representation<'a> {
	pub(in crate::kv) header: &'a [u8],
	pub(in crate::kv) payload: &'a [u8],
	pub(in crate::kv) version: i32,
	pub(super) identifier: &'a str,
	pub(super) format: i16,
}

impl<'a> Representation<'a> {
	pub(in crate::kv) fn parse(
		entries: &Entries,
		key: &RecordKey,
		entry: &'a StoredEntry,
	) -> Result<Self, ParanoidError> {
		Self::from_entry(entry).ok_or_else(|| {
			ParanoidError::corrupt_record(
				entries.record_identity(key),
				"document schema identity, version or format missing or invalid",
			)
		})
	}

	fn from_entry(entry: &'a StoredEntry) -> Option<Self> {
		let version = entry.schema_version.filter(|v| *v > 0)?;
		let (length, rest) = entry.body.split_first_chunk::<4>()?;
		let (identifier, rest) = rest.split_at_checked(u32::from_be_bytes(*length) as usize)?;
		let identifier = std::str::from_utf8(identifier)
			.ok()
			.filter(|s| !s.is_empty())?;
		let (format, payload) = rest.split_first_chunk::<2>()?;
		let header = &entry.body[..entry.body.len() - payload.len()];
		Some(Self {
			header,
			payload,
			identifier,
			version,
			format: i16::from_be_bytes(*format),
		})
	}
}

use crate::db::{Database, Read};
use crate::kv::raw::model::encryption::RecordEncryption;
use crate::kv::{RecordMetadata, RecordPageOutcome, RecordPageRequest, RecordValuePageEntry};
use primitives_rs::{crypto::keysets::Keyset, secret_bytes::SecretBytes};
use std::sync::Arc;

impl Representation<'_> {
	/// Keep plaintext borrowed on the ordinary unencrypted read path.
	pub(super) fn open(
		&self,
		entries: &Entries,
		key: &RecordKey,
		keyset: Option<&Keyset>,
	) -> Result<Option<SecretBytes>, ParanoidError> {
		let Some(keyset) = keyset else {
			return Ok(None);
		};
		let cipher = RecordEncryption::document(
			keyset,
			entries.ctx.installation_id,
			entries.native_collection(),
			key,
			self.header,
			self.version,
		)?;
		Ok(Some(cipher.decrypt(self.payload)?))
	}
}

/// Read-only access to exact encoded representations for inspection or
/// migration. An encrypted collection authenticates each representation
/// before exposing any bytes. No application decoder runs.
#[derive(Clone)]
pub struct PgEncodedDocuments {
	entries: Entries,
	keyset: Option<Arc<Keyset>>,
}

/// A stored representation, including any format-specific framing added by
/// the application's encoder. The payload is cleared when dropped.
pub struct EncodedDocument {
	/// Schema identifier supplied by the writer.
	pub schema_identifier: String,
	/// Stored representation version.
	pub schema_version: u32,
	/// Registered encoding of this version.
	pub format: StateRepresentationFormat,
	/// Exact application bytes. Copies are the caller's responsibility.
	pub payload: SecretBytes,
	/// The record's expiration and modification timestamps.
	pub metadata: RecordMetadata,
}

impl std::fmt::Debug for EncodedDocument {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter
			.debug_struct("EncodedDocument")
			.finish_non_exhaustive()
	}
}

impl PgEncodedDocuments {
	pub(in crate::kv) fn new(entries: Entries, keyset: Option<Arc<Keyset>>) -> Self {
		Self { entries, keyset }
	}

	/// Reads the exact live representation. Missing and expired keys return `None`.
	pub async fn get(
		&self,
		database: impl Database<Read>,
		key: &RecordKey,
	) -> Result<Option<EncodedDocument>, ParanoidError> {
		let pending = self.entries.pending_read();
		pending.finish(
			self.entries
				.get(database, key)
				.await?
				.map(|entry| self.open(key, entry))
				.transpose(),
		)
	}

	/// Returns one page in key order. The byte limit covers stored keys and
	/// bodies, including the document header and encryption overhead.
	pub async fn read_page(
		&self,
		database: impl Database<Read>,
		request: &RecordPageRequest,
	) -> Result<RecordPageOutcome<RecordValuePageEntry<EncodedDocument>>, ParanoidError> {
		let pending = self.entries.pending_read();
		pending.finish(
			self.entries
				.read_values(database, request, |key, entry| {
					let value = self.open(&key, entry)?;
					Ok(RecordValuePageEntry { key, value })
				})
				.await,
		)
	}

	fn open(&self, key: &RecordKey, entry: StoredEntry) -> Result<EncodedDocument, ParanoidError> {
		use crate::contract::constants as c;
		let document = Representation::parse(&self.entries, key, &entry)?;
		let plaintext = document.open(&self.entries, key, self.keyset.as_deref())?;
		let format = match document.format {
			c::STATE_FORMAT_JSON => StateRepresentationFormat::Json,
			c::STATE_FORMAT_BYTES => StateRepresentationFormat::Bytes,
			_ => {
				return Err(ParanoidError::corrupt_record(
					self.entries.record_identity(key),
					"document representation format is unknown",
				));
			}
		};
		Ok(EncodedDocument {
			schema_identifier: document.identifier.to_owned(),
			schema_version: document.version.cast_unsigned(),
			format,
			payload: plaintext.unwrap_or_else(|| SecretBytes::from_vec(document.payload.to_vec())),
			metadata: entry.metadata,
		})
	}
}
