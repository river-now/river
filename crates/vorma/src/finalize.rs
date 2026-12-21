//! Response finalization: ordered contributions composed into HTTP responses.
//!
//! A set replaces prior field values and an add appends a line. Vorma keeps
//! every Vary selector and prohibits storage for conflicting cache policies.
//! A header change that names one of Vorma's protocol headers is a
//! finalization error. An endpoint response with a JSON body keeps an
//! application's `content-type` when it is `application/json` or a media type
//! that ends in `+json`, and any other `content-type` on such a body is a
//! finalization error. Vorma sets the `content-type` of an HTML document and
//! of a navigation payload, whatever an application set, because the browser
//! client reads both as Vorma's own formats. The service applies cache
//! variation after finalization, including on redirects.
//! HTTP forbids a body with status 204, 205, or 304, so a
//! response that Vorma would send with a body and one of those statuses is a
//! finalization error as well. A `HEAD` response's omitted body is ordinary
//! HTTP handling, not that error. An endpoint's finalization error is answered
//! with the failure envelope of an undeclared 500, which the client reports as
//! an undeclared failure; any other finalization error is answered with a
//! plain-text 500.

use primitives_rs::__internal::contract::SSE_MEDIA_TYPE;
use primitives_rs::http::sse;
use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use http::header::{
	CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, LOCATION, SET_COOKIE,
	X_CONTENT_TYPE_OPTIONS,
};
use http::{HeaderMap, HeaderName, HeaderValue, Response, StatusCode};
use http_body::{Body, Frame, SizeHint};
use primitives_rs::http::media_types::MediaTypeEssence;
use serde_json::value::RawValue;

use crate::build_output::{BuildSnapshot, ClientBuildId};
use crate::csp::{CspPolicyError, DefaultCsp, resolve_default_csp_header};
use crate::document::PreparedHead;
use crate::outcome::Contribution;
use crate::result::{HeaderChange, RedirectStatus};
use vorma_contract::contract::{
	ACCEPTS_CLIENT_REDIRECT_HEADER_NAME, API_VERSION_HEADER_NAME, API_VERSION_REJECTED_HEADER_NAME,
	BUILD_SKEW_BODY, BUILD_SKEW_HEADER_NAME, CLIENT_BUILD_ID_HEADER_NAME,
	CLIENT_REDIRECT_HEADER_NAME, CLIENT_REDIRECT_STATUS_HEADER_NAME, CONTRACT_VERSION_HEADER_NAME,
	CSS_CONTENT_TYPE, DEV_EVENTS_ORIGIN_HEADER, DEV_READINESS_BODY, HEADER_FLAG_VALUE,
	HTML_CONTENT_TYPE, JAVASCRIPT_CONTENT_TYPE, JSON_CONTENT_TYPE, NO_OUTPUT_HEADER_NAME,
	NO_STORE_CACHE_CONTROL, PROTOCOL_VERSION, PROTOCOL_VERSION_HEADER_NAME, TEXT_CONTENT_TYPE,
	VIEW_CACHE_CONTROL, X_CONTENT_TYPE_OPTIONS_NOSNIFF,
};
use vorma_contract::dev_assets::{dev_client_script, dev_overlay_css};
use vorma_contract::wire::{EndpointErrorEnvelope, FailureWire, PublicError};

/// The body of every response that Vorma makes itself.
///
/// Buffered responses yield one frame and an exact size. Event streams apply
/// backpressure and have no known length. `HEAD` has no frames and preserves
/// the size hint that the corresponding `GET` would carry.
#[derive(Debug)]
pub struct VormaBody {
	state: VormaBodyState,
}

#[derive(Debug)]
enum VormaBodyState {
	Buffered(Bytes),
	LengthOnly(SizeHint),
	EventStream(StreamingBody),
	Ended,
}

// Only an exclusive body poll can access the stream. The mutex also lets
// hosts share a response that contains a Send-only application future.
struct StreamingBody(std::sync::Mutex<crate::event_stream::StreamingBody>);
impl fmt::Debug for StreamingBody {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("StreamingBody")
	}
}

