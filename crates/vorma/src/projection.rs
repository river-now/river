//! Use [protected projections](crate::ApiEndpoint::protected_projection) for
//! data that requires authorization. Declare commands, action
//! identifiers, and concurrency preconditions in the application's own
//! typed mutation inputs. Keep private state on the server.
//!
//! For incremental output, commit each change and its event together. Read
//! the visible state and its exact cursor in one consistent database snapshot.
//! For example, store the sequence returned by a transactional topic publish
//! in the checkpoint alongside the updated data. Reading the checkpoint and
//! then the topic head in separate Read Committed queries can skip a change
//! that commits between the reads, even in a single transaction.
//! Each [`EventStream::projection`] subscription starts from that pair or
//! obtains a fresh pair directly from the stream. The application's public
//! types implement serialization and [`crate::TsGen`] independently of its
//! storage types.

use crate::access::{Access, AccessFailure, CheckInput, CheckedReads, ReadDeadline};
use crate::event_stream::encode_frame;
use crate::execution::run_isolated;
use crate::outcome::HandlerLabel;
use crate::{EventStream, EventStreamFailure};
use futures_util::future::{BoxFuture, FutureExt};
use futures_util::stream::{BoxStream, StreamExt};
use serde::Serialize;
use std::num::{NonZeroU32, NonZeroU128};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, sleep_until, timeout_at};
use vorma_contract::contract::PROJECTION_CURSOR_SEPARATOR;
pub use vorma_contract::contract::{ProjectionFailure, ProjectionFrame, ProjectionSnapshot};
use vorma_contract::contract::{STREAM_EVENT_DATA, STREAM_EVENT_END, STREAM_EVENT_ERROR};

/// Public replay identity for a single authorized projection. Never use a
/// cursor as authority. Its scope must change across instances, principals,
/// visibility changes and incompatible projection formats. Share a scope
/// across endpoints only when they authorize and resume the same projection.
/// Use an opaque public identifier for that combination, never a credential.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProjectionCursor {
	scope: NonZeroU128,
	sequence: i64,
}

impl ProjectionCursor {
	/// Zero precedes the first event. Negative positions are invalid.
	pub fn new(scope: NonZeroU128, sequence: i64) -> Option<Self> {
		(sequence >= 0).then_some(Self { scope, sequence })
	}

	/// Pair a query or loader result with its position in the same read.
	pub fn snapshot<Projection>(self, projection: Projection) -> ProjectionSnapshot<Projection> {
		ProjectionSnapshot {
			projection,
			cursor: self.encode(),
		}
	}

	fn encode(self) -> String {
		format!(
			"{}{PROJECTION_CURSOR_SEPARATOR}{}",
			self.scope, self.sequence
		)
	}

	fn decode(value: &str) -> Option<Self> {
		let (scope, sequence) = value.split_once(PROJECTION_CURSOR_SEPARATOR)?;
		let cursor = Self::new(scope.parse().ok()?, sequence.parse().ok()?)?;
		(cursor.encode() == value).then_some(cursor)
	}

	fn follows(self, previous: Self) -> bool {
		self.scope == previous.scope && Some(self.sequence) == previous.sequence.checked_add(1)
	}
}

type NotificationResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// How long an idle projection may wait before a new authorized read. Choose
/// the interval according to the application's revocation policy and any
/// known grant expiry. Every read must check that the grant is still valid.
pub struct ProjectionWait {
	deadline: Option<ReadDeadline>,
	reauthorize_after_millis: NonZeroU32,
	notification: Option<BoxFuture<'static, NotificationResult>>,
}

impl ProjectionWait {
	/// Recheck access and the cursor on the application timer alone.
	pub fn timer(reauthorize_after_millis: NonZeroU32) -> Self {
		Self {
			deadline: None,
			reauthorize_after_millis,
			notification: None,
		}
	}

