//! Vorma's Tower services for the host application, routes, and static public assets.

use std::collections::HashSet;
use std::convert::Infallible;
use std::error::Error as StdError;
use std::path::Path;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::{Buf, Bytes};
use futures_util::future::{self, BoxFuture, FutureExt, TryFutureExt};
use futures_util::{StreamExt, TryStreamExt};
use http::header::{
	ACCEPT_RANGES, CACHE_CONTROL, CONTENT_RANGE, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
};
use http::uri::PathAndQuery;
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt, Either, Empty, Limited};
use primitives_rs::__internal::contract::HTTP_HEADER_LAST_EVENT_ID;
use primitives_rs::async_work::memoized_tasks::{TaskRuntime, TaskScope};
use primitives_rs::http::cross_origin_protection::CrossOriginProtection;
use primitives_rs::http::range_requests::unsatisfied_content_range;
use serde_json::Value;
use tower_layer::Layer;
use tower_service::Service;
use vorma_contract::contract::{
	ACCEPT_RANGES_BYTES, ANY_MEDIA_RANGE, ASSET_PRELOAD_QUERY_KEY, DEV_CLIENT_SCRIPT_PATH,
	DEV_CRITICAL_CSS_PATH, DEV_OVERLAY_CSS_PATH, DEV_READINESS_PATH, HEADER_FLAG_VALUE,
	IMMUTABLE_CACHE_CONTROL, JSON_CONTENT_TYPE, JSON_MEDIA_TYPE, NO_STORE_CACHE_CONTROL,
	NOT_FOUND_VIEW_PATTERN, PROTOCOL_VERSION, TEXT_CONTENT_TYPE, TRANSPORT_QUERY_KEYS,
	TransitionMode, UNNAMED_BUILD_QUERY_VALUE, VIEW_PAYLOAD_QUERY_KEY,
	X_CONTENT_TYPE_OPTIONS_NOSNIFF,
};
use vorma_contract::wire::{
	AssetPreloadPayload, BootstrapPayload, FailureWire, ImmediatePackWire, NavPayload,
	OrderedObject, PageFailureWire, PageWire, RouteRecordWire,
};
use vorma_contract::{canonicalize_destination, canonicalize_request_path, decode_path_segment};

use crate::build_output::{
	BrowserBuildAssets, BuildAssets, BuildOutput, BuildRead, BuildSnapshot, ClientModule,
	RuntimeMode,
};
use crate::csp::DefaultCsp;
use crate::ctx::{
	MatchedApiEndpoint, MatchedPage, PageRenderMode, PageRequestMode, PatternMatch, RequestFacts,
	RequestKind, RequestedBuild,
};
use crate::declarations::{
	ApiEndpointInputSource, ApiEndpointInvocationInput, InputError, Invocation,
	input_failure_outcome,
};
use crate::document::DocumentRules;
use crate::execution::{
	Committed, FailedPosition, PhaseInvocation, PhaseResult, SearchKeys, StrictSearch,
	ViewPreparation, prepare_view_phase, run_phase,
};
use crate::finalize::{
	ACCEPTS_CLIENT_REDIRECT_HEADER, API_VERSION_HEADER, CLIENT_BUILD_ID_HEADER,
	CONTRACT_VERSION_HEADER, HtmlFinalization, PROTOCOL_VERSION_HEADER, PageContract,
	RUNTIME_VERSION_HEADER, RedirectForm, ResolvedRedirect, ResponseContract, VormaBody,
	finalize_api_endpoint_failure, finalize_api_endpoint_or_report, finalize_api_endpoint_success,
	finalize_build_skew, finalize_dev_client_script, finalize_dev_critical_css,
	finalize_dev_overlay_css, finalize_event_stream, finalize_html, finalize_json,
	finalize_not_modified, finalize_page_or_report, finalize_path_failure, finalize_readiness,
	finalize_redirect, finalize_status, is_json_content_type, reject_api_version,
	reject_build_only_api_call, strip_head_body,
};
use crate::http_cache;
use crate::outcome::{Contribution, HandlerLabel, RedirectKind, Redirection, ResolveTarget};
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

/// The Tower service that [`LoadedApp::service`](crate::LoadedApp::service)
/// returns after the host has mounted Vorma's routes.
///
/// In development, Vorma answers `GET` and `HEAD` requests to its exact
/// readiness path with no query string, Vorma version headers, client
/// build ID header, or live marker. The response identifies the build that Vorma can serve.
/// If Vorma cannot read or validate the latest build, the probe returns 500.
/// These probes bypass the host and all application routes.
/// Every other request goes to the host, including all production traffic.
/// The host must implement [`Clone`] and controls Tower backpressure for the
/// entire service. A probe replaces the ready host with a fresh clone so that
/// the original drops any reservation that the probe did not consume.
pub struct MountedApp<State, Host = AppService<State>> {
	host: Host,
	dev_readiness: Option<Arc<AppServiceInner<State>>>,
}

impl<State, Host: Clone> Clone for MountedApp<State, Host> {
	fn clone(&self) -> Self {
		Self {
			host: self.host.clone(),
			dev_readiness: self.dev_readiness.clone(),
		}
	}
}

impl<State: Send + Sync + 'static, Host> MountedApp<State, Host> {
	pub(crate) fn new(
		inner: AppServiceInner<State>,
		mount_fn: impl FnOnce(AppService<State>) -> Host,
	) -> Self {
		let routes = AppService::new(inner);
		let dev_readiness = routes
			.inner
			.build
			.is_dev()
			.then(|| Arc::clone(&routes.inner));
		Self {
			host: mount_fn(routes),
			dev_readiness,
		}
	}
}

impl<State, Host, RequestBody, HostBody> Service<Request<RequestBody>> for MountedApp<State, Host>
where
	State: Send + Sync + 'static,
	Host: Service<Request<RequestBody>, Response = Response<HostBody>> + Clone,
{
	type Response = Response<Either<VormaBody, HostBody>>;
	type Error = Host::Error;
	type Future = future::Either<
		BoxFuture<'static, Result<Self::Response, Self::Error>>,
		future::MapOk<Host::Future, fn(Response<HostBody>) -> Self::Response>,
	>;

	fn poll_ready(&mut self, ctx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		self.host.poll_ready(ctx)
	}

	fn call(&mut self, mut request: Request<RequestBody>) -> Self::Future {
		let readiness_path =
			request.uri().path() == DEV_READINESS_PATH && request.uri().query().is_none();
		if let Some(inner) = &self.dev_readiness
			&& readiness_path
			&& is_unversioned_get_or_head(request.method(), request.headers())
		{
			// No host call will consume the capacity reserved by poll_ready.
			self.host = self.host.clone();
			let inner = Arc::clone(inner);
			let is_head = request.method() == Method::HEAD;
			let cached = request.extensions_mut().remove::<RequestBuildSnapshot>();
			return future::Either::Left(
				async move {
					let mut response = inner.handle_readiness(cached).await;
					http_cache::vary_on_routing_headers(response.headers_mut());
					let response = if is_head {
						strip_head_body(response)
					} else {
						response
					};
					Ok(response.map(Either::Left))
				}
				.boxed(),
			);
		}
		let wrap: fn(Response<HostBody>) -> Self::Response =
			if self.dev_readiness.is_some() && readiness_path {
				|mut response| {
					http_cache::vary_on_routing_headers(response.headers_mut());
					response.map(Either::Right)
				}
			} else {
				|response| response.map(Either::Right)
			};
		future::Either::Right(self.host.call(request).map_ok(wrap))
	}
}

