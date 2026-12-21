//! What handlers return: a render, a response, a continuation, a redirect, or
//! a failure, each built with its HTTP metadata. Every handler returns
//! `Result<Success, TerminalOutcome<DeclaredError>>`.
//!
//! Set conditional metadata before [`ConditionalGet::respond_with`] seals a
//! generated validator. Builder methods starting with `set_` replace an earlier
//! value of the same kind, such as a status, a header's values, or a cookie
//! with the same name, path, and domain. Methods that start with `add_` add to
//! what came before, such as another value of a header or another head element.
//! Header changes apply in call order. Vorma keeps all `Vary` selectors and
//! prohibits storage if contributors supply different `Cache-Control` values.
//!
//! Each builder also has methods that read what its methods collected,
//! such as `status`, `headers`, `cookies`, and `output` so that a test can
//! call a handler and check the value that it returned. A reading method
//! reports this one value's contributions. The response of a request merges
//! the contributions of every handler that ran for it. A header or cookie
//! that a builder method cannot accept makes the value invalid, and the
//! header and cookie readers of an invalid value return an
//! [`InvalidResultError`].

use std::error::Error as StdError;
use std::fmt;

use cookie::Cookie;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use primitives_rs::serialization::json::FiniteFloats;
use primitives_rs::tsgen::{TsGen, TypeRef};
use serde::Serialize;

use crate::document::{AttrValue, DocumentParts, HeadElement, HeadItem};
use crate::pattern::{ApiPatternParams, ViewPatternParams, ViewPatternSearch};

/// One header change. Changes apply in call order, after the changes of
/// earlier results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HeaderChange {
	/// Replace prior values while preserving restrictions on response reuse.
	Set {
		name: HeaderName,
		value: HeaderValue,
	},
	/// Adds another field line with this value and keeps the header's existing
	/// values.
	Add {
		name: HeaderName,
		value: HeaderValue,
	},
}

impl HeaderChange {
	/// Applies the change to the headers that earlier changes produced. An
	/// added value is its own field line, so values that cannot share one
	/// line stay intact.
	pub(crate) fn apply_to(&self, headers: &mut HeaderMap) {
		let (Self::Set { name, value } | Self::Add { name, value }) = self;
		// A later handler cannot remove selectors or relax an earlier cache policy.
		if name == http::header::CACHE_CONTROL
			&& let Some(prior) = headers.get(name)
		{
			if prior != value {
				crate::http_cache::prevent_storage(headers);
			}
		} else if name == http::header::VARY || matches!(self, Self::Add { .. }) {
			headers.append(name, value.clone());
		} else {
			headers.insert(name, value.clone());
		}
	}
}

/// The HTTP metadata that one result's builder methods collect.
#[derive(Clone, Debug, Default)]
pub(crate) struct ResponseMeta {
	pub(crate) status: Option<StatusCode>,
	pub(crate) headers_and_cookies: ResponseMetaState,
}

/// The headers and cookies that one result's builder methods collect.
#[derive(Clone, Debug)]
pub(crate) enum ResponseMetaState {
	/// Every header and cookie that the builder methods received is valid.
	Valid {
		header_changes: Vec<HeaderChange>,
		/// The cookies in call order, without a cookie that a later call
		/// replaced.
		cookies: Vec<Cookie<'static>>,
	},
	/// A builder method received an invalid header or cookie, which this
	/// problem describes. Vorma reports the problem when it reads the result,
	/// and later header and cookie calls have no effect.
	Invalid { problem: String },
}

impl Default for ResponseMetaState {
	fn default() -> Self {
		Self::Valid {
			header_changes: Vec::new(),
			cookies: Vec::new(),
		}
	}
}

impl ResponseMeta {
	fn change_header<Name, Value>(
		&mut self,
		name: Name,
		value: Value,
		create_header_change_fn: fn(HeaderName, HeaderValue) -> HeaderChange,
	) where
		Name: TryInto<HeaderName>,
		<Name as TryInto<HeaderName>>::Error: fmt::Display,
		Value: TryInto<HeaderValue>,
		<Value as TryInto<HeaderValue>>::Error: fmt::Display,
	{
		let ResponseMetaState::Valid { header_changes, .. } = &mut self.headers_and_cookies else {
			return;
		};
		let name = match name.try_into() {
			Ok(name) => name,
			Err(error) => {
				return self.make_invalid(format!("a header is invalid: {error}"));
			}
		};
		match value.try_into() {
			Ok(value) => header_changes.push(create_header_change_fn(name, value)),
			Err(error) => {
				self.make_invalid(format!("a header is invalid: header {name}: {error}"));
			}
		}
	}

	pub(crate) fn make_invalid(&mut self, problem: String) {
		self.headers_and_cookies = ResponseMetaState::Invalid { problem };
	}

	fn headers(&self) -> Result<HeaderMap, InvalidResultError> {
		self.headers_after(HeaderMap::new())
	}

	fn headers_after(&self, mut headers: HeaderMap) -> Result<HeaderMap, InvalidResultError> {
		match &self.headers_and_cookies {
			ResponseMetaState::Valid { header_changes, .. } => {
				for change in header_changes {
					change.apply_to(&mut headers);
				}
				Ok(headers)
			}
			ResponseMetaState::Invalid { problem } => Err(InvalidResultError {
				problem: problem.clone(),
			}),
		}
	}

	fn cookies(&self) -> Result<&[Cookie<'static>], InvalidResultError> {
		match &self.headers_and_cookies {
			ResponseMetaState::Valid { cookies, .. } => Ok(cookies),
			ResponseMetaState::Invalid { problem } => Err(InvalidResultError {
				problem: problem.clone(),
			}),
		}
	}

