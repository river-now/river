//! What one handler result or failure contributes to the response, as a
//! value. Execution merges contributions in plan order, so the order in which
//! handlers finish does not change the response.
//!
//! Merge rules, later contribution over earlier:
//! - status: a later status replaces the earlier one;
//! - headers: changes are kept in order and replayed at finalization; a
//!   set replaces what came before it, and an append adds another field line;
//! - cookies: a later cookie replaces an earlier cookie with the same name,
//!   path, domain, and partitioned storage mode;
//! - head items: appended in order, then deduplicated;
//! - document attributes: merged one attribute at a time.

use cookie::Cookie;
use http::StatusCode;
use primitives_rs::serialization::json::FiniteFloats;
use serde::Serialize;
use serde_json::value::RawValue;

use crate::document::{DocumentParts, DocumentRules, PreparedDocument};
use crate::href::ResolvePageTarget;
use crate::result::{
	ApiEndpointRedirect, ApiEndpointResult, ApiEndpointTarget, Continue, EndpointRepresentation,
	ExtensionInserters, Failure, FailureKind, HeaderChange, NotModified, Redirect, RedirectStatus,
	RedirectTarget, Render, Respond, ResponseMeta, ResponseMetaState, TerminalOutcome,
};

/// Ordinary HTTP redirects check forwarded bodies and replies without an
/// explicit shared reply contract against the handlers' Rust types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ApiEndpointTypes {
	pub(crate) response_kind: crate::ApiEndpointResponseKind,
	pub(crate) input: std::any::TypeId,
	pub(crate) output: std::any::TypeId,
	pub(crate) declared_error: std::any::TypeId,
}

/// The admitted source for checking redirects and conditional responses.
pub(crate) struct RespondingApiEndpoint {
	pub(crate) conditional_request: crate::ConditionalRequest,
	pub(crate) request_policy: crate::EndpointRequestPolicy,
	pub(crate) pattern: &'static str,
	pub(crate) typed_version: Option<http::HeaderValue>,
	pub(crate) method: http::Method,
}

/// Resolves targets to hrefs with the request's plan.
pub(crate) trait ResolveTarget: ResolvePageTarget {
	fn resolve_api_endpoint_target(
		&self,
		responding: &RespondingApiEndpoint,
		target: &ApiEndpointTarget,
		status: RedirectStatus,
	) -> Result<(String, http::HeaderValue), String>;
}

/// What a request's response renders, which decides how Vorma checks the
/// results of the request's handlers.
#[derive(Clone, Copy)]
pub(crate) enum ResponseTarget<'a> {
	/// A page: a document or a navigation payload. Document contributions are
	/// prepared with the head rules, and a success status must allow a body.
	Page { document_rules: &'a DocumentRules },
	/// An endpoint, which renders no document, so document contributions are
	/// neither prepared nor validated, and have no effect.
	ApiEndpoint,
}

/// How a redirect reaches the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RedirectKind {
	/// Sends the user to a page or a URL: a client redirect when the request
	/// accepts one, and a 3xx response otherwise.
	Nav,
	/// The exact destination version to send to typed clients.
	ApiEndpoint { version: http::HeaderValue },
}

/// A handler's redirect with its `location`, status, and kind.
#[derive(Clone, Debug)]
pub(crate) struct Redirection {
	pub(crate) location: http::HeaderValue,
	pub(crate) status: RedirectStatus,
	pub(crate) kind: RedirectKind,
}

/// Response contributions from one handler, or from several merged in order.
#[derive(Debug, Default)]
pub(crate) struct Contribution {
	pub(crate) status: Option<StatusCode>,
	pub(crate) header_changes: Vec<HeaderChange>,
	pub(crate) cookies: Vec<Cookie<'static>>,
	pub(crate) document: PreparedDocument,
	pub(crate) extension_inserters: ExtensionInserters,
}

