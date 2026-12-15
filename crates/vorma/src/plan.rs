//! The request plan: one build's client views and the application's
//! declarations compiled into matchers. One nested matcher covers every view
//! position that has a loader, a client view, or both. One flat matcher per
//! method covers endpoints, and one flat matcher per task middleware covers
//! its own patterns.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use http::Method;
use primitives_rs::path_matcher::{
	FlatMatcher, FlatPattern, NestedMatcher, NestedPattern, Pattern, PatternComparison, Segment,
	compare_matching_patterns, patterns_can_match_one_path,
};
use vorma_contract::contract::{
	INDEX_SEGMENT, ImmediatePackContract, ImmediatePackMetadata, SPLAT_SEGMENT, TransitionMode,
};
use vorma_contract::search::{ChainSearchOwner, SearchOwnerKind, find_chain_search_collisions};
use vorma_contract::wire::PackResolution;
use vorma_contract::{
	PathWireError, compile_api_pattern, compile_view_pattern, decode_path_segment,
};

use crate::build_output::{
	BuildAssets, BuildOutputError, BuildSnapshot, ClientModule, RuntimeMode,
};
use crate::declarations::{
	ApiEndpoint, ApiEndpointInputKind, ApiEndpointKind, FormInputLimits, ImmediatePackDeclaration,
	MiddlewarePatternFilter, NotFoundView, NotFoundViewKind, ServerNotFoundLoader,
	ServerViewLoader, TaskMiddleware, View, ViewDeclarationKind,
};
use crate::pattern::DecodedMatch;
use crate::search::SearchShape;

/// The application's declarations, shared by every plan.
pub(crate) struct Declarations<State> {
	pub(crate) task_middlewares: Vec<TaskMiddleware<State>>,
	pub(crate) views: Vec<View<State>>,
	pub(crate) not_found_view: Option<NotFoundView<State>>,
	pub(crate) api_endpoints: Vec<ApiEndpoint<State>>,
	pub(crate) immediate_packs: Vec<ImmediatePackDeclaration>,
}

/// Compiled dedicated in-layout not-found view node.
pub(crate) struct NotFoundViewNode<State> {
	pub(crate) kind: NotFoundViewNodeKind<State>,
}

/// What defines a compiled not-found view position.
pub(crate) enum NotFoundViewNodeKind<State> {
	ServerLoader(Arc<ServerNotFoundLoader<State>>),
	ClientView(ClientModule),
	ServerLoaderAndClientView {
		server_loader: Arc<ServerNotFoundLoader<State>>,
		client_view_module: ClientModule,
	},
}

impl<State> NotFoundViewNode<State> {
	pub(crate) fn server_loader(&self) -> Option<&Arc<ServerNotFoundLoader<State>>> {
		match &self.kind {
			NotFoundViewNodeKind::ServerLoader(server_loader)
			| NotFoundViewNodeKind::ServerLoaderAndClientView { server_loader, .. } => Some(server_loader),
			NotFoundViewNodeKind::ClientView(_) => None,
		}
	}

	pub(crate) fn client_view_module(&self) -> Option<&ClientModule> {
		match &self.kind {
			NotFoundViewNodeKind::ClientView(module)
			| NotFoundViewNodeKind::ServerLoaderAndClientView {
				client_view_module: module,
				..
			} => Some(module),
			NotFoundViewNodeKind::ServerLoader(_) => None,
		}
	}
}

/// A server view loader with its server handler metadata and search shape.
pub(crate) struct ServerViewLoaderNode<State> {
	pub(crate) pattern: &'static str,
	location: &'static std::panic::Location<'static>,
	pub(crate) server: ServerViewLoader<State>,
	pub(crate) search: Option<SearchShape>,
}

/// A view's validated client-only search contract.
pub(crate) struct ClientOnlySearchNode {
	pub(crate) pattern: &'static str,
	pub(crate) shape: SearchShape,
	pub(crate) is_search_input_valid_fn: fn(serde_json::Value) -> bool,
}

/// One view: a loader, a client definition, or both. A view that defines no
/// explicit component, such as one with a loader and no client definition or a
/// client definition without a `component`, is a pass-through view: the client
/// renders its child in its place.
pub(crate) struct ViewNode<State> {
	pub(crate) packs: Vec<String>,
	/// The authored identity exposed to application and browser code.
	pub(crate) pattern: &'static str,
	pub(crate) compiled_pattern: NestedPattern,
	pub(crate) guaranteed_prefix_length: usize,
	pub(crate) kind: ViewKind<State>,
	/// The loaders at and above this position with search fields that compose
	/// into its input, outermost first.
	pub(crate) search_owners: Vec<Arc<ServerViewLoaderNode<State>>>,
	/// Validated client-only search contract declared on this view position.
	pub(crate) client_only_search: Option<Arc<ClientOnlySearchNode>>,
	/// The client-only search contracts at and above this position, outermost first.
	pub(crate) client_only_search_owners: Vec<Arc<ClientOnlySearchNode>>,
	/// Whether requests matching this view (or its descendants) reject unknown
	/// query parameter keys with HTTP 400.
	pub(crate) reject_unknown_search_params: bool,
	/// Navigation transition mode declared for this view.
	pub(crate) transition_mode: TransitionMode,
}

/// What defines a view position.
pub(crate) enum ViewKind<State> {
	/// A server view loader without a view module in the build.
	ServerLoader(Arc<ServerViewLoaderNode<State>>),
	/// A view module of the build without a server view loader.
	ClientView(ClientModule),
	/// A server view loader and the build's view module of its pattern.
	ServerLoaderAndClientView {
		server_loader: Arc<ServerViewLoaderNode<State>>,
		client_view_module: ClientModule,
	},
}

impl<State> ViewKind<State> {
	pub(crate) fn server_loader(&self) -> Option<&Arc<ServerViewLoaderNode<State>>> {
		match self {
			Self::ServerLoader(server_loader)
			| Self::ServerLoaderAndClientView { server_loader, .. } => Some(server_loader),
			Self::ClientView(_) => None,
		}
	}

	pub(crate) fn client_view_module(&self) -> Option<&ClientModule> {
		match self {
			Self::ClientView(client_view_module)
			| Self::ServerLoaderAndClientView {
				client_view_module, ..
			} => Some(client_view_module),
			Self::ServerLoader(_) => None,
		}
	}
}

