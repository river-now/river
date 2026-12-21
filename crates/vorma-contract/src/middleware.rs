//! Middleware selectors determine which local pack members need a server check.
//! The resulting policy contributes to page compatibility.

use primitives_rs::path_matcher::{
	FlatMatcher, FlatPattern, Pattern, PatternComparison, patterns_can_match_one_path,
};
use std::collections::BTreeSet;

use crate::contract::{
	API_ENDPOINT_METHODS, DeclarationContractFile, HEAD_REQUEST_METHOD, ImmediatePackContract,
	MiddlewareContract, MiddlewarePath, SPLAT_SEGMENT, VIEW_REQUEST_METHOD,
};
use crate::{compile_api_pattern, compile_view_pattern};

/// The path matcher used for one middleware.
pub enum MiddlewarePaths {
	/// No path filter was specified.
	Every,
	/// Match the supplied paths, including an empty selector.
	Matching(FlatMatcher<()>),
}

/// Registered destinations, excluding any catch-all not-found service.
pub struct MiddlewareTargets<'a> {
	/// Paths of registered views.
	pub views: Vec<&'a Pattern>,
	/// Method and path of each registered endpoint.
	pub endpoints: Vec<(&'a str, &'a Pattern)>,
	/// A not-found service accepts GET but has no declared path.
	pub has_not_found_view: bool,
}

impl MiddlewarePath {
	/// Authored filter label for diagnostics and request observations.
	pub fn label(&self) -> String {
		match self {
			Self::Exact(pattern) => pattern.clone(),
			Self::Subtree(prefix) => format!("subtree({prefix})"),
		}
	}

	fn description(&self) -> String {
		match self {
			Self::Exact(pattern) => format!("pattern {pattern:?}"),
			Self::Subtree(prefix) => format!("subtree {prefix:?}"),
		}
	}

	fn patterns(&self) -> Result<Vec<(String, FlatPattern)>, String> {
		let Self::Subtree(prefix) = self else {
			let pattern = self.label();
			let compiled = compile_api_pattern(&pattern)?;
			return Ok(vec![(pattern, compiled)]);
		};
		let splat_suffix = format!("/{SPLAT_SEGMENT}");
		if prefix.ends_with(&splat_suffix) {
			return Err(format!(
				"pass the subtree prefix without a trailing `{splat_suffix}` (set_subtrees already covers both the prefix and its descendants)"
			));
		}
		let normalized = match prefix.strip_suffix('/') {
			Some(stripped) if !stripped.is_empty() && !stripped.ends_with('/') => stripped,
			_ => prefix.as_str(),
		};
		let descendant = if normalized == "/" {
			splat_suffix
		} else {
			format!("{normalized}{splat_suffix}")
		};
		Ok(vec![
			(normalized.to_owned(), compile_api_pattern(normalized)?),
			(descendant.clone(), compile_api_pattern(&descendant)?),
		])
	}
}

impl MiddlewareContract {
	pub(crate) fn affects_request_contract(&self) -> bool {
		self.request_revision.is_some() || !self.allows_response_reuse
	}

	fn selects(&self, method: &str) -> bool {
		self.methods
			.as_ref()
			.is_none_or(|methods| methods.iter().any(|selected| selected == method))
	}

	fn applies(&self, targets: &MiddlewareTargets<'_>, filter: &Pattern) -> bool {
		let overlaps = |target: &Pattern| {
			patterns_can_match_one_path(PatternComparison {
				left: filter,
				right: target,
			})
		};
		(self.selects(VIEW_REQUEST_METHOD) && targets.views.iter().any(|view| overlaps(view)))
			|| targets
				.endpoints
				.iter()
				.any(|(method, endpoint)| self.selects(method) && overlaps(endpoint))
	}