impl Contribution {
	/// Merges a later contribution into this one.
	pub(crate) fn merge(&mut self, later: Self) {
		if later.status.is_some() {
			self.status = later.status;
		}
		self.header_changes.extend(later.header_changes);
		for cookie in later.cookies {
			self.cookies.retain(|existing| {
				!primitives_rs::http::cookies::headers::same_cookie_identity(existing, &cookie)
			});
			self.cookies.push(cookie);
		}
		self.document.merge(later.document);
		self.extension_inserters.extend(later.extension_inserters);
	}
}

/// A success has a 2xx status. A 304 is possible only through
/// [`NotModified`], and a redirect has its redirect status. A page response
/// always has a body, which HTTP forbids with status 204 or 205.
fn check_success_status(status: StatusCode, target: ResponseTarget<'_>) -> Result<(), String> {
	if !status.is_success() {
		return Err(format!(
			"status {} is outside 200 through 299, which a success requires",
			status.as_u16()
		));
	}
	if matches!(target, ResponseTarget::Page { .. })
		&& matches!(status, StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT)
	{
		return Err(format!(
			"status {} forbids a body, and a page response always has one",
			status.as_u16()
		));
	}
	Ok(())
}

/// A failure has a 4xx or 5xx status.
fn check_failure_status(status: StatusCode) -> Result<(), String> {
	if !(status.is_client_error() || status.is_server_error()) {
		return Err(format!(
			"status {} is outside 400 through 599, which a failure requires",
			status.as_u16()
		));
	}
	Ok(())
}

fn to_contribution(meta: ResponseMeta, document: PreparedDocument) -> Result<Contribution, String> {
	match meta.headers_and_cookies {
		ResponseMetaState::Valid {
			header_changes,
			cookies,
		} => Ok(Contribution {
			status: meta.status,
			header_changes,
			cookies,
			document,
			extension_inserters: ExtensionInserters::default(),
		}),
		ResponseMetaState::Invalid { problem } => Err(problem),
	}
}

pub(crate) use vorma_contract::wire::PublicError;

/// Which public kind a handler's declared error has.
#[derive(Clone, Copy)]
enum DeclaredErrorKind {
	/// An error that the application declares.
	Declared,
	/// A task middleware's rejection.
	Rejection,
}

/// How one handler ended.
#[derive(Debug)]
pub(crate) enum Outcome {
	/// The handler succeeded. `output` is absent for task middleware and for a
	/// handler without output.
	Continue {
		contribution: Contribution,
		output: Option<Box<RawValue>>,
	},
	/// An endpoint produced a stream that starts after response validation.
	EventStream {
		contribution: Contribution,
		pending: Box<crate::event_stream::PendingEventStream>,
	},
	/// The endpoint answered 304 without a body. The contribution carries the
	/// status.
	NotModified { contribution: Contribution },
	/// The handler redirected.
	Redirect {
		contribution: Contribution,
		redirection: Box<Redirection>,
	},
	/// The handler failed, or its result was invalid.
	Failure {
		contribution: Contribution,
		status: StatusCode,
		public_error: Option<PublicError>,
	},
}

impl Outcome {
	/// Whether this outcome ends the response for every later position.
	pub(crate) fn is_terminal(&self) -> bool {
		!matches!(
			self,
			Self::Continue { .. } | Self::NotModified { .. } | Self::EventStream { .. }
		)
	}

	pub(crate) fn skipped_loader() -> Self {
		Self::Continue {
			contribution: Contribution::default(),
			output: None,
		}
	}

	pub(crate) fn internal_server_error() -> Self {
		Self::failure_without_payload(StatusCode::INTERNAL_SERVER_ERROR)
	}

	pub(crate) fn failure_without_payload(status: StatusCode) -> Self {
		Self::Failure {
			contribution: Contribution::default(),
			status,
			public_error: None,
		}
	}
}

