//! SQL text with a structure that is fixed at compile time.
//!
//! [`AuditedSql`] comes from [`audited_sql!`](crate::audited_sql): a string literal template
//! with named placeholders for quoted identifiers and typed literals. The macro validates every
//! template at compile time in a `const` block, accepting a placeholder only in SQL code and only
//! between allowed neighbors, and accepting a template only when it ends in SQL code. The part of
//! a rendering that varies with the value stays inside one closed group, and the text after it is
//! the same for every value, so the value of an argument changes no token outside that group and
//! never changes the statement's structure. A literal argument, including a `bool` (`(TRUE)` or
//! `(FALSE)`), renders as an expression, so PostgreSQL never reads it as a column label or a
//! keyword. No function of the public API turns a runtime string into [`AuditedSql`].
//!
//! Compile-time validation also pre-parses any `$1`, `$2`, ... placeholders in the template so
//! Paranoid's internal [`PortableQuery`](super::PortableQuery) execution never re-lexes audited
//! SQL templates at run time.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::ops::Range;

use super::portable_query_literal::{
	encode_bool_literal, encode_bytea_literal, encode_f64_literal, encode_i16_literal,
	encode_i32_literal, encode_i64_literal,
};
use super::portable_query_template::{
	CodePlaceholderStep, PortableQueryTemplate, TemplateSegment, next_code_placeholder,
};
use super::sql_lexer::{
	CodeEnd, LexemeKind, LexerInput, PgLexError, TemplateFragmentEnd, is_pg_ascii_whitespace,
	scan_template_fragment, step_lexeme,
};
use super::{PgIdentifier, PgQualifiedTableName, PgSchemaName};

/// SQL text built by [`audited_sql!`](crate::audited_sql).
///
/// The text is a string literal template in which each named placeholder is replaced by a
/// value that renders safely: a quoted identifier or a typed literal. The type asserts that
/// nobody built the text from a runtime string, not that the SQL is correct for the
/// statement that uses it.
///
/// ```
/// # use paranoid::db::{PgIdentifier, PgQualifiedTableName, PgSchemaName};
/// # fn main() -> Result<(), paranoid::InvalidInputError> {
/// let items = PgQualifiedTableName::new(
///     PgSchemaName::from_identifier_text("app")?,
///     PgIdentifier::new("items")?,
/// );
/// let kind = PgIdentifier::new("kind")?;
/// let sql = paranoid::audited_sql!(
///     "CREATE TABLE IF NOT EXISTS {items} ({kind} pg_catalog.text NOT NULL)",
///     items = &items,
///     kind = &kind,
/// );
/// assert_eq!(
///     sql.as_str(),
///     r#"CREATE TABLE IF NOT EXISTS "app"."items" ("kind" pg_catalog.text NOT NULL)"#
/// );
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct AuditedSql {
	sql: Cow<'static, str>,
	preparsed: Option<PortableQueryTemplate>,
}

impl std::fmt::Debug for AuditedSql {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("AuditedSql").finish_non_exhaustive()
	}
}

impl PartialEq for AuditedSql {
	fn eq(&self, other: &Self) -> bool {
		self.sql == other.sql
	}
}

impl Eq for AuditedSql {}

impl AuditedSql {
	/// Wraps a compile-time-checked static template without heap allocation.
	pub(crate) const fn from_static(sql: &'static str) -> Self {
		Self {
			sql: Cow::Borrowed(sql),
			preparsed: None,
		}
	}

	/// Wraps a compile-time-checked static template together with its pre-parsed portable query
	/// segments without heap allocation.
	const fn from_static_preparsed(
		sql: &'static str,
		preparsed: Option<PortableQueryTemplate>,
	) -> Self {
		Self {
			sql: Cow::Borrowed(sql),
			preparsed,
		}
	}

	/// Returns the SQL text.
	pub fn as_str(&self) -> &str {
		&self.sql
	}

	/// Returns the SQL text as an owned `String`.
	pub fn into_string(self) -> String {
		self.sql.into_owned()
	}

	/// Splits this audited SQL into its text and optional pre-parsed portable template.
	pub(crate) fn into_parts(self) -> (Cow<'static, str>, Option<PortableQueryTemplate>) {
		(self.sql, self.preparsed)
	}
}

/// A value that [`audited_sql!`](crate::audited_sql) can place in a template: a quoted
/// identifier ([`PgIdentifier`], [`PgSchemaName`], or [`PgQualifiedTableName`]) or a typed
/// literal that Paranoid's encoders render (`bool`, `i16`, `i32`, `i64`, `f64`, and bytes).
///
/// Applications cannot implement this trait. Text is not a literal argument because
/// encoding text can fail; write text in the template, or bind it with
/// [`portable_query`](super::portable_query).
pub trait AuditedSqlArgument: sealed::Sealed {
	/// Appends the SQL rendering of `self` to `out`.
	#[doc(hidden)]
	fn render_into(&self, out: &mut String);
}

mod sealed {
	pub trait Sealed {}
}

macro_rules! implement_argument {
	($($type:ty => |$value:ident, $out:ident| $render:expr;)*) => {
		$(
			impl sealed::Sealed for $type {}
			impl AuditedSqlArgument for $type {
				fn render_into(&self, $out: &mut String) {
					let $value = self;
					$render
				}
			}
		)*
	};
}

implement_argument! {
	PgIdentifier => |value, out| write!(out, "{}", value.quoted()).expect("write to String is infallible");
	PgSchemaName => |value, out| write!(out, "{}", value.identifier().quoted()).expect("write to String is infallible");
	PgQualifiedTableName => |value, out| write!(out, "{}", value.quoted()).expect("write to String is infallible");
	bool => |value, out| encode_bool_literal(*value, out);
	i16 => |value, out| encode_i16_literal(*value, out);
	i32 => |value, out| encode_i32_literal(*value, out);
	i64 => |value, out| encode_i64_literal(*value, out);
	f64 => |value, out| encode_f64_literal(*value, out);
	[u8] => |value, out| encode_bytea_literal(value, out);
	Vec<u8> => |value, out| encode_bytea_literal(value, out);
}

