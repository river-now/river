//! Binary parameters and explicit PostgreSQL literal encoding for [`PortableQuery`](super::PortableQuery) and
//! [`audited_sql!`](crate::audited_sql).
//!
//! # Injection safety
//!
//! Ordinary values travel separately in Bind. The following rules apply to explicit literals.
//! Every textual value uses PostgreSQL escape-string syntax (`E'...'`), writing `\` as `\\` and
//! `'` as `''`, which is deterministic regardless of `standard_conforming_strings` and
//! `backslash_quote`. Byte strings use `E'\\x<hex>'::pg_catalog.bytea` (`[0-9a-f]` only). Numerics
//! are Rust-typed and parenthesized, and `NaN`/`±∞` use PostgreSQL's `'NaN'` / `'Infinity'` float
//! literals. Every built-in cast qualifies its type with `pg_catalog.` so `search_path` cannot
//! alter the type. Arrays use the `ARRAY[...]` constructor so every element passes through the
//! same encoder. Types without a dedicated `PortableQueryArgument` implementation (`numeric`,
//! custom enums, domains, multidimensional arrays) can be bound through [`PgLiteral::TextCast`]
//! and [`PgLiteral::Array`]. Both use [`AuditedSql`](super::AuditedSql) fragments for type names.

use std::fmt::Write as _;

use primitives_rs::serialization::json;
use primitives_rs::serialization::json::{JsonError, JsonFormat, JsonLimits, SerializeOptions};

use super::wire::temporal::{DATE_JULIAN_DAYS, PgInstant};
use super::{AuditedSql, Parameter};
use crate::InvalidInputError;
#[cfg(feature = "uuid")]
use crate::contract::constants::PG_TYPE_UUID;
use crate::contract::constants::{
	PG_TEMPORAL_BC_SUFFIX, PG_TYPE_BOOL, PG_TYPE_BYTEA, PG_TYPE_BYTEA_ARRAY, PG_TYPE_DATE,
	PG_TYPE_FLOAT8, PG_TYPE_INT2, PG_TYPE_INT4, PG_TYPE_INT8, PG_TYPE_INT8_ARRAY, PG_TYPE_JSONB,
	PG_TYPE_TEXT_ARRAY, PG_TYPE_TIMESTAMPTZ,
};
use postgres_types::Type;

pub(crate) const MAX_PORTABLE_QUERY_JSON_CONTAINER_DEPTH: usize = 100;

/// A typed value rendered as a safely-escaped PostgreSQL literal for
/// [`PortableQuery::bind`](super::PortableQuery::bind).
///
/// Use [`PgLiteral::TextCast`] to bind types without a dedicated [`PortableQueryArgument`]
/// implementation (such as `numeric`, custom enums, or domains), and [`PgLiteral::Array`] for
/// custom-typed or multidimensional PostgreSQL arrays.
#[derive(Clone, PartialEq)]
pub enum PgLiteral<'a> {
	/// SQL `NULL`, rendered as `(NULL)`.
	Null,
	/// `boolean`, rendered as `(TRUE)` or `(FALSE)`.
	Bool(bool),
	/// `smallint`.
	I16(i16),
	/// `integer`.
	I32(i32),
	/// `bigint`.
	I64(i64),
	/// `double precision`. `NaN` and `±∞` render as PostgreSQL's special float literals
	/// (`'NaN'`, `'Infinity'`, `'-Infinity'`), which PostgreSQL stores natively. Every value
	/// renders as one parenthesized expression.
	F64(f64),
	/// `text`.
	Text(&'a str),
	/// `bytea`.
	Bytea(&'a [u8]),
	/// A textual value cast to a named PostgreSQL type, such as `pg_catalog.uuid`,
	/// `pg_catalog.timestamptz`, `pg_catalog.jsonb`, `pg_catalog.numeric`, an enum, or a domain.
	/// `value` is escaped identically to [`PgLiteral::Text`], and `pg_type` is an [`AuditedSql`]
	/// fragment. Qualify built-in types with `pg_catalog` so `search_path` cannot change the type.
	TextCast {
		/// The textual value, escaped identically to [`PgLiteral::Text`].
		value: &'a str,
		/// The PostgreSQL type to cast to, as an [`AuditedSql`] fragment.
		pg_type: AuditedSql,
	},
	/// A PostgreSQL array rendered with the `ARRAY[...]` constructor and cast to
	/// `element_pg_type` + `[]`, which keeps empty and all-`NULL` arrays unambiguous.
	///
	/// Elements may be nested [`PgLiteral::Array`] values to build multidimensional PostgreSQL
	/// arrays. PostgreSQL requires every sub-array at a given nesting depth to have the same
	/// length and rejects non-rectangular arrays with SQLSTATE `2202E`.
	Array {
		/// The array elements, each encoded as a nested literal.
		elements: &'a [PgLiteral<'a>],
		/// The element type name as an [`AuditedSql`] fragment (for example `pg_catalog.int4`,
		/// `pg_catalog.text`, or `pg_catalog.timestamptz`).
		element_pg_type: AuditedSql,
	},
}

