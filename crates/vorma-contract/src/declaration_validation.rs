//! Check every declaration before a client can use its protocol identities.
use std::collections::{BTreeMap, HashSet};
use std::fmt;

use primitives_rs::path_matcher::{FlatMatcher, NestedPattern, Segment};
use primitives_rs::tsgen::{TypeGraph, TypeRegistry};

use crate::contract::{
	API_ENDPOINT_METHODS, ApiEndpointContract, ApiEndpointInputKind, ApiEndpointKind,
	ApiEndpointResponseKind, CONTRACT_FORMAT_VERSION, DeclarationContractBody,
	NOT_FOUND_VIEW_PATTERN, TransitionMode, TypeDeclarationContract, TypeExpressionContract,
	VIEW_REQUEST_METHOD,
};
use crate::declaration_types::search_identity;
use crate::form::check_form_fields;
use crate::packs::ViewRegistry;
use crate::search::{
	ChainSearchOwner, SearchOwnerKind, SearchShape, find_chain_search_collisions, shape_from_graph,
	validate_client_only_search,
};
use crate::wire::PackResolution;
use crate::{compile_api_pattern, compile_view_pattern};

/// Why a declaration cannot produce a usable client contract.
#[derive(Debug, PartialEq, Eq)]
pub enum ClientContractError {
	/// A referenced type cannot describe a transport value.
	Type(String),
	/// The routes or their declared input sources are inconsistent.
	Transport(String),
}

impl fmt::Display for ClientContractError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Type(message) | Self::Transport(message) => f.write_str(message),
		}
	}
}

impl std::error::Error for ClientContractError {}

/// Validate the endpoint intent and search policy for this HTTP method.
pub fn validate_endpoint_method(
	kind: ApiEndpointKind,
	method: &str,
	reject_unknown_search_params: bool,
) -> Result<(), String> {
	if !API_ENDPOINT_METHODS.contains(&method) {
		return Err(format!("{method} is not an endpoint method"));
	}
	if kind == ApiEndpointKind::Mutation && method == VIEW_REQUEST_METHOD {
		return Err("a mutation endpoint cannot use GET because GET must be safe".into());
	}
	if reject_unknown_search_params && method != VIEW_REQUEST_METHOD {
		return Err("reject_unknown_search_params applies only to GET endpoints".into());
	}
	Ok(())
}

/// Select the input transport for a non-unit endpoint value.
pub fn endpoint_value_input(method: &str) -> ApiEndpointInputKind {
	if method == VIEW_REQUEST_METHOD {
		ApiEndpointInputKind::Search
	} else {
		ApiEndpointInputKind::Json
	}
}

/// Forms need a body even when they contain no fields.
pub fn endpoint_form_input(method: &str) -> Result<ApiEndpointInputKind, &'static str> {
	if method == VIEW_REQUEST_METHOD {
		return Err("a GET endpoint reads search parameters, so it cannot take form input");
	}
	Ok(ApiEndpointInputKind::FormData)
}

impl ApiEndpointContract {
	fn validate_input(&self) -> Result<(), &'static str> {
		use ApiEndpointInputKind::{FormData, Json, None, Search};
		let source = self.api_endpoint_input_kind;
		if (source == None) != self.types.input.is_none() {
			return Err("the input source and declared input type disagree");
		}
		if (source == Search) != self.search_shape.is_some() {
			return Err("only a search input must include a search shape");
		}
		match source {
			FormData => {
				endpoint_form_input(&self.method)?;
			}
			Json | Search if source != endpoint_value_input(&self.method) => {
				return Err(
					"a GET endpoint reads search parameters and other methods read the body",
				);
			}
			_ => {}
		}
		if self.api_endpoint_response_kind == ApiEndpointResponseKind::EventStream
			&& self.types.output.is_none()
		{
			return Err("a stream must declare an event type");
		}
		Ok(())
	}

	fn validate_redirects(&self) -> Result<(), &'static str> {
		if let Some(reply) = &self.reply_contract {
			if reply.meaning.trim().is_empty() {
				return Err("a shared reply contract must specify its meaning");
			}
		} else if !self.redirect_patterns.is_empty() {
			return Err("typed redirects require a shared reply contract");
		}
		if !self
			.redirect_patterns
			.is_sorted_by(|left, right| left < right)
		{
			return Err("declare each redirect pattern once in sorted order");
		}
		for pattern in &self.redirect_patterns {
			compile_api_pattern(pattern).map_err(|_| "invalid typed redirect pattern")?;
		}
		Ok(())
	}
}

// JSON bodies and response types need only the symbolic declarations. Expand
// concrete applications only when a transport must inspect their fields.
struct InputGraphs<'a> {
	definitions: &'a [TypeDeclarationContract],
	registry: Option<TypeRegistry>,
}

