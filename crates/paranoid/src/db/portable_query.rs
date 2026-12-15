//! Postgres query builder for app-owned and internal SQL that stays safe under **every**
//! connection-pooler mode, including statement-mode pooling.
//!
//! [`PortableQuery`] accepts `$1`, `$2`, ... placeholder SQL and fluent `.bind(value)` calls,
//! rendering every bound value immediately as a safely-escaped PostgreSQL literal and sending one
//! single simple-protocol `Query` message with no bind parameters at all. Neither construction
//! nor `.bind()` can fail: a malformed template, a value that cannot be encoded, or a wrong number
//! of values makes the query fail when it runs, before any statement reaches the database. Because
//! there is no extended-protocol `Parse`/`Bind` split for a pooler to route to two different
//! backends, [`PortableQuery`] executes safely directly on a [`Pool`](super::Pool) (`&Pool<Read>`
//! or `&Pool<Write>`) as well as inside a [`Tx`](super::Tx) (`&mut Tx<'_, Read>` or
//! `&mut Tx<'_, Write>`), under every pooler mode.
//!
//! For unparameterized DDL and administration statements that do not use `$n` placeholders, construct
//! a query with [`PortableQuery::unparameterized`]. All templates reject NUL bytes, including
//! in comments and quoted tokens.
//!
//! # Injection safety
//!
//! SQL structure comes only from the template text passed to [`PortableQuery::new`],
//! [`portable_query`], or [`PortableQuery::unparameterized`] — a string literal or an
//! [`AuditedSql`] built by [`audited_sql!`](crate::audited_sql). Bound values are rendered as
//! parenthesized, escaped PostgreSQL literals and can never widen statement structure. Template
//! strings with backslash escapes must use explicit `E'...'` syntax; ordinary-string backslashes
//! are rejected so parsing cannot vary with `standard_conforming_strings`.

use std::borrow::Cow;

use sqlx::postgres::{PgQueryResult, PgRow};
use sqlx::{
	Decode, FromRow, PgConnection, PgPool, Postgres, RawSql, Row, SqlSafeStr, SqlStr, Type,
};

use super::portable_query_literal::PortableQueryArgument;
use super::portable_query_template::{PortableQueryTemplate, SqlTemplate, validate_query_text};
use super::{AccessMode, AuditedSql, DatabaseError, Pool, Tx};
use crate::InvalidInputError;
use crate::contract::constants::DB_PORTABLE_QUERY_LABEL as PORTABLE_QUERY_LABEL;

/// A handle that can execute a simple-protocol [`PortableQuery`]: [`&Pool<Read>`](Pool),
/// [`&Pool<Write>`](Pool), [`&mut Tx<'_, Read>`](Tx), [`&mut Tx<'_, Write>`](Tx),
/// `&sqlx::PgPool`, or `&mut sqlx::PgConnection`.
///
/// Applications pass these handles to [`PortableQuery`] execution methods and cannot implement
/// this trait.
pub trait PortableExecutor: sealed::PortableExecutor {}

impl<M: AccessMode> PortableExecutor for &Pool<M> {}
impl<M: AccessMode> PortableExecutor for &mut Tx<'_, M> {}
impl PortableExecutor for &PgPool {}
impl PortableExecutor for &mut PgConnection {}

pub mod sealed {
	use super::{AccessMode, PgConnection, PgPool, PgQueryResult, PgRow, Pool, SqlStr, Tx};

	pub trait PortableExecutor: Sized + Send {
		fn execute_portable(
			self,
			template: &str,
			rendered_sql: SqlStr,
		) -> impl Future<Output = Result<PgQueryResult, sqlx::Error>> + Send;

		fn fetch_one_portable(
			self,
			template: &str,
			rendered_sql: SqlStr,
		) -> impl Future<Output = Result<PgRow, sqlx::Error>> + Send;

		fn fetch_all_portable(
			self,
			template: &str,
			rendered_sql: SqlStr,
		) -> impl Future<Output = Result<Vec<PgRow>, sqlx::Error>> + Send;

		fn fetch_optional_portable(
			self,
			template: &str,
			rendered_sql: SqlStr,
		) -> impl Future<Output = Result<Option<PgRow>, sqlx::Error>> + Send;
	}