impl VormaBody {
	pub(crate) fn from_bytes(bytes: Bytes) -> Self {
		Self {
			state: VormaBodyState::Buffered(bytes),
		}
	}
}

impl Default for VormaBody {
	fn default() -> Self {
		Self::from_bytes(Bytes::new())
	}
}

impl Body for VormaBody {
	type Data = Bytes;
	type Error = sse::BodyError<crate::EventStreamError>;

	fn poll_frame(
		self: Pin<&mut Self>,
		ctx: &mut Context<'_>,
	) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
		let body = self.get_mut();
		match &mut body.state {
			VormaBodyState::EventStream(stream) => {
				let polled =
					Pin::new(stream.0.get_mut().expect("exclusive body poll")).poll_frame(ctx);
				if let Poll::Ready(None | Some(Err(_))) = polled {
					body.state = VormaBodyState::Ended;
				}
				polled
			}
			VormaBodyState::Buffered(bytes) if bytes.is_empty() => {
				body.state = VormaBodyState::Ended;
				Poll::Ready(None)
			}
			VormaBodyState::Buffered(_) => {
				let VormaBodyState::Buffered(bytes) =
					std::mem::replace(&mut body.state, VormaBodyState::Ended)
				else {
					unreachable!("the body owns buffered bytes");
				};
				Poll::Ready(Some(Ok(Frame::data(bytes))))
			}
			VormaBodyState::LengthOnly(_) | VormaBodyState::Ended => Poll::Ready(None),
		}
	}

	fn size_hint(&self) -> SizeHint {
		match &self.state {
			VormaBodyState::Buffered(bytes) => SizeHint::with_exact(bytes.len() as u64),
			VormaBodyState::LengthOnly(hint) => *hint,
			VormaBodyState::EventStream(_) => SizeHint::default(),
			VormaBodyState::Ended => SizeHint::with_exact(0),
		}
	}
}

const API_REDIRECT_VERSION_HEADER: HeaderName =
	HeaderName::from_static(vorma_contract::contract::API_REDIRECT_VERSION_HEADER_NAME);
pub(crate) const API_VERSION_HEADER: HeaderName = HeaderName::from_static(API_VERSION_HEADER_NAME);
pub(crate) const PROTOCOL_VERSION_HEADER: HeaderName =
	HeaderName::from_static(PROTOCOL_VERSION_HEADER_NAME);
pub(crate) const API_VERSION_REJECTED_HEADER: HeaderName =
	HeaderName::from_static(API_VERSION_REJECTED_HEADER_NAME);
pub(crate) const CLIENT_BUILD_ID_HEADER: HeaderName =
	HeaderName::from_static(CLIENT_BUILD_ID_HEADER_NAME);
pub(crate) const RUNTIME_VERSION_HEADER: HeaderName =
	HeaderName::from_static(vorma_contract::contract::RUNTIME_VERSION_HEADER_NAME);
pub(crate) const CONTRACT_VERSION_HEADER: HeaderName =
	HeaderName::from_static(CONTRACT_VERSION_HEADER_NAME);
pub(crate) const BUILD_SKEW_HEADER: HeaderName = HeaderName::from_static(BUILD_SKEW_HEADER_NAME);
pub(crate) const CLIENT_REDIRECT_HEADER: HeaderName =
	HeaderName::from_static(CLIENT_REDIRECT_HEADER_NAME);
pub(crate) const CLIENT_REDIRECT_STATUS_HEADER: HeaderName =
	HeaderName::from_static(CLIENT_REDIRECT_STATUS_HEADER_NAME);
pub(crate) const NO_OUTPUT_HEADER: HeaderName = HeaderName::from_static(NO_OUTPUT_HEADER_NAME);
pub(crate) const ACCEPTS_CLIENT_REDIRECT_HEADER: HeaderName =
	HeaderName::from_static(ACCEPTS_CLIENT_REDIRECT_HEADER_NAME);

/// Whether a `Content-Type` value is `application/json` or a media type with
/// a `+json` suffix, such as `application/merge-patch+json`. Parameters such as
/// `charset` are allowed and are not checked, and the comparison ignores case.
/// A value with bytes outside ASCII is not JSON.
pub(crate) fn is_json_content_type(value: &HeaderValue) -> bool {
	value
		.to_str()
		.ok()
		.and_then(|text| MediaTypeEssence::parse(text).ok())
		.is_some_and(|essence| essence.is_json())
}

