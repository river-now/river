//! Borrowed and owned JSON state documents with parsed schema and version metadata.

use crate::contract::StateDocumentWire;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{borrow::Cow, fmt};
use zeroize::Zeroizing;

// The outer object adds one level to the 127 that serde_json accepts by default.
const DEFAULT_ENVELOPE_MAX_DEPTH: usize = 128;

fn check_depth(bytes: &[u8], max_depth: usize) -> Result<(), StateDocumentError> {
	if crate::serialization::limits::exceeds_max_nesting_depth(bytes, max_depth) {
		return Err(StateDocumentError::TooDeep {
			max: DEFAULT_ENVELOPE_MAX_DEPTH,
		});
	}
	Ok(())
}

pub(super) fn check_payload(bytes: &[u8]) -> Result<(), StateDocumentError> {
	std::str::from_utf8(bytes).map_err(|_| StateDocumentError::NonUtf8)?;
	check_depth(bytes, DEFAULT_ENVELOPE_MAX_DEPTH - 1)
}

fn check_metadata(schema: &str, version: u32) -> Result<(), StateDocumentError> {
	if schema.is_empty() {
		return Err(StateDocumentError::EmptySchema);
	}
	if version == 0 {
		return Err(StateDocumentError::VersionIsZero);
	}
	Ok(())
}

/// A structurally valid state envelope with a borrowed JSON payload.
///
/// The caller selects which schema identifiers and versions it accepts.
/// [`super::StateSchema::parse_document`] additionally checks the schema identity.
pub struct ParsedStateDocument<'a>(StateDocumentWire<'a, &'a RawValue>);

impl<'a> ParsedStateDocument<'a> {
	/// Parses one JSON object without decoding its payload. The schema is
	/// borrowed unless it contains JSON escapes.
	pub fn from_slice(bytes: &'a [u8]) -> Result<Self, StateDocumentError> {
		let text = std::str::from_utf8(bytes).map_err(|_| StateDocumentError::NonUtf8)?;
		check_depth(bytes, DEFAULT_ENVELOPE_MAX_DEPTH)?;
		Self::parse(text)
	}

	fn parse(text: &'a str) -> Result<Self, StateDocumentError> {
		// Serde's struct derive also accepts positional arrays, which omit
		// the field names that identify this envelope.
		if !text.trim_ascii_start().starts_with('{') {
			return Err(json_error(serde::de::Error::custom(
				"expected a state document object",
			)));
		}
		let document: StateDocumentWire<'_, &RawValue> =
			serde_json::from_str(text).map_err(json_error)?;
		check_metadata(&document.schema, document.version)?;
		Ok(Self(document))
	}

	/// Returns the nonempty schema identifier.
	pub fn schema_identifier(&self) -> &str {
		&self.0.schema
	}

	/// Returns the positive version without asserting that a reader supports it.
	pub fn version(&self) -> u32 {
		self.0.version
	}

	/// Returns the exact JSON payload bytes without decoding them.
	pub fn state(&self) -> &'a [u8] {
		self.raw_state().get().as_bytes()
	}

	/// Borrows the JSON payload for embedding in another document.
	pub fn raw_state(&self) -> &'a RawValue {
		self.0.state
	}
}

/// Serializes a state envelope without selecting a registered codec. Pass a
/// [`RawValue`] to preserve a previously encoded payload's JSON spelling.
/// The depth check applies to the complete output. Callers bound the input
/// and the serializer's resource use.
pub fn encode_state_document<T: Serialize + ?Sized>(
	schema: &str,
	version: u32,
	state: &T,
) -> Result<Vec<u8>, StateDocumentError> {
	check_metadata(schema, version)?;
	let mut bytes = Zeroizing::new(Vec::new());
	serde_json::to_writer(
		&mut *bytes,
		&StateDocumentWire {
			schema: Cow::Borrowed(schema),
			version,
			state,
		},
	)
	.map_err(json_error)?;
	check_depth(&bytes, DEFAULT_ENVELOPE_MAX_DEPTH)?;
	Ok(std::mem::take(&mut *bytes))
}

