//! What task middleware, server view loaders, and API endpoints receive. A context
//! holds request facts only; a handler contributes to the response through
//! its returned result. Every value that depends on the build comes from one
//! build snapshot, which a request keeps from start to finish, so its asset
//! URLs, build ID, critical CSS, and CSP sources always agree.

use std::sync::Arc;

use http::Method;
use http::request::Parts;
use primitives_rs::async_work::memoized_tasks::TaskScope;

use crate::build_output::{CspSources, StaticPublicAssets};
use crate::document::DocumentRules;
use crate::outcome::{ResolveTarget, ResponseTarget};
use crate::pattern::{ApiPatternParams, DecodedMatch, ParamDecodeError, ViewPatternParams};
use crate::{declarations::ApiEndpointKind, href::PageHrefs};

/// The request facts that every handler of one request shares.
#[derive(Clone)]
pub(crate) struct RequestFacts {
	pub(crate) conditional_request: crate::ConditionalRequest,
	pub(crate) checks: Arc<crate::access::Checks>,
	pub(crate) target_resolver: Arc<dyn ResolveTarget>,
	pub(crate) request_parts: Arc<Parts>,
	pub(crate) middleware_extensions: Arc<http::Extensions>,
	pub(crate) latest_known_client_build_id: String,
	pub(crate) static_public_assets: Arc<StaticPublicAssets>,
	pub(crate) kind: RequestKind,
}

/// What a request asks Vorma for.
#[derive(Clone)]
pub(crate) enum RequestKind {
	/// A page: its document, its navigation payload, or its asset preload list.
	Page {
		matched: MatchedPage,
		document_rules: Arc<DocumentRules>,
		/// The sources that Vorma's content in the page needs.
		csp_sources: Arc<CspSources>,
		mode: PageRequestMode,
	},
	/// An endpoint call.
	ApiEndpoint {
		matched: MatchedApiEndpoint,
		/// The browser build that `x-vorma-client-build-id` names, absent when
		/// the request has no such header.
		requested_client_build_id: Option<String>,
	},
}

/// What a page request asks for.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PageRequestMode {
	/// The rendered page. Vorma runs the page's task middleware and server loaders.
	Render(PageRenderMode),
	/// The page's asset preload list, available only with
	/// [`crate::AppBuilder::enable_asset_preloading`]. Vorma runs the page's
	/// task middleware and skips its server loaders.
	AssetPreload(RequestedBuild),
}

/// The representation of a rendered page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PageRenderMode {
	/// The page's HTML document, for a request without `vorma-json` or
	/// `vorma-assets`.
	Document,
	/// The page's navigation payload, for a request with `vorma-json`.
	NavPayload(RequestedBuild),
}

/// The build that a navigation payload request names in `vorma-json`, or that
/// an asset preload request names in `vorma-assets`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RequestedBuild {
	/// The browser client's build ID. A raw page request requires an exact
	/// build match. A typed page request can name another build if the
	/// protocol, page, and runtime versions match.
	Named(String),
	/// The value `_` requests a payload without specifying a build.
	Unnamed,
}

impl RequestKind {
	fn to_request_match(&self) -> RequestMatch {
		match self {
			Self::Page { matched, mode, .. } => RequestMatch::Page {
				matched: matched.clone(),
				mode: mode.clone(),
			},
			Self::ApiEndpoint { matched, .. } => RequestMatch::ApiEndpoint(matched.clone()),
		}
	}

	/// The build that the request names to handlers.
	fn requested_client_build_id(&self) -> Option<String> {
		match self {
			Self::Page {
				mode:
					PageRequestMode::Render(PageRenderMode::NavPayload(RequestedBuild::Named(id)))
					| PageRequestMode::AssetPreload(RequestedBuild::Named(id)),
				..
			} => Some(id.clone()),
			Self::Page {
				mode:
					PageRequestMode::Render(
						PageRenderMode::Document
						| PageRenderMode::NavPayload(RequestedBuild::Unnamed),
					)
					| PageRequestMode::AssetPreload(RequestedBuild::Unnamed),
				..
			} => None,
			Self::ApiEndpoint {
				requested_client_build_id,
				..
			} => requested_client_build_id.clone(),
		}
	}