fn is_framework_owned(name: &HeaderName) -> bool {
	use vorma_contract::contract::{COHERENCE_HEADER, COHERENCE_TOKEN_HEADER, INVALIDATED_HEADER};
	if matches!(
		name.as_str(),
		COHERENCE_HEADER | COHERENCE_TOKEN_HEADER | INVALIDATED_HEADER
	) {
		return true;
	}
	[
		&CLIENT_BUILD_ID_HEADER,
		&PROTOCOL_VERSION_HEADER,
		&API_VERSION_HEADER,
		&API_VERSION_REJECTED_HEADER,
		&API_REDIRECT_VERSION_HEADER,
		&CONTRACT_VERSION_HEADER,
		&RUNTIME_VERSION_HEADER,
		&BUILD_SKEW_HEADER,
		&CLIENT_REDIRECT_HEADER,
		&CLIENT_REDIRECT_STATUS_HEADER,
		&NO_OUTPUT_HEADER,
		&http::header::CONTENT_LENGTH,
		&http::header::TRANSFER_ENCODING,
	]
	.contains(&name)
}

/// A response that Vorma could not assemble.
#[derive(Debug)]
pub(crate) enum FinalizeError {
	FrameworkOwnedHeader(HeaderName),
	BodyForbiddenByStatus(StatusCode),
	NonJsonContentType(HeaderValue),
	DuplicateContentType,
	InvalidNotModified,
	InvalidEventStream(&'static str),
	InvalidCspPolicy(CspPolicyError),
	Serialization(serde_json::Error),
}

impl std::error::Error for FinalizeError {}

impl fmt::Display for FinalizeError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::FrameworkOwnedHeader(name) => write!(
				formatter,
				"a handler set the {name} header, which Vorma owns"
			),
			Self::BodyForbiddenByStatus(status) => write!(
				formatter,
				"the response has a body, which HTTP forbids with status {}",
				status.as_u16()
			),
			Self::InvalidEventStream(problem) => formatter.write_str(problem),
			Self::InvalidNotModified => formatter
				.write_str("304 requires a storable response with one ETag matching If-None-Match"),
			Self::DuplicateContentType => {
				formatter.write_str("the response has multiple Content-Type header values")
			}
			Self::NonJsonContentType(value) => write!(
				formatter,
				"a handler set the content-type header to {:?} on a JSON response, and a JSON response needs application/json or a media type that ends in +json",
				String::from_utf8_lossy(value.as_bytes())
			),
			Self::InvalidCspPolicy(error) => {
				write!(
					formatter,
					"the default Content-Security-Policy is invalid: {error}"
				)
			}
			Self::Serialization(error) => {
				write!(formatter, "the response could not be serialized: {error}")
			}
		}
	}
}

/// A redirect as the response carries it: its `location`, its status, and
/// its form.
pub(crate) struct ResolvedRedirect {
	pub(crate) location: HeaderValue,
	pub(crate) status: RedirectStatus,
	pub(crate) form: RedirectForm,
}

/// How a response carries a redirect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RedirectForm {
	ApiEndpointFollowedByClient(HeaderValue),
	/// An endpoint redirect: a 3xx response, which the caller's HTTP client
	/// follows.
	ApiEndpoint,
	/// A navigation redirect for a request without
	/// `x-vorma-accepts-client-redirect`: a 3xx response.
	NavResponse,
	/// A navigation redirect for a request with `x-vorma-accepts-client-redirect`:
	/// 200 with the redirect in headers, which the browser runtime follows
	/// itself.
	NavFollowedByClient,
}

#[derive(Clone, Copy)]
pub(crate) struct PageContract<'a> {
	pub(crate) client_build_id: &'a ClientBuildId,
	pub(crate) contract_version: &'a HeaderValue,
	pub(crate) runtime_version: &'a HeaderValue,
}

