use super::pool::{PgSession, QueryStream};
use super::portable_query_literal::PortableQueryArgument;
use super::portable_query_template::{PortableQueryTemplate, SqlTemplate, validate_query_text};
use super::wire::Statement;
use super::{
	AccessMode, AuditedSql, DatabaseError, DatabaseOperationKind as Kind, DriverError, FromRow,
	Parameter, PgQueryResult, PgRow, Pool, Tx,
};
use crate::InvalidInputError;
use crate::contract::constants::DB_PORTABLE_QUERY_LABEL as PORTABLE_QUERY_LABEL;
use futures_core::stream::BoxStream;
use futures_util::{StreamExt, stream};
use std::borrow::Cow;

/// SQL supplied as a static string, an audited template, or explicitly trusted dynamic text.
/// On pooled connections, use transaction-local temporary tables with
/// `ON COMMIT DROP`. Paranoid rejects anonymous procedural blocks, execution
/// of named prepared statements and commands that retain session state.
/// Applications must also ensure that any routines and triggers that they
/// invoke respect the transaction and connection lifetime.
pub struct Sql(Cow<'static, str>);

impl Sql {
	/// Asserts that the entire statement is trusted SQL. Never include untrusted values.
	/// Use bind parameters for values and audited templates for identifiers.
	pub fn dangerous_dynamic(sql: impl Into<String>) -> Self {
		Self(sql.into().into())
	}
}

impl From<&'static str> for Sql {
	fn from(text: &'static str) -> Self {
		Self(text.into())
	}
}

impl From<AuditedSql> for Sql {
	fn from(text: AuditedSql) -> Self {
		Self(text.into_parts().0)
	}
}

/// A pool, transaction or dedicated test harness connection. Applications cannot implement this trait.
#[expect(
	private_bounds,
	reason = "only PortableQuery may start a statement and assign its operation kind"
)]
pub trait PortableExecutor: sealed::Executor {}
impl<M: AccessMode> PortableExecutor for &Pool<M> {}
impl PortableExecutor for &mut PgSession {}
impl<M: AccessMode> PortableExecutor for &mut Tx<'_, M> {}

impl<M: AccessMode> PortableExecutor for super::BorrowedTx<'_, '_, M> {}
impl PortableExecutor for super::LockingReadTx<'_, '_> {}
mod sealed {
	use super::*;
	use crate::db::transaction_sql::SqlScope;

	use futures_core::future::BoxFuture;
	pub(crate) trait Executor: Sized + Send {
		fn start<'a>(
			self,
			kind: Kind,
			template: Cow<'static, str>,
			statement: Statement,
		) -> BoxFuture<'a, Result<QueryStream<'a>, DriverError>>
		where
			Self: 'a;
	}

	impl<M: AccessMode> Executor for crate::db::BorrowedTx<'_, '_, M> {
		fn start<'a>(
			self,
			kind: Kind,
			template: Cow<'static, str>,
			statement: Statement,
		) -> BoxFuture<'a, Result<QueryStream<'a>, DriverError>>
		where
			Self: 'a,
		{
			Box::pin(async move {
				self.0
					.tx_inner_mut()
					.start_application(kind, &template, statement, SqlScope::Managed)
					.await
			})
		}
	}
	impl Executor for crate::db::LockingReadTx<'_, '_> {
		fn start<'a>(
			self,
			kind: Kind,
			template: Cow<'static, str>,
			statement: Statement,
		) -> BoxFuture<'a, Result<QueryStream<'a>, DriverError>>
		where
			Self: 'a,
		{
			crate::db::BorrowedTx(self.0.as_read_tx_mut()).start(kind, template, statement)
		}
	}
	impl Executor for &mut PgSession {
		fn start<'a>(
			self,
			_: Kind,
			_: Cow<'static, str>,
			statement: Statement,
		) -> BoxFuture<'a, Result<QueryStream<'a>, DriverError>>
		where
			Self: 'a,
		{
			Box::pin(async move { QueryStream::dedicated(self, statement) })
		}
	}

	impl<M: AccessMode> Executor for &Pool<M> {
		fn start<'a>(
			self,
			kind: Kind,
			template: Cow<'static, str>,
			statement: Statement,
		) -> BoxFuture<'a, Result<QueryStream<'a>, DriverError>>
		where
			Self: 'a,
		{
			Box::pin(async move { self.pool_inner().start(kind, &template, statement).await })
		}
	}

	impl<M: AccessMode> Executor for &mut Tx<'_, M> {
		fn start<'a>(
			self,
			kind: Kind,
			template: Cow<'static, str>,
			statement: Statement,
		) -> BoxFuture<'a, Result<QueryStream<'a>, DriverError>>
		where
			Self: 'a,
		{
			Box::pin(async move {
				self.tx_inner_mut()
					.start_application(kind, &template, statement, SqlScope::Pooled)
					.await
			})
		}
	}
}

