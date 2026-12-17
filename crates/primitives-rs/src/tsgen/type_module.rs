//! Complete declaration resolution and module rendering.

use std::collections::{BTreeMap, BTreeSet};

use super::declarations::{SharedTypeNameConflict, split_phase_key};
use super::render::{
	TsContractError, is_valid_type_name, render_exported_type_def, render_type_ref,
};
use super::{TypeDef, TypeIdentity, TypePhase, TypeRef, TypeRegistry};

/// How a module names serialize and deserialize definitions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PhaseNaming {
	/// Merge compatible phases under their shared name and reject divergent shapes.
	Shared,
	/// Merge compatible phases of the same Rust type under one name, and
	/// disambiguate unrelated Rust types that share a simple name using their
	/// shortest distinguishing module-path prefix.
	SharedDisambiguated,
	/// Preserve each phase exactly and resolve collisions without exposing
	/// application module paths. Unambiguous names stay unchanged.
	ExactDisambiguated,
	/// Keep each phase exact and append the supplied suffix to each phase's name.
	Separate {
		/// Suffix for deserialize definitions, such as `Input`.
		input_suffix: String,
		/// Suffix for serialize definitions, such as `Output`.
		output_suffix: String,
	},
}

/// Failure to resolve or render a complete module.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModuleError {
	/// Definitions export the same name but cannot share one declaration.
	SharedName {
		/// Conflicting export name.
		name: String,
		/// The keys of every definition that exports the name, in lexical
		/// order.
		keys: Vec<String>,
		/// Reason that the declarations cannot merge.
		reason: SharedTypeNameConflict,
	},
	/// An expression references an absent, incorrectly named, or incorrectly applied definition.
	InvalidReference {
		/// Referenced identity key.
		key: String,
		/// Referenced TypeScript name.
		name: String,
		/// Specific mismatch.
		reason: String,
	},
	/// A parameter is invalid, repeated, unbound, or shadows a referenced declaration.
	InvalidParameter {
		/// Parameter name.
		name: String,
		/// Specific mismatch.
		reason: String,
	},
	/// A recursive alias cannot be expressed within TypeScript's declaration rules.
	RecursiveAlias(super::Error),
	/// A definition contains an invalid TypeScript name or unsupported wire value.
	Render {
		/// Definition name, or `None` for a standalone reference.
		name: Option<String>,
		/// Rendering failure.
		source: TsContractError,
	},
}

impl std::fmt::Display for ModuleError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::SharedName { name, keys, reason } => write!(
				f,
				"conflicting TypeScript declarations for {name} (definition keys {}): {reason}",
				keys.join(", ")
			),
			Self::InvalidReference { key, name, reason } => {
				write!(f, "invalid reference {name} ({key}): {reason}")
			}
			Self::InvalidParameter { name, reason } => {
				write!(f, "invalid type parameter {name}: {reason}")
			}
			Self::RecursiveAlias(error) => error.fmt(f),
			Self::Render { name, source } => match name {
				Some(name) => write!(f, "the type {name}: {source}"),
				None => source.fmt(f),
			},
		}
	}
}
impl std::error::Error for ModuleError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Render { source, .. } => Some(source),
			Self::RecursiveAlias(error) => Some(error),
			_ => None,
		}
	}
}

/// A validated, deterministically ordered set of declarations in one TS namespace.
///
/// Construction checks keys, names, parameter scope, argument counts, and every
/// dependency. Declarations are ordered by export name; TypeScript permits forward
/// references and recursive declarations. Callers own file layout and writes.
#[derive(Clone, Debug)]
pub struct TypeModule {
	definitions: Vec<TypeDef>,
	originals: BTreeMap<String, TypeDef>,
	names: BTreeMap<String, String>,
	keys: BTreeMap<String, String>,
}