impl std::fmt::Debug for PgLiteral<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("PgLiteral").finish_non_exhaustive()
	}
}

impl PgLiteral<'_> {
	fn encode_into(&self, out: &mut String) -> Result<(), InvalidInputError> {
		match self {
			Self::Null => out.push_str("(NULL)"),
			Self::Bool(value) => encode_bool_literal(*value, out),
			Self::I16(value) => encode_i16_literal(*value, out),
			Self::I32(value) => encode_i32_literal(*value, out),
			Self::I64(value) => encode_i64_literal(*value, out),
			Self::F64(value) => encode_f64_literal(*value, out),
			Self::Text(value) => encode_text_literal(value, out)?,
			Self::Bytea(value) => encode_bytea_literal(value, out),
			Self::TextCast { value, pg_type } => {
				encode_text_literal(value, out)?;
				out.push_str("::");
				out.push_str(pg_type.as_str());
			}
			Self::Array {
				elements,
				element_pg_type,
			} => {
				encode_array_literal(
					elements,
					element_pg_type.as_str(),
					true,
					|element, out| element.encode_into(out),
					out,
				)?;
			}
		}
		Ok(())
	}
}

/// Emits `ARRAY[e1,e2,...]::pg_type` (appending `[]` when `append_array_brackets` is true).
pub(super) fn encode_array_literal<T>(
	elements: &[T],
	pg_type: &str,
	append_array_brackets: bool,
	encode_element_fn: impl Fn(&T, &mut String) -> Result<(), InvalidInputError>,
	out: &mut String,
) -> Result<(), InvalidInputError> {
	out.push_str("ARRAY[");
	for (index, element) in elements.iter().enumerate() {
		if index > 0 {
			out.push(',');
		}
		encode_element_fn(element, out)?;
	}
	out.push_str("]::");
	out.push_str(pg_type);
	if append_array_brackets {
		out.push_str("[]");
	}
	Ok(())
}

/// Emits `value` as `(TRUE)` or `(FALSE)`. The parentheses make the literal an expression for
/// PostgreSQL's grammar so that it can never be parsed as a column label.
pub(super) fn encode_bool_literal(value: bool, out: &mut String) {
	out.push_str(if value { "(TRUE)" } else { "(FALSE)" });
}

// Parenthesized: PostgreSQL's `::` cast binds tighter than unary minus, so an unparenthesized
// negative literal like `-32768::smallint` parses as `-(32768::smallint)` and overflows before
// negation is applied.

/// Emits `value` as `(value)::pg_catalog.int2`.
pub(super) fn encode_i16_literal(value: i16, out: &mut String) {
	write!(out, "({value})::{PG_TYPE_INT2}").expect("write to String is infallible");
}

/// Emits `value` as `(value)::pg_catalog.int4`.
pub(super) fn encode_i32_literal(value: i32, out: &mut String) {
	write!(out, "({value})::{PG_TYPE_INT4}").expect("write to String is infallible");
}

/// Emits `value` as `(value)::pg_catalog.int8`.
pub(super) fn encode_i64_literal(value: i64, out: &mut String) {
	write!(out, "({value})::{PG_TYPE_INT8}").expect("write to String is infallible");
}