impl InputGraphs<'_> {
	fn graph(&mut self, input: &TypeExpressionContract) -> Result<TypeGraph, String> {
		let registry = match &self.registry {
			Some(registry) => registry,
			None => {
				let mut registry = TypeRegistry::default();
				for def in self.definitions {
					registry
						.try_define(def.with_public_name_keys())
						.map_err(|error| error.to_string())?;
				}
				self.registry.insert(registry)
			}
		};
		TypeGraph::new(input.with_public_name_keys(), registry).map_err(|error| error.to_string())
	}

	fn check_search(
		&mut self,
		input: Option<&TypeExpressionContract>,
		shape: Option<&SearchShape>,
		kind: SearchOwnerKind,
	) -> Result<(), String> {
		let (input, shape) = match (input, shape) {
			(None, None) => return Ok(()),
			(Some(input), Some(shape)) => (input, shape),
			_ => return Err("the search input type and search shape must occur together".into()),
		};
		let graph = self.graph(input)?;
		let derived = shape_from_graph(&graph).map_err(|error| error.to_string())?;
		let derived = match kind {
			SearchOwnerKind::Server => derived,
			SearchOwnerKind::ClientOnly => {
				validate_client_only_search(derived).map_err(|error| error.to_string())?
			}
		};
		if &derived != shape && search_identity(Some(&derived))? != search_identity(Some(shape))? {
			return Err("the search shape disagrees with the declared input type".into());
		}
		Ok(())
	}
}

/// Compare the shared dynamic segments of a declared layout and its immediate child.
pub fn view_param_conflict(
	(parent, parent_pattern): (&str, &NestedPattern),
	(child, child_pattern): (&str, &NestedPattern),
) -> Option<String> {
	for (ancestor, descendant) in parent_pattern
		.as_pattern()
		.segments()
		.iter()
		.zip(child_pattern.as_pattern().segments())
	{
		if let (
			Segment::Dynamic {
				param_name: expected,
			},
			Segment::Dynamic { param_name: actual },
		) = (ancestor, descendant)
			&& actual != expected
		{
			return Some(format!(
				"view patterns: {child:?} names the dynamic segment {actual:?} where its parent {parent:?} names it {expected:?}"
			));
		}
	}
	None
}

struct ViewInputs<'a> {
	pattern: &'a str,
	location: Option<&'a str>,
	transition: TransitionMode,
	server: Option<&'a SearchShape>,
	client: Option<&'a SearchShape>,
	client_type: Option<&'a TypeExpressionContract>,
	reject_unknown: bool,
}