#[derive(Clone, Copy)]
pub(crate) enum ResponseContract<'a> {
	Page(PageContract<'a>),
	Api(&'a HeaderValue),
}

impl ResponseContract<'_> {
	fn write(self, headers: &mut HeaderMap) {
		headers.insert(
			PROTOCOL_VERSION_HEADER,
			HeaderValue::from_static(PROTOCOL_VERSION),
		);
		match self {
			Self::Page(PageContract {
				client_build_id,
				contract_version,
				runtime_version,
			}) => {
				headers.insert(
					CLIENT_BUILD_ID_HEADER,
					client_build_id.header_value().clone(),
				);
				headers.insert(CONTRACT_VERSION_HEADER, contract_version.clone());
				headers.insert(RUNTIME_VERSION_HEADER, runtime_version.clone());
			}
			Self::Api(api_version) => {
				headers.insert(API_VERSION_HEADER, api_version.clone());
			}
		}
	}
}

pub(crate) fn reject_api_version(api_version: &HeaderValue) -> Response<VormaBody> {
	let mut response = finalize_status(
		StatusCode::CONFLICT,
		Some(ResponseContract::Api(api_version)),
	);
	response.headers_mut().insert(
		API_VERSION_REJECTED_HEADER,
		HeaderValue::from_static(HEADER_FLAG_VALUE),
	);
	response
}

/// Clients that send only a build ID recognize a refusal through build skew.
/// An API service need not serve any particular browser build.
pub(crate) fn reject_build_only_api_call(api_version: &HeaderValue) -> Response<VormaBody> {
	let mut response = reject_api_version(api_version);
	response.headers_mut().insert(
		BUILD_SKEW_HEADER,
		HeaderValue::from_static(HEADER_FLAG_VALUE),
	);
	response
}

pub(crate) fn replay_headers(
	contribution: &Contribution,
	contract: ResponseContract<'_>,
) -> Result<HeaderMap, FinalizeError> {
	let mut headers = HeaderMap::new();
	for change in &contribution.header_changes {
		let (HeaderChange::Set { name, .. } | HeaderChange::Add { name, .. }) = change;
		if is_framework_owned(name) {
			return Err(FinalizeError::FrameworkOwnedHeader(name.clone()));
		}
		change.apply_to(&mut headers);
	}
	for cookie in &contribution.cookies {
		let value = primitives_rs::http::cookies::headers::to_set_cookie_header(cookie)
			.expect("Vorma checked that the cookie is a valid field value");
		headers.append(SET_COOKIE, value);
	}
	contract.write(&mut headers);
	Ok(headers)
}

/// What a finalization asks for: a body, or a redirect, which has no body.
enum RequestedContent {
	Body(ResponseBody),
	Redirect(ResolvedRedirect),
}

/// The body of a response and the rule for its `content-type`.
enum ResponseBody {
	Empty,
	/// A navigation payload. Vorma sets its JSON `content-type`.
	NavPayloadJson(Bytes),
	/// An endpoint's JSON. An application's JSON `content-type` stays.
	ApiEndpointJson(Bytes),
	/// A document. Vorma sets its HTML `content-type`.
	Html(Bytes),
}

struct Finalization<'a> {
	contribution: &'a Contribution,
	contract: ResponseContract<'a>,
	content: RequestedContent,
}

fn finalize_with(input: Finalization<'_>) -> Result<Response<VormaBody>, FinalizeError> {
	let headers = replay_headers(input.contribution, input.contract)?;
	assemble_response(headers, input.contribution.status, input.content)
}

pub(crate) fn prepare_json_content_type(headers: &mut HeaderMap) -> Result<(), FinalizeError> {
	if let Some(invalid) = headers
		.get_all(CONTENT_TYPE)
		.iter()
		.find(|value| !is_json_content_type(value))
	{
		return Err(FinalizeError::NonJsonContentType(invalid.clone()));
	}
	if !headers.contains_key(CONTENT_TYPE) {
		headers.insert(CONTENT_TYPE, HeaderValue::from_static(JSON_CONTENT_TYPE));
	}
	Ok(())
}