/// Bind a relation by its object identifier when PostgreSQL parses the DDL.
/// Qualified names are validated and quoted first, then encoded as a literal.
pub(crate) struct PgRegclassSql<'a>(pub(crate) &'a PgQualifiedTableName);
impl sealed::Sealed for PgRegclassSql<'_> {}
impl AuditedSqlArgument for PgRegclassSql<'_> {
	fn render_into(&self, out: &mut String) {
		super::portable_query_literal::encode_text_literal(&self.0.quoted().to_string(), out)
			.expect("validated identifiers contain no NUL");
		out.push_str("::pg_catalog.regclass");
	}
}

/// Encode a separately audited function body as a text literal. Quoted
/// relation names can contain any chosen dollar-quote delimiter.
pub(crate) struct PgFunctionBodySql<'a>(pub(crate) &'a AuditedSql);
impl sealed::Sealed for PgFunctionBodySql<'_> {}
impl AuditedSqlArgument for PgFunctionBodySql<'_> {
	fn render_into(&self, out: &mut String) {
		super::portable_query_literal::encode_text_literal(self.0.as_str(), out)
			.expect("audited SQL contains no NUL");
	}
}

pub(crate) struct PgReadCommittedSql;

impl sealed::Sealed for PgReadCommittedSql {}
impl AuditedSqlArgument for PgReadCommittedSql {
	fn render_into(&self, out: &mut String) {
		out.push_str(crate::contract::constants::PG_READ_COMMITTED_SQL);
	}
}

/// Check whether this transaction runs on a PostgreSQL standby.
pub(crate) struct PgInRecoverySql;

impl sealed::Sealed for PgInRecoverySql {}
impl AuditedSqlArgument for PgInRecoverySql {
	fn render_into(&self, out: &mut String) {
		out.push_str(crate::contract::constants::PG_IN_RECOVERY_SQL);
	}
}

/// Crate-internal zero-sized argument rendering PostgreSQL's `statement_timestamp()` in Unix
/// microseconds inside [`audited_sql!`](crate::audited_sql).
pub(crate) struct PgStatementMicrosSql;

impl sealed::Sealed for PgStatementMicrosSql {}
impl AuditedSqlArgument for PgStatementMicrosSql {
	fn render_into(&self, out: &mut String) {
		out.push('(');
		out.push_str(crate::contract::constants::PG_STATEMENT_TIMESTAMP_UNIX_MICROS_SQL);
		out.push(')');
	}
}

/// Crate-internal zero-sized argument rendering PostgreSQL's `clock_timestamp()` in Unix
/// microseconds inside [`audited_sql!`](crate::audited_sql).
///
/// Use for direct wall-clock observations or after PostgreSQL locks a row,
/// including the update branch of `ON CONFLICT` after a concurrent insert.
pub(crate) struct PgClockMicrosSql;

impl sealed::Sealed for PgClockMicrosSql {}
impl AuditedSqlArgument for PgClockMicrosSql {
	fn render_into(&self, out: &mut String) {
		out.push('(');
		out.push_str(crate::contract::constants::PG_CLOCK_TIMESTAMP_UNIX_MICROS_SQL);
		out.push(')');
	}
}

impl<const N: usize> sealed::Sealed for [u8; N] {}
impl<const N: usize> AuditedSqlArgument for [u8; N] {
	fn render_into(&self, out: &mut String) {
		encode_bytea_literal(self, out);
	}
}

impl<T: sealed::Sealed + ?Sized> sealed::Sealed for &T {}
impl<T: AuditedSqlArgument + ?Sized> AuditedSqlArgument for &T {
	fn render_into(&self, out: &mut String) {
		(**self).render_into(out);
	}
}

/// Crate-internal incremental builder for dynamically shaped internal SQL queries (such as scan
/// queries and batched key-value operations).
///
/// Callers must pass only static SQL structure to `push_text`, keep each argument between the
/// neighbors that `audited_sql!` allows, and end the text in SQL code.
#[derive(Default)]
pub(crate) struct AuditedSqlBuilder {
	sql: String,
}

impl AuditedSqlBuilder {
	/// Starts an empty statement.
	pub(crate) fn new() -> Self {
		Self::default()
	}

	/// Appends a static SQL fragment.
	pub(crate) fn push_text(&mut self, text: &'static str) {
		self.sql.push_str(text);
	}

	/// Concatenate separately audited fragments at token boundaries.
	pub(crate) fn push_fragment(&mut self, fragment: &AuditedSql) {
		self.sql.push(' ');
		self.sql.push_str(fragment.as_str());
		self.sql.push(' ');
	}

	/// Appends the rendering of a placeholder's argument.
	pub(crate) fn push_argument<A: AuditedSqlArgument + ?Sized>(&mut self, argument: &A) {
		argument.render_into(&mut self.sql);
	}

	/// Appends a 1-based positional bind parameter placeholder (`$1`, `$2`, ...).
	pub(crate) fn push_parameter(&mut self, index: usize) {
		assert!(index >= 1, "PostgreSQL bind parameters are 1-based");
		let _ = write!(self.sql, "${index}");
	}

	/// Finishes the statement.
	pub(crate) fn finish(self) -> AuditedSql {
		AuditedSql {
			sql: Cow::Owned(self.sql),
			preparsed: None,
		}
	}
}

// ============================================================================
// Compile-time `audited_sql!` validation and pre-parsed rendering plan
// ============================================================================

/// ASCII bytes that may directly precede a `{name}` placeholder.
///
/// - `(` and `,` are punctuation tokens of their own: a call, a group, a list.
/// - `[` is a punctuation token of its own: an array subscript.
/// - `=`, `<`, `>`, `+`, `-`, `*`, `/`, `%`, and `|` end an operator. No argument rendering starts
///   with an operator character, `-`, or `*`, so the operator ends with the template's text and
///   cannot start a comment with the rendering.
const ALLOWED_BEFORE: [u8; 12] = *b"(,[=<>+-*/%|";

