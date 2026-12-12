//! Page and endpoint targets resolved to hrefs. A page target names one of
//! the application's view patterns; each loader at or above the pattern that
//! owns search fields must accept its own fields, every entry of the href's
//! query must reach a loader's input, and the href carries the fields as the
//! input supplied them. An endpoint target names an endpoint
//! pattern; the redirect's follow-up request must reach an endpoint with the
//! redirecting endpoint's types.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use http::Method;
use primitives_rs::path_matcher::{Pattern, Segment};
use serde_json::{Map, Value};
use vorma_contract::contract::TRANSPORT_QUERY_KEYS;
use vorma_contract::encode_path_segment;

use crate::outcome::{RedirectingApiEndpoint, ResolveTarget};
use crate::plan::{ApiEndpointNode, ClassifiedRequest, CurrentPlan, Plan, ViewNode};
use crate::result::{ApiEndpointTarget, PageTarget, RedirectStatus};
use crate::search::{QueryIndex, SearchShape, serialize_search_params, value_matches_field_shape};

/// Turns page targets into hrefs. Every handler context has one as
/// `page_hrefs`, and [`LoadedApp::page_hrefs`](crate::LoadedApp::page_hrefs)
/// returns one for code outside a request, such as host routes and background
/// jobs. Canonical links, `og:url` and hreflang alternates, pagination links,
/// and links in email can use it instead of formatting URLs by hand.
///
/// A [`Redirect`](crate::Redirect) to a [`PageTarget`] and
/// [`PageHrefs::to_href`] resolve the target by the same rules.
#[derive(Clone)]
pub struct PageHrefs {
	resolver: Arc<dyn ResolvePageTarget>,
}

impl PageHrefs {
	pub(crate) fn new(resolver: Arc<dyn ResolvePageTarget>) -> Self {
		Self { resolver }
	}

	/// Creates a `PageHrefs` that resolves every page target with
	/// `resolve_page_target_fn`, which returns the href or the reason that the
	/// target is invalid. A test uses it to build a handler context without a
	/// loaded app.
	pub fn from_resolver(
		resolve_page_target_fn: impl Fn(&PageTarget) -> Result<String, String> + Send + Sync + 'static,
	) -> Self {
		Self::new(Arc::new(resolve_page_target_fn))
	}

	/// Returns the page's path, search, and hash as a relative href.
	///
	/// The target's pattern must be a page in the current build, and the
	/// search input must fit the input of every loader at or above the
	/// pattern. Each loader reads its own part of the search input: the
	/// fields of its input struct, or every key of the search input when its
	/// input is a map. Every key of the search input must belong to one of
	/// those loaders, and each loader must accept what it parses from the
	/// href's query, as it does for a request: a map of strings reads the
	/// number `2` as the text `"2"`. Every entry of the href's query must
	/// reach the input of one of those loaders: a string field reads only the
	/// first value of `y=first&y=second`, and a number field named `page`
	/// reads no key below `page`, such as `page.x`, so search input that
	/// spells such entries is invalid. An array in the search input can hold
	/// only scalars and null, because the href repeats the array's key for each
	/// item and has no key for an item's own items or fields. The search input
	/// must omit `vorma-json` and `vorma-assets` because the server removes
	/// both keys from page queries. Path segments and search parameters get Vorma's encoding, and
	/// the hash gets the URL standard's fragment encoding. The path that the
	/// target builds must reach the target's own page: when another page
	/// pattern or a `GET` API endpoint is more specific for that path, such as
	/// `/users/new` for the target `/users/:id` with `id` set to `new` when
	/// `/users/new` is also a page, the target is invalid. A target that does
	/// not meet these conditions returns an [`HrefError`].
	///
	/// The current build is the build that the request used, for a handler
	/// context, and the build that Vorma most recently planned, for
	/// [`LoadedApp::page_hrefs`](crate::LoadedApp::page_hrefs). A redirect
	/// resolves its target against the build that the request used. In
	/// development, while Vorma rejects the latest build because its metadata
	/// cannot be read or its client views and the declarations do not form a
	/// valid request plan, every target of
	/// [`LoadedApp::page_hrefs`](crate::LoadedApp::page_hrefs) returns an
	/// [`HrefError`].
	pub fn to_href(&self, target: &PageTarget) -> Result<String, HrefError> {
		self.resolver
			.resolve_page_target(target)
			.map_err(|problem| HrefError {
				message: format!("the page target {:?} is invalid: {problem}", target.pattern),
			})
	}
}