fn assemble_response(
	mut headers: HeaderMap,
	status: Option<StatusCode>,
	content: RequestedContent,
) -> Result<Response<VormaBody>, FinalizeError> {
	let mut status = status.unwrap_or(StatusCode::OK);
	let body = match content {
		RequestedContent::Body(body) => body,
		RequestedContent::Redirect(redirect) => {
			let status_code = redirect.status.to_status_code();
			match redirect.form {
				RedirectForm::NavFollowedByClient
				| RedirectForm::ApiEndpointFollowedByClient(_) => {
					if let RedirectForm::ApiEndpointFollowedByClient(version) = redirect.form {
						headers.insert(API_REDIRECT_VERSION_HEADER, version);
					}
					status = StatusCode::OK;
					headers.insert(CLIENT_REDIRECT_HEADER, redirect.location);
					headers.insert(
						CLIENT_REDIRECT_STATUS_HEADER,
						HeaderValue::from(status_code.as_u16()),
					);
				}
				RedirectForm::NavResponse | RedirectForm::ApiEndpoint => {
					status = status_code;
					headers.insert(LOCATION, redirect.location);
				}
			}
			ResponseBody::Empty
		}
	};
	if !matches!(body, ResponseBody::Empty)
		&& matches!(
			status,
			StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
		) {
		return Err(FinalizeError::BodyForbiddenByStatus(status));
	}
	let bytes = match body {
		ResponseBody::Empty => Bytes::new(),
		ResponseBody::ApiEndpointJson(bytes) => {
			prepare_json_content_type(&mut headers)?;
			bytes
		}
		ResponseBody::NavPayloadJson(bytes) => {
			headers.insert(CONTENT_TYPE, HeaderValue::from_static(JSON_CONTENT_TYPE));
			bytes
		}
		ResponseBody::Html(bytes) => {
			headers.insert(CONTENT_TYPE, HeaderValue::from_static(HTML_CONTENT_TYPE));
			bytes
		}
	};
	if headers.get_all(CONTENT_TYPE).iter().nth(1).is_some() {
		return Err(FinalizeError::DuplicateContentType);
	}
	if !headers.contains_key(X_CONTENT_TYPE_OPTIONS) {
		headers.insert(
			X_CONTENT_TYPE_OPTIONS,
			HeaderValue::from_static(X_CONTENT_TYPE_OPTIONS_NOSNIFF),
		);
	}
	let mut response = Response::new(VormaBody::from_bytes(bytes));
	*response.headers_mut() = headers;
	*response.status_mut() = status;
	Ok(response)
}

/// Prevents implicit shared or stale reuse of dynamic Vorma responses without
/// replacing an authored `Cache-Control` policy.
fn with_default_cache_control(mut response: Response<VormaBody>) -> Response<VormaBody> {
	if !response.headers().contains_key(CACHE_CONTROL) {
		response
			.headers_mut()
			.insert(CACHE_CONTROL, HeaderValue::from_static(VIEW_CACHE_CONTROL));
	}
	response
}

/// Strips the body frames of a `HEAD` response while preserving the exact
/// `size_hint` length of the corresponding `GET` response.
pub(crate) fn strip_head_body(response: Response<VormaBody>) -> Response<VormaBody> {
	response.map(|body| VormaBody {
		state: VormaBodyState::LengthOnly(body.size_hint()),
	})
}

/// A navigation's JSON payload.
pub(crate) fn finalize_json(
	json: String,
	contribution: &Contribution,
	contract: PageContract<'_>,
) -> Result<Response<VormaBody>, FinalizeError> {
	finalize_with(Finalization {
		contribution,
		contract: ResponseContract::Page(contract),
		content: RequestedContent::Body(ResponseBody::NavPayloadJson(Bytes::from(json))),
	})
	.map(with_default_cache_control)
}

/// Inputs for assembling an HTML document response.
pub(crate) struct HtmlFinalization<'a> {
	pub(crate) html: String,
	pub(crate) status: Option<StatusCode>,
	pub(crate) headers: HeaderMap,
	pub(crate) default_csp: &'a DefaultCsp,
	pub(crate) snapshot: &'a BuildSnapshot,
	pub(crate) head: &'a PreparedHead,
}

