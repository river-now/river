//! The Tower services that an application mounts: Vorma's application service and the
//! static public assets layer.

use std::collections::HashSet;
use std::convert::Infallible;
use std::error::Error as StdError;
use std::path::Path;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::{Buf, Bytes};
use futures_util::future::{self, BoxFuture, FutureExt};
use futures_util::{StreamExt, TryStreamExt};
use http::header::{
	ACCEPT_RANGES, CACHE_CONTROL, CONTENT_RANGE, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
};
use http::uri::PathAndQuery;
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt, Either, Empty, Limited};
use primitives_rs::async_work::memoized_tasks::{TaskCtx, TaskRuntime};
use primitives_rs::http::cross_origin_protection::CrossOriginProtection;
use primitives_rs::http::range_requests::unsatisfied_content_range;
use serde_json::Value;
use tower_layer::Layer;
use tower_service::Service;
use vorma_contract::contract::{
	ACCEPT_RANGES_BYTES, ASSET_PRELOAD_QUERY_KEY, DEV_CLIENT_SCRIPT_PATH, DEV_CRITICAL_CSS_PATH,
	DEV_OVERLAY_CSS_PATH, DEV_READINESS_PATH, IMMUTABLE_CACHE_CONTROL, NO_STORE_CACHE_CONTROL,
	NOT_FOUND_VIEW_PATTERN, TEXT_CONTENT_TYPE, TRANSPORT_QUERY_KEYS, TransitionMode,
	UNNAMED_BUILD_QUERY_VALUE, VIEW_PAYLOAD_QUERY_KEY, X_CONTENT_TYPE_OPTIONS_NOSNIFF,
};
use vorma_contract::wire::{
	AssetPreloadPayload, BootstrapPayload, FailureWire, ImmediatePackWire, NavPayload,
	OrderedObject, PageFailureWire, PageWire, RouteRecordWire,
};
use vorma_contract::{canonicalize_destination, canonicalize_request_path, decode_path_segment};

use crate::build_output::{
	BrowserBuildAssets, BuildAssets, BuildOutput, BuildRead, BuildSnapshot, ClientBuildId,
	ClientModule, RuntimeMode,
};
use crate::csp::DefaultCsp;
use crate::ctx::{
	MatchedApiEndpoint, MatchedPage, PageRenderMode, PageRequestMode, PatternMatch, RequestFacts,
	RequestKind, RequestedBuild,
};
use crate::declarations::{ApiEndpointInputSource, InputError, Invocation, input_failure_outcome};
use crate::document::DocumentRules;
use crate::execution::{Committed, FailedPosition, PhaseInvocation, PhaseResult, run_phase};
use crate::finalize::{
	ACCEPTS_CLIENT_REDIRECT_HEADER, CLIENT_BUILD_ID_HEADER, HtmlFinalization, RedirectForm,
	ResolvedRedirect, VormaBody, finalize_api_endpoint_failure, finalize_api_endpoint_or_report,
	finalize_api_endpoint_success, finalize_build_skew, finalize_dev_client_script,
	finalize_dev_critical_css, finalize_dev_overlay_css, finalize_html, finalize_json,
	finalize_not_modified, finalize_or_report, finalize_readiness, finalize_redirect,
	finalize_status, is_json_content_type, strip_head_body,
};
use crate::outcome::{
	Contribution, HandlerLabel, Outcome, RedirectKind, Redirection, ResolveTarget,
	invalid_input_outcome,
};
use crate::pattern::DecodedMatch;
use crate::payload::{
	DocumentInput, prepare_preload_assets, render_document, to_document_attrs_wire, to_head_wire,
};
use crate::plan::{
	ApiEndpointInputPlan, ApiEndpointNode, ClassifiedRequest, CurrentServingPlan, NotFoundViewNode,
	ServingPlan, ViewNode, ViewPosition,
};
use crate::search::{ParsedSearch, QueryIndex, SearchShape};
use crate::static_public_asset::{
	FileRange, StaticPublicAssetAnswer, StaticPublicAssetBody, decide_static_public_asset_answer,
	read_content_type,
};
use primitives_rs::http::form_data::{FormContentType, FormContentTypeError};

/// Vorma's application service, a Tower service. Mount it where the application
/// delegates requests to Vorma, such as an axum router's fallback service.
///
/// Mount the service so that it receives each request with its complete
/// application path, as the browser's address bar shows it. Vorma matches the
/// path against its patterns, and the browser client matches the path in the
/// address bar against the same patterns, so a mount or a host layer that
/// removes or rewrites part of the path makes the two disagree. For example,
/// axum's `Router::nest("/app", ...)` removes `/app` from the path that the
/// nested service sees, so the service would match `/app/docs` as `/docs`
/// while the browser matches it as `/app/docs`. A fallback service receives
/// the complete path.
///
/// Every handler of a request (task middleware, server view loaders, and API
/// endpoints) runs in its own Tokio task, so a `tokio::task_local!` value that
/// the host sets around the call to this service is not visible to any handler.
/// A host that has per-request values puts them in the request's extensions,
/// which every handler reads from `request`.
///
/// A request that matches no Vorma pattern goes to the fallback, which
/// answers with an empty 404 unless [`AppService::set_fallback`] replaces it.
/// So does a request with a path that cannot be percent-decoded as UTF-8,
/// which matches no Vorma pattern. A request with a matched param or splat
/// value that cannot be decoded gets status 400.
///
/// Vorma collects a JSON request body in memory before it decodes it, and it
/// decodes a form body as the body arrives, with its uploaded files in
/// temporary files. It reads at most
/// [`App::max_request_body_size`](crate::App::max_request_body_size) of a
/// body, or the limit that
/// [`ApiEndpoint::set_max_request_body_size`](crate::ApiEndpoint::set_max_request_body_size)
/// sets for the endpoint, and answers a larger body with status 413. The
/// documentation of `max_request_body_size` describes the memory that one
/// request can use. A form body is also bounded by the endpoint's
/// [`FormInputLimits`](crate::FormInputLimits), which bound its number of
/// parts, each text value, and each uploaded file, and which name the
/// directory of its uploaded files. A limit of the host server applies as
/// well, for example tower-http's `RequestBodyLimitLayer`, and the lower
/// limit wins; axum's `DefaultBodyLimit` does not apply to a fallback
/// service.
///
/// A page request with the query parameter `vorma-json` asks for the page's
/// navigation payload, the JSON that Vorma's browser client reads, and the
/// parameter's value names the client's build. A request that names another
/// build than the server's gets the build-skew answer instead. The value `_`
/// names no build, so a request with `vorma-json=_` gets the navigation
/// payload whatever the server's build is: a developer can read the payload
/// that the browser client receives, for example with `curl`. An empty value
/// gets status 400.
///
/// By default, a `GET` or `HEAD` with the reserved `vorma-assets` query key
/// receives a 404 whether or not a page matches. It bypasses task middleware,
/// build-skew checks, and the fallback. Matched API endpoints still run normally.
///
/// With [`AppBuilder::enable_asset_preloading`](crate::AppBuilder::enable_asset_preloading),
/// a page request with the query parameter `vorma-assets` instead asks for the
/// URLs of the page's view modules, their static dependencies, and their
/// stylesheets, which the browser client downloads ahead of a navigation
/// without running them. Its value names the build as for `vorma-json`. Vorma
/// runs task middleware and checks the page's strict search policy without
/// running server or client loaders. Matching assets can include views that a
/// server loader would reject. The preload response contains no server data
/// from those views.
/// When enabled, a page request with both transport parameters gets status 400.
/// The service creates each request's task context from the task runtime that
/// the application gave to [`LoadedApp::service`](crate::LoadedApp::service).
pub struct AppService<State, Fallback = NotFound> {
	inner: Arc<AppServiceInner<State>>,
	fallback: Fallback,
}

impl<State, Fallback: Clone> Clone for AppService<State, Fallback> {
	fn clone(&self) -> Self {
		Self {
			inner: Arc::clone(&self.inner),
			fallback: self.fallback.clone(),
		}
	}
}

pub(crate) struct AppServiceInner<State> {
	pub(crate) has_not_found_view: bool,
	pub(crate) asset_preloading: bool,
	pub(crate) document_rules: Arc<DocumentRules>,
	pub(crate) build: Arc<BuildOutput>,
	pub(crate) plan: Arc<CurrentServingPlan<State>>,
	pub(crate) max_request_body_size: usize,
	pub(crate) tasks: TaskRuntime<State>,
	pub(crate) cross_origin_protection: Arc<CrossOriginProtection>,
	pub(crate) default_csp: DefaultCsp,
}

impl<State: Send + Sync + 'static> AppService<State> {
	pub(crate) fn new(inner: AppServiceInner<State>) -> Self {
		Self {
			inner: Arc::new(inner),
			fallback: NotFound,
		}
	}
}