/// Reports identify handlers by their declarations. Request URLs can contain private data.
#[derive(Clone, Debug)]
pub(crate) enum HandlerLabel {
	TaskMiddleware(std::sync::Arc<str>),
	ServerViewLoader(&'static str),
	ApiEndpoint(&'static str),
}

impl HandlerLabel {
	pub(crate) fn pattern(&self) -> &str {
		match self {
			Self::TaskMiddleware(pattern) => pattern,
			Self::ServerViewLoader(pattern) | Self::ApiEndpoint(pattern) => pattern,
		}
	}

	pub(crate) fn span_name(&self) -> &'static str {
		use vorma_contract::contract::{
			SPAN_API_ENDPOINT, SPAN_SERVER_VIEW_LOADER, SPAN_TASK_MIDDLEWARE,
		};
		match self {
			Self::TaskMiddleware(_) => SPAN_TASK_MIDDLEWARE,
			Self::ServerViewLoader(_) => SPAN_SERVER_VIEW_LOADER,
			Self::ApiEndpoint(_) => SPAN_API_ENDPOINT,
		}
	}
}

/// Input that fails its decoder answers 400 without calling the handler,
/// without a public payload, and without a report.
pub(crate) fn invalid_input_outcome() -> Outcome {
	Outcome::failure_without_payload(StatusCode::BAD_REQUEST)
}

/// Reports an invalid server result and answers 500 without a payload.
pub(crate) fn invalid_server_result_outcome(label: &HandlerLabel, problem: &str) -> Outcome {
	report_invalid_server_result(label, problem);
	Outcome::internal_server_error()
}

pub(crate) fn report_invalid_server_result(label: &HandlerLabel, problem: &str) {
	tracing::error!(
		handler = label.span_name(),
		pattern = label.pattern(),
		problem,
		"Vorma received an invalid server result",
	);
}

/// Serializes successful output once; `None` when the handler has no output.
fn serialize_output<Output: Serialize + 'static>(
	output: &Output,
) -> Result<Option<Box<RawValue>>, String> {
	if std::any::TypeId::of::<Output>() == std::any::TypeId::of::<()>() {
		return Ok(None);
	}
	serde_json::value::to_raw_value(&FiniteFloats(output))
		.map(Some)
		.map_err(|error| format!("output cannot be serialized: {error}"))
}

fn nav_redirect_outcome(
	label: &HandlerLabel,
	redirect: Redirect,
	resolver: &dyn ResolveTarget,
) -> Outcome {
	let location = match &redirect.target {
		RedirectTarget::Url(url) => validate_redirect_url(url),
		RedirectTarget::Page(target) => resolver.resolve_page_target(target).map_err(|problem| {
			format!(
				"the redirect's page target {:?} is invalid: {problem}",
				target.pattern
			)
		}),
	};
	redirect_outcome(
		label,
		location,
		RedirectParts {
			status: redirect.status,
			meta: redirect.meta,
			kind: RedirectKind::Nav,
		},
	)
}

fn validate_redirect_url(url: &str) -> Result<String, String> {
	// The diagnostic goes to the server log. A redirect can contain credentials
	// or a one-time token even when its URL is invalid.
	if url.is_empty() {
		return Err("the redirect URL must not be empty".to_owned());
	}
	if !url.is_ascii() {
		return Err("the redirect URL has characters outside ASCII, so percent-encode its path and query, and write an internationalized host in its ASCII form".to_owned());
	}
	if url
		.bytes()
		.any(|byte| byte <= 0x20 || byte == 0x7f || byte == b'\\')
	{
		return Err(
			"the redirect URL contains ASCII control characters, whitespace, or a backslash"
				.to_owned(),
		);
	}
	let authority_and_path = match url_scheme_prefix(url) {
		Some(scheme)
			if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") =>
		{
			Some(url[scheme.len()..].strip_prefix("://").ok_or_else(|| {
				"an HTTP redirect URL must include :// after its scheme".to_owned()
			})?)
		}
		Some(_) => return Err("only HTTP and HTTPS redirect schemes are allowed".to_owned()),
		None => url.strip_prefix("//"),
	};
	if authority_and_path.is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#'])) {
		return Err("the redirect URL requires a non-empty authority after //".to_owned());
	}
	Ok(url.to_owned())
}