	impl<M: AccessMode> PortableExecutor for &Pool<M> {
		async fn execute_portable(
			self,
			template: &str,
			rendered_sql: SqlStr,
		) -> Result<PgQueryResult, sqlx::Error> {
			Pool::execute_portable(self, template, rendered_sql).await
		}

		async fn fetch_one_portable(
			self,
			template: &str,
			rendered_sql: SqlStr,
		) -> Result<PgRow, sqlx::Error> {
			Pool::fetch_one_portable(self, template, rendered_sql).await
		}

		async fn fetch_all_portable(
			self,
			template: &str,
			rendered_sql: SqlStr,
		) -> Result<Vec<PgRow>, sqlx::Error> {
			Pool::fetch_all_portable(self, template, rendered_sql).await
		}

		async fn fetch_optional_portable(
			self,
			template: &str,
			rendered_sql: SqlStr,
		) -> Result<Option<PgRow>, sqlx::Error> {
			Pool::fetch_optional_portable(self, template, rendered_sql).await
		}
	}

	impl<M: AccessMode> PortableExecutor for &mut Tx<'_, M> {
		async fn execute_portable(
			self,
			template: &str,
			rendered_sql: SqlStr,
		) -> Result<PgQueryResult, sqlx::Error> {
			Tx::execute_portable(self, template, rendered_sql).await
		}

		async fn fetch_one_portable(
			self,
			template: &str,
			rendered_sql: SqlStr,
		) -> Result<PgRow, sqlx::Error> {
			Tx::fetch_one_portable(self, template, rendered_sql).await
		}

		async fn fetch_all_portable(
			self,
			template: &str,
			rendered_sql: SqlStr,
		) -> Result<Vec<PgRow>, sqlx::Error> {
			Tx::fetch_all_portable(self, template, rendered_sql).await
		}

		async fn fetch_optional_portable(
			self,
			template: &str,
			rendered_sql: SqlStr,
		) -> Result<Option<PgRow>, sqlx::Error> {
			Tx::fetch_optional_portable(self, template, rendered_sql).await
		}
	}

	impl PortableExecutor for &PgPool {
		async fn execute_portable(
			self,
			_template: &str,
			rendered_sql: SqlStr,
		) -> Result<PgQueryResult, sqlx::Error> {
			sqlx::raw_sql(rendered_sql).execute(self).await
		}

		async fn fetch_one_portable(
			self,
			_template: &str,
			rendered_sql: SqlStr,
		) -> Result<PgRow, sqlx::Error> {
			sqlx::raw_sql(rendered_sql).fetch_one(self).await
		}

		async fn fetch_all_portable(
			self,
			_template: &str,
			rendered_sql: SqlStr,
		) -> Result<Vec<PgRow>, sqlx::Error> {
			sqlx::raw_sql(rendered_sql).fetch_all(self).await
		}

		async fn fetch_optional_portable(
			self,
			_template: &str,
			rendered_sql: SqlStr,
		) -> Result<Option<PgRow>, sqlx::Error> {
			sqlx::raw_sql(rendered_sql).fetch_optional(self).await
		}
	}

	impl PortableExecutor for &mut PgConnection {
		async fn execute_portable(
			self,
			_template: &str,
			rendered_sql: SqlStr,
		) -> Result<PgQueryResult, sqlx::Error> {
			sqlx::raw_sql(rendered_sql).execute(self).await
		}

		async fn fetch_one_portable(
			self,
			_template: &str,
			rendered_sql: SqlStr,
		) -> Result<PgRow, sqlx::Error> {
			sqlx::raw_sql(rendered_sql).fetch_one(self).await
		}

		async fn fetch_all_portable(
			self,
			_template: &str,
			rendered_sql: SqlStr,
		) -> Result<Vec<PgRow>, sqlx::Error> {
			sqlx::raw_sql(rendered_sql).fetch_all(self).await
		}

		async fn fetch_optional_portable(
			self,
			_template: &str,
			rendered_sql: SqlStr,
		) -> Result<Option<PgRow>, sqlx::Error> {
			sqlx::raw_sql(rendered_sql).fetch_optional(self).await
		}
	}
}

enum PortableQueryBuild {
	Unparameterized,
	Parameterized {
		template: PortableQueryTemplate,
		fragments: Vec<String>,
	},
}

/// Constructs a pooler-safe Postgres query from a `$1`, `$2`, ... template.
///
/// Equivalent to [`PortableQuery::new`].
pub fn portable_query(sql: impl SqlSafeStr) -> PortableQuery {
	PortableQuery::new(sql)
}

