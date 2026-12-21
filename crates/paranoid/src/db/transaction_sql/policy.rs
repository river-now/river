//! Check the PostgreSQL commands that control a connection. Each check sees
//! the complete token slice, including quoted identifiers and nested queries.
//! The caller supplies trusted routines, triggers and application SQL. Only
//! PostgreSQL resolves names and executes code inside a database object.

use super::tokens::{Token, starts_with};
use super::{Batch, LockEffect, SqlScope, TransactionSqlError};
use crate::contract::constants::{
	PG_CATALOG_SCHEMA, PG_CLIENT_CONNECTION_CHECK_INTERVAL, PG_SEED, PG_SESSION_FUNCTIONS,
	PG_SYNCHRONOUS_COMMIT, PG_TEMP_SCHEMA, PG_TRANSACTION_READ_ONLY,
};
use TransactionSqlError::{
	ImplicitCreationSchema, LifetimeControl, PreparedExecution, ReservedSessionFunction,
	SessionControl,
};

fn begins(tokens: &[Token<'_>], alternatives: &[&str]) -> bool {
	tokens
		.first()
		.is_some_and(|first| alternatives.iter().any(|name| first.keyword(name)))
}

fn after_group<'a, 'sql>(tokens: &'a [Token<'sql>]) -> &'a [Token<'sql>] {
	let mut depth = 0;
	for (index, token) in tokens.iter().enumerate() {
		match token {
			Token::Symbol(b'(') => depth += 1,
			Token::Symbol(b')') => {
				depth -= 1;
				if depth == 0 {
					return &tokens[index + 1..];
				}
			}
			_ => {}
		}
	}
	&[]
}

fn explained_statement<'a, 'sql>(tokens: &'a [Token<'sql>]) -> &'a [Token<'sql>] {
	if !begins(tokens, &["EXPLAIN"]) {
		return tokens;
	}
	let mut rest = &tokens[1..];
	if matches!(rest.first(), Some(Token::Symbol(b'('))) {
		return after_group(rest);
	}
	if begins(rest, &["ANALYZE", "ANALYSE"]) {
		rest = &rest[1..];
	}
	if begins(rest, &["VERBOSE"]) {
		&rest[1..]
	} else {
		rest
	}
}

