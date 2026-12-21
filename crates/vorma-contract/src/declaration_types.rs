//! Validate the exported graph once at each trust boundary. Public names
//! connect references for inspection and generation. Admission sees structural
//! identities, so neither spelling changes nor unrelated declarations leak
//! across the API and page boundaries.

use primitives_rs::__internal::tsgen::strongly_connected_components_in_dependency_order;
use primitives_rs::tsgen::render::{TsContractError, validate_type_def, validate_type_ref};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use crate::contract::{
	ApiEndpointKind, ClientContract, DeclarationContractBody, ENDPOINT_DOMAIN, FieldPresence,
	MAX_DECLARATION_BYTES, MAX_RECURSIVE_TYPE_WORK, MAX_TYPE_DEPTH, PAGE_DOMAIN, PROTOCOL_VERSION,
	REPLY_DOMAIN, ResponseCachePolicy, SUBSCRIPTION_DOMAIN, SUBSCRIPTION_METHOD,
	TypeDeclarationContract as Definition, TypeExpressionContract as Expression,
	TypeFieldContract as Field, TypesContract, VIEW_REQUEST_METHOD, wire_types::fingerprint,
};
use crate::middleware::{RequestRequirements, overlaps_subscription};
use crate::search::{SearchFieldShape, SearchJsonNode, SearchScalar, SearchShape};
use primitives_rs::path_matcher::{PatternComparison, patterns_can_match_one_path};

mod json;

impl TypesContract {
	pub(crate) fn roots(&self) -> impl Iterator<Item = &Expression> {
		[&self.input, &self.output, &self.error]
			.into_iter()
			.flatten()
	}
}

impl DeclarationContractBody {
	/// Validate the resolved declaration graph and derive the independent
	/// protocol, page and API identities used by client and server.
	pub fn client_contract(&self) -> Result<ClientContract, crate::ClientContractError> {
		let versions = self
			.type_identities()
			.map_err(crate::ClientContractError::Type)?;
		self.check_transport()
			.map_err(crate::ClientContractError::Transport)?;
		Ok(versions)
	}