/// Low-level crate-internal helper constructing a parameter-free [`RawSql`] for pool/connection
/// protocol commands that return [`sqlx::Error`] directly.
pub(crate) fn raw_simple_sql(sql: impl SqlSafeStr) -> RawSql {
	sqlx::raw_sql(sql)
}

/// Internal SQL inputs that Paranoid owns and validates via compile-time `sql_template!`,
/// `audited_sql!`, or audited internal builders.
pub(crate) trait IntoOwnedSql {
	fn into_owned_portable_query(self) -> PortableQuery;
}

impl IntoOwnedSql for PortableQuery {
	fn into_owned_portable_query(self) -> PortableQuery {
		self
	}
}

impl IntoOwnedSql for SqlTemplate {
	fn into_owned_portable_query(self) -> PortableQuery {
		PortableQuery {
			statement: self.as_str().into_sql_str(),
			build: Ok(PortableQueryBuild::Parameterized {
				template: self.template(),
				fragments: Vec::new(),
			}),
		}
	}
}

impl IntoOwnedSql for &'static SqlTemplate {
	fn into_owned_portable_query(self) -> PortableQuery {
		(*self).into_owned_portable_query()
	}
}

impl IntoOwnedSql for AuditedSql {
	fn into_owned_portable_query(self) -> PortableQuery {
		let (sql, preparsed) = self.into_parts();
		let template = match preparsed {
			Some(template) => template,
			None => PortableQueryTemplate::parse(&sql)
				.expect("a template that Paranoid owns must parse as a portable query"),
		};
		let statement = match sql {
			Cow::Borrowed(text) => text.into_sql_str(),
			Cow::Owned(text) => sqlx::AssertSqlSafe(text).into_sql_str(),
		};
		PortableQuery {
			statement,
			build: Ok(PortableQueryBuild::Parameterized {
				template,
				fragments: Vec::new(),
			}),
		}
	}
}

impl IntoOwnedSql for &AuditedSql {
	fn into_owned_portable_query(self) -> PortableQuery {
		self.clone().into_owned_portable_query()
	}
}

impl IntoOwnedSql for &'static str {
	fn into_owned_portable_query(self) -> PortableQuery {
		let template = PortableQueryTemplate::parse(self)
			.expect("a template that Paranoid owns must parse as a portable query");
		PortableQuery {
			statement: self.into_sql_str(),
			build: Ok(PortableQueryBuild::Parameterized {
				template,
				fragments: Vec::new(),
			}),
		}
	}
}

/// Constructs a portable query from a template that Paranoid owns.
///
/// Pre-parsed [`SqlTemplate`] and [`AuditedSql`] templates execute without re-lexing `$n`
/// placeholders at run time. A template that does not parse is a defect in Paranoid, so this
/// panics instead of returning an error.
pub(crate) fn owned_portable_query(sql: impl IntoOwnedSql) -> PortableQuery {
	sql.into_owned_portable_query()
}

/// A pooler-safe Postgres query executed through the simple-query protocol.
///
/// Build a parameterized query with [`PortableQuery::new`] (or [`portable_query`]) and bind values
/// with [`PortableQuery::bind`], or build an unparameterized DDL/administration query with
/// [`PortableQuery::unparameterized`]. Execute the query against any [`PortableExecutor`] with
/// [`PortableQuery::execute`], raw row methods (`fetch_one`, `fetch_all`, `fetch_optional`), typed
/// row methods (`fetch_one_as`, `fetch_all_as`, `fetch_optional_as`), or scalar column methods
/// (`fetch_one_scalar`, `fetch_all_scalar`, `fetch_optional_scalar`).
pub struct PortableQuery {
	/// The redacted template string named by errors and observers; never contains bound values.
	statement: SqlStr,
	build: Result<PortableQueryBuild, InvalidInputError>,
}

impl std::fmt::Debug for PortableQuery {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("PortableQuery").finish_non_exhaustive()
	}
}

