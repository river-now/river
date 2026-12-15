//! URL search parameters: deriving a [`SearchShape`] from a `TsGen` input type,
//! parsing query entries under Rule 1, and serializing JSON search values to
//! canonical query pairs.
//!
//! Each top-level field of a search struct owns one query key and uses one of
//! three value-disjoint encoding forms:
//!
//! 1. **Plain single value (`scalar`)**: non-nullable scalars (`String`, finite
//!    numbers, `IntegerString<T>`, `bool`, unit string enums) and
//!    `Option<NonNullableScalar>`. Absent keys decode as `None` (or fail as
//!    missing when required). Empty values such as `?q=` decode as `""` for
//!    strings and fail for numbers and booleans. Duplicate keys fail.
//! 2. **Repeated plain keys (`scalar-array`)**: `Vec<NonNullableScalar>`.
//!    Absent keys decode as `[]` (or are omitted when optional). Non-empty
//!    arrays emit repeated pairs such as `?tag=rust&tag=web`.
//! 3. **Compact canonical JSON (`json`)**: always-object top-level types
//!    (nested structs, maps, and always-object enums), `Option<Object>`, and
//!    non-scalar arrays (`Vec<Object>`, `Vec<Option<Object>>`, `Vec<Vec<T>>`,
//!    `Vec<Tuple>`). Duplicate keys fail.
//!
//! Vorma reserves `vorma-json` and `vorma-assets` and removes them from the
//! page query before middleware runs. Search shapes must not declare either
//! name as a top-level field or permitted map key.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::fmt;

use primitives_rs::tsgen::{
	self as tsgen, FieldDef, FieldPresence, TsGen, TypeDef, TypePhase, TypeRef, TypeRegistry,
};
use serde_json::{Map, Number, Value};
use vorma_contract::contract::{MAX_JSON_FIELD_DEPTH, TRANSPORT_QUERY_KEYS};
pub use vorma_contract::search::{
	PermittedStrings, SearchField, SearchFieldShape, SearchJsonField, SearchJsonKind,
	SearchJsonNode, SearchScalar, SearchShape,
};

/// A search input type without a URL spelling.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SearchShapeError {
	/// The type's TypeScript definitions could not be collected.
	Defs(tsgen::Error),
	/// A top-level field or permitted map key uses Vorma's reserved query key.
	ReservedName {
		/// The reserved name declared by the input type.
		name: String,
	},
	/// The value at a field path has no unambiguous URL spelling.
	Unsupported {
		/// Dotted field path, empty for the root.
		path: String,
		/// Explanation of why the type is rejected and how to express it.
		reason: String,
	},
}

impl fmt::Display for SearchShapeError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Defs(error) => write!(f, "{error}"),
			Self::ReservedName { name } => write!(
				f,
				"field {name:?} uses a reserved name; Vorma's wire protocol reserves {name:?}"
			),
			Self::Unsupported { path, reason } if path.is_empty() => {
				write!(f, "unsupported search input: {reason}")
			}
			Self::Unsupported { path, reason } => {
				write!(f, "unsupported search input field {path:?}: {reason}")
			}
		}
	}
}

impl Error for SearchShapeError {}

fn unsupported_error(path: &str, reason: impl Into<String>) -> SearchShapeError {
	SearchShapeError::Unsupported {
		path: path.to_owned(),
		reason: reason.into(),
	}
}

/// Derives the search shape of a Rust input type from its `TsGen`
/// description of the deserialized form.
///
/// The root must be a struct or a string-keyed map. Every top-level field must
/// fall into one of the three value-disjoint encoding forms (`scalar`,
/// `scalar-array`, or `json`), and no top-level field or permitted root map key
/// may be named by one of the [`TRANSPORT_QUERY_KEYS`].
pub fn derive_search_shape<T: TsGen>() -> Result<SearchShape, SearchShapeError> {
	let mut registry = TypeRegistry::default();
	T::collect_type_defs_for(TypePhase::Deserialize, &mut registry)
		.map_err(SearchShapeError::Defs)?;
	let graph =
		primitives_rs::tsgen::TypeGraph::new(T::type_ref_for(TypePhase::Deserialize), &registry)
			.map_err(SearchShapeError::Defs)?;
	ShapeDerivation {
		defs: &graph.type_defs,
		visiting: Vec::new(),
	}
	.derive_root(&graph.root)
}

/// Derives the search shape of a client-only search struct from its `TsGen`
/// description of the deserialized form.
///
/// The root must be a non-empty struct with every top-level field optional
/// (`#[serde(default)]`) and non-empty field names.
pub(crate) fn derive_client_only_search_shape<T: TsGen>() -> Result<SearchShape, SearchShapeError> {
	let shape = derive_search_shape::<T>()?;
	let SearchShape::Object { ref fields } = shape else {
		return Err(unsupported_error(
			"",
			"a client-only search input must be a struct with named fields",
		));
	};
	if fields.is_empty() {
		return Err(unsupported_error(
			"",
			"a client-only search input must declare at least one field",
		));
	}
	for (name, field) in fields {
		if name.is_empty() {
			return Err(unsupported_error(
				"",
				"a client-only search input cannot declare an empty parameter name",
			));
		}
		if !field.optional {
			return Err(unsupported_error(
				name,
				"every top-level field of a client-only search input must be optional (add #[serde(default)])",
			));
		}
	}
	Ok(shape)
}

struct ShapeDerivation<'a> {
	defs: &'a [TypeDef],
	visiting: Vec<&'a str>,
}