impl<State, Fallback> AppService<State, Fallback> {
	/// Serves requests that match no Vorma pattern with this Tower service,
	/// such as a page for unknown URLs, as tower-http's `ServeDir::fallback`
	/// does.
	pub fn set_fallback<NewFallback>(
		self,
		fallback: NewFallback,
	) -> AppService<State, NewFallback> {
		AppService {
			inner: self.inner,
			fallback,
		}
	}

	/// Returns the composable in-layout not-found Tower service sharing this
	/// service's runtime and build when the application declared
	/// [`crate::App::not_found_view`], or `None` otherwise.
	pub fn not_found_service(&self) -> Option<NotFoundPageService<State>> {
		self.inner
			.has_not_found_view
			.then(|| NotFoundPageService::new(Arc::clone(&self.inner)))
	}
}

/// Composable Tower service that renders the application's declared
/// [`crate::NotFoundView`] inside the root layout (`"/"`, when declared) with
/// HTTP 404 status for both HTML documents and Vorma navigation payloads.
///
/// Mount this service explicitly at the point in the host server's fallback
/// chain where unmatched browser page requests should render the in-layout 404
/// view (after host routes, API 404 handlers, and missing static asset
/// handling). Non-`GET`/`HEAD` requests and paths that cannot be percent-decoded
/// as UTF-8 receive an empty 404 response.
pub struct NotFoundPageService<State> {
	inner: Arc<AppServiceInner<State>>,
}

impl<State> Clone for NotFoundPageService<State> {
	fn clone(&self) -> Self {
		Self {
			inner: Arc::clone(&self.inner),
		}
	}
}

impl<State> NotFoundPageService<State> {
	pub(crate) fn new(inner: Arc<AppServiceInner<State>>) -> Self {
		Self { inner }
	}
}

impl<State, RequestBody> Service<Request<RequestBody>> for NotFoundPageService<State>
where
	State: Send + Sync + 'static,
	RequestBody: Send + 'static,
{
	type Response = Response<VormaBody>;
	type Error = Infallible;
	type Future = BoxFuture<'static, Result<Self::Response, Infallible>>;

	fn poll_ready(&mut self, _ctx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
		Poll::Ready(Ok(()))
	}

	fn call(&mut self, request: Request<RequestBody>) -> Self::Future {
		let inner = Arc::clone(&self.inner);
		async move { Ok(inner.handle_not_found(request).await) }.boxed()
	}
}

/// The default fallback of an [`AppService`]: an empty 404 response.
#[derive(Clone, Copy, Debug)]
pub struct NotFound;

impl<RequestBody> Service<Request<RequestBody>> for NotFound {
	type Response = Response<Empty<Bytes>>;
	type Error = Infallible;
	type Future = future::Ready<Result<Response<Empty<Bytes>>, Infallible>>;

	fn poll_ready(&mut self, _ctx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
		Poll::Ready(Ok(()))
	}

	fn call(&mut self, _request: Request<RequestBody>) -> Self::Future {
		let mut response = Response::new(Empty::new());
		*response.status_mut() = StatusCode::NOT_FOUND;
		response.headers_mut().insert(
			X_CONTENT_TYPE_OPTIONS,
			HeaderValue::from_static(X_CONTENT_TYPE_OPTIONS_NOSNIFF),
		);
		future::ready(Ok(response))
	}
}

impl<State, Fallback, FallbackBody, RequestBody> Service<Request<RequestBody>>
	for AppService<State, Fallback>
where
	State: Send + Sync + 'static,
	Fallback: Service<Request<RequestBody>, Response = Response<FallbackBody>, Error = Infallible>
		+ Clone
		+ Send
		+ 'static,
	Fallback::Future: Send,
	RequestBody: http_body::Body + Send + 'static,
	RequestBody::Data: Send,
	RequestBody::Error: Into<Box<dyn StdError + Send + Sync>>,
{
	type Response = Response<Either<VormaBody, FallbackBody>>;
	type Error = Infallible;
	type Future = BoxFuture<'static, Result<Self::Response, Infallible>>;

	fn poll_ready(&mut self, ctx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
		self.fallback.poll_ready(ctx)
	}

	fn call(&mut self, request: Request<RequestBody>) -> Self::Future {
		// The ready clone serves this request; a fresh clone waits for the next.
		let clone = self.fallback.clone();
		let mut fallback = std::mem::replace(&mut self.fallback, clone);
		let inner = Arc::clone(&self.inner);
		async move {
			match inner.handle(request).await {
				Handled::Response(response) => Ok(response.map(Either::Left)),
				Handled::Unmatched(request) => fallback
					.call(request)
					.await
					.map(|response| response.map(Either::Right)),
			}
		}
		.boxed()
	}
}

/// How Vorma handled a request.
enum Handled<RequestBody> {
	Response(Response<VormaBody>),
	/// The request matches no Vorma pattern, so the fallback serves it.
	Unmatched(Request<RequestBody>),
}

/// The handlers that answer a matched request.
enum Dispatch<'plan, State> {
	ApiEndpoint {
		node: &'plan ApiEndpointNode<State>,
		decoded_match: DecodedMatch,
	},
	View {
		positions: Vec<ViewPosition<'plan, State>>,
		answer: PageAnswer,
	},
}

/// What a page request receives.
#[derive(Clone, Copy)]
enum PageAnswer {
	/// The rendered page.
	Render(PageResponse),
	/// The page's asset preload list.
	AssetPreload,
}

/// The representation of a rendered page.
#[derive(Clone, Copy)]
enum PageResponse {
	/// The page's HTML document.
	Document,
	/// The page's navigation payload.
	NavPayload,
}

/// What every invocation of one request shares.
struct RequestSession<'plan, State> {
	plan: &'plan Arc<ServingPlan<State>>,
	facts: Arc<RequestFacts>,
	task_ctx: TaskCtx<State>,
	accepts_client_redirect: bool,
}
impl<State> RequestSession<'_, State> {
	fn client_build_id(&self) -> &ClientBuildId {
		&self.plan.snapshot.metadata.client_build_id
	}

	fn contract_version_header(&self) -> &HeaderValue {
		self.plan.snapshot.metadata.declarations_hash.header_value()
	}

	/// A navigation redirect is a client redirect when the request accepts
	/// one; an endpoint redirect is always a 3xx response. A page request's
	/// redirect has the view cache policy, and an endpoint request's redirect
	/// that Vorma cannot assemble gets the endpoint failure envelope.
	fn finalize_redirect(
		&self,
		redirection: Redirection,
		contribution: &Contribution,
	) -> Response<VormaBody> {
		let client_build_id = self.client_build_id();
		let contract_version = self.contract_version_header();
		let form = match redirection.kind {
			RedirectKind::ApiEndpoint => RedirectForm::ApiEndpoint,
			RedirectKind::Nav if self.accepts_client_redirect => RedirectForm::NavFollowedByClient,
			RedirectKind::Nav => RedirectForm::NavResponse,
		};
		let redirect = ResolvedRedirect {
			location: redirection.location,
			status: redirection.status,
			form,
		};
		let finalized =
			finalize_redirect(redirect, contribution, client_build_id, contract_version);
		match self.facts.kind {
			RequestKind::Page { .. } => finalize_or_report(finalized, client_build_id),
			RequestKind::ApiEndpoint { .. } => {
				finalize_api_endpoint_or_report(finalized, client_build_id, contract_version)
			}
		}
	}
}

/// Internal per-request cache passed from [`StaticPublicAssetsService`] to
/// [`AppService`] via request extensions so development mode does not read
/// `dist/dev/metadata.json` twice on one request.
#[derive(Clone)]
struct RequestBuildSnapshot {
	build: Arc<BuildOutput>,
	read: BuildRead,
}