/// ASCII bytes that may directly follow a `{name}` placeholder.
///
/// - `(`, `)`, `,`, and `;` are punctuation tokens of their own.
/// - `[` and `]` are punctuation tokens of their own.
/// - `:` starts a cast (`::`) or separates array slice bounds.
/// - `=`, `<`, `>`, `+`, `-`, `*`, `/`, `%`, and `|` start an operator. No argument rendering ends
///   with an operator character.
const ALLOWED_AFTER: [u8; 16] = *b"(),;[]:=<>+-*/%|";

/// Compile-time rejection reason for an invalid [`audited_sql!`](crate::audited_sql) template.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AuditedSqlTemplateError {
	EmptyTemplate,
	NulByte,
	UnmatchedClosingBrace,
	UnclosedOpeningBrace,
	InvalidPlaceholderName,
	DuplicateArgument,
	UnusedArgument,
	MissingArgument,
	InvalidNeighborBefore,
	InvalidNeighborAfter,
	AdjacentPlaceholders,
	PlaceholderInsideStringConstant,
	PlaceholderInsideQuotedIdentifier,
	PlaceholderInsideDollarQuotedString,
	PlaceholderInsideComment,
	TemplateEndsInsideStringConstant,
	TemplateEndsInsideQuotedIdentifier,
	TemplateEndsInsideDollarQuotedString,
	TemplateEndsInsideComment,
	AmbiguousDollarAfterNumber,
	OrdinaryStringBackslash,
	EscapeStringBackslashQuote,
}

impl AuditedSqlTemplateError {
	pub(crate) const fn message(self) -> &'static str {
		match self {
			Self::NulByte => "audited_sql! template contains a NUL byte",
			Self::EmptyTemplate => {
				"audited_sql! template is empty; write the SQL statement in the template"
			}
			Self::UnmatchedClosingBrace => {
				"audited_sql! template has a `}` without a matching `{`; write `}}` for a literal brace"
			}
			Self::UnclosedOpeningBrace => {
				"audited_sql! template has a `{` without a closing `}`; write `{{` for a literal brace"
			}
			Self::InvalidPlaceholderName => {
				"audited_sql! placeholder is not a name; placeholders are `{name}` with a name of ASCII letters, digits, and underscores that does not start with a digit"
			}
			Self::DuplicateArgument => "audited_sql! argument is given more than once",
			Self::UnusedArgument => "audited_sql! argument is not used by the template",
			Self::MissingArgument => "audited_sql! placeholder has no argument with the same name",
			Self::InvalidNeighborBefore => {
				"audited_sql! placeholder directly follows a disallowed character; put a space between them"
			}
			Self::InvalidNeighborAfter => {
				"audited_sql! placeholder is directly followed by a disallowed character; put a space between them"
			}
			Self::AdjacentPlaceholders => {
				"audited_sql! placeholder is directly followed by another placeholder; put a space between them"
			}
			Self::PlaceholderInsideStringConstant => {
				"audited_sql! placeholder is inside a string constant; a placeholder must stand in SQL code, outside string constants, quoted identifiers, dollar-quoted strings, and comments"
			}
			Self::PlaceholderInsideQuotedIdentifier => {
				"audited_sql! placeholder is inside a quoted identifier; a placeholder must stand in SQL code, outside string constants, quoted identifiers, dollar-quoted strings, and comments"
			}
			Self::PlaceholderInsideDollarQuotedString => {
				"audited_sql! placeholder is inside a dollar-quoted string; a placeholder must stand in SQL code, outside string constants, quoted identifiers, dollar-quoted strings, and comments"
			}
			Self::PlaceholderInsideComment => {
				"audited_sql! placeholder is inside a comment; a placeholder must stand in SQL code, outside string constants, quoted identifiers, dollar-quoted strings, and comments"
			}
			Self::TemplateEndsInsideStringConstant => {
				"audited_sql! template ends inside a string constant; a template must end in SQL code, outside string constants, quoted identifiers, dollar-quoted strings, and comments, because text that follows the template would continue it"
			}
			Self::TemplateEndsInsideQuotedIdentifier => {
				"audited_sql! template ends inside a quoted identifier; a template must end in SQL code, outside string constants, quoted identifiers, dollar-quoted strings, and comments, because text that follows the template would continue it"
			}
			Self::TemplateEndsInsideDollarQuotedString => {
				"audited_sql! template ends inside a dollar-quoted string; a template must end in SQL code, outside string constants, quoted identifiers, dollar-quoted strings, and comments, because text that follows the template would continue it"
			}
			Self::TemplateEndsInsideComment => {
				"audited_sql! template ends inside a comment; a template must end in SQL code, outside string constants, quoted identifiers, dollar-quoted strings, and comments, because text that follows the template would continue it"
			}
			Self::AmbiguousDollarAfterNumber => {
				"audited_sql! template has a `$` directly after a number that a letter or `_` follows, which PostgreSQL versions read differently; put a space before the `$`"
			}
			Self::OrdinaryStringBackslash => {
				"audited_sql! template has a backslash in a string constant without the E prefix, which PostgreSQL reads differently under each setting of standard_conforming_strings; write the constant with the E prefix"
			}
			Self::EscapeStringBackslashQuote => {
				"audited_sql! template has a backslash-escaped single quote in an E-prefixed string constant, which PostgreSQL rejects when backslash_quote is off; write two single quotes instead"
			}
		}
	}
}