/// Emits a finite `value` as `(value::pg_catalog.float8)`, and `NaN`, `+∞`, and `-∞` as
/// `('NaN'::pg_catalog.float8)`, `('Infinity'::pg_catalog.float8)`, and
/// `('-Infinity'::pg_catalog.float8)`. The cast sits inside the parentheses because PostgreSQL
/// applies `::` before unary minus, so `(-0.0::pg_catalog.float8)` preserves negative zero.
pub(super) fn encode_f64_literal(value: f64, out: &mut String) {
	// `{:?}` produces a round-trippable decimal for finite values (for example `1.0`, not `1`).
	if value.is_nan() {
		write!(out, "('NaN'::{PG_TYPE_FLOAT8})").expect("write to String is infallible");
	} else if value == f64::INFINITY {
		write!(out, "('Infinity'::{PG_TYPE_FLOAT8})").expect("write to String is infallible");
	} else if value == f64::NEG_INFINITY {
		write!(out, "('-Infinity'::{PG_TYPE_FLOAT8})").expect("write to String is infallible");
	} else {
		write!(out, "({value:?}::{PG_TYPE_FLOAT8})").expect("write to String is infallible");
	}
}

/// Emits `value` as a PostgreSQL escape-string literal (`E'...'`), writing `\` as `\\` and `'` as
/// `''`. Rejects NUL bytes, which PostgreSQL `text` cannot store.
pub(super) fn encode_text_literal(value: &str, out: &mut String) -> Result<(), InvalidInputError> {
	if value.as_bytes().contains(&0) {
		return Err(InvalidInputError::new(
			"portable_query.literal",
			"text value contains a NUL byte, which Postgres text cannot represent",
		));
	}
	out.push_str("E'");
	for character in value.chars() {
		match character {
			'\\' => out.push_str("\\\\"),
			'\'' => out.push_str("''"),
			other => out.push(other),
		}
	}
	out.push('\'');
	Ok(())
}

/// Emits `bytes` as `E'\\x<hex>'::pg_catalog.bytea`.
pub(super) fn encode_bytea_literal(bytes: &[u8], out: &mut String) {
	out.push_str("E'\\\\x");
	for byte in bytes {
		write!(out, "{byte:02x}").expect("write to String is infallible");
	}
	write!(out, "'::{PG_TYPE_BYTEA}").expect("write to String is infallible");
}

/// A value accepted by [`PortableQuery::bind`](super::PortableQuery::bind).
/// Ordinary values and their `Option` forms are binary PostgreSQL parameters,
/// including typed nulls. Text binds as `text`, so use an explicit SQL cast
/// when the destination is an enum or domain. JSON values use `jsonb` with a
/// maximum of 100 arrays or objects along any path.
/// Binary parameters and literals encode [`time::OffsetDateTime`] and
/// [`std::time::SystemTime`] as finite `timestamptz` values in whole microseconds
/// from 2000-01-01 00:00:00 UTC, truncating toward that epoch.
/// The PostgreSQL range applies to the instant after accounting for its offset.
///
/// [`PgLiteral`] and [`PortableQuery::bind_literal`](super::PortableQuery::bind_literal)
/// explicitly request safe literal expressions. The resulting SQL can expose
/// the value in PostgreSQL logs. For a custom binary codec use
/// [`PortableQuery::dangerous_bind_with_codec`](super::PortableQuery::dangerous_bind_with_codec).
/// Encoding errors prevent execution. This trait is sealed.
///
///
/// ```compile_fail
/// struct Unchecked;
///
/// impl paranoid::db::PortableQueryArgument for Unchecked {
///     fn encode_portable_query_literal(
///         &self,
///         out: &mut String,
///     ) -> Result<(), paranoid::InvalidInputError> {
///         out.push_str("1");
///         Ok(())
///     }
///
///     fn encode_portable_query_null(out: &mut String) {
///         out.push_str("NULL");
///     }
/// }
/// ```
pub trait PortableQueryArgument: sealed::Sealed {
	#[doc(hidden)]
	fn parameter_type() -> Option<Type>;

	#[doc(hidden)]
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError>;

	/// Appends `self`, rendered as a Postgres literal, to `out`.
	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError>;

	/// Appends the `NULL` that stands for a missing value of this type to `out`, with the type
	/// that the rendering of this type's values has.
	fn encode_portable_query_null(out: &mut String);
}