	/// The CSP sources that handlers receive: the page's, and empty lists for
	/// an endpoint call, which has no inline content.
	fn to_csp_sources(&self) -> Arc<CspSources> {
		match self {
			Self::Page { csp_sources, .. } => Arc::clone(csp_sources),
			Self::ApiEndpoint { .. } => Arc::new(CspSources::default()),
		}
	}
}

/// The page or endpoint that Vorma matched for a request.
#[derive(Clone, Debug)]
pub enum RequestMatch {
	/// A page request, with its view pattern matches and requested representation mode.
	Page {
		/// The view pattern matches for this page, outermost first.
		matched: MatchedPage,
		/// The request can ask for an HTML document, a navigation payload, or an asset preload.
		mode: PageRequestMode,
	},
	/// An endpoint call.
	ApiEndpoint(MatchedApiEndpoint),
}

/// The view pattern matches that Vorma found for a page request, outermost first.
#[derive(Clone, Debug)]
pub struct MatchedPage {
	pub(crate) pattern_matches: Arc<[PatternMatch]>,
}

/// One matched view pattern: the pattern as written and the params and splat
/// values that it names.
#[derive(Clone, Debug)]
pub struct PatternMatch {
	pub(crate) pattern: String,
	pub(crate) decoded_match: Result<DecodedMatch, vorma_contract::PathWireError>,
}

impl PatternMatch {
	/// Creates a pattern match from its pattern as written, the decoded
	/// value of each named param, and the decoded values of its splat.
	pub fn new(
		pattern: impl Into<String>,
		params: Vec<(String, String)>,
		splat_values: Vec<String>,
	) -> Self {
		Self {
			pattern: pattern.into(),
			decoded_match: Ok(DecodedMatch::new(params, splat_values)),
		}
	}

	/// The matched pattern as written.
	pub fn pattern(&self) -> &str {
		&self.pattern
	}
}

impl MatchedPage {
	/// Creates the matched page of a request from its pattern matches,
	/// outermost first. A test uses it to build a handler context.
	pub fn new(pattern_matches: Vec<PatternMatch>) -> Self {
		Self {
			pattern_matches: pattern_matches.into(),
		}
	}

	/// Returns the typed params of the matching view, or `Ok(None)` when the
	/// page has no such view. A missing or invalid param returns [`ParamDecodeError`].
	pub fn find_params<Params: ViewPatternParams>(
		&self,
	) -> Result<Option<Params>, ParamDecodeError> {
		let pattern = Params::PATTERN;
		self.pattern_matches
			.iter()
			.find(|pattern_match| pattern_match.pattern == pattern)
			.map(|pattern_match| Params::from_decoded_match(pattern_match.decoded_match.clone()?))
			.transpose()
	}

	/// The pattern matches, outermost first.
	pub fn pattern_matches(&self) -> impl Iterator<Item = &PatternMatch> {
		self.pattern_matches.iter()
	}
}

/// The API endpoint that Vorma matched for a request.
#[derive(Clone, Debug)]
pub struct MatchedApiEndpoint {
	/// Revision of this operation, independent of shared reply semantics.
	pub semantic_revision: Option<std::num::NonZeroU64>,
	/// The selected endpoint contract, including for ordinary callers.
	pub version: http::HeaderValue,
	/// The selected endpoint's admission and cache requirements.
	pub request_policy: crate::EndpointRequestPolicy,
	/// How the endpoint returns its output.
	pub response_kind: crate::ApiEndpointResponseKind,
	/// An untrusted replay cursor supplied by a stream consumer. Middleware can
	/// inspect malformed input before Vorma enforces the selected transport.
	pub last_event_id: Result<Option<String>, crate::InvalidLastEventId>,
	/// How the browser treats a call to the endpoint.
	pub kind: ApiEndpointKind,
	/// The endpoint's declared method. A `HEAD` request has the method `GET`.
	pub method: Method,
	/// The endpoint's pattern as written.
	pub pattern: &'static str,
	pub(crate) decoded_match: Result<DecodedMatch, vorma_contract::PathWireError>,
}