impl<'a> ShapeDerivation<'a> {
	fn lookup_named(
		&self,
		key: &str,
		name: &str,
		path: &str,
	) -> Result<&'a TypeRef, SearchShapeError> {
		self.defs
			.iter()
			.find(|def| def.key() == key)
			.map(TypeDef::type_ref)
			.ok_or_else(|| {
				unsupported_error(path, format!("the type {name} has no collected definition"))
			})
	}

	fn derive_root(&mut self, type_ref: &'a TypeRef) -> Result<SearchShape, SearchShapeError> {
		match type_ref {
			TypeRef::Named { key, name, .. } => {
				if self.visiting.contains(&key.as_str()) {
					return Err(unsupported_error(
						"",
						"recursive types cannot be the root search input",
					));
				}
				let inner = self.lookup_named(key, name, "")?;
				self.visiting.push(key);
				let result = self.derive_root(inner);
				self.visiting.pop();
				result
			}
			TypeRef::Object(fields) => {
				let mut out = BTreeMap::new();
				self.collect_root_object_fields(fields, &mut out)?;
				Ok(SearchShape::Object { fields: out })
			}
			TypeRef::Intersection(members) => {
				let mut out = BTreeMap::new();
				for member in members {
					self.collect_flattened_root_member(member, &mut out)?;
				}
				Ok(SearchShape::Object { fields: out })
			}
			TypeRef::Record(record) => {
				let key = self.derive_permitted_strings(&record.key, "")?;
				if let PermittedStrings::OneOf(values) = &key
					&& let Some(reserved) = values
						.iter()
						.find(|value| TRANSPORT_QUERY_KEYS.contains(&value.as_str()))
				{
					return Err(SearchShapeError::ReservedName {
						name: reserved.clone(),
					});
				}
				let value = self.derive_root_record_value(&record.value, "*")?;
				Ok(SearchShape::Record { key, value })
			}
			_ => Err(unsupported_error(
				"",
				"the search input must deserialize from a structural object",
			)),
		}
	}

	fn collect_flattened_root_member(
		&mut self,
		member: &'a TypeRef,
		out: &mut BTreeMap<String, SearchField>,
	) -> Result<(), SearchShapeError> {
		match member {
			TypeRef::Named { key, name, .. } => {
				if self.visiting.contains(&key.as_str()) {
					return Err(unsupported_error(
						"",
						"recursive types cannot be flattened into the root search input",
					));
				}
				let inner = self.lookup_named(key, name, "")?;
				self.visiting.push(key);
				let result = self.collect_flattened_root_member(inner, out);
				self.visiting.pop();
				result
			}
			TypeRef::Object(fields) => self.collect_root_object_fields(fields, out),
			TypeRef::Intersection(members) => {
				for nested in members {
					self.collect_flattened_root_member(nested, out)?;
				}
				Ok(())
			}
			_ => Err(unsupported_error(
				"",
				"a flattened field must be a struct that is not optional",
			)),
		}
	}

	fn collect_root_object_fields(
		&mut self,
		fields: &'a [FieldDef],
		out: &mut BTreeMap<String, SearchField>,
	) -> Result<(), SearchShapeError> {
		for field in fields {
			let name = field.name();
			if TRANSPORT_QUERY_KEYS.contains(&name) {
				return Err(SearchShapeError::ReservedName {
					name: name.to_owned(),
				});
			}
			if out.contains_key(name) {
				return Err(unsupported_error(
					"",
					format!("the field {name} appears more than once"),
				));
			}
			let derived = self.derive_top_level_field(field.type_ref(), field.presence(), name)?;
			out.insert(name.to_owned(), derived);
		}
		Ok(())
	}

	fn derive_root_record_value(
		&mut self,
		type_ref: &'a TypeRef,
		path: &str,
	) -> Result<SearchFieldShape, SearchShapeError> {
		let mut members = Vec::new();
		let mut is_nullable = false;
		self.flatten_union(type_ref, path, &mut members, &mut is_nullable, Some(0))?;
		if is_nullable {
			return Err(unsupported_error(
				path,
				"a root map cannot hold nullable values because URL queries omit null entries and cannot distinguish an absent key from a null value; wrap the map in a named struct field",
			));
		}
		match self.classify_top_level_members(type_ref, &members, false, path)? {
			shape @ (SearchFieldShape::Scalar(_)
			| SearchFieldShape::Json {
				value: SearchJsonKind::Object,
				..
			}) => Ok(shape),
			SearchFieldShape::ScalarArray { .. }
			| SearchFieldShape::Json {
				value: SearchJsonKind::Array,
				..
			} => Err(unsupported_error(
				path,
				"a root map cannot hold Vec<T> values because URL queries omit empty arrays and cannot distinguish an absent key from an empty array entry; wrap the map in a named struct field",
			)),
		}
	}

	fn derive_top_level_field(
		&mut self,
		type_ref: &'a TypeRef,
		presence: FieldPresence,
		path: &str,
	) -> Result<SearchField, SearchShapeError> {
		let mut members = Vec::new();
		let mut is_nullable = false;
		self.flatten_union(type_ref, path, &mut members, &mut is_nullable, Some(0))?;
		if is_nullable && presence == FieldPresence::Required {
			return Err(unsupported_error(
				path,
				"a required nullable field cannot be a top-level search field because URL queries omit null values; use Option<T> or wrap this field inside a nested struct",
			));
		}
		let shape = self.classify_top_level_members(type_ref, &members, is_nullable, path)?;
		Ok(SearchField {
			shape,
			optional: presence == FieldPresence::Optional,
		})
	}

	/// Flattens named type aliases, nullable wrappers, and unions into concrete
	/// non-null members. When `nullable_depth` is `Some(depth)`, nested
	/// nullability (`Option<Option<T>>`) is rejected.
	fn flatten_union(
		&mut self,
		type_ref: &'a TypeRef,
		path: &str,
		out: &mut Vec<&'a TypeRef>,
		saw_null: &mut bool,
		nullable_depth: Option<usize>,
	) -> Result<(), SearchShapeError> {
		match type_ref {
			TypeRef::Named { key, name, .. } => {
				if self.visiting.contains(&key.as_str()) {
					return Err(unsupported_error(
						path,
						"recursive type aliases cannot be top-level search fields or array items",
					));
				}
				let inner = self.lookup_named(key, name, path)?;
				self.visiting.push(key);
				let result = self.flatten_union(inner, path, out, saw_null, nullable_depth);
				self.visiting.pop();
				result
			}
			TypeRef::Nullable(inner) => {
				let next_depth = match nullable_depth {
					Some(depth) if depth >= 1 => {
						return Err(unsupported_error(
							path,
							"Option<Option<T>> cannot be a top-level search field because URL queries omit absent values and cannot distinguish None from Some(None); use Option<T> or wrap this field inside a nested struct",
						));
					}
					Some(depth) => Some(depth + 1),
					None => None,
				};
				*saw_null = true;
				self.flatten_union(inner, path, out, saw_null, next_depth)
			}
			TypeRef::Union(members) => {
				if members.is_empty() {
					return Err(unsupported_error(
						path,
						"a union with no variants has no URL spelling",
					));
				}
				let has_null = members.iter().any(|member| matches!(member, TypeRef::Null));
				let next_depth = match nullable_depth {
					Some(depth) if has_null && depth >= 1 => {
						return Err(unsupported_error(
							path,
							"Option<Option<T>> cannot be a top-level search field because URL queries omit absent values and cannot distinguish None from Some(None); use Option<T> or wrap this field inside a nested struct",
						));
					}
					Some(depth) if has_null => Some(depth + 1),
					other => other,
				};
				if has_null {
					*saw_null = true;
				}
				for member in members {
					if matches!(member, TypeRef::Null) {
						continue;
					}
					self.flatten_union(member, path, out, saw_null, next_depth)?;
				}
				Ok(())
			}
			TypeRef::Null if nullable_depth.is_none() => {
				*saw_null = true;
				Ok(())
			}
			other => {
				out.push(other);
				Ok(())
			}
		}
	}

	fn classify_top_level_members(
		&mut self,
		original: &'a TypeRef,
		members: &[&'a TypeRef],
		is_nullable: bool,
		path: &str,
	) -> Result<SearchFieldShape, SearchShapeError> {
		if let Some(scalar) = try_members_as_scalar(members) {
			return Ok(SearchFieldShape::Scalar(scalar));
		}
		let [only] = members else {
			if members.is_empty() {
				return Err(unsupported_error(
					path,
					"a union of only null carries nothing",
				));
			}
			if members
				.iter()
				.all(|member| self.is_always_object(member, &mut HashSet::new()))
			{
				return self.json_shape(original, SearchJsonKind::Object, path);
			}
			return Err(unsupported_error(
				path,
				"unions or enums mixing scalar, array, or object representations cannot be a top-level search field; use #[serde(tag = \"...\")] or #[serde(tag = \"...\", content = \"...\")], or wrap this field inside a nested struct",
			));
		};

		match *only {
			TypeRef::Object(_) | TypeRef::Record(_) | TypeRef::Intersection(_) => {
				if !self.is_always_object(only, &mut HashSet::new()) {
					return Err(unsupported_error(
						path,
						"a flattened field must be a struct that is not optional",
					));
				}
				self.json_shape(original, SearchJsonKind::Object, path)
			}
			TypeRef::Array(item) => {
				if is_nullable {
					return Err(unsupported_error(
						path,
						"Option<Vec<T>> cannot be a top-level search field because URL queries omit empty arrays and cannot distinguish None from Some([]); use Vec<T> or wrap this field inside a nested struct",
					));
				}
				self.derive_top_level_array_item(original, item, path)
			}
			TypeRef::Tuple(_) => Err(unsupported_error(
				path,
				"tuples cannot be top-level search fields because JSON arrays collide with repeated-key scalar arrays; wrap this field inside a nested struct",
			)),
			TypeRef::WideInteger { rust_type } => Err(wide_integer_error(path, rust_type)),
			TypeRef::Undefined => Err(unsupported_error(path, "undefined has no URL spelling")),
			TypeRef::Null => Err(unsupported_error(path, "null has no URL spelling")),
			TypeRef::Unknown => Err(unsupported_error(path, "unknown has no URL spelling")),
			TypeRef::FormData => Err(unsupported_error(path, "FormData has no URL spelling")),
			TypeRef::Blob => Err(unsupported_error(path, "Blob has no URL spelling")),
			TypeRef::Raw(_) => Err(unsupported_error(
				path,
				"a raw TypeScript type has no URL spelling",
			)),
			TypeRef::Bool
			| TypeRef::String
			| TypeRef::Number
			| TypeRef::Integer
			| TypeRef::StringLiteral(_)
			| TypeRef::Named { .. }
			| TypeRef::Nullable(_)
			| TypeRef::Union(_)
			| TypeRef::Parameter(_)
			| TypeRef::Documented { .. } => {
				unreachable!(
					"flattened non-scalar member cannot be scalar, named, nullable, union, or raw"
				)
			}
		}
	}

	fn derive_top_level_array_item(
		&mut self,
		original: &'a TypeRef,
		item: &'a TypeRef,
		path: &str,
	) -> Result<SearchFieldShape, SearchShapeError> {
		let mut members = Vec::new();
		let mut item_nullable = false;
		self.flatten_union(item, path, &mut members, &mut item_nullable, None)?;
		if members.is_empty() {
			return Err(unsupported_error(
				path,
				"an array of only null has no URL spelling",
			));
		}

		let any_scalar = members.iter().any(|member| is_scalar_type_ref(member));
		if any_scalar {
			let all_scalar = members.iter().all(|member| is_scalar_type_ref(member));
			if item_nullable && all_scalar {
				return Err(unsupported_error(
					path,
					"Vec<Option<T>> with scalar items cannot be a top-level search field because non-null elements collide with repeated-key scalar arrays; wrap this field inside a nested struct",
				));
			}
			if !item_nullable && let Some(scalar) = try_members_as_scalar(&members) {
				return Ok(SearchFieldShape::ScalarArray { item: scalar });
			}
			return Err(unsupported_error(
				path,
				"Vec<Enum> mixing scalar or string variants with object or array variants cannot be a top-level search field because scalar-only arrays collide with repeated-key scalar arrays; use #[serde(tag = \"...\")] or #[serde(tag = \"...\", content = \"...\")] on the enum, or wrap this field inside a nested struct",
			));
		}

		// Every non-null element is guaranteed non-scalar (object, array, or tuple).
		for member in &members {
			if !self.is_always_non_scalar(member, &mut HashSet::new()) {
				return Err(unsupported_error(
					path,
					"array items must be either all non-nullable scalars or all non-scalar JSON values; wrap this field inside a nested struct",
				));
			}
		}
		self.json_shape(original, SearchJsonKind::Array, path)
	}

	fn derive_permitted_strings(
		&mut self,
		type_ref: &'a TypeRef,
		path: &str,
	) -> Result<PermittedStrings, SearchShapeError> {
		let mut members = Vec::new();
		let mut is_nullable = false;
		self.flatten_union(type_ref, path, &mut members, &mut is_nullable, Some(0))?;
		if is_nullable {
			return Err(unsupported_error(
				path,
				"map keys must be strings or string enums",
			));
		}
		match members.as_slice() {
			[TypeRef::String] => Ok(PermittedStrings::Any),
			list if !list.is_empty()
				&& list
					.iter()
					.all(|member| matches!(member, TypeRef::StringLiteral(_))) =>
			{
				Ok(PermittedStrings::OneOf(
					list.iter()
						.map(|member| match member {
							TypeRef::StringLiteral(value) => value.clone(),
							_ => unreachable!(),
						})
						.collect(),
				))
			}
			_ => Err(unsupported_error(
				path,
				"map keys must be strings or string enums",
			)),
		}
	}

	fn is_always_object(&self, type_ref: &'a TypeRef, seen: &mut HashSet<&'a str>) -> bool {
		match type_ref {
			TypeRef::Object(_) | TypeRef::Record(_) => true,
			TypeRef::Intersection(members) => {
				!members.is_empty() && members.iter().all(|m| self.is_always_object(m, seen))
			}
			TypeRef::Union(members) => {
				!members.is_empty() && members.iter().all(|m| self.is_always_object(m, seen))
			}
			TypeRef::Named { key, .. } => {
				if !seen.insert(key.as_str()) {
					return false;
				}
				let result = self
					.defs
					.iter()
					.find(|def| def.key() == key)
					.is_some_and(|def| self.is_always_object(def.type_ref(), seen));
				seen.remove(key.as_str());
				result
			}
			_ => false,
		}
	}

	fn is_always_non_scalar(&self, type_ref: &'a TypeRef, seen: &mut HashSet<&'a str>) -> bool {
		match type_ref {
			TypeRef::Object(_) | TypeRef::Record(_) | TypeRef::Array(_) | TypeRef::Tuple(_) => true,
			TypeRef::Intersection(members) => {
				!members.is_empty() && members.iter().all(|m| self.is_always_object(m, seen))
			}
			TypeRef::Union(members) => {
				!members.is_empty()
					&& members
						.iter()
						.all(|m| matches!(m, TypeRef::Null) || self.is_always_non_scalar(m, seen))
			}
			TypeRef::Nullable(inner) => self.is_always_non_scalar(inner, seen),
			TypeRef::Named { key, .. } => {
				if !seen.insert(key.as_str()) {
					return false;
				}
				let result = self
					.defs
					.iter()
					.find(|def| def.key() == key)
					.is_some_and(|def| self.is_always_non_scalar(def.type_ref(), seen));
				seen.remove(key.as_str());
				result
			}
			_ => false,
		}
	}

	fn json_shape(
		&mut self,
		original: &'a TypeRef,
		value: SearchJsonKind,
		path: &str,
	) -> Result<SearchFieldShape, SearchShapeError> {
		let mut schema = Vec::new();
		self.json_node(original, path, &mut schema, &mut HashMap::new())?;
		Ok(SearchFieldShape::Json { value, schema })
	}

	fn json_node(
		&mut self,
		type_ref: &'a TypeRef,
		path: &str,
		nodes: &mut Vec<SearchJsonNode>,
		named: &mut HashMap<&'a str, usize>,
	) -> Result<usize, SearchShapeError> {
		use SearchJsonNode as Node;
		let index = nodes.len();
		if let TypeRef::Named { key, name, .. } = type_ref {
			if let Some(existing) = named.get(key.as_str()) {
				// A chain of aliases must reach a concrete node before cycling.
				if *existing == index {
					return Err(unsupported_error(
						path,
						"a recursive alias has no JSON representation",
					));
				}
				return Ok(*existing);
			}
			named.insert(key, index);
			let resolved =
				self.json_node(self.lookup_named(key, name, path)?, path, nodes, named)?;
			// An alias can resolve to a previous node without allocating a new one.
			named.insert(key, resolved);
			return Ok(resolved);
		}
		// Reserve the index before descending so children can refer to their parent.
		nodes.push(Node::Null);
		nodes[index] = match type_ref {
			TypeRef::Named { .. } => unreachable!(),
			TypeRef::Bool => Node::Boolean,
			TypeRef::String => Node::String,
			TypeRef::Number | TypeRef::Integer => Node::Number,
			TypeRef::StringLiteral(value) => Node::Literal(value.clone()),
			TypeRef::Null => Node::Null,
			TypeRef::Nullable(inner) => Node::Nullable(self.json_node(inner, path, nodes, named)?),
			TypeRef::Array(inner) => Node::Array(self.json_node(inner, path, nodes, named)?),
			TypeRef::Tuple(items) | TypeRef::Union(items) | TypeRef::Intersection(items) => {
				if matches!(type_ref, TypeRef::Union(_)) && items.is_empty() {
					return Err(unsupported_error(
						path,
						"a union with no variants has no URL spelling",
					));
				}
				let mut children = Vec::with_capacity(items.len());
				for item in items {
					if matches!(type_ref, TypeRef::Intersection(_))
						&& !self.is_always_object(item, &mut HashSet::new())
					{
						return Err(unsupported_error(
							path,
							"a flattened field must be a struct that is not optional",
						));
					}
					children.push(self.json_node(item, path, nodes, named)?);
				}
				match type_ref {
					TypeRef::Tuple(_) => Node::Tuple(children),
					TypeRef::Union(_) => Node::Union(children),
					_ => Node::Intersection(children),
				}
			}
			TypeRef::Object(fields) => {
				let mut members = BTreeMap::new();
				for field in fields {
					let field_path = join_diagnostic_path(path, field.name());
					let node = self.json_node(field.type_ref(), &field_path, nodes, named)?;
					members.insert(
						field.name().to_owned(),
						SearchJsonField {
							node,
							optional: field.presence() == FieldPresence::Optional,
						},
					);
				}
				Node::Object(members)
			}
			TypeRef::Record(record) => Node::Record {
				key: self.derive_permitted_strings(&record.key, path)?,
				item: self.json_node(
					&record.value,
					&join_diagnostic_path(path, "*"),
					nodes,
					named,
				)?,
			},
			TypeRef::WideInteger { rust_type } => return Err(wide_integer_error(path, rust_type)),
			TypeRef::Undefined => {
				return Err(unsupported_error(path, "undefined has no URL spelling"));
			}
			TypeRef::Unknown => return Err(unsupported_error(path, "unknown has no URL spelling")),
			TypeRef::FormData => {
				return Err(unsupported_error(path, "FormData has no URL spelling"));
			}
			TypeRef::Blob => return Err(unsupported_error(path, "Blob has no URL spelling")),
			TypeRef::Raw(_) => {
				return Err(unsupported_error(
					path,
					"a raw TypeScript type has no URL spelling",
				));
			}
			TypeRef::Parameter(_) | TypeRef::Documented { .. } => {
				unreachable!("TypeGraph contains concrete undocumented expressions")
			}
		};
		Ok(index)
	}
}