	fn type_identities(&self) -> Result<ClientContract, String> {
		let definitions = DefinitionIndex::new(&self.type_declarations)?;
		for root in self.page_types().chain(
			self.api_endpoints
				.iter()
				.flat_map(|endpoint| endpoint.types.roots()),
		) {
			definitions.check(root, &BTreeSet::new())?;
			validate_type_ref(root).map_err(validation_message)?;
		}
		let identities = definitions.identities()?;
		definitions.check_json_values(self)?;
		definitions.check_json_contracts(self)?;
		let resolve = |expression: &Expression| {
			identities
				.expression(expression, &BTreeMap::new())
				.map(|id| id.digest)
		};
		let types = |types: &TypesContract| -> Result<_, String> {
			let [input, output, error] = types
				.roots_by_role()
				.map(|value| value.map(resolve).transpose());
			Ok([input?, output?, error?])
		};
		let mut loaders = Vec::new();
		for view in &self.server_view_loaders {
			let value = (
				view.requires_server_read,
				view.transition_mode,
				view.reject_unknown_search_params,
				search_identity(view.search_shape.as_ref())?,
				search_identity(view.client_only_search_shape.as_ref())?,
				view.client_only_search_type
					.as_ref()
					.map(resolve)
					.transpose()?,
				types(&view.types)?,
			);
			loaders.push((&view.pattern, value));
		}
		let mut views = Vec::new();
		for view in &self.client_views {
			let value = (
				view.transition_mode,
				view.reject_unknown_search_params,
				search_identity(view.client_only_search_shape.as_ref())?,
				view.client_only_search_type
					.as_ref()
					.map(resolve)
					.transpose()?,
			);
			views.push((&view.pattern, value));
		}
		let fallback = self
			.not_found_view
			.as_ref()
			.map(|view| {
				view.types
					.as_ref()
					.map(types)
					.transpose()
					.map(|types| (view.requires_server_read, types))
			})
			.transpose()?;
		let requirements = RequestRequirements::new(&self.middleware)?;
		let mut endpoint_versions = BTreeMap::new();
		let mut reply_shapes = BTreeMap::new();
		for endpoint in &self.api_endpoints {
			let matched = if requirements.is_empty() {
				Default::default()
			} else {
				let target = crate::compile_api_pattern(&endpoint.pattern)?;
				requirements.matching(&endpoint.method, |left| {
					patterns_can_match_one_path(PatternComparison {
						left,
						right: target.as_pattern(),
					})
				})
			};
			if endpoint.request_policy.cache == ResponseCachePolicy::PublicReuse {
				if endpoint.api_endpoint_kind == ApiEndpointKind::Mutation {
					return Err(format!(
						"{} {}: a mutation cannot permit response reuse",
						endpoint.method, endpoint.pattern
					));
				}
				if !matched.per_request.is_empty() {
					return Err(format!(
						"{} {}: query reuse requires every matching middleware to allow response reuse",
						endpoint.method, endpoint.pattern
					));
				}
			}
			let wire_types = types(&endpoint.types)?;
			if let Some(reply) = &endpoint.reply_contract {
				let [_, output, declared_error] = &wire_types;
				let shape = fingerprint((
					REPLY_DOMAIN,
					endpoint.api_endpoint_response_kind,
					output,
					declared_error,
				));
				if let Some(previous) = reply_shapes.insert(reply.clone(), shape.clone())
					&& previous != shape
				{
					return Err(format!(
						"{} {}: the shared reply contract has inconsistent transports, output or declared errors",
						endpoint.method, endpoint.pattern
					));
				}
			}
			let version = fingerprint((
				ENDPOINT_DOMAIN,
				PROTOCOL_VERSION,
				endpoint.semantic_revision,
				&endpoint.reply_contract,
				&endpoint.redirect_patterns,
				endpoint.request_policy,
				matched.revisions,
				&endpoint.method,
				&endpoint.pattern,
				endpoint.api_endpoint_kind,
				endpoint.api_endpoint_response_kind,
				endpoint.api_endpoint_input_kind,
				endpoint.reject_unknown_search_params,
				search_identity(endpoint.search_shape.as_ref())?,
				wire_types,
			));
			endpoint_versions.insert(format!("{} {}", endpoint.method, endpoint.pattern), version);
		}
		let mut page_patterns = Vec::new();
		if !requirements.is_empty() {
			for pattern in self
				.server_view_loaders
				.iter()
				.map(|view| &view.pattern)
				.chain(self.client_views.iter().map(|view| &view.pattern))
			{
				page_patterns.push(crate::compile_view_pattern(pattern)?);
			}
		}
		let page_requests = requirements.matching(VIEW_REQUEST_METHOD, |left| {
			self.not_found_view.is_some()
				|| page_patterns.iter().any(|view| {
					patterns_can_match_one_path(PatternComparison {
						left,
						right: view.as_pattern(),
					})
				})
		});
		loaders.sort_by_key(|row| row.0);
		views.sort_by_key(|row| row.0);
		// Bundled clients can retain local route selection across deployments.
		// Changes to precedence, middleware or response reuse requirements
		// must invalidate that selection.
		let mut packs = self.immediate_packs.iter().collect::<Vec<_>>();
		packs.sort_unstable_by_key(|pack| &pack.id);
		Ok(ClientContract {
			protocol_version: PROTOCOL_VERSION,
			contract_version: fingerprint((
				PAGE_DOMAIN,
				loaders,
				views,
				fallback,
				packs,
				page_requests.revisions,
				page_requests.per_request,
			)),
			live_version: fingerprint((
				SUBSCRIPTION_DOMAIN,
				PROTOCOL_VERSION,
				requirements
					.matching(SUBSCRIPTION_METHOD, overlaps_subscription)
					.revisions,
			)),
			endpoint_versions,
			reply_shapes,
		})
	}
}

