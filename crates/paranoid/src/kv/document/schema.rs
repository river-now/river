//! Versioned codecs for key-addressed typed documents.

use std::fmt;
use std::sync::Arc;

use crate::invalid_input::InvalidInputError;
use crate::records::state_schema::{StateSchema, StateSchemaError, WriterVersion, validate_schema};
use primitives_rs::secret_bytes::SecretBytes;

/// A document handle with this mode exposes only reads.
#[derive(Clone, Copy, Debug)]
pub struct DocumentReader;

/// A document handle with this mode writes one explicitly selected representation.
#[derive(Clone, Copy, Debug)]
pub struct DocumentWriter(WriterVersion);

/// A versioned document schema for use in any document collection. Construction performs no database work.
///
/// Deploy decoders for a new version to every reader before selecting that version
/// for writes. Reads decode the stored version without rewriting it.
pub struct DocumentCodec<T, C, Mode = DocumentWriter> {
	schema: Arc<StateSchema<T, C>>,
	mode: Mode,
}

impl<T, C> DocumentCodec<T, C> {
	/// Selects the version for writes. The schema may mix binary and JSON representations.
	pub fn new(
		schema: Arc<StateSchema<T, C>>,
		writer_version: u32,
	) -> Result<Self, InvalidInputError> {
		let writer = WriterVersion::new(&schema, writer_version)?;
		Ok(Self {
			schema,
			mode: DocumentWriter(writer),
		})
	}

	/// Accepts a schema with or without encoders and exposes only reads.
	pub fn read_only(
		schema: Arc<StateSchema<T, C>>,
	) -> Result<DocumentCodec<T, C, DocumentReader>, InvalidInputError> {
		validate_schema(&schema)?;
		Ok(DocumentCodec {
			schema,
			mode: DocumentReader,
		})
	}

	/// Returns the version for new and replacement documents.
	pub fn writer_version(&self) -> u32 {
		self.mode.0.version()
	}

	// StateSchema checks the wire bytes before relinquishing its zeroizing buffer.
	pub(crate) fn encode(&self, value: &T) -> Result<(i32, SecretBytes), StateSchemaError<C>> {
		let version = self.writer_version();
		let body = SecretBytes::from_vec(self.schema.encode(version, value)?);
		Ok((self.mode.0.stored(), body))
	}
}

impl<T, C, Mode> DocumentCodec<T, C, Mode> {
	/// Returns the document schema.
	pub fn schema(&self) -> &StateSchema<T, C> {
		&self.schema
	}

	/// Returns the schema identifier.
	pub fn schema_identifier(&self) -> &'static str {
		self.schema.identifier()
	}
}

impl<T, C, Mode: Copy> Clone for DocumentCodec<T, C, Mode> {
	fn clone(&self) -> Self {
		Self {
			schema: Arc::clone(&self.schema),
			mode: self.mode,
		}
	}
}

impl<T, C, Mode: fmt::Debug> fmt::Debug for DocumentCodec<T, C, Mode> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("DocumentCodec")
			.field("schema_identifier", &self.schema_identifier())
			.field("mode", &self.mode)
			.finish_non_exhaustive()
	}
}