impl MatchedApiEndpoint {
	/// Creates the matched endpoint of a request from its kind, declared
	/// method, pattern as written, the decoded value of each named param, and
	/// the decoded values of its splat. A test uses it to build a handler
	/// context.
	pub fn new(
		kind: ApiEndpointKind,
		method: Method,
		version: http::HeaderValue,
		pattern: &'static str,
		params: Vec<(String, String)>,
		splat_values: Vec<String>,
	) -> Self {
		Self {
			response_kind: crate::ApiEndpointResponseKind::Json,
			version,
			request_policy: crate::EndpointRequestPolicy::default(),
			semantic_revision: None,
			last_event_id: Ok(None),
			kind,
			method,
			pattern,
			decoded_match: Ok(DecodedMatch::new(params, splat_values)),
		}
	}

	/// Returns this endpoint’s typed params, or `Ok(None)` for a different
	/// pattern. A missing or invalid param returns [`ParamDecodeError`].
	pub fn find_params<Params: ApiPatternParams>(
		&self,
	) -> Result<Option<Params>, ParamDecodeError> {
		(Params::PATTERN == self.pattern)
			.then(|| Params::from_decoded_match(self.decoded_match.clone()?))
			.transpose()
	}
}

/// What task middleware receives.
pub struct TaskMiddlewareCtx<State> {
	/// The state of the task runtime that the application gave to
	/// [`crate::LoadedApp::service`].
	pub state: Arc<State>,
	/// The request's method, URI, headers, and extensions. Vorma reads the
	/// body itself.
	///
	/// For a page request, the URI omits Vorma's transport parameters,
	/// `vorma-json` and `vorma-assets`, so that a link built from it opens the
	/// page as a document even when the request is a client navigation's data
	/// request or an asset preload request.
	/// The method, the path, the headers, and the extensions are as they
	/// arrived, and the host server still sees the raw request. For an
	/// endpoint call, the URI is as it arrived.
	pub request_parts: Arc<Parts>,
	/// The request's task scope. Vorma starts a fresh scope when it binds
	/// an authorized caller after middleware.
	pub task_ctx: TaskScope<State>,
	/// Each static public asset's published URL by its source file name.
	pub static_public_assets: Arc<StaticPublicAssets>,
	/// Turns page targets into hrefs.
	pub page_hrefs: PageHrefs,
	/// The sources that Vorma's own content needs for each Content-Security-Policy
	/// directive. The lists are empty for an endpoint call.
	pub csp_sources: Arc<CspSources>,
	/// The build that this server uses for the response: the latest build
	/// that it knows of.
	pub latest_known_client_build_id: String,
	/// The browser build on an endpoint call, navigation request, or asset
	/// preload request. This field is `None` when the request names no build,
	/// including document requests and requests with `vorma-json=_` or
	/// `vorma-assets=_`. See [`AppService`](crate::AppService).
	pub requested_client_build_id: Option<String>,
	/// The page or endpoint that Vorma matched for this request. Middleware
	/// runs after the match and before any loader or endpoint starts.
	pub request_match: RequestMatch,
}

impl<State> TaskMiddlewareCtx<State> {
	/// Reads a typed request-scoped extension placed on the incoming request
	/// by the host server or an outer Tower layer.
	pub fn extension<Value: Send + Sync + 'static>(&self) -> Option<&Value> {
		self.request_parts.extensions.get::<Value>()
	}
}