impl<State: Send + Sync + 'static> AppServiceInner<State> {
	/// The plan for the current build. In development, a new build gets a new
	/// plan when a request first sees it. `None` after a build that cannot be
	/// read or planned, which the read or the planning has reported. The plan's
	/// state changes before another read of the build starts, so the state
	/// follows the latest read.
	async fn read_plan(
		&self,
		cached: Option<RequestBuildSnapshot>,
	) -> Option<Arc<ServingPlan<State>>> {
		let cached = cached
			.filter(|cached| Arc::ptr_eq(&cached.build, &self.build))
			.map(|cached| cached.read);
		self.build
			.read_snapshot_then(cached, |read| self.plan.update(read.result))
			.await
	}

	fn spawn_invocation<Input>(
		&self,
		session: &RequestSession<'_, State>,
		invoke_handler_fn: &(
		     dyn Fn(Invocation<State, Input>) -> BoxFuture<'static, Outcome> + Send + Sync
		 ),
		decoded_match: DecodedMatch,
		input: Input,
		label: HandlerLabel,
	) -> PhaseInvocation {
		let future = invoke_handler_fn(Invocation {
			state: Arc::clone(self.tasks.state()),
			facts: Arc::clone(&session.facts),
			task_ctx: session.task_ctx.clone(),
			decoded_match,
			input,
			label: label.clone(),
		});
		PhaseInvocation { future, label }
	}

	async fn handle<RequestBody>(&self, request: Request<RequestBody>) -> Handled<RequestBody>
	where
		RequestBody: http_body::Body + Send + 'static,
		RequestBody::Data: Send,
		RequestBody::Error: Into<Box<dyn StdError + Send + Sync>>,
	{
		let is_head = request.method() == Method::HEAD;
		match self.handle_inner(request).await {
			Handled::Response(response) if is_head => Handled::Response(strip_head_body(response)),
			handled => handled,
		}
	}

	async fn handle_inner<RequestBody>(
		&self,
		mut request: Request<RequestBody>,
	) -> Handled<RequestBody>
	where
		RequestBody: http_body::Body + Send + 'static,
		RequestBody::Data: Send,
		RequestBody::Error: Into<Box<dyn StdError + Send + Sync>>,
	{
		let cached_snapshot = request.extensions_mut().remove::<RequestBuildSnapshot>();
		let Some(plan) = self.read_plan(cached_snapshot.clone()).await else {
			return Handled::Response(finalize_status(StatusCode::INTERNAL_SERVER_ERROR, None));
		};
		let (mut parts, body) = request.into_parts();
		let snapshot: &BuildSnapshot = &plan.snapshot;
		let client_build_id = &snapshot.metadata.client_build_id;
		if let BuildAssets::Browser(browser) = &snapshot.metadata.assets
			&& browser.runtime_mode == RuntimeMode::Dev
			&& matches!(parts.method, Method::GET | Method::HEAD)
		{
			let response = match parts.uri.path() {
				DEV_READINESS_PATH => Some(finalize_readiness(client_build_id, browser)),
				DEV_CRITICAL_CSS_PATH => Some(finalize_dev_critical_css(&browser.critical_css)),
				DEV_CLIENT_SCRIPT_PATH => Some(finalize_dev_client_script()),
				DEV_OVERLAY_CSS_PATH => Some(finalize_dev_overlay_css()),
				_ => None,
			};
			if let Some(response) = response {
				return Handled::Response(response);
			}
		}
		let bad_request = || {
			Handled::Response(finalize_status(
				StatusCode::BAD_REQUEST,
				Some(client_build_id),
			))
		};
		let unmatched = |mut parts: http::request::Parts, body: RequestBody| {
			if let Some(cached) = cached_snapshot {
				parts.extensions.insert(cached);
			}
			Handled::Unmatched(Request::from_parts(parts, body))
		};
		// A HEAD request is answered as the GET request for its URL, and
		// `handle` strips the body frames while preserving the exact length.
		let method = if parts.method == Method::HEAD {
			Method::GET
		} else {
			parts.method.clone()
		};
		// A path that cannot be decoded matches no Vorma pattern.
		let path = canonicalize_request_path(parts.uri.path());
		let classified = match &path {
			Ok(path) => plan.classify(&method, path),
			Err(_) => Ok(None),
		};
		let mut search_entries = read_search_entries(&parts.uri);
		// A disabled preload must give no clue whether a page matched, including
		// through the fallback, a malformed parameter, or a stale build ID.
		// API-only applications serve no browser views, so they never intercept
		// unmatched requests for this browser transport parameter.
		if matches!(snapshot.metadata.assets, BuildAssets::Browser(_))
			&& method == Method::GET
			&& !matches!(classified, Ok(Some(ClassifiedRequest::ApiEndpoint { .. })))
			&& let Some(response) = self.reject_disabled_preload(&search_entries)
		{
			return Handled::Response(response);
		}
		let (path, classified) = match (path, classified) {
			(Ok(path), Ok(Some(classified))) => (path, classified),
			// A matched param or splat value that cannot be decoded is
			// Vorma's own input.
			(_, Err(_)) => return bad_request(),
			_ => return unmatched(parts, body),
		};
		let contract_version = snapshot.metadata.declarations_hash.header_value();
		let (kind, dispatch) = match classified {
			ClassifiedRequest::View { positions } => {
				let (mode, answer) =
					match prepare_page_request(&mut parts, &mut search_entries, client_build_id) {
						Ok(prepared) => prepared,
						Err(response) => return Handled::Response(response),
					};
				let kind = RequestKind::Page {
					matched: MatchedPage {
						pattern_matches: positions
							.iter()
							.map(|position| PatternMatch {
								pattern: position.node.pattern.to_owned(),
								decoded_match: position.decoded_match.clone(),
							})
							.collect(),
					},
					document_rules: Arc::clone(&self.document_rules),
					csp_sources: Arc::clone(&snapshot.page_csp_sources),
					mode,
				};
				(kind, Dispatch::View { positions, answer })
			}
			// An endpoint request from another build executes normally; its
			// response carries this build's ID, which the browser reports as a
			// mismatch.
			ClassifiedRequest::ApiEndpoint {
				node,
				decoded_match,
			} => {
				let requires_cross_origin_check =
					crate::declarations::endpoint_requires_cross_origin_protection(
						node.declaration.kind,
						&node.declaration.method,
					);
				if requires_cross_origin_check
					&& !node.declaration.dangerous_allow_cross_origin
					&& self
						.cross_origin_protection
						.verify_origin_headers(&parts.headers, &parts.uri)
						.is_err()
				{
					let forbidden = Contribution {
						status: Some(StatusCode::FORBIDDEN),
						..Contribution::default()
					};
					return Handled::Response(finalize_api_endpoint_or_report(
						finalize_api_endpoint_failure(
							StatusCode::FORBIDDEN,
							None,
							&forbidden,
							client_build_id,
							contract_version,
						),
						client_build_id,
						contract_version,
					));
				}
				let Ok(requested_client_build_id) = read_requested_client_build_id(&parts.headers)
				else {
					return bad_request();
				};
				let kind = RequestKind::ApiEndpoint {
					matched: MatchedApiEndpoint {
						kind: node.declaration.kind,
						method: node.declaration.method.clone(),
						pattern: node.declaration.pattern,
						decoded_match: decoded_match.clone(),
					},
					requested_client_build_id,
				};
				(
					kind,
					Dispatch::ApiEndpoint {
						node,
						decoded_match,
					},
				)
			}
		};
		let (session, middleware) = self
			.run_request_middleware(&plan, parts, kind, &method, &path)
			.await;
		Handled::Response(match dispatch {
			Dispatch::ApiEndpoint {
				node,
				decoded_match,
			} => {
				self.respond_api_endpoint(ApiEndpointRespondInput {
					session: &session,
					middleware,
					node,
					decoded_match,
					search_entries: &search_entries,
					body,
				})
				.await
			}
			Dispatch::View { positions, answer } => {
				let BuildAssets::Browser(browser) = &snapshot.metadata.assets else {
					return Handled::Response(finalize_status(
						StatusCode::INTERNAL_SERVER_ERROR,
						Some(client_build_id),
					));
				};
				self.respond_page(PageRespondInput {
					session: &session,
					browser,
					middleware,
					positions,
					not_found_node: None,
					search_entries: &search_entries,
					answer,
				})
				.await
			}
		})
	}

	async fn respond_api_endpoint<RequestBody>(
		&self,
		request: ApiEndpointRespondInput<'_, '_, State, RequestBody>,
	) -> Response<VormaBody>
	where
		RequestBody: http_body::Body + Send + 'static,
		RequestBody::Data: Send,
		RequestBody::Error: Into<Box<dyn StdError + Send + Sync>>,
	{
		let session = request.session;
		let client_build_id = session.client_build_id();
		let contract_version = session.contract_version_header();
		let contribution = match request.middleware {
			PhaseResult::Completed { contribution, .. } => contribution,
			PhaseResult::Redirect {
				contribution,
				redirection,
			} => return session.finalize_redirect(redirection, &contribution),
			PhaseResult::Failed {
				contribution,
				failed,
				..
			} => {
				return finalize_api_endpoint_or_report(
					finalize_api_endpoint_failure(
						failed.status,
						failed.public_error.as_ref(),
						&contribution,
						client_build_id,
						contract_version,
					),
					client_build_id,
					contract_version,
				);
			}
		};
		let node: &ApiEndpointNode<State> = request.node;
		let body_limit = node
			.declaration
			.max_request_body_size
			.unwrap_or(self.max_request_body_size);
		let label = HandlerLabel::ApiEndpoint(node.declaration.pattern);
		let headers = &session.facts.request_parts.headers;
		let has_unknown_search_param = node.declaration.reject_unknown_search_params
			&& request.search_entries.iter().any(|(key, _)| {
				if is_transport_param(key) {
					return false;
				}
				match &node.input {
					ApiEndpointInputPlan::Search(shape) => !shape.owns_query_key(key),
					ApiEndpointInputPlan::None => true,
					ApiEndpointInputPlan::Json | ApiEndpointInputPlan::FormData(_) => false,
				}
			});
		let source = if has_unknown_search_param {
			Err(InputError::Invalid)
		} else {
			match &node.input {
				ApiEndpointInputPlan::None => Ok(ApiEndpointInputSource::None),
				ApiEndpointInputPlan::Search(shape) => QueryIndex::new(request.search_entries)
					.parse_search_for_decode(shape)
					.map(|parsed| ApiEndpointInputSource::Search {
						value: parsed.value,
						raw_json: parsed.raw_json,
					})
					.map_err(|_| InputError::Invalid),
				ApiEndpointInputPlan::Json => {
					let mut content_types = headers.get_all(CONTENT_TYPE).iter();
					match (content_types.next(), content_types.next()) {
						(Some(content_type), None) if is_json_content_type(content_type) => {
							match Limited::new(request.body, body_limit).collect().await {
								Ok(collected) => {
									Ok(ApiEndpointInputSource::Json(collected.to_bytes()))
								}
								Err(error) => Err(InputError::BodyRead(error)),
							}
						}
						// Several values are not one media type, as for a form.
						(Some(_), Some(_)) => Err(InputError::Invalid),
						(Some(_), None) | (None, _) => Err(InputError::UnsupportedMediaType),
					}
				}
				// A form is read while it is decoded, so uploaded files stream to
				// temporary files instead of memory.
				ApiEndpointInputPlan::FormData(limits) => {
					match FormContentType::from_headers(headers) {
						Ok(media_type) => Ok(ApiEndpointInputSource::FormData {
							media_type,
							config: limits.to_decode_config(body_limit),
							body: request
								.body
								.into_data_stream()
								.map_ok(|mut data| data.copy_to_bytes(data.remaining()))
								.map_err(Into::into)
								.boxed(),
						}),
						Err(FormContentTypeError::Invalid) => Err(InputError::Invalid),
						Err(FormContentTypeError::Unsupported) => {
							Err(InputError::UnsupportedMediaType)
						}
					}
				}
			}
		};
		let invocation = match source {
			Ok(source) => self.spawn_invocation(
				session,
				&*node.declaration.invoke_handler_fn,
				request.decoded_match,
				source,
				label,
			),
			Err(error) => PhaseInvocation {
				future: future::ready(input_failure_outcome(&label, error)).boxed(),
				label,
			},
		};
		let response = match run_phase(vec![((), Some(invocation))], contribution).await {
			PhaseResult::Completed {
				contribution,
				positions,
			} => {
				let committed = positions.into_iter().next();
				match committed {
					Some(Committed::NotModified { .. }) => {
						finalize_not_modified(&contribution, client_build_id, contract_version)
					}
					Some(Committed::Completed { output, .. }) => finalize_api_endpoint_success(
						output.as_deref(),
						&contribution,
						client_build_id,
						contract_version,
					),
					Some(Committed::NoHandler { .. }) | None => finalize_api_endpoint_success(
						None,
						&contribution,
						client_build_id,
						contract_version,
					),
				}
			}
			PhaseResult::Redirect {
				contribution,
				redirection,
			} => return session.finalize_redirect(redirection, &contribution),
			PhaseResult::Failed {
				contribution,
				failed,
				..
			} => finalize_api_endpoint_failure(
				failed.status,
				failed.public_error.as_ref(),
				&contribution,
				client_build_id,
				contract_version,
			),
		};
		finalize_api_endpoint_or_report(response, client_build_id, contract_version)
	}

	async fn handle_not_found<RequestBody>(
		&self,
		request: Request<RequestBody>,
	) -> Response<VormaBody> {
		let is_head = request.method() == Method::HEAD;
		let response = self.handle_not_found_inner(request).await;
		if is_head {
			strip_head_body(response)
		} else {
			response
		}
	}

	async fn run_request_middleware<'plan>(
		&self,
		plan: &'plan Arc<ServingPlan<State>>,
		parts: http::request::Parts,
		kind: RequestKind,
		method: &Method,
		path: &str,
	) -> (RequestSession<'plan, State>, PhaseResult<()>) {
		let snapshot = &plan.snapshot;
		let client_build_id = &snapshot.metadata.client_build_id;
		let accepts_client_redirect = parts.headers.contains_key(ACCEPTS_CLIENT_REDIRECT_HEADER);
		let target_resolver: Arc<dyn ResolveTarget> = plan.clone();
		let facts = Arc::new(RequestFacts {
			target_resolver,
			request_parts: Arc::new(parts),
			middleware_extensions: Arc::new(http::Extensions::new()),
			latest_known_client_build_id: client_build_id.as_str().to_owned(),
			static_public_assets: Arc::clone(&snapshot.metadata.static_public_asset_urls),
			kind,
		});
		let selected = plan.select_middleware(method, path);
		let mut session = RequestSession {
			plan,
			facts,
			task_ctx: self.tasks.task_ctx(),
			accepts_client_redirect,
		};
		let middleware = selected
			.into_iter()
			.map(|node| {
				let invocation = self.spawn_invocation(
					&session,
					&*node.declaration.invoke_handler_fn,
					DecodedMatch::default(),
					(),
					HandlerLabel::TaskMiddleware(Arc::clone(&node.pattern)),
				);
				((), Some(invocation))
			})
			.collect();
		let mut middleware = run_phase(middleware, Contribution::default()).await;
		if let PhaseResult::Completed {
			ref mut contribution,
			..
		} = middleware
			&& !contribution.extension_inserters.is_empty()
		{
			let inserters = std::mem::take(&mut contribution.extension_inserters);
			let mut extensions = http::Extensions::new();
			inserters.apply_to(&mut extensions);
			Arc::make_mut(&mut session.facts).middleware_extensions = Arc::new(extensions);
		}
		(session, middleware)
	}

	fn reject_disabled_preload(&self, entries: &[(String, String)]) -> Option<Response<VormaBody>> {
		if self.asset_preloading
			|| !entries
				.iter()
				.any(|(key, _)| key == ASSET_PRELOAD_QUERY_KEY)
		{
			return None;
		}
		// This server policy can change without changing the browser build ID.
		Some(finalize_status(StatusCode::NOT_FOUND, None))
	}

	async fn handle_not_found_inner<RequestBody>(
		&self,
		mut request: Request<RequestBody>,
	) -> Response<VormaBody> {
		let cached_snapshot = request.extensions_mut().remove::<RequestBuildSnapshot>();
		let Some(plan) = self.read_plan(cached_snapshot).await else {
			return finalize_status(StatusCode::INTERNAL_SERVER_ERROR, None);
		};
		let (mut parts, _body) = request.into_parts();
		let snapshot: &BuildSnapshot = &plan.snapshot;
		let client_build_id = &snapshot.metadata.client_build_id;
		let Some(not_found_node) = &plan.not_found_view else {
			return finalize_status(StatusCode::NOT_FOUND, Some(client_build_id));
		};
		if !matches!(parts.method, Method::GET | Method::HEAD) {
			return finalize_status(StatusCode::NOT_FOUND, Some(client_build_id));
		}
		let mut search_entries = read_search_entries(&parts.uri);
		if let Some(response) = self.reject_disabled_preload(&search_entries) {
			return response;
		}
		let Ok(path) = canonicalize_request_path(parts.uri.path()) else {
			return finalize_status(StatusCode::NOT_FOUND, Some(client_build_id));
		};
		let (mode, answer) =
			match prepare_page_request(&mut parts, &mut search_entries, client_build_id) {
				Ok(prepared) => prepared,
				Err(response) => return response,
			};
		let root_node = plan.find_exact_view_node("/");
		let mut pattern_matches = Vec::with_capacity(if root_node.is_some() { 2 } else { 1 });
		if let Some(root) = root_node {
			pattern_matches.push(PatternMatch {
				pattern: root.pattern.to_owned(),
				decoded_match: DecodedMatch::default(),
			});
		}
		pattern_matches.push(PatternMatch {
			pattern: NOT_FOUND_VIEW_PATTERN.to_owned(),
			decoded_match: DecodedMatch::default(),
		});
		let kind = RequestKind::Page {
			matched: MatchedPage {
				pattern_matches: pattern_matches.into(),
			},
			document_rules: Arc::clone(&self.document_rules),
			csp_sources: Arc::clone(&snapshot.page_csp_sources),
			mode,
		};
		let (session, middleware) = self
			.run_request_middleware(&plan, parts, kind, &Method::GET, &path)
			.await;
		let BuildAssets::Browser(browser) = &snapshot.metadata.assets else {
			return finalize_status(StatusCode::INTERNAL_SERVER_ERROR, Some(client_build_id));
		};
		self.respond_page(PageRespondInput {
			session: &session,
			browser,
			middleware,
			positions: root_node
				.into_iter()
				.map(|node| ViewPosition {
					node,
					decoded_match: DecodedMatch::default(),
				})
				.collect(),
			not_found_node: Some(not_found_node),
			search_entries: &search_entries,
			answer,
		})
		.await
	}

	async fn respond_page(
		&self,
		request: PageRespondInput<'_, '_, '_, State>,
	) -> Response<VormaBody> {
		let session = request.session;
		let PageAnswer::Render(page_response) = request.answer else {
			return self.respond_asset_preload(request);
		};
		let contribution = match self.extract_page_middleware_contribution(
			session,
			request.browser,
			request.middleware,
			page_response,
		) {
			Ok(contribution) => contribution,
			Err(response) => return response,
		};
		let first_unknown_reject_index =
			unknown_search_rejection(&request.positions, request.search_entries);
		// Each loader's search is parsed once from one index of the query: its
		// decoder reads it here and the payload carries it to the browser.
		let query = QueryIndex::new(request.search_entries);
		let searches: Vec<Option<Result<ParsedSearch, ()>>> = request
			.positions
			.iter()
			.map(|position| {
				let search = position.node.kind.server_loader()?.search.as_ref()?;
				Some(query.parse_search_for_decode(search).map_err(|_| ()))
			})
			.collect();
		let count = request.positions.len() + usize::from(request.not_found_node.is_some());
		let mut phase = Vec::with_capacity(count);
		let mut slots = Vec::with_capacity(count);
		for (index, position) in request.positions.iter().enumerate() {
			let search = searches[index].as_ref();
			slots.push(build_view_render_slot(
				position.node,
				&position.decoded_match,
				search
					.and_then(|search_result| search_result.as_ref().ok())
					.map(|parsed| &parsed.value),
			));
			if first_unknown_reject_index == Some(index) {
				phase.push((
					index,
					Some(PhaseInvocation {
						future: future::ready(invalid_input_outcome()).boxed(),
						label: HandlerLabel::ServerViewLoader(position.node.pattern),
					}),
				));
				break;
			}
			phase.push((
				index,
				self.spawn_server_view_loader(
					session,
					position.node,
					&position.decoded_match,
					search,
				),
			));
		}
		let empty_match = DecodedMatch::default();
		if let Some(node) = request.not_found_node
			&& first_unknown_reject_index.is_none()
		{
			let index = slots.len();
			slots.push(RenderRouteSlot {
				pattern: NOT_FOUND_VIEW_PATTERN,
				packs: &[],
				decoded_match: &empty_match,
				guaranteed_prefix_length: 0,
				search_shape: None,
				search_input: None,
				client_only_search_shape: None,
				client_view_module: node.client_view_module(),
				transition_mode: TransitionMode::Blocking,
				has_server_loader: node.server_loader().is_some(),
			});
			let invocation = node.server_loader().map(|server_loader| {
				let label = HandlerLabel::ServerViewLoader(NOT_FOUND_VIEW_PATTERN);
				self.spawn_invocation(
					session,
					&*server_loader.invoke_handler_fn,
					DecodedMatch::default(),
					(),
					label,
				)
			});
			phase.push((index, invocation));
		}
		self.run_view_phase_and_render(RunViewPhaseInput {
			session,
			browser: request.browser,
			phase,
			slots: &slots,
			contribution,
			page_response,
			completed_status_override: request.not_found_node.map(|_| StatusCode::NOT_FOUND),
		})
		.await
	}

	fn respond_asset_preload(
		&self,
		request: PageRespondInput<'_, '_, '_, State>,
	) -> Response<VormaBody> {
		let session = request.session;
		let browser = request.browser;
		let client_build_id = &session.plan.snapshot.metadata.client_build_id;
		let (contribution, allowed) = match request.middleware {
			PhaseResult::Redirect {
				contribution,
				redirection,
			} => return session.finalize_redirect(redirection, &contribution),
			PhaseResult::Failed { contribution, .. } => (contribution, false),
			PhaseResult::Completed {
				mut contribution, ..
			} => {
				if unknown_search_rejection(&request.positions, request.search_entries).is_some() {
					contribution.status = Some(StatusCode::BAD_REQUEST);
					(contribution, false)
				} else {
					if request.not_found_node.is_some() {
						contribution.status = Some(StatusCode::NOT_FOUND);
					}
					(contribution, true)
				}
			}
		};
		let views = request
			.positions
			.iter()
			.filter_map(|position| position.node.kind.client_view_module())
			.chain(
				request
					.not_found_node
					.and_then(|node| node.client_view_module()),
			);
		let assets = prepare_preload_assets(
			&browser.client_entry,
			allowed.then_some(views).into_iter().flatten(),
		);
		let payload = AssetPreloadPayload {
			modules: assets.module_urls,
			css_bundles: assets.css_bundle_urls,
		};
		let response = serde_json::to_string(&payload)
			.map_err(crate::finalize::FinalizeError::Serialization)
			.and_then(|json| {
				finalize_json(
					json,
					&contribution,
					client_build_id,
					session.contract_version_header(),
				)
			});
		finalize_or_report(response, client_build_id)
	}

	fn extract_page_middleware_contribution(
		&self,
		session: &RequestSession<'_, State>,
		browser: &BrowserBuildAssets,
		middleware: PhaseResult<()>,
		page_response: PageResponse,
	) -> Result<Contribution, Response<VormaBody>> {
		match middleware {
			PhaseResult::Completed { contribution, .. } => Ok(contribution),
			PhaseResult::Redirect {
				contribution,
				redirection,
			} => Err(session.finalize_redirect(redirection, &contribution)),
			// A rejected page request renders the application boundary: the
			// first position fails with the rejection, and no position renders,
			// so no position's search is read.
			PhaseResult::Failed {
				contribution,
				failed,
				..
			} => Err(self.render_page_response(RenderPageInput {
				session,
				browser,
				slots: &[],
				committed: Vec::new(),
				failed_position: Some(FailedPosition { index: 0, ..failed }),
				contribution,
				page_response,
				complete_match: false,
			})),
		}
	}

	fn spawn_server_view_loader(
		&self,
		session: &RequestSession<'_, State>,
		node: &ViewNode<State>,
		decoded_match: &DecodedMatch,
		search: Option<&Result<ParsedSearch, ()>>,
	) -> Option<PhaseInvocation> {
		let server_loader = node.kind.server_loader()?;
		let label = HandlerLabel::ServerViewLoader(server_loader.pattern);
		let invocation = match search {
			Some(Err(())) => PhaseInvocation {
				future: future::ready(invalid_input_outcome()).boxed(),
				label,
			},
			search => {
				let input = match search {
					Some(Ok(parsed)) => parsed.clone(),
					_ => ParsedSearch {
						value: Value::Null,
						raw_json: None,
					},
				};
				self.spawn_invocation(
					session,
					&*server_loader.server.invoke_handler_fn,
					decoded_match.clone(),
					input,
					label,
				)
			}
		};
		Some(invocation)
	}

	async fn run_view_phase_and_render(
		&self,
		input: RunViewPhaseInput<'_, '_, '_, State>,
	) -> Response<VormaBody> {
		let RunViewPhaseInput {
			session,
			browser,
			phase,
			slots,
			contribution,
			page_response,
			completed_status_override,
		} = input;
		let (committed, failed_position, contribution) = match run_phase(phase, contribution).await
		{
			PhaseResult::Redirect {
				contribution,
				redirection,
			} => return session.finalize_redirect(redirection, &contribution),
			PhaseResult::Completed {
				mut contribution,
				positions,
			} => {
				if let Some(status) = completed_status_override {
					contribution.status = Some(status);
				}
				(positions, None, contribution)
			}
			PhaseResult::Failed {
				contribution,
				before,
				failed,
				..
			} => (before, Some(failed), contribution),
		};
		let complete_match = failed_position.is_none() && completed_status_override.is_none();
		self.render_page_response(RenderPageInput {
			session,
			browser,
			slots,
			committed,
			failed_position,
			contribution,
			page_response,
			complete_match,
		})
	}

	fn render_page_response(
		&self,
		input: RenderPageInput<'_, '_, '_, State>,
	) -> Response<VormaBody> {
		let session = input.session;
		let browser = input.browser;
		let metadata = &session.plan.snapshot.metadata;
		let client_build_id = &metadata.client_build_id;
		let contract_version = session.contract_version_header();
		let entry = &browser.client_entry;
		let mut routes = Vec::with_capacity(input.committed.len());
		let mut views = Vec::with_capacity(input.committed.len());
		let mut immediate_packs = Vec::new();
		for committed in &input.committed {
			let (index, output) = match committed {
				Committed::Completed {
					position_key,
					output,
				} => (*position_key, output.as_deref()),
				Committed::NotModified { position_key } | Committed::NoHandler { position_key } => {
					(*position_key, None)
				}
			};
			let slot = &input.slots[index];
			// A committed layout owns its packs even when its child fails.
			immediate_packs.extend(
				slot.packs
					.iter()
					.map(|pack| to_immediate_pack_wire(browser, slot.pattern, pack)),
			);
			if let Some(module) = slot.client_view_module {
				views.push(module);
			}
			routes.push(RouteRecordWire {
				error_view: browser
					.error_views
					.get(slot.pattern)
					.map(|module| vorma_contract::wire::ErrorViewWire::new(slot.pattern, module)),
				css_bundles: slot
					.client_view_module
					.map_or(&[], |module| module.css_bundle_urls.as_slice()),
				pattern: slot.pattern,
				params: OrderedObject(
					slot.decoded_match
						.params
						.iter()
						.map(|(name, value)| (name.as_str(), value.as_str()))
						.collect(),
				),
				splat_values: &slot.decoded_match.splat_values,
				search_shape: slot.search_shape,
				search_input: slot.search_input,
				client_only_search_shape: slot.client_only_search_shape,
				import_url: slot
					.client_view_module
					.map(|module| module.import_url.as_str()),
				transition_mode: slot.transition_mode,
				has_server_loader: (slot.transition_mode == TransitionMode::Immediate)
					.then_some(slot.has_server_loader),
				server_output: output,
			});
		}
		// Keep pack selection deterministic across nested shells.
		immediate_packs.sort_unstable_by_key(|pack| pack.id);
		// Middleware failures have no route slots and use the application fallback.
		let error_view = input
			.failed_position
			.as_ref()
			.and_then(|error| input.slots.get(error.index))
			.and_then(|slot| {
				let module = browser.error_views.get(slot.pattern)?;
				views.push(module);
				Some(vorma_contract::wire::ErrorViewWire::new(
					slot.pattern,
					module,
				))
			});
		let failure = input.failed_position.as_ref().map(|error| PageFailureWire {
			error_view,
			index: error.index,
			failure: FailureWire {
				status: error.status.as_u16(),
				public_error: error.public_error.as_ref(),
			},
		});
		let guaranteed_prefix_length = input
			.slots
			.last()
			.filter(|_| input.complete_match)
			.and_then(|slot| std::num::NonZeroUsize::new(slot.guaranteed_prefix_length));
		let page = PageWire {
			routes,
			guaranteed_prefix_length,
			failure,
		};
		let contribution = &input.contribution;
		let document = &contribution.document;
		let head = self.document_rules.deduplicate(document.head_changes());
		let view_deps = views.iter().flat_map(|view| &view.dep_urls);
		let response = match input.page_response {
			PageResponse::NavPayload => {
				let mut seen: HashSet<_> = entry.dep_urls.iter().collect();
				let deps: Vec<_> = view_deps.filter(|url| seen.insert(*url)).cloned().collect();
				let payload = NavPayload {
					page,
					head: to_head_wire(&head),
					document_attrs: to_document_attrs_wire(document),
					deps: &deps,
					immediate_packs,
				};
				serde_json::to_string(&payload)
					.map_err(crate::finalize::FinalizeError::Serialization)
					.and_then(|json| {
						finalize_json(json, contribution, client_build_id, contract_version)
					})
			}
			PageResponse::Document => {
				let mut seen_preload_urls = HashSet::new();
				let module_preload_urls: Vec<&str> = std::iter::once(entry.import_url.as_str())
					.chain(views.iter().map(|view| view.import_url.as_str()))
					.chain(entry.dep_urls.iter().chain(view_deps).map(String::as_str))
					.chain(immediate_packs.iter().flat_map(|pack| {
						std::iter::once(pack.import_url)
							.chain(pack.dep_urls.iter().map(String::as_str))
					}))
					.filter(|url| seen_preload_urls.insert(*url))
					.collect();
				let destination = canonicalize_destination(
					session
						.facts
						.request_parts
						.uri
						.path_and_query()
						.map(PathAndQuery::as_str)
						.unwrap_or("/"),
				);
				let payload = BootstrapPayload {
					page,
					client_build_id: client_build_id.as_str(),
					contract_version: metadata.declarations_hash.as_str(),
					destination,
					document_attrs: to_document_attrs_wire(document),
					is_dev: browser.runtime_mode == RuntimeMode::Dev,
					immediate_packs,
				};
				serde_json::to_string(&payload)
					.map_err(crate::finalize::FinalizeError::Serialization)
					.and_then(|payload_json| {
						let html = render_document(DocumentInput {
							theme: session.plan.snapshot.theme.as_deref(),
							html_attrs: &document.html_attrs,
							head_attrs: &document.head_attrs,
							body_attrs: &document.body_attrs,
							head: &head,
							critical_css: &browser.critical_css,
							dev_head_html: browser.dev_head_html.as_deref(),
							dev_body_html: browser.dev_body_html.as_deref(),
							entry_css: &entry.css_bundle_urls,
							routes: &payload.page.routes,
							error_css: payload
								.page
								.failure
								.as_ref()
								.and_then(|failure| failure.error_view.as_ref())
								.map_or(&[], |view| view.css_bundles),
							module_preload_urls,
							entry_import_url: &entry.import_url,
							payload_json: &payload_json,
						});
						finalize_html(HtmlFinalization {
							html,
							contribution,
							client_build_id,
							contract_version,
							default_csp: &self.default_csp,
							snapshot: &session.plan.snapshot,
							head: &head,
						})
					})
			}
		};
		finalize_or_report(response, client_build_id)
	}
}