fn url_scheme_prefix(url: &str) -> Option<&str> {
	let before_delimiter = url.split(['/', '?', '#']).next().unwrap_or("");
	let (scheme, _) = before_delimiter.split_once(':')?;
	let mut bytes = scheme.bytes();
	let first = bytes.next()?;
	if !first.is_ascii_alphabetic() {
		return None;
	}
	if bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.')) {
		Some(scheme)
	} else {
		None
	}
}

fn api_endpoint_redirect_outcome(
	label: &HandlerLabel,
	responding: &RespondingApiEndpoint,
	redirect: ApiEndpointRedirect,
	resolver: &dyn ResolveTarget,
) -> Outcome {
	let (location, version) =
		match resolver.resolve_api_endpoint_target(responding, &redirect.target, redirect.status) {
			Ok(resolved) => resolved,
			Err(problem) => {
				return invalid_server_result_outcome(
					label,
					&format!(
						"the redirect's endpoint target {:?} is invalid: {problem}",
						redirect.target.pattern
					),
				);
			}
		};
	redirect_outcome(
		label,
		Ok(location),
		RedirectParts {
			status: redirect.status,
			meta: redirect.meta,
			kind: RedirectKind::ApiEndpoint { version },
		},
	)
}

/// What a redirect contributes besides its location.
struct RedirectParts {
	status: RedirectStatus,
	meta: ResponseMeta,
	kind: RedirectKind,
}

fn redirect_outcome(
	label: &HandlerLabel,
	location: Result<String, String>,
	redirect: RedirectParts,
) -> Outcome {
	let location = location.and_then(|location| {
		http::HeaderValue::try_from(location)
			.map_err(|_| "the redirect location is not a valid header value".to_owned())
	});
	let location = match location {
		Ok(location) => location,
		Err(problem) => return invalid_server_result_outcome(label, &problem),
	};
	// The redirect's status replaces earlier statuses, as any later status
	// does.
	let mut meta = redirect.meta;
	meta.status = Some(redirect.status.to_status_code());
	match to_contribution(meta, PreparedDocument::default()) {
		Ok(contribution) => Outcome::Redirect {
			contribution,
			redirection: Box::new(Redirection {
				location,
				status: redirect.status,
				kind: redirect.kind,
			}),
		},
		Err(problem) => invalid_server_result_outcome(label, &problem),
	}
}

/// Prepares a handler's document contributions for a page. An endpoint
/// renders no document, so its handlers' document contributions are neither
/// prepared nor validated, and have no effect.
fn prepare_document(
	document: DocumentParts,
	target: ResponseTarget<'_>,
) -> Result<PreparedDocument, String> {
	match target {
		ResponseTarget::Page { document_rules } => document
			.prepare(document_rules)
			.map_err(|error| error.to_string()),
		ResponseTarget::ApiEndpoint => Ok(PreparedDocument::default()),
	}
}

/// A success value that carries a contribution, and, for a render, output.
fn continue_outcome<Output: Serialize + 'static>(
	label: &HandlerLabel,
	output: Option<&Output>,
	document: DocumentParts,
	meta: ResponseMeta,
	target: ResponseTarget<'_>,
) -> Outcome {
	if let Some(status) = meta.status
		&& let Err(problem) = check_success_status(status, target)
	{
		return invalid_server_result_outcome(label, &problem);
	}
	let output = match output.map(serialize_output).transpose() {
		Ok(output) => output.flatten(),
		Err(problem) => return invalid_server_result_outcome(label, &problem),
	};
	let document = match prepare_document(document, target) {
		Ok(document) => document,
		Err(problem) => return invalid_server_result_outcome(label, &problem),
	};
	match to_contribution(meta, document) {
		Ok(contribution) => Outcome::Continue {
			contribution,
			output,
		},
		Err(problem) => invalid_server_result_outcome(label, &problem),
	}
}