	/// Recheck on the next notification or at the authorization deadline,
	/// whichever comes first. Subscribe **before** reading the source so that
	/// a notification during the read is buffered. For example, subscribe to a
	/// shared Tokio watch channel, then supply `async move { rx.changed().await }`.
	/// Report a closed source as an error. A failed wait ends the stream
	/// without exposing its private cause. Cancellation drops the future.
	pub fn notified<E>(
		reauthorize_after_millis: NonZeroU32,
		notification: impl Future<Output = Result<(), E>> + Send + 'static,
	) -> Self
	where
		E: Into<Box<dyn std::error::Error + Send + Sync>>,
	{
		Self {
			deadline: None,
			reauthorize_after_millis,
			notification: Some(async move { notification.await.map_err(Into::into) }.boxed()),
		}
	}

	async fn until_recheck(self, idle_since: Instant) -> NotificationResult {
		let deadline =
			idle_since + Duration::from_millis(self.reauthorize_after_millis.get().into());
		let wait = async {
			if let Some(notification) = self.notification {
				return timeout_at(deadline, notification).await.unwrap_or(Ok(()));
			}
			sleep_until(deadline).await;
			Ok(())
		};
		match self.deadline {
			Some(limit) => limit.run(wait).await.unwrap_or(Ok(())),
			None => wait.await,
		}
	}
}

/// One fresh authorized read. Release the read transaction before returning.
pub enum ProjectionRead<Projection, Update> {
	/// Complete state, including every change through this position.
	Snapshot {
		/// The authorized scope and sequence reflected in the value.
		cursor: ProjectionCursor,
		/// Replacement public state.
		projection: Projection,
	},
	/// First retained event strictly after the requested position. Vorma
	/// requests a snapshot if this event does not follow it exactly.
	Update {
		/// Current authorized scope and event sequence.
		cursor: ProjectionCursor,
		/// Public incremental output.
		update: Update,
	},
	/// No available event. Supply the actual committed head even when every
	/// event expired. Vorma detects the gap and requests a snapshot.
	Idle {
		/// Authorized head in the same read as the empty event result.
		head: ProjectionCursor,
		/// A bounded wait that owns no database connection or transaction.
		wait: ProjectionWait,
	},
	/// The source is finished. A missing final event still forces resync.
	Complete {
		/// Authorized final head.
		head: ProjectionCursor,
	},
}

enum Position {
	NeedSnapshot,
	Replacing { observed: ProjectionCursor },
	Resuming(ProjectionCursor),
	Following(ProjectionCursor),
}

impl Position {
	fn cursor(&self) -> Option<ProjectionCursor> {
		match self {
			Self::NeedSnapshot | Self::Replacing { .. } => None,
			Self::Resuming(cursor) | Self::Following(cursor) => Some(*cursor),
		}
	}
}

enum Next<Completion> {
	Read,
	Wait {
		wait: ProjectionWait,
		since: Instant,
	},
	End(Completion),
}

struct IdentifiedFrame<Projection, Update> {
	value: ProjectionFrame<Projection, Update>,
	id: String,
}

struct Step<Projection, Update> {
	frame: Option<IdentifiedFrame<Projection, Update>>,
	next: Next<()>,
}

impl Position {
	fn resume(last_event_id: Option<&str>) -> Self {
		last_event_id
			.and_then(ProjectionCursor::decode)
			.map_or(Self::NeedSnapshot, Self::Resuming)
	}

