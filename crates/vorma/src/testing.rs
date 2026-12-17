//! Opt-in direct HTTP request testing through an application-provided Tower service.
//!
//! Enable `request-testing` in a dedicated development binary. Construct the
//! same service as the application with explicit test state and dependencies,
//! then call [`run_test_service`] as the entire command. Never install this
//! entrypoint in a production server. No listener is opened. The middleware,
//! handlers and body streams are real and can cause external side effects.
//! Cancellation stops waiting for work and drops the response. It never
//! guarantees rollback, and the framework never replays an operation.

use bytes::Bytes;
use http::{HeaderName, HeaderValue, Method, Request, StatusCode, Uri, header::CONTENT_TYPE};
use http_body::Body;
use http_body_util::{BodyExt, Full};
use primitives_rs::__internal::contract::SSE_MEDIA_TYPE;
use primitives_rs::fs::{
	Dir, Durability, Permissions, RelativePath, UnixMode, WriteMode, WriteOptions,
};
use primitives_rs::http::sse::Parser;
use primitives_rs::io::bounded_reads::{ReadOptions, read_to_end};
use primitives_rs::serialization::json::{self, JsonFormat, JsonLimits, SerializeOptions};
use std::collections::BTreeMap;
use std::future::poll_fn;
use std::path::Path;
use tokio::time::{Duration, Instant};
pub use tokio_util::sync::CancellationToken;
use tower_service::Service;
pub use vorma_contract::contract::TEST_SERVICE_FORMAT_VERSION;
use vorma_contract::contract::{
	MAX_JSON_DEPTH, MAX_TEST_BATCH_BYTES, MAX_TEST_REPORT_BYTES, STREAM_EVENT_DATA,
	STREAM_EVENT_END, STREAM_EVENT_ERROR, TEST_SERVICE_ARG,
};
pub use vorma_contract::testing::*;

/// The batch format is unsupported, empty or unreadable. Reports never
/// include raw application input, handler errors, headers or credentials by default.
#[derive(Debug)]
pub enum TestServiceError {
	/// The binary was not invoked through the request-test operation.
	InvalidInvocation,
	/// Empty, malformed or incompatible batch. Nothing was dispatched.
	InvalidBatch,
	/// Could not prepare result storage. Nothing was dispatched.
	OutputUnavailable,
	/// The report could not be written. Effects may have occurred.
	OutputLost,
}
impl std::fmt::Display for TestServiceError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(match self {
			Self::InvalidInvocation => "use the explicit Vorma request test command",
			Self::InvalidBatch => "invalid or incompatible test batch. No requests dispatched",
			Self::OutputUnavailable => "cannot prepare output file. No requests dispatched",
			Self::OutputLost => "test output lost. Effects may have occurred",
		})
	}
}
impl std::error::Error for TestServiceError {}

struct PreparedRequest {
	request: Request<Full<Bytes>>,
	capture_headers: Vec<HeaderName>,
	options: TestRequest,
}

fn prepare(mut options: TestRequest) -> Option<PreparedRequest> {
	let method = Method::from_bytes(options.method.as_bytes()).ok()?;
	let uri = options.target.parse::<Uri>().ok()?;
	if uri.scheme().is_some()
		|| uri.authority().is_some()
		|| !options.target.starts_with('/')
		|| options.target.starts_with("//")
		|| options.target.contains('#')
		|| uri.to_string() != options.target
	{
		return None;
	}
	let mut request = Request::builder()
		.method(method)
		.uri(uri)
		.body(Full::new(Bytes::from(std::mem::take(&mut options.body))))
		.ok()?;
	for (name, value) in std::mem::take(&mut options.headers) {
		let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
		let value = HeaderValue::from_str(&value).ok()?;
		request.headers_mut().try_append(name, value).ok()?;
	}
	let capture_headers = options
		.capture
		.header_names
		.iter()
		.map(|name| HeaderName::from_bytes(name.as_bytes()).ok())
		.collect::<Option<Vec<_>>>()?;
	Some(PreparedRequest {
		request,
		capture_headers,
		options,
	})
}

