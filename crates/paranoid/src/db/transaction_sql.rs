//! Application SQL must not start or end a PostgreSQL transaction. A transaction handle owns
//! its transaction, and a pool must not keep a transaction open on a connection that it reuses.
//! Pooled statements must also leave the next operation's session state intact.
//! Applications must supply trusted SQL and trust the functions and triggers that it invokes.

use super::sql_lexer::{
	PgLexError, PgLexeme, PgLexer, PgLiteralMode, is_identifier_byte, is_identifier_start_byte,
	is_pg_ascii_whitespace,
};
mod policy;
mod tokens;
use tokens::{StatementTokens, Token};

/// These errors contain no SQL text, bound values, or database credentials.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(super) enum TransactionSqlError {
	#[error("application SQL must contain at least one statement")]
	Empty,
	#[error(
		"application SQL cannot start or end a transaction; use the lifecycle methods of a Paranoid transaction"
	)]
	LifetimeControl,
	/// `EXECUTE` runs a prepared statement without exposing its text to this check, and a statement
	/// prepared on the connection outside the transaction can end the transaction.
	#[error("application SQL cannot run a prepared statement with EXECUTE")]
	PreparedExecution,
	#[error("pooled SQL cannot change session state or transaction controls")]
	SessionControl,
	#[error(
		"pooled SQL reserves session function names before '('; qualify application objects with their own schema or use a different alias"
	)]
	ReservedSessionFunction,
	#[error("pooled SQL must specify a schema when creating a persistent object")]
	ImplicitCreationSchema,
	#[error("SQL transaction-lifetime boundaries could not be established")]
	UnresolvedBoundary,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LockEffect {
	Preserved,
	MayRelease,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InterpretationError {
	/// A prohibited statement or version-dependent lexing ambiguity (`AmbiguousDollarAfterNumber`)
	/// that can execute on a supported PostgreSQL server version and must fail closed immediately.
	Terminal(TransactionSqlError),
	/// Syntax that cannot execute under this `standard_conforming_strings` mode (unterminated
	/// literals/comments or unbalanced parentheses/routine bodies).
	SyntaxImpossible,
}

/// Mixed work remains interruptible but still needs permission to control
/// savepoints. Determine both properties before sending any statement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Batch {
	Savepoints,
	Work,
	Mixed,
}
type Layout = (LockEffect, Vec<std::ops::Range<usize>>, Batch);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SqlScope {
	Dedicated,
	Pooled,
	Managed,
}

pub(super) fn inspect(sql: &str) -> Result<Layout, TransactionSqlError> {
	inspect_for(sql, SqlScope::Dedicated)
}

/// Checks the exact materialized SQL before any part of its request is sent.
/// An impossible literal interpretation cannot execute the batch, so it does not invalidate
/// another valid interpretation. A possible lifetime transition or version-dependent lexing
/// ambiguity always rejects the request.
///
/// The second scan under `standard_conforming_strings = off` runs only when the first scan
/// observed a backslash inside an ordinary single-quoted string literal, because all other
/// tokens lex identically under both interpretations.
pub(super) fn inspect_for(sql: &str, scope: SqlScope) -> Result<Layout, TransactionSqlError> {
	let (standard, saw_ordinary_string_backslash) = check_interpretation(sql, false, scope);
	match standard {
		Err(InterpretationError::Terminal(error)) => Err(error),
		Ok(effect) if !saw_ordinary_string_backslash => Ok(effect),
		Err(InterpretationError::SyntaxImpossible) if !saw_ordinary_string_backslash => {
			Err(TransactionSqlError::UnresolvedBoundary)
		}
		standard => {
			let (escaped, _) = check_interpretation(sql, true, scope);
			match (standard, escaped) {
				(_, Err(InterpretationError::Terminal(error))) => Err(error),
				(Ok((_, ref left, kind)), Ok((_, ref right, other)))
					if left != right || kind != other =>
				{
					Err(TransactionSqlError::UnresolvedBoundary)
				}
				(Ok((LockEffect::MayRelease, ranges, kind)), _)
				| (_, Ok((LockEffect::MayRelease, ranges, kind))) => Ok((LockEffect::MayRelease, ranges, kind)),
				(Ok(layout), _) | (_, Ok(layout)) => Ok(layout),
				(Err(_), Err(_)) => Err(TransactionSqlError::UnresolvedBoundary),
			}
		}
	}
}

