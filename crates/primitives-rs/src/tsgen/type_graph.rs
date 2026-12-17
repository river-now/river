//! Concrete wire shapes for consumers that inspect a type graph at runtime.

use std::collections::{BTreeMap, BTreeSet};

use super::declarations::{FieldPresence, RawTsPart};
use super::{Error, Result, TypeDef, TypeIdentity, TypeRef, TypeRegistry};

/// A concrete root and the definitions reachable from it.
///
/// Transparent aliases resolve to their target without traversing the call stack.
/// Every other generic application has its own definition with substituted arguments.
/// Applications with arguments that differ only in forwarding aliases or
/// documentation share one definition. Keys are local to this graph.
/// The root and the definitions contain no
/// [`TypeRef::Documented`] or [`TypeRef::Parameter`] expressions, and no
/// [`TypeRef::Named`] reference in them has type arguments, although their
/// type, [`TypeRef`], can express all three, so callers can inspect wire
/// shapes directly.
/// This graph supports regular recursive types. A recursive path that revisits
/// one constructor with different arguments is rejected rather than expanded
/// without a bound. Use [`super::TypeModule`] to emit generic TS declarations.
#[derive(Clone, Debug)]
pub struct TypeGraph {
	/// Concrete root reference.
	pub root: TypeRef,
	/// Concrete definitions, ordered by identity key.
	pub type_defs: Vec<TypeDef>,
}

impl TypeGraph {
	/// Resolve a concrete root using the collected definitions.
	///
	/// The concrete graph supports 64 levels of nested expansion and a
	/// 64 MiB expansion budget per root. Every substituted occurrence counts.
	/// This bounds both stack use and the memory cost of duplicating generic
	/// arguments before materializing the concrete definitions.
	pub fn new(root: TypeRef, registry: &TypeRegistry) -> Result<Self> {
		let mut resolver = GraphResolver {
			registry,
			applications: BTreeMap::new(),
			resolved_defs: BTreeMap::new(),
			active_constructors: BTreeSet::new(),
			budget: ExpansionBudget::new(),
			aliases: BTreeMap::new(),
		};
		let bindings = BTreeMap::new();
		resolver.budget.reserve(&root, &bindings)?;
		let root = resolver.resolve(&root, 0, &bindings)?;
		let resolved_defs = resolver.resolved_defs;
		let mut reachable = BTreeSet::new();
		collect_reachable_keys(&root, &resolved_defs, &mut reachable);
		Ok(Self {
			root,
			type_defs: resolved_defs
				.into_iter()
				.filter_map(|(key, definition)| reachable.contains(&key).then_some(definition))
				.collect(),
		})
	}
}

pub(super) const MAX_EXPANSION_DEPTH: usize = 64;
const MAX_EXPANSION_SIZE: usize = 64 * 1024 * 1024;

struct GraphResolver<'a> {
	registry: &'a TypeRegistry,
	// Intern applications before descending into their bodies. Using a short
	// graph-local key in resolved arguments keeps a shared application from
	// embedding its entire transitive identity at every reference.
	applications: BTreeMap<String, String>,
	resolved_defs: BTreeMap<String, TypeDef>,
	active_constructors: BTreeSet<String>,
	budget: ExpansionBudget,
	aliases: BTreeMap<usize, usize>,
}