fn is_scalar_type_ref(type_ref: &TypeRef) -> bool {
	matches!(
		type_ref,
		TypeRef::Bool
			| TypeRef::String
			| TypeRef::Number
			| TypeRef::Integer
			| TypeRef::StringLiteral(_)
	)
}

fn try_members_as_scalar(members: &[&TypeRef]) -> Option<SearchScalar> {
	match members {
		[TypeRef::Bool] => Some(SearchScalar::Boolean),
		[TypeRef::String] => Some(SearchScalar::String { values: None }),
		[TypeRef::Number | TypeRef::Integer] => Some(SearchScalar::Number),
		list if !list.is_empty()
			&& list
				.iter()
				.all(|member| matches!(member, TypeRef::StringLiteral(_))) =>
		{
			Some(SearchScalar::String {
				values: Some(
					list.iter()
						.map(|member| match member {
							TypeRef::StringLiteral(value) => value.clone(),
							_ => unreachable!(),
						})
						.collect(),
				),
			})
		}
		_ => None,
	}
}

fn join_diagnostic_path(parent: &str, child: &str) -> String {
	if parent.is_empty() {
		child.to_owned()
	} else {
		format!("{parent}.{child}")
	}
}

fn wide_integer_error(path: &str, rust_type: &str) -> SearchShapeError {
	unsupported_error(
		path,
		format!(
			"the Rust integer type {rust_type} has no URL spelling that JavaScript reads exactly. Use IntegerString<{rust_type}>, which is decimal text, or a 32-bit integer type (i32 or u32) when the range allows"
		),
	)
}