pub(super) fn inspect_statement(
	tokens: &[Token<'_>],
	scope: SqlScope,
) -> Result<(Batch, LockEffect), TransactionSqlError> {
	if begins(tokens, &["BEGIN", "COMMIT", "END", "ABORT"])
		|| starts_with(tokens, &["START", "TRANSACTION"])
		|| starts_with(tokens, &["PREPARE", "TRANSACTION"])
	{
		return Err(LifetimeControl);
	}
	if begins(tokens, &["ROLLBACK"]) {
		let rest = if begins(&tokens[1..], &["WORK", "TRANSACTION"]) {
			&tokens[2..]
		} else {
			&tokens[1..]
		};
		return if begins(rest, &["TO"]) {
			Ok((Batch::Savepoints, LockEffect::MayRelease))
		} else {
			Err(LifetimeControl)
		};
	}
	if begins(tokens, &["SAVEPOINT", "RELEASE"]) {
		return Ok((Batch::Savepoints, LockEffect::Preserved));
	}
	let command = explained_statement(tokens);
	if begins(command, &["EXECUTE"]) {
		return Err(PreparedExecution);
	}
	if begins(command, &["CREATE"]) {
		check_creation(&command[1..], scope)?;
	}
	if scope != SqlScope::Dedicated {
		check_session(tokens, scope)?;
	}
	Ok((Batch::Work, LockEffect::Preserved))
}

fn check_session(tokens: &[Token<'_>], scope: SqlScope) -> Result<(), TransactionSqlError> {
	if begins(
		tokens,
		&[
			"RESET",
			"DISCARD",
			"DEALLOCATE",
			"LISTEN",
			"UNLISTEN",
			"NOTIFY",
			"DO",
			"LOAD",
			"PREPARE",
		],
	) {
		return Err(SessionControl);
	}
	if begins(tokens, &["SET"]) {
		return check_setting(&tokens[1..], scope);
	}
	if starts_with(tokens, &["IMPORT", "FOREIGN", "SCHEMA"]) {
		// IMPORT creates local relations in the schema after INTO.
		// The schema and relation names before FROM SERVER refer to remote objects.
		let schema = tokens
			.windows(2)
			.find(|pair| pair[0].keyword("INTO"))
			.ok_or(ImplicitCreationSchema)?;
		require_persistent_schema(&schema[1])?;
	}
	if begins(tokens, &["DECLARE"])
		&& tokens
			.windows(2)
			.take_while(|pair| !pair[0].keyword("FOR"))
			.any(|pair| starts_with(pair, &["WITH", "HOLD"]))
	{
		return Err(SessionControl);
	}
	// The outer SELECT stays active across expressions and nested queries.
	// A SELECT inside a CTE ends before the enclosing INSERT or MERGE.
	let mut depth = 0;
	let mut select_depth = None;
	for (index, pair) in tokens.windows(2).enumerate() {
		if matches!(pair[1], Token::Symbol(b'('))
			&& PG_SESSION_FUNCTIONS
				.iter()
				.any(|name| pair[0].identifier(name))
			&& !matches!(&tokens[..index], [.., schema, Token::Symbol(b'.')] if !schema.identifier(PG_CATALOG_SCHEMA))
		{
			return Err(ReservedSessionFunction);
		}
		match pair[0] {
			Token::Symbol(b'(') => depth += 1,
			Token::Symbol(b')') => {
				depth -= 1;
				if select_depth.is_some_and(|start| start > depth) {
					select_depth = None;
				}
			}
			Token::Symbol(b';') => select_depth = None,
			_ if pair[0].keyword("SELECT") && select_depth.is_none() => select_depth = Some(depth),
			_ => {}
		}
		if select_depth != Some(depth) || !pair[0].keyword("INTO") {
			continue;
		}
		if column_label(&tokens[..index]) {
			continue;
		}
		let target = &tokens[index + 1..];
		let (temporary, target) = persistence(target);
		let target = if begins(target, &["TABLE"]) {
			&target[1..]
		} else {
			target
		};
		if temporary {
			return Err(SessionControl);
		}
		require_persistent_target(target)?;
	}
	Ok(())
}

fn column_label(mut prefix: &[Token<'_>]) -> bool {
	// Both fields and aliases may be named AS. Each AS after the
	// expression alternates between introducing a label and being one.
	let mut alias = false;
	while let Some((last, rest)) = prefix.split_last() {
		if !last.keyword("AS") {
			break;
		}
		alias = !alias;
		prefix = rest;
	}
	let field = matches!(
		prefix,
		[
			..,
			Token::Word(_) | Token::Quoted(_) | Token::Parameter | Token::Symbol(b')' | b']'),
			Token::Symbol(b'.')
		]
	);
	alias != field
}

fn check_setting(tokens: &[Token<'_>], scope: SqlScope) -> Result<(), TransactionSqlError> {
	if scope == SqlScope::Managed {
		return Err(SessionControl);
	}
	if begins(tokens, &["CONSTRAINTS"]) {
		return Ok(());
	}
	if starts_with(tokens, &["TRANSACTION", "ISOLATION"])
		&& !tokens
			.iter()
			.any(|token| token.keyword("WRITE") || token.keyword("ONLY"))
	{
		return Ok(());
	}
	let [local, setting, ..] = tokens else {
		return Err(SessionControl);
	};
	if !local.keyword("LOCAL")
		|| setting.keyword("TRANSACTION")
		|| setting.name().is_none_or(reserved_setting)
	{
		return Err(SessionControl);
	}
	Ok(())
}

// PostgreSQL uses the same persistence modifiers for CREATE and SELECT INTO.
fn persistence<'a, 'sql>(tokens: &'a [Token<'sql>]) -> (bool, &'a [Token<'sql>]) {
	let start = if begins(tokens, &["LOCAL", "GLOBAL"]) {
		1
	} else {
		0
	};
	if begins(&tokens[start..], &["TEMP", "TEMPORARY"]) {
		(true, &tokens[start + 1..])
	} else if begins(tokens, &["UNLOGGED"]) {
		(false, &tokens[1..])
	} else {
		(false, tokens)
	}
}

// Role and database defaults can put pg_temp first, even if no statement
// mentions it. Check the destination independently of the search path.
fn require_persistent_target(tokens: &[Token<'_>]) -> Result<(), TransactionSqlError> {
	let [first, Token::Symbol(b'.'), rest @ ..] = tokens else {
		return Err(ImplicitCreationSchema);
	};
	let schema = match rest {
		[second, Token::Symbol(b'.'), ..] => second,
		_ => first,
	};
	require_persistent_schema(schema)
}

fn require_persistent_schema(schema: &Token<'_>) -> Result<(), TransactionSqlError> {
	let name = schema.name().ok_or(ImplicitCreationSchema)?;
	if temporary_schema(name, matches!(schema, Token::Quoted(_))) {
		Err(SessionControl)
	} else {
		Ok(())
	}
}

fn creation_target<'a, 'sql>(declaration: &'a [Token<'sql>]) -> Option<&'a [Token<'sql>]> {
	let prefix = if starts_with(declaration, &["TEXT", "SEARCH"]) {
		3
	} else if [
		["DEFAULT", "CONVERSION"],
		["FOREIGN", "TABLE"],
		["MATERIALIZED", "VIEW"],
		["RECURSIVE", "VIEW"],
		["OPERATOR", "CLASS"],
		["OPERATOR", "FAMILY"],
	]
	.iter()
	.any(|keywords| starts_with(declaration, keywords))
		&& !matches!(declaration.get(2), Some(Token::Symbol(b'.')))
	{
		2
	} else if begins(
		declaration,
		&[
			"AGGREGATE",
			"COLLATION",
			"CONVERSION",
			"DOMAIN",
			"EXTENSION",
			"FUNCTION",
			"OPERATOR",
			"PROCEDURE",
			"SEQUENCE",
			"STATISTICS",
			"TABLE",
			"TYPE",
			"VIEW",
		],
	) {
		1
	} else {
		return None;
	};
	let target = declaration.get(prefix..)?;
	if starts_with(target, &["IF", "NOT", "EXISTS"]) {
		Some(&target[3..])
	} else {
		Some(target)
	}
}

fn creation_declaration<'a, 'sql>(tokens: &'a [Token<'sql>]) -> (bool, &'a [Token<'sql>]) {
	let tokens = if starts_with(tokens, &["OR", "REPLACE"]) {
		&tokens[2..]
	} else {
		tokens
	};
	persistence(tokens)
}