impl PortableQuery {
	/// Constructs a pooler-safe Postgres query from a `$1`, `$2`, ... template.
	///
	/// Each `$n` placeholder must appear in a SQL expression position, where `PortableQuery`
	/// substitutes a parenthesized literal expression. PostgreSQL rejects parenthesized
	/// expressions in utility-statement clauses such as `SET`, so use
	/// `SELECT pg_catalog.set_config(...)` to change a session or transaction setting from a
	/// bound value.
	///
	/// The template's parameter count is its highest placeholder index; lower-numbered parameters
	/// may be unused, matching PostgreSQL's extended protocol. Neither this constructor nor
	/// [`PortableQuery::bind`] can fail: malformed templates, unencodable values, or wrong bind
	/// counts fail when the query runs, before any statement reaches the database, with
	/// [`DatabaseError::driver_error`] holding a [`sqlx::Error::Encode`] containing
	/// [`InvalidInputError`]. Backslash escapes in template strings must use explicit `E'...'`
	/// syntax; ordinary-string backslashes are rejected so parsing cannot vary with
	/// `standard_conforming_strings`.
	pub fn new(sql: impl SqlSafeStr) -> Self {
		let statement = sql.into_sql_str();
		let build = match PortableQueryTemplate::parse(statement.as_str()) {
			Ok(template) => Ok(PortableQueryBuild::Parameterized {
				template,
				fragments: Vec::new(),
			}),
			Err(error) => Err(error),
		};
		Self { statement, build }
	}

	/// Constructs an unparameterized simple-protocol query without `$n` placeholder scanning.
	///
	/// Use this for DDL and administration statements that cannot bind values. Pass dynamic
	/// identifiers through [`AuditedSql`], built by [`audited_sql!`](crate::audited_sql).
	/// Calling [`PortableQuery::bind`] on an unparameterized query records a bind error that
	/// fails when the query runs.
	pub fn unparameterized(sql: impl SqlSafeStr) -> Self {
		let statement = sql.into_sql_str();
		let build =
			validate_query_text(statement.as_str()).map(|()| PortableQueryBuild::Unparameterized);
		Self { statement, build }
	}

	/// Returns the SQL template without bound values. Inline literals are preserved.
	pub fn statement_template(&self) -> &str {
		self.statement.as_str()
	}

	/// Binds a value in place of its `$n` placeholder, rendering it immediately as a
	/// safely-escaped, parenthesized Postgres expression. The parentheses keep the value separate
	/// from neighboring tokens and string constants in the template.
	///
	/// Binding cannot fail. The query fails when it runs if this value cannot be encoded or if
	/// every parameter of the template already has a value. A value cannot be encoded when it is
	/// text with a NUL byte, a `time::OffsetDateTime` that RFC 3339 cannot represent (such as an
	/// offset with seconds), a `time::Date` that ISO 8601 cannot represent (such as a negative
	/// year), or a [`serde_json::Value`] that nests more than 100 arrays or objects along a path
	/// or cannot be serialized. The failure reports the first such value.
	pub fn bind<T>(mut self, value: T) -> Self
	where
		T: PortableQueryArgument,
	{
		let Ok(build) = &mut self.build else {
			return self;
		};
		let PortableQueryBuild::Parameterized {
			template,
			fragments,
		} = build
		else {
			self.build = Err(InvalidInputError::new(
				"portable_query.bind",
				"portable_query SQL template takes 0 bind value(s), but a further `.bind()` call was supplied",
			));
			return self;
		};
		if fragments.len() >= template.param_count() {
			let param_count = template.param_count();
			self.build = Err(InvalidInputError::new(
				"portable_query.bind",
				format!(
					"portable_query SQL template takes {param_count} bind value(s), but a further `.bind()` call was supplied"
				),
			));
			return self;
		}
		let mut fragment = String::from("(");
		match value.encode_portable_query_literal(&mut fragment) {
			Ok(()) => {
				fragment.push(')');
				fragments.push(fragment);
			}
			Err(source) => {
				let position = fragments.len() + 1;
				self.build = Err(InvalidInputError::new(
					"portable_query.bind",
					format!(
						"the value bound in place of ${position} cannot be rendered as a Postgres literal: {}",
						source.message()
					),
				));
			}
		}
		self
	}

	/// Binds a value that Paranoid has already validated, such as a parsed key. Encoding such a
	/// value cannot fail, and a template that Paranoid owns takes as many values as it binds, so
	/// a failure is a defect in Paranoid and panics immediately.
	pub(crate) fn bind_validated<T>(self, value: T) -> Self
	where
		T: PortableQueryArgument,
	{
		let query = self.bind(value);
		assert!(
			query.build.is_ok(),
			"Paranoid binds only validated values to templates that it owns"
		);
		query
	}