/// A query that does not spell a value of its search shape.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SearchParamsError {
	/// A required value was not entered.
	Missing {
		/// The top-level query key.
		path: String,
	},
	/// The values under a key do not spell its shape.
	Invalid {
		/// The top-level query key.
		path: String,
		/// What the key's values must spell.
		expected: &'static str,
	},
}

impl fmt::Display for SearchParamsError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Missing { path } => write!(f, "search parameter {path:?} is missing"),
			Self::Invalid { path, expected } => {
				write!(
					f,
					"search parameter {path:?} is invalid; expected {expected}"
				)
			}
		}
	}
}

impl Error for SearchParamsError {}

/// A parsed URL search query value ready for typed deserialization and wire
/// transmission.
#[derive(Clone, Debug)]
pub(crate) struct ParsedSearch {
	/// Parsed JSON value transmitted as `searchInput` on the wire.
	pub(crate) value: Value,
	/// Combined raw JSON object text preserving unparsed Form 3 JSON field
	/// payloads for strict `JsonObjectPositions` and duplicate-key validation.
	pub(crate) raw_json: Option<String>,
}

/// Decoded URL query entries indexed by exact top-level key in order of first
/// appearance.
pub struct QueryIndex<'a> {
	values: HashMap<&'a str, Vec<&'a str>>,
	keys: Vec<&'a str>,
}