	fn set_cookie(&mut self, cookie: Cookie<'static>) {
		let ResponseMetaState::Valid { cookies, .. } = &mut self.headers_and_cookies else {
			return;
		};
		match primitives_rs::http::cookies::headers::validate_set_cookie(&cookie) {
			Ok(()) => {
				cookies.retain(|existing| {
					!primitives_rs::http::cookies::headers::same_cookie_identity(existing, &cookie)
				});
				cookies.push(cookie);
			}
			Err(error) => self.make_invalid(format!("a cookie is invalid: {error}")),
		}
	}
}

/// A result that a builder method made invalid with a header or a cookie
/// that it cannot accept. Vorma reports such a result and answers 500. The
/// header and cookie readers of an invalid result return this error with the
/// first problem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidResultError {
	problem: String,
}

impl fmt::Display for InvalidResultError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(formatter, "the result is invalid: {}", self.problem)
	}
}

impl StdError for InvalidResultError {}

/// Defines the header and cookie methods that every result value has.
macro_rules! response_meta_methods {
	($type:ty $(, $($generic:ident),+)?) => {
		impl$(<$($generic),+>)? $type {
			/// Replaces this field, except that Vorma keeps every `Vary` selector
			/// and prohibits storage for different `Cache-Control` values.
			/// The name and value
			/// accept anything that converts to a header name or value, as
			/// `http`'s response builder does. An invalid name or value makes the
			/// result invalid and Vorma answers 500. Leave `Content-Length` and
			/// `Transfer-Encoding` to the host server.
			pub fn set_header<Name, Value>(mut self, name: Name, value: Value) -> Self
			where
				Name: TryInto<HeaderName>,
				<Name as TryInto<HeaderName>>::Error: fmt::Display,
				Value: TryInto<HeaderValue>,
				<Value as TryInto<HeaderValue>>::Error: fmt::Display,
			{
				self.meta
					.change_header(name, value, |name, value| HeaderChange::Set { name, value });
				self
			}

			/// Add a value while preserving earlier values. Different `Cache-Control`
			/// values prohibit storage. The same conversions apply as for `set_header`.
			pub fn add_header<Name, Value>(mut self, name: Name, value: Value) -> Self
			where
				Name: TryInto<HeaderName>,
				<Name as TryInto<HeaderName>>::Error: fmt::Display,
				Value: TryInto<HeaderValue>,
				<Value as TryInto<HeaderValue>>::Error: fmt::Display,
			{
				self.meta
					.change_header(name, value, |name, value| HeaderChange::Add { name, value });
				self
			}

			/// Sets a cookie, which replaces an earlier cookie with the same name,
			/// path, domain, and partitioned storage mode. A cookie with
			/// another scope does not replace it, and the response
			/// carries both. A `cookie::CookieBuilder` converts into a cookie.
			///
			/// Vorma writes the cookie's name and value exactly as given, without
			/// percent-encoding. The name must be a valid HTTP token, and the
			/// value must contain only RFC 6265's cookie characters: printable
			/// ASCII except space, `"`, `,`, `;`, and `\`. The `Path` and
			/// `Domain` must not contain `;` or a control character. Otherwise the
			/// result is invalid: Vorma reports it and answers 500. An application that
			/// needs other characters in a value, such as binary data, encodes the
			/// value itself, for example as base64url, and decodes it when it reads
			/// the cookie.
			pub fn set_cookie(mut self, cookie: impl Into<Cookie<'static>>) -> Self {
				self.meta.set_cookie(cookie.into());
				self
			}

			/// The headers that this value's `set_header` and `add_header` calls
			/// produce, applied in call order to no headers. Cookies are not
			/// among them: [`cookies`](Self::cookies) returns those. A header
			/// with an invalid name or value, or an invalid cookie, makes the
			/// value invalid, and this returns an [`InvalidResultError`] then.
			pub fn headers(&self) -> Result<HeaderMap, InvalidResultError> {
				self.meta.headers()
			}

			/// The cookies that this value sets, in the order of the `set_cookie`
			/// calls, without a cookie that a later call replaced. An invalid
			/// cookie, or a header with an invalid name or value, makes the value
			/// invalid, and this returns an [`InvalidResultError`] then.
			pub fn cookies(&self) -> Result<&[Cookie<'static>], InvalidResultError> {
				self.meta.cookies()
			}
		}
	};
}

/// Defines the status method of every result value except redirects, which use
/// their redirect status.
macro_rules! status_method {
	($type:ty $(, $generic:ident)?) => {
		impl$(<$generic>)? $type {
			/// Sets the response status, which replaces an earlier status. A
			/// success must have a 2xx status; any other status makes the result
			/// invalid: Vorma reports it and answers 500. A page response always
			/// has a body, so 204 and 205 are also invalid for a result that
			/// contributes to a page. A redirect has its redirect status, and
			/// [`NotModified`] answers 304.
			pub fn set_status(mut self, status: StatusCode) -> Self {
				self.meta.status = Some(status);
				self
			}

			/// The status that `set_status` set, or `None` when this value sets
			/// no status.
			pub fn status(&self) -> Option<StatusCode> {
				self.meta.status
			}
		}
	};
}