/// A first load's HTML.
pub(crate) fn finalize_html(
	input: HtmlFinalization<'_>,
) -> Result<Response<VormaBody>, FinalizeError> {
	let mut response = assemble_response(
		input.headers,
		input.status,
		RequestedContent::Body(ResponseBody::Html(Bytes::from(input.html))),
	)
	.map(with_default_cache_control)?;
	if !response.headers().contains_key(CONTENT_SECURITY_POLICY)
		&& let Some(csp_header) =
			resolve_default_csp_header(input.default_csp, input.snapshot, input.head)
				.map_err(FinalizeError::InvalidCspPolicy)?
	{
		response
			.headers_mut()
			.insert(CONTENT_SECURITY_POLICY, csp_header);
	}
	Ok(response)
}

/// Complete header validation before spawning the producer. A HEAD response
/// never starts production and carries no invented Content-Length.
pub(crate) fn finalize_event_stream(
	pending: crate::event_stream::PendingEventStream,
	contribution: &Contribution,
	contract: ResponseContract<'_>,
	method: &http::Method,
) -> Result<Response<VormaBody>, FinalizeError> {
	let mut response = finalize_with(Finalization {
		contribution,
		contract,
		content: RequestedContent::Body(ResponseBody::Empty),
	})?;
	if response.status() != StatusCode::OK {
		return Err(FinalizeError::InvalidEventStream(
			"a server-sent event stream requires HTTP 200",
		));
	}
	let headers = response.headers_mut();
	if headers
		.get(CONTENT_TYPE)
		.is_some_and(|value| value != SSE_MEDIA_TYPE)
	{
		return Err(FinalizeError::InvalidEventStream(
			"a server-sent event stream requires text/event-stream",
		));
	}
	headers.insert(CONTENT_TYPE, HeaderValue::from_static(SSE_MEDIA_TYPE));
	headers
		.entry(CACHE_CONTROL)
		.or_insert(HeaderValue::from_static(NO_STORE_CACHE_CONTROL));
	let invalid_options =
		|_| FinalizeError::InvalidEventStream("invalid event stream keepalive or frame bound");
	pending.validate().map_err(invalid_options)?;
	let state = if method == http::Method::HEAD {
		VormaBodyState::LengthOnly(SizeHint::default())
	} else {
		let body = pending.start().map_err(invalid_options)?;
		VormaBodyState::EventStream(StreamingBody(std::sync::Mutex::new(body)))
	};
	*response.body_mut() = VormaBody { state };
	Ok(response)
}

/// An endpoint's success: its output as JSON, or, when it
/// declares no output, no body and the header that tells the browser so.
pub(crate) fn finalize_api_endpoint_success(
	output: Option<&RawValue>,
	contribution: &Contribution,
	contract: ResponseContract<'_>,
) -> Result<Response<VormaBody>, FinalizeError> {
	let body = output.map(|output| Bytes::copy_from_slice(output.get().as_bytes()));
	let has_body = body.is_some();
	let mut response = finalize_with(Finalization {
		contribution,
		contract,
		content: RequestedContent::Body(
			body.map_or(ResponseBody::Empty, ResponseBody::ApiEndpointJson),
		),
	})
	.map(with_default_cache_control)?;
	if !has_body {
		response.headers_mut().insert(
			NO_OUTPUT_HEADER,
			HeaderValue::from_static(HEADER_FLAG_VALUE),
		);
	}
	Ok(response)
}

/// A `304 Not Modified` response has no body. Vorma preserves an explicit
/// content type and supplies no default.
pub(crate) fn finalize_not_modified(
	request: &HeaderMap,
	contribution: &Contribution,
	contract: ResponseContract<'_>,
) -> Result<Response<VormaBody>, FinalizeError> {
	let response = finalize_with(Finalization {
		contribution,
		contract,
		content: RequestedContent::Body(ResponseBody::Empty),
	})
	.map(with_default_cache_control)?;
	let headers = response.headers();
	let mut tags = headers.get_all(http::header::ETAG).iter();
	if crate::http_cache::prohibits_storage(headers)
		|| request.contains_key(vorma_contract::contract::COHERENCE_HEADER)
		|| !tags.next().is_some_and(|tag| {
			primitives_rs::http::conditional_responses::if_none_match_matches(request, tag)
		})
		|| tags.next().is_some()
	{
		return Err(FinalizeError::InvalidNotModified);
	}
	Ok(response)
}

