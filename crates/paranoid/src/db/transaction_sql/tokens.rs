//! Isolate executable statements. PostgreSQL parses their syntax. A policy
//! check cannot change the split or consume tokens that a different check needs.

use super::{InterpretationError, TransactionSqlError};
use std::borrow::Cow;

pub(super) enum Token<'sql> {
	Word(&'sql str),
	Quoted(Cow<'sql, str>),
	Literal(&'sql str),
	Parameter,
	Symbol(u8),
}

impl Token<'_> {
	pub(super) fn keyword(&self, keyword: &str) -> bool {
		matches!(self, Self::Word(word) if word.eq_ignore_ascii_case(keyword))
	}

	pub(super) fn name(&self) -> Option<&str> {
		match self {
			Self::Word(word) => Some(word),
			Self::Quoted(name) => Some(name),
			_ => None,
		}
	}

	pub(super) fn identifier(&self, name: &str) -> bool {
		self.keyword(name) || matches!(self, Self::Quoted(quoted) if quoted == name)
	}
}

// A keyword can directly follow a number on PostgreSQL 14. In particular,
// the exponent in 1e2into belongs to the number, and INTO starts a new token.
pub(super) fn decimal_end(bytes: &[u8], start: usize) -> usize {
	let digits = |mut index: usize| {
		while matches!(bytes.get(index), Some(b'0'..=b'9' | b'_')) {
			index += 1;
		}
		index
	};
	let mut end = digits(start + 1);
	if bytes.get(end) == Some(&b'.') {
		end = digits(end + 1);
	}
	if matches!(bytes.get(end), Some(b'e' | b'E')) {
		let exponent = end
			+ if matches!(bytes.get(end + 1), Some(b'+' | b'-')) {
				2
			} else {
				1
			};
		if bytes.get(exponent).is_some_and(u8::is_ascii_digit) {
			end = digits(exponent);
		}
	}
	// PostgreSQL permits adjacent aliases only on versions without numeric
	// separators. In 1_000into the alias therefore starts at the underscore.
	if bytes
		.get(end)
		.is_some_and(|&byte| super::is_identifier_start_byte(byte))
		&& let Some(offset) = bytes[start..end].iter().position(|&byte| byte == b'_')
	{
		return start + offset;
	}
	end
}

pub(super) fn starts_with(tokens: &[Token<'_>], keywords: &[&str]) -> bool {
	tokens.len() >= keywords.len()
		&& tokens
			.iter()
			.zip(keywords)
			.all(|(token, keyword)| token.keyword(keyword))
}

// A Unicode identifier can have an explicit UESCAPE clause after comments.
#[derive(Default)]
enum PendingIdentifier<'sql> {
	#[default]
	None,
	Name(&'sql str),
	Escape(&'sql str),
}

#[derive(Default)]
pub(super) struct StatementTokens<'sql> {
	tokens: Vec<Token<'sql>>,
	identifier: PendingIdentifier<'sql>,
	parentheses: usize,
	routine_depth: usize,
	statement_start: usize,
}

impl<'sql> StatementTokens<'sql> {
	pub(super) fn at_boundary(&self) -> bool {
		self.parentheses == 0 && self.routine_depth == 0
	}

	pub(super) fn protected(&mut self, text: &'sql str) -> Result<(), InterpretationError> {
		if matches!(text.as_bytes(), [b'U' | b'u', b'&', b'"', ..]) {
			self.flush_identifier()?;
			self.identifier = PendingIdentifier::Name(&text[3..text.len() - 1]);
			return Ok(());
		}
		self.push(if text.starts_with('"') {
			Token::Quoted(Cow::Borrowed(&text[1..text.len() - 1]))
		} else {
			Token::Literal(text)
		})
	}

	fn flush_identifier(&mut self) -> Result<(), InterpretationError> {
		match std::mem::take(&mut self.identifier) {
			PendingIdentifier::None => Ok(()),
			PendingIdentifier::Escape(_) => Err(InterpretationError::Terminal(
				TransactionSqlError::UnresolvedBoundary,
			)),
			PendingIdentifier::Name(name) => self.decoded(name, '\\'),
		}
	}

	fn decoded(&mut self, name: &str, escape: char) -> Result<(), InterpretationError> {
		let name = decode_name(name, escape).map_err(InterpretationError::Terminal)?;
		self.tokens.push(Token::Quoted(Cow::Owned(name)));
		Ok(())
	}

	pub(super) fn push(&mut self, token: Token<'sql>) -> Result<(), InterpretationError> {
		match self.identifier {
			PendingIdentifier::Name(name) if token.keyword("UESCAPE") => {
				self.identifier = PendingIdentifier::Escape(name);
				return Ok(());
			}
			PendingIdentifier::Escape(name) => {
				let Token::Literal(text) = token else {
					return Err(InterpretationError::Terminal(
						TransactionSqlError::UnresolvedBoundary,
					));
				};
				let [b'\'', escape, b'\''] = *text.as_bytes() else {
					return Err(InterpretationError::Terminal(
						TransactionSqlError::UnresolvedBoundary,
					));
				};
				self.identifier = PendingIdentifier::None;
				return self.decoded(name, char::from(escape));
			}
			_ => self.flush_identifier()?,
		}
		match token {
			Token::Symbol(b'(') => self.parentheses += 1,
			Token::Symbol(b')') => {
				self.parentheses = self
					.parentheses
					.checked_sub(1)
					.ok_or(InterpretationError::SyntaxImpossible)?
			}
			_ if self.parentheses == 0 => {
				let statement = &self.tokens[self.statement_start..];
				// END closes a routine only at the beginning of a body statement.
				// This also covers an empty body and excludes CASE expressions.
				if token.keyword("END") && self.routine_depth > 0 && statement.is_empty() {
					self.routine_depth -= 1;
				} else if matches!(token, Token::Symbol(b';')) {
					self.statement_start = self.tokens.len() + 1;
				} else if token.keyword("ATOMIC")
					&& statement
						.last()
						.is_some_and(|previous| previous.keyword("BEGIN"))
					&& declares_routine(statement)
				{
					self.routine_depth += 1;
					self.statement_start = self.tokens.len() + 1;
				}
			}
			_ => {}
		}
		self.tokens.push(token);
		Ok(())
	}

	pub(super) fn finish(&mut self) -> Result<&[Token<'sql>], InterpretationError> {
		self.flush_identifier()?;
		if !self.at_boundary() {
			return Err(InterpretationError::SyntaxImpossible);
		}
		Ok(&self.tokens)
	}

	pub(super) fn clear(&mut self) {
		self.tokens.clear();
		self.statement_start = 0;
	}
}

fn declares_routine(tokens: &[Token<'_>]) -> bool {
	let prefix = if starts_with(tokens, &["CREATE", "OR", "REPLACE"]) {
		3
	} else if starts_with(tokens, &["CREATE"]) {
		1
	} else {
		return false;
	};
	tokens
		.get(prefix)
		.is_some_and(|kind| kind.keyword("FUNCTION") || kind.keyword("PROCEDURE"))
}

fn decode_name(text: &str, escape: char) -> Result<String, TransactionSqlError> {
	let mut name = String::with_capacity(text.len());
	let mut chars = text.chars().peekable();
	while let Some(character) = chars.next() {
		if character != escape || chars.next_if_eq(&escape).is_some() {
			name.push(character);
			continue;
		}
		let digits = if chars.next_if_eq(&'+').is_some() {
			6
		} else {
			4
		};
		let mut value = 0;
		for _ in 0..digits {
			let digit = chars
				.next()
				.and_then(|c| c.to_digit(16))
				.ok_or(TransactionSqlError::UnresolvedBoundary)?;
			value = value * 16 + digit;
		}
		name.push(char::from_u32(value).unwrap_or(char::REPLACEMENT_CHARACTER));
	}
	Ok(name)
}