/// Defines the document methods of the results that render a page.
macro_rules! document_methods {
	($type:ty $(, $generic:ident)?) => {
		impl$(<$generic>)? $type {
			/// Sets an attribute of `html`, which replaces an earlier value of
			/// that attribute.
			pub fn set_html_attr(mut self, name: impl Into<String>, value: impl Into<AttrValue>) -> Self {
				self.document.html_attrs.push((name.into(), value.into()));
				self
			}

			/// Sets an attribute of `head`, which replaces an earlier value of
			/// that attribute.
			pub fn set_head_attr(mut self, name: impl Into<String>, value: impl Into<AttrValue>) -> Self {
				self.document.head_attrs.push((name.into(), value.into()));
				self
			}

			/// Sets an attribute of `body`, which replaces an earlier value of
			/// that attribute, such as an ancestor loader's `class`.
			pub fn set_body_attr(mut self, name: impl Into<String>, value: impl Into<AttrValue>) -> Self {
				self.document.body_attrs.push((name.into(), value.into()));
				self
			}

			/// Adds an element to the head. Vorma places and deduplicates head
			/// elements: a later element with the same identity, such as a later
			/// `<title>`, replaces an earlier one, as the identity's
			/// [`crate::HeadReplacement`] says. A later `remove_head_element` call
			/// removes the element.
			pub fn add_head_element(mut self, element: HeadElement) -> Self {
				self.document.head_items.push(HeadItem::Element(element));
				self
			}

			/// Removes the head elements with the identity that `element` names that
			/// were placed before this call, by earlier contributions or by
			/// earlier calls of this handler: the one element of a per-element
			/// identity, or the whole set of a per-contribution identity. A
			/// later element with the identity, including one that this handler
			/// adds after the call, takes the same position. A removal of an
			/// identity that nothing placed does nothing.
			///
			/// `element` carries its tag and the attributes that its identity
			/// names, without children, and matches a built-in identity or a
			/// [`crate::HeadDedupeRule`] by the rules of `add_head_element`. Any
			/// other `element` is an invalid server result. Raw HTML and elements
			/// that match no identity cannot be removed; an application
			/// declares a rule to make an element removable.
			pub fn remove_head_element(mut self, element: HeadElement) -> Self {
				self.document.head_items.push(HeadItem::Remove(element));
				self
			}

			/// Adds markup to the head unchanged, without escaping or
			/// deduplication. A document writes it between the comments
			/// `<!--vorma-raw:KEY-->` and `<!--/vorma-raw:KEY-->`, and a
			/// navigation payload carries it with the key, where `KEY` is the
			/// lowercase hexadecimal text of the first 16 bytes of the BLAKE3
			/// hash of the markup, as [`HeadItem::DangerousRawHtml`] describes.
			pub fn dangerous_add_head_raw_html(mut self, html: impl Into<String>) -> Self {
				self.document.head_items.push(HeadItem::DangerousRawHtml(html.into()));
				self
			}

			/// The settings of `html`'s attributes, in the order of the
			/// `set_html_attr` calls. A later setting of an attribute replaces an
			/// earlier one when Vorma renders the document.
			pub fn html_attrs(&self) -> &[(String, AttrValue)] {
				&self.document.html_attrs
			}

			/// The settings of `head`'s attributes, in the order of the
			/// `set_head_attr` calls.
			pub fn head_attrs(&self) -> &[(String, AttrValue)] {
				&self.document.head_attrs
			}

			/// The settings of `body`'s attributes, in the order of the
			/// `set_body_attr` calls.
			pub fn body_attrs(&self) -> &[(String, AttrValue)] {
				&self.document.body_attrs
			}

			/// What this value contributes to the head, in call order: each
			/// added element, each removal, and each piece of raw markup.
			pub fn head_items(&self) -> &[HeadItem] {
				&self.document.head_items
			}
		}
	};
}

/// A server view loader's successful result: the view's output with its document
/// contributions and HTTP metadata.
#[derive(Debug)]
#[must_use]
pub struct Render<Output> {
	pub(crate) output: Output,
	pub(crate) document: DocumentParts,
	pub(crate) meta: ResponseMeta,
}

impl<Output> Render<Output> {
	/// Renders the view with this output. `()` means that the loader has no
	/// output.
	pub fn new(output: Output) -> Self {
		Self {
			output,
			document: DocumentParts::default(),
			meta: ResponseMeta::default(),
		}
	}

	/// The view's output.
	pub fn output(&self) -> &Output {
		&self.output
	}
}

impl<Output> From<Output> for Render<Output> {
	/// Renders the view with the output and no other metadata.
	fn from(output: Output) -> Self {
		Self::new(output)
	}
}

status_method!(Render<Output>, Output);
response_meta_methods!(Render<Output>, Output);
document_methods!(Render<Output>, Output);

/// An API endpoint's successful result: its output with HTTP metadata.
#[derive(Debug)]
#[must_use]
pub struct Respond<Output> {
	pub(crate) output: Output,
	pub(crate) meta: ResponseMeta,
}

impl<Output> Respond<Output> {
	/// Responds with this output. `()` means that the endpoint has no output,
	/// and the response has no body.
	pub fn new(output: Output) -> Self {
		Self {
			output,
			meta: ResponseMeta::default(),
		}
	}

	/// The endpoint's output.
	pub fn output(&self) -> &Output {
		&self.output
	}
}

status_method!(Respond<Output>, Output);
response_meta_methods!(Respond<Output>, Output);

/// Immutable input for [conditional GETs](crate::ApiEndpointCtx::conditional_get).
/// Only Vorma can capture it after middleware completes. The default used for
/// direct handler tests always requires the output, even with a matching tag.
#[derive(Clone, Default)]
pub struct ConditionalRequest(Option<std::sync::Arc<ConditionalMetadata>>);

struct ConditionalMetadata {
	request_headers: HeaderMap,
	version: HeaderValue,
	middleware_headers: HeaderMap,
}