impl DeclarationContractBody {
	fn view_inputs(&self) -> impl Iterator<Item = ViewInputs<'_>> {
		self.server_view_loaders
			.iter()
			.map(|loader| ViewInputs {
				pattern: &loader.pattern,
				location: loader.location.as_deref(),
				transition: loader.transition_mode,
				server: loader.search_shape.as_ref(),
				client: loader.client_only_search_shape.as_ref(),
				client_type: loader.client_only_search_type.as_ref(),
				reject_unknown: loader.reject_unknown_search_params,
			})
			.chain(self.client_views.iter().map(|view| ViewInputs {
				pattern: &view.pattern,
				location: view.location.as_deref(),
				transition: view.transition_mode,
				server: None,
				client: view.client_only_search_shape.as_ref(),
				client_type: view.client_only_search_type.as_ref(),
				reject_unknown: view.reject_unknown_search_params,
			}))
	}

	/// Ensure each immediate pack leaf has a view in the renderer's resolved module mapping.
	pub fn validate_pack_modules<M>(&self, modules: &BTreeMap<String, M>) -> Result<(), String> {
		if self.immediate_packs.is_empty() {
			return Ok(());
		}
		let registry = ViewRegistry::new(
			self.view_inputs()
				.map(|view| (view.pattern, view.transition)),
		)?;
		self.check_packs(&registry, Some(modules))
	}

	fn check_packs<'a, M>(
		&'a self,
		registry: &ViewRegistry<'a>,
		modules: Option<&BTreeMap<String, M>>,
	) -> Result<(), String> {
		let mut packs = self.immediate_packs.clone();
		let problems = registry.compile_packs(
			&mut packs,
			self.api_endpoints
				.iter()
				.filter(|endpoint| endpoint.method == VIEW_REQUEST_METHOD)
				.map(|endpoint| endpoint.pattern.as_str()),
			modules,
		);
		if !problems.is_empty() {
			return Err(problems.join("\n"));
		}
		if packs != self.immediate_packs {
			return Err("immediate pack conflict guards disagree with the declared routes".into());
		}
		Ok(())
	}

	pub(crate) fn check_transport(&self) -> Result<(), String> {
		if self.format_version != CONTRACT_FORMAT_VERSION {
			return Err(format!(
				"unsupported declaration contract format version {} (expected {})",
				self.format_version, CONTRACT_FORMAT_VERSION
			));
		}
		let mut inputs = InputGraphs {
			definitions: &self.type_declarations,
			registry: None,
		};
		for loader in &self.server_view_loaders {
			inputs
				.check_search(
					loader.types.input.as_ref(),
					loader.search_shape.as_ref(),
					SearchOwnerKind::Server,
				)
				.map_err(|error| format!("view {:?}: server search: {error}", loader.pattern))?;
		}
		if let Some(view) = &self.not_found_view {
			if view.requires_server_read && view.types.is_none() {
				return Err("a client-only not-found view cannot require a server read".into());
			}
			if view
				.types
				.as_ref()
				.is_some_and(|types| types.input.is_some())
			{
				return Err("a not-found view cannot declare input".into());
			}
		}
		let views: Vec<_> = self.view_inputs().collect();
		let patterns = views
			.iter()
			.map(|view| {
				inputs
					.check_search(view.client_type, view.client, SearchOwnerKind::ClientOnly)
					.map_err(|error| {
						format!("view {:?}: client-only search: {error}", view.pattern)
					})?;
				compile_view_pattern(view.pattern)
			})
			.collect::<Result<Vec<_>, _>>()?;
		let registry = ViewRegistry::from_registrations(
			views
				.iter()
				.zip(&patterns)
				.map(|(view, pattern)| (view.pattern, view.transition, pattern.clone())),
		)?;
		for pattern in self.error_views.keys() {
			if !(registry.chain(pattern).is_some()
				|| (pattern == NOT_FOUND_VIEW_PATTERN && self.not_found_view.is_some()))
			{
				return Err(format!("error view for undeclared route {pattern:?}"));
			}
		}
		for (view, pattern) in views.iter().zip(&patterns) {
			if let [.., parent, _] = registry.chain(view.pattern).expect("registered view")
				&& let Some(error) = view_param_conflict(
					(views[*parent].pattern, &patterns[*parent]),
					(view.pattern, pattern),
				) {
				return Err(error);
			}
		}
		let owners = views.iter().map(|view| {
			let mut owners = Vec::new();
			for &index in registry.chain(view.pattern).expect("registered view") {
				let ancestor = &views[index];
				for (kind, shape) in [
					(SearchOwnerKind::Server, ancestor.server),
					(SearchOwnerKind::ClientOnly, ancestor.client),
				] {
					if let Some(shape) = shape {
						owners.push(ChainSearchOwner {
							pattern: ancestor.pattern,
							location: ancestor.location,
							kind,
							shape,
						});
					}
				}
			}
			(view.pattern, owners)
		});
		let collisions = find_chain_search_collisions(owners);
		if !collisions.is_empty() {
			let details = collisions
				.into_iter()
				.map(|collision| collision.to_string())
				.collect::<Vec<_>>()
				.join("\n- ");
			return Err(format!(
				"search parameter key collision across route chain:\n- {details}"
			));
		}
		self.check_endpoints(&patterns, &mut inputs)?;
		self.check_packs::<()>(&registry, None)?;
		for pack in &self.immediate_packs {
			for (pattern, resolution) in &pack.routes {
				let strict = registry
					.chain(pattern)
					.expect("validated pack route")
					.iter()
					.any(|&index| views[index].reject_unknown);
				if *resolution != PackResolution::Server
					&& strict != (*resolution == PackResolution::StrictSearch)
				{
					return Err(format!(
						"immediate pack {:?} disagrees with the search policy of {pattern:?}",
						pack.id
					));
				}
			}
		}
		Ok(())
	}

	fn check_endpoints(
		&self,
		patterns: &[NestedPattern],
		inputs: &mut InputGraphs<'_>,
	) -> Result<(), String> {
		let get_views: HashSet<_> = patterns
			.iter()
			.map(|pattern| pattern.as_pattern().match_tie_key())
			.collect();
		let mut registrations = BTreeMap::<_, Vec<_>>::new();
		for endpoint in &self.api_endpoints {
			let method = endpoint.method.as_str();
			let pattern = &endpoint.pattern;
			let label = || {
				endpoint
					.location
					.clone()
					.unwrap_or_else(|| format!("api_endpoints {method} {pattern:?}"))
			};
			validate_endpoint_method(
				endpoint.api_endpoint_kind,
				method,
				endpoint.reject_unknown_search_params,
			)
			.map_err(|error| format!("{}: {error}", label()))?;
			endpoint
				.validate_input()
				.and_then(|()| endpoint.validate_redirects())
				.map_err(|error| format!("{}: {error}", label()))?;
			match endpoint.api_endpoint_input_kind {
				ApiEndpointInputKind::Search => inputs.check_search(
					endpoint.types.input.as_ref(),
					endpoint.search_shape.as_ref(),
					SearchOwnerKind::Server,
				),
				ApiEndpointInputKind::FormData => inputs
					.graph(endpoint.types.input.as_ref().expect("validated input type"))
					.and_then(|graph| check_form_fields(&graph)),
				ApiEndpointInputKind::Json | ApiEndpointInputKind::None => Ok(()),
			}
			.map_err(|error| format!("{}: {error}", label()))?;
			let compiled =
				compile_api_pattern(pattern).map_err(|error| format!("{}: {error}", label()))?;
			if method == VIEW_REQUEST_METHOD
				&& get_views.contains(&compiled.as_pattern().match_tie_key())
			{
				return Err(format!(
					"{}: a view and a GET endpoint match the same path at equal specificity",
					label()
				));
			}
			registrations
				.entry(method)
				.or_default()
				.push((compiled, ()));
		}
		for (method, patterns) in registrations {
			FlatMatcher::new(patterns)
				.map_err(|error| format!("api_endpoints {method}: {error}"))?;
		}
		Ok(())
	}
}