fn check_creation(tokens: &[Token<'_>], scope: SqlScope) -> Result<(), TransactionSqlError> {
	let (explicit_temporary, declaration) = creation_declaration(tokens);
	let Some(target) = creation_target(declaration) else {
		return Ok(());
	};
	if !begins(declaration, &["TABLE"]) {
		if scope == SqlScope::Dedicated {
			return Ok(());
		}
		if explicit_temporary {
			return Err(SessionControl);
		}
		if begins(declaration, &["EXTENSION"]) {
			// An unquoted version name can itself be SCHEMA.
			let mut options = target.get(1..).unwrap_or_default();
			if begins(options, &["WITH"]) {
				options = &options[1..];
			}
			while let Some((keyword, tail)) = options.split_first() {
				if keyword.keyword("SCHEMA") {
					return require_persistent_schema(tail.first().ok_or(ImplicitCreationSchema)?);
				}
				options = if keyword.keyword("VERSION") {
					tail.get(1..).unwrap_or_default()
				} else if keyword.keyword("CASCADE") {
					tail
				} else {
					return Err(ImplicitCreationSchema);
				};
			}
			return Err(ImplicitCreationSchema);
		}
		// An unnamed statistics object belongs to the relation's schema.
		if begins(declaration, &["STATISTICS"])
			&& (begins(target, &["ON"]) || matches!(target.first(), Some(Token::Symbol(b'('))))
		{
			return Ok(());
		}
		return require_persistent_target(target);
	}

	// Skip the entire target, including components named AS or ON. Only
	// top-level table clauses before the query control the new table.
	let mut rest = target.get(1..).unwrap_or_default();
	while let [Token::Symbol(b'.'), _, tail @ ..] = rest {
		rest = tail;
	}
	let mut drops = false;
	while let Some((token, tail)) = rest.split_first() {
		if token.keyword("AS") {
			if begins(tail, &["EXECUTE"]) {
				return Err(PreparedExecution);
			}
			break;
		}
		if matches!(token, Token::Symbol(b'(')) {
			rest = after_group(rest);
			continue;
		}
		drops |= starts_with(rest, &["ON", "COMMIT", "DROP"]);
		rest = tail;
	}
	if scope != SqlScope::Dedicated && !drops {
		if explicit_temporary {
			return Err(SessionControl);
		}
		return require_persistent_target(target);
	}
	Ok(())
}

fn temporary_schema(name: &str, quoted: bool) -> bool {
	let Some(prefix) = name.get(..PG_TEMP_SCHEMA.len()) else {
		return false;
	};
	if (quoted && prefix != PG_TEMP_SCHEMA) || !prefix.eq_ignore_ascii_case(PG_TEMP_SCHEMA) {
		return false;
	}
	let suffix = &name[prefix.len()..];
	suffix.is_empty()
		|| suffix
			.strip_prefix('_')
			.is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}
fn reserved_setting(name: &str) -> bool {
	[
		PG_SEED,
		PG_TRANSACTION_READ_ONLY,
		PG_SYNCHRONOUS_COMMIT,
		PG_CLIENT_CONNECTION_CHECK_INTERVAL,
	]
	.iter()
	.any(|setting| name.eq_ignore_ascii_case(setting))
}
