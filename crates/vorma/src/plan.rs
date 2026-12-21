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
	FlatMatcher, FlatPattern, NestedMatcher, NestedPattern, PatternComparison,
	compare_matching_patterns,
};
use vorma_contract::contract::{
	API_ENDPOINT_METHODS, INDEX_SEGMENT, ImmediatePackContract, ImmediatePackMetadata,
	MiddlewarePath, TransitionMode,
};
use vorma_contract::middleware::{MiddlewarePaths, MiddlewareTargets};
use vorma_contract::search::{ChainSearchOwner, SearchOwnerKind, find_chain_search_collisions};
use vorma_contract::wire::PackResolution;
use vorma_contract::{
	PathWireError, compile_api_pattern, compile_view_pattern, decode_path_segment,
};

use crate::build_output::{
	BuildAssets, BuildOutputError, BuildRead, BuildSnapshot, ClientModule, RuntimeMode,
};
use crate::csp::DefaultCsp;
use crate::declarations::{
	ApiEndpoint, ApiEndpointInputKind, FormInputLimits, ImmediatePackDeclaration, NotFoundView,
	NotFoundViewKind, ServerNotFoundLoader, ServerViewLoader, TaskMiddleware, View,
	ViewDeclarationKind,
};
use crate::pattern::DecodedMatch;
use crate::search::SearchShape;

/// The application's declarations, shared by every plan.
pub(crate) struct Declarations<State> {
	pub(crate) endpoint_versions: Arc<std::collections::BTreeMap<String, String>>,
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

pub(crate) struct ApiEndpointNode<State, Version = http::HeaderValue> {
	pub(crate) version: Version,
	pub(crate) additional: std::collections::HashMap<http::HeaderValue, ApiEndpointNode<State>>,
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

impl<State> ApiEndpointNode<State, ()> {
	fn bind(mut self, version: &str, problems: &mut Vec<String>) -> ApiEndpointNode<State> {
		let mut additional = std::collections::HashMap::new();
		for (frozen, implementation) in std::mem::take(&mut self.declaration.additional) {
			if let Some(node) = compile_endpoints(&[implementation], problems).pop() {
				let variant = node.bind(&frozen, problems);
				additional.insert(variant.version.clone(), variant);
			}
		}
		ApiEndpointNode {
			version: http::HeaderValue::try_from(version).expect("verified hex endpoint version"),
			additional,
			compiled_pattern: self.compiled_pattern,
			declaration: self.declaration,
			input: self.input,
		}
	}
}

impl<State> ApiEndpointNode<State> {
	pub(crate) fn serving(&self, version: &http::HeaderValue) -> Option<&Self> {
		if self.version == *version {
			Some(self)
		} else {
			self.additional.get(version)
		}
	}