/// One pre-parsed rendering instruction in an [`AuditedSqlPlan`].
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuditedTemplatePiece {
	/// A verbatim slice (`start..end`) of the original `&'static str` template.
	Text {
		/// Inclusive byte start offset in the template literal.
		start: usize,
		/// Exclusive byte end offset in the template literal.
		end: usize,
	},
	/// An escaped `{{` rendered as `{`.
	OpenBrace,
	/// An escaped `}}` rendered as `}`.
	CloseBrace,
	/// A named `{arg}` placeholder, indexing into the macro's argument slice.
	Arg(usize),
	/// A `$n` positional bind placeholder (`start..end` in the template, zero-based `index`).
	Param {
		/// Inclusive byte start offset of `$n` in the template literal.
		start: usize,
		/// Exclusive byte end offset of `$n` in the template literal.
		end: usize,
		/// Zero-based bind parameter index (`n - 1`).
		index: usize,
	},
}

/// Compile-time rendering and placeholder plan produced by [`build_audited_sql_plan`].
#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub struct AuditedSqlPlan<const N: usize> {
	/// Pre-parsed rendering pieces in template order.
	pub pieces: [AuditedTemplatePiece; N],
	/// `Some(param_count)` when every `$` in unprotected SQL code is a valid `$1..$N` portable
	/// bind placeholder; `None` for non-portable raw SQL/DDL.
	pub portable_param_count: Option<usize>,
}

/// Strips a leading Rust raw-identifier prefix (`r#`) from a stringified argument name.
#[doc(hidden)]
pub const fn strip_raw_ident(name: &str) -> &str {
	let bytes = name.as_bytes();
	if bytes.len() >= 2 && bytes[0] == b'r' && bytes[1] == b'#' {
		name.split_at(2).1
	} else {
		name
	}
}

/// Returns whether a validated template contains any `{` or `}` byte (either placeholders or
/// `{{`/`}}` escapes).
#[doc(hidden)]
pub const fn audited_sql_has_braces(template: &str) -> bool {
	let bytes = template.as_bytes();
	let mut i = 0;
	while i < bytes.len() {
		if bytes[i] == b'{' || bytes[i] == b'}' {
			return true;
		}
		i += 1;
	}
	false
}

/// Validates an [`audited_sql!`](crate::audited_sql) template and its argument names at compile
/// time, panicking with a diagnostic message when any invariant is violated.
#[doc(hidden)]
pub const fn validate_audited_sql_template(template: &str, arg_names: &[&str]) {
	if let Err(error) = check_audited_sql_template(template, arg_names) {
		panic!("{}", error.message());
	}
}

/// Checks every syntactic, lexical, placement, and argument-matching invariant of an
/// [`audited_sql!`](crate::audited_sql) template.
pub(crate) const fn check_audited_sql_template(
	template: &str,
	arg_names: &[&str],
) -> Result<(), AuditedSqlTemplateError> {
	let bytes = template.as_bytes();
	if super::portable_query_template::contains_nul(template) {
		return Err(AuditedSqlTemplateError::NulByte);
	}
	if bytes.is_empty() {
		return Err(AuditedSqlTemplateError::EmptyTemplate);
	}

	// Phase 1: Validate brace matching and placeholder identifier syntax across the template.
	let mut i = 0;
	while i < bytes.len() {
		match bytes[i] {
			b'{' if i + 1 < bytes.len() && bytes[i + 1] == b'{' => i += 2,
			b'}' if i + 1 < bytes.len() && bytes[i + 1] == b'}' => i += 2,
			b'}' => return Err(AuditedSqlTemplateError::UnmatchedClosingBrace),
			b'{' => {
				let name_start = i + 1;
				let mut name_end = name_start;
				while name_end < bytes.len() && bytes[name_end] != b'}' {
					name_end += 1;
				}
				if name_end >= bytes.len() {
					return Err(AuditedSqlTemplateError::UnclosedOpeningBrace);
				}
				if !is_placeholder_name_bytes(bytes, name_start..name_end) {
					return Err(AuditedSqlTemplateError::InvalidPlaceholderName);
				}
				i = name_end + 1;
			}
			_ => i += 1,
		}
	}

	// Phase 2: Validate fragment lexical contexts and placeholder neighbors.
	#[derive(Clone, Copy)]
	enum PrevPiece {
		Start,
		TextLastByte(u8),
		Placeholder,
	}

	let mut prev = PrevPiece::Start;
	let mut frag_start = 0;
	let mut cursor = 0;
	while cursor < bytes.len() {
		match bytes[cursor] {
			b'{' if cursor + 1 < bytes.len() && bytes[cursor + 1] == b'{' => cursor += 2,
			b'}' if cursor + 1 < bytes.len() && bytes[cursor + 1] == b'}' => cursor += 2,
			b'{' => {
				if cursor > frag_start {
					if let Err(error) =
						check_template_fragment(subslice(bytes, frag_start..cursor), true)
					{
						return Err(error);
					}
					prev = PrevPiece::TextLastByte(bytes[cursor - 1]);
				}

				match prev {
					PrevPiece::Start => {}
					PrevPiece::TextLastByte(byte) => {
						if !is_allowed_before_byte(byte) {
							return Err(AuditedSqlTemplateError::InvalidNeighborBefore);
						}
					}
					PrevPiece::Placeholder => {
						return Err(AuditedSqlTemplateError::AdjacentPlaceholders);
					}
				}

				let mut close = cursor + 1;
				while bytes[close] != b'}' {
					close += 1;
				}
				let after_pos = close + 1;
				if after_pos < bytes.len() {
					if bytes[after_pos] == b'{'
						&& !(after_pos + 1 < bytes.len() && bytes[after_pos + 1] == b'{')
					{
						return Err(AuditedSqlTemplateError::AdjacentPlaceholders);
					}
					if !is_allowed_after_byte(bytes[after_pos]) {
						return Err(AuditedSqlTemplateError::InvalidNeighborAfter);
					}
				}

				prev = PrevPiece::Placeholder;
				cursor = after_pos;
				frag_start = after_pos;
			}
			_ => cursor += 1,
		}
	}
	if frag_start < bytes.len()
		&& let Err(error) = check_template_fragment(subslice(bytes, frag_start..bytes.len()), false)
	{
		return Err(error);
	}

	// Phase 3: Check argument uniqueness, usage, and placeholder coverage.
	let mut arg_index = 0;
	while arg_index < arg_names.len() {
		let arg_name = strip_raw_ident(arg_names[arg_index]);
		let mut earlier_arg_index = 0;
		while earlier_arg_index < arg_index {
			let earlier_arg_name = strip_raw_ident(arg_names[earlier_arg_index]).as_bytes();
			if matches_arg_name(arg_name, earlier_arg_name) {
				return Err(AuditedSqlTemplateError::DuplicateArgument);
			}
			earlier_arg_index += 1;
		}
		if !template_uses_placeholder(bytes, arg_name) {
			return Err(AuditedSqlTemplateError::UnusedArgument);
		}
		arg_index += 1;
	}

	let mut scan = 0;
	while scan < bytes.len() {
		match bytes[scan] {
			b'{' if scan + 1 < bytes.len() && bytes[scan + 1] == b'{' => scan += 2,
			b'}' if scan + 1 < bytes.len() && bytes[scan + 1] == b'}' => scan += 2,
			b'{' => {
				let name_start = scan + 1;
				let mut name_end = name_start;
				while bytes[name_end] != b'}' {
					name_end += 1;
				}
				if find_arg_index(arg_names, subslice(bytes, name_start..name_end)).is_none() {
					return Err(AuditedSqlTemplateError::MissingArgument);
				}
				scan = name_end + 1;
			}
			_ => scan += 1,
		}
	}

	Ok(())
}