pub(crate) struct ApiEndpointNode<State> {
	pub(crate) compiled_pattern: FlatPattern,
	pub(crate) declaration: ApiEndpoint<State>,
	pub(crate) input: ApiEndpointInputPlan,
}

/// How Vorma reads an endpoint's input.
pub(crate) enum ApiEndpointInputPlan {
	/// The endpoint reads no input.
	None,
	/// A `GET` endpoint reads the query with this search shape.
	Search(SearchShape),
	/// The endpoint reads a JSON body.
	Json,
	/// The endpoint reads a form body with these limits.
	FormData(FormInputLimits),
}

impl<State> ApiEndpointNode<State> {
	pub(crate) fn search_shape(&self) -> Option<&SearchShape> {
		match &self.input {
			ApiEndpointInputPlan::Search(shape) => Some(shape),
			ApiEndpointInputPlan::None
			| ApiEndpointInputPlan::Json
			| ApiEndpointInputPlan::FormData(_) => None,
		}
	}
}

pub(crate) struct MiddlewareNode<State> {
	pub(crate) declaration: TaskMiddleware<State>,
	/// The patterns that the middleware lists, joined with spaces, as its
	/// reports name them.
	pub(crate) pattern: Arc<str>,
	paths: MiddlewarePaths,
}

/// The request paths that task middleware runs for.
enum MiddlewarePaths {
	/// Every path, because the middleware lists no patterns.
	Every,
	/// The paths that match one of the middleware's patterns.
	Matching(FlatMatcher<()>),
}

/// One matched view position and the params and splat values of its own pattern.
pub(crate) struct ViewPosition<'plan, State> {
	pub(crate) node: &'plan ViewNode<State>,
	pub(crate) decoded_match: DecodedMatch,
}

/// The target of a request that matches a Vorma pattern.
pub(crate) enum ClassifiedRequest<'plan, State> {
	ApiEndpoint {
		node: &'plan ApiEndpointNode<State>,
		decoded_match: DecodedMatch,
	},
	/// Outermost to innermost.
	View {
		positions: Vec<ViewPosition<'plan, State>>,
	},
}

pub(crate) struct ServingPlan<State> {
	pub(crate) snapshot: Arc<BuildSnapshot>,
	view_nodes: Vec<ViewNode<State>>,
	view_matcher: NestedMatcher<usize>,
	view_by_authored_pattern: HashMap<&'static str, usize>,
	pub(crate) not_found_view: Option<NotFoundViewNode<State>>,
	api_endpoint_nodes: Vec<ApiEndpointNode<State>>,
	api_endpoint_matchers: HashMap<Method, FlatMatcher<usize>>,
	api_endpoint_by_method_and_pattern: HashMap<(Method, &'static str), usize>,
	middleware: Vec<MiddlewareNode<State>>,
}

/// The plan for the current build, shared by the handler and the loaded app.
/// In development, a new build gets a new plan when the handler first sees it.
pub(crate) struct CurrentServingPlan<State>(ServingPlanSource<State>);

enum ServingPlanSource<State> {
	Production(Arc<ServingPlan<State>>),
	Development {
		declarations: Declarations<State>,
		state: Mutex<PlanState<State>>,
	},
}

enum PlanState<State> {
	/// The latest build that a request read has this plan.
	Ready { plan: Arc<ServingPlan<State>> },
	/// The latest build that a request read cannot be served. `plan` is the
	/// plan of the build before it.
	Rejected {
		plan: Arc<ServingPlan<State>>,
		rejection: BuildRejection,
	},
}

/// The latest development build that the application service inspected could not be read or planned.
#[derive(Clone, Debug)]
pub struct UnavailableBuildError {
	cause: Arc<dyn std::error::Error + Send + Sync>,
}

impl fmt::Display for UnavailableBuildError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			formatter,
			"Vorma rejects the latest development build: {}",
			self.cause
		)
	}
}

impl std::error::Error for UnavailableBuildError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		Some(self.cause.as_ref())
	}
}

/// Why the latest development build cannot be served.
enum BuildRejection {
	/// Its metadata cannot be read.
	Build(Arc<BuildOutputError>),
	/// It cannot form a plan. The snapshot and the error are kept so that
	/// Vorma neither plans nor reports the same snapshot again.
	ServingPlan {
		snapshot: Arc<BuildSnapshot>,
		error: Arc<ServingPlanError>,
	},
}

impl<State> PlanState<State> {
	fn plan(&self) -> &Arc<ServingPlan<State>> {
		match self {
			Self::Ready { plan } | Self::Rejected { plan, .. } => plan,
		}
	}
}

impl<State: Send + Sync + 'static> CurrentServingPlan<State> {
	pub(crate) fn new(plan: Arc<ServingPlan<State>>, declarations: Declarations<State>) -> Self {
		Self(match plan.snapshot.metadata.runtime_mode() {
			Some(RuntimeMode::Dev) => ServingPlanSource::Development {
				declarations,
				state: Mutex::new(PlanState::Ready { plan }),
			},
			Some(RuntimeMode::Prod) | None => ServingPlanSource::Production(plan),
		})
	}

	/// The plan of the latest build that a request read, or the reason that
	/// Vorma rejects that build.
	pub(crate) fn read_serving_plan(
		&self,
	) -> Result<Arc<ServingPlan<State>>, UnavailableBuildError> {
		let state = match &self.0 {
			ServingPlanSource::Production(plan) => return Ok(Arc::clone(plan)),
			ServingPlanSource::Development { state, .. } => {
				state.lock().unwrap_or_else(PoisonError::into_inner)
			}
		};
		match &*state {
			PlanState::Ready { plan } => Ok(Arc::clone(plan)),
			PlanState::Rejected {
				rejection: BuildRejection::Build(error),
				..
			} => Err(UnavailableBuildError {
				cause: error.clone(),
			}),
			PlanState::Rejected {
				rejection: BuildRejection::ServingPlan { error, .. },
				..
			} => Err(UnavailableBuildError {
				cause: error.clone(),
			}),
		}
	}

	/// The plan for `snapshot`: the current plan when it was compiled from
	/// that snapshot, and otherwise a new plan, which becomes the current one.
	/// A snapshot that cannot form a plan is reported to the log once, and
	/// later calls with the same snapshot return the same error.
	pub(crate) fn update(
		&self,
		build: Result<Arc<BuildSnapshot>, Arc<BuildOutputError>>,
	) -> Option<Arc<ServingPlan<State>>> {
		let (mut state, declarations) = match &self.0 {
			ServingPlanSource::Production(plan) => return Some(Arc::clone(plan)),
			ServingPlanSource::Development {
				state,
				declarations,
			} => (
				state.lock().unwrap_or_else(PoisonError::into_inner),
				declarations,
			),
		};
		let snapshot = match build {
			Ok(snapshot) => snapshot,
			Err(error) => {
				*state = PlanState::Rejected {
					plan: Arc::clone(state.plan()),
					rejection: BuildRejection::Build(error),
				};
				return None;
			}
		};
		if Arc::ptr_eq(&state.plan().snapshot, &snapshot) {
			let plan = Arc::clone(state.plan());
			if matches!(*state, PlanState::Rejected { .. }) {
				*state = PlanState::Ready {
					plan: Arc::clone(&plan),
				};
			}
			return Some(plan);
		}
		if let PlanState::Rejected {
			rejection: BuildRejection::ServingPlan {
				snapshot: failed, ..
			},
			..
		} = &*state
			&& Arc::ptr_eq(failed, &snapshot)
		{
			return None;
		}
		match ServingPlan::compile(declarations, Arc::clone(&snapshot)) {
			Ok(plan) => {
				let plan = Arc::new(plan);
				*state = PlanState::Ready {
					plan: Arc::clone(&plan),
				};
				Some(plan)
			}
			Err(error) => {
				tracing::error!(error = %error, "Vorma could not plan the new build");
				let error = Arc::new(error);
				*state = PlanState::Rejected {
					plan: Arc::clone(state.plan()),
					rejection: BuildRejection::ServingPlan { snapshot, error },
				};
				None
			}
		}
	}
}