impl TypesContract {
	fn roots_by_role(&self) -> [Option<&Expression>; 3] {
		[
			self.input.as_ref(),
			self.output.as_ref(),
			self.error.as_ref(),
		]
	}
}

// Offline documents are untrusted. Preserve the failure class and position
// without reflecting names, literal values or source snippets to diagnostics.
fn validation_message(error: TsContractError) -> &'static str {
	match error {
		TsContractError::InvalidArrayLength => "invalid fixed array length",
		TsContractError::InvalidIntegerDomain => "invalid integer domain",
		TsContractError::InvalidTypeName { .. } => "invalid declaration or parameter name",
		TsContractError::InvalidTypeReferenceName { .. } => "invalid type reference name",
		TsContractError::DuplicatePropertyName { .. } => "duplicate property name",
		TsContractError::IntegerRangeExceedsJsPrecision { .. } => {
			"integer exceeds the portable numeric range"
		}
	}
}

struct DefinitionIndex<'a> {
	definitions: &'a [Definition],
	by_name: BTreeMap<&'a str, usize>,
}

impl<'a> DefinitionIndex<'a> {
	fn new(definitions: &'a [Definition]) -> Result<Self, String> {
		let mut by_name = BTreeMap::new();
		for (index, def) in definitions.iter().enumerate() {
			if by_name.insert(def.name(), index).is_some() {
				return Err(format!("duplicate declaration at index {index}"));
			}
		}
		Ok(Self {
			definitions,
			by_name,
		})
	}

	fn check(&self, root: &Expression, params: &BTreeSet<&str>) -> Result<usize, String> {
		let mut pending = vec![(root, 1usize)];
		let mut count = 0;
		while let Some((expr, depth)) = pending.pop() {
			count += 1 + match expr {
				Expression::StringLiteral(text) | Expression::Parameter(text) => text.len(),
				Expression::Named { name, .. } => name.len(),
				Expression::Object(fields) => {
					fields.iter().map(|field| field.name().len()).sum::<usize>()
				}
				_ => 0,
			};
			if depth > MAX_TYPE_DEPTH {
				return Err("declaration exceeds the supported expression depth".into());
			}
			match expr {
				Expression::Raw(_) => {
					return Err("raw TypeScript has no Vorma wire shape. Declare its structured transport representation in TsGen".into());
				}
				Expression::Named {
					name, type_args, ..
				} => {
					let Some(&index) = self.by_name.get(name.as_str()) else {
						return Err("missing type declaration".into());
					};
					if params.contains(name.as_str()) {
						return Err("parameter shadows referenced declaration".into());
					}
					if self.definitions[index].type_params().len() != type_args.len() {
						return Err("incorrect number of type arguments".into());
					}
				}
				Expression::Parameter(name) if !params.contains(name.as_str()) => {
					return Err("unbound type parameter".into());
				}
				_ => {}
			}
			expr.visit_children(&mut |child| pending.push((child, depth + 1)));
		}
		Ok(count)
	}

