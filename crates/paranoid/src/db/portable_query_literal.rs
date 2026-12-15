//! Safe PostgreSQL literal encoding for [`PortableQuery`](super::PortableQuery) and
//! [`audited_sql!`](crate::audited_sql).
//!
//! # Injection safety
//!
//! Values are rendered as PostgreSQL literals, so encoding correctness guarantees injection safety.
//! Every textual value uses PostgreSQL escape-string syntax (`E'...'`), writing `\` as `\\` and
//! `'` as `''`, which is deterministic regardless of `standard_conforming_strings` and
//! `backslash_quote`. Byte strings use `E'\\x<hex>'::pg_catalog.bytea` (`[0-9a-f]` only). Numerics
//! are Rust-typed and parenthesized, and `NaN`/`±∞` use PostgreSQL's `'NaN'` / `'Infinity'` float
//! literals. Every built-in cast qualifies its type with `pg_catalog.` so `search_path` cannot
//! alter the type. Arrays use the `ARRAY[...]` constructor so every element passes through the
//! same encoder. Types without a dedicated `PortableQueryArgument` implementation (`numeric`,
//! custom enums, domains, multidimensional arrays) can be bound through [`PgLiteral::TextCast`]
//! and [`PgLiteral::Array`], whose type names are [`AuditedSql`](super::AuditedSql) fragments.

use std::fmt::Write as _;

use primitives_rs::serialization::json;
use primitives_rs::serialization::json::{JsonError, JsonFormat, JsonLimits, SerializeOptions};

use super::AuditedSql;
use crate::InvalidInputError;
#[cfg(feature = "uuid")]
use crate::contract::constants::PG_TYPE_UUID;
use crate::contract::constants::{
	PG_TYPE_BOOL, PG_TYPE_BYTEA, PG_TYPE_BYTEA_ARRAY, PG_TYPE_DATE, PG_TYPE_FLOAT8, PG_TYPE_INT2,
	PG_TYPE_INT4, PG_TYPE_INT8, PG_TYPE_INT8_ARRAY, PG_TYPE_JSONB, PG_TYPE_TEXT_ARRAY,
	PG_TYPE_TIMESTAMPTZ,
};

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
	encode_element: impl Fn(&T, &mut String) -> Result<(), InvalidInputError>,
	out: &mut String,
) -> Result<(), InvalidInputError> {
	out.push_str("ARRAY[");
	for (index, element) in elements.iter().enumerate() {
		if index > 0 {
			out.push(',');
		}
		encode_element(element, out)?;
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

/// A Rust value that [`PortableQuery`](super::PortableQuery) can render as a safely-escaped
/// Postgres literal in place of a `$n` bind placeholder.
///
/// Encoding fails when a value has no supported PostgreSQL literal representation or
/// exceeds its encoding limits. A failed encoding prevents query execution.
///
/// A [`serde_json::Value`] is rendered as a `jsonb` literal and has at most 100 arrays or objects
/// along any path. A value with 101 or more fails to encode, which means that acceptance does not
/// depend on PostgreSQL's configurable stack depth.
///
/// An [`Option`] renders `None` as a `NULL` with the type that the same type's `Some` rendering
/// has: `NULL::pg_catalog.int8` for `i64`, with values rendered as `(n)::pg_catalog.int8`;
/// `NULL::pg_catalog.bool` for `bool`, with values rendered as `(TRUE)` and
/// `(FALSE)`; and an untyped `NULL` for text, with values rendered as untyped string constants. A
/// `None` is therefore valid wherever a `Some` of the same type is, such as text bound to an
/// enum column.
///
/// Applications cannot implement this trait, so every rendering keeps bound values out of the
/// SQL structure:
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
	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		self.as_slice().encode_portable_query_literal(out)
	}

	fn encode_portable_query_null(out: &mut String) {
		<[T]>::encode_portable_query_null(out);
	}
}

impl PortableQueryArgument for PgLiteral<'_> {
	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		self.encode_into(out)
	}

	fn encode_portable_query_null(out: &mut String) {
		out.push_str("NULL");
	}
}

impl PortableQueryArgument for bool {
	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_bool_literal(*self, out);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_BOOL, out);
	}
}

