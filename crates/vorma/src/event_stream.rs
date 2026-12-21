//! Typed, bounded server-sent events. The HTTP body owns the producer.

use bytes::Bytes;
use futures_util::stream::{BoxStream, StreamExt};
use http_body_util::{BodyExt, StreamBody, combinators::UnsyncBoxBody};
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::num::NonZeroUsize;
use std::time::Duration;

use futures_util::future::{BoxFuture, FutureExt};
use http::HeaderMap;
use primitives_rs::__internal::contract::HTTP_HEADER_LAST_EVENT_ID;
use primitives_rs::http::sse;
use primitives_rs::serialization::json::{
	self, FiniteFloats, JsonFormat, JsonLimits, SerializeOptions,
};
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use vorma_contract::contract::{
	DEFAULT_STREAM_FRAME_SIZE, MAX_JSON_DEPTH, MIN_STREAM_FRAME_SIZE, STREAM_EVENT_DATA,
	STREAM_EVENT_END, STREAM_EVENT_ERROR,
};

use crate::result::{EventStream, EventStreamStart, ResponseMeta};

/// An event producer stopped without successfully completing the response.
#[derive(Debug)]
pub enum EventStreamFailure<DeclaredError> {
	/// Report an application error to the caller as the final event. The HTTP status
	/// and headers have already been sent.
	Declared(DeclaredError),
	/// Stop the response without disclosing a private failure to the client.
	Failed(EventStreamError),
}

impl<DeclaredError> From<EventStreamError> for EventStreamFailure<DeclaredError> {
	fn from(error: EventStreamError) -> Self {
		Self::Failed(error)
	}
}

impl<DeclaredError> EventStreamFailure<DeclaredError> {
	/// Stop the response with a private error. The client sees an interrupted stream.
	pub fn internal(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
		Self::Failed(EventStreamError::Producer(error.into()))
	}
}

/// A private producer or transport failure after the stream opened.
#[derive(Debug)]
pub enum EventStreamError {
	/// The producer failed. The message and cause stay on the server.
	Producer(Box<dyn std::error::Error + Send + Sync>),
	/// Serialization failed or exceeded the encoded size limit.
	Serialization(json::JsonError),
	/// The event ID would be changed or rejected by the HTTP transport.
	InvalidEventId,
	/// The client disconnected, the parent cancelled, or the frame could not be sent.
	Send(sse::SendError),
}

impl fmt::Display for EventStreamError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::Producer(_) => "event producer failed",
			Self::Serialization(_) => "event serialization failed",
			Self::InvalidEventId => "the event ID cannot round-trip through Last-Event-ID",
			Self::Send(_) => "event delivery failed",
		})
	}
}

impl std::error::Error for EventStreamError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Producer(error) => Some(error.as_ref()),
			Self::Serialization(error) => Some(error),
			Self::InvalidEventId => None,
			Self::Send(error) => Some(error),
		}
	}
}

fn valid_event_id(id: &str) -> bool {
	id.trim_matches([' ', '\t']) == id
		&& !id
			.bytes()
			.any(|byte| byte == 0x7f || (byte < 0x20 && byte != b'\t'))
}

/// The Last-Event-ID header was repeated, empty or malformed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidLastEventId;

impl std::fmt::Display for InvalidLastEventId {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter.write_str("invalid event stream cursor")
	}
}

impl std::error::Error for InvalidLastEventId {}

pub(crate) fn read_last_event_id(headers: &HeaderMap) -> Result<Option<&str>, InvalidLastEventId> {
	let mut ids = headers.get_all(HTTP_HEADER_LAST_EVENT_ID).iter();
	let Some(value) = ids.next() else {
		return Ok(None);
	};
	let id = std::str::from_utf8(value.as_bytes()).map_err(|_| InvalidLastEventId)?;
	if ids.next().is_some() || id.is_empty() || !valid_event_id(id) {
		return Err(InvalidLastEventId);
	}
	Ok(Some(id))
}

pub(crate) fn encode_frame<Value: Serialize>(
	event_type: &'static str,
	value: Value,
	id: Option<String>,
) -> Result<Bytes, EventStreamError> {
	let event = make_event(event_type, value, id, DEFAULT_STREAM_FRAME_SIZE)?;
	sse::encode_event(&event, DEFAULT_STREAM_FRAME_SIZE)
		.map(Bytes::from)
		.map_err(|error| EventStreamError::Send(sse::SendError::Encode(error)))
}