impl<'registry> GraphResolver<'registry> {
	// Resolve identity aliases iteratively, including generic A<T> = B<T>.
	// Cache each traversed edge so a second reference costs one lookup.
	fn definition<'a>(
		&mut self,
		mut key: &'a str,
		mut name: &'a str,
		arity: usize,
	) -> Result<&'registry TypeDef>
	where
		'registry: 'a,
	{
		let mut seen = BTreeSet::new();
		let target = loop {
			let &index = self
				.registry
				.positions
				.get(key)
				.ok_or_else(|| Error::new(format!("missing definition {key}")))?;
			let def = &self.registry.defs[index];
			if name != def.name() {
				return Err(Error::new(format!(
					"reference {name} does not match definition {}",
					def.name()
				)));
			}
			if arity != def.type_params().len() {
				return Err(Error::new(format!(
					"{} expects {} type arguments, received {}",
					def.name(),
					def.type_params().len(),
					arity
				)));
			}
			if let Some(target) = self.aliases.get(&index) {
				break *target;
			}
			let Some((next_key, next_name)) = def.forwarding_alias() else {
				break index;
			};
			if !seen.insert(index) {
				return Err(Error::new("recursive alias has no concrete type"));
			}
			if arity > 1 && def.type_params().iter().collect::<BTreeSet<_>>().len() != arity {
				return Err(Error::new(format!(
					"{} repeats a type parameter",
					def.name()
				)));
			}
			key = next_key;
			name = next_name;
		};
		for index in seen {
			self.aliases.insert(index, target);
		}
		Ok(&self.registry.defs[target])
	}

	fn resolve(
		&mut self,
		reference: &TypeRef,
		depth: usize,
		bindings: &BTreeMap<&str, &TypeRef>,
	) -> Result<TypeRef> {
		if depth >= MAX_EXPANSION_DEPTH {
			return Err(depth_error());
		}
		match reference {
			TypeRef::Named {
				key,
				name,
				type_args,
			} => {
				let def = self.definition(key, name, type_args.len())?;
				let (key, name) = (def.key(), def.name());
				// Resolve arguments before their enclosing application so that a finite
				// nested application, such as Page<Page<T>>, has its own definition.
				let type_args = type_args
					.iter()
					.map(|argument| self.resolve(argument, depth + 1, bindings))
					.collect::<Result<Vec<_>>>()?;
				let identity = if type_args.is_empty() {
					format!("C:{key}")
				} else {
					let mut identity = String::from("A:");
					write_identity_text(key, &mut identity);
					identity.push('<');
					write_identity_list(&type_args, &mut identity);
					identity.push('>');
					identity
				};
				let resolved = |graph_key: &str| {
					TypeRef::named_with_key(TypeIdentity {
						registry_key: graph_key,
						export_name: name,
					})
				};
				if let Some(graph_key) = self.applications.get(&identity) {
					return Ok(resolved(graph_key));
				}
				if self.active_constructors.contains(key) {
					return Err(Error::new(format!(
						"recursive type {name} changes its arguments; concrete graph expansion does not support changing arguments on a recursive path"
					)));
				}
				let mut local_bindings = BTreeMap::new();
				for (parameter, argument) in def.type_params().iter().zip(&type_args) {
					if local_bindings
						.insert(parameter.as_str(), argument)
						.is_some()
					{
						return Err(Error::new(format!(
							"{name} repeats type parameter {parameter}"
						)));
					}
				}
				self.budget.reserve(def.type_ref(), &local_bindings)?;
				let graph_key = self.applications.len().to_string();
				self.applications.insert(identity, graph_key.clone());
				self.active_constructors.insert(key.to_owned());
				let body = self.resolve(def.type_ref(), depth + 1, &local_bindings)?;
				self.active_constructors.remove(key);
				let def = TypeDef::new(
					TypeIdentity {
						registry_key: &graph_key,
						export_name: name,
					},
					body,
				);
				let reference = resolved(&graph_key);
				self.resolved_defs.insert(graph_key, def);
				Ok(reference)
			}
			TypeRef::Documented { type_ref, .. } => self.resolve(type_ref, depth + 1, bindings),
			TypeRef::Parameter(name) => bindings
				.get(name.as_str())
				.copied()
				.cloned()
				.ok_or_else(|| Error::new(format!("unbound type parameter {name}"))),
			_ => {
				reference.try_map_children(&mut |nested| self.resolve(nested, depth + 1, bindings))
			}
		}
	}
}

pub(super) struct ExpansionBudget {
	remaining: usize,
}

impl ExpansionBudget {
	pub(super) fn new() -> Self {
		Self {
			remaining: MAX_EXPANSION_SIZE,
		}
	}

	// A small template can duplicate a large argument thousands of times.
	// Charge the tree that would be allocated, including string contents,
	// while walking borrowed nodes, before cloning its first occurrence.
	pub(super) fn reserve(
		&mut self,
		root: &TypeRef,
		bindings: &BTreeMap<&str, &TypeRef>,
	) -> Result<()> {
		let mut pending = vec![(root, 1, true)];
		while let Some((expression, depth, substitute)) = pending.pop() {
			if depth > MAX_EXPANSION_DEPTH {
				return Err(depth_error());
			}
			let (expression, substitute) = match expression {
				TypeRef::Parameter(name) if substitute => (
					bindings.get(name.as_str()).copied().unwrap_or(expression),
					false,
				),
				other => (other, substitute),
			};
			let text = match expression {
				TypeRef::Named { key, name, .. } => key.len() + name.len(),
				TypeRef::Parameter(text)
				| TypeRef::StringLiteral(text)
				| TypeRef::Documented { docs: text, .. }
				| TypeRef::WideInteger { rust_type: text } => text.len(),
				TypeRef::Object(fields) => fields
					.iter()
					.map(|field| field.name().len() + field.docs().map_or(0, str::len))
					.sum(),
				TypeRef::Raw(parts) => parts
					.iter()
					.map(|part| match part {
						RawTsPart::Text(text) => text.len(),
						RawTsPart::TypeRef(_) => 0,
					})
					.sum(),
				_ => 0,
			};
			self.remaining = self
				.remaining
				.checked_sub(std::mem::size_of::<TypeRef>() + text)
				.ok_or_else(|| Error::new("concrete type exceeds the expansion size limit"))?;
			expression.visit_children(&mut |child| pending.push((child, depth + 1, substitute)));
		}
		Ok(())
	}
}