/// What a server view loader receives.
pub struct ServerViewLoaderCtx<State, Params, Input, G = ()> {
	/// The grant from this operation's access policy. Public operations receive `()`.
	pub grant: G,
	/// The state of the task runtime that the application gave to
	/// [`crate::LoadedApp::service`].
	pub state: Arc<State>,
	/// The loader's decoded pattern params.
	pub params: Params,
	/// The loader's decoded search input.
	pub input: Input,
	/// The loader's pattern as written.
	pub pattern: &'static str,
	/// All view patterns that matched this page, from the outermost view to the innermost.
	pub matched_page: MatchedPage,
	/// The requested representation. Use it for response headers. Loaders must
	/// return consistent application data for equivalent document and navigation requests.
	pub page_render_mode: PageRenderMode,
	/// The request's method, URI, headers, and extensions.
	///
	/// The URI omits Vorma's transport parameters, `vorma-json` and
	/// `vorma-assets`, so that a link built from it opens the page as a document
	/// even when the request is a client navigation's data request. The method, the path, the
	/// headers, and the extensions are as they arrived, and the host server
	/// still sees the raw request.
	pub request_parts: Arc<Parts>,
	/// Typed request-scoped values attached by [`crate::TaskMiddleware`] via
	/// [`Continue::set_extension`](crate::Continue::set_extension).
	pub middleware_extensions: Arc<http::Extensions>,
	/// The request's task scope. Vorma starts a fresh scope when it binds
	/// an authorized caller after middleware.
	pub task_ctx: TaskScope<State>,
	/// Each static public asset's published URL by its source file name.
	pub static_public_assets: Arc<StaticPublicAssets>,
	/// Turns page targets into hrefs.
	pub page_hrefs: PageHrefs,
	/// The sources that Vorma's own content needs for each Content-Security-Policy
	/// directive.
	pub csp_sources: Arc<CspSources>,
	/// The build that this server uses for the response.
	pub latest_known_client_build_id: String,
}

impl<State, Params, Input, G> ServerViewLoaderCtx<State, Params, Input, G> {
	/// Reads a typed request-scoped extension contributed by task middleware
	/// (`Continue::set_extension`), falling back to the incoming request's
	/// extensions (`request_parts.extensions`).
	pub fn extension<Value: Send + Sync + 'static>(&self) -> Option<&Value> {
		self.middleware_extensions
			.get::<Value>()
			.or_else(|| self.request_parts.extensions.get::<Value>())
	}
}

/// What a dedicated not-found view loader receives.
pub struct ServerNotFoundLoaderCtx<State, G = ()> {
	/// The grant from this operation's access policy. Public operations receive `()`.
	pub grant: G,
	/// The state of the task runtime that the application gave to
	/// [`crate::LoadedApp::service`] or [`crate::LoadedApp::not_found_service`].
	pub state: Arc<State>,
	/// All view positions rendered for this not-found response, outermost first.
	pub matched_page: MatchedPage,
	/// The requested representation. Use it for response headers. Loaders must
	/// return consistent application data for equivalent document and navigation requests.
	pub page_render_mode: PageRenderMode,
	/// The request's method, URI, headers, and extensions.
	///
	/// The URI omits Vorma's transport parameters, `vorma-json` and
	/// `vorma-assets`, so that a link built from it opens the page as a document
	/// even when the request is a client navigation's data request.
	pub request_parts: Arc<Parts>,
	/// Typed request-scoped values attached by [`crate::TaskMiddleware`] via
	/// [`Continue::set_extension`](crate::Continue::set_extension).
	pub middleware_extensions: Arc<http::Extensions>,
	/// The request's task scope. Vorma starts a fresh scope when it binds
	/// an authorized caller after middleware.
	pub task_ctx: TaskScope<State>,
	/// Each static public asset's published URL by its source file name.
	pub static_public_assets: Arc<StaticPublicAssets>,
	/// Turns page targets into hrefs.
	pub page_hrefs: PageHrefs,
	/// The sources that Vorma's own content needs for each Content-Security-Policy
	/// directive.
	pub csp_sources: Arc<CspSources>,
	/// The build that this server uses for the response.
	pub latest_known_client_build_id: String,
}

