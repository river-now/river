//! Make recursive generic aliases representable in TypeScript.
use std::collections::{BTreeMap, BTreeSet};

use super::type_graph::ExpansionBudget;
use super::{Error, Result, TypeDef, TypeRef};

/// Iterative Kosaraju traversal, in dependency order. A long chain of aliases
/// never recurses on the process stack or expands its referenced subtrees.
pub fn strongly_connected_components_in_dependency_order(edges: &[Vec<usize>]) -> Vec<Vec<usize>> {
	let mut reverse = vec![Vec::new(); edges.len()];
	for (from, outgoing) in edges.iter().enumerate() {
		for &to in outgoing {
			reverse[to].push(from);
		}
	}
	let mut seen = vec![false; edges.len()];
	let mut order = Vec::new();
	for start in 0..edges.len() {
		let mut stack = vec![(start, false)];
		while let Some((index, finish)) = stack.pop() {
			if finish {
				order.push(index);
			} else if !std::mem::replace(&mut seen[index], true) {
				stack.push((index, true));
				stack.extend(reverse[index].iter().map(|index| (*index, false)));
			}
		}
	}
	seen.fill(false);
	let mut result = Vec::new();
	for start in order.into_iter().rev() {
		if seen[start] {
			continue;
		}
		let mut group = Vec::new();
		let mut stack = vec![start];
		while let Some(index) = stack.pop() {
			if !std::mem::replace(&mut seen[index], true) {
				group.push(index);
				stack.extend(&edges[index]);
			}
		}
		result.push(group);
	}
	result
}

// TypeScript rejects an alias such as Tree = Page<Tree> (TS2456), even
// when Page<T> = { children: T[] }. Expose just the constructors that
// guard a recursive argument. Leave ordinary generic applications shared.
pub(super) fn recursive_alias_replacements(
	definitions: &[TypeDef],
) -> Result<BTreeMap<usize, TypeDef>> {
	let by_name: BTreeMap<_, _> = definitions
		.iter()
		.enumerate()
		.map(|(index, def)| (def.name(), index))
		.collect();
	let mut edges = alias_edges(definitions, &by_name);
	let mut replacements = BTreeMap::new();
	let mut budget = ExpansionBudget::new();
	for component in strongly_connected_components_in_dependency_order(&edges) {
		if component.len() == 1 && !edges[component[0]].contains(&component[0]) {
			continue;
		}
		let names = component
			.iter()
			.map(|&index| definitions[index].name())
			.collect();
		let mut cycle = AliasCycle {
			names,
			definitions,
			by_name: &by_name,
			budget: &mut budget,
		};
		for index in component {
			let def = &definitions[index];
			let body = cycle.expose(def.type_ref(), 0)?;
			replacements.insert(index, without_capture(def, body));
		}
	}
	if !replacements.is_empty() {
		for (&index, replacement) in &replacements {
			edges[index].clear();
			visit_aliases(replacement.type_ref(), |name| {
				if let Some(&target) = by_name.get(name) {
					edges[index].push(target);
				}
			});
		}
		if strongly_connected_components_in_dependency_order(&edges)
			.iter()
			.any(|members| members.len() > 1 || edges[members[0]].contains(&members[0]))
		{
			return Err(Error::new(
				"recursive type alias has no enclosing value constructor",
			));
		}
	}
	Ok(replacements)
}

fn alias_edges(definitions: &[TypeDef], by_name: &BTreeMap<&str, usize>) -> Vec<Vec<usize>> {
	definitions
		.iter()
		.map(|def| {
			let mut edges = Vec::new();
			visit_aliases(def.type_ref(), |name| {
				if let Some(&index) = by_name.get(name) {
					edges.push(index);
				}
			});
			edges
		})
		.collect()
}

fn visit_aliases(root: &TypeRef, mut visit_fn: impl FnMut(&str)) {
	let mut pending = vec![root];
	while let Some(expr) = pending.pop() {
		match expr {
			TypeRef::Named {
				name, type_args, ..
			} => {
				visit_fn(name);
				pending.extend(type_args);
			}
			TypeRef::Record(record) => pending.push(&record.key),
			TypeRef::Nullable(_)
			| TypeRef::Documented { .. }
			| TypeRef::Union(_)
			| TypeRef::Intersection(_) => expr.visit_children(&mut |child| pending.push(child)),
			_ => {}
		}
	}
}

struct AliasCycle<'a> {
	names: BTreeSet<&'a str>,
	definitions: &'a [TypeDef],
	by_name: &'a BTreeMap<&'a str, usize>,
	budget: &'a mut ExpansionBudget,
}

impl AliasCycle<'_> {
	fn expose(&mut self, expr: &TypeRef, depth: usize) -> Result<TypeRef> {
		if depth >= super::type_graph::MAX_EXPANSION_DEPTH {
			return Err(Error::new(
				"recursive alias exceeds the nested expansion limit",
			));
		}
		match expr {
			TypeRef::Named {
				name, type_args, ..
			} => {
				let mut recursive = false;
				for argument in type_args {
					visit_aliases(argument, |name| recursive |= self.names.contains(name));
				}
				if !recursive {
					return Ok(expr.clone());
				}
				let index = *self
					.by_name
					.get(name.as_str())
					.ok_or_else(|| Error::new("missing generic alias definition"))?;
				let def = &self.definitions[index];
				let bindings = def
					.type_params()
					.iter()
					.map(String::as_str)
					.zip(type_args)
					.collect();
				self.budget.reserve(def.type_ref(), &bindings)?;
				let applied = def.instantiate(type_args)?;
				self.expose(&applied, depth + 1)
			}
			TypeRef::Record(record) => Ok(TypeRef::record(super::RecordType {
				key: self.expose(&record.key, depth + 1)?,
				value: record.value.clone(),
			})),
			TypeRef::Nullable(_)
			| TypeRef::Documented { .. }
			| TypeRef::Union(_)
			| TypeRef::Intersection(_) => expr.try_map_children(&mut |child| self.expose(child, depth + 1)),
			_ => Ok(expr.clone()),
		}
	}
}

// Inlining a template may introduce a reference whose name is already
// bound by a type parameter of the receiving declaration.
fn without_capture(def: &TypeDef, body: TypeRef) -> TypeDef {
	let mut occupied = body.referenced_names();
	let mut renames = BTreeMap::new();
	let mut parameters = def.type_params().to_vec();
	for name in &mut parameters {
		if occupied.contains(name.as_str()) {
			let original = name.clone();
			while occupied.contains(name.as_str()) || def.type_params().contains(name) {
				name.push('_');
			}
			renames.insert(original, name.clone());
		}
		occupied.insert(name.clone());
	}
	if renames.is_empty() {
		return def.with_type_ref(body);
	}
	let body = body.map_type_refs(&mut |reference| match reference {
		TypeRef::Parameter(name) => renames.get(name).cloned().map(TypeRef::Parameter),
		_ => None,
	});
	def.with_type_ref(body).set_type_params(parameters)
}