	/// Finishes the query into the unparameterized [`RawSql`] that it executes as.
	///
	/// Every finishing method (`execute`, `fetch_*`) sends this statement, so the query carries
	/// no bind parameters and is never eligible for a persistent server-side prepared statement.
	pub fn into_raw_sql(self) -> Result<RawSql, sqlx::Error> {
		Ok(sqlx::raw_sql(self.render_sql_str()?))
	}

	/// Renders a Paranoid-owned query into `(redacted_template, raw_sql)`.
	pub(super) fn into_owned_parts(self) -> (SqlStr, RawSql) {
		let template = self.statement.clone();
		let rendered = self
			.render_sql_str()
			.expect("a query that Paranoid owns must render all bound placeholders");
		(template, sqlx::raw_sql(rendered))
	}

	fn render_sql_str(&self) -> Result<SqlStr, sqlx::Error> {
		let build = self
			.build
			.as_ref()
			.map_err(|failure| sqlx::Error::Encode(Box::new(failure.clone())))?;
		match build {
			PortableQueryBuild::Unparameterized => Ok(self.statement.clone()),
			PortableQueryBuild::Parameterized {
				template,
				fragments,
			} => {
				let sql = template
					.render(self.statement.as_str(), fragments)
					.map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
				Ok(sqlx::AssertSqlSafe(sql).into_sql_str())
			}
		}
	}

	/// Builds a [`DatabaseError`] naming the redacted template (never bound values) as its
	/// statement.
	fn to_database_error(&self, driver_error: sqlx::Error) -> DatabaseError {
		DatabaseError::for_statement(PORTABLE_QUERY_LABEL, self.statement.as_str(), driver_error)
	}

	async fn fetch_one_row<E>(&self, executor: E) -> Result<PgRow, DatabaseError>
	where
		E: PortableExecutor,
	{
		let rendered_sql = self
			.render_sql_str()
			.map_err(|error| self.to_database_error(error))?;
		executor
			.fetch_one_portable(self.statement.as_str(), rendered_sql)
			.await
			.map_err(|error| self.to_database_error(error))
	}

	async fn fetch_all_rows<E>(&self, executor: E) -> Result<Vec<PgRow>, DatabaseError>
	where
		E: PortableExecutor,
	{
		let rendered_sql = self
			.render_sql_str()
			.map_err(|error| self.to_database_error(error))?;
		executor
			.fetch_all_portable(self.statement.as_str(), rendered_sql)
			.await
			.map_err(|error| self.to_database_error(error))
	}

	async fn fetch_optional_row<E>(&self, executor: E) -> Result<Option<PgRow>, DatabaseError>
	where
		E: PortableExecutor,
	{
		let rendered_sql = self
			.render_sql_str()
			.map_err(|error| self.to_database_error(error))?;
		executor
			.fetch_optional_portable(self.statement.as_str(), rendered_sql)
			.await
			.map_err(|error| self.to_database_error(error))
	}

	async fn fetch_one_mapped<E, O>(
		&self,
		executor: E,
		decode: impl FnOnce(&PgRow) -> Result<O, sqlx::Error>,
	) -> Result<O, DatabaseError>
	where
		E: PortableExecutor,
	{
		let row = self.fetch_one_row(executor).await?;
		decode(&row).map_err(|error| self.to_database_error(error))
	}

	async fn fetch_all_mapped<E, O>(
		&self,
		executor: E,
		mut decode: impl FnMut(&PgRow) -> Result<O, sqlx::Error>,
	) -> Result<Vec<O>, DatabaseError>
	where
		E: PortableExecutor,
	{
		let rows = self.fetch_all_rows(executor).await?;
		rows.iter()
			.map(&mut decode)
			.collect::<Result<_, _>>()
			.map_err(|error| self.to_database_error(error))
	}

	async fn fetch_optional_mapped<E, O>(
		&self,
		executor: E,
		decode: impl FnOnce(&PgRow) -> Result<O, sqlx::Error>,
	) -> Result<Option<O>, DatabaseError>
	where
		E: PortableExecutor,
	{
		self.fetch_optional_row(executor)
			.await?
			.map(|row| decode(&row))
			.transpose()
			.map_err(|error| self.to_database_error(error))
	}

