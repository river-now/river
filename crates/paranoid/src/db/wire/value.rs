use bytes::{Bytes, BytesMut};
use fallible_iterator::FallibleIterator;
use postgres_protocol::message::backend::{DataRowBody, ErrorResponseBody, RowDescriptionBody};
use postgres_types::{FromSql, IsNull, ToSql, Type};
use std::{fmt, ops::Range, sync::Arc};

use super::temporal;
use crate::InvalidInputError;
use crate::contract::constants::*;

type Cause = Box<dyn std::error::Error + Send + Sync>;

/// The source of a database failure. Inspect only in a context where server data is safe.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DriverError {
	/// Invalid connection or execution settings.
	#[error("invalid PostgreSQL request")]
	Configuration(Cause),
	/// Application SQL tried to control a savepoint inside a Paranoid rollback
	/// scope. No statement in the submitted batch was sent to PostgreSQL.
	#[error("Paranoid owns savepoint control during this operation")]
	ManagedSavepoint,
	/// A value could not be sent in the requested representation.
	#[error("invalid PostgreSQL parameter")]
	Encode(Cause),
	/// The server value could not be decoded into the requested Rust type.
	#[error("invalid PostgreSQL result")]
	Decode(Cause),
	/// No record was returned for a required row.
	#[error("expected at least one row")]
	RowNotFound,
	/// A PostgreSQL error response.
	#[error("PostgreSQL returned an error")]
	Server(Box<ServerError>),
	/// A standalone statement may have taken effect. It is never replayed.
	#[error("PostgreSQL application statement outcome is unknown")]
	UncertainStatement(Box<Self>),
	/// The server rejected an attempted commit and confirmed the transaction ended.
	#[error("PostgreSQL commit was rejected")]
	RejectedCommit(Box<Self>),
	/// Database transport failure.
	#[error("PostgreSQL I/O failed")]
	Io(#[from] std::io::Error),
	/// TLS was unavailable or the handshake failed.
	#[error("PostgreSQL TLS failed")]
	Tls(Cause),
	/// A statement was abandoned on this transaction. Its connection has closed.
	#[error(
		"transaction connection was discarded after an interrupted statement, server rollback is unconfirmed"
	)]
	Interrupted,
	/// An unfinished operation permanently discarded this dedicated connection.
	#[error("dedicated PostgreSQL connection was discarded")]
	SessionDiscarded,
	/// A required authentication guarantee was unavailable.
	#[error("PostgreSQL authentication failed: {0}")]
	Authentication(&'static str),
	/// Unexpected response or unsupported protocol exchange.
	#[error("PostgreSQL protocol error: {0}")]
	Protocol(&'static str),
	/// Acquisition or connection startup reached the configured deadline.
	#[error("PostgreSQL connection acquisition timed out")]
	PoolTimedOut,
	/// A connection was requested from a closed pool.
	#[error("PostgreSQL pool is closed")]
	PoolClosed,
	/// The owning runtime stopped during transaction control.
	#[error("PostgreSQL worker stopped")]
	WorkerStopped,
}

impl DriverError {
	pub(in crate::db) fn disconnected(&self) -> bool {
		matches!(self, Self::Io(_))
			|| self.server_error().is_some_and(|error| {
				matches!(
					error.code(),
					SQLSTATE_ADMIN_SHUTDOWN | SQLSTATE_CRASH_SHUTDOWN
				) || error
					.code()
					.starts_with(SQLSTATE_CLASS_CONNECTION_EXCEPTION)
			})
	}

	/// Server diagnostic fields, when PostgreSQL sent an error response.
	pub fn server_error(&self) -> Option<&ServerError> {
		match self {
			Self::Server(error) => Some(error),
			Self::UncertainStatement(error) | Self::RejectedCommit(error) => error.server_error(),
			_ => None,
		}
	}

	pub(in crate::db) fn server(body: ErrorResponseBody) -> Result<Self, Self> {
		let mut fields = Vec::new();
		let mut messages = body.fields();
		while let Some(field) = messages.next()? {
			fields.push((
				field.type_(),
				Box::<str>::from(
					std::str::from_utf8(field.value_bytes())
						.map_err(|_| Self::Protocol("invalid error field encoding"))?,
				),
			));
		}
		let code = fields
			.iter()
			.find(|(key, _)| *key == PG_ERROR_SQL_STATE)
			.map(|(_, code)| code.clone())
			.filter(|code| {
				code.len() == 5
					&& code
						.bytes()
						.all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
			})
			.ok_or(Self::Protocol("invalid SQLSTATE"))?;
		Ok(Self::Server(Box::new(ServerError { code, fields })))
	}
}

/// Server error diagnostics. Text and identifiers may include sensitive values.
pub struct ServerError {
	code: Box<str>,
	fields: Vec<(u8, Box<str>)>,
}

impl fmt::Debug for ServerError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("ServerError")
			.field("code", &self.code)
			.finish_non_exhaustive()
	}
}