/// An exact encoded JSON state document with parsed schema and version metadata.
///
/// Structural parsing does not select a registered codec or authenticate the payload.
#[derive(Clone)]
pub struct EncodedStateDocument {
	encoded: Box<RawValue>,
	schema_identifier: String,
	version: u32,
}

impl EncodedStateDocument {
	/// Parses an owned JSON value without interpreting its state payload.
	///
	/// Inputs nested deeper than the default envelope depth limit are rejected with
	/// [`StateDocumentError::TooDeep`].
	pub fn from_raw(encoded: Box<RawValue>) -> Result<Self, StateDocumentError> {
		check_depth(encoded.get().as_bytes(), DEFAULT_ENVELOPE_MAX_DEPTH)?;
		Self::parse_raw(encoded)
	}

	fn parse_raw(encoded: Box<RawValue>) -> Result<Self, StateDocumentError> {
		let ParsedStateDocument(document) = ParsedStateDocument::parse(encoded.get())?;
		let schema = document.schema.into_owned();
		let version = document.version;
		Ok(Self {
			encoded,
			schema_identifier: schema,
			version,
		})
	}

	/// Parses UTF-8 JSON bytes without interpreting the state. Whitespace
	/// outside the root object is discarded.
	pub fn from_encoded(encoded: Vec<u8>) -> Result<Self, StateDocumentError> {
		let encoded = String::from_utf8(encoded).map_err(|_| StateDocumentError::NonUtf8)?;
		check_depth(encoded.as_bytes(), DEFAULT_ENVELOPE_MAX_DEPTH)?;
		let raw = RawValue::from_string(encoded).map_err(json_error)?;
		Self::parse_raw(raw)
	}

	/// Returns the nonempty schema identifier.
	pub fn schema_identifier(&self) -> &str {
		&self.schema_identifier
	}
	/// Returns the positive encoded version.
	pub fn version(&self) -> u32 {
		self.version
	}
	/// Returns the stored JSON bytes, preserving payload number precision.
	pub fn as_bytes(&self) -> &[u8] {
		self.encoded.get().as_bytes()
	}
	/// Exact document equality preserves wide integers and never ignores a value change.
	pub fn matches_document(&self, other: &Self) -> bool {
		self.encoded.get() == other.encoded.get()
	}
}

impl fmt::Debug for EncodedStateDocument {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("EncodedStateDocument")
			.field("version", &self.version)
			.finish_non_exhaustive()
	}
}

impl Serialize for EncodedStateDocument {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		self.encoded.serialize(serializer)
	}
}

impl<'de> Deserialize<'de> for EncodedStateDocument {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		Self::parse_raw(Box::<RawValue>::deserialize(deserializer)?)
			.map_err(serde::de::Error::custom)
	}
}

/// Structural envelope rejection without printing identifiers or encoded contents.
#[derive(Debug, thiserror::Error)]
pub enum StateDocumentError {
	#[error("state document schema must not be empty")]
	/// The schema identifier was empty.
	EmptySchema,
	#[error("state document version must be positive")]
	/// The version was zero.
	VersionIsZero,
	#[error("state document encoding is not UTF-8")]
	/// The input bytes were not UTF-8.
	NonUtf8,
	#[error("state document JSON exceeds maximum nesting depth of {max}")]
	/// The JSON document exceeded the maximum nesting depth.
	TooDeep {
		/// Maximum allowed nesting depth.
		max: usize,
	},
	#[error("state document JSON is invalid: {category:?} at line {line}, column {column}")]
	/// JSON parsing rejected the document structure.
	Json {
		/// The JSON parser error category.
		category: serde_json::error::Category,
		/// The one-based line number.
		line: usize,
		/// The parser column number.
		column: usize,
	},
}

pub(super) fn json_error(error: serde_json::Error) -> StateDocumentError {
	StateDocumentError::Json {
		category: error.classify(),
		line: error.line(),
		column: error.column(),
	}
}