	fn advance<P, U>(&mut self, read: ProjectionRead<P, U>) -> Result<Step<P, U>, &'static str> {
		let frame = match (self.cursor(), read) {
			(None, ProjectionRead::Snapshot { cursor, projection }) => {
				if let Self::Replacing { observed } = self
					&& (observed.scope != cursor.scope || observed.sequence > cursor.sequence)
				{
					return Err("projection snapshot does not cover the observed change");
				}
				*self = Self::Following(cursor);
				IdentifiedFrame {
					value: ProjectionFrame::Snapshot { projection },
					id: cursor.encode(),
				}
			}
			(Some(prior), ProjectionRead::Update { cursor, update }) if cursor.follows(prior) => {
				*self = Self::Following(cursor);
				IdentifiedFrame {
					value: ProjectionFrame::Update {
						after: prior.encode(),
						update,
					},
					id: cursor.encode(),
				}
			}
			(
				Some(prior),
				read @ (ProjectionRead::Idle { head, .. } | ProjectionRead::Complete { head }),
			) if head == prior => {
				let frame = matches!(self, Self::Resuming(_)).then(|| IdentifiedFrame {
					value: ProjectionFrame::Current,
					id: head.encode(),
				});
				*self = Self::Following(head);
				let next = if let ProjectionRead::Idle { wait, .. } = read {
					Next::Wait {
						wait,
						since: Instant::now(),
					}
				} else {
					Next::End(())
				};
				return Ok(Step { frame, next });
			}
			(Some(prior), ProjectionRead::Update { cursor, .. })
				if cursor.scope == prior.scope && cursor.sequence <= prior.sequence =>
			{
				return Err("projection update did not advance");
			}
			(
				Some(prior),
				ProjectionRead::Update {
					cursor: observed, ..
				}
				| ProjectionRead::Idle { head: observed, .. }
				| ProjectionRead::Complete { head: observed },
			) => {
				if matches!(self, Self::Following(_))
					&& prior.scope == observed.scope
					&& observed.sequence < prior.sequence
				{
					return Err("projection head regressed");
				}
				*self = Self::Replacing { observed };
				IdentifiedFrame {
					value: ProjectionFrame::Reset,
					id: String::new(),
				}
			}
			(None, _) | (Some(_), ProjectionRead::Snapshot { .. }) => {
				return Err("expected snapshot and replay reads to match the requested cursor");
			}
		};
		Ok(Step {
			frame: Some(frame),
			next: Next::Read,
		})
	}
}

impl<Projection, Update, DeclaredError>
	EventStream<ProjectionFrame<Projection, Update>, DeclaredError>
where
	Projection: Serialize + Send + 'static,
	Update: Serialize + Send + 'static,
	DeclaredError: Serialize + Send + 'static,
{
	/// Serve data that anyone may read on a public query event endpoint.
	/// Pass [`last_event_id`](crate::ApiEndpointCtx::last_event_id) here.
	/// This producer can queue frames. For data that requires permission,
	/// use [`crate::ApiEndpoint::protected_projection`].
	///
	/// With `None`, read a complete snapshot. With `Some(sequence)`, read the
	/// next retained event or the actual head when no event is available.
	/// Returning a snapshot in place of an event read, a replacement that
	/// misses the observed change or its scope, or a non-advancing event
	/// fails the stream.
	/// Determine the scope and source on the server on every
	/// read. Only the requested sequence comes from the client. A gap, future
	/// position or scope mismatch forces a fresh snapshot. Each idle read
	/// supplies a [bounded wait](ProjectionWait). A wake only requests another
	/// read. It never advances the cursor or authorizes a frame.
	pub fn projection<Read, ReadFuture>(last_event_id: Option<&str>, mut read_fn: Read) -> Self
	where
		Read: FnMut(Option<i64>) -> ReadFuture + Send + 'static,
		ReadFuture: Future<
				Output = Result<
					ProjectionRead<Projection, Update>,
					EventStreamFailure<DeclaredError>,
				>,
			> + Send,
	{
		let mut position = Position::resume(last_event_id);
		Self::new(async move |mut sender| {
			loop {
				let read = read_fn(position.cursor().map(|cursor| cursor.sequence)).await?;
				let step = position
					.advance(read)
					.map_err(EventStreamFailure::internal)?;
				if let Some(frame) = step.frame {
					sender.send_with_id(frame.value, frame.id).await?;
				}
				match step.next {
					Next::Read => {}
					Next::End(()) => return Ok(()),
					Next::Wait { wait, since } => {
						wait.until_recheck(since)
							.await
							.map_err(EventStreamFailure::internal)?;
						tokio::task::consume_budget().await;
					}
				}
			}
		})
	}
}