/// Vorma's routes as a Tower service. Mount them inside the function that
/// [`LoadedApp::service`](crate::LoadedApp::service) calls, for example as an
/// axum router's fallback service. An API-only app gets the routes directly
/// from [`LoadedApiApp::service`](crate::LoadedApiApp::service).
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
/// endpoints) runs in its own Tokio task. Access checks also run in isolated
/// tasks, including checks before Vorma reads a request body and checks on
/// an open projection. Handlers and policies cannot read a `tokio::task_local!`
/// value that the host sets around the service call.
/// A host that has per-request values puts them in the request's extensions,
/// which every handler reads from `request`.
///
/// A request that matches no Vorma pattern goes to the fallback, which
/// answers with an empty 404 unless [`AppService::set_fallback`] replaces it.
/// So does a request with a path that cannot be percent-decoded as UTF-8,
/// which matches no Vorma pattern. A request with a matched param or splat
/// value that cannot be decoded retains its winning route. Vorma returns
/// status 400 only after admission, origin, middleware and applicable access
/// checks have passed.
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
/// A generated API client supplies the Vorma protocol and endpoint versions.
/// The winning method and path must serve that exact declaration. A missing
/// or incompatible endpoint receives a marked 409 before Vorma task middleware,
/// dispatch or fallback, even when another route could accept the same input.
/// Every admitted reply echoes the selected contract. Host layers needing this
/// guarantee must run inside Vorma admission.
/// An endpoint call carrying only a client build ID as its version information
/// also receives the build-skew signal, even if the route moved or became a
/// page. Page reads name a build in the query string. Ordinary HTTP requests
/// without Vorma version or build headers use the primary implementation.
/// The live subscription marker always reserves the request for a subscription,
/// even when the version headers are missing.
/// Only endpoints with the standard request policy accept ordinary calls.
///
/// The rejection covers only the incoming request. A browser or intermediary
/// can transmit a mutation more than once even without a redirect. An earlier
/// transmission may have committed. If repeating a write would violate a
/// business invariant, enforce that invariant on the server and provide an
/// authorized way to recover the original outcome.
///
/// A page request with the query parameter `vorma-json` asks for a JSON
/// navigation payload. Typed requests pin the protocol, page contract, and
/// browser runtime. Vorma reports mismatches before dispatch or fallback,
/// even if the new build removed a route or replaced it with an endpoint.
/// Bundled clients supply their own runtime. On a request without version
/// headers the query value selects an exact build, or `_` accepts any build.
/// An empty value gets status 400.
///
/// By default, a page `GET` or `HEAD` with the reserved `vorma-assets` query
/// key receives a 404 whether or not a page matches. It bypasses task
/// middleware, build-skew checks, and the fallback. API calls keep their
/// endpoint version checks and dispatch even with this query key.
///
/// With [`AppBuilder::enable_asset_preloading`](crate::AppBuilder::enable_asset_preloading),
/// a page request with the query parameter `vorma-assets` instead asks for the
/// URLs of the page's view modules, their static dependencies, and their
/// stylesheets, which the browser client downloads ahead of a navigation
/// without running them. Its value names the build as for `vorma-json`. Vorma
/// runs task middleware, checks search inputs and enforces access policies without
/// running server or client loaders. Matching assets can include views that a
/// server loader would reject. The preload response contains no server data
/// from those views.
/// When enabled, a page request with both transport parameters gets status 400.
/// The service creates each request's task context from the task runtime
/// that the application supplied when it built the service.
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
	#[cfg(feature = "coherence")]
	pub(crate) coherence: Option<Arc<crate::coherence::CoherenceConfig<State>>>,
	pub(crate) live_version: HeaderValue,
	pub(crate) contract_version: HeaderValue,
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
	/// does. The fallback controls readiness for all requests. Vorma releases
	/// its reservation as soon as it claims a request, before reading the body
	/// or running any handlers.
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
/// as UTF-8 receive a plain 404 response. This service checks the same
/// version headers as [`AppService`] before it handles a fallback.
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
		// Keep the ready service for this request. Its clone waits for the next.
		let clone = self.fallback.clone();
		let mut fallback = std::mem::replace(&mut self.fallback, clone);
		let inner = Arc::clone(&self.inner);
		async move {
			let mut policy = inner.response_policy(&request);
			let (mut parts, body) = request.into_parts();
			let cached = parts.extensions.get::<RequestBuildSnapshot>().cloned();
			let response = if let Some(plan) = inner.read_plan(cached).await {
				let Some(handler) = inner.select_handler(&plan, &parts) else {
					drop(plan);
					return fallback.call(Request::from_parts(parts, body)).await.map(
						|mut response| {
							http_cache::vary(response.headers_mut());
							if matches!(policy.storage, Storage::Prohibited)
								|| http_cache::prohibits_storage(response.headers())
							{
								http_cache::prevent_storage(response.headers_mut());
							}
							response.map(Either::Right)
						},
					);
				};
				drop(fallback);
				parts.extensions.remove::<RequestBuildSnapshot>();
				match handler {
					RequestHandler::Immediate(response) => response,
					#[cfg(feature = "coherence")]
					RequestHandler::Subscription { live_path } => {
						policy.storage = Storage::Prohibited;
						inner
							.respond_subscription(&plan, parts, body, live_path)
							.await
					}
					RequestHandler::Route(route) => {
						if let ClassifiedRequest::ApiEndpoint { node, .. } = &route.classified {
							let declaration = &node.declaration;
							if declaration.request_policy.cache
								== crate::ResponseCachePolicy::NoStore
								|| (declaration.types.response_kind
									== crate::ApiEndpointResponseKind::EventStream
									&& parts.headers.contains_key(API_VERSION_HEADER))
							{
								policy.storage = Storage::Prohibited;
							}
						}
						inner.respond_route(&plan, parts, body, route).await
					}
				}
			} else {
				drop(fallback);
				finalize_status(StatusCode::INTERNAL_SERVER_ERROR, None)
			};
			Ok(policy.apply(response).map(Either::Left))
		}
		.boxed()
	}
}

/// The service releases the fallback's reservation before running any of these handlers.
enum RequestHandler<'plan, State> {
	Immediate(Response<VormaBody>),
	#[cfg(feature = "coherence")]
	Subscription {
		live_path: &'static str,
	},
	Route(MatchedRoute<'plan, State>),
}

struct MatchedRoute<'plan, State> {
	method: Method,
	path: String,
	classified: ClassifiedRequest<'plan, State>,
	transport: RequestTransport,
	search_entries: Vec<(String, String)>,
}

/// Request-wide rules also apply to early exits and in-layout 404 responses.
struct ResponsePolicy {
	head: bool,
	storage: Storage,
}

enum Storage {
	Application,
	Prohibited,
}

impl ResponsePolicy {
	fn apply(self, mut response: Response<VormaBody>) -> Response<VormaBody> {
		let status = response.status();
		let headers = response.headers_mut();
		http_cache::vary(headers);
		if matches!(self.storage, Storage::Prohibited)
			|| !(status.is_success() || status == StatusCode::NOT_MODIFIED)
			|| headers.contains_key(crate::finalize::CLIENT_REDIRECT_HEADER)
			|| http_cache::prohibits_storage(headers)
		{
			http_cache::prevent_storage(headers);
		}
		if self.head {
			strip_head_body(response)
		} else {
			response
		}
	}
}

/// The handlers that answer a matched request.
enum Dispatch<'plan, State> {
	ApiEndpoint {
		node: &'plan ApiEndpointNode<State>,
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

#[cfg(feature = "coherence")]
enum CoherenceAdmission<State> {
	Inactive,
	Unavailable,
	Bound(Box<crate::coherence::RequestCoherence<State>>),
}

#[cfg(feature = "coherence")]
impl<State> CoherenceAdmission<State> {
	fn bound(&self) -> Option<&crate::coherence::RequestCoherence<State>> {
		match self {
			Self::Bound(request) => Some(request),
			Self::Inactive | Self::Unavailable => None,
		}
	}
}

struct Operation<State> {
	scope: TaskScope<State>,
	#[cfg(feature = "coherence")]
	evidence: crate::coherence::Evidence,
}

impl<State> From<TaskScope<State>> for Operation<State> {
	fn from(scope: TaskScope<State>) -> Self {
		Self {
			scope,
			#[cfg(feature = "coherence")]
			evidence: Default::default(),
		}
	}
}

/// What every invocation of one request shares.
struct RequestSession<'plan, State> {
	middleware_allows_response_reuse: bool,
	#[cfg(feature = "coherence")]
	coherence: CoherenceAdmission<State>,
	contract_version: HeaderValue,
	plan: &'plan Arc<ServingPlan<State>>,
	facts: Arc<RequestFacts>,
	task_ctx: TaskScope<State>,
	accepts_client_redirect: bool,
}
impl<State> RequestSession<'_, State> {
	fn check_input(&self) -> crate::access::CheckInput<State> {
		crate::access::CheckInput {
			request_parts: self.facts.request_parts.clone(),
			middleware_extensions: self.facts.middleware_extensions.clone(),
			tasks: self.task_ctx.clone(),
			checks: self.facts.checks.clone(),
		}
	}

	#[cfg(feature = "coherence")]
	fn fresh_check(&self) -> crate::access::CheckInput<State> {
		crate::access::CheckInput {
			request_parts: self.facts.request_parts.clone(),
			middleware_extensions: self.facts.middleware_extensions.clone(),
			tasks: self.task_ctx.fork_reads().request_only(),
			checks: Default::default(),
		}
	}

	fn loader_context(&self) -> Operation<State> {
		#[cfg(feature = "coherence")]
		if self.coherence.bound().is_some() {
			return self.task_ctx.fork_reads().into();
		}
		self.task_ctx.clone().into()
	}

	fn page_contract(&self) -> PageContract<'_> {
		page_contract(&self.plan.snapshot, &self.contract_version)
	}

	/// Typed endpoint callers must inspect every redirect before sending
	/// another request. Keep the exact admitted version on the source reply.
	fn finalize_redirect(
		&self,
		redirection: Redirection,
		contribution: &Contribution,
	) -> Response<VormaBody> {
		let contract = match &self.facts.kind {
			RequestKind::Page { .. } => ResponseContract::Page(self.page_contract()),
			RequestKind::ApiEndpoint { matched, .. } => ResponseContract::Api(&matched.version),
		};
		let form = match redirection.kind {
			RedirectKind::ApiEndpoint { version }
				if self
					.facts
					.request_parts
					.headers
					.contains_key(API_VERSION_HEADER) =>
			{
				RedirectForm::ApiEndpointFollowedByClient(version)
			}
			RedirectKind::ApiEndpoint { .. } => RedirectForm::ApiEndpoint,
			RedirectKind::Nav if self.accepts_client_redirect => RedirectForm::NavFollowedByClient,
			RedirectKind::Nav => RedirectForm::NavResponse,
		};
		let redirect = ResolvedRedirect {
			location: redirection.location,
			status: redirection.status,
			form,
		};
		let finalized = finalize_redirect(redirect, contribution, contract);
		match contract {
			ResponseContract::Page(page) => finalize_page_or_report(finalized, page),
			ResponseContract::Api(_) => finalize_api_endpoint_or_report(finalized, contract),
		}
	}
}

