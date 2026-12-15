//! Document scopes and versioned codecs for key-addressed typed documents.

use std::fmt;
use std::sync::Arc;

use crate::invalid_input::InvalidInputError;
use crate::records::RecordNamespace;
use crate::records::state_schema::{StateSchema, StateSchemaError, WriterVersion, validate_schema};

/// A document handle with this mode exposes only reads.
#[derive(Clone, Copy, Debug)]
pub struct DocumentReader;

/// A document handle with this mode writes one explicitly selected representation.
#[derive(Clone, Copy, Debug)]
pub struct DocumentWriter(WriterVersion);

/// A namespace and its versioned document schema. Construction performs no database work.
///
/// Deploy decoders for a new version to every reader before selecting that version
/// for writes. Reads decode the stored version without rewriting it.
pub struct DocumentScope<T, C, Mode = DocumentWriter> {
	namespace: RecordNamespace,
	schema: Arc<StateSchema<T, C>>,
	mode: Mode,
}

impl<T, C> DocumentScope<T, C> {
	/// Selects the version for writes. The schema may mix binary and JSON representations.
	pub fn new(
		namespace: RecordNamespace,
		schema: StateSchema<T, C>,
		writer_version: u32,
	) -> Result<Self, InvalidInputError> {
		let writer = WriterVersion::new(&schema, writer_version)?;
		Ok(Self {
			namespace,
			schema: Arc::new(schema),
			mode: DocumentWriter(writer),
		})
	}

	/// Accepts a schema with or without encoders and exposes only reads.
	pub fn read_only(
		namespace: RecordNamespace,
		schema: StateSchema<T, C>,
	) -> Result<DocumentScope<T, C, DocumentReader>, InvalidInputError> {
		validate_schema(&schema)?;
		Ok(DocumentScope {
			namespace,
			schema: Arc::new(schema),
			mode: DocumentReader,
		})
	}

	/// Returns the version for new and replacement documents.
	pub fn writer_version(&self) -> u32 {
		self.mode.0.version()
	}

	// Validate that the selected decoder accepts the bytes before persistence.
	pub(crate) fn encode(&self, value: &T) -> Result<(i32, Vec<u8>), StateSchemaError<C>> {
		let version = self.writer_version();
		let body = self.schema.encode(version, value)?;
		self.schema.decode(version, &body)?;
		Ok((self.mode.0.stored(), body))
	}
}

impl<T, C, Mode> DocumentScope<T, C, Mode> {
	/// Returns the document namespace.
	pub fn namespace(&self) -> &RecordNamespace {
		&self.namespace
	}

	/// Returns the document schema.
	pub fn schema(&self) -> &StateSchema<T, C> {
		&self.schema
	}

	/// Returns the schema identifier.
	pub fn schema_identifier(&self) -> &'static str {
		self.schema.identifier()
	}
}

impl<T, C, Mode: Copy> Clone for DocumentScope<T, C, Mode> {
	fn clone(&self) -> Self {
		Self {
			namespace: self.namespace.clone(),
			schema: Arc::clone(&self.schema),
			mode: self.mode,
		}
	}
}

impl<T, C, Mode: fmt::Debug> fmt::Debug for DocumentScope<T, C, Mode> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("DocumentScope")
			.field("schema_identifier", &self.schema_identifier())
			.field("mode", &self.mode)
			.finish_non_exhaustive()
	}
}