fn terminal_outcome<DeclaredError: Serialize>(
	label: &HandlerLabel,
	declared_error_kind: DeclaredErrorKind,
	terminal: TerminalOutcome<DeclaredError>,
	resolver: &dyn ResolveTarget,
	target: ResponseTarget<'_>,
) -> Outcome {
	match terminal {
		TerminalOutcome::Redirect(redirect) => nav_redirect_outcome(label, *redirect, resolver),
		TerminalOutcome::Failure(failure) => {
			from_failure(label, declared_error_kind, *failure, target)
		}
	}
}

pub(crate) fn from_server_view_loader_result<
	Output: Serialize + 'static,
	DeclaredError: Serialize,
>(
	label: &HandlerLabel,
	result: Result<Render<Output>, TerminalOutcome<DeclaredError>>,
	resolver: &dyn ResolveTarget,
	target: ResponseTarget<'_>,
) -> Outcome {
	match result {
		Ok(Render {
			output,
			document,
			meta,
		}) => continue_outcome(label, Some(&output), document, meta, target),
		Err(terminal) => terminal_outcome(
			label,
			DeclaredErrorKind::Declared,
			terminal,
			resolver,
			target,
		),
	}
}

pub(crate) trait EndpointSuccess: Sized {
	type Output: crate::TsGen + 'static;
	const RESPONSE_KIND: crate::ApiEndpointResponseKind;
	fn into_outcome(
		self,
		label: &HandlerLabel,
		responding: &RespondingApiEndpoint,
		resolver: &dyn ResolveTarget,
	) -> Outcome;
}

impl<Output: Serialize + crate::TsGen + 'static> EndpointSuccess for ApiEndpointResult<Output> {
	type Output = Output;
	const RESPONSE_KIND: crate::ApiEndpointResponseKind = crate::ApiEndpointResponseKind::Json;

	fn into_outcome(
		self,
		label: &HandlerLabel,
		responding: &RespondingApiEndpoint,
		resolver: &dyn ResolveTarget,
	) -> Outcome {
		let representation = match self {
			ApiEndpointResult::Respond(reply) => EndpointRepresentation::Respond(reply),
			ApiEndpointResult::NotModified(reply) => EndpointRepresentation::NotModified(reply),
			ApiEndpointResult::Redirect(redirect) => {
				return api_endpoint_redirect_outcome(label, responding, redirect, resolver);
			}
			ApiEndpointResult::Conditional(reply) => {
				let Some(verified) = reply.verify(&responding.conditional_request) else {
					return invalid_server_result_outcome(
						label,
						"a generated conditional response belongs to a different request",
					);
				};
				verified
			}
		};
		match representation {
			EndpointRepresentation::Respond(Respond { output, meta }) => continue_outcome(
				label,
				Some(&output),
				DocumentParts::default(),
				meta,
				ResponseTarget::ApiEndpoint,
			),
			EndpointRepresentation::NotModified(NotModified { mut meta }) => {
				if responding.method != http::Method::GET
					|| responding.request_policy.cache == crate::ResponseCachePolicy::NoStore
				{
					return invalid_server_result_outcome(
						label,
						"NotModified is valid only for a GET endpoint that permits caching",
					);
				}
				meta.status = Some(StatusCode::NOT_MODIFIED);
				match to_contribution(meta, PreparedDocument::default()) {
					Ok(contribution) => Outcome::NotModified { contribution },
					Err(problem) => invalid_server_result_outcome(label, &problem),
				}
			}
		}
	}
}

impl<Event: crate::TsGen + 'static, DeclaredError> EndpointSuccess
	for crate::EventStream<Event, DeclaredError>
{
	type Output = Event;
	const RESPONSE_KIND: crate::ApiEndpointResponseKind =
		crate::ApiEndpointResponseKind::EventStream;

	fn into_outcome(
		self,
		label: &HandlerLabel,
		responding: &RespondingApiEndpoint,
		resolver: &dyn ResolveTarget,
	) -> Outcome {
		use crate::result::EventStreamStart;

		match self.start {
			EventStreamStart::Produce(pending) => {
				match to_contribution(self.meta, PreparedDocument::default()) {
					Ok(contribution) => Outcome::EventStream {
						contribution,
						pending: Box::new(pending),
					},
					Err(problem) => invalid_server_result_outcome(label, &problem),
				}
			}
			EventStreamStart::Redirect { target, status } => api_endpoint_redirect_outcome(
				label,
				responding,
				ApiEndpointRedirect {
					target,
					status,
					meta: self.meta,
				},
				resolver,
			),
		}
	}
}