	/// Validate every declared filter and compile the paths selected at runtime.
	pub fn compile(
		&self,
		label: &str,
		targets: &MiddlewareTargets<'_>,
	) -> Result<MiddlewarePaths, Vec<String>> {
		let mut problems = Vec::new();
		let mut check_usage = !self.allow_unused
			&& !self.paths.as_ref().is_some_and(Vec::is_empty)
			&& !self.methods.as_ref().is_some_and(Vec::is_empty);
		if let Some(methods) = &self.methods {
			for method in methods {
				if method == HEAD_REQUEST_METHOD {
					problems.push(format!("{label}: a HEAD request selects middleware as the GET request for its URL, so list GET instead of HEAD"));
				} else if !API_ENDPOINT_METHODS.contains(&method.as_str()) {
					problems.push(format!(
						"{label}: Vorma does not handle {method} requests, so middleware never runs for them"
					));
				}
			}
			let selects_views = self.selects(VIEW_REQUEST_METHOD);
			if check_usage
				&& !(selects_views && (targets.has_not_found_view || !targets.views.is_empty()))
				&& !targets
					.endpoints
					.iter()
					.any(|(method, _)| self.selects(method))
			{
				let pages = if selects_views {
					"and no page exists"
				} else {
					"and pages are selected only by GET"
				};
				problems.push(format!("{label}: no API endpoint has one of this middleware's methods ({}) {pages}, so the middleware never runs",methods.join(", ")));
				check_usage = false;
			}
		}
		let mut registered = Vec::new();
		for path in self.paths.iter().flatten() {
			match path.patterns() {
				Ok(compiled) => {
					if check_usage
						&& !compiled
							.iter()
							.any(|(_, pattern)| self.applies(targets, pattern.as_pattern()))
					{
						let selected = match path {
							MiddlewarePath::Exact(_) => "any path of this pattern",
							MiddlewarePath::Subtree(_) => "any path in this subtree",
						};
						problems.push(format!("{label}, {}: no page and no API endpoint that this middleware's methods select matches {selected}, so the middleware never runs for it",path.description()));
					}
					registered.extend(compiled);
				}
				Err(error) => problems.push(format!("{label}, {}: {error}", path.description())),
			}
		}
		let matcher = FlatMatcher::new(registered.iter().map(|(_, pattern)| (pattern.clone(), ())));
		if let Err(error) = &matcher {
			for duplicate in &error.duplicates {
				problems.push(format!("{label}, pattern {:?}: it matches the same paths as the pattern {:?} that the middleware lists before it",registered[duplicate.later_index].0,registered[duplicate.earlier_index].0));
			}
		}
		if !problems.is_empty() {
			return Err(problems);
		}
		Ok(if self.paths.is_none() {
			MiddlewarePaths::Every
		} else {
			MiddlewarePaths::Matching(matcher.expect("valid path registrations"))
		})
	}
}

struct RequestFilter<'a> {
	middleware: &'a MiddlewareContract,
	path: Option<FlatPattern>,
}

/// Compile middleware once for version selection and reuse checks.
pub(crate) struct RequestRequirements<'a> {
	filters: Vec<RequestFilter<'a>>,
}

impl<'a> RequestRequirements<'a> {
	pub(crate) fn new(items: &'a [MiddlewareContract]) -> Result<Self, String> {
		let mut filters = Vec::new();
		for item in items {
			if !item.affects_request_contract() {
				continue;
			}
			if let Some(paths) = &item.paths {
				for path in paths {
					for (_, pattern) in path.patterns()? {
						filters.push(RequestFilter {
							middleware: item,
							path: Some(pattern),
						});
					}
				}
			} else {
				filters.push(RequestFilter {
					middleware: item,
					path: None,
				});
			}
		}
		Ok(Self { filters })
	}

	pub(crate) fn matching(
		&self,
		method: &str,
		overlaps_fn: impl Fn(&Pattern) -> bool,
	) -> MatchedRequirements<'_> {
		let mut matched = MatchedRequirements::default();
		for RequestFilter { middleware, path } in &self.filters {
			let filter = path.as_ref().map(FlatPattern::as_pattern);
			if middleware.selects(method) && filter.is_none_or(&overlaps_fn) {
				let name = filter.map(Pattern::as_str);
				if let Some(revision) = middleware.request_revision {
					matched.revisions.push(RequestRevision {
						revision,
						pattern: name,
					});
				}
				if !middleware.allows_response_reuse {
					matched.per_request.push(name);
				}
			}
		}
		matched.revisions.sort_unstable();
		matched.per_request.sort_unstable();
		matched.per_request.dedup();
		matched
	}

	pub(crate) fn is_empty(&self) -> bool {
		self.filters.is_empty()
	}
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct RequestRevision<'a> {
	revision: std::num::NonZeroU64,
	pattern: Option<&'a str>,
}