/// Validate every request before running any of them. Execute in order, stopping
/// on an interrupted or unconfirmed operation. HTTP error statuses are ordinary
/// responses. A deadline or cancellation after dispatch leaves effects unknown.
/// The whole-process timeout is enforced by the CLI, outside the tested runtime.
pub async fn execute_batch<S, B>(
	service: S,
	batch: TestBatch,
	cancel: &CancellationToken,
) -> Result<TestReport, TestServiceError>
where
	S: Service<Request<Full<Bytes>>, Response = http::Response<B>>,
	B: Body<Data = Bytes>,
{
	validate_batch(&batch)?;
	execute_validated_batch(service, batch, cancel, None).await
}

fn validate_batch(batch: &TestBatch) -> Result<(), TestServiceError> {
	if batch.format_version != TEST_SERVICE_FORMAT_VERSION || batch.requests.is_empty() {
		return Err(TestServiceError::InvalidBatch);
	}
	Ok(())
}

// Count the exact JSON size after every outcome. Check raw capture sizes
// while copying so that a single response cannot exhaust the whole batch's
// memory before we can measure its encoded size.
#[derive(Clone, Copy)]
struct ReportBudget {
	remaining: usize,
}

impl ReportBudget {
	fn charge(&mut self, size: usize) -> Result<(), TestServiceError> {
		self.remaining = self
			.remaining
			.checked_sub(size)
			.ok_or(TestServiceError::OutputLost)?;
		Ok(())
	}

	fn charge_json(&mut self, value: &impl serde::Serialize) -> Result<(), TestServiceError> {
		serde_json::to_writer(self, value).map_err(|_| TestServiceError::OutputLost)
	}
}