/// The application must read only data that this grant authorizes. Check
/// mutable permissions together with the snapshot or event in the same
/// consistent read. Use the grant to select the source and cursor scope.
pub struct ProjectionReadCtx<State, Params, Input, G> {
	/// The grant for this read alone.
	pub grant: Arc<G>,
	/// Application state.
	pub state: Arc<State>,
	/// Decoded route parameters.
	pub params: Arc<Params>,
	/// Decoded query input.
	pub input: Arc<Input>,
	/// Read a snapshot for `None`. Otherwise read after this sequence.
	pub after: Option<i64>,
}

impl<S: Send + Sync + 'static> crate::ApiEndpoint<S> {
	/// Serve a protected GET query as a resumable projection. Supply a
	/// nonzero maximum interval between checks while the client is reading.
	/// Each read obtains a fresh grant. A notification, a grant deadline or
	/// the interval ends an idle wait, whichever occurs first. A stalled
	/// receiver cannot authorize more reads. The server cannot retract data
	/// that it has already sent. The grant for a completed read must remain
	/// valid until Vorma delivers the end event, even after a resume acknowledgment.
	///
	/// Return a cursor that identifies the authorized visibility, source,
	/// incarnation and representation. A cursor never supplies a grant.
	/// Recheck mutable permissions in the same transaction as the data.
	/// A policy must verify the original credentials again on each call.
	/// Request extensions contain opening metadata, not updated session state.
	#[track_caller]
	pub fn protected_projection<Params, Input, G, P, U, E, Read, ReadFuture>(
		access: impl Into<Access<S, Params, Input, Arc<G>>>,
		reauthorize_after_millis: NonZeroU32,
		read_fn: Read,
	) -> Self
	where
		Params: crate::ApiPatternParams + Sync,
		Input: crate::ApiEndpointInput + Sync,
		G: Send + Sync + 'static,
		P: Serialize + crate::TsGen + Send + 'static,
		U: Serialize + crate::TsGen + Send + 'static,
		E: Serialize + crate::TsGen + Send + 'static,
		Read: Fn(ProjectionReadCtx<S, Params, Input, G>) -> ReadFuture + Send + Sync + 'static,
		ReadFuture:
			Future<Output = Result<ProjectionRead<P, U>, EventStreamFailure<E>>> + Send + 'static,
	{
		let access = access.into();
		let read_fn = Arc::new(read_fn);
		let interval = Duration::from_millis(reauthorize_after_millis.get().into());
		Self::declare(
			access.clone(),
			crate::ApiEndpointKind::Query,
			http::Method::GET,
			move |ctx: crate::ApiEndpointCtx<S, Params, Input, Arc<G>>| {
				let source = ProjectionSource {
					pattern: ctx.pattern,
					state: ctx.state,
					params: Arc::new(ctx.params),
					input: Arc::new(ctx.input),
					access: access.clone(),
					request: CheckInput {
						request_parts: ctx.request_parts,
						middleware_extensions: ctx.middleware_extensions,
						tasks: ctx.task_ctx.fork_reads().request_only(),
						checks: Default::default(),
					},
					read_fn: read_fn.clone(),
					interval,
				};
				let cursor = Position::resume(ctx.last_event_id.as_deref());
				let pending = crate::event_stream::PendingEventStream::pull(source.frames(cursor));
				std::future::ready(Ok::<_, crate::TerminalOutcome<ProjectionFailure<E>>>(
					EventStream::<ProjectionFrame<P, U>, ProjectionFailure<E>> {
						start: crate::result::EventStreamStart::Produce(pending),
						meta: Default::default(),
						types: std::marker::PhantomData,
					},
				))
			},
		)
	}
}