/// Validates `template` and returns the exact number of [`AuditedTemplatePiece`] entries needed
/// by [`build_audited_sql_plan`].
#[doc(hidden)]
pub const fn count_audited_sql_pieces(template: &str, arg_names: &[&str]) -> usize {
	validate_audited_sql_template(template, arg_names);

	let bytes = template.as_bytes();
	let is_portable = compute_portable_param_count(bytes).is_some();
	let mut count = 0;
	let mut frag_start = 0;
	let mut cursor = 0;

	while cursor < bytes.len() {
		match bytes[cursor] {
			b'{' if cursor + 1 < bytes.len() && bytes[cursor + 1] == b'{' => cursor += 2,
			b'}' if cursor + 1 < bytes.len() && bytes[cursor + 1] == b'}' => cursor += 2,
			b'{' => {
				if cursor > frag_start {
					count += count_fragment_pieces(bytes, frag_start..cursor, is_portable);
				}
				count += 1; // Arg
				let mut close = cursor + 1;
				while bytes[close] != b'}' {
					close += 1;
				}
				cursor = close + 1;
				frag_start = cursor;
			}
			_ => cursor += 1,
		}
	}
	if frag_start < bytes.len() {
		count += count_fragment_pieces(bytes, frag_start..bytes.len(), is_portable);
	}
	count
}

/// Builds the compile-time rendering and `$n` placeholder plan for a validated template.
#[doc(hidden)]
pub const fn build_audited_sql_plan<const N: usize>(
	template: &str,
	arg_names: &[&str],
) -> AuditedSqlPlan<N> {
	let bytes = template.as_bytes();
	let portable_param_count = compute_portable_param_count(bytes);
	let is_portable = portable_param_count.is_some();

	let mut pieces = [AuditedTemplatePiece::OpenBrace; N];
	let mut len = 0;
	let mut frag_start = 0;
	let mut cursor = 0;

	while cursor < bytes.len() {
		match bytes[cursor] {
			b'{' if cursor + 1 < bytes.len() && bytes[cursor + 1] == b'{' => cursor += 2,
			b'}' if cursor + 1 < bytes.len() && bytes[cursor + 1] == b'}' => cursor += 2,
			b'{' => {
				if cursor > frag_start {
					emit_fragment_pieces(
						bytes,
						frag_start..cursor,
						is_portable,
						&mut pieces,
						&mut len,
					);
				}
				let name_start = cursor + 1;
				let mut name_end = name_start;
				while bytes[name_end] != b'}' {
					name_end += 1;
				}
				let Some(arg_index) =
					find_arg_index(arg_names, subslice(bytes, name_start..name_end))
				else {
					panic!("validated audited_sql! placeholder must match an argument");
				};
				pieces[len] = AuditedTemplatePiece::Arg(arg_index);
				len += 1;
				cursor = name_end + 1;
				frag_start = cursor;
			}
			_ => cursor += 1,
		}
	}
	if frag_start < bytes.len() {
		emit_fragment_pieces(
			bytes,
			frag_start..bytes.len(),
			is_portable,
			&mut pieces,
			&mut len,
		);
	}

	assert!(len == N, "audited_sql! plan piece count mismatch");
	AuditedSqlPlan {
		pieces,
		portable_param_count,
	}
}

/// Counts merged [`TemplateSegment`] entries for a zero-argument, brace-free static `audited_sql!`
/// template so its segments can live in static memory without heap allocation.
#[doc(hidden)]
pub const fn count_static_portable_segments(
	pieces: &[AuditedTemplatePiece],
	has_braces: bool,
	portable_param_count: Option<usize>,
) -> usize {
	if has_braces {
		return 0;
	}
	match portable_param_count {
		None | Some(0) => return 0,
		Some(_) => {}
	}
	let mut count = 0;
	let mut open_verbatim_end: Option<usize> = None;
	let mut i = 0;
	while i < pieces.len() {
		match pieces[i] {
			AuditedTemplatePiece::Text { start, end } => {
				if start < end {
					match open_verbatim_end {
						Some(prev_end) if prev_end == start => {
							open_verbatim_end = Some(end);
						}
						_ => {
							count += 1;
							open_verbatim_end = Some(end);
						}
					}
				}
			}
			AuditedTemplatePiece::Param { .. } => {
				count += 1;
				open_verbatim_end = None;
			}
			AuditedTemplatePiece::OpenBrace
			| AuditedTemplatePiece::CloseBrace
			| AuditedTemplatePiece::Arg(_) => {
				panic!("static portable segments cannot contain braces or arguments");
			}
		}
		i += 1;
	}
	count
}