	pub(crate) fn search_shape(&self) -> Option<&SearchShape> {
		match &self.input {
			ApiEndpointInputPlan::Search(shape) => Some(shape),
			ApiEndpointInputPlan::None
			| ApiEndpointInputPlan::Json
			| ApiEndpointInputPlan::FormData(_) => None,
		}
	}
}

impl<State> ServingPlan<State> {
	pub(crate) fn operation_access(&self) -> Vec<crate::OperationAccess> {
		use crate::{AccessInfo, OperationAccess};
		let views = self.view_nodes.iter().map(|node| OperationAccess::View {
			pattern: node.pattern,
			access: node
				.kind
				.server_loader()
				.map_or(AccessInfo::Public, |loader| loader.server.rule.info.clone()),
		});
		let not_found = self
			.not_found_view
			.iter()
			.map(|node| OperationAccess::NotFound {
				access: node
					.server_loader()
					.map_or(AccessInfo::Public, |loader| loader.rule.info.clone()),
			});
		let endpoints = self.api_endpoint_nodes.iter().map(|node| {
			let version = |value: &http::HeaderValue| {
				value
					.to_str()
					.expect("validated endpoint version")
					.to_owned()
			};
			let mut additional_versions: Vec<_> = node.additional.keys().map(version).collect();
			additional_versions.sort_unstable();
			OperationAccess::Endpoint {
				method: node.declaration.method.clone(),
				pattern: node.declaration.pattern,
				primary_version: version(&node.version),
				additional_versions,
				access: node.declaration.rule.info.clone(),
			}
		});
		views.chain(not_found).chain(endpoints).collect()
	}
}

pub(crate) struct MiddlewareNode<State> {
	pub(crate) declaration: TaskMiddleware<State>,
	/// The patterns that the middleware lists, joined with spaces, as its
	/// reports name them.
	pub(crate) pattern: Arc<str>,
	paths: MiddlewarePaths,
}

/// One matched view position and the params and splat values of its own pattern.
pub(crate) struct ViewPosition<'plan, State> {
	pub(crate) node: &'plan ViewNode<State>,
	pub(crate) decoded_match: Result<DecodedMatch, PathWireError>,
}

/// The target of a request that matches a Vorma pattern.
pub(crate) enum ClassifiedRequest<'plan, State> {
	ApiEndpoint {
		node: &'plan ApiEndpointNode<State>,
		decoded_match: Result<DecodedMatch, PathWireError>,
	},
	/// Outermost to innermost.
	View {
		positions: Vec<ViewPosition<'plan, State>>,
	},
}

pub(crate) struct ServingPlan<State> {
	#[cfg(feature = "coherence")]
	pub(crate) query_rules: HashMap<http::HeaderValue, Arc<crate::access::Rule<State>>>,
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
	Development(Box<Mutex<DevPlan<State>>>),
}