pub(crate) trait ResolvePageTarget: Send + Sync {
	fn resolve_page_target(&self, target: &PageTarget) -> Result<String, String>;
}

impl<Resolve: Fn(&PageTarget) -> Result<String, String> + Send + Sync> ResolvePageTarget
	for Resolve
{
	fn resolve_page_target(&self, target: &PageTarget) -> Result<String, String> {
		self(target)
	}
}

impl fmt::Debug for PageHrefs {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.debug_struct("PageHrefs").finish_non_exhaustive()
	}
}

/// A [`PageTarget`] that cannot become an href: its pattern is not a page in
/// the current build, a parameter is missing, the search input does not fit
/// the loaders at or above the pattern, has a key that none of them accepts,
/// spells a query entry that none of them receives, or holds an array or an
/// object inside an array, or the path that the target builds belongs to a
/// different page or to a `GET` API endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HrefError {
	message: String,
}

impl fmt::Display for HrefError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str(&self.message)
	}
}

impl std::error::Error for HrefError {}

impl<State: Send + Sync + 'static> ResolvePageTarget for CurrentPlan<State> {
	fn resolve_page_target(&self, target: &PageTarget) -> Result<String, String> {
		self.read_serving_plan()
			.map_err(|error| error.to_string())?
			.resolve_page_target(target)
	}
}

impl<State: Send + Sync + 'static> ResolvePageTarget for Plan<State> {
	/// The href of a page target.
	fn resolve_page_target(&self, target: &PageTarget) -> Result<String, String> {
		let node = self
			.find_page_target_view_node(target.pattern)
			.ok_or_else(|| "no view loader or view declares this pattern".to_owned())?;
		let search_entries = resolve_search(node, target)?;
		let parts = HrefParts {
			kind: PatternKind::View,
			compiled_pattern: node.compiled_pattern.as_pattern(),
			pattern: node.pattern,
			params: &target.params,
			splat_values: &target.splat_values,
			search_entries,
			hash: target.hash.as_deref(),
		};
		let mut href = build_path(&parts)?;
		self.check_path_reaches_view(&href, node)?;
		append_search_and_hash(&mut href, parts);
		Ok(href)
	}
}

impl<State: Send + Sync + 'static> ResolveTarget for Plan<State> {
	/// The href of an endpoint target.
	fn resolve_api_endpoint_target(
		&self,
		redirecting: &RedirectingApiEndpoint,
		target: &ApiEndpointTarget,
		status: RedirectStatus,
	) -> Result<String, String> {
		let follow_up = follow_up_method(status, &redirecting.method);
		let node = self
			.find_api_endpoint_node(&follow_up, target.pattern)
			.ok_or_else(|| {
				format!(
					"the follow-up request uses {follow_up}, and no {follow_up} API endpoint declares this pattern"
				)
			})?;
		let types = &node.declaration.types;
		if types.output != redirecting.types.output {
			return Err(
				"its output type differs from the redirecting endpoint's output type".to_owned(),
			);
		}
		if types.declared_error != redirecting.types.declared_error {
			return Err(
				"its declared error type differs from the redirecting endpoint's declared error type"
					.to_owned(),
			);
		}
		let search_entries = if follow_up == redirecting.method && follow_up != Method::GET {
			if types.input != redirecting.types.input {
				return Err(format!(
					"the follow-up {follow_up} request carries this request's body, and its input type differs from the redirecting endpoint's input type"
				));
			}
			if target.input.is_some() {
				return Err(format!(
					"the follow-up {follow_up} request carries this request's body, so the target takes no search input"
				));
			}
			Vec::new()
		} else {
			resolve_api_endpoint_search(node, target)?
		};
		let parts = HrefParts {
			kind: PatternKind::ApiEndpoint,
			compiled_pattern: node.compiled_pattern.as_pattern(),
			pattern: node.declaration.pattern,
			params: &target.params,
			splat_values: &target.splat_values,
			search_entries,
			hash: None,
		};
		let mut href = build_path(&parts)?;
		self.check_path_reaches_api_endpoint(&follow_up, &href, node)?;
		append_search_and_hash(&mut href, parts);
		Ok(href)
	}
}