impl std::io::Write for ReportBudget {
	fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
		self.charge(bytes.len()).map_err(std::io::Error::other)?;
		Ok(bytes.len())
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

async fn execute_validated_batch<S, B>(
	mut service: S,
	batch: TestBatch,
	cancel: &CancellationToken,
	mut budget: Option<ReportBudget>,
) -> Result<TestReport, TestServiceError>
where
	S: Service<Request<Full<Bytes>>, Response = http::Response<B>>,
	B: Body<Data = Bytes>,
{
	let prepared = batch.requests.into_iter().map(prepare).collect::<Vec<_>>();
	let mut report = TestReport {
		format_version: TEST_SERVICE_FORMAT_VERSION,
		outcomes: Vec::with_capacity(prepared.len()),
	};
	if let Some(budget) = &mut budget {
		budget.charge_json(&report)?;
		// The compact outcome array needs one comma between each pair.
		budget.charge(prepared.len() - 1)?;
	}
	let invalid = prepared.iter().any(Option::is_none);
	for request in prepared {
		let outcome = match request {
			None => RequestOutcome::NotDispatched {
				reason: NotDispatched::InvalidRequest,
			},
			Some(_) if invalid => RequestOutcome::NotDispatched {
				reason: NotDispatched::InvalidBatch,
			},
			Some(_)
				if report
					.outcomes
					.last()
					.is_some_and(|previous: &RequestOutcome| !previous.finished()) =>
			{
				RequestOutcome::NotDispatched {
					reason: NotDispatched::EarlierFailure,
				}
			}
			Some(request) => execute_request(&mut service, request, cancel, budget).await?,
		};
		if let Some(budget) = &mut budget {
			budget.charge_json(&outcome)?;
		}
		report.outcomes.push(outcome);
	}
	Ok(report)
}

async fn execute_request<S, B>(
	service: &mut S,
	input: PreparedRequest,
	cancel: &CancellationToken,
	mut budget: Option<ReportBudget>,
) -> Result<RequestOutcome, TestServiceError>
where
	S: Service<Request<Full<Bytes>>, Response = http::Response<B>>,
	B: Body<Data = Bytes>,
{
	let PreparedRequest {
		request,
		capture_headers,
		options,
	} = input;
	let deadline = Instant::now() + Duration::from_millis(options.timeout_millis.get().into());
	let ready = tokio::select! {
		biased;
		_=cancel.cancelled()=>Err(NotDispatched::Cancelled),
		_=tokio::time::sleep_until(deadline)=>Err(NotDispatched::Timeout),
		ready=poll_fn(|cx|service.poll_ready(cx))=>ready.map_err(|_|NotDispatched::ServiceUnavailable)
	};
	if let Err(reason) = ready {
		return Ok(RequestOutcome::NotDispatched { reason });
	}
	if cancel.is_cancelled() {
		return Ok(RequestOutcome::NotDispatched {
			reason: NotDispatched::Cancelled,
		});
	}
	if Instant::now() >= deadline {
		return Ok(RequestOutcome::NotDispatched {
			reason: NotDispatched::Timeout,
		});
	}
	let head = request.method() == Method::HEAD;
	let response = tokio::select! {
		biased;
		_=cancel.cancelled()=>Err(ResponseFailure::Cancelled),
		_=tokio::time::sleep_until(deadline)=>Err(ResponseFailure::Timeout),
		response=service.call(request)=>response.map_err(|_|ResponseFailure::Service),
	};
	let response = match response {
		Ok(response) => response,
		Err(reason) => return Ok(RequestOutcome::EffectsUnknown { reason }),
	};
	let (parts, body) = response.into_parts();
	let mut headers = BTreeMap::new();
	for name in capture_headers {
		if headers.contains_key(name.as_str()) {
			continue;
		}
		let mut values = Vec::new();
		for value in parts.headers.get_all(&name) {
			if let Some(budget) = &mut budget {
				budget.charge(value.as_bytes().len())?;
			}
			values.push(value.as_bytes().to_vec());
		}
		headers.insert(name.to_string(), values);
	}
	let stream = !head
		&& !parts.status.is_informational()
		&& !matches!(
			parts.status,
			StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED | StatusCode::RESET_CONTENT
		)
		&& (options.event_protocol == EventProtocol::Raw || parts.status == StatusCode::OK)
		&& parts
			.headers
			.get(CONTENT_TYPE)
			.and_then(|value| value.to_str().ok())
			.and_then(|value| value.split(';').next())
			.is_some_and(|mime| mime.trim().eq_ignore_ascii_case(SSE_MEDIA_TYPE));
	let mut capture = if !options.capture.include_body {
		CapturedBody::Omitted
	} else if stream {
		CapturedBody::Events(Vec::new())
	} else {
		CapturedBody::Bytes(Vec::new())
	};
	let completion = read_response(
		body,
		&options,
		stream,
		&mut capture,
		cancel,
		deadline,
		budget,
	)
	.await?;
	Ok(RequestOutcome::Response {
		status: parts.status.as_u16(),
		headers,
		body: capture,
		completion,
	})
}

/// Endpoint terminal events are provisional. A later event, failure, limit,
/// timeout or cancellation must not be mistaken for a clean EOF.
enum EventProgress {
	Open {
		protocol: EventProtocol,
		remaining: usize,
	},
	End,
	DeclaredError,
}

impl EventProgress {
	fn accept(&mut self, event: &primitives_rs::http::sse::Event) -> Result<(), Completion> {
		let Self::Open {
			protocol,
			remaining,
		} = self
		else {
			return Err(Completion::InvalidStream);
		};
		if *protocol == EventProtocol::Raw {
			*remaining -= 1;
			return Ok(());
		}
		// Validate JSON syntax without converting numbers to a Rust numeric
		// type, re-encoding data, or including any input in the diagnostic.
		let payload = serde_json::from_str::<&serde_json::value::RawValue>(&event.data)
			.map_err(|_| Completion::InvalidStream)?;
		match event.event_type.as_str() {
			STREAM_EVENT_DATA => *remaining -= 1,
			STREAM_EVENT_END if payload.get() == "null" => *self = Self::End,
			STREAM_EVENT_ERROR => *self = Self::DeclaredError,
			_ => return Err(Completion::InvalidStream),
		}
		Ok(())
	}