impl PortableQueryArgument for i16 {
	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_i16_literal(*self, out);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_INT2, out);
	}
}

impl PortableQueryArgument for i32 {
	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_i32_literal(*self, out);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_INT4, out);
	}
}

impl PortableQueryArgument for i64 {
	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_i64_literal(*self, out);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_INT8, out);
	}
}

impl PortableQueryArgument for f64 {
	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_f64_literal(*self, out);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_FLOAT8, out);
	}
}

// PostgreSQL's `date` and `timestamptz` lower bound is Julian day 0, which is
// November 24, 4714 BC (astronomical year -4713) in the proleptic Gregorian calendar.
const MIN_PG_CALENDAR_DATE: time::Date =
	match time::Date::from_calendar_date(-4_713, time::Month::November, 24) {
		Ok(date) => date,
		Err(_) => unreachable!(),
	};

impl PortableQueryArgument for time::OffsetDateTime {
	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		const MAX_PG_TIMESTAMPTZ_YEAR: i32 = 294_276; // 294276 AD
		let utc = self
			.checked_to_offset(time::UtcOffset::UTC)
			.ok_or_else(|| {
				InvalidInputError::new(
					"portable_query.literal",
					"time::OffsetDateTime could not be converted to UTC",
				)
			})?;
		let year = utc.year();
		if utc.date() < MIN_PG_CALENDAR_DATE || year > MAX_PG_TIMESTAMPTZ_YEAR {
			return Err(InvalidInputError::new(
				"portable_query.literal",
				"time::OffsetDateTime is outside PostgreSQL timestamptz range",
			));
		}
		let (pg_year, era) = if year <= 0 {
			(1 - year, " BC")
		} else {
			(year, "")
		};
		let mut formatted = String::with_capacity(40);
		let _ = write!(
			formatted,
			"{pg_year:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
			u8::from(utc.month()),
			utc.day(),
			utc.hour(),
			utc.minute(),
			utc.second(),
		);
		let nanos = utc.nanosecond();
		if nanos != 0 {
			let mut frac = [0_u8; 9];
			let mut value = nanos;
			for slot in frac.iter_mut().rev() {
				*slot = b'0' + (value % 10) as u8;
				value /= 10;
			}
			let frac_str = std::str::from_utf8(&frac)
				.expect("ASCII digits")
				.trim_end_matches('0');
			formatted.push('.');
			formatted.push_str(frac_str);
		}
		formatted.push('Z');
		formatted.push_str(era);
		encode_text_literal(&formatted, out)?;
		out.push_str("::");
		out.push_str(PG_TYPE_TIMESTAMPTZ);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_TIMESTAMPTZ, out);
	}
}

impl PortableQueryArgument for time::Date {
	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		const MAX_PG_DATE_YEAR: i32 = 5_874_897; // 5874897 AD
		let year = self.year();
		if *self < MIN_PG_CALENDAR_DATE || year > MAX_PG_DATE_YEAR {
			return Err(InvalidInputError::new(
				"portable_query.literal",
				"time::Date is outside PostgreSQL date range",
			));
		}
		let (pg_year, era) = if year <= 0 {
			(1 - year, " BC")
		} else {
			(year, "")
		};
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

impl PortableQueryArgument for serde_json::Value {
	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		// PostgreSQL applies jsonb validation after serde_json escapes control
		// characters in the text representation.
		let formatted = json::serialize_to_vec(
			self,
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
		})?;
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
	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_text_literal(self, out)
	}

	/// Text renders as an untyped string constant, so its `NULL` is untyped too.
	fn encode_portable_query_null(out: &mut String) {
		out.push_str("NULL");
	}
}

impl PortableQueryArgument for String {
	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		self.as_str().encode_portable_query_literal(out)
	}

	fn encode_portable_query_null(out: &mut String) {
		str::encode_portable_query_null(out);
	}
}

impl PortableQueryArgument for [u8] {
	fn encode_portable_query_literal(&self, out: &mut String) -> Result<(), InvalidInputError> {
		encode_bytea_literal(self, out);
		Ok(())
	}

	fn encode_portable_query_null(out: &mut String) {
		encode_typed_null(PG_TYPE_BYTEA, out);
	}
}

impl<const N: usize> PortableQueryArgument for [u8; N] {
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