impl<State> Plan<State> {
	/// Checks that a request with the follow-up method for `path` reaches
	/// `node`. A path that the target's params and splat values build can
	/// belong to a more specific endpoint pattern, such as `/api/files/recent`
	/// for the target `/api/files/*` with the splat value `recent` when
	/// `/api/files/recent` is also an endpoint with that method, or, for a
	/// `GET` request, to a more specific view pattern.
	fn check_path_reaches_api_endpoint(
		&self,
		method: &Method,
		path: &str,
		node: &ApiEndpointNode<State>,
	) -> Result<(), String> {
		match self.classify(method, path) {
			Ok(Some(ClassifiedRequest::ApiEndpoint { node: reached, .. }))
				if std::ptr::eq(reached, node) =>
			{
				Ok(())
			}
			Ok(Some(ClassifiedRequest::ApiEndpoint { node: reached, .. })) => Err(format!(
				"the path {path:?} belongs to the {method} API endpoint {:?}",
				reached.declaration.pattern
			)),
			Ok(Some(ClassifiedRequest::View { positions })) => Err(format!(
				"the path {path:?} belongs to the view pattern {:?}",
				positions.last().map_or("", |leaf| leaf.node.pattern)
			)),
			Ok(None) => Err(format!(
				"the path {path:?} matches no {method} API endpoint"
			)),
			Err(error) => Err(format!("the path {path:?} is not a valid path: {error}")),
		}
	}

	/// Checks that a `GET` request for `path` reaches `node`. A path that
	/// the target's params and splat values build can belong to a more specific pattern, such
	/// as `/users/new` for the target `/users/:id` with `id` set to `new`
	/// when `/users/new` is also a view pattern, or to a `GET` endpoint.
	fn check_path_reaches_view(&self, path: &str, node: &ViewNode<State>) -> Result<(), String> {
		match self.classify(&Method::GET, path) {
			Ok(Some(ClassifiedRequest::View { positions }))
				if positions
					.last()
					.is_some_and(|leaf| std::ptr::eq(leaf.node, node)) =>
			{
				Ok(())
			}
			Ok(Some(ClassifiedRequest::View { positions })) => Err(format!(
				"the path {path:?} belongs to the view pattern {:?}",
				positions.last().map_or("", |leaf| leaf.node.pattern)
			)),
			Ok(Some(ClassifiedRequest::ApiEndpoint { node, .. })) => Err(format!(
				"the path {path:?} belongs to the GET API endpoint {:?}",
				node.declaration.pattern
			)),
			Ok(None) => Err(format!("the path {path:?} matches no view pattern")),
			Err(error) => Err(format!("the path {path:?} is not a valid path: {error}")),
		}
	}
}

/// The method of the request that follows a redirect, as the Fetch standard
/// defines it: 303 turns any method except `HEAD` into `GET`, 302 turns `POST`
/// into `GET`, and 307 and 308 keep the method. An endpoint's declared method
/// is never `HEAD` because the `GET` endpoint answers `HEAD` requests.
fn follow_up_method(status: RedirectStatus, method: &Method) -> Method {
	match status {
		RedirectStatus::SeeOther => Method::GET,
		RedirectStatus::Found if method == Method::POST => Method::GET,
		RedirectStatus::Found
		| RedirectStatus::TemporaryRedirect
		| RedirectStatus::PermanentRedirect => method.clone(),
	}
}

struct SearchOwner<'a> {
	shape: &'a SearchShape,
	validate_fn: fn(Value) -> bool,
	invalid_message: String,
}

struct ResolveSearchMessages<'a> {
	no_owner: &'a str,
	unread_by: &'a str,
	missed_by: &'a str,
}