impl<'a> QueryIndex<'a> {
	/// Indexes decoded query entries by exact key.
	pub fn new(entries: &'a [(String, String)]) -> Self {
		let mut values = HashMap::<&'a str, Vec<&'a str>>::new();
		let mut keys = Vec::new();
		for (key, value) in entries {
			if let Some(existing) = values.get_mut(key.as_str()) {
				existing.push(value.as_str());
			} else {
				keys.push(key.as_str());
				values.insert(key.as_str(), vec![value.as_str()]);
			}
		}
		Self { values, keys }
	}

	/// Parses the query into the JSON value described by `shape`.
	pub fn parse_search(&self, shape: &SearchShape) -> Result<Value, SearchParamsError> {
		self.parse_search_for_decode(shape)
			.map(|parsed| parsed.value)
	}

	/// Parses the query into a JSON value and, when `shape` declares any Form 3
	/// JSON field, preserves the original raw JSON field bytes inside a combined
	/// JSON object for strict deserialization.
	pub(crate) fn parse_search_for_decode(
		&self,
		shape: &SearchShape,
	) -> Result<ParsedSearch, SearchParamsError> {
		let collect_raw = shape.has_json_fields();
		let mut object = Map::new();
		let mut raw = collect_raw.then(|| String::from("{"));
		let mut first_raw = true;

		match shape {
			SearchShape::Object { fields } => {
				for (name, field) in fields {
					let entered = self.values_at(name);
					if entered.is_empty() {
						if field.optional {
							continue;
						}
						match &field.shape {
							SearchFieldShape::ScalarArray { .. }
							| SearchFieldShape::Json {
								value: SearchJsonKind::Array,
								..
							} => {
								let empty = Value::Array(Vec::new());
								if let Some(buf) = &mut raw {
									append_raw_entry(buf, &mut first_raw, name, &empty, None);
								}
								object.insert(name.clone(), empty);
								continue;
							}
							SearchFieldShape::Scalar(_)
							| SearchFieldShape::Json {
								value: SearchJsonKind::Object,
								..
							} => {
								return Err(SearchParamsError::Missing { path: name.clone() });
							}
						}
					}
					let (parsed, raw_override) = parse_field_value(&field.shape, name, entered)?;
					if let Some(buf) = &mut raw {
						append_raw_entry(buf, &mut first_raw, name, &parsed, raw_override);
					}
					object.insert(name.clone(), parsed);
				}
			}
			SearchShape::Record {
				key: permitted_keys,
				value,
			} => {
				for &key in &self.keys {
					if TRANSPORT_QUERY_KEYS.contains(&key) {
						return Err(SearchParamsError::Invalid {
							path: key.to_owned(),
							expected: "a non-reserved search parameter name",
						});
					}
					if !permitted_keys.allows(key) {
						return Err(SearchParamsError::Invalid {
							path: key.to_owned(),
							expected: "a declared enum variant",
						});
					}
					let entered = self.values_at(key);
					let (parsed, raw_override) = parse_field_value(value, key, entered)?;
					if let Some(buf) = &mut raw {
						append_raw_entry(buf, &mut first_raw, key, &parsed, raw_override);
					}
					object.insert(key.to_owned(), parsed);
				}
			}
		}

		if let Some(buf) = &mut raw {
			buf.push('}');
		}
		Ok(ParsedSearch {
			value: Value::Object(object),
			raw_json: raw,
		})
	}

