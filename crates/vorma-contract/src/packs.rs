//! Pack membership and precedence checks for server registration and client builds.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use primitives_rs::path_matcher::{
	FlatMatcher, NestedMatcher, PatternComparison, compare_matching_patterns,
};

use crate::contract::{ImmediatePackContract, TransitionMode, is_valid_immediate_pack_id};
use crate::wire::PackResolution;
use crate::{compile_api_pattern, compile_view_pattern};

/// The registered views in declaration order. Both the server and the build
/// check pack members against the same layout and precedence rules.
pub struct ViewRegistry<'a> {
	views: Vec<(&'a str, TransitionMode)>,
	matcher: NestedMatcher<&'a str>,
	index: HashMap<&'a str, usize>,
	chains: Vec<Vec<usize>>,
}

impl<'a> ViewRegistry<'a> {
	/// Compile each view pattern and identify its layouts.
	pub fn new(views: impl IntoIterator<Item = (&'a str, TransitionMode)>) -> Result<Self, String> {
		let views: Vec<_> = views.into_iter().collect();
		let registrations = views
			.iter()
			.map(|&(pattern, _)| {
				compile_view_pattern(pattern)
					.map(|compiled| (compiled, pattern))
					.map_err(|err| format!("invalid view pattern {pattern:?}: {err}"))
			})
			.collect::<Result<Vec<_>, _>>()?;
		let matcher = NestedMatcher::new(registrations).map_err(|error| error.to_string())?;
		let index = views
			.iter()
			.enumerate()
			.map(|(i, &(pattern, _))| (pattern, i))
			.collect();
		let chains = matcher.registration_chains();
		Ok(Self {
			views,
			matcher,
			index,
			chains,
		})
	}

	/// Return the declaration indices from the outermost layout through the member.
	pub fn chain(&self, pattern: &str) -> Option<&[usize]> {
		self.index.get(pattern).map(|&i| self.chains[i].as_slice())
	}

	/// Check the complete set of packs for one application. At declaration
	/// export the renderer can still provide client views. At build and startup
	/// each leaf must have a view in the renderer's resolved mapping.
	pub fn validate_packs<M>(
		&self,
		packs: &[ImmediatePackContract],
		get_patterns: impl IntoIterator<Item = &'a str>,
		client_views: Option<&BTreeMap<String, M>>,
	) -> Vec<String> {
		if packs.is_empty() {
			return Vec::new();
		}
		let gets = match get_matcher(get_patterns) {
			Ok(gets) => gets,
			Err(error) => return vec![error],
		};
		let mut problems = Vec::new();
		let mut ids = HashSet::new();
		let mut claimed = HashSet::new();
		for pack in packs {
			let id = &pack.id;
			let shell = &pack.shell_pattern;
			if !is_valid_immediate_pack_id(id) {
				problems.push(format!(
					"immediate_pack {id:?}: pack ID must be a non-empty identifier containing only ASCII letters, digits, '_', or '-'"
				));
			} else if !ids.insert(id) {
				problems.push(format!("immediate_pack {id:?}: duplicate pack ID"));
			}
			if pack.routes.is_empty() {
				problems.push(format!(
					"immediate_pack {id:?}: pack must list at least one route pattern"
				));
			}
			let Some(&shell_index) = self.index.get(shell.as_str()) else {
				problems.push(format!(
					"immediate_pack {id:?}: shell_pattern {shell:?} is not a registered view pattern"
				));
				continue;
			};
			let mut parents = HashSet::new();
			let start = problems.len();
			for pattern in pack.routes.keys() {
				let Some(&index) = self.index.get(pattern.as_str()) else {
					problems.push(format!(
						"immediate_pack {id:?}: route pattern {pattern:?} is not a registered view pattern"
					));
					continue;
				};
				if !claimed.insert((shell_index, index)) {
					problems.push(format!("immediate_pack {id:?}: route pattern {pattern:?} is already included in another immediate pack under shell {shell:?}"));
				}
				let chain = &self.chains[index];
				let Some(shell_pos) = chain.iter().position(|&i| i == shell_index) else {
					problems.push(format!("immediate_pack {id:?}: route pattern {pattern:?} is not equal to or a descendant of shell_pattern {shell:?}"));
					continue;
				};
				if self.views[index].1 != TransitionMode::Immediate {
					problems.push(format!(
						"immediate_pack {id:?}: route pattern {pattern:?} must opt into TransitionMode::Immediate"
					));
				}
				// The mounted shell supplies its own output. The pack must
				// supply every intermediate layout below it.
				for &ancestor in &chain[shell_pos..] {
					if ancestor == index {
						break;
					}
					let parent = self.views[ancestor].0;
					parents.insert(parent);
					if ancestor != shell_index && !pack.routes.contains_key(parent) {
						problems.push(format!("immediate_pack {id:?}: route pattern {pattern:?} renders inside view {parent:?}, which the pack must also list"));
					}
				}
			}
			if problems.len() != start {
				continue;
			}
			if let Some(modules) = client_views {
				for pattern in pack.routes.keys() {
					if !parents.contains(pattern.as_str()) && !modules.contains_key(pattern) {
						problems.push(format!(
							"immediate_pack {id:?}: leaf route {pattern:?} requires a client view"
						));
					}
				}
			}
			if let Err(problem) = validate_resolution(pack, &self.matcher, &gets) {
				problems.push(problem);
			}
		}
		problems
	}
}

fn get_matcher<'a>(
	patterns: impl IntoIterator<Item = &'a str>,
) -> Result<FlatMatcher<&'a str>, String> {
	let entries = patterns
		.into_iter()
		.map(|pattern| compile_api_pattern(pattern).map(|compiled| (compiled, pattern)))
		.collect::<Result<Vec<_>, _>>()?;
	FlatMatcher::new(entries).map_err(|error| error.to_string())
}