pub(crate) fn from_api_endpoint_result<Success: EndpointSuccess, DeclaredError: Serialize>(
	label: &HandlerLabel,
	responding: &RespondingApiEndpoint,
	result: Result<Success, TerminalOutcome<DeclaredError>>,
	resolver: &dyn ResolveTarget,
) -> Outcome {
	match result {
		Ok(success) => success.into_outcome(label, responding, resolver),
		Err(terminal) => terminal_outcome(
			label,
			DeclaredErrorKind::Declared,
			terminal,
			resolver,
			ResponseTarget::ApiEndpoint,
		),
	}
}

pub(crate) fn from_task_middleware_result<DeclaredError: Serialize>(
	label: &HandlerLabel,
	result: Result<Continue, TerminalOutcome<DeclaredError>>,
	resolver: &dyn ResolveTarget,
	target: ResponseTarget<'_>,
) -> Outcome {
	match result {
		Ok(Continue {
			document,
			meta,
			extension_inserters,
		}) => {
			let mut outcome = continue_outcome::<()>(label, None, document, meta, target);
			if let Outcome::Continue {
				ref mut contribution,
				..
			} = outcome
			{
				contribution.extension_inserters = extension_inserters;
			}
			outcome
		}
		Err(terminal) => terminal_outcome(
			label,
			DeclaredErrorKind::Rejection,
			terminal,
			resolver,
			target,
		),
	}
}

/// A failure's status is its own. Its headers, cookies, and document
/// contributions apply. Invalid failure metadata gives 500 without a payload
/// or headers.
fn from_failure<DeclaredError: Serialize>(
	label: &HandlerLabel,
	declared_error_kind: DeclaredErrorKind,
	failure: Failure<DeclaredError>,
	target: ResponseTarget<'_>,
) -> Outcome {
	let Failure {
		kind,
		status,
		document,
		meta,
	} = failure;
	if let Err(problem) = check_failure_status(status) {
		return invalid_server_result_outcome(
			label,
			&format!("failure metadata is invalid: {problem}"),
		);
	}
	let document = match prepare_document(document, target) {
		Ok(document) => document,
		Err(problem) => {
			return invalid_server_result_outcome(
				label,
				&format!("failure metadata is invalid: {problem}"),
			);
		}
	};
	let contribution = match to_contribution(meta, document) {
		Ok(contribution) => contribution,
		Err(problem) => {
			return invalid_server_result_outcome(
				label,
				&format!("failure metadata is invalid: {problem}"),
			);
		}
	};
	let public_error = match kind {
		FailureKind::Declared(error) => {
			match serde_json::value::to_raw_value(&FiniteFloats(&error))
				.map_err(|error| error.to_string())
			{
				Ok(public_error) => {
					tracing::debug!(
						handler = label.span_name(),
						pattern = label.pattern(),
						status = status.as_u16(),
						"Vorma handler failed with a declared error",
					);
					Some(match declared_error_kind {
						DeclaredErrorKind::Declared => PublicError::Declared(public_error),
						DeclaredErrorKind::Rejection => PublicError::Rejection(public_error),
					})
				}
				Err(problem) => {
					return invalid_server_result_outcome(
						label,
						&format!("the declared error is invalid: {problem}"),
					);
				}
			}
		}
		FailureKind::Undeclared(error) => {
			tracing::error!(
				handler = label.span_name(),
				pattern = label.pattern(),
				status = status.as_u16(),
				error = &*error as &(dyn std::error::Error + 'static),
				"Vorma handler failed",
			);
			None
		}
	};
	Outcome::Failure {
		contribution,
		status,
		public_error,
	}
}
