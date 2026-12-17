//! Application SQL must not start or end a PostgreSQL transaction: a transaction handle owns
//! its transaction, and a pool must not keep a transaction open on a connection that it reuses.
//! This checks statement boundaries and lifetime-control heads, not business SQL validity.

use super::sql_lexer::{
	PgLexError, PgLexeme, PgLexer, PgLiteralMode, is_identifier_byte, is_pg_ascii_whitespace,
};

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

/// A batch containing application work remains interruptible even if
/// some statements also control savepoints.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Batch {
	Savepoints,
	Work,
}
type Layout = (LockEffect, Vec<std::ops::Range<usize>>, Batch);

/// Checks the exact materialized SQL before any part of its request is sent.
/// An impossible literal interpretation cannot execute the batch, so it does not invalidate
/// another valid interpretation. A possible lifetime transition or version-dependent lexing
/// ambiguity always rejects the request.
///
/// The second scan under `standard_conforming_strings = off` runs only when the first scan
/// observed a backslash inside an ordinary single-quoted string literal, because all other
/// tokens lex identically under both interpretations.
pub(super) fn inspect(sql: &str) -> Result<Layout, TransactionSqlError> {
	let (standard, saw_ordinary_string_backslash) = check_interpretation(sql, false);
	match standard {
		Err(InterpretationError::Terminal(error)) => Err(error),
		Ok(effect) if !saw_ordinary_string_backslash => Ok(effect),
		Err(InterpretationError::SyntaxImpossible) if !saw_ordinary_string_backslash => {
			Err(TransactionSqlError::UnresolvedBoundary)
		}
		standard => {
			let (escaped, _) = check_interpretation(sql, true);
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
) -> (Result<Layout, InterpretationError>, bool) {
	let mut boundary = StatementBoundary::new();
	let mut ranges = Vec::new();
	let mut begin = 0;
	let mut lexer = PgLexer::new(
		sql,
		PgLiteralMode::Execution {
			ordinary_backslash_escapes,
		},
	);
	for lexeme in &mut lexer {
		let result = match lexeme {
			Ok(PgLexeme::Protected(text)) if text.starts_with("--") || text.starts_with("/*") => {
				Ok(())
			}
			Ok(PgLexeme::Protected(_)) => boundary
				.accept_other_token()
				.map_err(InterpretationError::Terminal),
			Ok(PgLexeme::Code(code)) => {
				let mut index = 0;
				let bytes = code.as_bytes();
				let mut code_result = Ok(());
				while index < bytes.len() {
					let start = index;
					let byte = bytes[index];
					index += 1;
					if is_identifier_byte(byte) {
						while index < bytes.len() && is_identifier_byte(bytes[index]) {
							index += 1;
						}
						if let Err(error) = boundary.accept_word(&code[start..index]) {
							code_result = Err(InterpretationError::Terminal(error));
							break;
						}
					} else if !is_pg_ascii_whitespace(byte) {
						if byte == b';' && boundary.parentheses == 0 && boundary.atomic_bodies == 0
						{
							let end = code.as_ptr() as usize - sql.as_ptr() as usize + start;
							if !matches!(boundary.head, StatementHead::Empty) {
								ranges.push(begin..end);
							}
							begin = end + 1;
						}
						let Err(error) = boundary.accept_symbol(byte) else {
							continue;
						};
						code_result = Err(match error {
							TransactionSqlError::UnresolvedBoundary => {
								InterpretationError::SyntaxImpossible
							}
							other => InterpretationError::Terminal(other),
						});
						break;
					}
				}
				code_result
			}
			Err(PgLexError::AmbiguousDollarAfterNumber) => Err(InterpretationError::Terminal(
				TransactionSqlError::UnresolvedBoundary,
			)),
			Err(_) => Err(InterpretationError::SyntaxImpossible),
		};
		if let Err(error) = result {
			return (Err(error), lexer.saw_ordinary_string_backslash());
		}
	}
	if begin != 0 && !matches!(boundary.head, StatementHead::Empty) {
		ranges.push(begin..sql.len());
	}
	let result = boundary
		.finish_statement()
		.map_err(InterpretationError::Terminal)
		.and(
			if boundary.atomic_bodies != 0 || boundary.parentheses != 0 {
				Err(InterpretationError::SyntaxImpossible)
			} else {
				Ok(())
			},
		);
	(
		result.and(match boundary.batch {
			Some(batch) => Ok((boundary.effect, ranges, batch)),
			None => Err(InterpretationError::Terminal(TransactionSqlError::Empty)),
		}),
		lexer.saw_ordinary_string_backslash(),
	)
}

#[derive(Clone, Copy)]
enum StatementHead {
	Empty,
	Start,
	Prepare,
	Rollback,
	RollbackNoise,
	Create,
	CreateOr,
	CreateOrReplace,
	RoutineDef,
	RoutineBegin,
	Other,
}

struct StatementBoundary {
	batch: Option<Batch>,
	effect: LockEffect,
	head: StatementHead,
	parentheses: usize,
	atomic_bodies: usize,
}

impl StatementBoundary {
	fn new() -> Self {
		Self {
			batch: None,
			effect: LockEffect::Preserved,
			head: StatementHead::Empty,
			parentheses: 0,
			atomic_bodies: 0,
		}
	}

	fn accept_word(&mut self, word: &str) -> Result<(), TransactionSqlError> {
		// A routine body ends only where another statement could begin. CASE-expression
		// endings and CASE/END result labels occur within their statement, so they cannot
		// close this body or hide a following top-level lifetime-control statement.
		if self.atomic_bodies != 0
			&& matches!(self.head, StatementHead::Empty)
			&& self.parentheses == 0
			&& word.eq_ignore_ascii_case("END")
		{
			self.atomic_bodies -= 1;
			self.head = StatementHead::Other;
			return Ok(());
		}
		self.head = match self.head {
			StatementHead::Empty => {
				if ["SAVEPOINT", "RELEASE", "ROLLBACK"]
					.iter()
					.any(|name| word.eq_ignore_ascii_case(name))
				{
					self.batch.get_or_insert(Batch::Savepoints);
				} else {
					self.batch = Some(Batch::Work);
				}
				if word.eq_ignore_ascii_case("CREATE") {
					StatementHead::Create
				} else if self.atomic_bodies == 0 {
					if ["BEGIN", "COMMIT", "END", "ABORT"]
						.iter()
						.any(|keyword| word.eq_ignore_ascii_case(keyword))
					{
						return Err(TransactionSqlError::LifetimeControl);
					}
					if word.eq_ignore_ascii_case("EXECUTE") {
						return Err(TransactionSqlError::PreparedExecution);
					}
					if word.eq_ignore_ascii_case("START") {
						StatementHead::Start
					} else if word.eq_ignore_ascii_case("PREPARE") {
						StatementHead::Prepare
					} else if word.eq_ignore_ascii_case("ROLLBACK") {
						// The only allowed form rolls back to a savepoint. It can release
						// locks even if subsequent statements in this batch succeed.
						self.effect = LockEffect::MayRelease;
						StatementHead::Rollback
					} else {
						StatementHead::Other
					}
				} else {
					StatementHead::Other
				}
			}
			StatementHead::Start | StatementHead::Prepare => {
				if word.eq_ignore_ascii_case("TRANSACTION") {
					return Err(TransactionSqlError::LifetimeControl);
				}
				StatementHead::Other
			}
			StatementHead::Rollback => {
				if word.eq_ignore_ascii_case("TO") {
					StatementHead::Other
				} else if word.eq_ignore_ascii_case("WORK")
					|| word.eq_ignore_ascii_case("TRANSACTION")
				{
					StatementHead::RollbackNoise
				} else {
					return Err(TransactionSqlError::LifetimeControl);
				}
			}
			StatementHead::RollbackNoise => {
				if !word.eq_ignore_ascii_case("TO") {
					return Err(TransactionSqlError::LifetimeControl);
				}
				StatementHead::Other
			}
			StatementHead::Create => {
				if word.eq_ignore_ascii_case("OR") {
					StatementHead::CreateOr
				} else {
					routine_def_head(word)
				}
			}
			StatementHead::CreateOr => {
				if word.eq_ignore_ascii_case("REPLACE") {
					StatementHead::CreateOrReplace
				} else {
					StatementHead::Other
				}
			}
			StatementHead::CreateOrReplace => routine_def_head(word),
			StatementHead::RoutineDef | StatementHead::RoutineBegin => {
				if self.parentheses == 0
					&& matches!(self.head, StatementHead::RoutineBegin)
					&& word.eq_ignore_ascii_case("ATOMIC")
				{
					self.atomic_bodies += 1;
					StatementHead::Empty
				} else if self.parentheses == 0 && word.eq_ignore_ascii_case("BEGIN") {
					StatementHead::RoutineBegin
				} else {
					StatementHead::RoutineDef
				}
			}
			StatementHead::Other => StatementHead::Other,
		};
		Ok(())
	}

	fn accept_other_token(&mut self) -> Result<(), TransactionSqlError> {
		if matches!(self.head, StatementHead::Empty) {
			self.batch = Some(Batch::Work);
		}
		self.finish_statement()?;
		self.head = match self.head {
			StatementHead::RoutineDef | StatementHead::RoutineBegin => StatementHead::RoutineDef,
			_ => StatementHead::Other,
		};
		Ok(())
	}

	fn accept_symbol(&mut self, symbol: u8) -> Result<(), TransactionSqlError> {
		match symbol {
			b';' if self.parentheses == 0 => {
				self.finish_statement()?;
				self.head = StatementHead::Empty;
			}
			b'(' => {
				self.parentheses += 1;
				self.accept_other_token()?;
			}
			b')' => {
				self.parentheses = self
					.parentheses
					.checked_sub(1)
					.ok_or(TransactionSqlError::UnresolvedBoundary)?;
				self.accept_other_token()?;
			}
			_ => {
				self.accept_other_token()?;
			}
		}
		Ok(())
	}

	fn finish_statement(&self) -> Result<(), TransactionSqlError> {
		if matches!(
			self.head,
			StatementHead::Rollback | StatementHead::RollbackNoise
		) {
			return Err(TransactionSqlError::LifetimeControl);
		}
		Ok(())
	}
}

fn routine_def_head(word: &str) -> StatementHead {
	if word.eq_ignore_ascii_case("FUNCTION") || word.eq_ignore_ascii_case("PROCEDURE") {
		StatementHead::RoutineDef
	} else {
		StatementHead::Other
	}
}