/// Validates and spells a target's search input across one or more search owners.
fn resolve_target_search(
	raw_input: &Option<Result<Value, String>>,
	owners: &[SearchOwner<'_>],
	kind: PatternKind,
	messages: ResolveSearchMessages<'_>,
) -> Result<Vec<(String, String)>, String> {
	let input = match raw_input {
		None => None,
		Some(Ok(input)) => Some(input),
		Some(Err(error)) => return Err(format!("the search input cannot be serialized: {error}")),
	};
	if owners.is_empty() {
		return match input {
			None => Ok(Vec::new()),
			Some(_) => Err(messages.no_owner.to_owned()),
		};
	}
	let empty = Map::new();
	let object = match input {
		// An omitted search is an empty one; each owner decides whether that
		// satisfies it.
		None => &empty,
		Some(Value::Object(object)) => object,
		Some(_) => return Err("the search input is not an object".to_owned()),
	};
	check_search_keys(
		object,
		owners.iter().map(|owner| owner.shape),
		SearchKeyRules {
			kind,
			unread_by: messages.unread_by,
		},
	)?;
	let mut search = Map::new();
	for owner in owners {
		search.extend(project_search(owner.shape, object));
	}
	let entries = spell_search(&Value::Object(search))?;
	for owner in owners {
		let projected = project_search(owner.shape, object);
		if !input_matches_search_shape(owner.shape, &projected)
			|| !(owner.validate_fn)(Value::Object(fill_absent_required_arrays(
				owner.shape,
				projected,
			))) {
			return Err(owner.invalid_message.clone());
		}
	}
	let query = QueryIndex::new(&entries);
	let mut received = Vec::with_capacity(owners.len());
	for owner in owners {
		let parsed = query
			.parse_search(owner.shape)
			.ok()
			.filter(|value| (owner.validate_fn)(value.clone()))
			.ok_or_else(|| owner.invalid_message.clone())?;
		received.push(spell_search(&parsed)?);
	}
	check_entries_received(&entries, &received, messages.missed_by)?;
	Ok(entries)
}

/// The query entries of a follow-up `GET` request's search input, which must
/// fit the target endpoint's input type. The endpoint must receive every
/// entry in its input.
fn resolve_api_endpoint_search<State>(
	node: &ApiEndpointNode<State>,
	target: &ApiEndpointTarget,
) -> Result<Vec<(String, String)>, String> {
	let owners: Vec<SearchOwner<'_>> = node
		.search_shape()
		.into_iter()
		.map(|shape| SearchOwner {
			shape,
			validate_fn: node.declaration.is_search_input_valid_fn,
			invalid_message: "the search input does not fit the endpoint's input type".to_owned(),
		})
		.collect();
	resolve_target_search(
		&target.input,
		&owners,
		PatternKind::ApiEndpoint,
		ResolveSearchMessages {
			no_owner: "the endpoint takes no search input",
			unread_by: "the endpoint's input type does not read",
			missed_by: "the endpoint does not receive in its input",
		},
	)
}

/// How many times each entry appears.
fn count_entries(entries: &[(String, String)]) -> HashMap<&(String, String), usize> {
	let mut counts = HashMap::new();
	for entry in entries {
		*counts.entry(entry).or_insert(0) += 1;
	}
	counts
}

/// The query entries that a search value spells. An empty object spells no
/// entry because an href with an empty search has no query. A top-level array
/// that mixes scalars with `null`, arrays, or objects is an error that names
/// the array's key.
fn spell_search(search: &Value) -> Result<Vec<(String, String)>, String> {
	match search {
		Value::Object(fields) if fields.is_empty() => Ok(Vec::new()),
		search => serialize_search_params(search)
			.map_err(|error| format!("the search input has no query spelling: {error}")),
	}
}

/// Fails when the owners of a search do not receive every entry of the query
/// that an href spells, and names every such entry. `received` holds the
/// entries that each owner's parsed input spells, so an owner receives an
/// entry when its input spells the entry at least as many times as the query
/// does.
fn check_entries_received(
	entries: &[(String, String)],
	received: &[Vec<(String, String)>],
	missed_by: &str,
) -> Result<(), String> {
	let wanted = count_entries(entries);
	let received: Vec<HashMap<&(String, String), usize>> = received
		.iter()
		.map(|entries| count_entries(entries))
		.collect();
	let mut checked = HashSet::new();
	let mut missed = Vec::new();
	for entry in entries {
		if !checked.insert(entry) {
			continue;
		}
		let is_received = received
			.iter()
			.any(|counts| counts.get(entry).copied().unwrap_or(0) >= wanted[entry]);
		if !is_received {
			missed.push(entry);
		}
	}
	if missed.is_empty() {
		return Ok(());
	}
	Err(format!(
		"the href's query has entries that {missed_by}: {}",
		missed
			.iter()
			.map(|(key, value)| format!("{key:?} = {value:?}"))
			.collect::<Vec<_>>()
			.join(", ")
	))
}

/// Fills absent non-optional array fields with `[]` to match query decoding
/// before validating a projected target input against the owner's Rust type.
fn fill_absent_required_arrays(
	shape: &SearchShape,
	mut projected: Map<String, Value>,
) -> Map<String, Value> {
	if let SearchShape::Object { fields } = shape {
		for (name, field) in fields {
			if !field.optional
				&& matches!(
					field.shape,
					crate::search::SearchFieldShape::ScalarArray { .. }
						| crate::search::SearchFieldShape::Json {
							value: crate::search::SearchJsonKind::Array
						}
				)
				&& !projected.contains_key(name)
			{
				projected.insert(name.clone(), Value::Array(Vec::new()));
			}
		}
	}
	projected
}

/// Verifies that every present entry in `projected` matches the value-disjoint
/// encoding form declared by `shape`.
fn input_matches_search_shape(shape: &SearchShape, projected: &Map<String, Value>) -> bool {
	match shape {
		SearchShape::Object { fields } => projected.iter().all(|(name, value)| {
			fields
				.get(name)
				.is_some_and(|field| value_matches_field_shape(&field.shape, field.optional, value))
		}),
		SearchShape::Record { value, .. } => projected
			.values()
			.all(|entry| value_matches_field_shape(value, false, entry)),
	}
}

/// The part of a search input that a search shape reads: the fields of an
/// object shape, and every key for a record shape, which reads every key
/// of the query.
fn project_search(shape: &SearchShape, object: &Map<String, Value>) -> Map<String, Value> {
	match shape {
		SearchShape::Object { fields } => fields
			.keys()
			.filter_map(|name| object.get(name).map(|value| (name.clone(), value.clone())))
			.collect(),
		SearchShape::Record { .. } => object.clone(),
	}
}

/// Whether a search shape reads the top-level key `key`.
fn accepts_search_key(shape: &SearchShape, key: &str) -> bool {
	shape.owns_query_key(key)
}

/// What a target's search input can use as its top-level keys.
struct SearchKeyRules<'a> {
	/// Whether the target is a page or an endpoint.
	kind: PatternKind,
	/// The end of the message for keys that no shape reads.
	unread_by: &'a str,
}