/// A local member needs a matching rule for every outside route that can
/// outrank it. A delegated member still participates in the pack matcher,
/// but the browser never has to resolve its competitors.
fn validate_resolution(
	pack: &ImmediatePackContract,
	views: &NestedMatcher<&str>,
	gets: &FlatMatcher<&str>,
) -> Result<(), String> {
	let mut unused_views: BTreeSet<_> = pack.server_views.iter().map(String::as_str).collect();
	let mut unused_gets: BTreeSet<_> = pack
		.server_get_endpoints
		.iter()
		.map(String::as_str)
		.collect();
	// A more specific member can already delegate every path where an
	// outside route would outrank a broader local member.
	let members = pack
		.routes
		.iter()
		.map(|(pattern, resolution)| Ok((compile_view_pattern(pattern)?, (pattern, resolution))))
		.collect::<Result<Vec<_>, String>>()?;
	let matcher = NestedMatcher::new(members.iter().map(|(target, _)| (target.clone(), ())))
		.map_err(|error| error.to_string())?;
	let mut problems = Vec::new();
	for (target, (pattern, resolution)) in members {
		if *resolution == PackResolution::Server {
			continue;
		}
		let mut outside = Vec::new();
		views.any_preceding(&target, |other| {
			if !pack.routes.contains_key(*other) {
				outside.push(*other);
			}
			false
		});
		let mut missing_views = Vec::new();
		for other in outside {
			if matcher.can_select_on_overlap(&target, compile_view_pattern(other)?.as_pattern()) {
				if pack.server_views.contains(other) {
					unused_views.remove(other);
				} else {
					missing_views.push(other);
				}
			}
		}
		let mut missing_gets = Vec::new();
		gets.any_overlapping(target.as_pattern(), |candidate, other| {
			if compare_matching_patterns(PatternComparison {
				left: candidate,
				right: target.as_pattern(),
			}) == Ordering::Less
				&& matcher.can_select_on_overlap(&target, candidate)
			{
				if pack.server_get_endpoints.contains(*other) {
					unused_gets.remove(*other);
				} else {
					missing_gets.push(*other);
				}
			}
			false
		});
		let mut exceptions = String::new();
		if !missing_views.is_empty() {
			missing_views.sort_unstable();
			exceptions.push_str(&format!(".server_views({missing_views:?})"));
		}
		if !missing_gets.is_empty() {
			missing_gets.sort_unstable();
			exceptions.push_str(&format!(".server_get_endpoints({missing_gets:?})"));
		}
		if !exceptions.is_empty() {
			problems.push(format!(
				"immediate_pack {:?}: outside routes can take precedence over local member {pattern:?}. Add {exceptions} to keep other paths local, or use .resolve_on_server([{pattern:?}]) to delegate the whole member.",
				pack.id
			));
		}
	}
	for (kind, unused) in [("view", unused_views), ("GET endpoint", unused_gets)] {
		for pattern in unused {
			problems.push(format!(
				"immediate_pack {:?}: server exception {pattern:?} must name a registered outside {kind} that can take precedence over a local member",
				pack.id
			));
		}
	}
	if problems.is_empty() {
		Ok(())
	} else {
		Err(problems.join("\n"))
	}
}