	fn identities(&self) -> Result<Identities<'a>, String> {
		let mut dependencies = Vec::new();
		let mut sizes = Vec::new();
		for (index, def) in self.definitions.iter().enumerate() {
			let params = def
				.type_params()
				.iter()
				.map(String::as_str)
				.collect::<BTreeSet<_>>();
			if params.len() != def.type_params().len() {
				return Err(format!("duplicate type parameter in declaration {index}"));
			}
			sizes.push(
				self.check(def.type_ref(), &params)
					.map_err(|problem| format!("type declaration {index}: {problem}"))?,
			);
			validate_type_def(def).map_err(|error| {
				format!("type declaration {index}: {}", validation_message(error))
			})?;
			dependencies.push(
				def.type_ref()
					.referenced_names()
					.into_iter()
					.map(|name| self.by_name[name.as_str()])
					.collect::<Vec<_>>(),
			);
		}
		let aliases = self.unguarded_dependencies();
		let mut targets = (0..self.definitions.len()).collect::<Vec<_>>();
		for component in strongly_connected_components_in_dependency_order(&aliases) {
			if component.len() > 1 || aliases[component[0]].contains(&component[0]) {
				return Err(format!(
					"recursive type declaration {} has no enclosing value constructor",
					component[0]
				));
			}
			let index = component[0];
			if let Some((_, target)) = self.definitions[index].forwarding_alias() {
				targets[index] = targets[self.by_name[target]];
			}
		}
		// Erase aliases before classifying a cycle. A reference through an
		// alias must have the same identity as a direct recursive edge.
		for edge in dependencies.iter_mut().flatten() {
			*edge = targets[*edge];
		}
		let mut identities = Identities {
			by_name: self
				.by_name
				.iter()
				.map(|(name, index)| (*name, targets[*index]))
				.collect(),
			values: vec![Identity::atomic(String::new()); targets.len()],
			remaining_set_bytes: Cell::new(MAX_DECLARATION_BYTES),
		};
		let mut remaining = MAX_RECURSIVE_TYPE_WORK;
		for component in strongly_connected_components_in_dependency_order(&dependencies) {
			let definition = |index: usize| &self.definitions[index];
			if component.len() == 1 && !dependencies[component[0]].contains(&component[0]) {
				let index = component[0];
				if targets[index] == index {
					identities.values[index] = identities.definition(definition(index))?;
				}
				continue;
			}
			// Start with one class for the cycle. Split by local structure
			// and the preceding class of each dependency until stable.
			// This is independent of both traversal order and alias names.
			let cost = component.iter().map(|i| sizes[*i]).sum::<usize>();
			let mut class_count = 1;
			loop {
				remaining = remaining
					.checked_sub(cost)
					.ok_or("recursive type graph exceeds the normalization work limit")?;
				let signatures = component
					.iter()
					.map(|&index| {
						let def = definition(index);
						Ok::<_, String>((
							identities.values[index].digest.clone(),
							identities.definition(def)?.digest,
						))
					})
					.collect::<Result<Vec<_>, _>>()?;
				let classes = signatures
					.iter()
					.collect::<BTreeSet<_>>()
					.into_iter()
					.enumerate()
					.map(|(index, shape)| (shape, index))
					.collect::<BTreeMap<_, _>>();
				let stable = classes.len() == class_count;
				let group = stable.then(|| fingerprint(classes.keys().collect::<Vec<_>>()));
				for (&index, signature) in component.iter().zip(&signatures) {
					let class = classes[signature];
					let id = match &group {
						Some(group) => fingerprint((group, class)),
						None => class.to_string(),
					};
					identities.values[index] = Identity::atomic(id);
				}
				if stable {
					break;
				}
				class_count = classes.len();
			}
		}
		Ok(identities)
	}
}

struct Identities<'a> {
	by_name: BTreeMap<&'a str, usize>,
	values: Vec<Identity>,
	remaining_set_bytes: Cell<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SetKind {
	Union,
	Intersection,
}

// Retain the immediate members of non-recursive sets. A reference can then
// contribute those same members to a containing set without expanding a tree.
// Generic declarations and recursive classes are opaque until applied.
#[derive(Clone)]
struct Identity {
	digest: String,
	members: Option<(SetKind, Rc<BTreeSet<String>>)>,
}

impl Identity {
	fn atomic(digest: String) -> Self {
		Self {
			digest,
			members: None,
		}
	}
}