impl ServerError {
	/// The server's SQLSTATE.
	pub fn code(&self) -> &str {
		&self.code
	}
	/// An individual error field by PostgreSQL v3 field identifier.
	pub fn field(&self, key: u8) -> Option<&str> {
		self.fields
			.iter()
			.find_map(|(id, value)| (*id == key).then_some(value.as_ref()))
	}
	/// Server diagnostic message. Can contain sensitive values.
	pub fn message(&self) -> Option<&str> {
		self.field(PG_ERROR_MESSAGE)
	}
	/// Detailed diagnostic, which can include row contents.
	pub fn detail(&self) -> Option<&str> {
		self.field(PG_ERROR_DETAIL)
	}
	/// Schema named by the diagnostic.
	pub fn schema(&self) -> Option<&str> {
		self.field(PG_ERROR_SCHEMA)
	}
	/// Table named by the diagnostic.
	pub fn table(&self) -> Option<&str> {
		self.field(PG_ERROR_TABLE)
	}
	/// Column named by the diagnostic.
	pub fn column(&self) -> Option<&str> {
		self.field(PG_ERROR_COLUMN)
	}
	/// Data type named by the diagnostic.
	pub fn data_type(&self) -> Option<&str> {
		self.field(PG_ERROR_TYPE)
	}
	/// Constraint named by the diagnostic.
	pub fn constraint(&self) -> Option<&str> {
		self.field(PG_ERROR_CONSTRAINT)
	}
}

/// Metadata from a binary result description. An unknown OID is preserved without
/// consulting session-local catalogs.
#[derive(Debug)]
pub struct PgColumn {
	/// Server-reported column name.
	pub name: Box<str>,
	/// PostgreSQL type identifier. User-defined OIDs are specific to the database.
	pub type_oid: u32,
}

impl PgColumn {
	// Console metadata arrives in text format. TEXT has identical binary
	// and text representations. No other type can use the binary decoder.
	pub(super) fn console(body: RowDescriptionBody) -> Result<Arc<[Self]>, DriverError> {
		let mut fields = body.fields();
		let mut columns = Vec::new();
		while let Some(field) = fields.next()? {
			if field.format() != 0 || field.type_oid() != Type::TEXT.oid() || columns.len() >= 16 {
				return Err(DriverError::Protocol(
					"invalid PgBouncer console result description",
				));
			}
			columns.push(Self {
				name: field.name().into(),
				type_oid: field.type_oid(),
			});
		}
		Ok(columns.into())
	}

	pub(super) fn read(body: RowDescriptionBody) -> Result<Arc<[Self]>, DriverError> {
		let mut fields = body.fields();
		let mut columns = Vec::new();
		while let Some(field) = fields.next()? {
			if field.format() != 1 {
				return Err(DriverError::Protocol("expected a binary result column"));
			}
			columns.push(Self {
				name: field.name().into(),
				type_oid: field.type_oid(),
			});
		}
		Ok(columns.into())
	}
}

/// A row owns its frame. Borrowed values stay valid for its lifetime.
pub struct PgRow {
	columns: Arc<[PgColumn]>,
	bytes: Bytes,
	ranges: Vec<Option<Range<usize>>>,
}

impl fmt::Debug for PgRow {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("PgRow")
			.field("width", &self.columns.len())
			.finish_non_exhaustive()
	}
}

/// A column by zero-based ordinal or unambiguous name.
pub trait ColumnIndex {
	/// Resolves the index against this result set.
	fn position(self, columns: &[PgColumn]) -> Option<usize>;
}

impl ColumnIndex for usize {
	fn position(self, columns: &[PgColumn]) -> Option<usize> {
		(self < columns.len()).then_some(self)
	}
}

impl ColumnIndex for &str {
	fn position(self, columns: &[PgColumn]) -> Option<usize> {
		let mut matches = columns
			.iter()
			.enumerate()
			.filter(|(_, column)| column.name.as_ref() == self);
		let (first, _) = matches.next()?;
		matches.next().is_none().then_some(first)
	}
}

impl PgRow {
	pub(super) fn read(columns: &Arc<[PgColumn]>, row: DataRowBody) -> Result<Self, DriverError> {
		let ranges: Vec<_> = row.ranges().collect()?;
		if columns.len() != ranges.len() {
			return Err(DriverError::Protocol(
				"data row disagrees with its description",
			));
		}
		Ok(Self {
			columns: columns.clone(),
			ranges,
			bytes: row.buffer_bytes().clone(),
		})
	}

	/// Number of columns.
	pub fn len(&self) -> usize {
		self.columns.len()
	}

	/// Whether this row has no columns.
	pub fn is_empty(&self) -> bool {
		self.columns.is_empty()
	}

	/// The names and types of this row's columns.
	pub fn columns(&self) -> &[PgColumn] {
		&self.columns
	}