mod sealed {
	pub trait Sealed {}

	impl<T: Sealed + ?Sized> Sealed for &T {}
	impl<T: Sealed> Sealed for Option<T> {}
	impl<T> Sealed for Vec<T> where [T]: Sealed {}
	impl Sealed for super::PgLiteral<'_> {}
	impl Sealed for bool {}
	impl Sealed for i16 {}
	impl Sealed for i32 {}
	impl Sealed for i64 {}
	impl Sealed for f64 {}
	impl Sealed for time::OffsetDateTime {}
	impl Sealed for std::time::SystemTime {}
	impl Sealed for time::Date {}
	impl Sealed for serde_json::Value {}
	#[cfg(feature = "uuid")]
	impl Sealed for uuid::Uuid {}
	impl Sealed for str {}
	impl Sealed for String {}
	impl Sealed for [u8] {}
	impl<const N: usize> Sealed for [u8; N] {}
	impl Sealed for [String] {}
	impl Sealed for [Vec<u8>] {}
	impl Sealed for [i64] {}
	impl Sealed for [Option<i64>] {}
}

/// Appends a `NULL` of `pg_type` to `out`.
fn encode_typed_null(pg_type: &str, out: &mut String) {
	out.push_str("NULL::");
	out.push_str(pg_type);
}

impl<T> PortableQueryArgument for &T
where
	T: PortableQueryArgument + ?Sized,
{
	fn parameter_type() -> Option<Type> {
		T::parameter_type()
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		(**self).binary_parameter()
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		(**self).encode_portable_query_literal(out)
	}

	fn encode_portable_query_null(out: &mut String) {
		T::encode_portable_query_null(out);
	}
}

impl<T> PortableQueryArgument for Vec<T>
where
	[T]: PortableQueryArgument,
{
	fn parameter_type() -> Option<Type> {
		<[T]>::parameter_type()
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		self.as_slice().binary_parameter()
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		self.as_slice().encode_portable_query_literal(out)
	}

	fn encode_portable_query_null(out: &mut String) {
		<[T]>::encode_portable_query_null(out);
	}
}

impl PortableQueryArgument for PgLiteral<'_> {
	fn parameter_type() -> Option<Type> {
		None
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		Ok(None)
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		self.encode_into(out)
	}

	fn encode_portable_query_null(out: &mut String) {
		out.push_str("NULL");
	}
}

impl PortableQueryArgument for bool {
	fn parameter_type() -> Option<Type> {
		Some(Type::BOOL)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		Parameter::encode(Type::BOOL, &self).map(Some)
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_bool_literal(*self, out);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_BOOL, out);
	}
}

impl PortableQueryArgument for i16 {
	fn parameter_type() -> Option<Type> {
		Some(Type::INT2)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		Parameter::encode(Type::INT2, &self).map(Some)
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_i16_literal(*self, out);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_INT2, out);
	}
}

impl PortableQueryArgument for i32 {
	fn parameter_type() -> Option<Type> {
		Some(Type::INT4)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		Parameter::encode(Type::INT4, &self).map(Some)
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_i32_literal(*self, out);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_INT4, out);
	}
}

impl PortableQueryArgument for i64 {
	fn parameter_type() -> Option<Type> {
		Some(Type::INT8)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		Parameter::encode(Type::INT8, &self).map(Some)
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_i64_literal(*self, out);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_INT8, out);
	}
}

impl PortableQueryArgument for f64 {
	fn parameter_type() -> Option<Type> {
		Some(Type::FLOAT8)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		Parameter::encode(Type::FLOAT8, &self).map(Some)
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_f64_literal(*self, out);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_FLOAT8, out);
	}
}

fn pg_year_and_era(year: i32) -> (i32, &'static str) {
	if year <= 0 {
		(1 - year, PG_TEMPORAL_BC_SUFFIX)
	} else {
		(year, "")
	}
}