impl<State, G> ServerNotFoundLoaderCtx<State, G> {
	/// Reads a typed request-scoped extension contributed by task middleware
	/// (`Continue::set_extension`), falling back to the incoming request's
	/// extensions (`request_parts.extensions`).
	pub fn extension<Value: Send + Sync + 'static>(&self) -> Option<&Value> {
		self.middleware_extensions
			.get::<Value>()
			.or_else(|| self.request_parts.extensions.get::<Value>())
	}
}

/// What an API endpoint receives.
pub struct ApiEndpointCtx<State, Params, Input, G = ()> {
	/// Verified request and middleware metadata for conditional GETs.
	/// In direct handler tests use the default to require the full output.
	pub conditional_request: crate::ConditionalRequest,
	/// The grant from this operation's access policy. Public operations receive `()`.
	pub grant: G,
	/// The exact declared version selected for this request.
	pub version: http::HeaderValue,
	/// The selected endpoint's admission and cache requirements.
	pub request_policy: crate::EndpointRequestPolicy,
	/// Untrusted replay cursor on a stream request. Validate its meaning and authority before use.
	pub last_event_id: Option<String>,
	/// The state of the task runtime that the application gave to
	/// [`crate::LoadedApp::service`].
	pub state: Arc<State>,
	/// The endpoint's decoded params.
	pub params: Params,
	/// The endpoint's decoded input.
	pub input: Input,
	/// The endpoint's pattern as written.
	pub pattern: &'static str,
	/// The request's method, URI, headers, and extensions. Vorma reads the
	/// body itself.
	pub request_parts: Arc<Parts>,
	/// Typed request-scoped values attached by [`crate::TaskMiddleware`] via
	/// [`Continue::set_extension`](crate::Continue::set_extension).
	pub middleware_extensions: Arc<http::Extensions>,
	/// The request's task scope. Vorma starts a fresh scope when it binds
	/// an authorized caller after middleware.
	pub task_ctx: TaskScope<State>,
	/// Each static public asset's published URL by its source file name.
	pub static_public_assets: Arc<StaticPublicAssets>,
	/// Turns page targets into hrefs.
	pub page_hrefs: PageHrefs,
	/// The build that this server uses for the response.
	pub latest_known_client_build_id: String,
	/// The build that the request names, if any.
	pub requested_client_build_id: Option<String>,
}

impl<State, Params, Input, G> ApiEndpointCtx<State, Params, Input, G> {
	/// Reads a typed request-scoped extension contributed by task middleware
	/// (`Continue::set_extension`), falling back to the incoming request's
	/// extensions (`request_parts.extensions`).
	pub fn extension<Value: Send + Sync + 'static>(&self) -> Option<&Value> {
		self.middleware_extensions
			.get::<Value>()
			.or_else(|| self.request_parts.extensions.get::<Value>())
	}
}

impl RequestFacts {
	fn to_page_hrefs(&self) -> PageHrefs {
		PageHrefs::new(self.target_resolver.clone())
	}

