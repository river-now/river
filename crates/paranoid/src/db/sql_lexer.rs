//! PostgreSQL lexical rules for Paranoid's SQL macro, queries, and transaction checks.

/// Portable templates require unambiguous literals. Execution checks inspect both ambient
/// interpretations of ordinary strings without changing explicit escape-string semantics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PgLiteralMode {
	/// Rejects backslashes in ordinary strings so the SQL does not depend on
	/// `standard_conforming_strings`.
	Portable,
	/// Scans ordinary strings under one concrete `standard_conforming_strings` setting.
	Execution {
		/// When true, backslashes escape the next byte inside ordinary single-quoted strings.
		ordinary_backslash_escapes: bool,
	},
}

/// One lexical slice emitted by [`PgLexer`].
#[derive(Debug, Eq, PartialEq)]
pub enum PgLexeme<'sql> {
	/// Unprotected SQL code outside comments, string constants, and quoted identifiers.
	Code(&'sql str),
	/// A comment, string constant, dollar-quoted string, or quoted identifier.
	Protected(&'sql str),
}

/// Lexical rejection returned by [`PgLexer`] when input SQL is malformed or ambiguous.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PgLexError {
	/// A single-quoted string literal ended before its closing quote.
	UnterminatedStringLiteral,
	/// An ordinary string literal contained a backslash in portable mode.
	OrdinaryStringBackslash,
	/// An `E'...'` escape string contained `\'`, which depends on `backslash_quote`.
	EscapeStringBackslashQuote,
	/// A double-quoted identifier ended before its closing quote.
	UnterminatedQuotedIdentifier,
	/// A `/* ... */` block comment ended before all nested levels closed.
	UnterminatedBlockComment,
	/// A dollar-quoted string ended before its matching closing tag.
	UnterminatedDollarQuotedString,
	/// A `$` immediately followed a numeric token containing letters or underscores, such as
	/// `1e5$`, where PostgreSQL versions disagree on tokenization.
	AmbiguousDollarAfterNumber,
}

/// Records the token category at the end of scanned SQL code so that [`PgLexer`] handles a
/// following `$` byte consistently.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CodeEnd {
	/// The scan is at the start of the input, or after whitespace, punctuation, an operator, a
	/// closed protected token, or a lone `$`.
	Separator,
	/// The scan is at the end of an unquoted identifier or keyword, where a following `$` or
	/// ASCII digit continues that identifier.
	Identifier,
	/// The scan is at the end of a numeric literal of digits and periods or a `$n` parameter,
	/// where a following `$` can open a dollar-quoted string.
	Number,
	/// The scan is at the end of a numeric token that an identifier start byte directly follows,
	/// such as `1e5`, `0x1F`, or `1_000`. PostgreSQL 14 and later PostgreSQL versions lex a
	/// dollar-quote opener after such a token differently.
	NumberWithLetter,
}

impl CodeEnd {
	const fn after_non_dollar_byte(self, byte: u8) -> Self {
		match (self, byte) {
			(Self::Identifier, byte) if is_identifier_byte(byte) => Self::Identifier,
			(Self::Number, b'0'..=b'9' | b'.') => Self::Number,
			(Self::Number | Self::NumberWithLetter, byte) if is_identifier_start_byte(byte) => {
				Self::NumberWithLetter
			}
			(Self::NumberWithLetter, b'0'..=b'9') => Self::NumberWithLetter,
			(_, b'0'..=b'9') => Self::Number,
			(_, byte) if is_identifier_start_byte(byte) => Self::Identifier,
			_ => Self::Separator,
		}
	}
}

/// Lexical category of one scanned span returned by [`step_lexeme`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LexemeKind {
	Code,
	Protected,
	LineComment,
}

/// Input mode controlling literal and `$` disambiguation in [`step_lexeme`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LexerInput {
	Statement(PgLiteralMode),
	TemplateFragment,
}

impl LexerInput {
	const fn literal_mode(self) -> PgLiteralMode {
		match self {
			Self::Statement(mode) => mode,
			Self::TemplateFragment => PgLiteralMode::Portable,
		}
	}
}