fn encode_timestamp_literal(instant: PgInstant, out: &mut String) {
	let (year, month, day, time) = instant.utc_components();
	let (pg_year, era) = pg_year_and_era(year);
	let (hour, minute, second, micros) = time.as_hms_micro();
	write!(
		out,
		"E'{pg_year:04}-{:02}-{day:02}T{hour:02}:{minute:02}:{second:02}",
		u8::from(month),
	)
	.expect("write to String is infallible");
	if micros != 0 {
		write!(out, ".{micros:06}").expect("write to String is infallible");
		out.truncate(out.trim_end_matches('0').len());
	}
	write!(out, "Z{era}'::{PG_TYPE_TIMESTAMPTZ}").expect("write to String is infallible");
}

fn check_pg_date(date: time::Date, field: &'static str) -> Result<(), InvalidInputError> {
	if !DATE_JULIAN_DAYS.contains(&date.to_julian_day()) {
		return Err(InvalidInputError::new(
			field,
			"time::Date is outside PostgreSQL date range",
		));
	}
	Ok(())
}

impl PortableQueryArgument for time::OffsetDateTime {
	fn parameter_type() -> Option<Type> {
		Some(Type::TIMESTAMPTZ)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		let instant = PgInstant::from_offset_date_time(*self, "portable_query.bind")?;
		Ok(Some(Parameter::timestamptz(instant)))
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		let instant = PgInstant::from_offset_date_time(*self, "portable_query.literal")?;
		encode_timestamp_literal(instant, out);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_TIMESTAMPTZ, out);
	}
}

impl PortableQueryArgument for std::time::SystemTime {
	fn parameter_type() -> Option<Type> {
		Some(Type::TIMESTAMPTZ)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		let instant = PgInstant::from_system_time(*self, "portable_query.bind")?;
		Ok(Some(Parameter::timestamptz(instant)))
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		let instant = PgInstant::from_system_time(*self, "portable_query.literal")?;
		encode_timestamp_literal(instant, out);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_TIMESTAMPTZ, out);
	}
}

impl PortableQueryArgument for time::Date {
	fn parameter_type() -> Option<Type> {
		Some(Type::DATE)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		check_pg_date(*self, "portable_query.bind")?;
		Parameter::encode(Type::DATE, &self).map(Some)
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		check_pg_date(*self, "portable_query.literal")?;
		let (pg_year, era) = pg_year_and_era(self.year());
		let formatted = format!(
			"{pg_year:04}-{:02}-{:02}{era}",
			u8::from(self.month()),
			self.day()
		);
		encode_text_literal(&formatted, out)?;
		out.push_str("::");
		out.push_str(PG_TYPE_DATE);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_DATE, out);
	}
}

fn serialized_json(value: &serde_json::Value) -> Result<Vec<u8>, InvalidInputError> {
	// PostgreSQL applies jsonb validation after serde_json escapes control
	// characters in the text representation.
	json::serialize_to_vec(
		value,
		SerializeOptions {
			limits: JsonLimits {
				max_size: usize::MAX,
				max_depth: MAX_PORTABLE_QUERY_JSON_CONTAINER_DEPTH,
			},
			format: JsonFormat::Compact,
		},
	)
	.map_err(|error| match error {
		JsonError::TooDeep { .. } => InvalidInputError::new(
			"portable_query.literal",
			"serde_json::Value nests more than 100 arrays or objects along a path",
		),
		_ => InvalidInputError::new(
			"portable_query.literal",
			"serde_json::Value could not be serialized",
		),
	})
}
impl PortableQueryArgument for serde_json::Value {
	fn parameter_type() -> Option<Type> {
		Some(Type::JSONB)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		Ok(Some(Parameter::jsonb(&serialized_json(self)?)))
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		let formatted = serialized_json(self)?;
		let formatted = String::from_utf8(formatted).expect("serde_json writes UTF-8");
		encode_text_literal(&formatted, out)?;
		out.push_str("::");
		out.push_str(PG_TYPE_JSONB);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_JSONB, out);
	}
}

#[cfg(feature = "uuid")]
impl PortableQueryArgument for uuid::Uuid {
	fn parameter_type() -> Option<Type> {
		Some(Type::UUID)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		Parameter::encode(Type::UUID, &self).map(Some)
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_text_literal(&self.hyphenated().to_string(), out)?;
		out.push_str("::");
		out.push_str(PG_TYPE_UUID);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_UUID, out);
	}
}