fn check_interpretation(
	sql: &str,
	ordinary_backslash_escapes: bool,
	scope: SqlScope,
) -> (Result<Layout, InterpretationError>, bool) {
	let mut lexer = PgLexer::new(
		sql,
		PgLiteralMode::Execution {
			ordinary_backslash_escapes,
		},
	);
	let result = inspect_batch(&mut lexer, sql, scope);
	(result, lexer.saw_ordinary_string_backslash())
}

fn inspect_batch<'sql>(
	lexer: &mut PgLexer<'sql>,
	sql: &'sql str,
	scope: SqlScope,
) -> Result<Layout, InterpretationError> {
	let mut statement = StatementTokens::default();
	let mut ranges = Vec::new();
	let mut start = 0;
	let mut batch = None;
	let mut effect = LockEffect::Preserved;
	let mut finish = |statement: &mut StatementTokens<'_>, end| {
		let tokens = statement.finish()?;
		if !tokens.is_empty() {
			let (kind, locks) =
				policy::inspect_statement(tokens, scope).map_err(InterpretationError::Terminal)?;
			if locks == LockEffect::MayRelease {
				effect = locks;
			}
			batch = Some(match batch {
				Some(previous) if previous != kind => Batch::Mixed,
				_ => kind,
			});
			if start != 0 || end != sql.len() {
				ranges.push(start..end);
			}
			statement.clear();
		}
		start = end + 1;
		Ok::<_, InterpretationError>(())
	};
	for lexeme in lexer {
		match lexeme {
			Ok(PgLexeme::Protected(text)) if text.starts_with("--") || text.starts_with("/*") => {}
			Ok(PgLexeme::Protected(text)) => statement.protected(text)?,
			Ok(PgLexeme::Code(code)) => {
				let mut index = 0;
				let bytes = code.as_bytes();
				while index < bytes.len() {
					let begin = index;
					let byte = bytes[index];
					index += 1;
					if is_identifier_start_byte(byte) {
						while index < bytes.len() && is_identifier_byte(bytes[index]) {
							index += 1;
						}
						statement.push(Token::Word(&code[begin..index]))?;
					} else if byte == b'$' && bytes.get(index).is_some_and(u8::is_ascii_digit) {
						// A dot after $n starts field access, even without whitespace.
						while bytes.get(index).is_some_and(u8::is_ascii_digit) {
							index += 1;
						}
						statement.push(Token::Parameter)?;
					} else if byte.is_ascii_digit() {
						index = tokens::decimal_end(bytes, begin);
						statement.push(Token::Literal(&code[begin..index]))?;
					} else if byte == b';' && statement.at_boundary() {
						let end = code.as_ptr() as usize - sql.as_ptr() as usize + begin;
						finish(&mut statement, end)?;
					} else if !is_pg_ascii_whitespace(byte) {
						statement.push(Token::Symbol(byte))?;
					}
				}
			}
			Err(PgLexError::AmbiguousDollarAfterNumber) => {
				return Err(InterpretationError::Terminal(
					TransactionSqlError::UnresolvedBoundary,
				));
			}
			Err(_) => return Err(InterpretationError::SyntaxImpossible),
		}
	}
	finish(&mut statement, sql.len())?;
	Ok((
		effect,
		ranges,
		batch.ok_or(InterpretationError::Terminal(TransactionSqlError::Empty))?,
	))
}