fn read_search_entries(uri: &Uri) -> Vec<(String, String)> {
	form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
		.into_owned()
		.collect()
}

/// Validates the page request mode, checks build skew, and strips Vorma
/// transport query parameters from `search_entries` and `parts.uri`.
fn prepare_page_request(
	parts: &mut http::request::Parts,
	search_entries: &mut Vec<(String, String)>,
	client_build_id: &ClientBuildId,
) -> Result<(PageRequestMode, PageAnswer), Response<VormaBody>> {
	let Ok(mode) = read_page_request_mode(search_entries) else {
		return Err(finalize_status(
			StatusCode::BAD_REQUEST,
			Some(client_build_id),
		));
	};
	let (answer, requested_build) = match &mode {
		PageRequestMode::Render(PageRenderMode::Document) => {
			(PageAnswer::Render(PageResponse::Document), None)
		}
		PageRequestMode::Render(PageRenderMode::NavPayload(build)) => {
			(PageAnswer::Render(PageResponse::NavPayload), Some(build))
		}
		PageRequestMode::AssetPreload(build) => (PageAnswer::AssetPreload, Some(build)),
	};
	// A navigation payload or an asset preload list is only served to the
	// build that can use its module URLs.
	if let Some(RequestedBuild::Named(id)) = requested_build
		&& id != client_build_id.as_str()
	{
		return Err(finalize_build_skew(client_build_id));
	}
	if requested_build.is_some() {
		search_entries.retain(|(key, _)| !is_transport_param(key));
		parts.uri = without_transport_params(&parts.uri);
	}
	Ok((mode, answer))
}