/// One scanned lexeme span and the updated scanner cursor returned by [`step_lexeme`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LexStep {
	pub(crate) kind: LexemeKind,
	pub(crate) start: usize,
	pub(crate) end: usize,
	pub(crate) next_code_start: usize,
	pub(crate) next_code_end: CodeEnd,
}

/// Ending context of a template fragment scanned by [`scan_template_fragment`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TemplateFragmentEnd {
	/// The fragment ended in SQL code outside comments and literals.
	SqlCode,
	/// The fragment ended inside a `--` line comment without a trailing newline.
	LineComment,
}

/// Streaming PostgreSQL lexical scanner that partitions SQL into code and protected tokens.
pub struct PgLexer<'sql> {
	sql: &'sql str,
	state: PgLexerState,
	input: LexerInput,
	saw_ordinary_string_backslash: bool,
}

enum PgLexerState {
	Scanning {
		index: usize,
		code_start: usize,
		code_end: CodeEnd,
	},
	Finished,
}

impl<'sql> PgLexer<'sql> {
	/// Scans a complete SQL statement using `literal_mode`.
	pub fn new(sql: &'sql str, literal_mode: PgLiteralMode) -> Self {
		Self::start(sql, LexerInput::Statement(literal_mode))
	}

	fn start(sql: &'sql str, input: LexerInput) -> Self {
		Self {
			sql,
			state: PgLexerState::Scanning {
				index: 0,
				code_start: 0,
				code_end: CodeEnd::Separator,
			},
			input,
			saw_ordinary_string_backslash: false,
		}
	}

	/// Returns whether scanning encountered a backslash inside an ordinary single-quoted string
	/// literal with a closing boundary that depends on `standard_conforming_strings`.
	pub fn saw_ordinary_string_backslash(&self) -> bool {
		self.saw_ordinary_string_backslash
	}

	fn next_lexeme(
		&mut self,
		start: usize,
		code_start: usize,
		code_end: CodeEnd,
	) -> Result<(PgLexeme<'sql>, usize, usize, CodeEnd), PgLexError> {
		let step = step_lexeme(
			self.sql.as_bytes(),
			start,
			code_start,
			code_end,
			self.input,
			&mut self.saw_ordinary_string_backslash,
		)?;
		let slice = &self.sql[step.start..step.end];
		let lexeme = match step.kind {
			LexemeKind::Code => PgLexeme::Code(slice),
			LexemeKind::Protected | LexemeKind::LineComment => PgLexeme::Protected(slice),
		};
		Ok((lexeme, step.end, step.next_code_start, step.next_code_end))
	}
}

impl<'sql> Iterator for PgLexer<'sql> {
	type Item = Result<PgLexeme<'sql>, PgLexError>;

	fn next(&mut self) -> Option<Self::Item> {
		let PgLexerState::Scanning {
			index,
			code_start,
			code_end,
		} = self.state
		else {
			return None;
		};
		self.state = PgLexerState::Finished;
		if index >= self.sql.len() {
			return None;
		}
		Some(self.next_lexeme(index, code_start, code_end).map(
			|(lexeme, next, next_code_start, next_end)| {
				if next < self.sql.len() {
					self.state = PgLexerState::Scanning {
						index: next,
						code_start: next_code_start,
						code_end: next_end,
					};
				}
				lexeme
			},
		))
	}
}

/// Scans one lexeme starting at `start` in `bytes`.
pub(crate) const fn step_lexeme(
	bytes: &[u8],
	start: usize,
	code_start: usize,
	code_end: CodeEnd,
	input: LexerInput,
	saw_ordinary_string_backslash: &mut bool,
) -> Result<LexStep, PgLexError> {
	match classify_byte(bytes, start, code_end, input) {
		ByteClassification::AmbiguousDollarAfterNumber => {
			Err(PgLexError::AmbiguousDollarAfterNumber)
		}
		ByteClassification::Protected(kind) => {
			let end = match protected_end(
				bytes,
				code_start,
				start,
				kind,
				input.literal_mode(),
				saw_ordinary_string_backslash,
			) {
				Ok(end) => end,
				Err(error) => return Err(error),
			};
			let lex_kind = match kind {
				ProtectedKind::LineComment => LexemeKind::LineComment,
				ProtectedKind::StringLiteral
				| ProtectedKind::QuotedIdentifier
				| ProtectedKind::UnicodeIdentifier
				| ProtectedKind::BlockComment
				| ProtectedKind::DollarQuotedString { .. } => LexemeKind::Protected,
			};
			Ok(LexStep {
				kind: lex_kind,
				start,
				end,
				next_code_start: end,
				next_code_end: CodeEnd::Separator,
			})
		}
		ByteClassification::Code(mut next_end) => {
			let mut index = start + 1;
			while index < bytes.len() {
				match classify_byte(bytes, index, next_end, input) {
					ByteClassification::Code(updated_end) => {
						next_end = updated_end;
						index += 1;
					}
					ByteClassification::Protected(_)
					| ByteClassification::AmbiguousDollarAfterNumber => break,
				}
			}
			Ok(LexStep {
				kind: LexemeKind::Code,
				start,
				end: index,
				next_code_start: start,
				next_code_end: next_end,
			})
		}
	}
}