struct DevPlan<State> {
	declarations: Declarations<State>,
	read_sequence: u64,
	state: PlanState<State>,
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
		error: Arc<dyn std::error::Error + Send + Sync>,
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
			Some(RuntimeMode::Dev) => {
				ServingPlanSource::Development(Box::new(Mutex::new(DevPlan {
					declarations,
					read_sequence: 0,
					state: PlanState::Ready { plan },
				})))
			}
			Some(RuntimeMode::Prod) | None => ServingPlanSource::Production(plan),
		})
	}

	/// The plan of the latest build that a request read, or the reason that
	/// Vorma rejects that build.
	pub(crate) fn read_serving_plan(
		&self,
	) -> Result<Arc<ServingPlan<State>>, UnavailableBuildError> {
		let current = match &self.0 {
			ServingPlanSource::Production(plan) => return Ok(Arc::clone(plan)),
			ServingPlanSource::Development(current) => {
				current.lock().unwrap_or_else(PoisonError::into_inner)
			}
		};
		match &current.state {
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

	/// Use the latest completed decision. Application policy can inspect
	/// the current plan, so validate outside both the metadata and plan locks.
	/// A slow check that finishes out of order must respect a newer decision.
	pub(crate) fn update(
		&self,
		read: BuildRead,
		default_csp: &DefaultCsp,
	) -> Option<Arc<ServingPlan<State>>> {
		let current = match &self.0 {
			ServingPlanSource::Production(plan) => return Some(Arc::clone(plan)),
			ServingPlanSource::Development(current) => current,
		};
		let build = read.result.map(|snapshot| {
			let checked = snapshot.validate_default_csp(default_csp);
			(snapshot, checked)
		});
		let mut current = current.lock().unwrap_or_else(PoisonError::into_inner);
		if read.sequence <= current.read_sequence {
			return match &current.state {
				PlanState::Ready { plan } => Some(Arc::clone(plan)),
				PlanState::Rejected { .. } => None,
			};
		}
		current.read_sequence = read.sequence;
		let DevPlan {
			declarations,
			state,
			..
		} = &mut *current;
		let (snapshot, csp_check) = match build {
			Ok(checked) => checked,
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
		let error: Arc<dyn std::error::Error + Send + Sync> = match csp_check {
			Err(error) => error,
			Ok(()) => match ServingPlan::compile(declarations, Arc::clone(&snapshot)) {
				Ok(plan) => {
					let plan = Arc::new(plan);
					*state = PlanState::Ready {
						plan: Arc::clone(&plan),
					};
					return Some(plan);
				}
				Err(error) => Arc::new(error),
			},
		};
		tracing::error!(error = %error, "Vorma could not plan the new build");
		*state = PlanState::Rejected {
			plan: Arc::clone(state.plan()),
			rejection: BuildRejection::ServingPlan { snapshot, error },
		};
		None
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

fn compile_endpoints<State>(
	declarations: &[ApiEndpoint<State>],
	problems: &mut Vec<String>,
) -> Vec<ApiEndpointNode<State, ()>> {
	let mut endpoints = Vec::new();
	for declaration in declarations {
		let describe_declaration = || declaration.describe();
		#[cfg(feature = "coherence")]
		if declaration.tracked
			&& declaration.kind == crate::ApiEndpointKind::Query
			&& declaration.types.output == std::any::TypeId::of::<()>()
		{
			problems.push(format!(
				"{}: tracked_query requires a query output other than ()",
				describe_declaration()
			));
		}
		if let Err(error) = vorma_contract::validate_endpoint_method(
			declaration.kind,
			declaration.method.as_str(),
			declaration.reject_unknown_search_params,
		) {
			problems.push(format!("{}: {error}", describe_declaration()));
			if !API_ENDPOINT_METHODS.contains(&declaration.method.as_str()) {
				continue;
			}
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
				version: (),
				additional: Default::default(),
				compiled_pattern,
				declaration: declaration.clone(),
				input,
			}),
			Err(error) => problems.push(format!("{}: {error}", describe_declaration())),
		}
	}
	endpoints
}

pub(crate) fn compile_middlewares<State>(
	declarations: &[TaskMiddleware<State>],
	targets: &MiddlewareTargets<'_>,
	problems: &mut Vec<String>,
) -> Vec<MiddlewareNode<State>> {
	let mut middleware = Vec::new();
	for declaration in declarations {
		match declaration
			.filter_contract()
			.compile(&declaration.describe(), targets)
		{
			Ok(paths) => {
				let label = declaration
					.patterns
					.as_deref()
					.unwrap_or_default()
					.iter()
					.map(MiddlewarePath::label)
					.collect::<Vec<_>>()
					.join(" ");
				middleware.push(MiddlewareNode {
					pattern: Arc::from(label),
					declaration: declaration.clone(),
					paths,
				});
			}
			Err(errors) => problems.extend(errors),
		}
	}
	middleware
}

fn check_get_endpoint_view_ties<State>(
	view_nodes: &[ViewNode<State>],
	endpoints: &[ApiEndpointNode<State, ()>],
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
	api_endpoint_nodes: Vec<ApiEndpointNode<State, ()>>,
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
			if let BuildAssets::Browser(browser) = &snapshot.metadata.assets {
				let metadata = &immediate_packs[&pack.id];
				let (css_bundle_urls, styles) =
					pack.stylesheet_mapping(vorma_contract::packs::PackStyleSources {
						views: client_views,
						error_views: &browser.error_views,
					});
				if metadata.css_bundle_urls != css_bundle_urls || metadata.styles != styles {
					return Err(ServingPlanError {
						problems: vec![format!(
							"immediate_pack {:?}: the build's stylesheet mapping differs from its view or error modules",
							pack.id
						)],
					});
				}
			}
			let shell = parts.view_by_authored_pattern[pack.shell_pattern.as_str()];
			parts.view_nodes[shell].packs.push(pack.id);
		}
		let mut problems = Vec::new();
		let api_endpoint_nodes: Vec<_> = parts
			.api_endpoint_nodes
			.into_iter()
			.map(|node| {
				let key = format!("{} {}", node.declaration.method, node.declaration.pattern);
				node.bind(&declarations.endpoint_versions[&key], &mut problems)
			})
			.collect();
		if !problems.is_empty() {
			return Err(ServingPlanError { problems });
		}
		Ok(Self {
			#[cfg(feature = "coherence")]
			query_rules: api_endpoint_nodes
				.iter()
				.filter(|node| {
					node.declaration.tracked
						&& node.declaration.kind == crate::ApiEndpointKind::Query
				})
				.flat_map(|node| std::iter::once(node).chain(node.additional.values()))
				.map(|node| (node.version.clone(), node.declaration.rule.clone()))
				.collect(),
			snapshot,
			view_nodes: parts.view_nodes,
			view_matcher: parts.view_matcher,
			view_by_authored_pattern: parts.view_by_authored_pattern,
			not_found_view: parts.not_found_view,
			api_endpoint_nodes,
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
		let middleware = compile_middlewares(
			&declarations.task_middlewares,
			&MiddlewareTargets {
				views: view_nodes
					.iter()
					.map(|node| node.compiled_pattern.as_pattern())
					.collect(),
				endpoints: endpoints
					.iter()
					.map(|node| {
						(
							node.declaration.method.as_str(),
							node.compiled_pattern.as_pattern(),
						)
					})
					.collect(),
				has_not_found_view: not_found_view.is_some(),
			},
			&mut problems,
		);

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
			&middleware,
			Some(client_views),
			immediate_packs_metadata,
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
	/// An invalid path segment still belongs to its winning pattern. Retain
	/// the entire chain so middleware and access checks use the same route.
	/// `None` for a request that matches no pattern.
	pub(crate) fn classify(
		&self,
		method: &Method,
		path: &str,
	) -> Option<ClassifiedRequest<'_, State>> {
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
				return Some(ClassifiedRequest::ApiEndpoint {
					node: &self.api_endpoint_nodes[*endpoint.value],
					decoded_match: decode_match(&endpoint.params, &endpoint.splat_values),
				});
			}
		}
		let matches = view?;
		let mut positions = Vec::with_capacity(matches.len());
		for matched in matches {
			positions.push(ViewPosition {
				node: &self.view_nodes[*matched.value],
				decoded_match: decode_match(&matched.params, &matched.splat_values),
			});
		}
		Some(ClassifiedRequest::View { positions })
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
		if let Some(error) = vorma_contract::view_param_conflict(
			(parent.pattern, &parent.compiled_pattern),
			(node.pattern, &node.compiled_pattern),
		) {
			problems.push(error);
		}
	}
}