/// The declarations or the build's client views cannot form a plan.
#[derive(Debug)]
pub(crate) struct ServingPlanError {
	pub(crate) problems: Vec<String>,
}

impl fmt::Display for ServingPlanError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str("the Vorma app's declarations are invalid:")?;
		for problem in &self.problems {
			write!(formatter, "\n- {problem}")?;
		}
		Ok(())
	}
}

impl std::error::Error for ServingPlanError {}

/// Methods that an endpoint may declare. A `HEAD` request is answered as the
/// `GET` request for its URL.
fn is_api_endpoint_method(method: &Method) -> bool {
	[
		Method::GET,
		Method::POST,
		Method::PUT,
		Method::PATCH,
		Method::DELETE,
		Method::OPTIONS,
	]
	.contains(method)
}

struct MiddlewareFilterCheck<'a> {
	middleware_index: usize,
	authored: &'a str,
	is_subtree: bool,
	compiled: Vec<FlatPattern>,
}

fn compile_endpoints<State>(
	declarations: &[ApiEndpoint<State>],
	problems: &mut Vec<String>,
) -> Vec<ApiEndpointNode<State>> {
	let mut endpoints = Vec::new();
	for declaration in declarations {
		let describe_declaration = || declaration.describe();
		if !is_api_endpoint_method(&declaration.method) {
			problems.push(format!(
				"{}: {} is not an endpoint method",
				describe_declaration(),
				declaration.method
			));
			continue;
		}
		if declaration.kind == ApiEndpointKind::Mutation && declaration.method == Method::GET {
			problems.push(format!(
				"{}: a mutation endpoint cannot use GET because GET must be safe",
				describe_declaration()
			));
			continue;
		}
		if !crate::declarations::endpoint_requires_cross_origin_protection(
			declaration.kind,
			&declaration.method,
		) && declaration.dangerous_allow_cross_origin
		{
			problems.push(format!(
				"{}: dangerous_allow_cross_origin applies only to a mutation or non-safe-method endpoint",
				describe_declaration()
			));
		}
		if declaration.reject_unknown_search_params && declaration.method != Method::GET {
			problems.push(format!(
				"{}: reject_unknown_search_params applies only to GET endpoints",
				describe_declaration()
			));
		}
		let input_kind = match (declaration.determine_input_kind_fn)(&declaration.method) {
			Ok(input_kind) => input_kind,
			Err(problem) => {
				problems.push(format!("{}: {problem}", describe_declaration()));
				continue;
			}
		};
		if input_kind != ApiEndpointInputKind::FormData && declaration.form_input_limits.is_some() {
			problems.push(format!(
				"{}: set_form_input_limits applies only to an endpoint with FormInput input, and this endpoint has no form input",
				describe_declaration()
			));
		}
		let input = match input_kind {
			ApiEndpointInputKind::None => ApiEndpointInputPlan::None,
			ApiEndpointInputKind::Json => ApiEndpointInputPlan::Json,
			ApiEndpointInputKind::Search => match (declaration.derive_search_shape_fn)() {
				Ok(search) => ApiEndpointInputPlan::Search(search),
				Err(error) => {
					problems.push(format!(
						"{}: its search input {error}",
						describe_declaration()
					));
					continue;
				}
			},
			ApiEndpointInputKind::FormData => match &declaration.form_input_limits {
				Some(limits) => ApiEndpointInputPlan::FormData(limits.clone()),
				None => {
					problems.push(format!(
						"{}: an endpoint with FormInput input must state its form limits with set_form_input_limits",
						describe_declaration()
					));
					continue;
				}
			},
		};
		match compile_api_pattern(declaration.pattern) {
			Ok(compiled_pattern) => endpoints.push(ApiEndpointNode {
				compiled_pattern,
				declaration: declaration.clone(),
				input,
			}),
			Err(error) => problems.push(format!("{}: {error}", describe_declaration())),
		}
	}
	endpoints
}