/// Scans an entire audited template fragment in portable mode and returns whether it ends in SQL
/// code or inside a `--` line comment.
pub(crate) const fn scan_template_fragment(
	fragment: &[u8],
) -> Result<TemplateFragmentEnd, PgLexError> {
	let mut index = 0;
	let mut code_start = 0;
	let mut code_end = CodeEnd::Separator;
	let mut saw_backslash = false;
	let mut ended_in_line_comment = false;

	while index < fragment.len() {
		match step_lexeme(
			fragment,
			index,
			code_start,
			code_end,
			LexerInput::TemplateFragment,
			&mut saw_backslash,
		) {
			Ok(step) => {
				ended_in_line_comment = matches!(step.kind, LexemeKind::LineComment);
				index = step.end;
				code_start = step.next_code_start;
				code_end = step.next_code_end;
			}
			Err(error) => return Err(error),
		}
	}

	if ended_in_line_comment {
		Ok(TemplateFragmentEnd::LineComment)
	} else {
		Ok(TemplateFragmentEnd::SqlCode)
	}
}

#[derive(Clone, Copy)]
enum ProtectedKind {
	StringLiteral,
	UnicodeIdentifier,
	QuotedIdentifier,
	LineComment,
	BlockComment,
	DollarQuotedString { delimiter_end: usize },
}

#[derive(Clone, Copy)]
enum ByteClassification {
	Code(CodeEnd),
	Protected(ProtectedKind),
	AmbiguousDollarAfterNumber,
}

const fn byte_at(bytes: &[u8], index: usize) -> Option<u8> {
	if index < bytes.len() {
		Some(bytes[index])
	} else {
		None
	}
}

const fn classify_byte(
	bytes: &[u8],
	index: usize,
	code_end: CodeEnd,
	input: LexerInput,
) -> ByteClassification {
	match bytes[index] {
		b'\'' => ByteClassification::Protected(ProtectedKind::StringLiteral),
		b'U' | b'u'
			if !matches!(code_end, CodeEnd::Identifier | CodeEnd::NumberWithLetter)
				&& matches!(byte_at(bytes, index + 1), Some(b'&'))
				&& matches!(byte_at(bytes, index + 2), Some(b'"')) =>
		{
			ByteClassification::Protected(ProtectedKind::UnicodeIdentifier)
		}
		b'"' => ByteClassification::Protected(ProtectedKind::QuotedIdentifier),
		b'-' if matches!(byte_at(bytes, index + 1), Some(b'-')) => {
			ByteClassification::Protected(ProtectedKind::LineComment)
		}
		b'/' if matches!(byte_at(bytes, index + 1), Some(b'*')) => {
			ByteClassification::Protected(ProtectedKind::BlockComment)
		}
		b'$' => match code_end {
			CodeEnd::Identifier => ByteClassification::Code(CodeEnd::Identifier),
			CodeEnd::NumberWithLetter => {
				if matches!(input, LexerInput::TemplateFragment)
					|| dollar_quote_delimiter_end(bytes, index).is_some()
				{
					ByteClassification::AmbiguousDollarAfterNumber
				} else {
					ByteClassification::Code(CodeEnd::NumberWithLetter)
				}
			}
			CodeEnd::Separator | CodeEnd::Number => {
				match dollar_quote_delimiter_end(bytes, index) {
					Some(delimiter_end) => {
						ByteClassification::Protected(ProtectedKind::DollarQuotedString {
							delimiter_end,
						})
					}
					None => match byte_at(bytes, index + 1) {
						Some(b'0'..=b'9') => ByteClassification::Code(CodeEnd::Number),
						_ => ByteClassification::Code(CodeEnd::Separator),
					},
				}
			}
		},
		byte => ByteClassification::Code(code_end.after_non_dollar_byte(byte)),
	}
}