impl serde::Serialize for RequestRevision<'_> {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		// Request fingerprints encode each revision as an ordered pair.
		(self.revision, self.pattern).serialize(serializer)
	}
}

#[derive(Default)]
pub(crate) struct MatchedRequirements<'a> {
	pub(crate) revisions: Vec<RequestRevision<'a>>,
	pub(crate) per_request: Vec<Option<&'a str>>,
}

// The host chooses the prefix when mounting the application. The generated
// client can subscribe at any canonical path ending in the live suffix.
pub(crate) fn overlaps_subscription(filter: &Pattern) -> bool {
	use primitives_rs::path_matcher::Segment;
	let mut segments = filter.segments().iter().rev();
	if matches!(filter.segments().last(), Some(Segment::Splat)) {
		return true;
	}
	!filter.has_trailing_slash()
		&& crate::contract::COHERENCE_PATH[1..]
			.rsplit('/')
			.all(|part| match segments.next() {
				Some(Segment::Dynamic { .. }) => true,
				Some(Segment::Static { value }) => value == part,
				_ => false,
			})
}

impl ImmediatePackContract {
	/// Derive every destination that can select GET middleware. Even a client-only
	/// view needs a server request if middleware can affect its response.
	pub fn expected_server_checks<'a>(
		&self,
		get_middleware: impl Iterator<Item = &'a MiddlewarePaths> + Clone,
	) -> Result<BTreeSet<String>, String> {
		let mut checks = BTreeSet::new();
		for pattern in self.routes.keys() {
			let target = compile_view_pattern(pattern)?;
			if get_middleware.clone().any(|paths| match paths {
				MiddlewarePaths::Every => true,
				MiddlewarePaths::Matching(matcher) => {
					matcher.any_overlapping(target.as_pattern(), |_, _| true)
				}
			}) {
				checks.insert(pattern.clone());
			}
		}
		Ok(checks)
	}
}

impl DeclarationContractFile {
	/// Validate the middleware selectors and every pack's derived policy.
	pub fn validate_middleware(&self) -> Result<(), String> {
		if self.contract.middleware.is_empty() && self.contract.immediate_packs.is_empty() {
			return Ok(());
		}
		let body = &self.contract;
		let views = body
			.server_view_loaders
			.iter()
			.map(|view| &view.pattern)
			.chain(body.client_views.iter().map(|view| &view.pattern))
			.map(|pattern| compile_view_pattern(pattern))
			.collect::<Result<Vec<_>, _>>()?;
		let endpoints = body
			.api_endpoints
			.iter()
			.map(|endpoint| {
				Ok((
					endpoint.method.as_str(),
					compile_api_pattern(&endpoint.pattern)?,
				))
			})
			.collect::<Result<Vec<_>, String>>()?;
		let targets = MiddlewareTargets {
			views: views.iter().map(|pattern| pattern.as_pattern()).collect(),
			endpoints: endpoints
				.iter()
				.map(|(method, pattern)| (*method, pattern.as_pattern()))
				.collect(),
			has_not_found_view: body.not_found_view.is_some(),
		};
		let mut get_middleware = Vec::new();
		for (index, item) in self.contract.middleware.iter().enumerate() {
			let paths = item
				.compile(&format!("middleware {index}"), &targets)
				.map_err(|problems| problems.join("\n"))?;
			if item.selects(VIEW_REQUEST_METHOD) {
				get_middleware.push(paths);
			}
		}
		for pack in &body.immediate_packs {
			if pack.server_checks != pack.expected_server_checks(get_middleware.iter())? {
				return Err(format!(
					"immediate_pack {:?}: server checks disagree with the GET middleware",
					pack.id
				));
			}
		}
		Ok(())
	}
}