	/// The binary value and OID, including for user-defined types.
	pub fn binary(&self, index: impl ColumnIndex) -> Result<(u32, Option<&[u8]>), DriverError> {
		let position = index
			.position(&self.columns)
			.filter(|&offset| offset < self.columns.len())
			.ok_or_else(|| DriverError::Decode("missing or ambiguous column".into()))?;
		Ok((
			self.columns[position].type_oid,
			self.ranges[position]
				.clone()
				.map(|range| &self.bytes[range]),
		))
	}

	/// Checks the type before decoding the value, including NULLs.
	/// Use [`Self::binary`] for infinite dates or timestamps and for `time`
	/// values of 24:00. This method rejects them even in arrays.
	///
	/// Choose a [`FromSql`] codec that handles the full range of results.
	/// A codec can lose information or panic on a finite value, for example
	/// if a timestamp falls outside this platform's [`std::time::SystemTime`] range.
	pub fn try_get<'a, T: FromSql<'a>, I: ColumnIndex>(
		&'a self,
		index: I,
	) -> Result<T, DriverError> {
		let (oid, data) = self.binary(index)?;
		let ty = Type::from_oid(oid).filter(T::accepts).ok_or_else(|| {
			DriverError::Decode(
				format!(
					"incompatible PostgreSQL type OID {oid} for {}",
					std::any::type_name::<T>()
				)
				.into(),
			)
		})?;
		if let Some(bytes) = data {
			temporal::validate_binary(&ty, bytes).map_err(DriverError::Decode)?;
		}
		T::from_sql_nullable(&ty, data).map_err(DriverError::Decode)
	}
}

/// Typed decoding of one binary result row.
pub trait FromRow: Sized {
	/// Decodes a row using the expected names or ordinals.
	fn from_row(row: &PgRow) -> Result<Self, DriverError>;
}

macro_rules! tuple_rows {
	() => {};
	($head:ident: $ordinal:literal $(, $tail:ident: $next:literal)*) => {
		impl<$head: postgres_types::FromSqlOwned, $($tail: postgres_types::FromSqlOwned,)*> FromRow for ($head, $($tail,)*) {
			fn from_row(row: &PgRow) -> Result<Self, DriverError> {
				let _base = $ordinal; Ok((row.try_get(0)?, $(row.try_get($next - _base)?,)*))
			}
		}
		tuple_rows!($($tail: $next),*);
	};
}

tuple_rows!(A: 0, B: 1, C: 2, D: 3, E: 4, F: 5, G: 6, H: 7, I: 8, J: 9, K: 10, L: 11, M: 12, N: 13, O: 14, P: 15);

/// Binary value for an explicitly chosen PostgreSQL type.
#[derive(Clone)]
pub struct Parameter {
	pub(super) oid: u32,
	pub(super) bytes: Option<Bytes>,
}

impl Parameter {
	pub(in crate::db) fn encode<T: ToSql>(ty: Type, value: &T) -> Result<Self, InvalidInputError> {
		if !matches!(value.encode_format(&ty), postgres_types::Format::Binary) {
			return Err(InvalidInputError::new(
				"parameter",
				"PostgreSQL parameters must use binary format",
			));
		}
		let mut bytes = BytesMut::new();
		let null = value
			.to_sql_checked(&ty, &mut bytes)
			.map_err(|_| InvalidInputError::new("parameter", "invalid PostgreSQL binary value"))?;
		let oid = ty.oid();
		if matches!(null, IsNull::No) {
			// A codec can supply custom type metadata. The server interprets
			// built-in parameters by their wire OID alone.
			let wire_type = Type::from_oid(oid).unwrap_or(ty);
			temporal::validate_binary(&wire_type, &bytes).map_err(|_| {
				InvalidInputError::new("parameter", "invalid PostgreSQL binary date or time")
			})?;
		}
		Ok(Self {
			oid,
			bytes: matches!(null, IsNull::No).then(|| bytes.freeze()),
		})
	}

	pub(in crate::db) fn timestamptz(instant: temporal::PgInstant) -> Self {
		let mut bytes = BytesMut::with_capacity(size_of::<i64>());
		postgres_protocol::types::timestamp_to_sql(instant.micros(), &mut bytes);
		Self {
			oid: Type::TIMESTAMPTZ.oid(),
			bytes: Some(bytes.freeze()),
		}
	}

	pub(in crate::db) fn jsonb(json: &[u8]) -> Self {
		let mut bytes = BytesMut::with_capacity(json.len() + 1);
		bytes.extend_from_slice(&[PG_JSONB_VERSION]);
		bytes.extend_from_slice(json);
		Self {
			oid: Type::JSONB.oid(),
			bytes: Some(bytes.freeze()),
		}
	}

	pub(in crate::db) fn null(ty: Type) -> Self {
		Self {
			oid: ty.oid(),
			bytes: None,
		}
	}
}

/// Summary of all completed statements in an execution.
#[derive(Debug, Default)]
pub struct PgQueryResult {
	pub(super) affected: u64,
}

impl PgQueryResult {
	/// Total number of rows reported by PostgreSQL.
	pub fn rows_affected(&self) -> u64 {
		self.affected
	}
}