	/// What the request's response renders.
	pub(crate) fn response_target(&self) -> ResponseTarget<'_> {
		match &self.kind {
			RequestKind::Page { document_rules, .. } => ResponseTarget::Page { document_rules },
			RequestKind::ApiEndpoint { .. } => ResponseTarget::ApiEndpoint,
		}
	}

	pub(crate) fn to_task_middleware_ctx<State>(
		&self,
		state: Arc<State>,
		task_ctx: TaskScope<State>,
	) -> TaskMiddlewareCtx<State> {
		TaskMiddlewareCtx {
			state,
			request_parts: Arc::clone(&self.request_parts),
			task_ctx,
			static_public_assets: Arc::clone(&self.static_public_assets),
			page_hrefs: self.to_page_hrefs(),
			csp_sources: self.kind.to_csp_sources(),
			latest_known_client_build_id: self.latest_known_client_build_id.clone(),
			requested_client_build_id: self.kind.requested_client_build_id(),
			request_match: self.kind.to_request_match(),
		}
	}

	pub(crate) fn to_server_view_loader_ctx<State, Params, Input, G>(
		&self,
		handler_facts: HandlerFacts<State, Params, Input, G>,
	) -> ServerViewLoaderCtx<State, Params, Input, G> {
		let RequestKind::Page {
			matched,
			mode: PageRequestMode::Render(mode),
			csp_sources,
			..
		} = &self.kind
		else {
			unreachable!("only a rendered page request invokes server view loaders");
		};
		ServerViewLoaderCtx {
			grant: handler_facts.grant,
			matched_page: matched.clone(),
			page_render_mode: mode.clone(),
			state: handler_facts.state,
			params: handler_facts.params,
			input: handler_facts.input,
			pattern: handler_facts.pattern,
			request_parts: Arc::clone(&self.request_parts),
			middleware_extensions: Arc::clone(&self.middleware_extensions),
			task_ctx: handler_facts.task_ctx,
			static_public_assets: Arc::clone(&self.static_public_assets),
			page_hrefs: self.to_page_hrefs(),
			csp_sources: Arc::clone(csp_sources),
			latest_known_client_build_id: self.latest_known_client_build_id.clone(),
		}
	}

	pub(crate) fn to_server_not_found_loader_ctx<State, G>(
		&self,
		grant: G,
		state: Arc<State>,
		task_ctx: TaskScope<State>,
	) -> ServerNotFoundLoaderCtx<State, G> {
		let RequestKind::Page {
			matched,
			mode: PageRequestMode::Render(mode),
			csp_sources,
			..
		} = &self.kind
		else {
			unreachable!("only a rendered page request invokes a not-found view loader");
		};
		ServerNotFoundLoaderCtx {
			grant,
			matched_page: matched.clone(),
			page_render_mode: mode.clone(),
			state,
			request_parts: Arc::clone(&self.request_parts),
			middleware_extensions: Arc::clone(&self.middleware_extensions),
			task_ctx,
			static_public_assets: Arc::clone(&self.static_public_assets),
			page_hrefs: self.to_page_hrefs(),
			csp_sources: Arc::clone(csp_sources),
			latest_known_client_build_id: self.latest_known_client_build_id.clone(),
		}
	}

	pub(crate) fn to_api_endpoint_ctx<State, Params, Input, G>(
		&self,
		handler_facts: HandlerFacts<State, Params, Input, G>,
	) -> ApiEndpointCtx<State, Params, Input, G> {
		let RequestKind::ApiEndpoint { matched, .. } = &self.kind else {
			unreachable!("endpoint context requires an endpoint request")
		};
		ApiEndpointCtx {
			conditional_request: self.conditional_request.clone(),
			grant: handler_facts.grant,
			version: matched.version.clone(),
			request_policy: matched.request_policy,
			last_event_id: matched
				.last_event_id
				.clone()
				.expect("validated stream cursor"),
			state: handler_facts.state,
			params: handler_facts.params,
			input: handler_facts.input,
			pattern: handler_facts.pattern,
			request_parts: Arc::clone(&self.request_parts),
			middleware_extensions: Arc::clone(&self.middleware_extensions),
			task_ctx: handler_facts.task_ctx,
			static_public_assets: Arc::clone(&self.static_public_assets),
			page_hrefs: self.to_page_hrefs(),
			latest_known_client_build_id: self.latest_known_client_build_id.clone(),
			requested_client_build_id: self.kind.requested_client_build_id(),
		}
	}
}

/// The facts of one server view loader or API endpoint invocation that differ by handler.
pub(crate) struct HandlerFacts<State, Params, Input, G> {
	pub(crate) grant: G,
	pub(crate) state: Arc<State>,
	pub(crate) params: Params,
	pub(crate) input: Input,
	pub(crate) pattern: &'static str,
	pub(crate) task_ctx: TaskScope<State>,
}