impl Identities<'_> {
	fn definition(&self, def: &Definition) -> Result<Identity, String> {
		let params = def
			.type_params()
			.iter()
			.enumerate()
			.map(|(index, name)| (name.as_str(), index))
			.collect();
		let identity = self.expression(def.type_ref(), &params)?;
		if def.type_params().is_empty() {
			Ok(identity)
		} else {
			Ok(Identity::atomic(fingerprint((
				def.type_params().len(),
				identity.digest,
			))))
		}
	}

	fn expression(
		&self,
		expr: &Expression,
		params: &BTreeMap<&str, usize>,
	) -> Result<Identity, String> {
		let nested = |expr: &Expression| {
			self.expression(expr, params)
				.map(|id| Expression::named(id.digest))
		};
		let shape = match expr {
			Expression::Documented { type_ref, .. } => return self.expression(type_ref, params),
			Expression::Parameter(name) => Expression::Parameter(params[name.as_str()].to_string()),
			Expression::Named {
				name, type_args, ..
			} if type_args.is_empty() => return Ok(self.values[self.by_name[name.as_str()]].clone()),
			Expression::Named {
				name,
				type_args,
				key,
			} => Expression::Named {
				key: *key,
				name: self.values[self.by_name[name.as_str()]].digest.clone(),
				type_args: type_args.iter().map(nested).collect::<Result<_, _>>()?,
			},
			Expression::Object(fields) => {
				let mut fields = fields
					.iter()
					.map(|field| {
						nested(field.type_ref())
							.map(|expr| Field::new(field.name(), expr, field.presence()))
					})
					.collect::<Result<Vec<_>, _>>()?;
				fields.sort_unstable_by(|left, right| left.name().cmp(right.name()));
				Expression::Object(fields)
			}
			Expression::Union(_) | Expression::Nullable(_) => {
				return self.set_identity(SetKind::Union, expr, params);
			}
			Expression::Intersection(_) => {
				return self.set_identity(SetKind::Intersection, expr, params);
			}
			_ => expr.try_map_children(&mut |child| nested(child))?,
		};
		Ok(Identity::atomic(fingerprint(shape)))
	}

	fn set_identity(
		&self,
		kind: SetKind,
		expr: &Expression,
		params: &BTreeMap<&str, usize>,
	) -> Result<Identity, String> {
		let mut pending = vec![expr];
		let mut members = BTreeSet::new();
		let mut merged = BTreeSet::new();
		let mut sole = None;
		while let Some(item) = pending.pop() {
			match item {
				Expression::Documented { type_ref, .. } => pending.push(type_ref),
				Expression::Union(parts) if kind == SetKind::Union => pending.extend(parts),
				Expression::Intersection(parts) if kind == SetKind::Intersection => {
					pending.extend(parts)
				}
				Expression::Nullable(item) if kind == SetKind::Union => {
					pending.push(item);
					pending.push(&Expression::Null);
				}
				_ => {
					let id = self.expression(item, params)?;
					if let Some((nested_kind, nested)) = &id.members
						&& *nested_kind == kind
					{
						if merged.insert(id.digest) {
							self.remaining_set_bytes.set(
								self.remaining_set_bytes
									.get()
									.checked_sub(nested.iter().map(String::len).sum::<usize>())
									.ok_or("type graph exceeds the set normalization work limit")?,
							);
							members.extend(nested.iter().cloned());
						}
					} else {
						members.insert(id.digest.clone());
						sole = Some(id);
					}
				}
			}
		}
		if members.len() == 1 {
			return Ok(sole.expect("singleton sets preserve their member identity"));
		}
		let items = members.iter().map(Expression::named).collect();
		let digest = fingerprint(match kind {
			SetKind::Union => Expression::Union(items),
			SetKind::Intersection => Expression::Intersection(items),
		});
		Ok(Identity {
			digest,
			members: Some((kind, Rc::new(members))),
		})
	}
}