impl ConditionalRequest {
	pub(crate) fn capture(
		endpoint: &crate::MatchedApiEndpoint,
		request: &http::request::Parts,
		middleware: &crate::outcome::Contribution,
	) -> Self {
		use http::header::{CACHE_CONTROL, SET_COOKIE};
		if endpoint.method != http::Method::GET
			|| endpoint.request_policy.cache != crate::ResponseCachePolicy::PublicReuse
			|| endpoint.response_kind != crate::ApiEndpointResponseKind::Json
			|| request
				.headers
				.contains_key(vorma_contract::contract::COHERENCE_HEADER)
			|| crate::http_cache::requests_typed_stream(&request.headers)
			|| middleware
				.status
				.is_some_and(|status| status != StatusCode::OK)
			|| !middleware.cookies.is_empty()
		{
			return Self::default();
		}
		// Replay only the fields relevant to reuse. The endpoint's changes
		// will continue this same ordered replay before deciding on a 304.
		let mut headers = HeaderMap::new();
		for change in &middleware.header_changes {
			let (HeaderChange::Set { name, .. } | HeaderChange::Add { name, .. }) = change;
			if *name == CACHE_CONTROL
				|| *name == SET_COOKIE
				|| crate::http_cache::REPRESENTATION_HEADERS.contains(name)
			{
				change.apply_to(&mut headers);
			}
		}
		if crate::http_cache::prohibits_storage(&headers) {
			return Self::default();
		}
		// A retained builder needs neither the credentials nor the extensions
		// of the original request.
		let mut request_headers = HeaderMap::new();
		for name in [http::header::ACCEPT_LANGUAGE, http::header::IF_NONE_MATCH] {
			for value in request.headers.get_all(&name) {
				request_headers.append(name.clone(), value.clone());
			}
		}
		Self(Some(std::sync::Arc::new(ConditionalMetadata {
			request_headers,
			version: endpoint.version.clone(),
			middleware_headers: headers,
		})))
	}
}

/// A successful GET and its conditional response share one set of headers. Create this with [`crate::ApiEndpointCtx::conditional_get`].
#[must_use]
pub struct ConditionalGet {
	meta: ResponseMeta,
	conditional_request: ConditionalRequest,
	revision: Vec<u8>,
}

response_meta_methods!(ConditionalGet);

/// A generated validator and its selected representation. Vorma checks the
/// issuing request when the handler returns. Set all metadata on
/// [`ConditionalGet`] before deciding whether to compute the body.
///
/// ```compile_fail
/// fn change_language(reply: vorma::ConditionalResponse<String>, language: http::HeaderValue) {
///     reply.set_header(http::header::CONTENT_LANGUAGE, language);
/// }
/// ```
#[derive(Debug)]
#[must_use]
pub struct ConditionalResponse<Output> {
	// Retaining a result must not keep request headers or extensions alive.
	issued_for: std::sync::Weak<ConditionalMetadata>,
	representation: EndpointRepresentation<Output>,
}

#[derive(Debug)]
pub(crate) enum EndpointRepresentation<Output> {
	Respond(Respond<Output>),
	NotModified(NotModified),
}

impl<Output> ConditionalResponse<Output> {
	pub(crate) fn verify(
		self,
		request: &ConditionalRequest,
	) -> Option<EndpointRepresentation<Output>> {
		let issued = self.issued_for.upgrade()?;
		std::sync::Arc::ptr_eq(&issued, request.0.as_ref()?).then_some(self.representation)
	}
}

impl<State, Params, Input> crate::ApiEndpointCtx<State, Params, Input> {
	/// Validate an existing, authorized GET representation by a cheap content
	/// revision. Vorma binds a weak ETag to the protocol, endpoint version,
	/// revision, request language preferences and effective representation
	/// headers from middleware and this builder. The revision must distinguish
	/// all other variants, including changes in meaning. Use this only
	/// for public, interchangeable results. Never include personal identifiers
	/// or credentials in a revision.
	///
	/// Evaluate access and any write preconditions first. Only `If-None-Match`
	/// can establish a match. A date alone cannot identify the wire version.
	/// Set cache policy and additional `Vary` fields on the returned builder
	/// so that a 304 carries the same policy as the corresponding 200.
	pub fn conditional_get(&self, revision: impl AsRef<[u8]>) -> ConditionalGet {
		use http::Method;
		let mut meta = ResponseMeta::default();
		if !matches!(self.request_parts.method, Method::GET | Method::HEAD)
			|| self.request_policy.cache == crate::ResponseCachePolicy::NoStore
		{
			meta.make_invalid(
				"conditional GET requires a GET endpoint that permits caching".into(),
			);
		}
		ConditionalGet {
			meta,
			conditional_request: self.conditional_request.clone(),
			revision: revision.as_ref().to_vec(),
		}
	}
}

