//! Splits a `portable_query` SQL template at its `$1`, `$2`, ... bind placeholders, then
//! rewrites the placeholders into pre-rendered literal fragments, so the finished statement
//! carries no bind parameters at all and can be sent as a single simple-protocol `Query`.
//!
//! Both runtime parsing (`PortableQueryTemplate::parse`) and compile-time parsing
//! (`sql_template!` and `audited_sql!`) share the same `const fn` scanner over
//! [`sql_lexer`](super::sql_lexer), skipping:
//!
//! - `'...'` string literals (with `''` doubled-quote escapes; backslashes in ordinary strings are
//!   rejected so scanning never depends on `standard_conforming_strings`),
//! - `E'...'` escape strings (rejecting `\'` so scanning never depends on `backslash_quote`),
//! - `U&'...'`, `B'...'`, and `X'...'` strings,
//! - `"..."` quoted identifiers (with `""` doubled-quote escapes),
//! - `--` line comments (terminated by `\n`, `\r`, or end of input),
//! - nested `/* ... */` block comments, and
//! - `$tag$...$tag$` dollar-quoted strings.

use super::sql_lexer::{
	CodeEnd, LexemeKind, LexerInput, PgLexError, PgLiteralMode, is_identifier_byte,
	is_identifier_start_byte, step_lexeme,
};
use crate::InvalidInputError;

// A simple-protocol statement is a NUL-terminated PostgreSQL string. This applies
// to every lexeme, including comments and quoted tokens.
pub(super) const fn contains_nul(sql: &str) -> bool {
	std::ffi::CStr::from_bytes_until_nul(sql.as_bytes()).is_ok()
}

pub(super) fn validate_query_text(sql: &str) -> Result<(), InvalidInputError> {
	if contains_nul(sql) {
		return Err(InvalidInputError::new(
			"portable_query.template",
			"SQL template contains a NUL byte",
		));
	}
	Ok(())
}

/// One segment of a parsed portable SQL template.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TemplateSegment {
	/// A verbatim byte range (`start..end`) in the template string.
	Verbatim {
		/// Inclusive byte start offset in the template string.
		start: usize,
		/// Exclusive byte end offset in the template string.
		end: usize,
	},
	/// A placeholder, as its zero-based position in the bound values.
	Param(usize),
}

/// A `portable_query` template split at its `$n` placeholders.
///
/// The parameter count is the highest placeholder index, matching the parameter count that
/// PostgreSQL infers for the extended protocol. Lower positions may remain unreferenced
/// (`$2` with two bound values is valid).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PortableQueryTemplate {
	/// A validated template with zero `$n` placeholders.
	ZeroParams,
	/// A compile-time-parsed static template whose segments live in static memory.
	Static {
		segments: &'static [TemplateSegment],
		param_count: usize,
	},
	/// A dynamically parsed or offset-adjusted template.
	Dynamic {
		segments: Vec<TemplateSegment>,
		param_count: usize,
	},
}

/// A compile-time-validated, pre-parsed static SQL template.
///
/// Holds the exact redacted `$n` template text alongside its pre-parsed placeholder segments so
/// Paranoid's internal static queries execute with zero runtime lexing and zero segment allocation
/// while preserving the exact redacted template in errors and operation observations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SqlTemplate {
	sql: &'static str,
	segments: &'static [TemplateSegment],
	param_count: usize,
}

impl SqlTemplate {
	/// Wraps compile-time-parsed template parts produced by `sql_template!`.
	pub(crate) const fn from_static_parts(
		sql: &'static str,
		segments: &'static [TemplateSegment],
		param_count: usize,
	) -> Self {
		Self {
			sql,
			segments,
			param_count,
		}
	}

	/// Returns the redacted `$n` SQL template text.
	pub(crate) const fn as_str(&self) -> &'static str {
		self.sql
	}

	/// Returns the pre-parsed template segments with zero allocation.
	pub(crate) const fn template(&self) -> PortableQueryTemplate {
		if self.param_count == 0 {
			PortableQueryTemplate::ZeroParams
		} else {
			PortableQueryTemplate::Static {
				segments: self.segments,
				param_count: self.param_count,
			}
		}
	}
}

/// Next `$n` bind placeholder found in an unprotected SQL code span by [`next_code_placeholder`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CodePlaceholderStep {
	/// No further placeholders exist in the code span.
	End,
	/// A valid `$n` placeholder occupying `start..end` (relative to the code slice) with
	/// zero-based parameter `index`.
	Param {
		start: usize,
		end: usize,
		index: usize,
	},
}