/// Render a complete set of resolved declarations in input order.
pub fn render_resolved_module(definitions: &[TypeDef]) -> Result<Vec<String>, ModuleError> {
	let aliases = super::recursive_aliases::recursive_alias_replacements(definitions)
		.map_err(ModuleError::RecursiveAlias)?;
	definitions
		.iter()
		.enumerate()
		.map(|(index, def)| {
			let mut source = String::new();
			let def = aliases.get(&index).unwrap_or(def);
			render_exported_type_def(def, &mut source).map_err(|source| ModuleError::Render {
				name: Some(def.name().to_owned()),
				source,
			})?;
			Ok(source)
		})
		.collect()
}

impl TypeModule {
	/// Resolve all collected definitions with an explicit phase naming policy.
	pub fn new(registry: TypeRegistry, phase_naming: PhaseNaming) -> Result<Self, ModuleError> {
		let originals: BTreeMap<_, _> = registry
			.into_defs()
			.into_iter()
			.map(|def| (def.key().to_owned(), def))
			.collect();
		let mut names = BTreeMap::new();
		let mut groups = BTreeMap::<String, Vec<TypeDef>>::new();
		if phase_naming == PhaseNaming::ExactDisambiguated {
			assign_exact_names(&originals, &mut names, &mut groups);
		} else if phase_naming == PhaseNaming::SharedDisambiguated {
			assign_disambiguated_names(&originals, &mut names, &mut groups);
		} else {
			for def in originals.values() {
				let name = match (&phase_naming, split_phase_key(def.key())) {
					(
						PhaseNaming::Separate {
							input_suffix,
							output_suffix,
						},
						Some((_, phase)),
					) => {
						format!(
							"{}{}",
							def.name(),
							match phase {
								TypePhase::Serialize => output_suffix,
								TypePhase::Deserialize => input_suffix,
							}
						)
					}
					_ => def.name().to_owned(),
				};
				names.insert(def.key().to_owned(), name.clone());
				groups.entry(name).or_default().push(def.clone());
			}
		}
		let mut module = Self {
			definitions: Vec::new(),
			originals,
			names,
			keys: BTreeMap::new(),
		};
		for def in module.originals.values() {
			let mut parameters = BTreeSet::new();
			let mut references = BTreeSet::new();
			def.type_ref().visit(&mut |reference| {
				if let TypeRef::Named { key, name, .. } = reference {
					references.insert(module.names.get(key).unwrap_or(name).clone());
				}
			});
			for param in def.type_params() {
				if !is_valid_type_name(param)
					|| !parameters.insert(param.clone())
					|| references.contains(param)
				{
					return Err(ModuleError::InvalidParameter { name: param.clone(), reason: "parameter names must be valid, unique, and distinct from referenced declarations".to_owned() });
				}
			}
			module.validate_reference(def.type_ref(), &parameters)?;
		}
		for (name, defs) in groups {
			let original_keys: Vec<_> = defs.iter().map(|def| def.key().to_owned()).collect();
			let mut defs = defs.into_iter();
			let first = defs.next().expect("each group contains a definition");
			let def = defs.try_fold(first, |merged, other| {
				if !matches!(
					phase_naming,
					PhaseNaming::Shared | PhaseNaming::SharedDisambiguated
				) {
					return Err(ModuleError::SharedName {
						name: name.clone(),
						keys: original_keys.clone(),
						reason: SharedTypeNameConflict::UnrelatedTypes,
					});
				}
				merged
					.merge_shared_name_with(&other)
					.map_err(|reason| ModuleError::SharedName {
						name: name.clone(),
						keys: original_keys.clone(),
						reason,
					})
			})?;
			if original_keys.len() > 1
				&& let Some(existing) = module.originals.get(def.key())
			{
				return Err(ModuleError::InvalidReference {
					key: def.key().to_owned(),
					name,
					reason: format!("the merged key already belongs to {}", existing.name()),
				});
			}
			for key in original_keys {
				module.keys.insert(key, def.key().to_owned());
			}
			let mut resolved = TypeDef::new(
				TypeIdentity {
					registry_key: def.key(),
					export_name: &name,
				},
				def.type_ref().clone(),
			)
			.set_type_params(def.type_params().to_vec());
			if let Some(docs) = def.docs() {
				resolved = resolved.set_docs(docs);
			}
			module.definitions.push(resolved);
		}
		for def in &mut module.definitions {
			*def = def.with_type_ref(rename_references(
				def.type_ref(),
				&module.names,
				&module.keys,
			));
		}
		for def in &module.definitions {
			super::render::validate_type_def(def).map_err(|source| ModuleError::Render {
				name: Some(def.name().to_owned()),
				source,
			})?;
		}
		Ok(module)
	}