/// Populates merged static [`TemplateSegment`] entries for a zero-argument, brace-free
/// `audited_sql!` template.
#[doc(hidden)]
pub const fn build_static_portable_segments<const M: usize>(
	pieces: &[AuditedTemplatePiece],
	has_braces: bool,
	portable_param_count: Option<usize>,
) -> [TemplateSegment; M] {
	let mut segments = [TemplateSegment::Param(0); M];
	if has_braces {
		return segments;
	}
	match portable_param_count {
		None | Some(0) => return segments,
		Some(_) => {}
	}
	let mut len = 0;
	let mut i = 0;
	while i < pieces.len() {
		match pieces[i] {
			AuditedTemplatePiece::Text { start, end } => {
				if start < end {
					if len > 0
						&& let TemplateSegment::Verbatim {
							start: prev_start,
							end: prev_end,
						} = segments[len - 1]
						&& prev_end == start
					{
						segments[len - 1] = TemplateSegment::Verbatim {
							start: prev_start,
							end,
						};
					} else {
						segments[len] = TemplateSegment::Verbatim { start, end };
						len += 1;
					}
				}
			}
			AuditedTemplatePiece::Param { index, .. } => {
				segments[len] = TemplateSegment::Param(index);
				len += 1;
			}
			AuditedTemplatePiece::OpenBrace
			| AuditedTemplatePiece::CloseBrace
			| AuditedTemplatePiece::Arg(_) => {
				panic!("static portable segments cannot contain braces or arguments");
			}
		}
		i += 1;
	}
	assert!(len == M, "static portable segment count mismatch");
	segments
}

/// Finishes a zero-argument [`audited_sql!`](crate::audited_sql) invocation, avoiding heap
/// allocation whenever the template contains no escaped braces.
#[doc(hidden)]
pub fn audited_sql_from_static_plan(
	template: &'static str,
	pieces: &[AuditedTemplatePiece],
	has_braces: bool,
	portable_param_count: Option<usize>,
	static_segments: &'static [TemplateSegment],
) -> AuditedSql {
	if !has_braces {
		let preparsed = match portable_param_count {
			None => None,
			Some(0) => Some(PortableQueryTemplate::zero_params()),
			Some(param_count) => Some(PortableQueryTemplate::from_static_segments(
				static_segments,
				param_count,
			)),
		};
		return AuditedSql::from_static_preparsed(template, preparsed);
	}
	render_audited_sql_plan(template, pieces, portable_param_count, &[])
}

/// Renders a pre-parsed [`AuditedSqlPlan`] and records offset-adjusted `$n` segments in one pass
/// without re-lexing the rendered SQL.
#[doc(hidden)]
pub fn render_audited_sql_plan(
	template: &'static str,
	pieces: &[AuditedTemplatePiece],
	portable_param_count: Option<usize>,
	arguments: &[&dyn AuditedSqlArgument],
) -> AuditedSql {
	let mut sql = String::with_capacity(template.len());
	let mut segments = match portable_param_count {
		// A sparse parameter index says nothing about how many segments the template has.
		Some(count) if count > 0 => Some(Vec::with_capacity(pieces.len())),
		_ => None,
	};
	let mut verbatim_start = 0_usize;

	for piece in pieces {
		match *piece {
			AuditedTemplatePiece::Text { start, end } => {
				sql.push_str(&template[start..end]);
			}
			AuditedTemplatePiece::OpenBrace => sql.push('{'),
			AuditedTemplatePiece::CloseBrace => sql.push('}'),
			AuditedTemplatePiece::Arg(arg_index) => {
				arguments[arg_index].render_into(&mut sql);
			}
			AuditedTemplatePiece::Param { start, end, index } => {
				if let Some(segments) = &mut segments {
					if sql.len() > verbatim_start {
						segments.push(TemplateSegment::Verbatim {
							start: verbatim_start,
							end: sql.len(),
						});
					}
					segments.push(TemplateSegment::Param(index));
				}
				sql.push_str(&template[start..end]);
				verbatim_start = sql.len();
			}
		}
	}

	let preparsed = match portable_param_count {
		None => None,
		Some(0) => Some(PortableQueryTemplate::zero_params()),
		Some(param_count) => {
			let mut segments = segments.expect("allocated for param_count > 0");
			if sql.len() > verbatim_start {
				segments.push(TemplateSegment::Verbatim {
					start: verbatim_start,
					end: sql.len(),
				});
			}
			Some(PortableQueryTemplate::from_dynamic_segments(
				segments,
				param_count,
			))
		}
	};

	AuditedSql {
		sql: Cow::Owned(sql),
		preparsed,
	}
}

const fn check_template_fragment(
	fragment: &[u8],
	followed_by_placeholder: bool,
) -> Result<(), AuditedSqlTemplateError> {
	match scan_template_fragment(fragment) {
		Ok(TemplateFragmentEnd::SqlCode) => Ok(()),
		Ok(TemplateFragmentEnd::LineComment) => {
			if followed_by_placeholder {
				Err(AuditedSqlTemplateError::PlaceholderInsideComment)
			} else {
				Err(AuditedSqlTemplateError::TemplateEndsInsideComment)
			}
		}
		Err(PgLexError::UnterminatedStringLiteral) => {
			if followed_by_placeholder {
				Err(AuditedSqlTemplateError::PlaceholderInsideStringConstant)
			} else {
				Err(AuditedSqlTemplateError::TemplateEndsInsideStringConstant)
			}
		}
		Err(PgLexError::UnterminatedQuotedIdentifier) => {
			if followed_by_placeholder {
				Err(AuditedSqlTemplateError::PlaceholderInsideQuotedIdentifier)
			} else {
				Err(AuditedSqlTemplateError::TemplateEndsInsideQuotedIdentifier)
			}
		}
		Err(PgLexError::UnterminatedDollarQuotedString) => {
			if followed_by_placeholder {
				Err(AuditedSqlTemplateError::PlaceholderInsideDollarQuotedString)
			} else {
				Err(AuditedSqlTemplateError::TemplateEndsInsideDollarQuotedString)
			}
		}
		Err(PgLexError::UnterminatedBlockComment) => {
			if followed_by_placeholder {
				Err(AuditedSqlTemplateError::PlaceholderInsideComment)
			} else {
				Err(AuditedSqlTemplateError::TemplateEndsInsideComment)
			}
		}
		Err(PgLexError::AmbiguousDollarAfterNumber) => {
			Err(AuditedSqlTemplateError::AmbiguousDollarAfterNumber)
		}
		Err(PgLexError::OrdinaryStringBackslash) => {
			Err(AuditedSqlTemplateError::OrdinaryStringBackslash)
		}
		Err(PgLexError::EscapeStringBackslashQuote) => {
			Err(AuditedSqlTemplateError::EscapeStringBackslashQuote)
		}
	}
}