/// What a page request asks for, from its transport query parameters: without
/// one, the document; with `vorma-json`, the navigation payload; with
/// `vorma-assets`, the asset preload list. The parameter's value names the
/// build, or no build with `_`. Several values, of one key or of both keys,
/// or an empty value are an error.
fn read_page_request_mode(entries: &[(String, String)]) -> Result<PageRequestMode, ()> {
	let mut transport = entries.iter().filter(|(key, _)| is_transport_param(key));
	let Some((key, value)) = transport.next() else {
		return Ok(PageRequestMode::Render(PageRenderMode::Document));
	};
	if transport.next().is_some() || value.is_empty() {
		return Err(());
	}
	let build = if value == UNNAMED_BUILD_QUERY_VALUE {
		RequestedBuild::Unnamed
	} else {
		RequestedBuild::Named(value.clone())
	};
	match key.as_str() {
		VIEW_PAYLOAD_QUERY_KEY => Ok(PageRequestMode::Render(PageRenderMode::NavPayload(build))),
		ASSET_PRELOAD_QUERY_KEY => Ok(PageRequestMode::AssetPreload(build)),
		_ => unreachable!("the filter keeps only transport keys"),
	}
}

/// The build that an endpoint request names in `x-vorma-client-build-id`.
/// Several values, an empty value, or a value that is not visible ASCII are
/// an error.
fn read_requested_client_build_id(headers: &HeaderMap) -> Result<Option<String>, ()> {
	let mut values = headers.get_all(CLIENT_BUILD_ID_HEADER).iter();
	match (values.next(), values.next()) {
		(None, _) => Ok(None),
		(Some(_), Some(_)) => Err(()),
		(Some(value), None) => match value.to_str() {
			Ok(id) if crate::build_output::is_visible_ascii(id) => Ok(Some(id.to_owned())),
			_ => Err(()),
		},
	}
}