	/// Return resolved declarations in lexical export-name order.
	pub fn type_defs(&self) -> &[TypeDef] {
		&self.definitions
	}

	/// Validate a collected type's reference and apply this module's phase names.
	pub fn resolve_type_ref(&self, reference: &TypeRef) -> Result<TypeRef, ModuleError> {
		self.validate_reference(reference, &BTreeSet::new())?;
		Ok(rename_references(reference, &self.names, &self.keys))
	}

	/// Render a collected type's reference with this module's phase names.
	pub fn render_type_ref(&self, reference: &TypeRef) -> Result<String, ModuleError> {
		render_type_ref(&self.resolve_type_ref(reference)?)
			.map_err(|source| ModuleError::Render { name: None, source })
	}

	/// Render every definition as an exported declaration, preserving documentation.
	pub fn render(&self) -> Result<String, ModuleError> {
		let mut source = render_resolved_module(&self.definitions)?.concat();
		if source.is_empty() {
			source.push_str("export {};\n");
		}
		Ok(source)
	}

	fn validate_reference(
		&self,
		reference: &TypeRef,
		params: &BTreeSet<String>,
	) -> Result<(), ModuleError> {
		let mut result = Ok(());
		reference.visit(&mut |reference| {
			if result.is_err() {
				return;
			}
			match reference {
				TypeRef::Named {
					key,
					name,
					type_args,
				} => {
					let reason = match self.originals.get(key) {
						None => Some("no definition has this key".to_owned()),
						Some(def) if def.name() != name => {
							Some(format!("the definition is named {}", def.name()))
						}
						Some(def) if def.type_params().len() != type_args.len() => Some(format!(
							"expected {} arguments, received {}",
							def.type_params().len(),
							type_args.len()
						)),
						_ => None,
					};
					if let Some(reason) = reason {
						result = Err(ModuleError::InvalidReference {
							key: key.clone(),
							name: name.clone(),
							reason,
						});
					}
				}
				TypeRef::Parameter(name) if !params.contains(name) => {
					result = Err(ModuleError::InvalidParameter {
						name: name.clone(),
						reason: "no enclosing declaration binds this parameter".to_owned(),
					});
				}
				_ => {}
			}
		});
		result
	}
}

fn rename_references(
	reference: &TypeRef,
	names: &BTreeMap<String, String>,
	keys: &BTreeMap<String, String>,
) -> TypeRef {
	reference.map_type_refs(&mut |reference| match reference {
		TypeRef::Named {
			key,
			name,
			type_args,
		} => Some(TypeRef::generic(
			TypeIdentity {
				registry_key: keys.get(key).unwrap_or(key),
				export_name: names.get(key).unwrap_or(name),
			},
			type_args
				.iter()
				.map(|arg| rename_references(arg, names, keys))
				.collect(),
		)),
		_ => None,
	})
}

fn assign_exact_names(
	originals: &BTreeMap<String, TypeDef>,
	names: &mut BTreeMap<String, String>,
	groups: &mut BTreeMap<String, Vec<TypeDef>>,
) {
	let mut counts = BTreeMap::new();
	for def in originals.values() {
		*counts.entry(def.name()).or_insert(0usize) += 1;
	}
	let mut reserved = counts
		.keys()
		.map(|name| name.to_string())
		.collect::<BTreeSet<_>>();
	let mut next_by_base = BTreeMap::new();
	for def in originals.values() {
		let name = if counts[def.name()] == 1 {
			def.name().to_owned()
		} else {
			let phase = match split_phase_key(def.key()) {
				Some((_, TypePhase::Deserialize)) => "Input",
				Some((_, TypePhase::Serialize)) => "Output",
				None => "",
			};
			let base = format!("{}{phase}", def.name());
			let next = next_by_base.entry(base.clone()).or_insert(1usize);
			loop {
				let candidate = if *next == 1 {
					base.clone()
				} else {
					format!("{base}_{next}")
				};
				*next += 1;
				if reserved.insert(candidate.clone()) {
					break candidate;
				}
			}
		};
		names.insert(def.key().to_owned(), name.clone());
		groups.insert(name, vec![def.clone()]);
	}
}