// URL encoding has additional semantics beyond the handler's input type.
// JSON search schemas carry local node indices. Erase their allocation order
// with the same graph algorithm as the enclosing declaration.
pub(crate) fn search_identity(shape: Option<&SearchShape>) -> Result<Option<String>, String> {
	let Some(shape) = shape else { return Ok(None) };
	let digest = match shape {
		SearchShape::Object { fields } => {
			let mut values = Vec::new();
			for (name, field) in fields {
				values.push((name, field.optional, search_field_identity(&field.shape)?));
			}
			fingerprint(values)
		}
		SearchShape::Record { key, value } => {
			if let Some(values) = key.values() {
				crate::search::check_strings(values)?;
			}
			fingerprint((key.values(), search_field_identity(value)?))
		}
	};
	Ok(Some(digest))
}

fn search_field_identity(field: &SearchFieldShape) -> Result<String, String> {
	if let SearchFieldShape::ScalarArray {
		length: Some(length),
		..
	} = field
		&& u32::try_from(*length).is_err()
	{
		return Err("invalid search array length".into());
	}
	match field {
		SearchFieldShape::Scalar(scalar) | SearchFieldShape::ScalarArray { item: scalar, .. } => {
			match scalar {
				SearchScalar::Integer(domain) if !domain.is_valid() => {
					return Err("invalid search integer domain".into());
				}
				SearchScalar::IntegerString(domain) if !domain.is_valid() => {
					return Err("invalid search integer domain".into());
				}
				_ => {}
			}
			if let SearchScalar::String {
				values: Some(values),
			} = scalar
			{
				crate::search::check_strings(values)?;
			}
			Ok(fingerprint(field))
		}
		SearchFieldShape::Json { schema, value } => {
			crate::search::check_json_schema(schema)?;
			let name = |node: usize| format!("Node{node}");
			let reference = |index: &usize| Expression::named(name(*index));
			let definitions = schema
				.iter()
				.enumerate()
				.map(|(index, node)| {
					let body = match node {
						SearchJsonNode::String => Expression::String,
						SearchJsonNode::Literal(text) => Expression::string_literal(text),
						SearchJsonNode::Number => Expression::Number,
						SearchJsonNode::Float32 => Expression::Float32,
						SearchJsonNode::Integer(domain) => Expression::Integer(*domain),
						SearchJsonNode::IntegerString(domain) => Expression::IntegerString(*domain),
						SearchJsonNode::FixedArray { item, length } => {
							Expression::fixed_array(reference(item), *length)
						}
						SearchJsonNode::Boolean => Expression::Bool,
						SearchJsonNode::Null => Expression::Null,
						SearchJsonNode::Nullable(item) => Expression::nullable(reference(item)),
						SearchJsonNode::Array(item) => Expression::array(reference(item)),
						SearchJsonNode::Tuple(items) => {
							Expression::Tuple(items.iter().map(reference).collect())
						}
						SearchJsonNode::Union(items) => {
							Expression::Union(items.iter().map(reference).collect())
						}
						SearchJsonNode::Intersection(items) => {
							Expression::Intersection(items.iter().map(reference).collect())
						}
						SearchJsonNode::Object(fields) => Expression::Object(
							fields
								.iter()
								.map(|(name, field)| {
									let presence = if field.optional {
										FieldPresence::Optional
									} else {
										FieldPresence::Required
									};
									Field::new(name, reference(&field.node), presence)
								})
								.collect(),
						),
						SearchJsonNode::Record { key, item } => {
							let key = match key.values() {
								None => Expression::String,
								Some(values) => Expression::Union(
									values.iter().map(Expression::string_literal).collect(),
								),
							};
							Expression::record(
								primitives_rs::tsgen::declarations::RecordExpression {
									key,
									value: reference(item),
								},
							)
						}
					};
					Definition::new(name(index), body)
				})
				.collect::<Vec<_>>();
			let identities = DefinitionIndex::new(&definitions)?.identities()?;
			let root = identities.values.first().ok_or("empty search type graph")?;
			Ok(fingerprint((value, &root.digest)))
		}
	}
}