fn compile_middlewares<'a, State>(
	declarations: &'a [TaskMiddleware<State>],
	problems: &mut Vec<String>,
) -> (Vec<MiddlewareNode<State>>, Vec<MiddlewareFilterCheck<'a>>) {
	let splat_suffix = format!("/{SPLAT_SEGMENT}");
	let mut middleware = Vec::new();
	let mut middleware_patterns = Vec::new();
	for (middleware_index, declaration) in declarations.iter().enumerate() {
		let paths = match &declaration.patterns {
			None => Some(MiddlewarePaths::Every),
			Some(filters) => {
				let mut registered: Vec<(String, FlatPattern)> = Vec::new();
				for filter in filters {
					match filter {
						MiddlewarePatternFilter::Exact(pattern) => {
							match compile_api_pattern(pattern) {
								Ok(compiled) => {
									middleware_patterns.push(MiddlewareFilterCheck {
										middleware_index,
										authored: pattern.as_str(),
										is_subtree: false,
										compiled: vec![compiled.clone()],
									});
									registered.push((pattern.clone(), compiled));
								}
								Err(error) => problems.push(format!(
									"{}, pattern {pattern:?}: {error}",
									declaration.describe()
								)),
							}
						}
						MiddlewarePatternFilter::Subtree(prefix) => {
							if prefix.ends_with(&splat_suffix) {
								problems.push(format!(
									"{}, subtree {prefix:?}: pass the subtree prefix without a trailing `{splat_suffix}` (set_subtrees already covers both the prefix and its descendants)",
									declaration.describe()
								));
								continue;
							}
							let normalized = match prefix.strip_suffix('/') {
								Some(stripped)
									if !stripped.is_empty() && !stripped.ends_with('/') =>
								{
									stripped
								}
								_ => prefix.as_str(),
							};
							let descendant = if normalized == "/" {
								splat_suffix.clone()
							} else {
								format!("{normalized}{splat_suffix}")
							};
							match (
								compile_api_pattern(normalized),
								compile_api_pattern(&descendant),
							) {
								(Ok(root_compiled), Ok(descendant_compiled)) => {
									middleware_patterns.push(MiddlewareFilterCheck {
										middleware_index,
										authored: prefix.as_str(),
										is_subtree: true,
										compiled: vec![
											root_compiled.clone(),
											descendant_compiled.clone(),
										],
									});
									registered.push((normalized.to_owned(), root_compiled));
									registered.push((descendant, descendant_compiled));
								}
								(root_result, descendant_result) => {
									if let Err(error) = root_result {
										problems.push(format!(
											"{}, subtree {prefix:?}: {error}",
											declaration.describe()
										));
									} else if let Err(error) = descendant_result {
										problems.push(format!(
											"{}, subtree {prefix:?}: {error}",
											declaration.describe()
										));
									}
								}
							}
						}
					}
				}
				match FlatMatcher::new(
					registered
						.iter()
						.map(|(_, compiled)| (compiled.clone(), ())),
				) {
					Ok(matcher) => Some(MiddlewarePaths::Matching(matcher)),
					Err(error) => {
						for duplicate in &error.duplicates {
							problems.push(format!(
								"{}, pattern {:?}: it matches the same paths as the pattern {:?} that the middleware lists before it",
								declaration.describe(),
								registered[duplicate.later_index].0,
								registered[duplicate.earlier_index].0
							));
						}
						None
					}
				}
			}
		};
		if let Some(methods) = &declaration.methods {
			for method in methods {
				if *method == Method::HEAD {
					problems.push(format!(
						"{}: a HEAD request selects middleware as the GET request for its URL, so list GET instead of HEAD",
						declaration.describe()
					));
				} else if !is_api_endpoint_method(method) {
					problems.push(format!(
						"{}: Vorma does not handle {method} requests, so middleware never runs for them",
						declaration.describe()
					));
				}
			}
		}
		if let Some(paths) = paths {
			let label = declaration
				.patterns
				.as_deref()
				.unwrap_or_default()
				.iter()
				.map(MiddlewarePatternFilter::label)
				.collect::<Vec<_>>()
				.join(" ");
			middleware.push(MiddlewareNode {
				pattern: Arc::from(label),
				declaration: declaration.clone(),
				paths,
			});
		}
	}
	(middleware, middleware_patterns)
}