/// [`StaticPublicAssetsService`] passes its metadata or read error in request
/// extensions so that [`MountedApp`] and [`AppService`] can reuse it in development.
#[derive(Clone)]
struct RequestBuildSnapshot {
	build: Arc<BuildOutput>,
	read: BuildRead,
}

impl<State: Send + Sync + 'static> AppServiceInner<State> {
	/// The plan for the current build. In development, a new build gets a new
	/// plan when a request first sees it. `None` after a build that cannot be
	/// read or planned. The read sequence keeps overlapping requests from
	/// replacing a newer plan or clearing a newer rejection.
	async fn read_plan(
		&self,
		cached: Option<RequestBuildSnapshot>,
	) -> Option<Arc<ServingPlan<State>>> {
		let cached = cached
			.filter(|cached| Arc::ptr_eq(&cached.build, &self.build))
			.map(|cached| cached.read);
		let read = self.build.read_snapshot(cached).await;
		self.plan.update(read, &self.default_csp)
	}

	async fn handle_readiness(&self, cached: Option<RequestBuildSnapshot>) -> Response<VormaBody> {
		let Some(plan) = self.read_plan(cached).await else {
			return finalize_status(StatusCode::INTERNAL_SERVER_ERROR, None);
		};
		let browser = plan.snapshot.metadata.browser().expect("development build");
		finalize_readiness(
			page_contract(&plan.snapshot, &self.contract_version),
			browser,
		)
	}

	fn spawn_invocation<Input, Output>(
		&self,
		session: &RequestSession<'_, State>,
		operation: &Operation<State>,
		invoke_handler_fn: &(
		     dyn Fn(Invocation<State, Input>) -> BoxFuture<'static, Output> + Send + Sync
		 ),
		decoded_match: DecodedMatch,
		input: Input,
		label: HandlerLabel,
	) -> PhaseInvocation<Output> {
		let future = invoke_handler_fn(Invocation {
			state: Arc::clone(self.tasks.state()),
			facts: Arc::clone(&session.facts),
			task_ctx: operation.scope.scoped(),
			#[cfg(feature = "coherence")]
			evidence: operation.evidence.clone(),
			decoded_match,
			input,
			label: label.clone(),
		});
		PhaseInvocation { future, label }
	}

	fn response_policy<RequestBody>(&self, request: &Request<RequestBody>) -> ResponsePolicy {
		#[cfg(feature = "coherence")]
		let conditional = self.coherence.is_some()
			&& request
				.headers()
				.contains_key(vorma_contract::contract::COHERENCE_HEADER);
		#[cfg(not(feature = "coherence"))]
		let conditional = false;
		ResponsePolicy {
			head: request.method() == Method::HEAD,
			storage: if conditional || http_cache::requests_typed_stream(request.headers()) {
				Storage::Prohibited
			} else {
				Storage::Application
			},
		}
	}

	/// Only unmatched requests with an accepted transport reach the fallback.
	fn select_handler<'plan>(
		&self,
		plan: &'plan ServingPlan<State>,
		parts: &http::request::Parts,
	) -> Option<RequestHandler<'plan, State>> {
		let snapshot: &BuildSnapshot = &plan.snapshot;
		if let BuildAssets::Browser(browser) = &snapshot.metadata.assets
			&& browser.runtime_mode == RuntimeMode::Dev
			&& is_unversioned_get_or_head(&parts.method, &parts.headers)
		{
			let response = match parts.uri.path() {
				DEV_CRITICAL_CSS_PATH => Some(finalize_dev_critical_css(&browser.critical_css)),
				DEV_CLIENT_SCRIPT_PATH => Some(finalize_dev_client_script()),
				DEV_OVERLAY_CSS_PATH => Some(finalize_dev_overlay_css()),
				_ => None,
			};
			if let Some(response) = response {
				return Some(RequestHandler::Immediate(response));
			}
		}
		// Match HEAD as GET. The response policy strips body frames and preserves the exact length.
		let method = if parts.method == Method::HEAD {
			Method::GET
		} else {
			parts.method.clone()
		};
		// A path that cannot be decoded matches no Vorma pattern.
		let path = canonicalize_request_path(parts.uri.path());
		// Only the reserved typed transport selects this operation. Ordinary
		// application requests keep their declared route, even on this path.
		// A stale subscription must never reach a mutation after a deploy.
		if parts.headers.contains_key(API_VERSION_HEADER)
			&& requests_live_subscription(&parts.headers)
		{
			#[cfg(feature = "coherence")]
			if parts.method == Method::POST
				&& let Some(live_path) = self
					.coherence
					.as_ref()
					.and_then(|config| config.live_path())
				&& path.as_deref() == Ok(live_path)
			{
				return Some(RequestHandler::Subscription { live_path });
			}
			return Some(RequestHandler::Immediate(reject_api_version(
				&HeaderValue::from_static(vorma_contract::contract::ABSENT_API_VERSION),
			)));
		}
		let mut classified = path
			.as_ref()
			.ok()
			.and_then(|path| plan.classify(&method, path));
		// Select strictly within the winning route, even when a path
		// parameter is malformed. Never search by digest across routes.
		let endpoint = match &mut classified {
			Some(ClassifiedRequest::ApiEndpoint { node, .. }) => {
				if let Some(version) = parts.headers.get(API_VERSION_HEADER)
					&& let Some(variant) = node.additional.get(version)
				{
					*node = variant;
				}
				Some((&node.version, node.declaration.request_policy))
			}
			_ => None,
		};
		let search_entries = read_search_entries(&parts.uri);
		let transport = match self.admit_transport(snapshot, parts, &search_entries, endpoint) {
			Ok(transport) => transport,
			Err(response) => return Some(RequestHandler::Immediate(response)),
		};
		match (path, classified) {
			(Ok(path), Some(classified)) => Some(RequestHandler::Route(MatchedRoute {
				method,
				path,
				classified,
				transport,
				search_entries,
			})),
			_ => None,
		}
	}

	async fn respond_route<RequestBody>(
		&self,
		plan: &Arc<ServingPlan<State>>,
		mut parts: http::request::Parts,
		body: RequestBody,
		route: MatchedRoute<'_, State>,
	) -> Response<VormaBody>
	where
		RequestBody: http_body::Body + Send + 'static,
		RequestBody::Data: Send,
		RequestBody::Error: Into<Box<dyn StdError + Send + Sync>>,
	{
		let MatchedRoute {
			method,
			path,
			classified,
			transport,
			mut search_entries,
		} = route;
		let snapshot = &plan.snapshot;
		let (kind, dispatch) = match classified {
			ClassifiedRequest::View { positions } => {
				let (mode, answer) = match prepare_page_request(
					&mut parts,
					&mut search_entries,
					transport,
					page_contract(snapshot, &self.contract_version),
				) {
					Ok(prepared) => prepared,
					Err(response) => return response,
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
			ClassifiedRequest::ApiEndpoint {
				node,
				decoded_match,
			} => {
				let contract = ResponseContract::Api(&node.version);
				let RequestTransport::Api {
					requested_client_build_id,
				} = transport
				else {
					unreachable!("only API requests reach an endpoint")
				};
				let reject = |status| {
					let contribution = Contribution {
						status: Some(status),
						..Contribution::default()
					};
					finalize_api_endpoint_or_report(
						finalize_api_endpoint_failure(status, None, &contribution, contract),
						contract,
					)
				};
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
					return reject(StatusCode::FORBIDDEN);
				}
				let response_kind = node.declaration.types.response_kind;
				let last_event_id = if response_kind == crate::ApiEndpointResponseKind::EventStream
				{
					crate::event_stream::read_last_event_id(&parts.headers)
						.map(|cursor| cursor.map(str::to_owned))
				} else {
					Ok(None)
				};
				let kind = RequestKind::ApiEndpoint {
					matched: MatchedApiEndpoint {
						version: node.version.clone(),
						request_policy: node.declaration.request_policy,
						semantic_revision: node.declaration.semantic_revision,
						response_kind,
						last_event_id,
						kind: node.declaration.kind,
						method: node.declaration.method.clone(),
						pattern: node.declaration.pattern,
						decoded_match,
					},
					requested_client_build_id,
				};
				(kind, Dispatch::ApiEndpoint { node })
			}
		};
		let (session, middleware) = self
			.run_request_middleware(plan, parts, kind, &method, &path)
			.await;
		match dispatch {
			Dispatch::ApiEndpoint { node } => {
				self.respond_api_endpoint(ApiEndpointRespondInput {
					session: &session,
					middleware,
					node,
					search_entries: &search_entries,
					body,
				})
				.await
			}
			Dispatch::View { positions, answer } => {
				let BuildAssets::Browser(browser) = &snapshot.metadata.assets else {
					return finalize_status(StatusCode::INTERNAL_SERVER_ERROR, None);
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
		}
	}

	#[cfg(feature = "coherence")]
	async fn respond_subscription<RequestBody>(
		&self,
		plan: &Arc<ServingPlan<State>>,
		parts: http::request::Parts,
		body: RequestBody,
		live_path: &'static str,
	) -> Response<VormaBody>
	where
		RequestBody: http_body::Body + Send + 'static,
		RequestBody::Data: Send,
		RequestBody::Error: Into<Box<dyn StdError + Send + Sync>>,
	{
		use crate::coherence::one_header;
		use vorma_contract::contract::{COHERENCE_HEADER, MAX_COHERENCE_LIVE_BYTES};
		let contract = ResponseContract::Api(&self.live_version);
		let reject = |status| finalize_status(status, Some(contract));
		let transport = match self.admit_transport(
			&plan.snapshot,
			&parts,
			&[],
			Some((&self.live_version, crate::EndpointRequestPolicy::default())),
		) {
			Ok(transport) => transport,
			Err(response) => return response,
		};
		let RequestTransport::Api {
			requested_client_build_id: Some(build),
		} = transport
		else {
			return reject(StatusCode::BAD_REQUEST);
		};
		if build != plan.snapshot.metadata.client_build_id.as_str()
			|| plan.snapshot.metadata.browser().is_none()
		{
			return reject(StatusCode::CONFLICT);
		}
		if self
			.cross_origin_protection
			.verify_origin_headers(&parts.headers, &parts.uri)
			.is_err()
		{
			return reject(StatusCode::FORBIDDEN);
		}
		let kind = RequestKind::ApiEndpoint {
			matched: MatchedApiEndpoint {
				version: self.live_version.clone(),
				request_policy: crate::EndpointRequestPolicy::default(),
				semantic_revision: None,
				response_kind: crate::ApiEndpointResponseKind::EventStream,
				kind: crate::ApiEndpointKind::Query,
				method: Method::POST,
				pattern: live_path,
				last_event_id: crate::event_stream::read_last_event_id(&parts.headers)
					.map(|cursor| cursor.map(str::to_owned)),
				decoded_match: Ok(DecodedMatch::default()),
			},
			requested_client_build_id: Some(build),
		};
		let (session, middleware) = self
			.run_request_middleware(plan, parts, kind, &Method::POST, live_path)
			.await;
		let contribution = match middleware {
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
						contract,
					),
					contract,
				);
			}
		};
		let reject_after_middleware = |status, mut contribution: Contribution| {
			contribution.status = Some(status);
			finalize_api_endpoint_or_report(
				finalize_api_endpoint_failure(status, None, &contribution, contract),
				contract,
			)
		};
		let request = match &session.coherence {
			CoherenceAdmission::Bound(request) => request,
			CoherenceAdmission::Inactive => {
				return reject_after_middleware(StatusCode::FORBIDDEN, contribution);
			}
			CoherenceAdmission::Unavailable => {
				return reject_after_middleware(StatusCode::SERVICE_UNAVAILABLE, contribution);
			}
		};
		let authorized = match request.authorize_subscription(session.fresh_check()).await {
			Ok(authorized) => authorized,
			Err(failure) => {
				return reject_after_middleware(
					crate::access::failure_status(failure),
					contribution,
				);
			}
		};
		let parts = &session.facts.request_parts;
		if !one_header(&parts.headers, COHERENCE_HEADER)
			.is_some_and(|header| header == vorma_contract::contract::COHERENCE_LIVE)
			|| !one_header(&parts.headers, http::header::CONTENT_TYPE.as_str())
				.is_some_and(is_json_content_type)
			|| !accepts_response_kind(&parts.headers, crate::ApiEndpointResponseKind::EventStream)
			|| parts.headers.contains_key(HTTP_HEADER_LAST_EVENT_ID)
			|| parts.uri.query().is_some()
		{
			return reject_after_middleware(StatusCode::BAD_REQUEST, contribution);
		}
		let limit = self.max_request_body_size.min(MAX_COHERENCE_LIVE_BYTES);
		let body = match Limited::new(body, limit).collect().await {
			Ok(collected) => collected.to_bytes(),
			Err(error) => {
				return reject_after_middleware(
					crate::declarations::body_read_failure_status(&*error),
					contribution,
				);
			}
		};
		let subscription = match authorized.subscribe(&body).await {
			Ok(subscription) => subscription,
			Err(failure) => {
				return reject_after_middleware(
					crate::access::failure_status(failure),
					contribution,
				);
			}
		};
		let pending = crate::event_stream::PendingEventStream::subscription(subscription);
		let mut response = private_response(finalize_api_endpoint_or_report(
			finalize_event_stream(pending, &contribution, contract, &Method::POST),
			contract,
		));
		response.headers_mut().insert(
			CLIENT_BUILD_ID_HEADER,
			plan.snapshot
				.metadata
				.client_build_id
				.header_value()
				.clone(),
		);
		response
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
		let contract = ResponseContract::Api(&request.node.version);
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
						contract,
					),
					contract,
				);
			}
		};
		let node: &ApiEndpointNode<State> = request.node;
		let label = HandlerLabel::ApiEndpoint(node.declaration.pattern);
		if let Err(failure) = node
			.declaration
			.rule
			.check_prerequisite(&label, session.check_input())
			.await
		{
			let mut contribution = contribution;
			let status = crate::access::failure_status(failure);
			contribution.status = Some(status);
			return finalize_api_endpoint_or_report(
				finalize_api_endpoint_failure(status, None, &contribution, contract),
				contract,
			);
		}
		let RequestKind::ApiEndpoint { matched, .. } = &session.facts.kind else {
			unreachable!("endpoint dispatch requires a matched endpoint");
		};
		let Ok(decoded_match) = &matched.decoded_match else {
			return finalize_api_endpoint_or_report(
				finalize_path_failure(StatusCode::BAD_REQUEST, &contribution, contract),
				contract,
			);
		};
		let body_limit = node
			.declaration
			.max_request_body_size
			.unwrap_or(self.max_request_body_size);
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
		let invalid_transport = matched.last_event_id.is_err()
			|| (headers.contains_key(API_VERSION_HEADER)
				&& !accepts_response_kind(headers, matched.response_kind));
		let validation = if invalid_transport || has_unknown_search_param {
			Err(InputError::Invalid)
		} else {
			Ok(())
		};
		let source = match &node.input {
			ApiEndpointInputPlan::None => Ok(ApiEndpointInputSource::None),
			ApiEndpointInputPlan::Search(shape) => QueryIndex::new(request.search_entries)
				.parse_search_for_decode(shape)
				.map(|parsed| ApiEndpointInputSource::Search {
					value: parsed.value,
					raw_json: parsed.raw_json,
				})
				.map_err(|_| InputError::Invalid),
			ApiEndpointInputPlan::Json | ApiEndpointInputPlan::FormData(_)
				if validation.is_err() =>
			{
				Err(InputError::Invalid)
			}
			ApiEndpointInputPlan::Json => {
				let mut content_types = headers.get_all(CONTENT_TYPE).iter();
				match (content_types.next(), content_types.next()) {
					(Some(content_type), None) if is_json_content_type(content_type) => {
						match Limited::new(request.body, body_limit).collect().await {
							Ok(collected) => Ok(ApiEndpointInputSource::Json(collected.to_bytes())),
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
					Err(FormContentTypeError::Unsupported) => Err(InputError::UnsupportedMediaType),
				}
			}
		};
		let endpoint_ctx = session.loader_context();
		#[cfg(feature = "coherence")]
		let endpoint_ctx = if node.declaration.tracked
			&& validation.is_ok()
			&& node.declaration.kind == crate::ApiEndpointKind::Query
			&& session.coherence.bound().is_some()
			&& let Ok(input) = &source
		{
			Operation {
				evidence: crate::coherence::RequestCoherence::<State>::query(
					&node.version,
					&session.facts.request_parts.uri,
					input,
					endpoint_ctx.scope.reads().clone(),
				),
				..endpoint_ctx
			}
		} else {
			endpoint_ctx
		};
		let invocation = match source {
			Ok(source) => self.spawn_invocation(
				session,
				&endpoint_ctx,
				&*node.declaration.invoke_handler_fn,
				decoded_match.clone(),
				ApiEndpointInvocationInput { source, validation },
				label,
			),
			Err(error) => PhaseInvocation {
				future: future::ready(input_failure_outcome(&label, error)).boxed(),
				label,
			},
		};
		#[cfg(feature = "coherence")]
		let mut completed_json = false;
		let response = match run_phase(vec![Some(invocation)], contribution).await {
			PhaseResult::Completed {
				contribution,
				positions,
			} => {
				let committed = positions.into_iter().next();
				match committed {
					Some(Committed::EventStream { pending }) => finalize_event_stream(
						*pending,
						&contribution,
						contract,
						&session.facts.request_parts.method,
					),
					Some(Committed::NotModified) => finalize_not_modified(
						&session.facts.request_parts.headers,
						&contribution,
						contract,
					),
					Some(Committed::Completed { output }) => {
						#[cfg(feature = "coherence")]
						{
							completed_json = output.is_some()
								|| node.declaration.kind == crate::ApiEndpointKind::Mutation;
						}
						finalize_api_endpoint_success(output.as_deref(), &contribution, contract)
					}
					Some(Committed::NoHandler) | None => {
						finalize_api_endpoint_success(None, &contribution, contract)
					}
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
				contract,
			),
		};
		let response = finalize_api_endpoint_or_report(response, contract);
		#[cfg(feature = "coherence")]
		if completed_json
			&& node.declaration.tracked
			&& response.status().is_success()
			&& let Some(request) = session.coherence.bound()
		{
			use vorma_contract::contract::{COHERENCE_TOKEN_HEADER, INVALIDATED_HEADER};
			let header = match node.declaration.kind {
				crate::ApiEndpointKind::Query => endpoint_ctx
					.evidence
					.wire(request, true)
					.and_then(|proof| HeaderValue::try_from(proof.coherence_token).ok())
					.map(|value| (COHERENCE_TOKEN_HEADER, value)),
				crate::ApiEndpointKind::Mutation => match endpoint_ctx.scope.writes().snapshot() {
					Some(writes) => request
						.invalidated(
							node.declaration.pattern,
							&session.facts.request_parts.headers,
							&writes,
							session.fresh_check(),
						)
						.await
						.map(|value| (INVALIDATED_HEADER, value)),
					None => None,
				},
			};
			if let Some((name, value)) = header {
				let mut response = private_response(response);
				response.headers_mut().insert(name, value);
				response.headers_mut().insert(
					CLIENT_BUILD_ID_HEADER,
					session
						.plan
						.snapshot
						.metadata
						.client_build_id
						.header_value()
						.clone(),
				);
				return response;
			}
		}
		response
	}

	async fn handle_not_found<RequestBody>(
		&self,
		request: Request<RequestBody>,
	) -> Response<VormaBody> {
		let policy = self.response_policy(&request);
		policy.apply(self.handle_not_found_inner(request).await)
	}

	async fn run_request_middleware<'plan>(
		&self,
		plan: &'plan Arc<ServingPlan<State>>,
		parts: http::request::Parts,
		kind: RequestKind,
		method: &Method,
		path: &str,
	) -> (RequestSession<'plan, State>, PhaseResult) {
		let snapshot = &plan.snapshot;
		let client_build_id = &snapshot.metadata.client_build_id;
		let accepts_client_redirect = parts.headers.contains_key(ACCEPTS_CLIENT_REDIRECT_HEADER)
			|| parts.headers.contains_key(API_VERSION_HEADER);
		let target_resolver: Arc<dyn ResolveTarget> = plan.clone();
		let facts = Arc::new(RequestFacts {
			conditional_request: Default::default(),
			checks: Arc::default(),
			target_resolver,
			request_parts: Arc::new(parts),
			middleware_extensions: Arc::new(http::Extensions::new()),
			latest_known_client_build_id: client_build_id.as_str().to_owned(),
			static_public_assets: Arc::clone(&snapshot.metadata.static_public_asset_urls),
			kind,
		});
		let selected = plan.select_middleware(method, path);
		let mut session = RequestSession {
			middleware_allows_response_reuse: selected
				.iter()
				.all(|node| node.declaration.allows_response_reuse),
			#[cfg(feature = "coherence")]
			coherence: CoherenceAdmission::Inactive,
			contract_version: self.contract_version.clone(),
			plan,
			facts,
			task_ctx: self.tasks.task_ctx().request_only(),
			accepts_client_redirect,
		};
		#[cfg(feature = "coherence")]
		let prepared = self.coherence.is_some()
			&& session
				.task_ctx
				.prepare_reads(self.tasks.coherence().authoritative_freshness())
				.await;
		#[cfg(feature = "coherence")]
		if prepared {
			// The middleware's own evidence begins at the fresh source snapshot.
			session.task_ctx = session.task_ctx.fork_reads();
		}
		let middleware = selected
			.into_iter()
			.map(|node| {
				let invocation = self.spawn_invocation(
					&session,
					&session.task_ctx.clone().into(),
					&*node.declaration.invoke_handler_fn,
					DecodedMatch::default(),
					(),
					HandlerLabel::TaskMiddleware(Arc::clone(&node.pattern)),
				);
				Some(invocation)
			})
			.collect();
		let mut middleware = run_phase(middleware, Contribution::default()).await;
		if let PhaseResult::Completed {
			ref mut contribution,
			..
		} = middleware
		{
			if !contribution.extension_inserters.is_empty() {
				let inserters = std::mem::take(&mut contribution.extension_inserters);
				let mut extensions = http::Extensions::new();
				inserters.apply_to(&mut extensions);
				Arc::make_mut(&mut session.facts).middleware_extensions = Arc::new(extensions);
			}
			if session.middleware_allows_response_reuse
				&& let RequestKind::ApiEndpoint { matched, .. } = &session.facts.kind
			{
				let conditional = crate::ConditionalRequest::capture(
					matched,
					&session.facts.request_parts,
					contribution,
				);
				Arc::make_mut(&mut session.facts).conditional_request = conditional;
			}
		}
		#[cfg(feature = "coherence")]
		if let Some(config) = &self.coherence
			&& matches!(&middleware, PhaseResult::Completed { .. })
		{
			let binding = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
				config.binding(&session.facts)
			})) {
				Ok(Ok(Some(binding))) => binding,
				Ok(Ok(None)) => return (session, middleware),
				failure => {
					// A binding or panic payload can contain private request data.
					if failure.is_err() {
						tracing::error!("Vorma's coherence binding callback panicked");
					} else {
						tracing::error!("Vorma could not encode and verify the coherence binding");
					}
					let PhaseResult::Completed {
						mut contribution, ..
					} = middleware
					else {
						unreachable!()
					};
					contribution.status = Some(StatusCode::INTERNAL_SERVER_ERROR);
					return (
						session,
						PhaseResult::Failed {
							contribution,
							before: Vec::new(),
							failed: FailedPosition {
								index: 0,
								status: StatusCode::INTERNAL_SERVER_ERROR,
								public_error: None,
							},
						},
					);
				}
			};
			session.task_ctx = session.task_ctx.bound(binding.tasks.clone());
			let facts = Arc::make_mut(&mut session.facts);
			Arc::make_mut(&mut facts.middleware_extensions).insert(binding);
			let headers = &facts.request_parts.headers;
			let exact = match &facts.kind {
				RequestKind::Page {
					mode: PageRequestMode::Render(PageRenderMode::Document),
					..
				} => true,
				RequestKind::Page {
					mode:
						PageRequestMode::Render(PageRenderMode::NavPayload(RequestedBuild::Named(id))),
					..
				} => headers.contains_key(PROTOCOL_VERSION_HEADER) && id == client_build_id.as_str(),
				RequestKind::ApiEndpoint {
					requested_client_build_id,
					..
				} => {
					headers.contains_key(API_VERSION_HEADER)
						&& requested_client_build_id.as_deref() == Some(client_build_id.as_str())
				}
				_ => false,
			};
			if exact {
				session.coherence = if !prepared {
					CoherenceAdmission::Unavailable
				} else if let Some(request) = crate::coherence::RequestCoherence::bind(
					config,
					plan,
					&session.task_ctx,
					facts,
					crate::coherence::ProofVersions {
						contract_version: &self.contract_version,
						live_version: &self.live_version,
					},
				)
				.await
				{
					CoherenceAdmission::Bound(Box::new(request))
				} else {
					CoherenceAdmission::Inactive
				};
			}
		}
		(session, middleware)
	}

	// Version admission precedes middleware and fallback. Validate the selected
	// endpoint's response format and cursor after its access prerequisites.
	// A route may have moved or a GET endpoint may now occupy a former page URL.
	fn admit_transport(
		&self,
		snapshot: &BuildSnapshot,
		parts: &http::request::Parts,
		entries: &[(String, String)],
		endpoint: Option<(&HeaderValue, crate::EndpointRequestPolicy)>,
	) -> Result<RequestTransport, Response<VormaBody>> {
		let headers = &parts.headers;
		let has_api = headers.contains_key(API_VERSION_HEADER);
		// A subscription marker still identifies typed traffic when a proxy
		// drops the version headers. Keep build-only callers' skew signal.
		let missing_subscription_version = !has_api && requests_live_subscription(headers);
		let has_protocol = headers.contains_key(PROTOCOL_VERSION_HEADER);
		let reads_page = matches!(parts.method, Method::GET | Method::HEAD);
		let browser = snapshot.metadata.browser().is_some();
		let has_page = headers.contains_key(CONTRACT_VERSION_HEADER)
			|| headers.contains_key(RUNTIME_VERSION_HEADER)
			|| (browser
				&& reads_page
				&& has_protocol
				&& !has_api
				&& entries.iter().any(|(key, _)| is_transport_param(key)));
		if has_api && has_page {
			return Err(finalize_status(StatusCode::BAD_REQUEST, None));
		}
		let matches = |name, expected: &HeaderValue| headers.get_all(name).iter().eq([expected]);
		let protocol_matches = || {
			matches(
				PROTOCOL_VERSION_HEADER,
				&HeaderValue::from_static(PROTOCOL_VERSION),
			)
		};
		// A build ID header alone identifies an endpoint call even after
		// route removal. Page reads name a build in the query string.
		if has_api
			|| missing_subscription_version
			|| (!has_page
				&& (endpoint.is_some()
					|| (!has_protocol && headers.contains_key(CLIENT_BUILD_ID_HEADER))))
		{
			let absent = HeaderValue::from_static(vorma_contract::contract::ABSENT_API_VERSION);
			let (version, request_policy) =
				endpoint.unwrap_or((&absent, crate::EndpointRequestPolicy::default()));
			let api = Some(ResponseContract::Api(version));
			if has_api
				&& (endpoint.is_none()
					|| !matches(API_VERSION_HEADER, version)
					|| !protocol_matches())
			{
				return Err(reject_api_version(version));
			}
			if has_api
				&& headers.contains_key(ACCEPTS_CLIENT_REDIRECT_HEADER)
				&& !matches(
					ACCEPTS_CLIENT_REDIRECT_HEADER,
					&HeaderValue::from_static(HEADER_FLAG_VALUE),
				) {
				return Err(finalize_status(StatusCode::BAD_REQUEST, api));
			}
			let requested_client_build_id = read_requested_client_build_id(headers)
				.map_err(|()| finalize_status(StatusCode::BAD_REQUEST, api))?;
			if !has_api {
				if has_protocol {
					return Err(reject_api_version(version));
				}
				if requested_client_build_id.is_some() {
					return Err(reject_build_only_api_call(version));
				}
				if missing_subscription_version
					|| request_policy.admission == crate::EndpointAdmission::TypedOnly
				{
					return Err(reject_api_version(version));
				}
			}
			return Ok(RequestTransport::Api {
				requested_client_build_id: requested_client_build_id.map(str::to_owned),
			});
		}
		// Ordinary endpoint calls may include browser query keys. Typed page
		// preloads must remain opaque even when an endpoint occupies the path.
		if browser
			&& reads_page
			&& !self.asset_preloading
			&& entries
				.iter()
				.any(|(key, _)| key == ASSET_PRELOAD_QUERY_KEY)
		{
			return Err(finalize_status(StatusCode::NOT_FOUND, None));
		}
		if !has_page && !has_protocol {
			return Ok(RequestTransport::Ordinary);
		}
		if !browser {
			return Err(finalize_status(StatusCode::BAD_REQUEST, None));
		}
		let contract = page_contract(snapshot, &self.contract_version);
		let page = Some(ResponseContract::Page(contract));
		let bundled = matches(
			RUNTIME_VERSION_HEADER,
			&HeaderValue::from_static(vorma_contract::contract::BUNDLED_RUNTIME),
		);
		if !protocol_matches()
			|| !matches(CONTRACT_VERSION_HEADER, contract.contract_version)
			|| (!bundled && !matches(RUNTIME_VERSION_HEADER, contract.runtime_version))
		{
			return Err(finalize_build_skew(contract));
		}
		if !reads_page || endpoint.is_some() {
			return Err(finalize_status(StatusCode::BAD_REQUEST, page));
		}
		let mode = read_page_request_mode(entries)
			.map_err(|()| finalize_status(StatusCode::BAD_REQUEST, page))?;
		if matches!(mode, PageRequestMode::Render(PageRenderMode::Document)) {
			return Err(finalize_build_skew(contract));
		}
		Ok(RequestTransport::TypedPage(mode))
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
		let mut search_entries = read_search_entries(&parts.uri);
		let transport = match self.admit_transport(snapshot, &parts, &search_entries, None) {
			Ok(transport) => transport,
			Err(response) => return response,
		};
		let contract = page_contract(snapshot, &self.contract_version);
		let not_found = || {
			finalize_status(
				StatusCode::NOT_FOUND,
				Some(ResponseContract::Page(contract)),
			)
		};
		let Some(not_found_node) = &plan.not_found_view else {
			return not_found();
		};
		if !matches!(parts.method, Method::GET | Method::HEAD) {
			return not_found();
		}
		let Ok(path) = canonicalize_request_path(parts.uri.path()) else {
			return not_found();
		};
		let (mode, answer) =
			match prepare_page_request(&mut parts, &mut search_entries, transport, contract) {
				Ok(prepared) => prepared,
				Err(response) => return response,
			};
		let root_node = plan.find_exact_view_node("/");
		let mut pattern_matches = Vec::with_capacity(if root_node.is_some() { 2 } else { 1 });
		if let Some(root) = root_node {
			pattern_matches.push(PatternMatch {
				pattern: root.pattern.to_owned(),
				decoded_match: Ok(DecodedMatch::default()),
			});
		}
		pattern_matches.push(PatternMatch {
			pattern: NOT_FOUND_VIEW_PATTERN.to_owned(),
			decoded_match: Ok(DecodedMatch::default()),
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
			return finalize_status(StatusCode::INTERNAL_SERVER_ERROR, None);
		};
		self.respond_page(PageRespondInput {
			session: &session,
			browser,
			middleware,
			positions: root_node
				.into_iter()
				.map(|node| ViewPosition {
					node,
					decoded_match: Ok(DecodedMatch::default()),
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
		let requires_server_read = !request.session.middleware_allows_response_reuse
			|| request.positions.iter().any(|position| {
				position.node.kind.server_loader().is_some_and(|loader| {
					loader.server.rule.cache == crate::ResponseCachePolicy::NoStore
				})
			})
			|| request
				.not_found_node
				.and_then(|node| node.server_loader())
				.is_some_and(|loader| loader.rule.cache == crate::ResponseCachePolicy::NoStore);
		let mut response = self.check_and_render_page(request).await;
		if requires_server_read {
			http_cache::prevent_storage(response.headers_mut());
		}
		response
	}

	async fn check_and_render_page(
		&self,
		request: PageRespondInput<'_, '_, '_, State>,
	) -> Response<VormaBody> {
		let session = request.session;
		let contribution = match request.answer {
			PageAnswer::Render(page_response) => match self.extract_page_middleware_contribution(
				session,
				request.browser,
				request.middleware,
				page_response,
			) {
				Ok(contribution) => contribution,
				Err(response) => return response,
			},
			PageAnswer::AssetPreload => match request.middleware {
				PhaseResult::Redirect {
					contribution,
					redirection,
				} => return session.finalize_redirect(redirection, &contribution),
				PhaseResult::Failed { contribution, .. } => {
					return self.respond_asset_preload(
						session,
						request.browser,
						contribution,
						std::iter::empty(),
					);
				}
				PhaseResult::Completed { contribution, .. } => contribution,
			},
		};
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
		if request
			.positions
			.iter()
			.any(|position| position.decoded_match.is_err())
		{
			let mut status = StatusCode::BAD_REQUEST;
			for (position, search) in request.positions.iter().zip(&searches) {
				// An invalid segment prevents selecting this view's resource.
				// Other positions still know which resource they protect.
				let Ok(decoded_match) = &position.decoded_match else {
					if let Some(loader) = position.node.kind.server_loader()
						&& let Err(failure) = loader
							.server
							.rule
							.check_prerequisite(
								&HandlerLabel::ServerViewLoader(position.node.pattern),
								session.check_input(),
							)
							.await
					{
						status = crate::access::failure_status(failure);
						break;
					}
					continue;
				};
				if let Some(invocation) = self.spawn_server_view_loader(
					session,
					session.loader_context(),
					position.node,
					decoded_match,
					search.as_ref(),
				) && let Some(denied) = invocation.check_access().await
				{
					status = denied;
					break;
				}
			}
			let contract = session.page_contract();
			return finalize_page_or_report(
				finalize_path_failure(status, &contribution, ResponseContract::Page(contract)),
				contract,
			);
		}
		let strict = strict_search(&request.positions, request.search_entries);
		let count = request.positions.len() + usize::from(request.not_found_node.is_some());
		let mut phase = Vec::with_capacity(count);
		let mut slots = Vec::with_capacity(count);
		for (index, position) in request.positions.iter().enumerate() {
			let search = searches[index].as_ref();
			let decoded_match = position.decoded_match.as_ref().expect("validated path");
			let loader_ctx = session.loader_context();
			slots.push(build_view_render_slot(
				position.node,
				decoded_match,
				search
					.and_then(|search_result| search_result.as_ref().ok())
					.map(|parsed| &parsed.value),
			));
			#[cfg(feature = "coherence")]
			let loader_ctx = if let Some(coherence) = session.coherence.bound()
				&& position
					.node
					.kind
					.server_loader()
					.is_some_and(|loader| loader.server.reusable)
				&& !matches!(search, Some(Err(())))
				&& request.not_found_node.is_none()
			{
				let evidence = coherence.route(
					position.node.pattern,
					decoded_match,
					search.and_then(|parsed| parsed.as_ref().ok()),
					loader_ctx.scope.reads().clone(),
				);
				slots[index].evidence = evidence.clone();
				Operation {
					evidence,
					..loader_ctx
				}
			} else {
				loader_ctx
			};
			phase.push(self.spawn_server_view_loader(
				session,
				loader_ctx,
				position.node,
				decoded_match,
				search,
			));
		}
		let empty_match = DecodedMatch::default();
		if let Some(node) = request.not_found_node {
			slots.push(RenderRouteSlot {
				#[cfg(feature = "coherence")]
				evidence: Default::default(),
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
				requires_server_read: node
					.server_loader()
					.is_some_and(|loader| loader.rule.cache == crate::ResponseCachePolicy::NoStore),
			});
			let invocation = node.server_loader().map(|server_loader| {
				let label = HandlerLabel::ServerViewLoader(NOT_FOUND_VIEW_PATTERN);
				self.spawn_invocation(
					session,
					&session.loader_context(),
					&*server_loader.invoke_handler_fn,
					DecodedMatch::default(),
					(),
					label,
				)
			});
			phase.push(invocation);
		}
		let phase = prepare_view_phase(phase, strict);
		let PageAnswer::Render(page_response) = request.answer else {
			let (contribution, allowed) = match run_phase(phase, contribution).await {
				PhaseResult::Redirect {
					contribution,
					redirection,
				} => return session.finalize_redirect(redirection, &contribution),
				PhaseResult::Failed { contribution, .. } => (contribution, false),
				PhaseResult::Completed {
					mut contribution, ..
				} => {
					if request.not_found_node.is_some() {
						contribution.status = Some(StatusCode::NOT_FOUND);
					}
					(contribution, true)
				}
			};
			let modules = slots.iter().filter_map(|slot| slot.client_view_module);
			return self.respond_asset_preload(
				session,
				request.browser,
				contribution,
				allowed.then_some(modules).into_iter().flatten(),
			);
		};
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

	fn respond_asset_preload<'a>(
		&self,
		session: &RequestSession<'_, State>,
		browser: &'a BrowserBuildAssets,
		contribution: Contribution,
		views: impl Iterator<Item = &'a ClientModule>,
	) -> Response<VormaBody> {
		let assets = prepare_preload_assets(&browser.client_entry, views);
		let payload = AssetPreloadPayload {
			modules: assets.module_urls,
			css_bundles: assets.css_bundle_urls,
		};
		let response = serde_json::to_string(&payload)
			.map_err(crate::finalize::FinalizeError::Serialization)
			.and_then(|json| finalize_json(json, &contribution, session.page_contract()));
		finalize_page_or_report(response, session.page_contract())
	}

	fn extract_page_middleware_contribution(
		&self,
		session: &RequestSession<'_, State>,
		browser: &BrowserBuildAssets,
		middleware: PhaseResult,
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
		loader_ctx: Operation<State>,
		node: &ViewNode<State>,
		decoded_match: &DecodedMatch,
		search: Option<&Result<ParsedSearch, ()>>,
	) -> Option<PhaseInvocation<ViewPreparation>> {
		let server_loader = node.kind.server_loader()?;
		let label = HandlerLabel::ServerViewLoader(server_loader.pattern);
		let input = search.cloned().unwrap_or(Ok(ParsedSearch {
			value: Value::Null,
			raw_json: None,
		}));
		Some(self.spawn_invocation(
			session,
			&loader_ctx,
			&*server_loader.server.invoke_handler_fn,
			decoded_match.clone(),
			input,
			label,
		))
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
		let contract = session.page_contract();
		let entry = &browser.client_entry;
		#[cfg(feature = "coherence")]
		let coherence = session
			.coherence
			.bound()
			.map(crate::coherence::RequestCoherence::wire);
		#[cfg(not(feature = "coherence"))]
		let coherence: Option<vorma_contract::wire::CoherenceWire> = None;
		let mut routes = Vec::with_capacity(input.committed.len());
		let mut views = Vec::with_capacity(input.committed.len());
		let mut immediate_packs = Vec::new();
		for (index, committed) in input.committed.iter().enumerate() {
			let output = match committed {
				Committed::EventStream { .. } => unreachable!("only an endpoint can stream"),
				Committed::Completed { output } => output.as_deref(),
				Committed::NotModified | Committed::NoHandler => None,
			};
			let slot = &input.slots[index];
			// A committed layout owns its packs even when its child fails.
			immediate_packs.extend(slot.packs.iter().map(|pack| {
				to_immediate_pack_wire(browser, slot.pattern, crate::ImmediatePackId(pack))
			}));
			if let Some(module) = slot.client_view_module {
				views.push(module);
			}
			routes.push(RouteRecordWire {
				#[cfg(feature = "coherence")]
				proof: session
					.coherence
					.bound()
					.and_then(|request| slot.evidence.wire(request, output.is_some())),
				#[cfg(not(feature = "coherence"))]
				proof: None,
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
				requires_server_read: slot.requires_server_read,
				has_server_loader: (slot.requires_server_read
					|| coherence.is_some()
					|| slot.transition_mode == TransitionMode::Immediate)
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
			coherence,
			routes,
			guaranteed_prefix_length,
			failure,
		};
		let contribution = &input.contribution;
		let document = &contribution.document;
		let head = self.document_rules.deduplicate(document.head_changes());
		// Entry and active view hints win priority over the pack's speculative
		// hints. Each dependency appears once even when several selected packs
		// share an import. The browser still orders styles per committed route.
		if !immediate_packs.is_empty() {
			let mut hinted: HashSet<&str> = std::iter::once(entry)
				.chain(views.iter().copied())
				.flat_map(|module| std::iter::once(&module.import_url).chain(&module.dep_urls))
				.map(String::as_str)
				.collect();
			for pack in &mut immediate_packs {
				pack.dep_urls.retain(|url| hinted.insert(url));
			}
		}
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
					.and_then(|json| finalize_json(json, contribution, contract))
			}
			PageResponse::Document => {
				let mut seen_preload_urls = HashSet::new();
				let module_preload_urls: Vec<&str> = std::iter::once(entry.import_url.as_str())
					.chain(views.iter().map(|view| view.import_url.as_str()))
					.chain(entry.dep_urls.iter().chain(view_deps).map(String::as_str))
					.chain(immediate_packs.iter().flat_map(|pack| {
						std::iter::once(pack.import_url).chain(pack.dep_urls.iter().copied())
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
				let headers = match crate::finalize::replay_headers(
					contribution,
					ResponseContract::Page(contract),
				) {
					Ok(headers) => headers,
					Err(error) => return finalize_page_or_report(Err(error), contract),
				};
				// The browser cannot inspect the original document's response headers.
				let prohibits_reuse = !session.middleware_allows_response_reuse
					|| page.failure.is_some()
					|| !input.complete_match
					|| coherence.is_some()
					|| page.routes.iter().any(|route| route.requires_server_read)
					|| http_cache::prohibits_storage(&headers)
					|| headers.contains_key(http::header::VARY);
				let payload = BootstrapPayload {
					prohibits_reuse,
					page,
					client_build_id: client_build_id.as_str(),
					protocol_version: PROTOCOL_VERSION,
					contract_version: contract
						.contract_version
						.to_str()
						.expect("hex page version"),
					runtime_version: contract
						.runtime_version
						.to_str()
						.expect("hex runtime version"),
					live_version: self
						.live_version
						.to_str()
						.expect("hex subscription version"),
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
							status: contribution.status,
							headers,
							default_csp: &self.default_csp,
							snapshot: &session.plan.snapshot,
							head: &head,
						})
					})
			}
		};
		let response = finalize_page_or_report(response, contract);
		#[cfg(feature = "coherence")]
		if coherence.is_some() {
			return private_response(response);
		}
		response
	}
}

#[cfg(feature = "coherence")]
fn private_response(mut response: Response<VormaBody>) -> Response<VormaBody> {
	http_cache::prevent_storage(response.headers_mut());
	response
}

fn read_search_entries(uri: &Uri) -> Vec<(String, String)> {
	form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
		.into_owned()
		.collect()
}

// For typed calls, Accept identifies one transport. Lists (including
// coalesced duplicate fields) cannot select a different response reader.
fn accepts_response_kind(headers: &HeaderMap, kind: crate::ApiEndpointResponseKind) -> bool {
	let mut values = headers.get_all(http::header::ACCEPT).iter();
	let value = values.next();
	if values.next().is_some() {
		return false;
	}
	match kind {
		crate::ApiEndpointResponseKind::EventStream => {
			value.is_some_and(|value| value == primitives_rs::__internal::contract::SSE_MEDIA_TYPE)
		}
		crate::ApiEndpointResponseKind::Json => {
			!headers.contains_key(HTTP_HEADER_LAST_EVENT_ID)
				&& value.is_none_or(|value| {
					value == ANY_MEDIA_RANGE
						|| value
							.as_bytes()
							.eq_ignore_ascii_case(JSON_MEDIA_TYPE.as_bytes())
						|| value
							.as_bytes()
							.eq_ignore_ascii_case(JSON_CONTENT_TYPE.as_bytes())
				})
		}
	}
}

enum RequestTransport {
	Ordinary,
	TypedPage(PageRequestMode),
	Api {
		requested_client_build_id: Option<String>,
	},
}

fn is_unversioned_get_or_head(method: &Method, headers: &HeaderMap) -> bool {
	matches!(*method, Method::GET | Method::HEAD)
		&& !http_cache::VERSION_HEADERS
			.iter()
			.any(|name| headers.contains_key(name))
		&& !requests_live_subscription(headers)
}

// An intermediary can combine repeated header lines. A proof batch is
// JSON, so none of its comma-separated strings is a bare live marker.
fn requests_live_subscription(headers: &HeaderMap) -> bool {
	use vorma_contract::contract::{COHERENCE_HEADER, COHERENCE_LIVE};
	headers.get_all(COHERENCE_HEADER).iter().any(|header| {
		header
			.as_bytes()
			.split(|byte| *byte == b',')
			.any(|part| part.trim_ascii() == COHERENCE_LIVE.as_bytes())
	})
}

fn page_contract<'a>(
	snapshot: &'a BuildSnapshot,
	contract_version: &'a HeaderValue,
) -> PageContract<'a> {
	PageContract {
		client_build_id: &snapshot.metadata.client_build_id,
		contract_version,
		runtime_version: snapshot
			.runtime_version
			.as_ref()
			.expect("a page has a browser build"),
	}
}

fn prepare_page_request(
	parts: &mut http::request::Parts,
	search_entries: &mut Vec<(String, String)>,
	transport: RequestTransport,
	contract: PageContract<'_>,
) -> Result<(PageRequestMode, PageAnswer), Response<VormaBody>> {
	let typed = matches!(transport, RequestTransport::TypedPage(_));
	let mode = match transport {
		RequestTransport::TypedPage(mode) => mode,
		RequestTransport::Ordinary => read_page_request_mode(search_entries).map_err(|()| {
			finalize_status(
				StatusCode::BAD_REQUEST,
				Some(ResponseContract::Page(contract)),
			)
		})?,
		RequestTransport::Api { .. } => unreachable!("an API request cannot dispatch a page"),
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
	if !typed
		&& let Some(RequestedBuild::Named(id)) = requested_build
		&& id != contract.client_build_id.as_str()
	{
		// A raw read naming only a build explicitly asks for that exact build.
		return Err(finalize_build_skew(contract));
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
fn read_requested_client_build_id(headers: &HeaderMap) -> Result<Option<&str>, ()> {
	let mut values = headers.get_all(CLIENT_BUILD_ID_HEADER).iter();
	match (values.next(), values.next()) {
		(None, _) => Ok(None),
		(Some(_), Some(_)) => Err(()),
		(Some(value), None) => match value.to_str() {
			Ok(id) if crate::build_output::is_visible_ascii(id) => Ok(Some(id)),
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
	middleware: PhaseResult,
	node: &'plan ApiEndpointNode<State>,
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
		#[cfg(feature = "coherence")]
		evidence: Default::default(),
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
		requires_server_read: node
			.kind
			.server_loader()
			.is_some_and(|loader| loader.server.rule.cache == crate::ResponseCachePolicy::NoStore),
	}
}

/// Every page request checks ownership against the entire matched chain.
/// The dedicated not-found view owns no search keys.
fn strict_search<State>(
	positions: &[ViewPosition<'_, State>],
	entries: &[(String, String)],
) -> Option<StrictSearch> {
	let first_strict = positions
		.iter()
		.position(|position| position.node.reject_unknown_search_params)?;
	let leaf = positions.last()?.node;
	let unknown = entries.iter().any(|(key, _)| {
		!leaf.search_owners.iter().any(|owner| {
			owner
				.search
				.as_ref()
				.is_some_and(|shape| shape.owns_query_key(key))
		}) && !leaf
			.client_only_search_owners
			.iter()
			.any(|owner| owner.shape.owns_query_key(key))
	});
	Some(StrictSearch {
		first: first_strict,
		label: HandlerLabel::ServerViewLoader(positions[first_strict].node.pattern),
		keys: if unknown {
			SearchKeys::Unknown
		} else {
			SearchKeys::Known
		},
	})
}

struct PageRespondInput<'session, 'plan, 'entries, State> {
	session: &'session RequestSession<'plan, State>,
	browser: &'plan BrowserBuildAssets,
	middleware: PhaseResult,
	positions: Vec<ViewPosition<'plan, State>>,
	not_found_node: Option<&'plan NotFoundViewNode<State>>,
	search_entries: &'entries [(String, String)],
	answer: PageAnswer,
}

struct RenderRouteSlot<'a> {
	#[cfg(feature = "coherence")]
	evidence: crate::coherence::Evidence,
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
	requires_server_read: bool,
}

struct RunViewPhaseInput<'session, 'plan, 'request, State> {
	session: &'session RequestSession<'plan, State>,
	browser: &'plan BrowserBuildAssets,
	phase: Vec<Option<PhaseInvocation>>,
	slots: &'request [RenderRouteSlot<'request>],
	contribution: Contribution,
	page_response: PageResponse,
	completed_status_override: Option<StatusCode>,
}

struct RenderPageInput<'session, 'plan, 'request, State> {
	session: &'session RequestSession<'plan, State>,
	browser: &'plan BrowserBuildAssets,
	slots: &'request [RenderRouteSlot<'request>],
	committed: Vec<Committed>,
	failed_position: Option<FailedPosition>,
	contribution: Contribution,
	page_response: PageResponse,
	complete_match: bool,
}

fn to_immediate_pack_wire<'a>(
	browser: &'a BrowserBuildAssets,
	shell_pattern: &'a str,
	crate::ImmediatePackId(id): crate::ImmediatePackId<'a>,
) -> ImmediatePackWire<'a> {
	let assets = &browser.immediate_packs[id];
	ImmediatePackWire {
		id,
		shell_pattern,
		import_url: &assets.import_url,
		dep_urls: assets.dep_urls.iter().map(String::as_str).collect(),
		css_bundle_urls: &assets.css_bundle_urls,
		styles: &assets.styles,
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
/// published file, passes on to the inner service. The inner service also
/// receives requests with a Vorma version header, a client build ID header,
/// or a live subscription marker so that it can check compatibility.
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
/// In development, the layer reads the build metadata for each `GET` or `HEAD`
/// with no Vorma version header, client build ID header, or live subscription
/// marker. The layer forwards the snapshot or read error in the request
/// extensions. [`AppService`] and [`MountedApp`] reuse the result while it
/// remains current.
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

/// The service that [`StaticPublicAssetsLayer`] makes. The inner service
/// controls readiness. Once Vorma identifies an asset, it releases any
/// unused reservation before opening the file.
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
		// Keep the ready service for this request. Its clone waits for the next.
		let clone = self.inner.clone();
		let mut inner = std::mem::replace(&mut self.inner, clone);
		if !is_unversioned_get_or_head(request.method(), request.headers()) {
			return async move {
				let can_select_asset =
					matches!(*request.method(), Method::GET | Method::HEAD | Method::POST);
				inner.call(request).await.map(|mut response| {
					if can_select_asset {
						http_cache::vary_on_routing_headers(response.headers_mut());
					}
					response.map(Either::Right)
				})
			}
			.boxed();
		}
		let build = Arc::clone(&self.build);
		async move {
			let read = build.read_snapshot(None).await;
			if let Ok(snapshot) = &read.result
				&& let Some(public_dir) = build.public_dir()
				&& let Some(file_name) =
					find_static_public_asset_file_name(snapshot, request.uri().path())
			{
				drop(inner);
				let mut response = serve_static_public_asset(
					public_dir,
					snapshot,
					request.method(),
					file_name,
					request.headers(),
				)
				.await;
				http_cache::vary_on_routing_headers(response.headers_mut());
				return Ok(response.map(Either::Left));
			}
			request
				.extensions_mut()
				.insert(RequestBuildSnapshot { build, read });
			inner.call(request).await.map(|mut response| {
				http_cache::vary_on_routing_headers(response.headers_mut());
				response.map(Either::Right)
			})
		}
		.boxed()
	}
}