/// Why a target's search input cannot use the top-level key `key`, or `None`
/// when it can.
fn find_reserved_key_reason(kind: PatternKind, key: &str) -> Option<&'static str> {
	if TRANSPORT_QUERY_KEYS.contains(&key) {
		return Some(match kind {
			PatternKind::View => {
				"which the server removes from a page's query because Vorma's wire protocol uses it"
			}
			PatternKind::ApiEndpoint => "which Vorma's wire protocol reserves",
		});
	}
	None
}

/// Fails for a search input with a key that the transport reserves or with
/// keys that none of the shapes reads, and names every such key.
fn check_search_keys<'a>(
	object: &Map<String, Value>,
	shapes: impl IntoIterator<Item = &'a SearchShape> + Clone,
	rules: SearchKeyRules<'_>,
) -> Result<(), String> {
	let reserved = object
		.keys()
		.find_map(|key| find_reserved_key_reason(rules.kind, key).map(|reason| (key, reason)));
	if let Some((key, reason)) = reserved {
		return Err(format!("the search input has the key {key:?}, {reason}"));
	}
	let unread: Vec<&str> = object
		.keys()
		.filter(|key| {
			!shapes
				.clone()
				.into_iter()
				.any(|shape| accepts_search_key(shape, key))
		})
		.map(String::as_str)
		.collect();
	if unread.is_empty() {
		return Ok(());
	}
	Err(format!(
		"the search input has keys that {}: {}",
		rules.unread_by,
		unread
			.iter()
			.map(|key| format!("{key:?}"))
			.collect::<Vec<_>>()
			.join(", ")
	))
}

/// The query entries that spell the search parts that the pattern's owners
/// read. Each owner must accept the value that it parses from the query, as
/// the loaders of a request for the href parse it, and every entry of the
/// query must reach an owner's input.
fn resolve_search<State>(
	node: &ViewNode<State>,
	target: &PageTarget,
) -> Result<Vec<(String, String)>, String> {
	let mut owners: Vec<SearchOwner<'_>> = node
		.search_owners
		.iter()
		.filter_map(|owner| {
			let shape = owner.search.as_ref()?;
			Some(SearchOwner {
				shape,
				validate_fn: owner.server.is_search_input_valid_fn,
				invalid_message: format!(
					"the search input does not satisfy the input of the view loader {:?}",
					owner.pattern
				),
			})
		})
		.collect();
	for owner in &node.client_only_search_owners {
		owners.push(SearchOwner {
			shape: &owner.shape,
			validate_fn: owner.is_search_input_valid_fn,
			invalid_message: format!(
				"the search input does not satisfy the client-only search input of the view {:?}",
				owner.pattern
			),
		});
	}
	resolve_target_search(
		&target.input,
		&owners,
		PatternKind::View,
		ResolveSearchMessages {
			no_owner: "no view at or above this pattern declares search input",
			unread_by: "no view at or above this pattern reads",
			missed_by: "no view at or above this pattern receives in its input",
		},
	)
}