fn assign_disambiguated_names(
	originals: &BTreeMap<String, TypeDef>,
	names: &mut BTreeMap<String, String>,
	groups: &mut BTreeMap<String, Vec<TypeDef>>,
) {
	let mut by_export_name: BTreeMap<String, BTreeMap<String, Vec<TypeDef>>> = BTreeMap::new();
	for def in originals.values() {
		let base_key = split_phase_key(def.key())
			.map_or(def.key(), |(base, _)| base)
			.to_owned();
		by_export_name
			.entry(def.name().to_owned())
			.or_default()
			.entry(base_key)
			.or_default()
			.push(def.clone());
	}

	let mut reserved = BTreeSet::new();
	for (export_name, by_base) in &by_export_name {
		if by_base.len() == 1 {
			reserved.insert(export_name.clone());
		}
	}

	for (export_name, by_base) in by_export_name {
		if by_base.len() == 1 {
			for defs in by_base.into_values() {
				for def in defs {
					names.insert(def.key().to_owned(), export_name.clone());
					groups.entry(export_name.clone()).or_default().push(def);
				}
			}
			continue;
		}

		let entries: Vec<(String, Vec<TypeDef>, Vec<String>)> = by_base
			.into_iter()
			.map(|(base_key, defs)| {
				let module_segments = extract_module_segments(&base_key);
				(base_key, defs, module_segments)
			})
			.collect();
		let max_depth = entries
			.iter()
			.map(|(_, _, segments)| segments.len())
			.max()
			.unwrap_or(0);

		let mut chosen_depth = max_depth;
		for depth in 1..=max_depth {
			let mut seen = BTreeSet::new();
			let mut unique = true;
			for (_, _, segments) in &entries {
				let candidate = format_disambiguated_name(segments, depth, &export_name);
				if reserved.contains(&candidate) || !seen.insert(candidate) {
					unique = false;
					break;
				}
			}
			if unique {
				chosen_depth = depth;
				break;
			}
		}

		for (_, defs, segments) in entries {
			let base_candidate = format_disambiguated_name(&segments, chosen_depth, &export_name);
			let mut assigned = base_candidate.clone();
			let mut suffix = 2usize;
			while !reserved.insert(assigned.clone()) {
				assigned = format!("{base_candidate}_{suffix}");
				suffix += 1;
			}
			for def in defs {
				names.insert(def.key().to_owned(), assigned.clone());
				groups.entry(assigned.clone()).or_default().push(def);
			}
		}
	}
}

fn extract_module_segments(base_key: &str) -> Vec<String> {
	let parts: Vec<&str> = base_key.split("::").collect();
	if parts.len() <= 1 {
		return Vec::new();
	}
	parts[..parts.len() - 1]
		.iter()
		.map(|segment| to_pascal_identifier_part(segment))
		.filter(|segment| !segment.is_empty())
		.collect()
}

fn format_disambiguated_name(segments: &[String], depth: usize, export_name: &str) -> String {
	if segments.is_empty() || depth == 0 {
		return export_name.to_owned();
	}
	let start = segments.len().saturating_sub(depth);
	let prefix = segments[start..].join("_");
	format!("{prefix}_{export_name}")
}

fn to_pascal_identifier_part(segment: &str) -> String {
	let mut out = String::new();
	let mut capitalize_next = true;
	for ch in segment.chars() {
		if ch.is_ascii_alphanumeric() {
			if capitalize_next {
				out.push(ch.to_ascii_uppercase());
				capitalize_next = false;
			} else {
				out.push(ch);
			}
		} else {
			capitalize_next = true;
		}
	}
	if out.starts_with(|ch: char| ch.is_ascii_digit()) {
		out.insert(0, '_');
	}
	out
}