fn make_event<Value: Serialize>(
	event_type: &'static str,
	value: Value,
	id: Option<String>,
	max_frame_size: usize,
) -> Result<sse::Event, EventStreamError> {
	let data = json::serialize_to_string(
		&FiniteFloats(&value),
		SerializeOptions {
			limits: JsonLimits {
				max_size: max_frame_size,
				max_depth: MAX_JSON_DEPTH,
			},
			format: JsonFormat::Compact,
		},
	)
	.map_err(EventStreamError::Serialization)?;

	Ok(sse::Event {
		event_type: event_type.to_owned(),
		data,
		id,
	})
}

struct Delivery {
	sender: sse::EventSender,
	max_frame_size: usize,
}

impl Delivery {
	async fn send<Value: Serialize>(
		&mut self,
		event_type: &'static str,
		value: Value,
		id: Option<String>,
	) -> Result<(), EventStreamError> {
		let event = make_event(event_type, value, id, self.max_frame_size)?;
		self.sender
			.send(&event)
			.await
			.map_err(EventStreamError::Send)
	}
}

/// The producer borrows the response until it returns. A send waits for bounded
/// capacity. Success confirms that Vorma queued a frame. It does not confirm
/// delivery to the client.
pub struct EventSender<'response, Event> {
	delivery: &'response mut Delivery,
	event: PhantomData<fn(Event)>,
}

impl<Event: Serialize> EventSender<'_, Event> {
	/// Send a value without changing the last event ID.
	pub async fn send(&mut self, value: Event) -> Result<(), EventStreamError> {
		self.delivery.send(STREAM_EVENT_DATA, value, None).await
	}

	/// Send a value with a replay cursor. An empty ID clears the previous cursor.
	/// The application defines what replay from an ID means.
	pub async fn send_with_id(
		&mut self,
		value: Event,
		id: impl Into<String>,
	) -> Result<(), EventStreamError> {
		let id = id.into();
		if !valid_event_id(&id) {
			return Err(EventStreamError::InvalidEventId);
		}
		self.delivery.send(STREAM_EVENT_DATA, value, Some(id)).await
	}
}