const fn compute_portable_param_count(bytes: &[u8]) -> Option<usize> {
	let mut max_param = 0_usize;
	let mut frag_start = 0;
	let mut cursor = 0;
	while cursor < bytes.len() {
		match bytes[cursor] {
			b'{' if cursor + 1 < bytes.len() && bytes[cursor + 1] == b'{' => cursor += 2,
			b'}' if cursor + 1 < bytes.len() && bytes[cursor + 1] == b'}' => cursor += 2,
			b'{' => {
				if cursor > frag_start {
					let Some(frag_max) =
						fragment_portable_param_count(subslice(bytes, frag_start..cursor))
					else {
						return None;
					};
					if frag_max > max_param {
						max_param = frag_max;
					}
				}
				let mut close = cursor + 1;
				while bytes[close] != b'}' {
					close += 1;
				}
				cursor = close + 1;
				frag_start = cursor;
			}
			_ => cursor += 1,
		}
	}
	if frag_start < bytes.len() {
		let Some(frag_max) =
			fragment_portable_param_count(subslice(bytes, frag_start..bytes.len()))
		else {
			return None;
		};
		if frag_max > max_param {
			max_param = frag_max;
		}
	}
	Some(max_param)
}

const fn fragment_portable_param_count(fragment: &[u8]) -> Option<usize> {
	let mut max_param = 0_usize;
	let mut index = 0_usize;
	let mut code_start = 0_usize;
	let mut code_end = CodeEnd::Separator;
	let mut saw_backslash = false;

	while index < fragment.len() {
		let Ok(step) = step_lexeme(
			fragment,
			index,
			code_start,
			code_end,
			LexerInput::TemplateFragment,
			&mut saw_backslash,
		) else {
			return None;
		};
		if matches!(step.kind, LexemeKind::Code) {
			let code = subslice(fragment, step.start..step.end);
			let mut pos = 0_usize;
			loop {
				match next_code_placeholder(code, pos) {
					Ok(CodePlaceholderStep::End) => break,
					Ok(CodePlaceholderStep::Param {
						end,
						index: param_index,
						..
					}) => {
						let one_based = param_index + 1;
						if one_based > max_param {
							max_param = one_based;
						}
						pos = end;
					}
					Err(_) => return None,
				}
			}
		}
		index = step.end;
		code_start = step.next_code_start;
		code_end = step.next_code_end;
	}
	Some(max_param)
}

const fn count_fragment_pieces(
	bytes: &[u8],
	Range {
		start: frag_start,
		end: frag_end,
	}: Range<usize>,
	is_portable: bool,
) -> usize {
	if !is_portable {
		return count_brace_split_pieces(bytes, frag_start..frag_end);
	}
	let fragment = subslice(bytes, frag_start..frag_end);
	let mut count = 0_usize;
	let mut index = 0_usize;
	let mut code_start = 0_usize;
	let mut code_end = CodeEnd::Separator;
	let mut saw_backslash = false;

	while index < fragment.len() {
		let Ok(step) = step_lexeme(
			fragment,
			index,
			code_start,
			code_end,
			LexerInput::TemplateFragment,
			&mut saw_backslash,
		) else {
			panic!("validated fragment must lex cleanly");
		};
		match step.kind {
			LexemeKind::Protected | LexemeKind::LineComment => {
				count +=
					count_brace_split_pieces(bytes, frag_start + step.start..frag_start + step.end);
			}
			LexemeKind::Code => {
				let code = subslice(fragment, step.start..step.end);
				let mut pos = 0_usize;
				loop {
					match next_code_placeholder(code, pos) {
						Ok(CodePlaceholderStep::End) => {
							count += count_brace_split_pieces(
								bytes,
								frag_start + step.start + pos..frag_start + step.end,
							);
							break;
						}
						Ok(CodePlaceholderStep::Param { start, end, .. }) => {
							count += count_brace_split_pieces(
								bytes,
								frag_start + step.start + pos..frag_start + step.start + start,
							);
							count += 1;
							pos = end;
						}
						Err(_) => panic!("portable fragment must parse placeholders cleanly"),
					}
				}
			}
		}
		index = step.end;
		code_start = step.next_code_start;
		code_end = step.next_code_end;
	}
	count
}