impl ConditionalGet {
	/// Compute the output only when the caller does not hold this revision.
	/// Vorma owns the ETag on both responses. A generated validator seals
	/// the response metadata and belongs to this request alone.
	pub async fn respond_with<Output: 'static, DeclaredError, Fut>(
		self,
		output_fn: impl FnOnce() -> Fut,
	) -> Result<ApiEndpointResult<Output>, TerminalOutcome<DeclaredError>>
	where
		Fut: Future<Output = Result<Output, TerminalOutcome<DeclaredError>>>,
	{
		let mut meta = self.meta;
		let cookies = meta.cookies().map_err(TerminalOutcome::internal)?;
		if let Some(verified) = self.conditional_request.0
			&& cookies.is_empty()
		{
			let mut headers = meta
				.headers_after(verified.middleware_headers.clone())
				.map_err(TerminalOutcome::internal)?;
			if !crate::http_cache::prohibits_storage(&headers) {
				if std::any::TypeId::of::<Output>() == std::any::TypeId::of::<()>() {
					headers.insert(
						crate::finalize::NO_OUTPUT_HEADER,
						HeaderValue::from_static(vorma_contract::contract::HEADER_FLAG_VALUE),
					);
				} else {
					crate::finalize::prepare_json_content_type(&mut headers)
						.map_err(TerminalOutcome::internal)?;
				}
				let validator = crate::http_cache::endpoint_etag(
					&verified.version,
					&self.revision,
					crate::http_cache::ValidatorHeaders {
						request: &verified.request_headers,
						representation: &headers,
					},
				);
				let unchanged = primitives_rs::http::conditional_responses::if_none_match_matches(
					&verified.request_headers,
					&validator,
				);
				meta.change_header(http::header::ETAG, validator, |name, value| {
					HeaderChange::Set { name, value }
				});
				let representation = if unchanged {
					EndpointRepresentation::NotModified(NotModified { meta })
				} else {
					EndpointRepresentation::Respond(Respond {
						output: output_fn().await?,
						meta,
					})
				};
				return Ok(ApiEndpointResult::Conditional(ConditionalResponse {
					issued_for: std::sync::Arc::downgrade(&verified),
					representation,
				}));
			}
		}
		Ok(Respond {
			output: output_fn().await?,
			meta,
		}
		.into())
	}
}

pub(crate) enum EventStreamStart {
	Produce(crate::event_stream::PendingEventStream),
	Redirect {
		target: ApiEndpointTarget,
		status: RedirectStatus,
	},
}

/// A typed sequence of server-sent events or an endpoint redirect before
/// opening it. Headers and cookies are finalized before the producer runs.
/// Later failures cannot change the HTTP response.
#[must_use]
pub struct EventStream<Event, DeclaredError = NoDeclaredError> {
	pub(crate) start: EventStreamStart,
	pub(crate) meta: ResponseMeta,
	pub(crate) types: std::marker::PhantomData<fn(Event, DeclaredError)>,
}

impl<Event, DeclaredError> EventStream<Event, DeclaredError> {
	/// Answer with an [endpoint redirect](ApiEndpointRedirect) before opening a stream.
	/// A typed client requests a fresh GET stream without forwarding the cursor.
	/// The destination must authorize a new snapshot for a projection. Producer
	/// options are invalid on a redirect.
	pub fn redirect(target: ApiEndpointTarget, status: RedirectStatus) -> Self {
		Self {
			start: EventStreamStart::Redirect { target, status },
			meta: ResponseMeta::default(),
			types: std::marker::PhantomData,
		}
	}
}

response_meta_methods!(EventStream<Event, DeclaredError>, Event, DeclaredError);

type ExtensionInserter = Box<dyn FnOnce(&mut http::Extensions) + Send + Sync>;

/// Ordered list of typed extension insertions contributed by task middleware.
#[derive(Default)]
pub(crate) struct ExtensionInserters {
	inserters: Vec<ExtensionInserter>,
}

impl ExtensionInserters {
	pub(crate) fn push<Value: Clone + Send + Sync + 'static>(&mut self, value: Value) {
		self.inserters.push(Box::new(move |extensions| {
			extensions.insert(value);
		}));
	}

	pub(crate) fn extend(&mut self, later: Self) {
		self.inserters.extend(later.inserters);
	}

	pub(crate) fn is_empty(&self) -> bool {
		self.inserters.is_empty()
	}

	pub(crate) fn apply_to(self, extensions: &mut http::Extensions) {
		for inserter in self.inserters {
			inserter(extensions);
		}
	}
}

impl fmt::Debug for ExtensionInserters {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("ExtensionInserters")
			.field("count", &self.inserters.len())
			.finish()
	}
}

/// Task middleware's successful result: the request continues with these
/// contributions. Document contributions apply to page responses. Typed values
/// attached with [`Self::set_extension`] travel to downstream server view loaders and
/// API endpoints in middleware declaration order.
#[derive(Debug, Default)]
#[must_use]
pub struct Continue {
	pub(crate) document: DocumentParts,
	pub(crate) meta: ResponseMeta,
	pub(crate) extension_inserters: ExtensionInserters,
}

impl Continue {
	/// Lets the request continue without contributions.
	pub fn new() -> Self {
		Self::default()
	}

	/// Attaches a typed request-scoped value for downstream server view loaders and
	/// API endpoints to read via `ctx.extension::<Value>()`. When multiple
	/// middleware handlers attach the same type, the later middleware in
	/// declaration order replaces the earlier value.
	pub fn set_extension<Value: Clone + Send + Sync + 'static>(mut self, value: Value) -> Self {
		self.extension_inserters.push(value);
		self
	}
}

impl From<()> for Continue {
	/// Lets the request continue without contributions.
	fn from((): ()) -> Self {
		Self::new()
	}
}

status_method!(Continue);
response_meta_methods!(Continue);
document_methods!(Continue);

/// A redirect status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedirectStatus {
	/// 302 Found.
	Found,
	/// 303 See Other.
	SeeOther,
	/// 307 Temporary Redirect.
	TemporaryRedirect,
	/// 308 Permanent Redirect.
	PermanentRedirect,
}

impl RedirectStatus {
	pub(crate) fn to_status_code(self) -> StatusCode {
		match self {
			Self::Found => StatusCode::FOUND,
			Self::SeeOther => StatusCode::SEE_OTHER,
			Self::TemporaryRedirect => StatusCode::TEMPORARY_REDIRECT,
			Self::PermanentRedirect => StatusCode::PERMANENT_REDIRECT,
		}
	}
}