/// An async closure that can send events for the duration of a response.
/// Tokio can move the producer and its future between threads.
pub trait EventProducer<'response, Event, DeclaredError>:
	AsyncFnOnce(EventSender<'response, Event>) -> Result<(), EventStreamFailure<DeclaredError>>
	+ FnOnce(EventSender<'response, Event>) -> Self::Production
	+ Send
	+ 'static
{
	/// The producer's future can borrow the sender until the producer returns.
	type Production: Future<Output = Result<(), EventStreamFailure<DeclaredError>>> + Send;
}

// AsyncFnOnce lets Rust infer the async closure's argument type. FnOnce
// exposes its associated future so we can require Send for every borrow.
impl<'response, Event, DeclaredError, Produce, Production>
	EventProducer<'response, Event, DeclaredError> for Produce
where
	Produce: AsyncFnOnce(EventSender<'response, Event>) -> Result<(), EventStreamFailure<DeclaredError>>
		+ FnOnce(EventSender<'response, Event>) -> Production
		+ Send
		+ 'static,
	Production: Future<Output = Result<(), EventStreamFailure<DeclaredError>>> + Send,
{
	type Production = Production;
}

type ErasedProducer =
	Box<dyn FnOnce(Delivery) -> BoxFuture<'static, Result<(), EventStreamError>> + Send>;

pub(crate) type StreamingBody = UnsyncBoxBody<Bytes, sse::BodyError<EventStreamError>>;

enum Producer {
	Push {
		producer: ErasedProducer,
		options: sse::ServerOptions,
	},
	Pull(BoxStream<'static, Result<Bytes, EventStreamError>>),
}

pub(crate) struct PendingEventStream(Producer);

fn default_options() -> sse::ServerOptions {
	sse::ServerOptions {
		buffer_capacity: NonZeroUsize::MIN,
		max_frame_size: NonZeroUsize::new(DEFAULT_STREAM_FRAME_SIZE).expect("positive frame size"),
		keepalive_interval: None,
		cancellation_token: CancellationToken::new(),
	}
}

impl fmt::Debug for PendingEventStream {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PendingEventStream")
			.finish_non_exhaustive()
	}
}

impl PendingEventStream {
	pub(crate) fn pull(frames: BoxStream<'static, Result<Bytes, EventStreamError>>) -> Self {
		Self(Producer::Pull(frames))
	}

	#[cfg(feature = "coherence")]
	pub(crate) fn subscription(subscription: crate::coherence::Subscription) -> Self {
		use primitives_rs::__internal::contract::SSE_KEEPALIVE_FRAME;
		use vorma_contract::contract::{COHERENCE_INVALIDATE_EVENT, COHERENCE_RESET_EVENT};
		Self::pull(
			futures_util::stream::unfold(
				Some(Box::pin(subscription.next())),
				|pending| async move {
					let mut next = pending?;
					let (event, indices) =
						match tokio::time::timeout(Duration::from_secs(15), &mut next).await {
							Ok(Some(indices)) => (COHERENCE_INVALIDATE_EVENT, indices),
							Ok(None) => (COHERENCE_RESET_EVENT, Vec::new()),
							Err(_) => {
								return Some((
									Ok(Bytes::from_static(SSE_KEEPALIVE_FRAME)),
									Some(next),
								));
							}
						};
					Some((encode_frame(event, indices, None), None))
				},
			)
			.boxed(),
		)
	}

	pub(crate) fn validate(&self) -> Result<(), sse::ServerOptionsError> {
		let Producer::Push { options, .. } = &self.0 else {
			return Ok(());
		};
		if options.max_frame_size.get() < MIN_STREAM_FRAME_SIZE {
			return Err(sse::ServerOptionsError);
		}
		options.validate()
	}

	pub(crate) fn start(self) -> Result<StreamingBody, sse::ServerOptionsError> {
		match self.0 {
			Producer::Pull(frames) => Ok(StreamBody::new(frames.map(|result| {
				result
					.map(http_body::Frame::data)
					.map_err(sse::BodyError::Producer)
			}))
			.boxed_unsync()),
			Producer::Push { producer, options } => {
				let max_frame_size = options.max_frame_size.get();
				sse::serve(options, move |sender, _| {
					producer(Delivery {
						sender,
						max_frame_size,
					})
				})
				.map(|response| response.into_body().boxed_unsync())
			}
		}
	}
}

impl<Event: Serialize + 'static, DeclaredError: Serialize + Send + 'static>
	EventStream<Event, DeclaredError>
{
	fn producer_options(&mut self) -> Option<&mut sse::ServerOptions> {
		match &mut self.start {
			EventStreamStart::Produce(PendingEventStream(Producer::Push { options, .. })) => {
				Some(options)
			}
			EventStreamStart::Redirect { .. } => {
				self.meta.make_invalid(
					"producer options cannot be applied to a stream redirect".to_owned(),
				);
				None
			}
			EventStreamStart::Produce(PendingEventStream(Producer::Pull(_))) => {
				self.meta
					.make_invalid("producer options require a push producer".to_owned());
				None
			}
		}
	}

	/// Start a producer after request processing and response validation. Return
	/// `Ok(())` to end cleanly or [`EventStreamFailure::Declared`] to send a
	/// typed final error. Disconnect, shutdown or a private failure can truncate
	/// the response. No retries, replay or delivery guarantees are implicit.
	/// Use an async closure such as `async move |mut sender| { ... }`. The
	/// sender borrows this stream, so a detached task cannot retain it after
	/// the producer returns and Vorma starts writing the terminal event.
	///
	/// Vorma queues at most one frame. The default frame bound is 1 MiB including
	/// framing. Values may contain at most 127 nested arrays or objects.
	/// No idle keepalive or external cancellation is configured.
	pub fn new<Produce>(producer_fn: Produce) -> Self
	where
		Produce: for<'response> EventProducer<'response, Event, DeclaredError>,
	{
		let producer: ErasedProducer = Box::new(move |mut delivery| {
			async move {
				let sender = EventSender {
					delivery: &mut delivery,
					event: PhantomData,
				};
				match producer_fn(sender).await {
					Ok(()) => delivery.send(STREAM_EVENT_END, (), None).await,
					Err(EventStreamFailure::Declared(error)) => {
						delivery.send(STREAM_EVENT_ERROR, error, None).await
					}
					Err(EventStreamFailure::Failed(error)) => Err(error),
				}
			}
			.boxed()
		});
		Self {
			meta: ResponseMeta::default(),
			types: PhantomData,
			start: EventStreamStart::Produce(PendingEventStream(Producer::Push {
				producer,
				options: default_options(),
			})),
		}
	}

	/// Bound each encoded frame including its SSE fields and delimiters. Clients
	/// expecting larger frames must independently authorize a larger receive limit.
	/// The bound must accommodate the terminal success event.
	pub fn set_max_frame_size(mut self, bytes: NonZeroUsize) -> Self {
		if let Some(options) = self.producer_options() {
			options.max_frame_size = bytes;
		}
		self
	}

	/// Emit SSE comments while idle. A zero or unrepresentable interval is invalid.
	pub fn set_keepalive_interval(mut self, interval: Duration) -> Self {
		if let Some(options) = self.producer_options() {
			options.keepalive_interval = Some(interval);
		}
		self
	}

	/// Stop delivery and cancel the producer when this token is cancelled. The
	/// HTTP body never cancels this parent. Abrupt shutdown does not signal success.
	pub fn set_cancellation_token(mut self, token: CancellationToken) -> Self {
		if let Some(options) = self.producer_options() {
			options.cancellation_token = token;
		}
		self
	}
}