pub(crate) fn validate_packs<State>(
	views: &[View<State>],
	endpoints: &[ApiEndpoint<State>],
	immediate_packs: &[ImmediatePackDeclaration],
	middleware: &[MiddlewareNode<State>],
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
		for member in &pack.members {
			use crate::declarations::ImmediatePackMember;
			let pattern = match *member {
				ImmediatePackMember::Local(pattern) | ImmediatePackMember::Server(pattern) => {
					pattern
				}
			};
			let strict = registry.chain(pattern).is_some_and(|chain| {
				chain
					.iter()
					.any(|&index| views[index].reject_unknown_search_params)
			});
			let resolution = match member {
				ImmediatePackMember::Server(_) => PackResolution::Server,
				ImmediatePackMember::Local(_) if strict => PackResolution::StrictSearch,
				ImmediatePackMember::Local(_) => PackResolution::Local,
			};
			if routes.insert(pattern.to_owned(), resolution).is_some() {
				problems.push(format!(
					"immediate_pack {:?}: duplicate route pattern {pattern:?}",
					pack.id
				));
			}
		}
		let mut contract = ImmediatePackContract {
			id: pack.id.clone(),
			shell_pattern: pack.shell_pattern.to_owned(),
			routes,
			path_guards: BTreeMap::new(),
			server_checks: Default::default(),
		};
		let get_middleware = middleware
			.iter()
			.filter(|node| node.declaration.selects_method(&Method::GET))
			.map(|node| &node.paths);
		match contract.expected_server_checks(get_middleware) {
			Ok(checks) => contract.server_checks = checks,
			Err(error) => problems.push(error),
		}
		pack_contracts.push(contract);
	}
	problems.extend(
		registry.compile_packs(
			&mut pack_contracts,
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