fn depth_error() -> Error {
	Error::new("concrete type exceeds the nested expansion limit")
}

fn collect_reachable_keys(
	reference: &TypeRef,
	resolved: &BTreeMap<String, TypeDef>,
	reachable: &mut BTreeSet<String>,
) {
	let mut pending = vec![reference];
	while let Some(item) = pending.pop() {
		if let TypeRef::Named { key, .. } = item
			&& reachable.insert(key.clone())
			&& let Some(def) = resolved.get(key)
		{
			pending.push(def.type_ref());
		}
		item.visit_children(&mut |nested| pending.push(nested));
	}
}

/*
The identity encoding writes each expression as a one-character tag followed by
its contents. A string is written as its byte length, `:`, and its text, and a
list is written as its length, `:`, and its items, so two expressions have the
same encoding only when they differ in nothing but documentation. Field and
expression documentation is not part of an identity because it does not change
the wire shape.
*/

fn write_identity(reference: &TypeRef, identity: &mut String) {
	match reference {
		TypeRef::Undefined => identity.push('u'),
		TypeRef::Null => identity.push('n'),
		TypeRef::Unknown => identity.push('k'),
		TypeRef::Bool => identity.push('b'),
		TypeRef::String => identity.push('s'),
		TypeRef::Number => identity.push('f'),
		TypeRef::Float32 => identity.push('g'),
		TypeRef::Integer(_) | TypeRef::IntegerString(_) => {
			identity.push('i');
			write_identity_text(
				&serde_json::to_string(reference).expect("numeric domain serializes"),
				identity,
			);
		}
		TypeRef::FixedArray { length, item } => {
			identity.push('a');
			write_identity_count(*length, identity);
			write_identity(item, identity);
		}
		TypeRef::WideInteger { rust_type } => {
			identity.push('w');
			write_identity_text(rust_type, identity);
		}
		TypeRef::Named {
			key,
			name,
			type_args,
		} => {
			identity.push('N');
			write_identity_text(key, identity);
			write_identity_text(name, identity);
			write_identity_list(type_args, identity);
		}
		TypeRef::Parameter(name) => {
			identity.push('P');
			write_identity_text(name, identity);
		}
		TypeRef::Documented { type_ref, .. } => write_identity(type_ref, identity),
		TypeRef::Array(item) => {
			identity.push('A');
			write_identity(item, identity);
		}
		TypeRef::Record(record) => {
			identity.push('R');
			write_identity(&record.key, identity);
			write_identity(&record.value, identity);
		}
		TypeRef::FormData => identity.push('F'),
		TypeRef::Blob => identity.push('B'),
		TypeRef::Nullable(inner) => {
			identity.push('?');
			write_identity(inner, identity);
		}
		TypeRef::Union(members) => {
			identity.push('U');
			write_identity_list(members, identity);
		}
		TypeRef::Intersection(members) => {
			identity.push('I');
			write_identity_list(members, identity);
		}
		TypeRef::Object(fields) => {
			identity.push('O');
			write_identity_count(fields.len(), identity);
			for field in fields {
				write_identity_text(field.name(), identity);
				identity.push(match field.presence() {
					FieldPresence::Required => 'r',
					FieldPresence::Optional => 'o',
				});
				write_identity(field.type_ref(), identity);
			}
		}
		TypeRef::Tuple(items) => {
			identity.push('T');
			write_identity_list(items, identity);
		}
		TypeRef::StringLiteral(value) => {
			identity.push('L');
			write_identity_text(value, identity);
		}
		TypeRef::Raw(parts) => {
			identity.push('W');
			write_identity_count(parts.len(), identity);
			for part in parts {
				match part {
					RawTsPart::Text(text) => {
						identity.push('t');
						write_identity_text(text, identity);
					}
					RawTsPart::TypeRef(nested) => {
						identity.push('e');
						write_identity(nested, identity);
					}
				}
			}
		}
	}
}

fn write_identity_list(references: &[TypeRef], identity: &mut String) {
	write_identity_count(references.len(), identity);
	for reference in references {
		write_identity(reference, identity);
	}
}

fn write_identity_text(text: &str, identity: &mut String) {
	write_identity_count(text.len(), identity);
	identity.push_str(text);
}

fn write_identity_count(count: usize, identity: &mut String) {
	identity.push_str(&count.to_string());
	identity.push(':');
}