fn check_unused_middlewares<State>(
	declarations: &[TaskMiddleware<State>],
	middleware_patterns: &[MiddlewareFilterCheck<'_>],
	view_nodes: &[ViewNode<State>],
	has_not_found_view: bool,
	endpoints: &[ApiEndpointNode<State>],
	problems: &mut Vec<String>,
) {
	let mut selects_nothing: Vec<bool> = declarations
		.iter()
		.map(|declaration| {
			declaration.patterns.as_ref().is_some_and(Vec::is_empty)
				|| declaration.methods.as_ref().is_some_and(Vec::is_empty)
		})
		.collect();
	for (index, declaration) in declarations.iter().enumerate() {
		if declaration.allow_unused || selects_nothing[index] {
			continue;
		}
		if let Some(methods) = &declaration.methods
			&& !methods.is_empty()
			&& !has_target_for_methods(
				declaration,
				has_not_found_view || !view_nodes.is_empty(),
				endpoints,
			) {
			let method_names: Vec<_> = methods.iter().map(Method::as_str).collect();
			let pages = if methods.contains(&Method::GET) {
				"and no page exists"
			} else {
				"and pages are selected only by GET"
			};
			problems.push(format!(
				"{}: no API endpoint has one of this middleware's methods ({}) {pages}, so the middleware never runs",
				declaration.describe(),
				method_names.join(", ")
			));
			selects_nothing[index] = true;
		}
	}
	for check in middleware_patterns {
		let declaration = &declarations[check.middleware_index];
		// Middleware with methods that select no target is reported once above.
		if declaration.allow_unused || selects_nothing[check.middleware_index] {
			continue;
		}
		let matches_any = check.compiled.iter().any(|filter| {
			is_filter_applicable(declaration, filter.as_pattern(), view_nodes, endpoints)
		});
		if !matches_any {
			if check.is_subtree {
				problems.push(format!(
					"{}, subtree {:?}: no page and no API endpoint that this middleware's methods select matches any path in this subtree, so the middleware never runs for it",
					declaration.describe(),
					check.authored
				));
			} else {
				problems.push(format!(
					"{}, pattern {:?}: no page and no API endpoint that this middleware's methods select matches any path of this pattern, so the middleware never runs for it",
					declaration.describe(),
					check.authored
				));
			}
		}
	}
}

fn check_get_endpoint_view_ties<State>(
	view_nodes: &[ViewNode<State>],
	endpoints: &[ApiEndpointNode<State>],
	problems: &mut Vec<String>,
) {
	let mut get_endpoints = endpoints
		.iter()
		.filter(|node| node.declaration.method == Method::GET)
		.peekable();
	if get_endpoints.peek().is_none() {
		return;
	}
	let mut views_by_match = HashMap::new();
	for view in view_nodes {
		views_by_match
			.entry(view.compiled_pattern.as_pattern().match_tie_key())
			.or_insert_with(Vec::new)
			.push(view.pattern);
	}
	for node in get_endpoints {
		if let Some(patterns) =
			views_by_match.get(&node.compiled_pattern.as_pattern().match_tie_key())
		{
			for pattern in patterns {
				problems.push(format!(
					"{}: this endpoint and the view pattern {pattern:?} can match the same path, and neither pattern is more specific than the other",
					node.declaration.describe()
				));
			}
		}
	}
}

struct CompiledServingPlanParts<State> {
	packs: Vec<ImmediatePackContract>,
	view_nodes: Vec<ViewNode<State>>,
	view_matcher: NestedMatcher<usize>,
	view_by_authored_pattern: HashMap<&'static str, usize>,
	not_found_view: Option<NotFoundViewNode<State>>,
	api_endpoint_nodes: Vec<ApiEndpointNode<State>>,
	api_endpoint_matchers: HashMap<Method, FlatMatcher<usize>>,
	api_endpoint_by_method_and_pattern: HashMap<(Method, &'static str), usize>,
	middleware: Vec<MiddlewareNode<State>>,
}

impl<State> ServingPlan<State> {
	pub(crate) fn compile(
		declarations: &Declarations<State>,
		snapshot: Arc<BuildSnapshot>,
	) -> Result<Self, ServingPlanError> {
		let empty_views = BTreeMap::new();
		let empty_packs = BTreeMap::new();
		let (client_views, not_found_view, immediate_packs) = match &snapshot.metadata.assets {
			BuildAssets::Browser(browser) => {
				let errors = &browser.error_views;
				let declared = declarations
					.views
					.iter()
					.filter(|view| view.error_view_file.is_some())
					.map(|view| view.pattern)
					.chain(
						declarations
							.not_found_view
							.iter()
							.filter(|view| view.error_view_file.is_some())
							.map(|_| vorma_contract::contract::NOT_FOUND_VIEW_PATTERN),
					);
				if declared.clone().count() != errors.len()
					|| declared
						.into_iter()
						.any(|pattern| !errors.contains_key(pattern))
				{
					return Err(ServingPlanError {
						problems: vec![
							"The build's error views do not match the declared routes.".to_owned(),
						],
					});
				}
				(
					&browser.client_views,
					browser.not_found_view.as_ref(),
					&browser.immediate_packs,
				)
			}
			BuildAssets::ApiOnly => {
				if !declarations.views.is_empty()
					|| declarations.not_found_view.is_some()
					|| !declarations.immediate_packs.is_empty()
				{
					return Err(ServingPlanError {
						problems: vec![
							"An API-only application cannot declare browser views or immediate packs."
								.to_owned(),
						],
					});
				}
				(&empty_views, None, &empty_packs)
			}
		};
		let mut parts = Self::compile_parts(
			declarations,
			client_views,
			not_found_view,
			Some(immediate_packs),
		)?;
		for pack in std::mem::take(&mut parts.packs) {
			let shell = parts.view_by_authored_pattern[pack.shell_pattern.as_str()];
			parts.view_nodes[shell].packs.push(pack.id);
		}
		Ok(Self {
			snapshot,
			view_nodes: parts.view_nodes,
			view_matcher: parts.view_matcher,
			view_by_authored_pattern: parts.view_by_authored_pattern,
			not_found_view: parts.not_found_view,
			api_endpoint_nodes: parts.api_endpoint_nodes,
			api_endpoint_matchers: parts.api_endpoint_matchers,
			api_endpoint_by_method_and_pattern: parts.api_endpoint_by_method_and_pattern,
			middleware: parts.middleware,
		})
	}

	/// Runs all plan validation checks against `client_views` without requiring a
	/// full [`BuildSnapshot`].
	pub(crate) fn check_declarations(
		declarations: &Declarations<State>,
		client_views: &std::collections::BTreeMap<String, ClientModule>,
		not_found_view_module: Option<&ClientModule>,
	) -> Result<(), ServingPlanError> {
		Self::compile_parts(declarations, client_views, not_found_view_module, None).map(|_| ())
	}

	fn compile_parts(
		declarations: &Declarations<State>,
		client_views: &std::collections::BTreeMap<String, ClientModule>,
		not_found_view_module: Option<&ClientModule>,
		immediate_packs_metadata: Option<&BTreeMap<String, ImmediatePackMetadata>>,
	) -> Result<CompiledServingPlanParts<State>, ServingPlanError> {
		let mut problems = Vec::new();
		let mut view_nodes = build_view_nodes(&declarations.views, client_views, &mut problems);
		let not_found_view = build_not_found_view_node(
			declarations.not_found_view.as_ref(),
			not_found_view_module,
			&mut problems,
		);
		let endpoints = compile_endpoints(&declarations.api_endpoints, &mut problems);
		let (middleware, middleware_patterns) =
			compile_middlewares(&declarations.task_middlewares, &mut problems);

		let view_matcher = NestedMatcher::new(
			view_nodes
				.iter()
				.enumerate()
				.map(|(index, node)| (node.compiled_pattern.clone(), index)),
		)
		.map_err(|error| {
			for duplicate in &error.duplicates {
				problems.push(format!(
					"view patterns: {:?} matches the same paths as {:?}",
					view_nodes[duplicate.later_index].pattern,
					view_nodes[duplicate.earlier_index].pattern
				));
			}
		});

		if let Ok(matcher) = &view_matcher {
			let chains = matcher.registration_chains();
			check_chain_param_names(&view_nodes, &chains, &mut problems);
			link_search_owners(&mut view_nodes, &chains);
			check_chain_search_collisions(&view_nodes, &chains, &mut problems);
		}
		let packs = validate_packs(
			&declarations.views,
			&declarations.api_endpoints,
			&declarations.immediate_packs,
			Some(client_views),
			immediate_packs_metadata,
			&mut problems,
		);
		check_unused_middlewares(
			&declarations.task_middlewares,
			&middleware_patterns,
			&view_nodes,
			not_found_view.is_some(),
			&endpoints,
			&mut problems,
		);
		let mut registrations_by_method: Vec<(Method, Vec<(FlatPattern, usize)>)> = Vec::new();
		for (index, node) in endpoints.iter().enumerate() {
			let method = &node.declaration.method;
			let registration = (node.compiled_pattern.clone(), index);
			match registrations_by_method
				.iter_mut()
				.find(|(existing, _)| existing == method)
			{
				Some((_, registrations)) => registrations.push(registration),
				None => registrations_by_method.push((method.clone(), vec![registration])),
			}
		}
		let api_endpoint_matchers: Vec<_> = registrations_by_method
			.into_iter()
			.map(|(method, registrations)| {
				let endpoint_indexes: Vec<usize> =
					registrations.iter().map(|(_, index)| *index).collect();
				let matcher = FlatMatcher::new(registrations).map_err(|error| {
					for duplicate in &error.duplicates {
						let later = &endpoints[endpoint_indexes[duplicate.later_index]];
						let earlier = &endpoints[endpoint_indexes[duplicate.earlier_index]];
						problems.push(format!(
							"{}: another API endpoint has the same method and the pattern {:?}, which matches the same paths",
							later.declaration.describe(),
							earlier.declaration.pattern
						));
					}
				});
				(method, matcher)
			})
			.collect();
		check_get_endpoint_view_ties(&view_nodes, &endpoints, &mut problems);
		if !problems.is_empty() {
			return Err(ServingPlanError { problems });
		}

		let Ok(view_matcher) = view_matcher else {
			unreachable!("a view matcher that cannot be built adds a problem");
		};
		let api_endpoint_matchers: HashMap<_, _> = api_endpoint_matchers
			.into_iter()
			.map(|(method, matcher)| {
				let Ok(matcher) = matcher else {
					unreachable!("an endpoint matcher that cannot be built adds a problem");
				};
				(method, matcher)
			})
			.collect();
		let prefixes =
			view_matcher.guaranteed_prefix_lengths(api_endpoint_matchers.get(&Method::GET));
		for (node, length) in view_nodes.iter_mut().zip(prefixes) {
			node.guaranteed_prefix_length = length;
		}
		let api_endpoint_nodes = endpoints;
		Ok(CompiledServingPlanParts {
			packs,
			view_by_authored_pattern: view_nodes
				.iter()
				.enumerate()
				.map(|(index, node)| (node.pattern, index))
				.collect(),
			view_nodes,
			view_matcher,
			not_found_view,
			api_endpoint_by_method_and_pattern: api_endpoint_nodes
				.iter()
				.enumerate()
				.map(|(index, node)| {
					(
						(node.declaration.method.clone(), node.declaration.pattern),
						index,
					)
				})
				.collect(),
			api_endpoint_nodes,
			api_endpoint_matchers,
			middleware,
		})
	}

	/// A request belongs to the endpoint with the method and pattern that match it. A
	/// `GET` request can also belong to a view pattern; when both match, the more
	/// specific pattern wins, by [`compare_matching_patterns`]. Serving plan
	/// compilation rejects a `GET` endpoint and a view pattern that can match
	/// one path and that are equally specific, so no tie occurs.
	/// `None` for a request that matches no pattern.
	pub(crate) fn classify(
		&self,
		method: &Method,
		path: &str,
	) -> Result<Option<ClassifiedRequest<'_, State>>, PathWireError> {
		let endpoint = self
			.api_endpoint_matchers
			.get(method)
			.and_then(|matcher| matcher.find_best_match(path));
		let view = if method == Method::GET {
			self.view_matcher.find_nested_matches(path)
		} else {
			None
		};
		if let Some(endpoint) = endpoint {
			let wins = view
				.as_ref()
				.and_then(|matches| matches.last())
				.is_none_or(|leaf| {
					compare_matching_patterns(PatternComparison {
						left: endpoint.pattern,
						right: leaf.pattern,
					}) != Ordering::Greater
				});
			if wins {
				return Ok(Some(ClassifiedRequest::ApiEndpoint {
					node: &self.api_endpoint_nodes[*endpoint.value],
					decoded_match: decode_match(&endpoint.params, &endpoint.splat_values)?,
				}));
			}
		}
		let Some(matches) = view else {
			return Ok(None);
		};
		let mut positions = Vec::with_capacity(matches.len());
		for matched in matches {
			positions.push(ViewPosition {
				node: &self.view_nodes[*matched.value],
				decoded_match: decode_match(&matched.params, &matched.splat_values)?,
			});
		}
		Ok(Some(ClassifiedRequest::View { positions }))
	}

	/// The task middleware for a request, in declaration order. A request must
	/// match a listed pattern and a listed method, and middleware without a
	/// list of patterns or of methods runs for every path or every method.
	pub(crate) fn select_middleware(
		&self,
		method: &Method,
		path: &str,
	) -> Vec<&MiddlewareNode<State>> {
		self.middleware
			.iter()
			.filter(|node| {
				node.declaration.selects_method(method)
					&& match &node.paths {
						MiddlewarePaths::Every => true,
						MiddlewarePaths::Matching(matcher) => {
							matcher.find_best_match(path).is_some()
						}
					}
			})
			.collect()
	}

	/// The endpoint with this method and the pattern as the application wrote
	/// it.
	pub(crate) fn find_api_endpoint_node(
		&self,
		method: &Method,
		pattern: &'static str,
	) -> Option<&ApiEndpointNode<State>> {
		self.api_endpoint_by_method_and_pattern
			.get(&(method.clone(), pattern))
			.map(|index| &self.api_endpoint_nodes[*index])
	}

	/// Returns the view node that has this exact authored pattern, without
	/// checking for an `_index` leaf view.
	pub(crate) fn find_exact_view_node(&self, pattern: &str) -> Option<&ViewNode<State>> {
		self.view_by_authored_pattern
			.get(pattern)
			.map(|index| &self.view_nodes[*index])
	}

	/// Returns the view node for a `PageTarget` pattern by checking for the
	/// pattern's `_index` leaf view first and then checking the exact authored
	/// pattern.
	pub(crate) fn find_page_target_view_node(&self, pattern: &str) -> Option<&ViewNode<State>> {
		let index_pattern = format!(
			"{}/{INDEX_SEGMENT}",
			if pattern == "/" { "" } else { pattern }
		);
		self.view_by_authored_pattern
			.get(index_pattern.as_str())
			.or_else(|| self.view_by_authored_pattern.get(pattern))
			.map(|index| &self.view_nodes[*index])
	}
}

/// Whether a declared target has a method that the middleware selects: an
/// endpoint with one of its methods or, when the methods include `GET`, a
/// page. Middleware without a list of methods selects every method.
fn has_target_for_methods<State>(
	middleware: &TaskMiddleware<State>,
	has_page: bool,
	endpoints: &[ApiEndpointNode<State>],
) -> bool {
	(middleware.selects_method(&Method::GET) && has_page)
		|| endpoints
			.iter()
			.any(|node| middleware.selects_method(&node.declaration.method))
}

/// A path filter must overlap a registered route. The not-found service
/// has no registered path, so it cannot establish that a filter is valid.
fn is_filter_applicable<State>(
	middleware: &TaskMiddleware<State>,
	filter: &Pattern,
	view_nodes: &[ViewNode<State>],
	endpoints: &[ApiEndpointNode<State>],
) -> bool {
	let selects = |method: &Method| middleware.selects_method(method);
	let overlaps = |target: &Pattern| {
		patterns_can_match_one_path(PatternComparison {
			left: filter,
			right: target,
		})
	};
	(selects(&Method::GET)
		&& view_nodes
			.iter()
			.any(|node| overlaps(node.compiled_pattern.as_pattern())))
		|| endpoints.iter().any(|node| {
			selects(&node.declaration.method) && overlaps(node.compiled_pattern.as_pattern())
		})
}

fn decode_match(
	params: &std::collections::BTreeMap<&str, &str>,
	splat_values: &[&str],
) -> Result<DecodedMatch, PathWireError> {
	let mut decoded_params = Vec::with_capacity(params.len());
	for (name, value) in params {
		decoded_params.push(((*name).to_owned(), decode_path_segment(value)?));
	}
	let mut decoded_splat = Vec::with_capacity(splat_values.len());
	for value in splat_values {
		decoded_splat.push(decode_path_segment(value)?);
	}
	Ok(DecodedMatch::new(decoded_params, decoded_splat))
}

/// Joins the application’s view declarations with their built browser modules.
fn build_view_nodes<State>(
	declarations: &[View<State>],
	client_views: &std::collections::BTreeMap<String, ClientModule>,
	problems: &mut Vec<String>,
) -> Vec<ViewNode<State>> {
	let mut nodes = Vec::with_capacity(declarations.len());
	let mut registered = HashSet::new();
	let mut modules: std::collections::BTreeMap<_, _> = client_views
		.iter()
		.map(|(pattern, module)| (pattern.as_str(), module))
		.collect();
	for declaration in declarations {
		let module = modules.remove(declaration.pattern);
		let compiled_pattern = match compile_view_pattern(declaration.pattern) {
			Ok(pattern) => pattern,
			Err(error) => {
				problems.push(format!("{}: {error}", declaration.describe()));
				continue;
			}
		};
		if !registered.insert(compiled_pattern.as_pattern().as_str().to_owned()) {
			problems.push(format!(
				"{}: another view declaration has the same pattern",
				declaration.describe()
			));
			continue;
		}
		if declaration.client_view_file().is_some() && module.is_none() {
			problems.push(format!(
				"{}: the build has no module for its declared client view",
				declaration.describe()
			));
		}
		let kind = match &declaration.kind {
			ViewDeclarationKind::ServerLoader { server, .. } => {
				let search = match (server.derive_search_shape_fn)() {
					Ok(search) => search,
					Err(error) => {
						problems.push(format!(
							"{}: its search input {error}",
							declaration.describe()
						));
						continue;
					}
				};
				let server_loader = Arc::new(ServerViewLoaderNode {
					pattern: declaration.pattern,
					location: declaration.location,
					server: server.clone(),
					search,
				});
				match module {
					Some(module) => ViewKind::ServerLoaderAndClientView {
						server_loader,
						client_view_module: module.clone(),
					},
					None => ViewKind::ServerLoader(server_loader),
				}
			}
			ViewDeclarationKind::ClientOnly(_) => match module {
				Some(module) => ViewKind::ClientView(module.clone()),
				None => continue,
			},
		};
		let client_only_search = match declaration.client_only_search {
			Some(spec) => match (spec.derive_search_shape_fn)() {
				Ok(shape) => Some(Arc::new(ClientOnlySearchNode {
					pattern: declaration.pattern,
					shape,
					is_search_input_valid_fn: spec.is_search_input_valid_fn,
				})),
				Err(error) => {
					problems.push(format!(
						"{}: its client-only search input {error}",
						declaration.describe()
					));
					None
				}
			},
			None => None,
		};
		nodes.push(ViewNode {
			guaranteed_prefix_length: 0,
			packs: Vec::new(),
			pattern: declaration.pattern,
			compiled_pattern,
			kind,
			search_owners: Vec::new(),
			client_only_search,
			client_only_search_owners: Vec::new(),
			reject_unknown_search_params: declaration.reject_unknown_search_params,
			transition_mode: declaration.transition_mode,
		});
	}
	for pattern in modules.keys() {
		problems.push(format!(
			"the build's client view {pattern:?} has no matching Rust view declaration"
		));
	}
	nodes
}

fn build_not_found_view_node<State>(
	declaration: Option<&NotFoundView<State>>,
	module: Option<&ClientModule>,
	problems: &mut Vec<String>,
) -> Option<NotFoundViewNode<State>> {
	let Some(declaration) = declaration else {
		if module.is_some() {
			problems.push(
				"the build's not-found client view has no matching Rust not_found_view declaration"
					.to_owned(),
			);
		}
		return None;
	};
	if declaration.client_view_file().is_some() && module.is_none() {
		problems.push(format!(
			"{}: the build has no module for its declared client view",
			declaration.describe()
		));
	}
	let kind = match &declaration.kind {
		NotFoundViewKind::ServerLoader { server, .. } => {
			let server_loader = Arc::new(server.clone());
			match module {
				Some(module) => NotFoundViewNodeKind::ServerLoaderAndClientView {
					server_loader,
					client_view_module: module.clone(),
				},
				None => NotFoundViewNodeKind::ServerLoader(server_loader),
			}
		}
		NotFoundViewKind::ClientOnly(_) => NotFoundViewNodeKind::ClientView(module?.clone()),
	};
	Some(NotFoundViewNode { kind })
}

/// Validates top-level search key ownership across every route chain.
///
/// Rejects server-vs-server field collisions, server-vs-client-only collisions,
/// client-only-vs-client-only collisions, and root map/record owners sharing a
/// route chain with any other active search owner.
fn check_chain_search_collisions<State>(
	nodes: &[ViewNode<State>],
	chains: &[Vec<usize>],
	problems: &mut Vec<String>,
) {
	let server_loader_locations: Vec<Option<String>> = nodes
		.iter()
		.map(|node| {
			node.kind
				.server_loader()
				.map(|server_loader| server_loader.location.to_string())
		})
		.collect();
	let chain_owners = nodes.iter().zip(chains).map(|(node, chain)| {
		let mut owners = Vec::new();
		for &index in chain {
			if let Some(server_loader) = nodes[index].kind.server_loader()
				&& let Some(shape) = server_loader.search.as_ref()
			{
				owners.push(ChainSearchOwner {
					pattern: server_loader.pattern,
					location: server_loader_locations[index].as_deref(),
					kind: SearchOwnerKind::Server,
					shape,
				});
			}
			if let Some(client_only) = nodes[index].client_only_search.as_ref() {
				owners.push(ChainSearchOwner {
					pattern: client_only.pattern,
					location: None,
					kind: SearchOwnerKind::ClientOnly,
					shape: &client_only.shape,
				});
			}
		}
		(node.pattern, owners)
	});
	for collision in find_chain_search_collisions(chain_owners) {
		problems.push(collision.to_string());
	}
}

/// Collects each view's search loaders in ancestor order. An index or splat
/// can contribute to its own page after the loaders of its parent branches.
fn link_search_owners<State>(nodes: &mut [ViewNode<State>], chains: &[Vec<usize>]) {
	let owners: Vec<_> = nodes
		.iter()
		.map(|node| {
			node.kind
				.server_loader()
				.filter(|server_loader| server_loader.search.is_some())
				.cloned()
		})
		.collect();
	let client_only_owners: Vec<_> = nodes
		.iter()
		.map(|node| node.client_only_search.clone())
		.collect();
	for (node, chain) in nodes.iter_mut().zip(chains) {
		node.search_owners = chain
			.iter()
			.filter_map(|&index| owners[index].clone())
			.collect();
		node.client_only_search_owners = chain
			.iter()
			.filter_map(|&index| client_only_owners[index].clone())
			.collect();
	}
}

/// A local transition checks the destination's parameter values against
/// the mounted layouts by name. Only a registered ancestor binds a name
/// for a descendant. Checking each direct parent also covers its ancestors.
fn check_chain_param_names<State>(
	nodes: &[ViewNode<State>],
	chains: &[Vec<usize>],
	problems: &mut Vec<String>,
) {
	for (node, chain) in nodes.iter().zip(chains) {
		let [.., parent_index, _] = chain.as_slice() else {
			continue;
		};
		let parent = &nodes[*parent_index];
		for (ancestor, child) in parent
			.compiled_pattern
			.as_pattern()
			.segments()
			.iter()
			.zip(node.compiled_pattern.as_pattern().segments())
		{
			if let (
				Segment::Dynamic {
					param_name: expected,
				},
				Segment::Dynamic { param_name: actual },
			) = (ancestor, child)
				&& actual != expected
			{
				problems.push(format!(
					"view patterns: {:?} names the dynamic segment {actual:?} where its parent {:?} names it {expected:?}",
					node.pattern, parent.pattern
				));
				break;
			}
		}
	}
}

pub(crate) fn validate_packs<State>(
	views: &[View<State>],
	endpoints: &[ApiEndpoint<State>],
	immediate_packs: &[ImmediatePackDeclaration],
	client_views: Option<&BTreeMap<String, ClientModule>>,
	immediate_packs_metadata: Option<&BTreeMap<String, ImmediatePackMetadata>>,
	problems: &mut Vec<String>,
) -> Vec<ImmediatePackContract> {
	if immediate_packs.is_empty() && immediate_packs_metadata.is_none_or(BTreeMap::is_empty) {
		return Vec::new();
	}
	let registry = match vorma_contract::packs::ViewRegistry::new(
		views
			.iter()
			.map(|view| (view.pattern, view.transition_mode)),
	) {
		Ok(registry) => registry,
		Err(error) => {
			problems.push(error);
			return Vec::new();
		}
	};
	let mut pack_contracts = Vec::new();
	for pack in immediate_packs {
		let mut routes = BTreeMap::new();
		for pattern in &pack.route_patterns {
			let strict = registry
				.chain(pattern)
				.is_some_and(|chain| chain.iter().any(|&i| views[i].reject_unknown_search_params));
			let resolution = if strict {
				PackResolution::StrictSearch
			} else {
				PackResolution::Local
			};
			if routes.insert(pattern.clone(), resolution).is_some() {
				problems.push(format!(
					"immediate_pack {:?}: duplicate route pattern {pattern:?}",
					pack.id
				));
			}
		}
		for pattern in &pack.server_resolved_members {
			match routes.get_mut(pattern) {
				None => problems.push(format!(
					"immediate_pack {:?}: resolve_on_server requires a pack member, but {pattern:?} is not a member",
					pack.id
				)),
				Some(PackResolution::Server) => problems.push(format!(
					"immediate_pack {:?}: duplicate resolve_on_server member {pattern:?}",
					pack.id
				)),
				Some(resolution) => *resolution = PackResolution::Server,
			}
		}
		let contract = ImmediatePackContract {
			id: pack.id.clone(),
			shell_pattern: pack.shell_pattern.clone(),
			routes,
			server_views: pack.server_views.iter().cloned().collect(),
			server_get_endpoints: pack.server_get_endpoints.iter().cloned().collect(),
		};
		if contract.server_views.len() != pack.server_views.len()
			|| contract.server_get_endpoints.len() != pack.server_get_endpoints.len()
		{
			problems.push(format!(
				"immediate_pack {:?}: duplicate server exception",
				pack.id
			));
		}
		pack_contracts.push(contract);
	}
	problems.extend(
		registry.validate_packs(
			&pack_contracts,
			endpoints
				.iter()
				.filter(|endpoint| endpoint.method == Method::GET)
				.map(|endpoint| endpoint.pattern),
			client_views,
		),
	);
	pack_contracts.sort_by(|left, right| left.id.cmp(&right.id));

	if let Some(meta_packs) = immediate_packs_metadata {
		let declared_ids: HashSet<&str> =
			pack_contracts.iter().map(|pack| pack.id.as_str()).collect();
		for contract in &pack_contracts {
			if !meta_packs.contains_key(&contract.id) {
				problems.push(format!(
					"immediate_pack {:?}: the build has no bundled metadata for this immediate pack",
					contract.id
				));
			}
		}
		for extra_id in meta_packs.keys() {
			if !declared_ids.contains(extra_id.as_str()) {
				problems.push(format!(
					"the build's immediate pack {extra_id:?} has no matching Rust immediate_pack declaration"
				));
			}
		}
	}

	pack_contracts
}