/// Error returned by [`next_code_placeholder`] when a `$` construct in SQL code is invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CodePlaceholderError {
	/// A `$` was not followed by digits (and was not lexed as a dollar-quoted string).
	UnsupportedDollar,
	/// A `$<digits>` token was immediately followed by an identifier continuation byte.
	PlaceholderContinuesAsIdentifier,
	/// The digit sequence overflowed `usize`.
	InvalidIndex { start: usize, end: usize },
	/// The placeholder was `$0`, which is invalid because bind parameters are 1-indexed.
	ZeroIndex,
}

impl PortableQueryTemplate {
	/// Returns a zero-parameter template without allocating segments.
	pub(crate) const fn zero_params() -> Self {
		Self::ZeroParams
	}

	/// Wraps compile-time static segments without allocating.
	pub(crate) const fn from_static_segments(
		segments: &'static [TemplateSegment],
		param_count: usize,
	) -> Self {
		if param_count == 0 {
			Self::ZeroParams
		} else {
			Self::Static {
				segments,
				param_count,
			}
		}
	}

	/// Wraps dynamically built segments (for example from an `audited_sql!` query).
	pub(crate) fn from_dynamic_segments(
		segments: Vec<TemplateSegment>,
		param_count: usize,
	) -> Self {
		if param_count == 0 {
			Self::ZeroParams
		} else {
			Self::Dynamic {
				segments,
				param_count,
			}
		}
	}

	/// Splits `template` at its `$1`, `$2`, ... bind placeholders.
	pub(crate) fn parse(template: &str) -> Result<Self, InvalidInputError> {
		validate_query_text(template)?;
		let bytes = template.as_bytes();
		let mut segments = Vec::new();
		let mut param_count = 0_usize;
		let mut index = 0_usize;
		let mut code_start = 0_usize;
		let mut code_end = CodeEnd::Separator;
		let mut saw_backslash = false;

		while index < bytes.len() {
			let step = step_lexeme(
				bytes,
				index,
				code_start,
				code_end,
				LexerInput::Statement(PgLiteralMode::Portable),
				&mut saw_backslash,
			)
			.map_err(portable_lex_error)?;
			match step.kind {
				LexemeKind::Protected | LexemeKind::LineComment => {
					push_verbatim(&mut segments, step.start, step.end);
				}
				LexemeKind::Code => {
					parse_code_placeholders(
						template,
						step.start,
						step.end,
						&mut segments,
						&mut param_count,
					)?;
				}
			}
			index = step.end;
			code_start = step.next_code_start;
			code_end = step.next_code_end;
		}

		if param_count == 0 {
			Ok(Self::ZeroParams)
		} else {
			Ok(Self::Dynamic {
				segments,
				param_count,
			})
		}
	}

	/// The number of values that the template needs.
	pub(crate) const fn param_count(&self) -> usize {
		match self {
			Self::ZeroParams => 0,
			Self::Static { param_count, .. } | Self::Dynamic { param_count, .. } => *param_count,
		}
	}

	#[cfg(test)]
	pub(crate) fn segments_slice(&self, template_len: usize) -> Vec<TemplateSegment> {
		match self {
			Self::ZeroParams => {
				if template_len == 0 {
					Vec::new()
				} else {
					vec![TemplateSegment::Verbatim {
						start: 0,
						end: template_len,
					}]
				}
			}
			Self::Static { segments, .. } => segments.to_vec(),
			Self::Dynamic { segments, .. } => segments.clone(),
		}
	}

	/// Substitutes `fragments` (in the order of the `.bind()` calls) for the placeholders in
	/// `template`, returning the finished, parameter-free SQL text. The fragment count must equal
	/// the parameter count.
	pub(crate) fn render(
		&self,
		template: &str,
		fragments: &[String],
	) -> Result<String, InvalidInputError> {
		let param_count = self.param_count();
		if fragments.len() != param_count {
			return Err(InvalidInputError::new(
				"portable_query.template",
				format!(
					"portable_query SQL template requires {} bind value(s), but {} `.bind()` call(s) were supplied",
					param_count,
					fragments.len()
				),
			));
		}
		let segments = match self {
			Self::ZeroParams => return Ok(template.to_owned()),
			Self::Static { segments, .. } => *segments,
			Self::Dynamic { segments, .. } => segments.as_slice(),
		};
		let mut out = String::with_capacity(template.len());
		for segment in segments {
			match *segment {
				TemplateSegment::Verbatim { start, end } => out.push_str(&template[start..end]),
				TemplateSegment::Param(position) => out.push_str(&fragments[position]),
			}
		}
		Ok(out)
	}
}