/// The published hashed file under `asset_base_url`
/// that a request path names. `None` for any path outside the prefix, any path
/// that cannot be decoded, or any path that names no published file.
fn find_static_public_asset_file_name<'a>(
	snapshot: &'a BuildSnapshot,
	path: &str,
) -> Option<&'a str> {
	let browser = snapshot.metadata.browser()?;
	let encoded = path.strip_prefix(&browser.asset_path_prefix)?;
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
	public_dir: &Path,
	snapshot: &BuildSnapshot,
	method: &Method,
	file_name: &str,
	headers: &HeaderMap,
) -> Response<StaticPublicAssetBody> {
	debug_assert!(matches!(*method, Method::GET | Method::HEAD));
	let answer = match answer_static_public_asset_request(public_dir, file_name, method, headers)
		.await
	{
		Ok(answer) => answer,
		Err(error) => {
			let file_path = public_dir.join(file_name);
			tracing::error!(path = %file_path.display(), error = &error as &(dyn StdError + 'static), "Vorma could not read a static public asset");
			return create_status_response(method, StatusCode::INTERNAL_SERVER_ERROR);
		}
	};
	let mut response = Response::new(answer.body);
	*response.status_mut() = answer.status;
	let headers = response.headers_mut();
	if snapshot
		.metadata
		.browser()
		.is_some_and(|assets| assets.external_asset_origin)
	{
		headers.insert(
			http::header::ACCESS_CONTROL_ALLOW_ORIGIN,
			HeaderValue::from_static(vorma_contract::contract::PUBLIC_ASSET_ALLOW_ORIGIN),
		);
	}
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
	response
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
		let relative_path = primitives_rs::fs::RelativePath::new(&owned_name)
			.map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
		dir.open_file(&relative_path)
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
