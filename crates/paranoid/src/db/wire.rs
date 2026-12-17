//! A socket has a single owner. One request can contain several unnamed
//! Parse/Bind/Describe/Execute groups followed by a single Sync. The reader
//! also drives writes, so even large duplex batches cannot deadlock.
mod startup;
pub(super) mod temporal;
mod tls;
mod value;

use super::portable_query_template::{PortableQueryTemplate, TemplateSegment};
use bytes::{Buf, Bytes, BytesMut};
use postgres_protocol::{
	IsNull,
	message::{
		backend::{Header, Message, ParameterStatusBody},
		frontend,
	},
};
use std::{
	collections::VecDeque,
	io,
	pin::Pin,
	sync::Arc,
	task::{Context, Poll, Waker},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::contract::constants::*;
pub(super) use startup::ConnectOptions;
pub(super) use tls::TransportSecurity;
pub use value::{
	ColumnIndex, DriverError, FromRow, Parameter, PgColumn, PgQueryResult, PgRow, ServerError,
};

trait Socket: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Socket for T {}
type Transport = Box<dyn Socket>;

#[derive(Debug, Eq, PartialEq, Clone, Copy)]
pub(super) enum Session {
	Unconfirmed,
	Idle,
	Active,
	Failed,
}

pub(super) struct Connection {
	socket: Transport,
	buffer: BytesMut,
	session: Session,
	pub(super) created: tokio::time::Instant,
}

fn check_parameter(status: &ParameterStatusBody) -> Result<(), DriverError> {
	if matches!(status.name()?, PG_CLIENT_ENCODING | PG_SERVER_ENCODING)
		&& status.value()? != PG_UTF8
	{
		return Err(DriverError::Protocol("PostgreSQL must use UTF8"));
	}
	Ok(())
}

// Bound the entire startup transcript and the metadata-only console
// exchanges, including notices. Application queries stream arbitrary rows.
const CONTROL_RESPONSE_BYTES: usize = 1024 * 1024;
// Allow the socket to keep a few receive blocks for ordinary results.
const MAX_RETAINED_BUFFER_BYTES: usize = 64 * 1024;

impl Connection {
	pub(super) fn session(&self) -> Session {
		self.session
	}

	// At a confirmed idle boundary there can be no pending query result.
	// Unexpected data (including FATAL), EOF or transport failure all retire
	// this connection before any work can be sent.
	pub(super) fn idle(&mut self) -> bool {
		if self.session != Session::Idle || !self.buffer.is_empty() {
			return false;
		}
		let mut byte = [0; 1];
		let mut cx = Context::from_waker(Waker::noop());
		Pin::new(&mut self.socket)
			.poll_read(&mut cx, &mut ReadBuf::new(&mut byte))
			.is_pending()
	}

	pub(super) async fn terminate(mut self) -> Result<(), DriverError> {
		use tokio::io::AsyncWriteExt;
		let mut message = BytesMut::new();
		frontend::terminate(&mut message);
		self.socket.write_all(&message).await?;
		self.socket.shutdown().await?;
		Ok(())
	}

	async fn drive(
		&mut self,
		output: &mut Output,
		remaining: &mut Option<usize>,
	) -> Result<Message, DriverError> {
		std::future::poll_fn(|cx| {
			loop {
				// Poll both halves on the same task. A blocked writer never
				// prevents reading a preceding query's result.
				let socket = &mut *self.socket;
				if let Output::Writing(bytes) = output {
					while !bytes.is_empty() {
						match Pin::new(&mut *socket).poll_write(cx, bytes)? {
							Poll::Ready(0) => {
								return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
							}
							Poll::Ready(count) => bytes.advance(count),
							Poll::Pending => break,
						}
					}
					if bytes.is_empty() && Pin::new(&mut *socket).poll_flush(cx)?.is_ready() {
						*output = Output::Sent;
					}
				}
				if let Some(header) = Header::parse(&self.buffer)? {
					let length = header.len() as usize + 1;
					if remaining.is_some_and(|budget| length > budget) {
						return Poll::Ready(Err(io::Error::new(
							io::ErrorKind::InvalidData,
							"response exceeds its wire budget",
						)));
					}
					if self.buffer.len() >= length {
						if let Some(remaining) = remaining {
							*remaining -= length;
						}
						// Parsing splits off the message. Check capacity before that
						// split hides how much memory the shared allocation retains.
						let oversized = self.buffer.capacity() > MAX_RETAINED_BUFFER_BYTES;
						let message = Message::parse(&mut self.buffer)?;
						if oversized {
							// At most the remainder of the last read follows the message.
							self.buffer = BytesMut::from(self.buffer.as_ref());
						}
						return Poll::Ready(
							message.ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData)),
						);
					}
				}
				// Never reserve memory based on a peer-supplied length. The
				// working set grows only with received bytes of the current row.
				let mut block = [0; 8192];
				let mut read = ReadBuf::new(&mut block);
				std::task::ready!(Pin::new(socket).poll_read(cx, &mut read))?;
				if read.filled().is_empty() {
					return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
				}
				self.buffer.extend_from_slice(read.filled());
			}
		})
		.await
		.map_err(DriverError::Io)
	}

	pub(super) fn start(&mut self, mut request: Request) -> Result<Response, DriverError> {
		let previous = std::mem::replace(&mut self.session, Session::Unconfirmed);
		let target = match (request.target, previous) {
			(Target::Unchanged | Target::Console, Session::Idle) => Session::Idle,
			(Target::Unchanged, Session::Active | Session::Failed) => previous,
			(Target::Begin, Session::Idle) => Session::Active,
			(Target::PointRead, Session::Idle) => Session::Idle,
			(Target::Commit, Session::Active) => Session::Idle,
			(Target::Rollback, Session::Active | Session::Failed) => Session::Idle,
			_ => {
				return Err(DriverError::Protocol(
					"request outside an established session",
				));
			}
		};
		if request.extended {
			frontend::sync(&mut request.bytes);
		}
		let mut response = Response {
			remaining: (request.target == Target::Console).then_some(CONTROL_RESPONSE_BYTES),
			pending: request.commands,
			state: Reply::Ready,
			output: Output::Writing(request.bytes.freeze()),
			target,
			purpose: request.target,
			completion: Completion::Awaiting,
			result: PgQueryResult::default(),
		};
		response.advance();
		Ok(response)
	}

	pub(super) async fn control(&mut self, request: Request) -> Result<(), DriverError> {
		let mut response = self.start(request)?;
		while response.next(self).await?.is_some() {}
		Ok(())
	}
}