struct ProjectionSource<S, Params, Input, G, Read> {
	pattern: &'static str,
	state: Arc<S>,
	params: Arc<Params>,
	input: Arc<Input>,
	access: Access<S, Params, Input, Arc<G>>,
	request: CheckInput<S>,
	read_fn: Arc<Read>,
	interval: Duration,
}

struct Progress {
	position: Position,
	visibility: Option<Vec<Vec<u8>>>,
	next: Next<ProtectedFrame>,
}

impl Progress {
	fn reset(&mut self) -> Delivery {
		self.position = Position::NeedSnapshot;
		self.visibility = None;
		self.next = Next::Read;
		Delivery::Reset
	}
}

// The receiver can stop polling while a read finishes on its own task.
// Check every private frame again at the point of delivery.
struct ProtectedFrame {
	bytes: bytes::Bytes,
	reads: CheckedReads,
}

enum Delivery {
	Advance,
	Reset,
	Data(ProtectedFrame),
	Terminal(ProtectedFrame),
}

type EncodedFrame = Result<bytes::Bytes, crate::EventStreamError>;

impl<S, Params, Input, G, Read> ProjectionSource<S, Params, Input, G, Read>
where
	S: Send + Sync + 'static,
	Params: Send + Sync + 'static,
	Input: Send + Sync + 'static,
	G: Send + Sync + 'static,
	Read: Send + Sync + 'static,
{
	fn frames<P, U, E, Fut>(self, position: Position) -> BoxStream<'static, EncodedFrame>
	where
		P: Serialize + Send + 'static,
		U: Serialize + Send + 'static,
		E: Serialize + Send + 'static,
		Read: Fn(ProjectionReadCtx<S, Params, Input, G>) -> Fut,
		Fut: Future<Output = Result<ProjectionRead<P, U>, EventStreamFailure<E>>> + Send + 'static,
	{
		let progress = Progress {
			position,
			visibility: None,
			next: Next::Read,
		};
		futures_util::stream::unfold(Some((self, progress)), |mut state| async move {
			let access_failure = |failure| {
				let error = ProjectionFailure::<E>::Access { failure };
				Some((encode_frame(STREAM_EVENT_ERROR, error, None), None))
			};
			loop {
				let (source, mut progress) = state?;
				let label = HandlerLabel::ApiEndpoint(source.pattern);
				// Only a body poll can start another read. An idle wait can finish
				// without requesting any data while the receiver is stalled.
				let Ok((source, progress, result)) = run_isolated(&label, async move {
					let result = source.advance(&mut progress).await;
					(source, progress, result)
				})
				.await
				else {
					let error =
						crate::EventStreamError::Producer("projection reader task failed".into());
					return Some((Err(error), None));
				};
				let delivery = match result {
					Ok(delivery) => delivery,
					Err(EventStreamFailure::Declared(failure)) => return access_failure(failure),
					Err(EventStreamFailure::Failed(error)) => return Some((Err(error), None)),
				};
				let continues = matches!(delivery, Delivery::Data(_));
				match delivery {
					Delivery::Advance => state = Some((source, progress)),
					Delivery::Reset => {
						let reset = encode_frame(
							STREAM_EVENT_DATA,
							ProjectionFrame::<P, U>::Reset,
							Some(String::new()),
						);
						return Some((reset, Some((source, progress))));
					}
					Delivery::Data(frame) | Delivery::Terminal(frame) => {
						if frame.reads.current().is_err() {
							return access_failure(AccessFailure::Unavailable);
						}
						return Some((Ok(frame.bytes), continues.then_some((source, progress))));
					}
				}
			}
		})
		.boxed()
	}

	async fn advance<P, U, E, Fut>(
		&self,
		progress: &mut Progress,
	) -> Result<Delivery, EventStreamFailure<AccessFailure>>
	where
		P: Serialize + Send + 'static,
		U: Serialize + Send + 'static,
		E: Serialize + Send + 'static,
		Read: Fn(ProjectionReadCtx<S, Params, Input, G>) -> Fut,
		Fut: Future<Output = Result<ProjectionRead<P, U>, EventStreamFailure<E>>> + Send + 'static,
	{
		let access_error = EventStreamFailure::Declared;
		match std::mem::replace(&mut progress.next, Next::Read) {
			Next::Read => {}
			Next::End(frame) => return Ok(Delivery::Terminal(frame)),
			Next::Wait { wait, since } => {
				wait.until_recheck(since)
					.await
					.map_err(EventStreamFailure::internal)?;
				return Ok(Delivery::Advance);
			}
		}
		let source = self.request.tasks.coherence();
		let limit = Instant::now() + self.interval;
		let check = async {
			let tasks = self.request.tasks.clone().request_only();
			if !tasks.prepare_reads(source.authoritative_freshness()).await {
				return Err(AccessFailure::Unavailable);
			}
			let request = CheckInput {
				tasks: tasks.fork_reads(),
				checks: Default::default(),
				..self.request.clone()
			};
			self.access
				.prepare(request)
				.await?
				.authorize(&self.params, &self.input)
				.await
		};
		let checked = timeout_at(limit, check)
			.await
			.map_err(|_| access_error(AccessFailure::Unavailable))?
			.map_err(access_error)?;
		let mut conditions = checked
			.conditions
			.ok_or_else(|| access_error(AccessFailure::Unavailable))?;
		let deadline = conditions.reads.limit_to(limit).clone();
		if matches!(
			progress.position,
			Position::Following(_) | Position::Replacing { .. }
		) && progress.visibility != conditions.visibility
		{
			return Ok(progress.reset());
		}
		progress.visibility = conditions.visibility;
		let current = || conditions.reads.current().is_ok();
		if !current() {
			return Err(access_error(AccessFailure::Unavailable));
		}
		let ctx = ProjectionReadCtx {
			grant: checked.grant,
			state: self.state.clone(),
			params: self.params.clone(),
			input: self.input.clone(),
			after: progress.position.cursor().map(|cursor| cursor.sequence),
		};
		let result = deadline.run((self.read_fn)(ctx)).await;
		let Some(result) = result.filter(|_| current()) else {
			// Discard data that the reader produced under an expired grant.
			// A snapshot that cannot finish in time cannot restore the stream.
			if progress.position.cursor().is_none() {
				return Err(access_error(AccessFailure::Unavailable));
			}
			return Ok(progress.reset());
		};
		let read = match result {
			Ok(read) => read,
			Err(EventStreamFailure::Failed(error)) => {
				return Err(EventStreamFailure::Failed(error));
			}
			Err(EventStreamFailure::Declared(error)) => {
				let bytes = encode_frame(
					STREAM_EVENT_ERROR,
					ProjectionFailure::Application { error },
					None,
				)?;
				return Ok(Delivery::Terminal(ProtectedFrame {
					bytes,
					reads: conditions.reads,
				}));
			}
		};
		let step = progress
			.position
			.advance(read)
			.map_err(EventStreamFailure::internal)?;
		progress.next = match step.next {
			Next::Read => Next::Read,
			Next::Wait { mut wait, since } => {
				wait.deadline = Some(deadline);
				Next::Wait { wait, since }
			}
			Next::End(()) => {
				let end = ProtectedFrame {
					bytes: encode_frame(STREAM_EVENT_END, (), None)?,
					reads: conditions.reads.clone(),
				};
				if step.frame.is_none() {
					return Ok(Delivery::Terminal(end));
				}
				// A resume acknowledgment and completion share the same read.
				// The next body poll must still check this grant.
				Next::End(end)
			}
		};
		if let Some(frame) = step.frame {
			let bytes = encode_frame(STREAM_EVENT_DATA, frame.value, Some(frame.id))?;
			return Ok(Delivery::Data(ProtectedFrame {
				bytes,
				reads: conditions.reads,
			}));
		}
		Ok(Delivery::Advance)
	}
}