/// A page given by one of the application's view patterns, with its params, its
/// search input, and a hash. Two targets are equal when they have the same
/// pattern, params, search input, and hash.
#[derive(Clone, Debug, PartialEq)]
#[must_use]
pub struct PageTarget {
	pub(crate) pattern: &'static str,
	pub(crate) params: Vec<(String, String)>,
	pub(crate) splat_values: Vec<String>,
	pub(crate) input: Option<Result<serde_json::Value, String>>,
	pub(crate) hash: Option<String>,
}

impl PageTarget {
	/// Targets the page of the view pattern that these params belong to.
	pub fn new<Params: ViewPatternParams>(params: Params) -> Self {
		let decoded_match = params.into_decoded_match();
		Self {
			pattern: Params::PATTERN,
			params: decoded_match.params,
			splat_values: decoded_match.splat_values,
			input: None,
			hash: None,
		}
	}

	/// Targets a page with compile-time checked search input matching
	/// [`ViewPatternSearch::Search`]. The href resolver still checks that every
	/// serialized query entry round-trips cleanly through the matched loaders.
	pub fn with_search<Params: ViewPatternSearch>(params: Params, search: &Params::Search) -> Self {
		Self::new(params).set_input(search)
	}

	/// Sets the search input for all views at or above the target pattern.
	/// [`crate::PageHrefs::to_href`] checks the input against each view's
	/// declaration. Vorma reports invalid redirects and responds with HTTP 500.
	pub fn set_input<Input: Serialize>(mut self, input: &Input) -> Self {
		self.input =
			Some(serde_json::to_value(FiniteFloats(input)).map_err(|error| error.to_string()));
		self
	}

	/// Sets the URL fragment, written without its leading `#`.
	pub fn set_hash(mut self, hash: impl Into<String>) -> Self {
		self.hash = Some(hash.into());
		self
	}
}

/// An endpoint given by one of the application's API patterns, with its
/// params and, for a follow-up `GET` request, its search input. Two targets
/// are equal when their pattern, params and search input agree.
#[derive(Clone, Debug, PartialEq)]
#[must_use]
pub struct ApiEndpointTarget {
	pub(crate) pattern: &'static str,
	pub(crate) params: Vec<(String, String)>,
	pub(crate) splat_values: Vec<String>,
	pub(crate) input: Option<Result<serde_json::Value, String>>,
}

impl ApiEndpointTarget {
	/// Targets the endpoints of the pattern that these params belong to. The
	/// redirect's status and the request's method decide which method's
	/// endpoint receives the follow-up request.
	pub fn new<Params: ApiPatternParams>(params: Params) -> Self {
		let decoded_match = params.into_decoded_match();
		Self {
			pattern: Params::PATTERN,
			params: decoded_match.params,
			splat_values: decoded_match.splat_values,
			input: None,
		}
	}

	/// Sets search input for a follow-up `GET` request. The input must fit the
	/// endpoint's input type, and the endpoint must receive every entry of the
	/// href's query in its input. The input must omit Vorma's reserved keys
	/// `vorma-json` and `vorma-assets`. Vorma uses the same query encoding as
	/// [`crate::PageHrefs::to_href`]. Vorma reports invalid redirects and
	/// responds with HTTP 500.
	pub fn set_input<Input: Serialize>(mut self, input: &Input) -> Self {
		self.input =
			Some(serde_json::to_value(FiniteFloats(input)).map_err(|error| error.to_string()));
		self
	}
}

/// Where a navigation redirect sends the browser.
#[derive(Clone, Debug, PartialEq)]
pub enum RedirectTarget {
	/// A URL that Vorma does not declare, used as the `location` unchanged.
	/// It must consist of ASCII characters without control characters because
	/// an HTTP header carries bytes that a browser reads one character each:
	/// percent-encode its path and query, and write an internationalized host
	/// in its ASCII form. When the URL starts with a scheme, the scheme must be
	/// `http` or `https` (in any ASCII letter case) followed by `//` and a
	/// non-empty authority. A scheme-relative URL also requires an authority.
	/// Relative paths are valid. Vorma rejects whitespace and backslashes.
	/// The application must decide which destinations it trusts. Vorma reports
	/// invalid redirect results and answers 500.
	Url(String),
	/// A page given by one of the application's view patterns.
	Page(PageTarget),
}

impl From<PageTarget> for RedirectTarget {
	fn from(target: PageTarget) -> Self {
		Self::Page(target)
	}
}

/// A navigation redirect: it sends the user to a page or a URL. The Vorma
/// client receives it as a client redirect when it needs one; any other
/// caller receives a 3xx response. View loaders, API endpoints, and task
/// middleware can return it.
#[derive(Debug)]
#[must_use]
pub struct Redirect {
	pub(crate) target: RedirectTarget,
	pub(crate) status: RedirectStatus,
	pub(crate) meta: ResponseMeta,
}

impl Redirect {
	/// Redirects to a page or a URL with this redirect status.
	pub fn new(target: impl Into<RedirectTarget>, status: RedirectStatus) -> Self {
		Self {
			target: target.into(),
			status,
			meta: ResponseMeta::default(),
		}
	}

	/// Where the redirect sends the user.
	pub fn target(&self) -> &RedirectTarget {
		&self.target
	}

	/// The redirect status.
	pub fn status(&self) -> RedirectStatus {
		self.status
	}
}

response_meta_methods!(Redirect);