	fn values_at(&self, key: &str) -> &[&'a str] {
		self.values.get(key).map_or(&[], Vec::as_slice)
	}
}

fn append_raw_entry(
	buf: &mut String,
	first: &mut bool,
	key: &str,
	value: &Value,
	raw_override: Option<&str>,
) {
	if !*first {
		buf.push(',');
	}
	*first = false;
	buf.push_str(&serde_json::to_string(key).expect("JSON key string serializes"));
	buf.push(':');
	match raw_override {
		Some(raw) => buf.push_str(raw),
		None => buf.push_str(&serde_json::to_string(value).expect("parsed JSON value serializes")),
	}
}

fn parse_field_value<'a>(
	shape: &SearchFieldShape,
	path: &str,
	entered: &[&'a str],
) -> Result<(Value, Option<&'a str>), SearchParamsError> {
	match shape {
		SearchFieldShape::Scalar(scalar) => {
			let [raw] = entered else {
				return Err(SearchParamsError::Invalid {
					path: path.to_owned(),
					expected: "a single value",
				});
			};
			Ok((parse_scalar(scalar, raw, path)?, None))
		}
		SearchFieldShape::ScalarArray { item } => {
			let mut parsed = Vec::with_capacity(entered.len());
			for &raw in entered {
				parsed.push(parse_scalar(item, raw, path)?);
			}
			Ok((Value::Array(parsed), None))
		}
		SearchFieldShape::Json {
			value: expected, ..
		} => {
			let [raw] = entered else {
				return Err(SearchParamsError::Invalid {
					path: path.to_owned(),
					expected: "a single value",
				});
			};
			let parsed: Value =
				serde_json::from_str(raw).map_err(|_| SearchParamsError::Invalid {
					path: path.to_owned(),
					expected: "valid JSON",
				})?;
			if !value_matches_field_shape(shape, false, &parsed) {
				return Err(SearchParamsError::Invalid {
					path: path.to_owned(),
					expected: match expected {
						SearchJsonKind::Object => "a JSON object",
						SearchJsonKind::Array => "a JSON array of objects, arrays, or null",
					},
				});
			}
			validate_json_value(&parsed, MAX_JSON_FIELD_DEPTH).map_err(|error| {
				SearchParamsError::Invalid {
					path: path.to_owned(),
					expected: match error {
						JsonValueError::TooDeep => "JSON within the search depth limit",
						JsonValueError::NonFinite => "JSON with finite numbers",
					},
				}
			})?;
			Ok((parsed, Some(raw)))
		}
	}
}

enum JsonValueError {
	TooDeep,
	NonFinite,
}

