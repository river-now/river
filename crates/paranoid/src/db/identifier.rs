use std::fmt;
use std::str::FromStr;

use crate::InvalidInputError;

/// Maximum byte length for a Postgres identifier.
pub const MAX_PG_IDENTIFIER_LEN: usize = 63;

/// A validated unqualified Postgres identifier.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PgIdentifier(String);

/// A validated Postgres schema name.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PgSchemaName(PgIdentifier);

/// A validated table name that always carries its schema, which means that it names the same
/// relation in every session regardless of `search_path`.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PgQualifiedTableName {
	schema: PgSchemaName,
	table: PgIdentifier,
}

/// Display wrapper that emits a quoted Postgres identifier.
#[derive(Clone, Copy, Debug)]
pub struct QuotedPgIdentifier<'a>(&'a PgIdentifier);

/// Display wrapper that emits a quoted Postgres qualified table name.
#[derive(Clone, Copy, Debug)]
pub struct QuotedPgQualifiedTableName<'a>(&'a PgQualifiedTableName);

impl PgIdentifier {
	/// Validates and copies an unqualified Postgres identifier.
	pub fn new(input: impl AsRef<str>) -> Result<Self, InvalidInputError> {
		let input = input.as_ref();
		validate_pg_identifier(input)?;
		Ok(Self(input.to_owned()))
	}

	/// Returns the validated identifier text.
	pub fn as_str(&self) -> &str {
		&self.0
	}

	/// Returns a display wrapper for quoted SQL generation.
	pub fn quoted(&self) -> QuotedPgIdentifier<'_> {
		QuotedPgIdentifier(self)
	}
}

impl PgSchemaName {
	/// Wraps a validated identifier as a schema name.
	pub fn new(identifier: PgIdentifier) -> Self {
		Self(identifier)
	}

	/// Validates and copies a Postgres schema name.
	pub fn from_identifier_text(input: impl AsRef<str>) -> Result<Self, InvalidInputError> {
		Ok(Self(PgIdentifier::new(input)?))
	}

	/// Returns the schema identifier.
	pub fn identifier(&self) -> &PgIdentifier {
		&self.0
	}

	/// Returns the validated schema text.
	pub fn as_str(&self) -> &str {
		self.0.as_str()
	}
}

impl PgQualifiedTableName {
	/// Creates a table name from validated schema and table parts.
	pub fn new(schema: PgSchemaName, table: PgIdentifier) -> Self {
		Self { schema, table }
	}

	/// Returns the schema name.
	pub fn schema(&self) -> &PgSchemaName {
		&self.schema
	}

	/// Returns the table identifier.
	pub fn table(&self) -> &PgIdentifier {
		&self.table
	}

	/// Returns a display wrapper for quoted SQL generation.
	pub fn quoted(&self) -> QuotedPgQualifiedTableName<'_> {
		QuotedPgQualifiedTableName(self)
	}
}

impl fmt::Display for QuotedPgIdentifier<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "\"{}\"", self.0.as_str())
	}
}

impl fmt::Display for QuotedPgQualifiedTableName<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"{}.{}",
			self.0.schema().identifier().quoted(),
			self.0.table().quoted()
		)
	}
}

impl FromStr for PgIdentifier {
	type Err = InvalidInputError;

	fn from_str(input: &str) -> Result<Self, Self::Err> {
		Self::new(input)
	}
}

impl FromStr for PgSchemaName {
	type Err = InvalidInputError;

	fn from_str(input: &str) -> Result<Self, Self::Err> {
		Self::from_identifier_text(input)
	}
}

fn validate_pg_identifier(input: &str) -> Result<(), InvalidInputError> {
	if input.is_empty() {
		return Err(InvalidInputError::new(
			"pg_identifier",
			"Postgres identifier must not be empty",
		));
	}
	if input.len() > MAX_PG_IDENTIFIER_LEN {
		return Err(InvalidInputError::new(
			"pg_identifier",
			format!(
				"Postgres identifier is {} bytes, maximum is {MAX_PG_IDENTIFIER_LEN}",
				input.len()
			),
		));
	}

	let bytes = input.as_bytes();
	let first = bytes[0];
	if !is_pg_identifier_first_byte(first) {
		return Err(InvalidInputError::new(
			"pg_identifier",
			format!(
				"Postgres identifier first byte 0x{first:02x} is not an ASCII letter or underscore"
			),
		));
	}

	for (index, byte) in bytes.iter().copied().enumerate().skip(1) {
		if !is_pg_identifier_trailing_byte(byte) {
			return Err(InvalidInputError::new(
				"pg_identifier",
				format!(
					"Postgres identifier byte 0x{byte:02x} at index {index} is not an ASCII letter, digit, or underscore"
				),
			));
		}
	}

	Ok(())
}

fn is_pg_identifier_first_byte(byte: u8) -> bool {
	byte == b'_' || byte.is_ascii_alphabetic()
}

fn is_pg_identifier_trailing_byte(byte: u8) -> bool {
	is_pg_identifier_first_byte(byte) || byte.is_ascii_digit()
}