/// An endpoint's public failure envelope, with the failure's status.
pub(crate) fn finalize_api_endpoint_failure(
	status: StatusCode,
	public_error: Option<&PublicError>,
	contribution: &Contribution,
	contract: ResponseContract<'_>,
) -> Result<Response<VormaBody>, FinalizeError> {
	let envelope = EndpointErrorEnvelope {
		failure: FailureWire {
			status: status.as_u16(),
			public_error,
		},
	};
	let body = serde_json::to_vec(&envelope).map_err(FinalizeError::Serialization)?;
	finalize_with(Finalization {
		contribution,
		contract,
		content: RequestedContent::Body(ResponseBody::ApiEndpointJson(Bytes::from(body))),
	})
	.map(with_default_cache_control)
}

/// The service prevents storage of both HTTP and client redirects.
pub(crate) fn finalize_redirect(
	redirect: ResolvedRedirect,
	contribution: &Contribution,
	contract: ResponseContract<'_>,
) -> Result<Response<VormaBody>, FinalizeError> {
	finalize_with(Finalization {
		contribution,
		contract,
		content: RequestedContent::Redirect(redirect),
	})
	.map(with_default_cache_control)
}

/// Vorma rejects a build mismatch before it invokes request middleware, handlers, or loaders.
pub(crate) fn finalize_build_skew(contract: PageContract<'_>) -> Response<VormaBody> {
	let mut response = Response::new(VormaBody::from_bytes(Bytes::from_static(
		BUILD_SKEW_BODY.as_bytes(),
	)));
	let headers = response.headers_mut();
	headers.insert(CONTENT_TYPE, HeaderValue::from_static(JSON_CONTENT_TYPE));
	headers.insert(
		X_CONTENT_TYPE_OPTIONS,
		HeaderValue::from_static(X_CONTENT_TYPE_OPTIONS_NOSNIFF),
	);
	ResponseContract::Page(contract).write(headers);
	headers.insert(
		BUILD_SKEW_HEADER,
		HeaderValue::from_static(HEADER_FLAG_VALUE),
	);
	headers.insert(
		CACHE_CONTROL,
		HeaderValue::from_static(NO_STORE_CACHE_CONTROL),
	);
	response
}

/// A plain-text response for a Vorma protocol or execution failure.
pub(crate) fn finalize_status(
	status: StatusCode,
	contract: Option<ResponseContract<'_>>,
) -> Response<VormaBody> {
	let mut headers = HeaderMap::new();
	if let Some(contract) = contract {
		contract.write(&mut headers);
	}
	plain_status(status, headers)
}

/// Invalid path segments have no serializable page parameters. Keep the
/// winning route's response contract and all middleware contributions.
pub(crate) fn finalize_path_failure(
	status: StatusCode,
	contribution: &Contribution,
	contract: ResponseContract<'_>,
) -> Result<Response<VormaBody>, FinalizeError> {
	replay_headers(contribution, contract).map(|headers| plain_status(status, headers))
}

fn plain_status(status: StatusCode, mut headers: HeaderMap) -> Response<VormaBody> {
	let text = status.canonical_reason().unwrap_or_default();
	let mut response = Response::new(VormaBody::from_bytes(Bytes::from(text)));
	*response.status_mut() = status;
	headers.insert(CONTENT_TYPE, HeaderValue::from_static(TEXT_CONTENT_TYPE));
	headers.insert(
		X_CONTENT_TYPE_OPTIONS,
		HeaderValue::from_static(X_CONTENT_TYPE_OPTIONS_NOSNIFF),
	);
	headers.insert(
		CACHE_CONTROL,
		HeaderValue::from_static(NO_STORE_CACHE_CONTROL),
	);
	*response.headers_mut() = headers;
	response
}

/// Reports a response that Vorma could not assemble and answers 500.
pub(crate) fn finalize_page_or_report(
	result: Result<Response<VormaBody>, FinalizeError>,
	contract: PageContract<'_>,
) -> Response<VormaBody> {
	result.unwrap_or_else(|error| {
		tracing::error!(error = %error, "Vorma could not assemble a response");
		finalize_status(
			StatusCode::INTERNAL_SERVER_ERROR,
			Some(ResponseContract::Page(contract)),
		)
	})
}