fn validate_json_value(value: &Value, remaining: usize) -> Result<(), JsonValueError> {
	match value {
		Value::Array(_) | Value::Object(_) if remaining == 0 => Err(JsonValueError::TooDeep),
		Value::Array(items) => items
			.iter()
			.try_for_each(|item| validate_json_value(item, remaining - 1)),
		Value::Object(fields) => fields
			.values()
			.try_for_each(|item| validate_json_value(item, remaining - 1)),
		// serde_json's arbitrary_precision feature can preserve numbers that
		// the browser would decode as infinity.
		Value::Number(number) if number.as_f64().is_none_or(|n| !n.is_finite()) => {
			Err(JsonValueError::NonFinite)
		}
		_ => Ok(()),
	}
}

fn parse_scalar(scalar: &SearchScalar, raw: &str, path: &str) -> Result<Value, SearchParamsError> {
	match scalar {
		SearchScalar::String { values } => {
			if let Some(allowed) = values
				&& !allowed.iter().any(|candidate| candidate == raw)
			{
				return Err(SearchParamsError::Invalid {
					path: path.to_owned(),
					expected: "a declared enum variant",
				});
			}
			Ok(Value::String(raw.to_owned()))
		}
		SearchScalar::Boolean => {
			if raw.eq_ignore_ascii_case("true") || raw == "1" || raw.eq_ignore_ascii_case("on") {
				Ok(Value::Bool(true))
			} else if raw.eq_ignore_ascii_case("false") || raw == "0" {
				Ok(Value::Bool(false))
			} else {
				Err(SearchParamsError::Invalid {
					path: path.to_owned(),
					expected: "true, false, 1, 0, or on",
				})
			}
		}
		SearchScalar::Number => parse_number(raw, path),
	}
}

/// Parses the decimal syntax `[+-]?(\d+(\.\d*)?|\.\d+)([eE][+-]?\d+)?`.
/// Integral results in `i64` range are represented as JSON integers, and `-0`
/// normalizes to `0`.
fn parse_number(raw: &str, path: &str) -> Result<Value, SearchParamsError> {
	let number = is_decimal_number(raw)
		.then(|| raw.parse::<f64>().ok())
		.flatten()
		.filter(|number| number.is_finite())
		.ok_or_else(|| SearchParamsError::Invalid {
			path: path.to_owned(),
			expected: "a finite decimal number",
		})?;
	// Serde needs integer tokens for integer fields. Outside JavaScript's safe
	// range an integer token can change the canonical spelling of an f64.
	const SAFE_INTEGER_LIMIT: f64 = (1_u64 << 53) as f64;
	Ok(
		if number.fract() == 0.0 && number.abs() < SAFE_INTEGER_LIMIT {
			Value::from(number as i64)
		} else {
			Value::from(number)
		},
	)
}

fn is_decimal_number(text: &str) -> bool {
	let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
	let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
	let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
		Some((mantissa, exponent)) => (mantissa, Some(exponent)),
		None => (unsigned, None),
	};
	let mantissa_is_valid = match mantissa.split_once('.') {
		Some((whole, fraction)) => {
			(digits(whole) && (fraction.is_empty() || digits(fraction)))
				|| (whole.is_empty() && digits(fraction))
		}
		None => digits(mantissa),
	};
	mantissa_is_valid
		&& exponent
			.is_none_or(|exponent| digits(exponent.strip_prefix(['+', '-']).unwrap_or(exponent)))
}

/// Reports whether `value` matches the top-level value-disjoint encoding form
/// declared by `shape` (and `optional` when `value` is `null`).
pub(crate) fn value_matches_field_shape(
	shape: &SearchFieldShape,
	optional: bool,
	value: &Value,
) -> bool {
	if value.is_null() {
		return optional;
	}
	match shape {
		SearchFieldShape::Scalar(scalar) => value_matches_scalar(scalar, value),
		SearchFieldShape::ScalarArray { item } => matches!(
			value,
			Value::Array(items) if items.iter().all(|element| value_matches_scalar(item, element))
		),
		SearchFieldShape::Json {
			value: SearchJsonKind::Object,
			..
		} => value.is_object(),
		SearchFieldShape::Json {
			value: SearchJsonKind::Array,
			..
		} => matches!(
			value,
			Value::Array(items) if items.iter().all(|element| !is_non_null_scalar(element))
		),
	}
}

fn value_matches_scalar(scalar: &SearchScalar, value: &Value) -> bool {
	match scalar {
		SearchScalar::String { .. } => value.is_string(),
		SearchScalar::Number => value.is_number(),
		SearchScalar::Boolean => value.is_boolean(),
	}
}

/// A search value that cannot be serialized under Rule 1.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SearchSerializeError {
	/// The root value is not a JSON object.
	RootNotObject,
	/// A JSON field exceeds the depth the server can deserialize.
	JsonTooDeep {
		/// The top-level key of the JSON field.
		key: String,
	},
	/// A number falls outside the browser's finite range.
	NonFiniteNumber {
		/// The top-level key containing the number.
		key: String,
	},
	/// A top-level array mixes non-null scalars with `null`, arrays, or objects.
	MixedTopLevelArray {
		/// The top-level key holding the mixed array.
		key: String,
	},
}

impl fmt::Display for SearchSerializeError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::RootNotObject => f.write_str("search input must be a JSON object"),
			Self::JsonTooDeep { key } => write!(
				f,
				"JSON nesting under search key {key:?} exceeds the search depth limit"
			),
			Self::NonFiniteNumber { key } => write!(
				f,
				"a number under search key {key:?} exceeds the browser's finite range"
			),
			Self::MixedTopLevelArray { key } => write!(
				f,
				"the top-level array under search key {key:?} mixes scalars with null, arrays, or objects"
			),
		}
	}
}

impl Error for SearchSerializeError {}