/// Whether a query key belongs to Vorma's transport (`vorma-json` or
/// `vorma-assets`).
fn is_transport_param(key: &str) -> bool {
	TRANSPORT_QUERY_KEYS.contains(&key)
}

/// The URI without Vorma's transport parameters, with the rest of the query kept
/// as it arrived.
fn without_transport_params(uri: &Uri) -> Uri {
	let Some(query) = uri.query() else {
		return uri.clone();
	};
	let kept: Vec<&str> = query
		.split('&')
		.filter(|pair| {
			let key = form_urlencoded::parse(pair.as_bytes()).next();
			!key.is_some_and(|(key, _)| is_transport_param(&key))
		})
		.collect();
	let path = uri.path();
	let path_and_query = if kept.is_empty() {
		path.to_owned()
	} else {
		format!("{path}?{}", kept.join("&"))
	};
	let mut uri_parts = uri.clone().into_parts();
	uri_parts.path_and_query = Some(
		path_and_query
			.parse::<PathAndQuery>()
			.expect("a path and a subset of its query are a valid path and query"),
	);
	Uri::from_parts(uri_parts).expect("replacing the path and query of a valid URI keeps it valid")
}

struct ApiEndpointRespondInput<'session, 'plan, State, RequestBody> {
	session: &'session RequestSession<'plan, State>,
	middleware: PhaseResult<()>,
	node: &'plan ApiEndpointNode<State>,
	decoded_match: DecodedMatch,
	search_entries: &'session [(String, String)],
	body: RequestBody,
}