/// Reports an endpoint response that Vorma could not assemble and answers with
/// the failure envelope of an undeclared 500, which the client reads as an
/// undeclared failure.
pub(crate) fn finalize_api_endpoint_or_report(
	result: Result<Response<VormaBody>, FinalizeError>,
	contract: ResponseContract<'_>,
) -> Response<VormaBody> {
	result.unwrap_or_else(|error| {
		tracing::error!(error = %error, "Vorma could not assemble a response");
		finalize_api_endpoint_failure(
			StatusCode::INTERNAL_SERVER_ERROR,
			None,
			&Contribution {
				status: Some(StatusCode::INTERNAL_SERVER_ERROR),
				..Contribution::default()
			},
			contract,
		)
		.expect("static failure envelope and valid headers")
	})
}

/// The readiness answer in development.
pub(crate) fn finalize_readiness(
	contract: PageContract<'_>,
	browser: &crate::build_output::BrowserBuildAssets,
) -> Response<VormaBody> {
	let mut response = Response::new(VormaBody::from_bytes(Bytes::from_static(
		DEV_READINESS_BODY.as_bytes(),
	)));
	let headers = response.headers_mut();
	if let Some(origin) = &browser.dev_events_origin {
		headers.insert(DEV_EVENTS_ORIGIN_HEADER, origin.clone());
	}
	headers.insert(
		CACHE_CONTROL,
		HeaderValue::from_static(NO_STORE_CACHE_CONTROL),
	);
	headers.insert(CONTENT_TYPE, HeaderValue::from_static(TEXT_CONTENT_TYPE));
	headers.insert(
		X_CONTENT_TYPE_OPTIONS,
		HeaderValue::from_static(X_CONTENT_TYPE_OPTIONS_NOSNIFF),
	);
	ResponseContract::Page(contract).write(headers);
	response
}

pub(crate) fn finalize_dev_critical_css(css: &str) -> Response<VormaBody> {
	let mut response = Response::new(VormaBody::from_bytes(Bytes::copy_from_slice(
		css.as_bytes(),
	)));
	let headers = response.headers_mut();
	headers.insert(CONTENT_TYPE, HeaderValue::from_static(CSS_CONTENT_TYPE));
	headers.insert(
		X_CONTENT_TYPE_OPTIONS,
		HeaderValue::from_static(X_CONTENT_TYPE_OPTIONS_NOSNIFF),
	);
	headers.insert(
		CACHE_CONTROL,
		HeaderValue::from_static(NO_STORE_CACHE_CONTROL),
	);
	response
}

pub(crate) fn finalize_dev_client_script() -> Response<VormaBody> {
	let mut response = Response::new(VormaBody::from_bytes(Bytes::from_static(
		dev_client_script().as_bytes(),
	)));
	let headers = response.headers_mut();
	headers.insert(
		CONTENT_TYPE,
		HeaderValue::from_static(JAVASCRIPT_CONTENT_TYPE),
	);
	headers.insert(
		X_CONTENT_TYPE_OPTIONS,
		HeaderValue::from_static(X_CONTENT_TYPE_OPTIONS_NOSNIFF),
	);
	headers.insert(
		CACHE_CONTROL,
		HeaderValue::from_static(NO_STORE_CACHE_CONTROL),
	);
	response
}

pub(crate) fn finalize_dev_overlay_css() -> Response<VormaBody> {
	let mut response = Response::new(VormaBody::from_bytes(Bytes::from_static(
		dev_overlay_css().as_bytes(),
	)));
	let headers = response.headers_mut();
	headers.insert(CONTENT_TYPE, HeaderValue::from_static(CSS_CONTENT_TYPE));
	headers.insert(
		X_CONTENT_TYPE_OPTIONS,
		HeaderValue::from_static(X_CONTENT_TYPE_OPTIONS_NOSNIFF),
	);
	headers.insert(
		CACHE_CONTROL,
		HeaderValue::from_static(NO_STORE_CACHE_CONTROL),
	);
	response
}