pub(super) enum PointOperation {
	Read,
	Write,
}

enum Boundary {
	PointStartup,
	Result,
}
enum Output {
	Writing(Bytes),
	Sent,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Target {
	Console,
	Unchanged,
	Begin,
	Commit,
	Rollback,
	PointRead,
}

#[derive(Clone, Copy)]
pub(super) enum ConsoleCommand {
	Version,
	Settings,
	Reconnect,
}

impl ConsoleCommand {
	pub(super) fn max_rows(self) -> usize {
		match self {
			Self::Version => 1,
			Self::Settings => 1024,
			Self::Reconnect => 0,
		}
	}
}

enum Command {
	Show,
	Simple(&'static str),
	Extended(Option<&'static str>),
}

/// Validated query text and separately encoded binary values.
#[derive(Default)]
pub struct Statement {
	pub(super) sql: String,
	pub(super) parameters: Vec<Parameter>,
}

impl Statement {
	/// Actual SQL without binary values. Explicit literal expressions are visible.
	pub fn sql(&self) -> &str {
		&self.sql
	}
	/// Number of binary parameters sent by an execution.
	pub fn parameter_count(&self) -> usize {
		self.parameters.len()
	}
}

pub(super) struct Request {
	bytes: BytesMut,
	commands: VecDeque<Command>,
	target: Target,
	extended: bool,
}

impl Request {
	fn simple(sql: &str, tags: &[&'static str], target: Target) -> Result<Self, DriverError> {
		let mut bytes = BytesMut::new();
		frontend::query(sql, &mut bytes)?;
		Ok(Self {
			bytes,
			commands: tags.iter().copied().map(Command::Simple).collect(),
			extended: false,
			target,
		})
	}

	pub(super) fn console(command: ConsoleCommand) -> Result<Self, DriverError> {
		let sql = match command {
			ConsoleCommand::Version => PGBOUNCER_SHOW_VERSION_SQL,
			ConsoleCommand::Settings => PGBOUNCER_SHOW_CONFIG_SQL,
			ConsoleCommand::Reconnect => {
				return Self::simple(
					PGBOUNCER_RECONNECT_SQL,
					&[PGBOUNCER_RECONNECT_SQL],
					Target::Console,
				);
			}
		};
		let mut request = Self::simple(sql, &[], Target::Console)?;
		request.commands.push_back(Command::Show);
		Ok(request)
	}

	pub(super) fn begin(sql: &str, interval_millis: u32) -> Result<Self, DriverError> {
		Self::simple(
			&format!(
				"{sql}; {DB_SET_LOCAL_CLIENT_CONNECTION_CHECK_INTERVAL_PREFIX_SQL}{interval_millis}"
			),
			&[PG_TAG_BEGIN, PG_TAG_SET],
			Target::Begin,
		)
	}

	pub(super) fn commit() -> Result<Self, DriverError> {
		Self::simple(PG_TAG_COMMIT, &[PG_TAG_COMMIT], Target::Commit)
	}

	pub(super) fn rollback() -> Result<Self, DriverError> {
		Self::simple(PG_TAG_ROLLBACK, &[PG_TAG_ROLLBACK], Target::Rollback)
	}

	pub(super) fn point(
		statement: &Statement,
		interval_millis: u32,
		operation: PointOperation,
	) -> Result<Self, DriverError> {
		let (target, begin) = match operation {
			PointOperation::Read => (Target::PointRead, DB_BEGIN_READ_ONLY_SQL),
			PointOperation::Write => (Target::Begin, DB_BEGIN_WRITE_POOL_SQL),
		};
		let mut request = Self::new(target);
		request.append(begin, &[], Some(PG_TAG_BEGIN))?;
		request.append(
			&format!("{DB_SET_LOCAL_CLIENT_CONNECTION_CHECK_INTERVAL_PREFIX_SQL}{interval_millis}"),
			&[],
			Some(PG_TAG_SET),
		)?;
		// Do not await this flush before sending data. It makes the control
		// response available even while the data command waits on a lock.
		frontend::flush(&mut request.bytes);
		request.append(&statement.sql, &statement.parameters, None)?;
		if matches!(operation, PointOperation::Read) {
			request.append(PG_TAG_ROLLBACK, &[], Some(PG_TAG_ROLLBACK))?;
		}
		Ok(request)
	}

	fn new(target: Target) -> Self {
		Self {
			bytes: BytesMut::new(),
			commands: VecDeque::new(),
			extended: true,
			target,
		}
	}

	pub(super) fn query(
		statement: &Statement,
		parts: &[std::ops::Range<usize>],
	) -> Result<Self, DriverError> {
		let mut request = Self::new(Target::Unchanged);
		if parts.is_empty() {
			request.append(&statement.sql, &statement.parameters, None)?;
		} else {
			for part in parts {
				let sql = &statement.sql[part.clone()];
				if statement.parameters.is_empty() {
					request.append(sql, &[], None)?;
				} else {
					request.append_part(sql, &statement.parameters)?;
				}
			}
		}
		Ok(request)
	}

	// Each Parse has its own numbering. Compact the parameters independently
	// so later commands never receive large, unrelated values from earlier ones.
	fn append_part(&mut self, sql: &str, parameters: &[Parameter]) -> Result<(), DriverError> {
		use std::fmt::Write;
		let template = PortableQueryTemplate::parse(sql)
			.map_err(|error| DriverError::Encode(Box::new(error)))?;
		let mut positions = std::collections::BTreeMap::new();
		let mut local = Vec::new();
		let mut rewritten = String::with_capacity(sql.len());
		for segment in template.segments_slice(sql.len()) {
			match segment {
				TemplateSegment::Verbatim { start, end } => rewritten.push_str(&sql[start..end]),
				TemplateSegment::Param(index) => {
					let parameter = parameters
						.get(index)
						.ok_or(DriverError::Protocol("invalid parameter position"))?;
					let position = positions.entry(index).or_insert_with(|| {
						local.push(parameter.clone());
						local.len()
					});
					write!(rewritten, "${position}").expect("writing SQL into a String");
				}
			}
		}
		self.append(&rewritten, &local, None)
	}

	pub(super) fn single(sql: &str) -> Result<Self, DriverError> {
		let mut request = Self::new(Target::Unchanged);
		request.append(sql, &[], None)?;
		Ok(request)
	}

	fn append(
		&mut self,
		sql: &str,
		parameters: &[Parameter],
		tag: Option<&'static str>,
	) -> Result<(), DriverError> {
		// Bound both the number of in-flight executions and the total request
		// size. The budget includes repeated bindings in multi-statement SQL.
		const MAX_COMMANDS: usize = u16::MAX as usize;
		const MAX_BYTES: usize = (1 << 30) - 1;
		let mut size = self
			.bytes
			.len()
			.saturating_add(sql.len())
			.saturating_add(64);
		for parameter in parameters {
			size = size
				.saturating_add(8)
				.saturating_add(parameter.bytes.as_ref().map_or(0, Bytes::len));
		}
		if self.commands.len() == MAX_COMMANDS
			|| parameters.len() > u16::MAX as usize
			|| size > MAX_BYTES
		{
			return Err(DriverError::Encode(
				"PostgreSQL pipeline exceeds its wire budget".into(),
			));
		}
		frontend::parse("", sql, parameters.iter().map(|p| p.oid), &mut self.bytes)?;
		frontend::bind(
			"",
			"",
			[1],
			parameters,
			|param, output| match &param.bytes {
				Some(bytes) => {
					output.extend_from_slice(bytes);
					Ok(IsNull::No)
				}
				None => Ok(IsNull::Yes),
			},
			[1],
			&mut self.bytes,
		)
		.map_err(|error| match error {
			frontend::BindError::Conversion(error) => DriverError::Encode(error),
			frontend::BindError::Serialization(error) => DriverError::Encode(Box::new(error)),
		})?;
		frontend::describe(PG_PORTAL, "", &mut self.bytes)?;
		frontend::execute("", 0, &mut self.bytes)?;
		self.commands.push_back(Command::Extended(tag));
		Ok(())
	}
}

enum Reply {
	Show,
	Parse(Option<&'static str>),
	Bind(Option<&'static str>),
	Describe(Option<&'static str>),
	Command(Option<&'static str>),
	Rows(Arc<[PgColumn]>),
	Draining(DriverError),
	Ready,
	Finished,
}

enum Completion {
	Awaiting,
	Confirmed,
}

pub(super) struct Response {
	remaining: Option<usize>,
	state: Reply,
	pending: VecDeque<Command>,
	output: Output,
	target: Session,
	purpose: Target,
	completion: Completion,
	pub(super) result: PgQueryResult,
}

impl Response {
	fn advance(&mut self) {
		self.state = match self.pending.pop_front() {
			Some(Command::Show) => Reply::Show,
			Some(Command::Simple(tag)) => Reply::Command(Some(tag)),
			Some(Command::Extended(tag)) => Reply::Parse(tag),
			None => Reply::Ready,
		};
	}

	pub(super) async fn next(
		&mut self,
		connection: &mut Connection,
	) -> Result<Option<PgRow>, DriverError> {
		self.receive(connection, Boundary::Result).await
	}

	// FATAL errors can end the connection without a final ReadyForQuery.
	// Preserve the server's original diagnosis at both protocol boundaries.
	async fn receive(
		&mut self,
		connection: &mut Connection,
		boundary: Boundary,
	) -> Result<Option<PgRow>, DriverError> {
		match self.read_until(connection, boundary).await {
			Err(_) if matches!(self.completion, Completion::Confirmed) => {
				// CommandComplete is authoritative. A missing or invalid final
				// ReadyForQuery only defeats reuse of this socket.
				connection.session = Session::Unconfirmed;
				Ok(None)
			}
			Err(_) if matches!(self.state, Reply::Draining(_)) => {
				let Reply::Draining(error) = std::mem::replace(&mut self.state, Reply::Finished)
				else {
					unreachable!()
				};
				Err(error)
			}
			result => result,
		}
	}

	pub(super) async fn finish_point_startup(
		&mut self,
		connection: &mut Connection,
	) -> Result<(), DriverError> {
		self.receive(connection, Boundary::PointStartup).await?;
		if !matches!(self.state, Reply::Parse(None)) {
			return Err(DriverError::Protocol("missing point startup response"));
		}
		Ok(())
	}

	async fn read_until(
		&mut self,
		connection: &mut Connection,
		boundary: Boundary,
	) -> Result<Option<PgRow>, DriverError> {
		loop {
			let message = connection
				.drive(&mut self.output, &mut self.remaining)
				.await?;
			match (&self.state, message) {
				(_, Message::NoticeResponse(_)) => {}
				(_, Message::ParameterStatus(status)) => check_parameter(&status)?,
				(Reply::Draining(_), Message::ReadyForQuery(ready))
					if matches!(self.output, Output::Sent) =>
				{
					connection.session = match (self.target, ready.status()) {
						(Session::Idle, PG_READY_IDLE) => Session::Idle,
						(Session::Active | Session::Failed, PG_READY_FAILED) => Session::Failed,
						_ => Session::Unconfirmed,
					};
					let Reply::Draining(error) =
						std::mem::replace(&mut self.state, Reply::Finished)
					else {
						unreachable!()
					};
					return Err(
						if self.purpose == Target::Commit && connection.session == Session::Idle {
							DriverError::RejectedCommit(Box::new(error))
						} else {
							error
						},
					);
				}
				(Reply::Draining(_), _) => {
					return Err(DriverError::Protocol("unexpected message after error"));
				}
				(_, Message::ErrorResponse(error)) => {
					self.pending.clear();
					self.state = Reply::Draining(DriverError::server(error)?);
				}
				(Reply::Parse(tag), Message::ParseComplete) => self.state = Reply::Bind(*tag),
				(Reply::Bind(tag), Message::BindComplete) => self.state = Reply::Describe(*tag),
				(Reply::Describe(tag), Message::NoData) => self.state = Reply::Command(*tag),
				(Reply::Show, Message::RowDescription(body)) => {
					self.state = Reply::Rows(PgColumn::console(body)?);
				}
				(Reply::Describe(None), Message::RowDescription(body)) => {
					self.state = Reply::Rows(PgColumn::read(body)?)
				}
				(Reply::Rows(columns), Message::DataRow(body)) => {
					return PgRow::read(columns, body).map(Some);
				}
				(Reply::Command(None), Message::EmptyQueryResponse) => self.advance(),
				(Reply::Command(_) | Reply::Rows(_), Message::CommandComplete(command)) => {
					let tag = command.tag()?;
					let expected = match self.state {
						Reply::Command(tag) => tag,
						Reply::Rows(_) if self.purpose == Target::Console => {
							Some(PGBOUNCER_TAG_SHOW)
						}
						_ => None,
					};
					if let Some(expected) = expected
						&& expected != tag
					{
						let error = DriverError::Protocol("unexpected command tag");
						return Err(
							if self.purpose == Target::Commit && tag == PG_TAG_ROLLBACK {
								DriverError::RejectedCommit(Box::new(error))
							} else {
								error
							},
						);
					}
					// Only a successful rollback to a savepoint can recover a
					// failed transaction here. EmptyQueryResponse leaves it failed.
					if self.target == Session::Failed {
						if tag != PG_TAG_ROLLBACK {
							return Err(DriverError::Protocol("unexpected recovery command"));
						}
						self.target = Session::Active;
					}
					if matches!(self.purpose, Target::Commit | Target::Rollback) {
						self.completion = Completion::Confirmed;
					}
					if let Some(count) = tag
						.rsplit(' ')
						.next()
						.and_then(|count| count.parse::<u64>().ok())
					{
						self.result.affected = self
							.result
							.affected
							.checked_add(count)
							.ok_or(DriverError::Protocol("row count overflow"))?;
					}
					self.advance();
					// Yield at each change of ownership. The pool finishes
					// transaction control even if the caller goes away.
					if matches!(boundary, Boundary::PointStartup) && tag == PG_TAG_SET
						|| self.purpose == Target::PointRead
							&& matches!(self.state, Reply::Parse(Some(PG_TAG_ROLLBACK)))
					{
						return Ok(None);
					}
				}
				(Reply::Ready, Message::ReadyForQuery(ready))
					if matches!(self.output, Output::Sent) =>
				{
					if !matches!(
						(self.target, ready.status()),
						(Session::Idle, PG_READY_IDLE)
							| (Session::Active, PG_READY_ACTIVE)
							| (Session::Failed, PG_READY_FAILED)
					) {
						return Err(DriverError::Protocol("unexpected transaction status"));
					}
					connection.session = self.target;
					self.state = Reply::Finished;
					return Ok(None);
				}
				_ => return Err(DriverError::Protocol("unexpected PostgreSQL message")),
			}
		}
	}
}