const fn protected_end(
	bytes: &[u8],
	code_start: usize,
	start: usize,
	kind: ProtectedKind,
	literal_mode: PgLiteralMode,
	saw_ordinary_string_backslash: &mut bool,
) -> Result<usize, PgLexError> {
	match kind {
		ProtectedKind::StringLiteral => string_literal_end(
			bytes,
			code_start,
			start,
			literal_mode,
			saw_ordinary_string_backslash,
		),
		ProtectedKind::UnicodeIdentifier => quoted_identifier_end(bytes, start + 2),
		ProtectedKind::QuotedIdentifier => quoted_identifier_end(bytes, start),
		ProtectedKind::LineComment => Ok(line_comment_end(bytes, start)),
		ProtectedKind::BlockComment => block_comment_end(bytes, start),
		ProtectedKind::DollarQuotedString { delimiter_end } => {
			dollar_quoted_string_end(bytes, start, delimiter_end)
		}
	}
}

const fn string_literal_end(
	bytes: &[u8],
	code_start: usize,
	start: usize,
	literal_mode: PgLiteralMode,
	saw_ordinary_string_backslash: &mut bool,
) -> Result<usize, PgLexError> {
	let prefix_len = start - code_start;
	let is_escape_string = prefix_len >= 1
		&& matches!(bytes[start - 1], b'E' | b'e')
		&& (prefix_len < 2 || !is_identifier_byte(bytes[start - 2]));
	let is_unicode_string = prefix_len >= 2
		&& matches!(bytes[start - 2], b'U' | b'u')
		&& bytes[start - 1] == b'&'
		&& (prefix_len < 3 || !is_identifier_byte(bytes[start - 3]));
	let is_bit_or_hex_string = prefix_len >= 1
		&& matches!(bytes[start - 1], b'B' | b'b' | b'X' | b'x')
		&& (prefix_len < 2 || !is_identifier_byte(bytes[start - 2]));
	let is_ordinary_string = !is_escape_string && !is_bit_or_hex_string && !is_unicode_string;
	let is_portable = matches!(literal_mode, PgLiteralMode::Portable);
	let backslash_escapes = match literal_mode {
		PgLiteralMode::Portable => is_escape_string,
		PgLiteralMode::Execution {
			ordinary_backslash_escapes,
		} => {
			// Bit, hex, and Unicode string literals do not use ordinary-string escape rules.
			is_escape_string || (is_ordinary_string && ordinary_backslash_escapes)
		}
	};
	let mut index = start + 1;

	while index < bytes.len() {
		match bytes[index] {
			b'\\'
				if is_portable
					&& is_escape_string
					&& matches!(byte_at(bytes, index + 1), Some(b'\'')) =>
			{
				return Err(PgLexError::EscapeStringBackslashQuote);
			}
			b'\\' => {
				if is_ordinary_string {
					*saw_ordinary_string_backslash = true;
				}
				if backslash_escapes {
					index = if index + 2 < bytes.len() {
						index + 2
					} else {
						bytes.len()
					};
				} else if is_portable && is_ordinary_string {
					return Err(PgLexError::OrdinaryStringBackslash);
				} else {
					index += 1;
				}
			}
			b'\'' if !is_bit_or_hex_string && matches!(byte_at(bytes, index + 1), Some(b'\'')) => {
				index += 2;
			}
			b'\'' => {
				if let Some(continued) = continued_string_start(bytes, index + 1) {
					index = continued + 1;
				} else {
					return Ok(index + 1);
				}
			}
			_ => index += 1,
		}
	}

	Err(PgLexError::UnterminatedStringLiteral)
}