fn build_view_render_slot<'a, State>(
	node: &'a ViewNode<State>,
	decoded_match: &'a DecodedMatch,
	search_input: Option<&'a Value>,
) -> RenderRouteSlot<'a> {
	let client_view_module = node.kind.client_view_module();
	RenderRouteSlot {
		packs: &node.packs,
		pattern: node.pattern,
		decoded_match,
		guaranteed_prefix_length: node.guaranteed_prefix_length,
		search_shape: node
			.kind
			.server_loader()
			.and_then(|server_loader| server_loader.search.as_ref()),
		search_input,
		client_only_search_shape: node.client_only_search.as_ref().map(|search| &search.shape),
		client_view_module,
		transition_mode: node.transition_mode,
		has_server_loader: node.kind.server_loader().is_some(),
	}
}

/// Every page request checks ownership against the entire matched chain.
/// The dedicated not-found view owns no search keys.
fn unknown_search_rejection<State>(
	positions: &[ViewPosition<'_, State>],
	entries: &[(String, String)],
) -> Option<usize> {
	let first_strict = positions
		.iter()
		.position(|position| position.node.reject_unknown_search_params)?;
	let leaf = positions.last()?.node;
	entries
		.iter()
		.any(|(key, _)| {
			!leaf.search_owners.iter().any(|owner| {
				owner
					.search
					.as_ref()
					.is_some_and(|shape| shape.owns_query_key(key))
			}) && !leaf
				.client_only_search_owners
				.iter()
				.any(|owner| owner.shape.owns_query_key(key))
		})
		.then_some(first_strict)
}

struct PageRespondInput<'session, 'plan, 'entries, State> {
	session: &'session RequestSession<'plan, State>,
	browser: &'plan BrowserBuildAssets,
	middleware: PhaseResult<()>,
	positions: Vec<ViewPosition<'plan, State>>,
	not_found_node: Option<&'plan NotFoundViewNode<State>>,
	search_entries: &'entries [(String, String)],
	answer: PageAnswer,
}

struct RenderRouteSlot<'a> {
	packs: &'a [String],
	pattern: &'a str,
	decoded_match: &'a DecodedMatch,
	guaranteed_prefix_length: usize,
	search_shape: Option<&'a SearchShape>,
	search_input: Option<&'a Value>,
	client_only_search_shape: Option<&'a SearchShape>,
	client_view_module: Option<&'a ClientModule>,
	transition_mode: TransitionMode,
	has_server_loader: bool,
}

struct RunViewPhaseInput<'session, 'plan, 'request, State> {
	session: &'session RequestSession<'plan, State>,
	browser: &'plan BrowserBuildAssets,
	phase: Vec<(usize, Option<PhaseInvocation>)>,
	slots: &'request [RenderRouteSlot<'request>],
	contribution: Contribution,
	page_response: PageResponse,
	completed_status_override: Option<StatusCode>,
}

struct RenderPageInput<'session, 'plan, 'request, State> {
	session: &'session RequestSession<'plan, State>,
	browser: &'plan BrowserBuildAssets,
	slots: &'request [RenderRouteSlot<'request>],
	committed: Vec<Committed<usize>>,
	failed_position: Option<FailedPosition>,
	contribution: Contribution,
	page_response: PageResponse,
	complete_match: bool,
}

fn to_immediate_pack_wire<'a>(
	browser: &'a BrowserBuildAssets,
	shell_pattern: &'a str,
	id: &'a str,
) -> ImmediatePackWire<'a> {
	let assets = &browser.immediate_packs[id];
	ImmediatePackWire {
		id,
		shell_pattern,
		import_url: &assets.import_url,
		dep_urls: &assets.dep_urls,
		css_bundle_urls: &assets.css_bundle_urls,
	}
}

/// Serves each published static public asset and Vorma's browser modules,
/// and passes every other request on. Without it, or another server for the
/// build directory's `public` directory, every request for the application's
/// JavaScript gets a 404. A host that serves that directory through a CDN or
/// another file server does not install it.
///
/// The layer percent-decodes the request path after the build's URL path
/// prefix for static public assets, and it serves the published file with
/// that decoded name. A path that cannot be decoded, or that names no
/// published file, passes on to the inner service.
///
/// The layer evaluates `If-Match` and `If-None-Match` before byte ranges.
/// Published files have no entity tags, so only a single wildcard matches.
/// A failed `If-Match` returns 412 and a matching `If-None-Match` returns 304.
/// The layer ignores `Range` on `HEAD` requests (RFC 9110 section 14.2).
///
/// For a `GET` with no failed preconditions, the layer applies these rules.
///
/// - A `Range` header with one satisfiable range gets `206` with
///   `Content-Range`, and the layer streams only the selected bytes. A
///   `bytes` header that selects no byte of a non-empty file, a `bytes`
///   header that is not a list of byte ranges, and a request with several
///   `Range` header lines get `416` with `Content-Range: bytes */<length>`.
///   An empty file ignores a list of byte ranges.
/// - A `Range` header with several satisfiable ranges gets `200` with the
///   whole file, which RFC 9110 permits. The layer never answers with
///   `multipart/byteranges`.
/// - The layer ignores a `Range` header with a range unit other than `bytes`
///   and answers `200` with the whole file, as RFC 9110 section 14.2 requires.
/// - A request with `If-Range` gets `200` with the whole file because the
///   file has no validator to compare.
///
/// The layer sets `Cache-Control` on every response. A `200` or `206` answer
/// carries `public, max-age=31536000, immutable` in both development and
/// production because published static asset filenames are content-hashed in
/// both modes. Responses with status 412 or 416 carry `no-store` because their
/// status depends on request headers outside the cache key.
///
/// In development, the layer reads the build's metadata for each `GET` or `HEAD`
/// request that it receives and passes that snapshot on request extensions to
/// [`AppService`] so that `metadata.json` is not read twice on the same request.
/// When the metadata cannot be read, the layer passes the request on.
#[derive(Clone)]
pub struct StaticPublicAssetsLayer {
	build: Arc<BuildOutput>,
}

impl StaticPublicAssetsLayer {
	pub(crate) fn new(build: Arc<BuildOutput>) -> Self {
		Self { build }
	}
}

impl<Inner> Layer<Inner> for StaticPublicAssetsLayer {
	type Service = StaticPublicAssetsService<Inner>;

	fn layer(&self, inner: Inner) -> Self::Service {
		StaticPublicAssetsService {
			inner,
			build: Arc::clone(&self.build),
		}
	}
}