impl PortableQueryArgument for str {
	fn parameter_type() -> Option<Type> {
		Some(Type::TEXT)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		if self.contains('\0') {
			return Err(InvalidInputError::new(
				"portable_query.bind",
				"text contains a NUL byte",
			));
		}
		Parameter::encode(Type::TEXT, &self).map(Some)
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_text_literal(self, out)
	}

	/// Text renders as an untyped string constant, so its `NULL` is untyped too.
	fn encode_portable_query_null(out: &mut String) {
		out.push_str("NULL");
	}
}

impl PortableQueryArgument for String {
	fn parameter_type() -> Option<Type> {
		Some(Type::TEXT)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		if self.contains('\0') {
			return Err(InvalidInputError::new(
				"portable_query.bind",
				"text contains a NUL byte",
			));
		}
		Parameter::encode(Type::TEXT, &self).map(Some)
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		self.as_str().encode_portable_query_literal(out)
	}

	fn encode_portable_query_null(out: &mut String) {
		str::encode_portable_query_null(out);
	}
}

impl PortableQueryArgument for [u8] {
	fn parameter_type() -> Option<Type> {
		Some(Type::BYTEA)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		Parameter::encode(Type::BYTEA, &self).map(Some)
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_bytea_literal(self, out);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_BYTEA, out);
	}
}

impl<const N: usize> PortableQueryArgument for [u8; N] {
	fn parameter_type() -> Option<Type> {
		Some(Type::BYTEA)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		self.as_slice().binary_parameter()
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		self.as_slice().encode_portable_query_literal(out)
	}

	fn encode_portable_query_null(out: &mut String) {
		<[u8]>::encode_portable_query_null(out);
	}
}

impl<T> PortableQueryArgument for Option<T>
where
	T: PortableQueryArgument,
{
	fn parameter_type() -> Option<Type> {
		T::parameter_type()
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		match self {
			Some(value) => value.binary_parameter(),
			None => Ok(T::parameter_type().map(Parameter::null)),
		}
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		match self {
			Some(value) => value.encode_portable_query_literal(out),
			None => {
				T::encode_portable_query_null(out);
				Ok(())
			}
		}
	}

	fn encode_portable_query_null(out: &mut String) {
		T::encode_portable_query_null(out);
	}
}

impl PortableQueryArgument for [String] {
	fn parameter_type() -> Option<Type> {
		Some(Type::TEXT_ARRAY)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		if self.iter().any(|value| value.contains('\0')) {
			return Err(InvalidInputError::new(
				"portable_query.bind",
				"text contains a NUL byte",
			));
		}
		Parameter::encode(Type::TEXT_ARRAY, &self).map(Some)
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_array_literal(
			self,
			PG_TYPE_TEXT_ARRAY,
			false,
			|element, out| element.as_str().encode_portable_query_literal(out),
			out,
		)
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_TEXT_ARRAY, out);
	}
}

impl PortableQueryArgument for [Vec<u8>] {
	fn parameter_type() -> Option<Type> {
		Some(Type::BYTEA_ARRAY)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		Parameter::encode(Type::BYTEA_ARRAY, &self).map(Some)
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_array_literal(
			self,
			PG_TYPE_BYTEA_ARRAY,
			false,
			|element, out| element.as_slice().encode_portable_query_literal(out),
			out,
		)
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_BYTEA_ARRAY, out);
	}
}

impl PortableQueryArgument for [i64] {
	fn parameter_type() -> Option<Type> {
		Some(Type::INT8_ARRAY)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		Parameter::encode(Type::INT8_ARRAY, &self).map(Some)
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_array_literal(
			self,
			PG_TYPE_INT8_ARRAY,
			false,
			|element, out| element.encode_portable_query_literal(out),
			out,
		)
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_INT8_ARRAY, out);
	}
}

impl PortableQueryArgument for [Option<i64>] {
	fn parameter_type() -> Option<Type> {
		Some(Type::INT8_ARRAY)
	}
	fn binary_parameter(&self) -> Result<Option<Parameter>, InvalidInputError> {
		Parameter::encode(Type::INT8_ARRAY, &self).map(Some)
	}

	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_array_literal(
			self,
			PG_TYPE_INT8_ARRAY,
			false,
			|element, out| element.encode_portable_query_literal(out),
			out,
		)
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_INT8_ARRAY, out);
	}
}