/// PostgreSQL continues a string across whitespace containing a newline, preserving its
/// original escape mode. Line comments are whitespace here; block comments are not.
const fn continued_string_start(bytes: &[u8], mut index: usize) -> Option<usize> {
	enum Continuation {
		SameLine,
		AfterNewline,
	}
	let mut continuation = Continuation::SameLine;
	loop {
		match byte_at(bytes, index) {
			Some(b'\n' | b'\r') => {
				continuation = Continuation::AfterNewline;
				index += 1;
			}
			Some(byte) if is_pg_ascii_whitespace(byte) => index += 1,
			Some(b'-') if matches!(byte_at(bytes, index + 1), Some(b'-')) => {
				index = line_comment_end(bytes, index);
			}
			Some(b'\'') if matches!(continuation, Continuation::AfterNewline) => {
				return Some(index);
			}
			_ => return None,
		}
	}
}

const fn quoted_identifier_end(bytes: &[u8], start: usize) -> Result<usize, PgLexError> {
	let mut index = start + 1;
	while index < bytes.len() {
		match bytes[index] {
			b'"' if matches!(byte_at(bytes, index + 1), Some(b'"')) => index += 2,
			b'"' => return Ok(index + 1),
			_ => index += 1,
		}
	}
	Err(PgLexError::UnterminatedQuotedIdentifier)
}

const fn line_comment_end(bytes: &[u8], start: usize) -> usize {
	let mut index = start + 2;
	while index < bytes.len() && !matches!(bytes[index], b'\n' | b'\r') {
		index += 1;
	}
	index
}

const fn block_comment_end(bytes: &[u8], start: usize) -> Result<usize, PgLexError> {
	let mut index = start + 2;
	let mut depth = 1_usize;
	while depth > 0 {
		if matches!(byte_at(bytes, index), Some(b'/'))
			&& matches!(byte_at(bytes, index + 1), Some(b'*'))
		{
			// Each increment consumes two bytes. A slice contains at most
			// `isize::MAX` bytes, so `depth` cannot overflow `usize`.
			depth += 1;
			index += 2;
		} else if matches!(byte_at(bytes, index), Some(b'*'))
			&& matches!(byte_at(bytes, index + 1), Some(b'/'))
		{
			depth -= 1;
			index += 2;
		} else if index < bytes.len() {
			index += 1;
		} else {
			return Err(PgLexError::UnterminatedBlockComment);
		}
	}
	Ok(index)
}

const fn dollar_quoted_string_end(
	bytes: &[u8],
	start: usize,
	delimiter_end: usize,
) -> Result<usize, PgLexError> {
	let delimiter_len = delimiter_end - start;
	let mut pos = delimiter_end;
	while pos + delimiter_len <= bytes.len() {
		let mut matched = true;
		let mut offset = 0;
		while offset < delimiter_len {
			if bytes[pos + offset] != bytes[start + offset] {
				matched = false;
				break;
			}
			offset += 1;
		}
		if matched {
			return Ok(pos + delimiter_len);
		}
		pos += 1;
	}
	Err(PgLexError::UnterminatedDollarQuotedString)
}

const fn dollar_quote_delimiter_end(bytes: &[u8], start: usize) -> Option<usize> {
	debug_assert!(start < bytes.len() && bytes[start] == b'$');

	let mut index = start + 1;
	match byte_at(bytes, index) {
		Some(b'$') => return Some(index + 1),
		Some(byte) if is_identifier_start_byte(byte) => index += 1,
		_ => return None,
	}

	while let Some(byte) = byte_at(bytes, index) {
		match byte {
			b'$' => return Some(index + 1),
			byte if is_identifier_byte(byte) => index += 1,
			_ => return None,
		}
	}
	None
}

/// Returns whether PostgreSQL lexes `byte` as a continuation byte of an unquoted SQL identifier.
pub const fn is_identifier_byte(byte: u8) -> bool {
	byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || byte >= 0x80
}

/// Returns whether PostgreSQL lexes `byte` as the first byte of an unquoted SQL identifier.
pub const fn is_identifier_start_byte(byte: u8) -> bool {
	byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80
}

/// Returns whether PostgreSQL 14 through 18 lex `byte` as ASCII whitespace in SQL code,
/// including vertical tab (`0x0b`), which PostgreSQL 16 through 18 treat as whitespace.
pub const fn is_pg_ascii_whitespace(byte: u8) -> bool {
	matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}