/// Which grammar a pattern uses: nested view patterns or flat endpoint
/// patterns.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PatternKind {
	View,
	ApiEndpoint,
}

struct HrefParts<'a> {
	kind: PatternKind,
	compiled_pattern: &'a Pattern,
	pattern: &'a str,
	params: &'a [(String, String)],
	splat_values: &'a [String],
	/// The query entries, which are empty for an href without a query.
	search_entries: Vec<(String, String)>,
	hash: Option<&'a str>,
}

/// The path of an href from a pattern, its params, and its splat values,
/// matching the `@vorma/client` href builder. A `:name`
/// segment takes the param of that name and `*` takes the splat values. In a
/// view pattern, a trailing `_index` names its parent path and is omitted, and a
/// non-root splat needs a value. An API pattern keeps its trailing slash,
/// and an empty splat after other segments becomes a trailing slash.
fn build_path(parts: &HrefParts<'_>) -> Result<String, String> {
	let pattern_segments = parts.compiled_pattern.segments();
	let mut trailing_slash = parts.compiled_pattern.has_trailing_slash();
	let mut segments = Vec::with_capacity(pattern_segments.len());
	for segment in pattern_segments {
		match segment {
			Segment::Index => {}
			Segment::Static { value } => segments.push(value.clone()),
			Segment::Dynamic { param_name } => {
				let (_, value) = parts
					.params
					.iter()
					.find(|(name, _)| name == param_name)
					.ok_or_else(|| format!("the parameter {param_name} is missing"))?;
				segments.push(encode_path_segment(value).map_err(|error| error.to_string())?);
			}
			Segment::Splat => {
				if parts.splat_values.is_empty() && !segments.is_empty() {
					match parts.kind {
						PatternKind::View => {
							return Err(format!(
								"the view pattern {:?} cannot select its non-root splat with no values",
								parts.pattern
							));
						}
						PatternKind::ApiEndpoint => trailing_slash = true,
					}
				}
				for value in parts.splat_values {
					segments.push(encode_path_segment(value).map_err(|error| error.to_string())?);
				}
			}
		}
	}
	if !matches!(pattern_segments.last(), Some(Segment::Splat)) && !parts.splat_values.is_empty() {
		return Err(format!(
			"the pattern {:?} does not accept splat values",
			parts.pattern
		));
	}
	Ok(if segments.is_empty() {
		"/".to_owned()
	} else if trailing_slash {
		format!("/{}/", segments.join("/"))
	} else {
		format!("/{}", segments.join("/"))
	})
}

/// Appends the search and the hash of an href to its path.
fn append_search_and_hash(href: &mut String, parts: HrefParts<'_>) {
	if !parts.search_entries.is_empty() {
		let mut serializer = form_urlencoded::Serializer::new(String::new());
		serializer.extend_pairs(&parts.search_entries);
		href.push('?');
		href.push_str(&serializer.finish());
	}
	if let Some(hash) = parts.hash.filter(|hash| !hash.is_empty()) {
		href.push('#');
		push_fragment(href, hash.strip_prefix('#').unwrap_or(hash));
	}
}

/// Percent-encodes a fragment with the URL standard's fragment percent-encode
/// set, as the `hash` setter of a URL does.
fn push_fragment(href: &mut String, fragment: &str) {
	for character in fragment.chars() {
		// The URL parser removes ASCII tabs and newlines before it encodes.
		if matches!(character, '\t' | '\n' | '\r') {
			continue;
		}
		let encode = matches!(character, '\u{0}'..='\u{1F}' | ' ' | '"' | '<' | '>' | '`')
			|| character > '\u{7E}';
		if !encode {
			href.push(character);
			continue;
		}
		let mut buffer = [0; 4];
		for byte in character.encode_utf8(&mut buffer).bytes() {
			href.push_str(&format!("%{byte:02X}"));
		}
	}
}