enum Argument {
	Binary(Parameter),
	Literal(String),
}

enum PortableQueryBuild {
	Unparameterized,
	Parameterized {
		template: PortableQueryTemplate,
		arguments: Vec<Argument>,
	},
}

/// Constructs a portable, parameterized PostgreSQL query.
pub fn portable_query(sql: impl Into<Sql>) -> PortableQuery {
	PortableQuery::new(sql)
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
			statement: self.as_str().into(),
			build: Ok(PortableQueryBuild::Parameterized {
				template: self.template(),
				arguments: Vec::new(),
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
		let statement = sql;
		PortableQuery {
			statement,
			build: Ok(PortableQueryBuild::Parameterized {
				template,
				arguments: Vec::new(),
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
			statement: self.into(),
			build: Ok(PortableQueryBuild::Parameterized {
				template,
				arguments: Vec::new(),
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

/// A PostgreSQL query with binary parameters and an unnamed, transaction-scoped portal.
/// Execution requires at least one statement. Whitespace, comments and empty
/// statements alone are rejected before the query is sent.
pub struct PortableQuery {
	/// The redacted template string named by errors and observers; never contains bound values.
	statement: Cow<'static, str>,
	build: Result<PortableQueryBuild, InvalidInputError>,
}

impl std::fmt::Debug for PortableQuery {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("PortableQuery").finish_non_exhaustive()
	}
}

impl PortableQuery {
	/// Builds a query with positional parameters. The highest placeholder determines
	/// arity. Invalid templates and encoding failures reject execution before checkout.
	pub fn new(sql: impl Into<Sql>) -> Self {
		let statement = sql.into().0;
		let build = PortableQueryTemplate::parse(&statement).map(|template| {
			PortableQueryBuild::Parameterized {
				template,
				arguments: Vec::new(),
			}
		});
		Self { statement, build }
	}

	/// Executes SQL without parameter scanning. Transaction boundaries are still checked.
	pub fn unparameterized(sql: impl Into<Sql>) -> Self {
		let statement = sql.into().0;
		let build = validate_query_text(&statement).map(|()| PortableQueryBuild::Unparameterized);
		Self { statement, build }
	}

	/// The SQL template without bound values. Inline literals remain visible.
	pub fn statement_template(&self) -> &str {
		&self.statement
	}

	fn push(mut self, argument_fn: impl FnOnce() -> Result<Argument, InvalidInputError>) -> Self {
		if let Ok(build) = &mut self.build {
			match build {
				PortableQueryBuild::Parameterized {
					template,
					arguments,
				} if arguments.len() < template.param_count() => match argument_fn() {
					Ok(value) => arguments.push(value),
					Err(error) => {
						self.build = Err(InvalidInputError::new(
							"portable_query.bind",
							format!(
								"invalid value for ${}: {}",
								arguments.len() + 1,
								error.message()
							),
						))
					}
				},
				_ => {
					let count = match build {
						PortableQueryBuild::Unparameterized => 0,
						PortableQueryBuild::Parameterized { template, .. } => {
							template.param_count()
						}
					};
					self.build = Err(InvalidInputError::new(
						"portable_query.bind",
						format!(
							"SQL template takes {count} bind value(s), but another value was supplied"
						),
					));
				}
			}
		}
		self
	}

	/// Binds an ordinary value as a binary PostgreSQL parameter. An explicit
	/// [`PgLiteral`](super::PgLiteral) requests a typed literal expression instead.
	pub fn bind(self, value: impl PortableQueryArgument) -> Self {
		self.push(|| match value.binary_parameter()? {
			Some(parameter) => Ok(Argument::Binary(parameter)),
			None => Self::literal(&value),
		})
	}

	/// Binds a value through an application-selected [`postgres_types::ToSql`] codec.
	///
	/// The caller must verify that the codec accepts the input and converts it
	/// correctly. The codec can panic or silently wrap a value before Paranoid
	/// can inspect its output, even with a built-in codec. Use [`Self::bind`]
	/// for checked timestamps, including [`std::time::SystemTime`].
	///
	/// Paranoid checks the encoded bytes of built-in dates, timestamps, times,
	/// and their arrays. For infinite dates or timestamps and for 24:00,
	/// bind text and cast it in SQL.
	pub fn dangerous_bind_with_codec<T: postgres_types::ToSql>(
		self,
		ty: postgres_types::Type,
		value: &T,
	) -> Self {
		self.push(|| Parameter::encode(ty, value).map(Argument::Binary))
	}

	/// Use this method when a PostgreSQL utility statement requires a literal.
	/// The method encodes the value as a SQL literal. Statement logs can include it.
	pub fn bind_literal(self, value: impl PortableQueryArgument) -> Self {
		self.push(|| Self::literal(&value))
	}

	fn literal(value: &impl PortableQueryArgument) -> Result<Argument, InvalidInputError> {
		let mut text = String::from("(");
		value.encode_portable_query_literal(&mut text)?;
		text.push(')');
		Ok(Argument::Literal(text))
	}

	pub(crate) fn bind_validated(self, value: impl PortableQueryArgument) -> Self {
		let query = self.bind(value);
		assert!(
			query.build.is_ok(),
			"Paranoid binds only validated values to templates it owns"
		);
		query
	}

	/// Validates parameter arity and finishes the SQL and its separate binary parameters.
	pub fn into_statement(self) -> Result<Statement, InvalidInputError> {
		self.numbered_after(0)
	}

	fn numbered_after(self, offset: usize) -> Result<Statement, InvalidInputError> {
		let mut sql = self.statement.into_owned();
		let mut parameters = Vec::new();
		if let PortableQueryBuild::Parameterized {
			template,
			arguments,
		} = self.build?
		{
			if arguments.len() != template.param_count() || arguments.len() > u16::MAX as usize {
				return Err(InvalidInputError::new(
					"portable_query.template",
					format!(
						"portable_query SQL template requires {} bind value(s), but {} were supplied or the protocol limit was exceeded",
						template.param_count(),
						arguments.len()
					),
				));
			}
			let rewrite = offset != 0
				|| arguments
					.iter()
					.any(|argument| matches!(argument, Argument::Literal(_)));
			let mut fragments = Vec::new();
			for argument in arguments {
				match argument {
					Argument::Binary(parameter) => {
						parameters.push(parameter);
						if rewrite {
							fragments.push(format!("${}", offset + parameters.len()));
						}
					}
					Argument::Literal(text) => fragments.push(text),
				}
			}
			if rewrite {
				sql = template.render(&sql, &fragments)?;
			}
		}
		Ok(Statement { sql, parameters })
	}

	pub(super) fn into_owned_parts(self) -> (String, Statement) {
		let statement = self
			.into_statement()
			.expect("Paranoid owns a complete SQL statement");
		(statement.sql.clone(), statement)
	}

	/// Compose two validated internal statements using disjoint parameter positions.
	pub(crate) fn compose(
		self,
		next: Self,
		compose_sql_fn: impl FnOnce(&str, &str) -> String,
	) -> Statement {
		let mut first = self.into_statement().expect("valid internal parameters");
		let second = next
			.numbered_after(first.parameters.len())
			.expect("valid internal parameters");
		first.sql = compose_sql_fn(&first.sql, &second.sql);
		first.parameters.extend(second.parameters);
		first
	}

	async fn start<'a, E: PortableExecutor + 'a>(
		self,
		executor: E,
		kind: Kind,
	) -> Result<(Cow<'static, str>, QueryStream<'a>), DatabaseError> {
		let template = self.statement.clone();
		let statement_error_fn =
			|error| DatabaseError::for_statement(PORTABLE_QUERY_LABEL, &template, error);
		let statement = self
			.into_statement()
			.map_err(|error| statement_error_fn(DriverError::Encode(Box::new(error))))?;
		let query = executor
			.start(kind, template.clone(), statement)
			.await
			.map_err(statement_error_fn)?;
		Ok((template, query))
	}

	async fn run(
		self,
		executor: impl PortableExecutor,
		kind: Kind,
	) -> Result<super::pool::Collected, DatabaseError> {
		let (template, query) = self.start(executor, kind).await?;
		query
			.collect(kind)
			.await
			.map_err(|error| DatabaseError::for_statement(PORTABLE_QUERY_LABEL, &template, error))
	}

	/// Streams rows with transport backpressure. Drain to completion to continue
	/// using a transaction. Dropping an unfinished stream discards the socket.
	pub fn fetch<'a>(
		self,
		executor: impl PortableExecutor + 'a,
	) -> BoxStream<'a, Result<PgRow, DatabaseError>> {
		stream::once(self.start(executor, Kind::Fetch))
			.map(|started| {
				stream::try_unfold(started, |state| async {
					let (template, mut query) = state?;
					Ok(query
						.next()
						.await
						.map_err(|error| {
							DatabaseError::for_statement(PORTABLE_QUERY_LABEL, &template, error)
						})?
						.map(|row| (row, Ok((template, query)))))
				})
			})
			.flatten()
			.boxed()
	}

	/// Executes the complete statement or batch, discarding any rows.
	pub async fn execute(
		self,
		executor: impl PortableExecutor,
	) -> Result<PgQueryResult, DatabaseError> {
		Ok(self.run(executor, Kind::Execute).await?.result)
	}

	async fn fetch_one_mapped<E, O>(
		self,
		executor: E,
		decode_fn: impl FnOnce(&PgRow) -> Result<O, DriverError>,
	) -> Result<O, DatabaseError>
	where
		E: PortableExecutor,
	{
		let template = self.statement.clone();
		let row = self.fetch_one(executor).await?;
		decode_fn(&row)
			.map_err(|error| DatabaseError::for_statement(PORTABLE_QUERY_LABEL, &template, error))
	}

	async fn fetch_all_mapped<E, O>(
		self,
		executor: E,
		decode_fn: impl FnMut(&PgRow) -> Result<O, DriverError>,
	) -> Result<Vec<O>, DatabaseError>
	where
		E: PortableExecutor,
	{
		let template = self.statement.clone();
		let rows = self.fetch_all(executor).await?;
		rows.iter()
			.map(decode_fn)
			.collect::<Result<_, _>>()
			.map_err(|error| DatabaseError::for_statement(PORTABLE_QUERY_LABEL, &template, error))
	}

	async fn fetch_optional_mapped<E, O>(
		self,
		executor: E,
		decode_fn: impl FnOnce(&PgRow) -> Result<O, DriverError>,
	) -> Result<Option<O>, DatabaseError>
	where
		E: PortableExecutor,
	{
		let template = self.statement.clone();
		self.fetch_optional(executor)
			.await?
			.map(|row| decode_fn(&row))
			.transpose()
			.map_err(|error| DatabaseError::for_statement(PORTABLE_QUERY_LABEL, &template, error))
	}

	/// Fetches the first row. When the query returns no row, the failure's driver error is
	/// [`DriverError::RowNotFound`]. See [`PortableQuery::execute`] for the failure.
	pub async fn fetch_one<E>(self, executor: E) -> Result<PgRow, DatabaseError>
	where
		E: PortableExecutor,
	{
		let template = self.statement.clone();
		self.run(executor, Kind::FetchOne)
			.await?
			.rows
			.pop()
			.ok_or_else(|| {
				DatabaseError::for_statement(
					PORTABLE_QUERY_LABEL,
					&template,
					DriverError::RowNotFound,
				)
			})
	}

	/// Fetches every row. See [`PortableQuery::execute`] for the failure.
	pub async fn fetch_all<E>(self, executor: E) -> Result<Vec<PgRow>, DatabaseError>
	where
		E: PortableExecutor,
	{
		Ok(self.run(executor, Kind::FetchAll).await?.rows)
	}

	/// Fetches at most one row. See [`PortableQuery::execute`] for the failure.
	pub async fn fetch_optional<E>(self, executor: E) -> Result<Option<PgRow>, DatabaseError>
	where
		E: PortableExecutor,
	{
		Ok(self.run(executor, Kind::FetchOptional).await?.rows.pop())
	}

	/// Fetches the first row decoded as `O` via [`FromRow`]. When the query returns no row, the
	/// failure's driver error is [`DriverError::RowNotFound`]. See [`PortableQuery::execute`] for
	/// the failure.
	pub async fn fetch_one_as<O, E>(self, executor: E) -> Result<O, DatabaseError>
	where
		O: FromRow,
		E: PortableExecutor,
	{
		self.fetch_one_mapped(executor, |row| O::from_row(row))
			.await
	}

	/// Fetches every row decoded as `O` via [`FromRow`]. See [`PortableQuery::fetch_one_as`] for
	/// the failure.
	pub async fn fetch_all_as<O, E>(self, executor: E) -> Result<Vec<O>, DatabaseError>
	where
		O: FromRow,
		E: PortableExecutor,
	{
		self.fetch_all_mapped(executor, |row| O::from_row(row))
			.await
	}

	/// Fetches at most one row decoded as `O` via [`FromRow`]. See [`PortableQuery::fetch_one_as`]
	/// for the failure.
	pub async fn fetch_optional_as<O, E>(self, executor: E) -> Result<Option<O>, DatabaseError>
	where
		O: FromRow,
		E: PortableExecutor,
	{
		self.fetch_optional_mapped(executor, |row| O::from_row(row))
			.await
	}

	/// Fetches the first row's first column decoded as `O`. When the query returns no row, the
	/// failure's driver error is [`DriverError::RowNotFound`]. See [`PortableQuery::execute`] for
	/// the failure.
	pub async fn fetch_one_scalar<O, E>(self, executor: E) -> Result<O, DatabaseError>
	where
		O: postgres_types::FromSqlOwned,
		E: PortableExecutor,
	{
		self.fetch_one_mapped(executor, |row| row.try_get(0)).await
	}

	/// Fetches every row's first column decoded as `O`. See [`PortableQuery::fetch_one_scalar`]
	/// for the failure.
	pub async fn fetch_all_scalar<O, E>(self, executor: E) -> Result<Vec<O>, DatabaseError>
	where
		O: postgres_types::FromSqlOwned,
		E: PortableExecutor,
	{
		self.fetch_all_mapped(executor, |row| row.try_get(0)).await
	}

	/// Fetches at most one row's first column decoded as `O`. See
	/// [`PortableQuery::fetch_one_scalar`] for the failure.
	pub async fn fetch_optional_scalar<O, E>(self, executor: E) -> Result<Option<O>, DatabaseError>
	where
		O: postgres_types::FromSqlOwned,
		E: PortableExecutor,
	{
		self.fetch_optional_mapped(executor, |row| row.try_get(0))
			.await
	}
}
