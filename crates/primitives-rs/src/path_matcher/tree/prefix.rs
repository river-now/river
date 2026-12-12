use rustc_hash::FxHashSet;

use super::{FlatMatcher, NestedMatcher, Segment, Tree};

impl<Value> NestedMatcher<Value> {
	/// Returns a lower bound on the number of leading registrations shared by
	/// every winning chain for each pattern, in registration order. The bound
	/// includes the leaf when the whole chain is guaranteed.
	///
	/// An optional flat matcher competes on specificity, with ties going to
	/// the flat pattern. A possible flat winner reduces the bound to zero.
	/// The analysis may underestimate the prefix when several competing
	/// branches together contain the required segments at each depth.
	pub fn guaranteed_prefix_lengths<Other>(
		&self,
		flat: Option<&FlatMatcher<Other>>,
	) -> Vec<usize> {
		let mut lengths = vec![usize::MAX; self.tree.entries.len()];
		self.tree
			.limit_prefixes(&self.tree, Competition::Nested, &mut lengths);
		if let Some(flat) = flat {
			self.tree
				.limit_prefixes(&flat.tree, Competition::Flat, &mut lengths);
		}
		lengths
	}
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Competition {
	Nested,
	Flat,
}

impl<Value> Tree<Value> {
	// Walk equal edges together. At the first difference, only a static
	// edge can beat a dynamic edge. Any longer match beats a splat.
	fn limit_prefixes<Other>(
		&self,
		other: &Tree<Other>,
		competition: Competition,
		lengths: &mut [usize],
	) {
		let flat = competition == Competition::Flat;
		let mut pending = vec![(0, Some(0), 0, 0)];
		while let Some((index, rival, depth, ancestors)) = pending.pop() {
			if flat && rival.is_none() {
				continue;
			}
			let node = &self.nodes[index];
			let shared = ancestors + usize::from(node.plain.is_some());
			let rival = rival.map(|i| &other.nodes[i]);
			// At the root a nested splat can win over the plain root.
			// A flat splat can then tie that winner even for the plain root's path.
			let tied = flat
				&& rival.is_some_and(|r| {
					r.plain.is_some()
						|| r.trailing_slash.is_some()
						|| (depth == 0
							&& node.index.is_none()
							&& node.splat.is_some()
							&& r.splat.is_some())
				});
			for leaf in [node.plain, node.index, node.splat].into_iter().flatten() {
				lengths[leaf] = lengths[leaf].min(if tied && node.splat != Some(leaf) {
					0
				} else {
					shared + usize::from(node.plain != Some(leaf))
				});
			}
			let limit = if flat { 0 } else { shared };
			if let Some(leaf) = node.splat
				&& let Some(r) = rival
				&& (!r.static_children.is_empty()
					|| r.dynamic_child.is_some()
					|| (flat && r.splat.is_some())
					|| (depth == 0 && (r.index.is_some() || tied)))
			{
				lengths[leaf] = lengths[leaf].min(limit);
			}
			if let Some(child) = node.dynamic_child {
				if let Some(r) = rival
					&& !r.static_children.is_empty()
				{
					let suffixes = Suffixes::collect(other, r.static_children.values().copied());
					for entry in self.descendants(child) {
						if lengths[entry] > limit
							&& suffixes.can_match(
								&self.entries[entry].pattern.segments()[depth + 1..],
								competition,
							) {
							lengths[entry] = limit;
						}
					}
				}
				pending.push((
					child,
					rival.and_then(|r| r.dynamic_child),
					depth + 1,
					shared,
				));
			}
			for (name, child) in &node.static_children {
				pending.push((
					*child,
					rival.and_then(|r| r.static_children.get(name).copied()),
					depth + 1,
					shared,
				));
			}
		}
	}

	fn descendants(&self, root: usize) -> impl Iterator<Item = usize> + '_ {
		let mut pending = vec![root];
		std::iter::from_fn(move || {
			let node = &self.nodes[pending.pop()?];
			pending.extend(node.static_children.values().copied());
			pending.extend(node.dynamic_child);
			Some([node.plain, node.index, node.splat].into_iter().flatten())
		})
		.flatten()
	}
}

// Summarize competing suffixes once per branch so wide sibling sets do
// not require a comparison of every pair. Discard the summary before
// descending. A dynamic segment accepts every literal at its depth.
#[derive(Default)]
struct Suffixes<'a> {
	literals: Vec<Option<FxHashSet<&'a str>>>,
	lengths: FxHashSet<usize>,
	first_splat: Option<usize>,
}

impl<'a> Suffixes<'a> {
	fn collect<Value>(tree: &'a Tree<Value>, roots: impl Iterator<Item = usize>) -> Self {
		let mut summary = Self::default();
		let mut pending: Vec<_> = roots.map(|index| (index, 0)).collect();
		while let Some((index, depth)) = pending.pop() {
			let node = &tree.nodes[index];
			if node.plain.is_some() || node.index.is_some() || node.trailing_slash.is_some() {
				summary.lengths.insert(depth);
			}
			if node.splat.is_some() {
				summary.first_splat = Some(summary.first_splat.map_or(depth, |n| n.min(depth)));
			}
			if summary.literals.len() == depth {
				summary.literals.push(Some(FxHashSet::default()));
			}
			if let Some(child) = node.dynamic_child {
				summary.literals[depth] = None;
				pending.push((child, depth + 1));
			}
			for (name, child) in &node.static_children {
				if let Some(set) = &mut summary.literals[depth] {
					set.insert(name);
				}
				pending.push((*child, depth + 1));
			}
		}
		summary
	}

	fn can_match(&self, tail: &[Segment], competition: Competition) -> bool {
		let (prefix, splat) = match tail.split_last() {
			Some((Segment::Index, prefix)) => (prefix, false),
			Some((Segment::Splat, prefix)) => (prefix, true),
			_ => (tail, false),
		};
		// A flat splat can match a trailing slash alone. A non-root
		// nested splat needs at least one more segment.
		if splat {
			if self.first_splat.is_none() && self.literals.len() <= prefix.len() + 1 {
				return false;
			}
		} else if !self.lengths.contains(&prefix.len())
			&& self.first_splat.is_none_or(|depth| {
				depth + usize::from(competition == Competition::Nested) > prefix.len()
			}) {
			return false;
		}
		for (depth, segment) in prefix.iter().enumerate() {
			if self.first_splat == Some(depth) {
				return true;
			}
			if let Segment::Static { value } = segment
				&& let Some(Some(literals)) = self.literals.get(depth)
				&& !literals.contains(value.as_str())
			{
				return false;
			}
		}
		true
	}
}