/// Scans `code` starting at byte offset `start` for the next valid `$<digits>` placeholder.
pub(crate) const fn next_code_placeholder(
	bytes: &[u8],
	mut index: usize,
) -> Result<CodePlaceholderStep, CodePlaceholderError> {
	while index < bytes.len() {
		if bytes[index].is_ascii_digit() {
			index += 1;
			while index < bytes.len()
				&& (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
			{
				index += 1;
			}
			continue;
		}
		if is_identifier_start_byte(bytes[index]) {
			index += 1;
			while index < bytes.len() && is_identifier_byte(bytes[index]) {
				index += 1;
			}
			continue;
		}
		if bytes[index] != b'$' {
			index += 1;
			continue;
		}

		let dollar = index;
		let digits_start = index + 1;
		let mut digits_end = digits_start;
		while digits_end < bytes.len() && bytes[digits_end].is_ascii_digit() {
			digits_end += 1;
		}
		if digits_end == digits_start {
			return Err(CodePlaceholderError::UnsupportedDollar);
		}
		if digits_end < bytes.len() && is_identifier_byte(bytes[digits_end]) {
			return Err(CodePlaceholderError::PlaceholderContinuesAsIdentifier);
		}
		let Some(placeholder_index) = parse_usize_digits(bytes, digits_start, digits_end) else {
			return Err(CodePlaceholderError::InvalidIndex {
				start: digits_start,
				end: digits_end,
			});
		};
		if placeholder_index == 0 {
			return Err(CodePlaceholderError::ZeroIndex);
		}
		return Ok(CodePlaceholderStep::Param {
			start: dollar,
			end: digits_end,
			index: placeholder_index - 1,
		});
	}
	Ok(CodePlaceholderStep::End)
}

const fn parse_usize_digits(bytes: &[u8], start: usize, end: usize) -> Option<usize> {
	if start >= end {
		return None;
	}
	let mut value: usize = 0;
	let mut i = start;
	while i < end {
		let digit = (bytes[i] - b'0') as usize;
		match value.checked_mul(10) {
			Some(shifted) => match shifted.checked_add(digit) {
				Some(updated) => value = updated,
				None => return None,
			},
			None => return None,
		}
		i += 1;
	}
	Some(value)
}

const fn subslice(bytes: &[u8], start: usize, end: usize) -> &[u8] {
	bytes.split_at(end).0.split_at(start).1
}

/// Validates a static SQL template at compile time and returns the number of merged
/// [`TemplateSegment`] entries required to represent it.
pub(crate) const fn count_const_sql_segments(sql: &str) -> usize {
	assert!(!contains_nul(sql), "SQL template contains a NUL byte");
	let bytes = sql.as_bytes();
	let mut index = 0_usize;
	let mut code_start = 0_usize;
	let mut code_end = CodeEnd::Separator;
	let mut saw_backslash = false;
	let mut count = 0_usize;
	let mut open_verbatim_end: Option<usize> = None;

	while index < bytes.len() {
		let step = match step_lexeme(
			bytes,
			index,
			code_start,
			code_end,
			LexerInput::Statement(PgLiteralMode::Portable),
			&mut saw_backslash,
		) {
			Ok(step) => step,
			Err(error) => panic_const_lex_error(error),
		};
		match step.kind {
			LexemeKind::Protected | LexemeKind::LineComment => {
				if step.start < step.end {
					match open_verbatim_end {
						Some(prev_end) if prev_end == step.start => {
							open_verbatim_end = Some(step.end);
						}
						_ => {
							count += 1;
							open_verbatim_end = Some(step.end);
						}
					}
				}
			}
			LexemeKind::Code => {
				let code = subslice(bytes, step.start, step.end);
				let mut copied_through = 0_usize;
				loop {
					match next_code_placeholder(code, copied_through) {
						Ok(CodePlaceholderStep::End) => {
							let tail_start = step.start + copied_through;
							if tail_start < step.end {
								match open_verbatim_end {
									Some(prev_end) if prev_end == tail_start => {
										open_verbatim_end = Some(step.end);
									}
									_ => {
										count += 1;
										open_verbatim_end = Some(step.end);
									}
								}
							}
							break;
						}
						Ok(CodePlaceholderStep::Param { start, end, .. }) => {
							let segment_start = step.start + copied_through;
							let segment_end = step.start + start;
							if segment_start < segment_end {
								match open_verbatim_end {
									Some(prev_end) if prev_end == segment_start => {}
									_ => count += 1,
								}
							}
							count += 1;
							open_verbatim_end = None;
							copied_through = end;
						}
						Err(error) => panic_const_placeholder_error(error),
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

/// Parses a compile-time-validated static SQL template into a fixed-size [`TemplateSegment`] array
/// and its parameter count.
pub(crate) const fn parse_const_sql_segments<const N: usize>(
	sql: &str,
) -> ([TemplateSegment; N], usize) {
	let bytes = sql.as_bytes();
	let mut segments = [TemplateSegment::Param(0); N];
	let mut len = 0_usize;
	let mut param_count = 0_usize;
	let mut index = 0_usize;
	let mut code_start = 0_usize;
	let mut code_end = CodeEnd::Separator;
	let mut saw_backslash = false;

	while index < bytes.len() {
		let step = match step_lexeme(
			bytes,
			index,
			code_start,
			code_end,
			LexerInput::Statement(PgLiteralMode::Portable),
			&mut saw_backslash,
		) {
			Ok(step) => step,
			Err(error) => panic_const_lex_error(error),
		};
		match step.kind {
			LexemeKind::Protected | LexemeKind::LineComment => {
				push_verbatim_const(&mut segments, &mut len, step.start, step.end);
			}
			LexemeKind::Code => {
				let code = subslice(bytes, step.start, step.end);
				let mut copied_through = 0_usize;
				loop {
					match next_code_placeholder(code, copied_through) {
						Ok(CodePlaceholderStep::End) => {
							push_verbatim_const(
								&mut segments,
								&mut len,
								step.start + copied_through,
								step.end,
							);
							break;
						}
						Ok(CodePlaceholderStep::Param {
							start,
							end,
							index: param_index,
						}) => {
							push_verbatim_const(
								&mut segments,
								&mut len,
								step.start + copied_through,
								step.start + start,
							);
							let one_based = param_index + 1;
							if one_based > param_count {
								param_count = one_based;
							}
							segments[len] = TemplateSegment::Param(param_index);
							len += 1;
							copied_through = end;
						}
						Err(error) => panic_const_placeholder_error(error),
					}
				}
			}
		}
		index = step.end;
		code_start = step.next_code_start;
		code_end = step.next_code_end;
	}

	assert!(
		len == N,
		"const SQL template segment count must match pre-computed count"
	);
	(segments, param_count)
}

const fn push_verbatim_const<const N: usize>(
	segments: &mut [TemplateSegment; N],
	len: &mut usize,
	start: usize,
	end: usize,
) {
	if start >= end {
		return;
	}
	if *len > 0
		&& let TemplateSegment::Verbatim {
			start: prev_start,
			end: prev_end,
		} = segments[*len - 1]
		&& prev_end == start
	{
		segments[*len - 1] = TemplateSegment::Verbatim {
			start: prev_start,
			end,
		};
		return;
	}
	segments[*len] = TemplateSegment::Verbatim { start, end };
	*len += 1;
}

const fn panic_const_lex_error(error: PgLexError) -> ! {
	match error {
		PgLexError::UnterminatedStringLiteral => {
			panic!("sql_template! has an unterminated string literal")
		}
		PgLexError::OrdinaryStringBackslash => {
			panic!("sql_template! has a backslash in an ordinary string literal")
		}
		PgLexError::EscapeStringBackslashQuote => {
			panic!("sql_template! has a backslash-escaped apostrophe in an escape string")
		}
		PgLexError::UnterminatedQuotedIdentifier => {
			panic!("sql_template! has an unterminated quoted identifier")
		}
		PgLexError::UnterminatedBlockComment => {
			panic!("sql_template! has an unterminated block comment")
		}
		PgLexError::UnterminatedDollarQuotedString => {
			panic!("sql_template! has an unterminated dollar-quoted string")
		}
		PgLexError::AmbiguousDollarAfterNumber => {
			panic!("sql_template! has an ambiguous dollar sign after a numeric token")
		}
	}
}

const fn panic_const_placeholder_error(error: CodePlaceholderError) -> ! {
	match error {
		CodePlaceholderError::UnsupportedDollar => {
			panic!("sql_template! has an unsupported `$` construct")
		}
		CodePlaceholderError::PlaceholderContinuesAsIdentifier => {
			panic!("sql_template! bind placeholder must not continue as an identifier")
		}
		CodePlaceholderError::InvalidIndex { .. } => {
			panic!("sql_template! bind placeholder index overflowed usize")
		}
		CodePlaceholderError::ZeroIndex => {
			panic!("sql_template! bind placeholder `$0` is not valid; placeholders are 1-indexed")
		}
	}
}

fn push_verbatim(segments: &mut Vec<TemplateSegment>, start: usize, end: usize) {
	if start >= end {
		return;
	}
	if let Some(TemplateSegment::Verbatim { end: last_end, .. }) = segments.last_mut()
		&& *last_end == start
	{
		*last_end = end;
		return;
	}
	segments.push(TemplateSegment::Verbatim { start, end });
}

fn parse_code_placeholders(
	template: &str,
	base_offset: usize,
	code_end: usize,
	segments: &mut Vec<TemplateSegment>,
	param_count: &mut usize,
) -> Result<(), InvalidInputError> {
	let code = &template[base_offset..code_end];
	let bytes = code.as_bytes();
	let mut copied_through = 0_usize;

	loop {
		match next_code_placeholder(bytes, copied_through) {
			Ok(CodePlaceholderStep::End) => {
				push_verbatim(segments, base_offset + copied_through, code_end);
				return Ok(());
			}
			Ok(CodePlaceholderStep::Param { start, end, index }) => {
				push_verbatim(segments, base_offset + copied_through, base_offset + start);
				*param_count = (*param_count).max(index + 1);
				segments.push(TemplateSegment::Param(index));
				copied_through = end;
			}
			Err(CodePlaceholderError::UnsupportedDollar) => {
				return Err(InvalidInputError::new(
					"portable_query.template",
					"unsupported `$` construct in portable_query SQL template: expected a `$<digits>` bind placeholder or a complete dollar-quoted string",
				));
			}
			Err(CodePlaceholderError::PlaceholderContinuesAsIdentifier) => {
				return Err(InvalidInputError::new(
					"portable_query.template",
					"a portable_query bind placeholder must not continue as an identifier",
				));
			}
			Err(CodePlaceholderError::InvalidIndex { start, end }) => {
				let digits = &code[start..end];
				return Err(InvalidInputError::new(
					"portable_query.template",
					format!("bind placeholder `${digits}` is not a valid placeholder index"),
				));
			}
			Err(CodePlaceholderError::ZeroIndex) => {
				return Err(InvalidInputError::new(
					"portable_query.template",
					"bind placeholder `$0` is not valid; portable_query placeholders are 1-indexed",
				));
			}
		}
	}
}

fn portable_lex_error(error: PgLexError) -> InvalidInputError {
	let reason = match error {
		PgLexError::UnterminatedStringLiteral => {
			"unterminated string literal in portable_query SQL template"
		}
		PgLexError::OrdinaryStringBackslash => {
			"backslash in an ordinary string literal in portable_query SQL template; use an explicit E-prefixed escape string so scanning is independent of standard_conforming_strings"
		}
		PgLexError::EscapeStringBackslashQuote => {
			"backslash-escaped apostrophe in an escape string in portable_query SQL template; write a doubled apostrophe because the backslash_quote setting decides whether PostgreSQL accepts the backslash form"
		}
		PgLexError::UnterminatedQuotedIdentifier => {
			"unterminated quoted identifier in portable_query SQL template"
		}
		PgLexError::UnterminatedBlockComment => {
			"unterminated block comment in portable_query SQL template"
		}
		PgLexError::UnterminatedDollarQuotedString => {
			"unterminated dollar-quoted string in portable_query SQL template"
		}
		PgLexError::AmbiguousDollarAfterNumber => {
			"dollar-quoted string directly after a numeric token with letters or underscores in portable_query SQL template; put whitespace before the dollar sign because PostgreSQL versions lex this boundary differently"
		}
	};
	InvalidInputError::new("portable_query.template", reason)
}

/// Builds a compile-time-validated, pre-parsed [`SqlTemplate`] from a static SQL string.
macro_rules! sql_template {
	($sql:expr) => {{
		const _SQL: &'static str = $sql;
		const _SEG_COUNT: usize =
			$crate::db::portable_query_template::count_const_sql_segments(_SQL);
		const _PARSED: (
			[$crate::db::portable_query_template::TemplateSegment; _SEG_COUNT],
			usize,
		) = $crate::db::portable_query_template::parse_const_sql_segments::<_SEG_COUNT>(_SQL);
		const _SEGMENTS: &'static [$crate::db::portable_query_template::TemplateSegment] =
			&_PARSED.0;
		$crate::db::portable_query_template::SqlTemplate::from_static_parts(
			_SQL, _SEGMENTS, _PARSED.1,
		)
	}};
}

pub(crate) use sql_template;
