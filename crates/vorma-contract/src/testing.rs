//! Versioned request-test protocol. Raw application data has no Debug output.
//! Omitting capture options excludes application bodies and headers from reports.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU32, NonZeroUsize};

/// Ordered requests to one application-provided test service. No automatic retries.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TestBatch {
	/// Protocol version, equal to the framework test-service format version.
	pub format_version: u32,
	/// Limit on the whole child process, including startup, all requests and shutdown.
	pub process_timeout_millis: NonZeroU32,
	/// Run in order after validating the entire batch.
	pub requests: Vec<TestRequest>,
}

/// A direct Tower request. It can mutate state or cause external effects.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TestRequest {
	/// HTTP method sent unchanged.
	pub method: String,
	/// Origin-form path with optional query. No schemes, host or fragment.
	pub target: String,
	/// Header pairs in application order. Supply any required Host and Origin explicitly.
	#[serde(default)]
	pub headers: Vec<(String, String)>,
	/// Exact HTTP payload. No implicit content type or serialization.
	#[serde(default)]
	pub body: Vec<u8>,
	/// Bounds readiness, handler execution, and body consumption together.
	pub timeout_millis: NonZeroU32,
	/// Maximum body bytes consumed, including event framing. Decoded event
	/// strings including repeated IDs share a budget of three times this
	/// size to allow for UTF-8 replacement while bounding retained data.
	pub max_response_bytes: NonZeroUsize,
	/// Stop at this many data events. An earlier terminal event requires
	/// clean EOF within the remaining byte budget and time limit.
	pub max_events: NonZeroUsize,
	/// Interpret event streams as typed Vorma endpoints by default. For an
	/// ordinary server-sent event handler, explicitly select raw framing.
	#[serde(default)]
	pub event_protocol: EventProtocol,
	/// Explicit opt-in to disclose selected data in the machine-readable output.
	#[serde(default)]
	pub capture: Capture,
}

/// Semantics for responses with the server-sent events media type.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EventProtocol {
	/// Require the Vorma event vocabulary, JSON payloads and clean termination.
	#[default]
	Vorma,
	/// Accept arbitrary SSE payloads. EOF does not prove Vorma completion.
	Raw,
}

/// Opt into output containing application data, which can include secrets.
#[derive(Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Capture {
	/// Include these response header names and all their values.
	#[serde(default)]
	pub header_names: BTreeSet<String>,
	/// Include body bytes or event records. Treat the output as sensitive.
	#[serde(default)]
	pub include_body: bool,
}

/// Versioned report. Comparisons preserve request order without printing values.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TestReport {
	/// Test-service format version.
	pub format_version: u32,
	/// One entry per input request, including those left unstarted.
	pub outcomes: Vec<RequestOutcome>,
}

/// How far an attempted operation got. Only unstarted requests are known
/// not to have reached a handler.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum RequestOutcome {
	/// No handler invocation.
	NotDispatched {
		/// Reason for leaving the request unstarted.
		reason: NotDispatched,
	},
	/// No response headers. The application may have applied effects.
	EffectsUnknown {
		/// Why no response could be confirmed.
		reason: ResponseFailure,
	},
	/// Response headers were received. An incomplete body is not proof
	/// that side effects failed or rolled back.
	Response {
		/// HTTP status, including application errors.
		status: u16,
		/// Captured header values by lower-case name, in their original order.
		headers: BTreeMap<String, Vec<Vec<u8>>>,
		/// Explicitly requested application data.
		body: CapturedBody,
		/// End of the stream, selected limit, or failure.
		completion: Completion,
	},
}

/// Reason an operation never reached the application.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NotDispatched {
	/// Invalid batch prevented all dispatches. The offending row is identified by position.
	InvalidRequest,
	/// A different request in this batch was invalid.
	InvalidBatch,
	/// The service failed readiness.
	ServiceUnavailable,
	/// Readiness exceeded the deadline.
	Timeout,
	/// Caller stopped the test.
	Cancelled,
	/// Earlier operation failed or was interrupted.
	EarlierFailure,
}

/// Failure while waiting for response headers after dispatch.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResponseFailure {
	/// The service returned an error.
	Service,
	/// The deadline expired.
	Timeout,
	/// The caller stopped the operation.
	Cancelled,
}

/// Selected body output. No implicit decoding of binary data.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
	tag = "kind",
	content = "value",
	rename_all = "camelCase",
	deny_unknown_fields
)]
pub enum CapturedBody {
	/// Suppressed because the caller omitted body capture.
	Omitted,
	/// Byte prefix up to the selected limit or error.
	Bytes(Vec<u8>),
	/// Complete server-sent events within both limits.
	Events(Vec<CapturedEvent>),
}

/// Decoded event. Its data and cursor may contain application secrets.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapturedEvent {
	/// Event type.
	pub event_type: String,
	/// Effective cursor, including the previous cursor for an event lacking one.
	pub id: Option<String>,
	/// Uninterpreted payload.
	pub data: String,
}

/// What ended body consumption.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Completion {
	/// Body ended normally. A Vorma event stream also sent a valid end event.
	Complete,
	/// The caller selected raw SSE and the body ended without a transport error.
	RawStreamEof,
	/// Selected event count was reached. The stream was closed by the reader.
	EventLimit,
	/// Body or decoded event capture exceeded its byte budget.
	ByteLimit,
	/// A declared stream error was followed by clean EOF.
	DeclaredStreamError,
	/// An unknown, malformed or out-of-order event violated the stream protocol.
	InvalidStream,
	/// The event stream ended before a terminal message arrived.
	IncompleteStream,
	/// Body transport failed. Application effects may have occurred.
	BodyError,
	/// Deadline elapsed. Application effects may have occurred.
	Timeout,
	/// Caller cancelled. Application effects may have occurred.
	Cancelled,
}

impl RequestOutcome {
	/// True only when a complete response or the requested event count arrived.
	pub fn finished(&self) -> bool {
		matches!(
			self,
			Self::Response {
				completion: Completion::Complete
					| Completion::RawStreamEof
					| Completion::DeclaredStreamError
					| Completion::EventLimit,
				..
			}
		)
	}
}

impl TestReport {
	/// Zero-based indices of differences, including additional or missing requests.
	/// Compares exactly the captured values. Suppressed data is never compared.
	pub fn differing_requests(&self, other: &Self) -> Vec<usize> {
		let size = self.outcomes.len().max(other.outcomes.len());
		(0..size)
			.filter(|&index| self.outcomes.get(index) != other.outcomes.get(index))
			.collect()
	}
}
