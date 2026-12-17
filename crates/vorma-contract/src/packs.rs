//! Pack membership and precedence checks for server registration and client builds.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use primitives_rs::path_matcher::{
	FlatMatcher, NestedMatcher, NestedPattern, Pattern, PatternComparison, Segment,
	compare_matching_patterns,
};

use crate::contract::{
	ClientModuleMetadata, ImmediatePackContract, TransitionMode, is_valid_immediate_pack_id,
};
use crate::wire::{PackPathGuard, PackResolution, PackStyles};
use crate::{compile_api_pattern, compile_view_pattern};

/// The view and local error modules emitted by one build.
#[derive(Clone, Copy)]
pub struct PackStyleSources<'a> {
	/// Main view modules by pattern.
	pub views: &'a BTreeMap<String, ClientModuleMetadata>,
	/// Error view modules by pattern.
	pub error_views: &'a BTreeMap<String, ClientModuleMetadata>,
}

impl ImmediatePackContract {
	/// Associate each styled member with the same ordered stylesheets as a normal
	/// navigation. Each distinct URL appears once, outside the ES module.
	pub fn stylesheet_mapping(
		&self,
		PackStyleSources { views, error_views }: PackStyleSources<'_>,
	) -> (Vec<String>, Vec<PackStyles>) {
		let mut css_bundle_urls = Vec::new();
		let mut style_indices = BTreeMap::new();
		let mut styles = Vec::new();
		let mut style_list = |module: Option<&ClientModuleMetadata>| -> Vec<usize> {
			module
				.into_iter()
				.flat_map(|module| &module.css_bundle_urls)
				.map(|url| {
					*style_indices.entry(url.clone()).or_insert_with(|| {
						let index = css_bundle_urls.len();
						css_bundle_urls.push(url.clone());
						index
					})
				})
				.collect()
		};
		for (position, pattern) in self.routes.keys().enumerate() {
			let view_styles = style_list(views.get(pattern));
			let error_styles = style_list(error_views.get(pattern));
			if !view_styles.is_empty() || !error_styles.is_empty() {
				styles.push(PackStyles(position, view_styles, error_styles));
			}
		}
		(css_bundle_urls, styles)
	}
}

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
		let registrations = views
			.into_iter()
			.map(|(pattern, mode)| {
				compile_view_pattern(pattern)
					.map(|compiled| (pattern, mode, compiled))
					.map_err(|err| format!("invalid view pattern {pattern:?}: {err}"))
			})
			.collect::<Result<Vec<_>, _>>()?;
		Self::from_registrations(registrations)
	}

	pub(crate) fn from_registrations(
		registrations: impl IntoIterator<Item = (&'a str, TransitionMode, NestedPattern)>,
	) -> Result<Self, String> {
		let mut views = Vec::new();
		let registrations = registrations.into_iter().map(|(pattern, mode, compiled)| {
			views.push((pattern, mode));
			(compiled, pattern)
		});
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
	pub fn compile_packs<M>(
		&self,
		packs: &mut [ImmediatePackContract],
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
			if pack
				.server_checks
				.iter()
				.any(|pattern| !pack.routes.contains_key(pattern))
			{
				problems.push(format!(
					"immediate_pack {id:?}: every server check must name a route in this pack"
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
			match compile_guards(pack, &self.matcher, &gets) {
				Ok(guards) => pack.path_guards = guards,
				Err(problem) => problems.push(problem),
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

// A possible collision delegates to Rust. A real competitor must always
// collide. Grouping by the member's own positions bounds the result even
// for a splat overlapped by arbitrarily long paths and many thousands of
// outside routes. These public masks can reveal exact character sets,
// including all single-letter competitors within one ASCII case.
#[derive(Default)]
struct ConflictFilter(BTreeMap<(usize, bool), PackPathGuard>);

fn bit(value: usize) -> u32 {
	1_u32 << (value % u32::BITS as usize)
}

impl ConflictFilter {
	fn include(&mut self, member: &Pattern, other: &Pattern) -> bool {
		for (index, (position, candidate)) in
			member.segments().iter().zip(other.segments()).enumerate()
		{
			if let (Segment::Dynamic { .. } | Segment::Splat, Segment::Static { value }) =
				(position, candidate)
			{
				// Both matchers see the canonical ASCII spelling before decoding.
				let bytes = value.as_bytes();
				let needs_separator = other.has_trailing_slash()
					|| other
						.segments()
						.get(index + 1)
						.is_some_and(|next| !matches!(next, Segment::Index));
				let mask = self
					.0
					.entry((index + 1, needs_separator))
					.or_insert(PackPathGuard(index + 1, 0, 0, 0, needs_separator));
				mask.1 |= bit(bytes.len());
				mask.2 |= bit(bytes[0] as usize);
				mask.3 |= bit(bytes[bytes.len() - 1] as usize);
				return mask.1 != u32::MAX || mask.2 != u32::MAX || mask.3 != u32::MAX;
			}
		}
		if matches!(member.segments().last(), Some(Segment::Splat))
			&& !matches!(other.segments().last(), Some(Segment::Splat))
		{
			let depth = other
				.segments()
				.iter()
				.filter(|position| !matches!(position, Segment::Index))
				.count();
			let mask = self
				.0
				.entry((0, false))
				.or_insert(PackPathGuard(0, 0, 0, 0, false));
			mask.1 |= bit(depth);
			return mask.1 != u32::MAX;
		}
		false
	}
}

fn compile_guards(
	pack: &ImmediatePackContract,
	views: &NestedMatcher<&str>,
	gets: &FlatMatcher<&str>,
) -> Result<BTreeMap<String, Vec<PackPathGuard>>, String> {
	let members = pack
		.routes
		.iter()
		.map(|(pattern, resolution)| Ok((compile_view_pattern(pattern)?, (pattern, resolution))))
		.collect::<Result<Vec<_>, String>>()?;
	let matcher = NestedMatcher::new(members.iter().map(|(target, _)| (target.clone(), ())))
		.map_err(|error| error.to_string())?;
	let mut result = BTreeMap::new();
	let mut problems = Vec::new();
	for (target, (pattern, resolution)) in members {
		if *resolution == PackResolution::Server {
			continue;
		}
		let mut guards = ConflictFilter::default();
		let mut outside = Vec::new();
		views.any_preceding(&target, |other| {
			if !pack.routes.contains_key(*other) {
				outside.push(*other);
			}
			false
		});
		let mut check = |candidate: &Pattern, name: &str| {
			if matcher.can_select_on_overlap(&target, candidate)
				&& !guards.include(target.as_pattern(), candidate)
			{
				problems.push(format!("immediate_pack {:?}: member {pattern:?} cannot be separated from {name:?} by a bounded path test. Declare this member with server_member or include the competing immediate view in the pack.",pack.id));
				return true;
			}
			false
		};
		for other in outside {
			if check(compile_view_pattern(other)?.as_pattern(), other) {
				break;
			}
		}
		gets.any_overlapping(target.as_pattern(), |candidate, other| {
			compare_matching_patterns(PatternComparison {
				left: candidate,
				right: target.as_pattern(),
			}) != Ordering::Greater
				&& check(candidate, other)
		});
		if !guards.0.is_empty() {
			result.insert(pattern.clone(), guards.0.into_values().collect());
		}
	}
	if problems.is_empty() {
		Ok(result)
	} else {
		Err(problems.join("\n"))
	}
}