	fn finish(self) -> Completion {
		match self {
			Self::Open {
				protocol: EventProtocol::Vorma,
				..
			} => Completion::IncompleteStream,
			Self::Open {
				protocol: EventProtocol::Raw,
				..
			} => Completion::RawStreamEof,
			Self::End => Completion::Complete,
			Self::DeclaredError => Completion::DeclaredStreamError,
		}
	}
}

async fn read_response<B: Body<Data = Bytes>>(
	body: B,
	options: &TestRequest,
	stream: bool,
	capture: &mut CapturedBody,
	cancel: &CancellationToken,
	deadline: Instant,
	mut budget: Option<ReportBudget>,
) -> Result<Completion, TestServiceError> {
	tokio::pin!(body);
	let mut events = stream.then(|| {
		(
			Parser::new(options.max_response_bytes),
			EventProgress::Open {
				protocol: options.event_protocol,
				remaining: options.max_events.get(),
			},
		)
	});
	let mut remaining = options.max_response_bytes.get();
	// Replacement decoding can expand invalid UTF-8 threefold. A cursor can
	// repeat across arbitrarily many events without consuming wire bytes.
	// Bound copied values too, so a single long id stays linear in the limit.
	let mut retained = remaining.saturating_mul(3);

	loop {
		// A service can keep yielding empty frames without ever reaching Pending.
		if cancel.is_cancelled() {
			return Ok(Completion::Cancelled);
		}
		if Instant::now() >= deadline {
			return Ok(Completion::Timeout);
		}
		let frame = tokio::select! {
			biased;
			_=cancel.cancelled()=>return Ok(Completion::Cancelled),
			_=tokio::time::sleep_until(deadline)=>return Ok(Completion::Timeout),
			frame=body.frame()=>frame,
		};
		let bytes = match frame {
			Some(Ok(frame)) => match frame.into_data() {
				Ok(bytes) => bytes,
				Err(_trailers) => {
					tokio::task::yield_now().await;
					continue;
				}
			},
			Some(Err(_)) => return Ok(Completion::BodyError),
			None => {
				return Ok(events.map_or(Completion::Complete, |(_, progress)| progress.finish()));
			}
		};
		let len = remaining.min(bytes.len());
		let mut chunk = &bytes[..len];
		if let Some((parser, progress)) = &mut events {
			loop {
				if cancel.is_cancelled() {
					return Ok(Completion::Cancelled);
				}
				if Instant::now() >= deadline {
					return Ok(Completion::Timeout);
				}
				let frame = match parser.next_frame(&mut chunk) {
					Ok(None) => break,
					Ok(Some(frame)) => frame,
					Err(_) => return Ok(Completion::ByteLimit),
				};
				let Some(event) = frame.event else { continue };
				if let Err(completion) = progress.accept(&event) {
					return Ok(completion);
				}
				if let CapturedBody::Events(events) = capture {
					let size = event
						.event_type
						.len()
						.saturating_add(event.data.len())
						.saturating_add(event.id.as_ref().map_or(0, String::len));
					let Some(updated) = retained.checked_sub(size) else {
						return Ok(Completion::ByteLimit);
					};
					retained = updated;
					let captured = CapturedEvent {
						event_type: event.event_type,
						id: event.id,
						data: event.data,
					};
					if let Some(budget) = &mut budget {
						budget.charge_json(&captured)?;
					}
					events.push(captured);
				}
				if matches!(progress, EventProgress::Open { remaining: 0, .. }) {
					return Ok(Completion::EventLimit);
				}
			}
		} else if let CapturedBody::Bytes(buffer) = capture {
			if let Some(budget) = &mut budget {
				budget.charge(chunk.len())?;
			}
			buffer.extend_from_slice(chunk)
		}
		if len < bytes.len() {
			return Ok(Completion::ByteLimit);
		}
		remaining -= len;
		tokio::task::yield_now().await;
	}
}

/// Dedicated test-binary entrypoint. Requires the private CLI arguments.
/// Calling the test command authorizes real application effects. A failed or
/// cancelled operation may already have applied them. Reports require atomic
/// creation of owner-only files. An incompatible filesystem prevents dispatch.
/// If a response exceeds the report budget, the service stops the batch,
/// returns [`TestServiceError::OutputLost`] and leaves no partial report.
pub async fn run_test_service<S, B>(service: S) -> Result<(), TestServiceError>
where
	S: Service<Request<Full<Bytes>>, Response = http::Response<B>>,
	B: Body<Data = Bytes>,
{
	let args = std::env::args_os().skip(1).collect::<Vec<_>>();
	let [mode, input, output] = args.as_slice() else {
		return Err(TestServiceError::InvalidInvocation);
	};
	if mode != TEST_SERVICE_ARG {
		return Err(TestServiceError::InvalidInvocation);
	}
	let batch = {
		let mut file = std::fs::File::open(input).map_err(|_| TestServiceError::InvalidBatch)?;
		let mut bytes = Vec::new();
		read_to_end(
			&mut file,
			&mut bytes,
			ReadOptions {
				max_size: MAX_TEST_BATCH_BYTES,
			},
		)
		.map_err(|_| TestServiceError::InvalidBatch)?;
		serde_json::from_slice(&bytes).map_err(|_| TestServiceError::InvalidBatch)?
	};
	// Reserve one byte for the newline that the CLI appends to this JSON.
	write_batch_report(service, batch, Path::new(output), MAX_TEST_REPORT_BYTES - 1).await
}

async fn write_batch_report<S, B>(
	service: S,
	batch: TestBatch,
	output: &Path,
	max_size: usize,
) -> Result<(), TestServiceError>
where
	S: Service<Request<Full<Bytes>>, Response = http::Response<B>>,
	B: Body<Data = Bytes>,
{
	validate_batch(&batch)?;
	let permissions = Permissions::Unix(UnixMode::OWNER_READ_WRITE);
	let parent = output
		.parent()
		.filter(|path| !path.as_os_str().is_empty())
		.unwrap_or(Path::new("."));
	let name = output
		.file_name()
		.filter(|name| {
			output
				.as_os_str()
				.as_encoded_bytes()
				.ends_with(name.as_encoded_bytes())
		})
		.ok_or(TestServiceError::OutputUnavailable)?;
	let path = RelativePath::new(name).map_err(|_| TestServiceError::OutputUnavailable)?;
	let dir = Dir::open(parent).map_err(|_| TestServiceError::OutputUnavailable)?;
	dir.check_new_file_publication(&path, permissions)
		.map_err(|_| TestServiceError::OutputUnavailable)?;
	let report = execute_validated_batch(
		service,
		batch,
		&CancellationToken::new(),
		Some(ReportBudget {
			remaining: max_size,
		}),
	)
	.await?;
	let bytes = json::serialize_to_vec(
		&report,
		SerializeOptions {
			limits: JsonLimits {
				max_size,
				max_depth: MAX_JSON_DEPTH,
			},
			format: JsonFormat::Compact,
		},
	)
	.map_err(|_| TestServiceError::OutputLost)?;
	dir.write_file_atomically(
		&path,
		&bytes,
		WriteOptions {
			permissions,
			mode: WriteMode::CreateNew,
			durability: Durability::None,
		},
	)
	.map_err(|_| TestServiceError::OutputLost)?;
	Ok(())
}