/// The service that [`StaticPublicAssetsLayer`] makes.
#[derive(Clone)]
pub struct StaticPublicAssetsService<Inner> {
	inner: Inner,
	build: Arc<BuildOutput>,
}

impl<Inner, RequestBody, ResponseBody> Service<Request<RequestBody>>
	for StaticPublicAssetsService<Inner>
where
	Inner:
		Service<Request<RequestBody>, Response = Response<ResponseBody>> + Clone + Send + 'static,
	Inner::Future: Send,
	RequestBody: Send + 'static,
{
	type Response = Response<Either<StaticPublicAssetBody, ResponseBody>>;
	type Error = Inner::Error;
	type Future = BoxFuture<'static, Result<Self::Response, Inner::Error>>;

	fn poll_ready(&mut self, ctx: &mut Context<'_>) -> Poll<Result<(), Inner::Error>> {
		self.inner.poll_ready(ctx)
	}

	fn call(&mut self, mut request: Request<RequestBody>) -> Self::Future {
		// The ready clone serves this request; a fresh clone waits for the next.
		let clone = self.inner.clone();
		let mut inner = std::mem::replace(&mut self.inner, clone);
		// Non-GET/HEAD requests never match static public assets; skip snapshot
		// reads and avoid cloning method, path, or headers.
		if !matches!(*request.method(), Method::GET | Method::HEAD) {
			return async move {
				inner
					.call(request)
					.await
					.map(|response| response.map(Either::Right))
			}
			.boxed();
		}
		let build = Arc::clone(&self.build);
		async move {
			let read = build.read_snapshot_then(None, |read| read).await;
			if let Ok(snapshot) = &read.result
				&& let Some(response) = serve_static_public_asset(
					&build,
					snapshot,
					request.method(),
					request.uri().path(),
					request.headers(),
				)
				.await
			{
				return Ok(response.map(Either::Left));
			}
			request
				.extensions_mut()
				.insert(RequestBuildSnapshot { build, read });
			inner
				.call(request)
				.await
				.map(|response| response.map(Either::Right))
		}
		.boxed()
	}
}

/// The published hashed file under `static_public_assets_serve_url_path_prefix`
/// that a request path names. `None` for any path outside the prefix, any path
/// that cannot be decoded, or any path that names no published file.
fn find_static_public_asset_file_name<'a>(
	snapshot: &'a BuildSnapshot,
	path: &str,
) -> Option<&'a str> {
	let browser = snapshot.metadata.browser()?;
	let encoded = path.strip_prefix(&browser.static_public_assets_serve_url_path_prefix)?;
	let file_name = decode_relative_asset_path(encoded)?;
	browser
		.static_public_asset_file_names
		.get(&file_name)
		.map(String::as_str)
}

fn decode_relative_asset_path(encoded: &str) -> Option<String> {
	encoded
		.split('/')
		.map(decode_path_segment)
		.collect::<Result<Vec<_>, _>>()
		.ok()
		.map(|segments| segments.join("/"))
}

/// A `GET` or `HEAD` request for a published file.
///
/// File responses support RFC 9110 byte ranges: `Accept-Ranges`, `206` for
/// one satisfiable range, and `416` for a range that selects nothing. See
/// [`decide_static_public_asset_answer`].
async fn serve_static_public_asset(
	build: &BuildOutput,
	snapshot: &BuildSnapshot,
	method: &Method,
	path: &str,
	headers: &HeaderMap,
) -> Option<Response<StaticPublicAssetBody>> {
	debug_assert!(matches!(*method, Method::GET | Method::HEAD));
	let file_name = find_static_public_asset_file_name(snapshot, path)?;
	let public_dir = build.public_dir()?;
	let answer = match answer_static_public_asset_request(public_dir, file_name, method, headers)
		.await
	{
		Ok(answer) => answer,
		Err(error) => {
			let file_path = public_dir.join(file_name);
			tracing::error!(path = %file_path.display(), error = &error as &(dyn StdError + 'static), "Vorma could not read a static public asset");
			return Some(create_status_response(
				method,
				StatusCode::INTERNAL_SERVER_ERROR,
			));
		}
	};
	let mut response = Response::new(answer.body);
	*response.status_mut() = answer.status;
	let headers = response.headers_mut();
	let cache_control = match answer.status {
		StatusCode::PRECONDITION_FAILED | StatusCode::RANGE_NOT_SATISFIABLE => {
			NO_STORE_CACHE_CONTROL
		}
		_ => IMMUTABLE_CACHE_CONTROL,
	};
	headers.insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
	headers.insert(ACCEPT_RANGES, HeaderValue::from_static(ACCEPT_RANGES_BYTES));
	headers.insert(
		X_CONTENT_TYPE_OPTIONS,
		HeaderValue::from_static(X_CONTENT_TYPE_OPTIONS_NOSNIFF),
	);
	if matches!(answer.status, StatusCode::OK | StatusCode::PARTIAL_CONTENT) {
		headers.insert(CONTENT_TYPE, read_content_type(file_name));
	}
	if let Some(content_range) = answer.content_range {
		headers.insert(CONTENT_RANGE, content_range);
	}
	Some(response)
}

/// The status, body, and range header of the answer to a request
/// for the file at `path`.
struct StaticPublicAssetResponseParts {
	status: StatusCode,
	body: StaticPublicAssetBody,
	content_range: Option<HeaderValue>,
}

/// Opens the file inside `public_dir` without following symbolic links and decides
/// the answer. The body of a `GET` answer streams only the selected bytes, and the
/// body of a `HEAD` answer reports their length without opening a stream.
async fn answer_static_public_asset_request(
	public_dir: &Path,
	file_name: &str,
	method: &Method,
	request_headers: &HeaderMap,
) -> std::io::Result<StaticPublicAssetResponseParts> {
	let owned_dir = public_dir.to_path_buf();
	let owned_name = file_name.to_owned();
	let std_file = tokio::task::spawn_blocking(move || -> std::io::Result<std::fs::File> {
		let dir = primitives_rs::fs::Dir::open(&owned_dir)?;
		let rel = primitives_rs::fs::RelativePath::new(&owned_name)
			.map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
		dir.open_file(&rel)
	})
	.await
	.map_err(|err| std::io::Error::other(err.to_string()))??;
	let file = tokio::fs::File::from_std(std_file);
	let metadata = file.metadata().await?;
	if !metadata.is_file() {
		return Err(std::io::Error::new(
			std::io::ErrorKind::InvalidData,
			"static public asset must be a regular file",
		));
	}
	let length = metadata.len();
	let empty = FileRange {
		start: 0,
		length: 0,
	};
	let (status, selected, content_range) =
		match decide_static_public_asset_answer(method, request_headers, length) {
			StaticPublicAssetAnswer::NotModified => (StatusCode::NOT_MODIFIED, empty, None),
			StaticPublicAssetAnswer::PreconditionFailed => {
				(StatusCode::PRECONDITION_FAILED, empty, None)
			}
			StaticPublicAssetAnswer::Whole => {
				(StatusCode::OK, FileRange { start: 0, length }, None)
			}
			StaticPublicAssetAnswer::Partial(range) => (
				StatusCode::PARTIAL_CONTENT,
				FileRange {
					start: range.start(),
					length: range.length().get(),
				},
				Some(range.content_range()),
			),
			StaticPublicAssetAnswer::RangeNotSatisfiable => (
				StatusCode::RANGE_NOT_SATISFIABLE,
				empty,
				Some(unsatisfied_content_range(length)),
			),
		};
	let body = if method == Method::HEAD || selected.length == 0 {
		StaticPublicAssetBody::from_length_only(selected.length)
	} else {
		StaticPublicAssetBody::from_file(file, selected).await?
	};
	Ok(StaticPublicAssetResponseParts {
		status,
		body,
		content_range,
	})
}

/// The status response that Vorma makes, with its body in memory for `GET`
/// or length-only for `HEAD`.
fn create_status_response(method: &Method, status: StatusCode) -> Response<StaticPublicAssetBody> {
	let text = status.canonical_reason().unwrap_or_default();
	let body = if method == Method::HEAD {
		StaticPublicAssetBody::from_length_only(text.len() as u64)
	} else {
		StaticPublicAssetBody::from_bytes(Bytes::from_static(text.as_bytes()))
	};
	let mut response = Response::new(body);
	*response.status_mut() = status;
	let headers = response.headers_mut();
	headers.insert(
		CACHE_CONTROL,
		HeaderValue::from_static(NO_STORE_CACHE_CONTROL),
	);
	headers.insert(CONTENT_TYPE, HeaderValue::from_static(TEXT_CONTENT_TYPE));
	headers.insert(
		X_CONTENT_TYPE_OPTIONS,
		HeaderValue::from_static(X_CONTENT_TYPE_OPTIONS_NOSNIFF),
	);
	response
}