/// A typed call receives an explicit destination and its exact version.
/// Declare the GET query with [`crate::ApiEndpoint::allow_redirect_to`]
/// and give both endpoints the same [`crate::ApiReplyContract`].
/// Use a 303 after a write.
/// A destination refusal says nothing about whether that write committed.
///
/// An ordinary call receives an HTTP redirect to a destination that accepts
/// ordinary callers. Both endpoints must share a [reply contract](crate::ApiEndpoint::reply_contract)
/// or omit it and have identical transport, output and declared error types.
/// A 303 switches to GET, a 302 switches POST to GET, and 307 and 308 preserve
/// the method and body. Forwarding a body requires identical input types.
#[derive(Debug)]
#[must_use]
pub struct ApiEndpointRedirect {
	pub(crate) target: ApiEndpointTarget,
	pub(crate) status: RedirectStatus,
	pub(crate) meta: ResponseMeta,
}

impl ApiEndpointRedirect {
	/// Redirects the call to an endpoint with this redirect status.
	pub fn new(target: ApiEndpointTarget, status: RedirectStatus) -> Self {
		Self {
			target,
			status,
			meta: ResponseMeta::default(),
		}
	}

	/// The endpoint that answers the call.
	pub fn target(&self) -> &ApiEndpointTarget {
		&self.target
	}

	/// The redirect status.
	pub fn status(&self) -> RedirectStatus {
		self.status
	}
}

response_meta_methods!(ApiEndpointRedirect);

/// A `304 Not Modified` answer from a `GET` API endpoint. Vorma sends it
/// without a body. A 304 requires exactly one ETag that matches the request's
/// `If-None-Match`. Vorma reports an error and answers 500 for other methods,
/// cookies, submitted proofs and operations that prohibit storage.
///
/// Prefer [`crate::ApiEndpointCtx::conditional_get`] for a cheap content revision.
/// When authoring a 304 directly, authorize the request first. Check a validator
/// for this exact representation, including its protocol and endpoint version.
/// Ignore `If-Modified-Since` when `If-None-Match` is present or the date cannot
/// identify the right variant. Include the same validators, cache policy,
/// `Vary` and other required metadata as on the corresponding successful reply.
///
/// Vorma's browser client can read this answer only when the browser's HTTP
/// cache revalidated the call: the browser sent the `If-None-Match` header
/// from its stored response, and it answers the call with the stored body.
/// A conditional header that application code sets on a call, for example
/// in the client's `prepareRequestFn`, is not supported: the browser then
/// gives the client the 304 itself, which has no body that the client can
/// read.
///
/// For a body-derived ETag, wrap the service with [`crate::http_cache::etag_layer`].
/// This saves transfer after the handler has done its work.
#[derive(Debug, Default)]
#[must_use]
pub struct NotModified {
	pub(crate) meta: ResponseMeta,
}

impl NotModified {
	/// Answers 304 without a body.
	pub fn new() -> Self {
		Self::default()
	}
}

response_meta_methods!(NotModified);

/// An API endpoint's successful result. A handler returns
/// `Ok(value.into())`, where the value is a [`Respond`], an
/// [`ApiEndpointRedirect`], a [`NotModified`], or the endpoint's output. A
/// navigation redirect is a [`TerminalOutcome`].
#[derive(Debug)]
pub enum ApiEndpointResult<Output> {
	/// Responds with output.
	Respond(Respond<Output>),
	/// A representation bound to this request by [`ConditionalGet::respond_with`].
	Conditional(ConditionalResponse<Output>),
	/// Answers with another of the application's endpoints instead.
	Redirect(ApiEndpointRedirect),
	/// Answers 304 without a body.
	NotModified(NotModified),
}

impl<Output: Serialize> From<Output> for ApiEndpointResult<Output> {
	/// Responds with the output and no other metadata.
	fn from(output: Output) -> Self {
		Self::Respond(Respond::new(output))
	}
}

impl<Output> From<Respond<Output>> for ApiEndpointResult<Output> {
	fn from(respond: Respond<Output>) -> Self {
		Self::Respond(respond)
	}
}

impl<Output> From<ApiEndpointRedirect> for ApiEndpointResult<Output> {
	fn from(redirect: ApiEndpointRedirect) -> Self {
		Self::Redirect(redirect)
	}
}

impl<Output> From<NotModified> for ApiEndpointResult<Output> {
	fn from(not_modified: NotModified) -> Self {
		Self::NotModified(not_modified)
	}
}

/// The declared public error type of a handler that declares none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum NoDeclaredError {}

impl TsGen for NoDeclaredError {
	fn type_ref() -> TypeRef {
		TypeRef::Union(Vec::new())
	}
}

/// The fixed public failure of task middleware. The browser receives its
/// `client_msg`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, TsGen)]
#[serde(rename_all = "camelCase")]
pub struct RequestRejected {
	/// Text that the browser receives.
	pub client_msg: String,
}