/// Serializes a top-level JSON object search value into canonical query pairs,
/// matching the TypeScript client's `serializeSearch`.
///
/// Top-level keys are emitted in UTF-16 code unit order. `null` and empty
/// top-level arrays are omitted. Scalars emit one plain pair, all-scalar arrays
/// emit repeated plain pairs, and objects and non-scalar arrays emit one pair
/// containing compact canonical JSON with object keys sorted in UTF-16 order.
pub fn serialize_search_params(
	value: &Value,
) -> Result<Vec<(String, String)>, SearchSerializeError> {
	let Value::Object(fields) = value else {
		return Err(SearchSerializeError::RootNotObject);
	};
	let mut sorted: Vec<(&String, &Value)> = fields.iter().collect();
	sorted.sort_by(|(left, _), (right, _)| left.encode_utf16().cmp(right.encode_utf16()));

	let mut entries = Vec::new();
	for (key, child) in sorted {
		validate_json_value(child, MAX_JSON_FIELD_DEPTH).map_err(|error| match error {
			JsonValueError::TooDeep => SearchSerializeError::JsonTooDeep { key: key.clone() },
			JsonValueError::NonFinite => SearchSerializeError::NonFiniteNumber { key: key.clone() },
		})?;
		match child {
			Value::Null => {}
			Value::Bool(boolean) => entries.push((key.clone(), boolean.to_string())),
			Value::Number(number) => entries.push((key.clone(), format_number(number))),
			Value::String(text) => entries.push((key.clone(), text.clone())),
			Value::Object(_) => {
				let mut json = String::new();
				write_canonical_json(child, &mut json);
				entries.push((key.clone(), json));
			}
			Value::Array(items) if items.is_empty() => {}
			Value::Array(items) => {
				let has_scalar = items.iter().any(is_non_null_scalar);
				let has_non_scalar = items.iter().any(|item| !is_non_null_scalar(item));
				if has_scalar && has_non_scalar {
					return Err(SearchSerializeError::MixedTopLevelArray { key: key.clone() });
				}
				if has_scalar {
					for item in items {
						entries.push((key.clone(), format_scalar(item)));
					}
				} else {
					let mut json = String::new();
					write_canonical_json(child, &mut json);
					entries.push((key.clone(), json));
				}
			}
		}
	}
	Ok(entries)
}

fn is_non_null_scalar(value: &Value) -> bool {
	matches!(value, Value::Bool(_) | Value::Number(_) | Value::String(_))
}

fn format_scalar(value: &Value) -> String {
	match value {
		Value::Bool(boolean) => boolean.to_string(),
		Value::Number(number) => format_number(number),
		Value::String(text) => text.clone(),
		Value::Null | Value::Array(_) | Value::Object(_) => {
			unreachable!("format_scalar only accepts non-null scalars")
		}
	}
}

fn write_canonical_json(value: &Value, out: &mut String) {
	match value {
		Value::Null => out.push_str("null"),
		Value::Bool(true) => out.push_str("true"),
		Value::Bool(false) => out.push_str("false"),
		Value::Number(number) => out.push_str(&format_number(number)),
		Value::String(text) => {
			out.push_str(&serde_json::to_string(text).expect("JSON string serializes"));
		}
		Value::Array(items) => {
			out.push('[');
			for (index, item) in items.iter().enumerate() {
				if index > 0 {
					out.push(',');
				}
				write_canonical_json(item, out);
			}
			out.push(']');
		}
		Value::Object(fields) => {
			let mut sorted: Vec<(&String, &Value)> = fields.iter().collect();
			sorted.sort_by(|(left, _), (right, _)| left.encode_utf16().cmp(right.encode_utf16()));
			out.push('{');
			for (index, (key, child)) in sorted.into_iter().enumerate() {
				if index > 0 {
					out.push(',');
				}
				out.push_str(&serde_json::to_string(key).expect("JSON key string serializes"));
				out.push(':');
				write_canonical_json(child, out);
			}
			out.push('}');
		}
	}
}

/// Spells a number as JavaScript's `String(number)` does.
fn format_number(number: &Number) -> String {
	let Some(float) = number.as_f64().filter(|_| number.is_f64()) else {
		return number.to_string();
	};
	if float == 0.0 {
		return "0".to_owned();
	}
	let magnitude = float.abs();
	let shortest = format!("{magnitude:e}");
	let (shortest_digits, _) = split_scientific(&shortest);
	// JavaScript uses the fewest digits that read back as the same number and,
	// of those, the spelling nearest to it, breaking a tie toward an even last
	// digit. Rust's shortest spelling breaks such a tie upward, and its
	// fixed-precision spelling rounds the exact value half to even.
	let nearest = format!("{magnitude:.*e}", shortest_digits.len() - 1);
	let (digits, exponent) = if nearest.parse() == Ok(magnitude) {
		split_scientific(&nearest)
	} else {
		split_scientific(&shortest)
	};
	let sign = if float < 0.0 { "-" } else { "" };
	let digit_count = digits.len() as i32;
	let point = exponent + 1;
	if (digit_count..=21).contains(&point) {
		let zeros = "0".repeat((point - digit_count) as usize);
		format!("{sign}{digits}{zeros}")
	} else if (1..=21).contains(&point) {
		let (whole, fraction) = digits.split_at(point as usize);
		format!("{sign}{whole}.{fraction}")
	} else if (-5..=0).contains(&point) {
		let zeros = "0".repeat(-point as usize);
		format!("{sign}0.{zeros}{digits}")
	} else {
		let (first, rest) = digits.split_at(1);
		let separator = if rest.is_empty() { "" } else { "." };
		format!("{sign}{first}{separator}{rest}e{exponent:+}")
	}
}

fn split_scientific(text: &str) -> (String, i32) {
	let (mantissa, exponent) = text
		.split_once('e')
		.expect("scientific notation has an exponent");
	let exponent = exponent
		.parse()
		.expect("scientific notation has an integer exponent");
	(mantissa.replace('.', ""), exponent)
}
