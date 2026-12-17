//! Typed, bounded server-sent events. The HTTP body owns the producer.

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

use crate::result::{EventStream, ResponseMeta};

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

pub(crate) fn read_last_event_id(headers: &HeaderMap) -> Result<Option<&str>, ()> {
	let mut ids = headers.get_all(HTTP_HEADER_LAST_EVENT_ID).iter();
	let Some(value) = ids.next() else {
		return Ok(None);
	};
	let id = std::str::from_utf8(value.as_bytes()).map_err(|_| ())?;
	if ids.next().is_some() || id.is_empty() || !valid_event_id(id) {
		return Err(());
	}
	Ok(Some(id))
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
		let data = json::serialize_to_string(
			&FiniteFloats(&value),
			SerializeOptions {
				limits: JsonLimits {
					max_size: self.max_frame_size,
					max_depth: MAX_JSON_DEPTH,
				},
				format: JsonFormat::Compact,
			},
		)
		.map_err(EventStreamError::Serialization)?;
		self.sender
			.send(&sse::Event {
				event_type: event_type.to_owned(),
				data,
				id,
			})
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

pub(crate) struct PendingEventStream {
	options: sse::ServerOptions,
	producer: ErasedProducer,
}

impl fmt::Debug for PendingEventStream {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PendingEventStream")
			.finish_non_exhaustive()
	}
}

impl PendingEventStream {
	#[cfg(feature = "coherence")]
	pub(crate) fn subscription(subscription: crate::coherence::Subscription) -> Self {
		use vorma_contract::contract::{COHERENCE_INVALIDATE_EVENT, COHERENCE_RESET_EVENT};
		Self {
			options: sse::ServerOptions {
				buffer_capacity: NonZeroUsize::MIN,
				max_frame_size: NonZeroUsize::new(DEFAULT_STREAM_FRAME_SIZE)
					.expect("positive frame size"),
				keepalive_interval: Some(Duration::from_secs(15)),
				cancellation_token: CancellationToken::new(),
			},
			producer: Box::new(move |mut delivery| {
				async move {
					let (event, indices) = match subscription.next().await {
						Some(indices) => (COHERENCE_INVALIDATE_EVENT, indices),
						None => (COHERENCE_RESET_EVENT, Vec::new()),
					};
					delivery.send(event, indices, None).await
				}
				.boxed()
			}),
		}
	}

	pub(crate) fn validate(&self) -> Result<(), sse::ServerOptionsError> {
		if self.options.max_frame_size.get() < MIN_STREAM_FRAME_SIZE {
			return Err(sse::ServerOptionsError);
		}
		self.options.validate()
	}

	pub(crate) fn start(self) -> Result<sse::Body<EventStreamError>, sse::ServerOptionsError> {
		let max_frame_size = self.options.max_frame_size.get();
		sse::serve(self.options, move |sender, _| {
			(self.producer)(Delivery {
				sender,
				max_frame_size,
			})
		})
		.map(http::Response::into_body)
	}
}

impl<Event: Serialize + 'static, DeclaredError: Serialize + Send + 'static>
	EventStream<Event, DeclaredError>
{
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
			pending: PendingEventStream {
				producer,
				options: sse::ServerOptions {
					buffer_capacity: NonZeroUsize::MIN,
					max_frame_size: NonZeroUsize::new(DEFAULT_STREAM_FRAME_SIZE)
						.expect("positive frame size"),
					keepalive_interval: None,
					cancellation_token: CancellationToken::new(),
				},
			},
		}
	}

	/// Bound each encoded frame including its SSE fields and delimiters. Clients
	/// expecting larger frames must independently authorize a larger receive limit.
	/// The bound must accommodate the terminal success event.
	pub fn set_max_frame_size(mut self, bytes: NonZeroUsize) -> Self {
		self.pending.options.max_frame_size = bytes;
		self
	}

	/// Emit SSE comments while idle. A zero or unrepresentable interval is invalid.
	pub fn set_keepalive_interval(mut self, interval: Duration) -> Self {
		self.pending.options.keepalive_interval = Some(interval);
		self
	}

	/// Stop delivery and cancel the producer when this token is cancelled. The
	/// HTTP body never cancels this parent. Abrupt shutdown does not signal success.
	pub fn set_cancellation_token(mut self, token: CancellationToken) -> Self {
		self.pending.options.cancellation_token = token;
		self
	}
}