const fn emit_fragment_pieces<const N: usize>(
	bytes: &[u8],
	Range {
		start: frag_start,
		end: frag_end,
	}: Range<usize>,
	is_portable: bool,
	pieces: &mut [AuditedTemplatePiece; N],
	len: &mut usize,
) {
	if !is_portable {
		emit_brace_split_pieces(bytes, frag_start..frag_end, pieces, len);
		return;
	}
	let fragment = subslice(bytes, frag_start..frag_end);
	let mut index = 0_usize;
	let mut code_start = 0_usize;
	let mut code_end = CodeEnd::Separator;
	let mut saw_backslash = false;

	while index < fragment.len() {
		let Ok(step) = step_lexeme(
			fragment,
			index,
			code_start,
			code_end,
			LexerInput::TemplateFragment,
			&mut saw_backslash,
		) else {
			panic!("validated fragment must lex cleanly");
		};
		match step.kind {
			LexemeKind::Protected | LexemeKind::LineComment => {
				emit_brace_split_pieces(
					bytes,
					frag_start + step.start..frag_start + step.end,
					pieces,
					len,
				);
			}
			LexemeKind::Code => {
				let code = subslice(fragment, step.start..step.end);
				let mut pos = 0_usize;
				loop {
					match next_code_placeholder(code, pos) {
						Ok(CodePlaceholderStep::End) => {
							emit_brace_split_pieces(
								bytes,
								frag_start + step.start + pos..frag_start + step.end,
								pieces,
								len,
							);
							break;
						}
						Ok(CodePlaceholderStep::Param {
							start,
							end,
							index: param_index,
						}) => {
							emit_brace_split_pieces(
								bytes,
								frag_start + step.start + pos..frag_start + step.start + start,
								pieces,
								len,
							);
							pieces[*len] = AuditedTemplatePiece::Param {
								start: frag_start + step.start + start,
								end: frag_start + step.start + end,
								index: param_index,
							};
							*len += 1;
							pos = end;
						}
						Err(_) => panic!("portable fragment must parse placeholders cleanly"),
					}
				}
			}
		}
		index = step.end;
		code_start = step.next_code_start;
		code_end = step.next_code_end;
	}
}

const fn count_brace_split_pieces(bytes: &[u8], Range { start, end }: Range<usize>) -> usize {
	let mut count = 0_usize;
	let mut i = start;
	let mut text_start = start;
	while i < end {
		if (bytes[i] == b'{' && i + 1 < end && bytes[i + 1] == b'{')
			|| (bytes[i] == b'}' && i + 1 < end && bytes[i + 1] == b'}')
		{
			if i > text_start {
				count += 1;
			}
			count += 1;
			i += 2;
			text_start = i;
		} else {
			i += 1;
		}
	}
	if text_start < end {
		count += 1;
	}
	count
}

const fn emit_brace_split_pieces<const N: usize>(
	bytes: &[u8],
	Range { start, end }: Range<usize>,
	pieces: &mut [AuditedTemplatePiece; N],
	len: &mut usize,
) {
	let mut i = start;
	let mut text_start = start;
	while i < end {
		if bytes[i] == b'{' && i + 1 < end && bytes[i + 1] == b'{' {
			if i > text_start {
				pieces[*len] = AuditedTemplatePiece::Text {
					start: text_start,
					end: i,
				};
				*len += 1;
			}
			pieces[*len] = AuditedTemplatePiece::OpenBrace;
			*len += 1;
			i += 2;
			text_start = i;
		} else if bytes[i] == b'}' && i + 1 < end && bytes[i + 1] == b'}' {
			if i > text_start {
				pieces[*len] = AuditedTemplatePiece::Text {
					start: text_start,
					end: i,
				};
				*len += 1;
			}
			pieces[*len] = AuditedTemplatePiece::CloseBrace;
			*len += 1;
			i += 2;
			text_start = i;
		} else {
			i += 1;
		}
	}
	if text_start < end {
		pieces[*len] = AuditedTemplatePiece::Text {
			start: text_start,
			end,
		};
		*len += 1;
	}
}

const fn is_placeholder_name_bytes(bytes: &[u8], Range { start, end }: Range<usize>) -> bool {
	if start >= end {
		return false;
	}
	let first = bytes[start];
	if !(first == b'_' || first.is_ascii_alphabetic()) {
		return false;
	}
	let mut i = start + 1;
	while i < end {
		let byte = bytes[i];
		if !(byte == b'_' || byte.is_ascii_alphanumeric()) {
			return false;
		}
		i += 1;
	}
	true
}

const fn is_allowed_before_byte(byte: u8) -> bool {
	if is_pg_ascii_whitespace(byte) {
		return true;
	}
	let mut i = 0;
	while i < ALLOWED_BEFORE.len() {
		if ALLOWED_BEFORE[i] == byte {
			return true;
		}
		i += 1;
	}
	false
}

const fn is_allowed_after_byte(byte: u8) -> bool {
	if is_pg_ascii_whitespace(byte) {
		return true;
	}
	let mut i = 0;
	while i < ALLOWED_AFTER.len() {
		if ALLOWED_AFTER[i] == byte {
			return true;
		}
		i += 1;
	}
	false
}

const fn template_uses_placeholder(bytes: &[u8], target: &str) -> bool {
	let mut i = 0;
	while i < bytes.len() {
		match bytes[i] {
			b'{' if i + 1 < bytes.len() && bytes[i + 1] == b'{' => i += 2,
			b'}' if i + 1 < bytes.len() && bytes[i + 1] == b'}' => i += 2,
			b'{' => {
				let name_start = i + 1;
				let mut name_end = name_start;
				while bytes[name_end] != b'}' {
					name_end += 1;
				}
				if matches_arg_name(target, subslice(bytes, name_start..name_end)) {
					return true;
				}
				i = name_end + 1;
			}
			_ => i += 1,
		}
	}
	false
}

const fn find_arg_index(arg_names: &[&str], target: &[u8]) -> Option<usize> {
	let mut i = 0;
	while i < arg_names.len() {
		if matches_arg_name(strip_raw_ident(arg_names[i]), target) {
			return Some(i);
		}
		i += 1;
	}
	None
}

const fn matches_arg_name(name: &str, right: &[u8]) -> bool {
	let left = name.as_bytes();
	if left.len() != right.len() {
		return false;
	}
	let mut i = 0;
	while i < left.len() {
		if left[i] != right[i] {
			return false;
		}
		i += 1;
	}
	true
}

const fn subslice(bytes: &[u8], Range { start, end }: Range<usize>) -> &[u8] {
	bytes.split_at(end).0.split_at(start).1
}