/// A handler failure specifies an HTTP status and can contribute headers and cookies.
///
/// [`Failure::from_declared`] sends the serialized error to the browser.
/// Vorma logs the handler kind, pattern, and status at debug level. It omits
/// the declared payload and request URL from the log. [`Failure::from_undeclared`]
/// and [`Failure::internal`] send no error details to the browser. Vorma logs
/// their cause chains at error level. Keep sensitive data out of those errors.
///
/// `?` converts a [`Failure`] or [`Redirect`] into a [`TerminalOutcome`].
/// Arbitrary standard errors do not convert implicitly into [`TerminalOutcome`]
/// so that `?` on a `DeclaredError` fails at compile time instead of turning a
/// declared error into an HTTP 500 at runtime. Use [`Failure::from_declared`]
/// for declared errors and [`Failure::from_undeclared`] or
/// [`TerminalOutcome::internal`] for unexpected internal errors.
///
/// # Document contributions
///
/// A failure has the document methods of [`Render`] and [`Continue`]. They
/// apply when the failure ends a page request, from a server view loader or from task
/// middleware, and they have no effect when it ends an API endpoint's request.
///
/// The page then renders the application's error boundary with the document
/// that the positions contributed in order: the contributions of the positions
/// above the failing one remain, then the failure's contributions merge after
/// them, and the positions after the failing one contribute nothing. A failing
/// handler overrides or unsets what it does not want from the positions above
/// it, with [`AttrValue::Unset`] for an attribute or with a head element that
/// replaces an earlier one, such as another `<title>`.
#[must_use]
pub struct Failure<DeclaredError> {
	pub(crate) kind: FailureKind<DeclaredError>,
	pub(crate) status: StatusCode,
	pub(crate) document: DocumentParts,
	pub(crate) meta: ResponseMeta,
}

pub(crate) enum FailureKind<DeclaredError> {
	Declared(DeclaredError),
	Undeclared(Box<dyn StdError + Send + Sync>),
}

impl<DeclaredError> Failure<DeclaredError> {
	fn new(kind: FailureKind<DeclaredError>, status: StatusCode) -> Self {
		Self {
			kind,
			status,
			document: DocumentParts::default(),
			meta: ResponseMeta::default(),
		}
	}

	/// A failure with a declared error and its status, which must be a 4xx or
	/// 5xx status; any other status makes the result invalid: Vorma reports it
	/// and answers 500. The browser receives the error's serialized form.
	pub fn from_declared(error: DeclaredError, status: StatusCode) -> Self {
		Self::new(FailureKind::Declared(error), status)
	}

	/// A failure without a public payload, with its status, which must be a
	/// 4xx or 5xx status; any other status makes the result invalid: Vorma
	/// reports it and answers 500.
	pub fn from_undeclared(
		error: impl Into<Box<dyn StdError + Send + Sync>>,
		status: StatusCode,
	) -> Self {
		Self::new(FailureKind::Undeclared(error.into()), status)
	}

	/// An undeclared internal server error (HTTP 500) with no public payload.
	pub fn internal(error: impl Into<Box<dyn StdError + Send + Sync>>) -> Self {
		Self::from_undeclared(error, StatusCode::INTERNAL_SERVER_ERROR)
	}

	/// The failure's status.
	pub fn status(&self) -> StatusCode {
		self.status
	}

	/// The declared error of a failure that [`Failure::from_declared`] made,
	/// or `None` for any other failure.
	pub fn declared_error(&self) -> Option<&DeclaredError> {
		match &self.kind {
			FailureKind::Declared(error) => Some(error),
			FailureKind::Undeclared(_) => None,
		}
	}

	/// The error of a failure that [`Failure::from_undeclared`] or
	/// [`Failure::internal`] made, or `None` for any other failure.
	pub fn undeclared_error(&self) -> Option<&(dyn StdError + Send + Sync + 'static)> {
		match &self.kind {
			FailureKind::Undeclared(error) => Some(error.as_ref()),
			FailureKind::Declared(_) => None,
		}
	}
}

response_meta_methods!(Failure<DeclaredError>, DeclaredError);
document_methods!(Failure<DeclaredError>, DeclaredError);

impl<DeclaredError> fmt::Debug for Failure<DeclaredError> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		let kind = match &self.kind {
			FailureKind::Declared(_) => "declared",
			FailureKind::Undeclared(_) => "undeclared",
		};
		formatter
			.debug_struct("Failure")
			.field("kind", &kind)
			.field("status", &self.status)
			.field("meta", &self.meta)
			.finish()
	}
}

/// What ends a handler without its success value: a navigation redirect or a
/// failure. Every handler kind returns `Result<Success, TerminalOutcome<DeclaredError>>`,
/// so a helper that is generic over `DeclaredError` can redirect or fail in any
/// handler.
///
/// `?` converts a [`Redirect`] or a [`Failure`] into a [`TerminalOutcome`].
/// Arbitrary standard errors must be converted explicitly with
/// [`TerminalOutcome::internal`] or [`Failure::from_undeclared`] so that `?`
/// on a declared error cannot compile into an unintended HTTP 500.
///
/// A redirect or a failure that a handler returns directly is written
/// `Err(value.into())`. The variants contain boxed values so that a handler's
/// `Result` stays small.
#[derive(Debug)]
#[must_use]
pub enum TerminalOutcome<DeclaredError> {
	/// Sends the user to a page or a URL instead of finishing the handler.
	Redirect(Box<Redirect>),
	/// Ends the handler with a failure.
	Failure(Box<Failure<DeclaredError>>),
}

impl<DeclaredError> TerminalOutcome<DeclaredError> {
	/// Ends the handler with an undeclared internal server error (HTTP 500).
	pub fn internal(error: impl Into<Box<dyn StdError + Send + Sync>>) -> Self {
		Self::from(Failure::internal(error))
	}
}

impl<DeclaredError> From<Redirect> for TerminalOutcome<DeclaredError> {
	fn from(redirect: Redirect) -> Self {
		Self::Redirect(Box::new(redirect))
	}
}

impl<DeclaredError> From<Failure<DeclaredError>> for TerminalOutcome<DeclaredError> {
	fn from(failure: Failure<DeclaredError>) -> Self {
		Self::Failure(Box::new(failure))
	}
}