	/// Executes the query, returning the number of rows affected.
	///
	/// A failure is a [`DatabaseError`] with the operation label `db.portable_query` and the
	/// template as its statement. PostgreSQL's message and detail can contain the bound values,
	/// so the error prints neither. [`DatabaseError::driver_error`] gives the driver's error.
	pub async fn execute<E>(self, executor: E) -> Result<PgQueryResult, DatabaseError>
	where
		E: PortableExecutor,
	{
		let rendered_sql = self
			.render_sql_str()
			.map_err(|error| self.to_database_error(error))?;
		executor
			.execute_portable(self.statement.as_str(), rendered_sql)
			.await
			.map_err(|error| self.to_database_error(error))
	}

	/// Fetches the first row. When the query returns no row, the failure's driver error is
	/// [`sqlx::Error::RowNotFound`]. See [`PortableQuery::execute`] for the failure.
	pub async fn fetch_one<E>(self, executor: E) -> Result<PgRow, DatabaseError>
	where
		E: PortableExecutor,
	{
		self.fetch_one_row(executor).await
	}

	/// Fetches every row. See [`PortableQuery::execute`] for the failure.
	pub async fn fetch_all<E>(self, executor: E) -> Result<Vec<PgRow>, DatabaseError>
	where
		E: PortableExecutor,
	{
		self.fetch_all_rows(executor).await
	}

	/// Fetches at most one row. See [`PortableQuery::execute`] for the failure.
	pub async fn fetch_optional<E>(self, executor: E) -> Result<Option<PgRow>, DatabaseError>
	where
		E: PortableExecutor,
	{
		self.fetch_optional_row(executor).await
	}

	/// Fetches the first row decoded as `O` via [`FromRow`]. When the query returns no row, the
	/// failure's driver error is [`sqlx::Error::RowNotFound`]. See [`PortableQuery::execute`] for
	/// the failure.
	pub async fn fetch_one_as<O, E>(self, executor: E) -> Result<O, DatabaseError>
	where
		O: for<'r> FromRow<'r, PgRow>,
		E: PortableExecutor,
	{
		self.fetch_one_mapped(executor, |row| O::from_row(row))
			.await
	}

	/// Fetches every row decoded as `O` via [`FromRow`]. See [`PortableQuery::fetch_one_as`] for
	/// the failure.
	pub async fn fetch_all_as<O, E>(self, executor: E) -> Result<Vec<O>, DatabaseError>
	where
		O: for<'r> FromRow<'r, PgRow>,
		E: PortableExecutor,
	{
		self.fetch_all_mapped(executor, |row| O::from_row(row))
			.await
	}

	/// Fetches at most one row decoded as `O` via [`FromRow`]. See [`PortableQuery::fetch_one_as`]
	/// for the failure.
	pub async fn fetch_optional_as<O, E>(self, executor: E) -> Result<Option<O>, DatabaseError>
	where
		O: for<'r> FromRow<'r, PgRow>,
		E: PortableExecutor,
	{
		self.fetch_optional_mapped(executor, |row| O::from_row(row))
			.await
	}

	/// Fetches the first row's first column decoded as `O`. When the query returns no row, the
	/// failure's driver error is [`sqlx::Error::RowNotFound`]. See [`PortableQuery::execute`] for
	/// the failure.
	pub async fn fetch_one_scalar<O, E>(self, executor: E) -> Result<O, DatabaseError>
	where
		O: for<'r> Decode<'r, Postgres> + Type<Postgres>,
		E: PortableExecutor,
	{
		self.fetch_one_mapped(executor, |row| row.try_get(0)).await
	}

	/// Fetches every row's first column decoded as `O`. See [`PortableQuery::fetch_one_scalar`]
	/// for the failure.
	pub async fn fetch_all_scalar<O, E>(self, executor: E) -> Result<Vec<O>, DatabaseError>
	where
		O: for<'r> Decode<'r, Postgres> + Type<Postgres>,
		E: PortableExecutor,
	{
		self.fetch_all_mapped(executor, |row| row.try_get(0)).await
	}

	/// Fetches at most one row's first column decoded as `O`. See
	/// [`PortableQuery::fetch_one_scalar`] for the failure.
	pub async fn fetch_optional_scalar<O, E>(self, executor: E) -> Result<Option<O>, DatabaseError>
	where
		O: for<'r> Decode<'r, Postgres> + Type<Postgres>,
		E: PortableExecutor,
	{
		self.fetch_optional_mapped(executor, |row| row.try_get(0))
			.await
	}
}
