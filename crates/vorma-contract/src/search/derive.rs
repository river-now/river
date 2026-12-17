//! Derive the URL representation from a concrete graph of declared types.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::fmt;

use super::{
	PermittedStrings, SearchField, SearchFieldShape, SearchJsonField, SearchJsonKind,
	SearchJsonNode, SearchScalar, SearchShape,
};
use crate::contract::{MAX_RECURSIVE_TYPE_WORK, TRANSPORT_QUERY_KEYS};
use primitives_rs::tsgen::{
	self as tsgen, FieldDef, FieldPresence, TsGen, TypeDef, TypePhase, TypeRef, TypeRegistry,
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
	shape_from_graph(&graph)
}

pub(crate) fn shape_from_graph(graph: &tsgen::TypeGraph) -> Result<SearchShape, SearchShapeError> {
	ShapeDerivation {
		defs: &graph.type_defs,
		visiting: HashSet::new(),
		empty_intersections: HashSet::new(),
		classifications: HashMap::new(),
		remaining: MAX_RECURSIVE_TYPE_WORK,
	}
	.derive_root(&graph.root)
}

/// Derives the search shape of a client-only search struct from its `TsGen`
/// description of the deserialized form.
///
/// The root must be a non-empty struct with every top-level field optional
/// (`#[serde(default)]`) and non-empty field names.
pub fn derive_client_only_search_shape<T: TsGen>() -> Result<SearchShape, SearchShapeError> {
	validate_client_only_search(derive_search_shape::<T>()?)
}

pub(crate) fn validate_client_only_search(
	shape: SearchShape,
) -> Result<SearchShape, SearchShapeError> {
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

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum RequiredShape {
	Object,
	NonScalar,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum UnionPosition {
	TopLevel,
	Nullable,
	ArrayItem,
}

impl UnionPosition {
	fn nullable(self, path: &str) -> Result<Self, SearchShapeError> {
		match self {
			Self::TopLevel => Ok(Self::Nullable),
			Self::ArrayItem => Ok(Self::ArrayItem),
			Self::Nullable => Err(unsupported_error(
				path,
				"Option<Option<T>> cannot be a top-level search field because URL queries omit absent values and cannot distinguish None from Some(None); use Option<T> or wrap this field inside a nested struct",
			)),
		}
	}
}

enum Classification {
	Checking,
	Checked(bool),
}

struct ShapeDerivation<'a> {
	defs: &'a [TypeDef],
	visiting: HashSet<&'a str>,
	// A second non-empty occurrence must still report its duplicate fields.
	empty_intersections: HashSet<&'a str>,
	classifications: HashMap<(&'a str, RequiredShape), Classification>,
	remaining: usize,
}

impl<'a> ShapeDerivation<'a> {
	fn lookup_named(
		&self,
		key: &str,
		name: &str,
		path: &str,
	) -> Result<&'a TypeRef, SearchShapeError> {
		self.defs
			.binary_search_by(|def| def.key().cmp(key))
			.ok()
			.map(|index| self.defs[index].type_ref())
			.ok_or_else(|| {
				unsupported_error(path, format!("the type {name} has no collected definition"))
			})
	}

	// Count visits across fields as well as within each field. A shared
	// definition may need its own output at multiple query keys.
	fn charge(&mut self, path: &str, work: usize) -> Result<(), SearchShapeError> {
		self.remaining = self.remaining.checked_sub(work).ok_or_else(|| {
			unsupported_error(path, "search shape exceeds the derivation work limit")
		})?;
		Ok(())
	}

	fn derive_root(&mut self, type_ref: &'a TypeRef) -> Result<SearchShape, SearchShapeError> {
		match type_ref {
			TypeRef::Named { key, name, .. } => {
				if !self.visiting.insert(key.as_str()) {
					return Err(unsupported_error(
						"",
						"recursive types cannot be the root search input",
					));
				}
				let inner = self.lookup_named(key, name, "")?;
				let result = self.derive_root(inner);
				self.visiting.remove(key.as_str());
				result
			}
			TypeRef::Object(fields) => {
				let mut out = BTreeMap::new();
				self.collect_root_object_fields(fields, &mut out)?;
				Ok(SearchShape::Object { fields: out })
			}
			TypeRef::Intersection(_) => {
				let mut out = BTreeMap::new();
				self.collect_flattened_root_member(type_ref, &mut out)?;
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
		self.charge("", 1)?;
		match member {
			TypeRef::Named { key, name, .. } => {
				if self.empty_intersections.contains(key.as_str()) {
					return Ok(());
				}
				if !self.visiting.insert(key.as_str()) {
					return Err(unsupported_error(
						"",
						"recursive types cannot be flattened into the root search input",
					));
				}
				let inner = self.lookup_named(key, name, "")?;
				let before = out.len();
				self.collect_flattened_root_member(inner, out)?;
				self.visiting.remove(key.as_str());
				if out.len() == before {
					self.empty_intersections.insert(key);
				}
				Ok(())
			}
			TypeRef::Object(fields) => self.collect_root_object_fields(fields, out),
			TypeRef::Intersection(members) => {
				if members.is_empty() {
					return Err(unsupported_error(
						"",
						"a flattened type must have at least one member",
					));
				}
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
		self.flatten_union(
			type_ref,
			path,
			&mut members,
			&mut is_nullable,
			UnionPosition::TopLevel,
		)?;
		if is_nullable {
			return Err(unsupported_error(
				path,
				"a root map cannot hold nullable values because URL queries omit null entries and cannot distinguish an absent key from a null value; wrap the map in a named struct field",
			));
		}
		let shape = self.classify_top_level_members(type_ref, &members, false, path)?;
		if let [TypeRef::FixedArray { length, .. }] = members.as_slice()
			&& *length > 0
		{
			return Ok(shape);
		}
		match shape {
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
		self.flatten_union(
			type_ref,
			path,
			&mut members,
			&mut is_nullable,
			UnionPosition::TopLevel,
		)?;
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

	// Visit each named definition once per nullability context. In particular,
	// reaching a definition outside Option does not validate it inside Option.
	fn flatten_union(
		&mut self,
		type_ref: &'a TypeRef,
		path: &str,
		out: &mut Vec<&'a TypeRef>,
		saw_null: &mut bool,
		position: UnionPosition,
	) -> Result<(), SearchShapeError> {
		enum Step<'a> {
			Visit(&'a TypeRef, UnionPosition),
			Finish(&'a str, UnionPosition),
		}
		let mut completed = HashSet::new();
		let mut emitted = HashSet::new();
		let mut pending = vec![Step::Visit(type_ref, position)];
		while let Some(step) = pending.pop() {
			let (item, position) = match step {
				Step::Finish(key, position) => {
					self.visiting.remove(key);
					completed.insert((key, position));
					continue;
				}
				Step::Visit(item, position) => (item, position),
			};
			self.charge(path, 1)?;
			match item {
				TypeRef::Named { key, name, .. } => {
					if completed.contains(&(key.as_str(), position)) {
						continue;
					}
					if !self.visiting.insert(key) {
						return Err(unsupported_error(
							path,
							"recursive type aliases cannot be top-level search fields or array items",
						));
					}
					pending.push(Step::Finish(key, position));
					pending.push(Step::Visit(self.lookup_named(key, name, path)?, position));
				}
				TypeRef::Nullable(inner) => {
					*saw_null = true;
					pending.push(Step::Visit(inner, position.nullable(path)?));
				}
				TypeRef::Union(members) => {
					if members.is_empty() {
						return Err(unsupported_error(
							path,
							"a union with no variants has no URL spelling",
						));
					}
					let position = if members.iter().any(|member| matches!(member, TypeRef::Null)) {
						*saw_null = true;
						position.nullable(path)?
					} else {
						position
					};
					pending.extend(
						members
							.iter()
							.rev()
							.filter(|member| !matches!(member, TypeRef::Null))
							.map(|member| Step::Visit(member, position)),
					);
				}
				TypeRef::Null if position == UnionPosition::ArrayItem => *saw_null = true,
				other => {
					if !emitted.insert(std::ptr::from_ref(other)) {
						continue;
					}
					if let TypeRef::StringLiteral(text) = other {
						self.charge(path, text.len())?;
					}
					out.push(other);
				}
			}
		}
		Ok(())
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
				.all(|member| self.matches_shape(member, RequiredShape::Object))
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
				if !self.matches_shape(only, RequiredShape::Object) {
					return Err(unsupported_error(
						path,
						"a flattened field must be a struct that is not optional",
					));
				}
				self.json_shape(original, SearchJsonKind::Object, path)
			}
			TypeRef::Array(item) | TypeRef::FixedArray { item, .. } => {
				let length = match *only {
					TypeRef::FixedArray { length, .. } => Some(*length),
					_ => None,
				};
				if is_nullable && length.is_none_or(|n| n == 0) {
					return Err(unsupported_error(
						path,
						"Option<Vec<T>> cannot be a top-level search field because URL queries omit empty arrays and cannot distinguish None from Some([]); use Vec<T> or wrap this field inside a nested struct",
					));
				}
				self.derive_top_level_array_item(original, item, length, path)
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
			| TypeRef::Integer(_)
			| TypeRef::IntegerString(_)
			| TypeRef::Float32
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
		length: Option<usize>,
		path: &str,
	) -> Result<SearchFieldShape, SearchShapeError> {
		let mut members = Vec::new();
		let mut item_nullable = false;
		self.flatten_union(
			item,
			path,
			&mut members,
			&mut item_nullable,
			UnionPosition::ArrayItem,
		)?;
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
				return Ok(SearchFieldShape::ScalarArray {
					item: scalar,
					length,
				});
			}
			return Err(unsupported_error(
				path,
				"Vec<Enum> mixing scalar or string variants with object or array variants cannot be a top-level search field because scalar-only arrays collide with repeated-key scalar arrays; use #[serde(tag = \"...\")] or #[serde(tag = \"...\", content = \"...\")] on the enum, or wrap this field inside a nested struct",
			));
		}

		// Every non-null element is guaranteed non-scalar (object, array, or tuple).
		for member in &members {
			if !self.matches_shape(member, RequiredShape::NonScalar) {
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
		self.flatten_union(
			type_ref,
			path,
			&mut members,
			&mut is_nullable,
			UnionPosition::TopLevel,
		)?;
		if is_nullable {
			return Err(unsupported_error(
				path,
				"map keys must be strings or string enums",
			));
		}
		match try_members_as_scalar(&members) {
			Some(SearchScalar::String { values }) => {
				Ok(values.map_or(PermittedStrings::Any, PermittedStrings::OneOf))
			}
			_ => Err(unsupported_error(
				path,
				"map keys must be strings or string enums",
			)),
		}
	}

	fn matches_shape(&mut self, type_ref: &'a TypeRef, required: RequiredShape) -> bool {
		match type_ref {
			TypeRef::Object(_) | TypeRef::Record(_) => true,
			TypeRef::Array(_) | TypeRef::FixedArray { .. } | TypeRef::Tuple(_) => {
				required == RequiredShape::NonScalar
			}
			TypeRef::Intersection(members) => {
				!members.is_empty()
					&& members
						.iter()
						.all(|m| self.matches_shape(m, RequiredShape::Object))
			}
			TypeRef::Union(members) => {
				!members.is_empty()
					&& members.iter().all(|m| {
						(required == RequiredShape::NonScalar && matches!(m, TypeRef::Null))
							|| self.matches_shape(m, required)
					})
			}
			TypeRef::Nullable(inner) => {
				required == RequiredShape::NonScalar && self.matches_shape(inner, required)
			}
			TypeRef::Named { key, name, .. } => {
				let state = (key.as_str(), required);
				if let Some(known) = self.classifications.get(&state) {
					return matches!(known, Classification::Checked(true));
				}
				self.classifications.insert(state, Classification::Checking);
				let result = self
					.lookup_named(key, name, "")
					.is_ok_and(|inner| self.matches_shape(inner, required));
				self.classifications
					.insert(state, Classification::Checked(result));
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
		super::check_json_schema(&schema).map_err(|reason| unsupported_error(path, reason))?;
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
		self.charge(path, 1)?;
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
			TypeRef::Number => Node::Number,
			TypeRef::Float32 => Node::Float32,
			TypeRef::Integer(domain) => Node::Integer(*domain),
			TypeRef::IntegerString(domain) => Node::IntegerString(*domain),
			TypeRef::FixedArray { length, item } => Node::FixedArray {
				item: self.json_node(item, path, nodes, named)?,
				length: *length,
			},
			TypeRef::StringLiteral(value) => {
				self.charge(path, value.len())?;
				Node::Literal(value.clone())
			}
			TypeRef::Null => Node::Null,
			TypeRef::Nullable(inner) => Node::Nullable(self.json_node(inner, path, nodes, named)?),
			TypeRef::Array(inner) => Node::Array(self.json_node(inner, path, nodes, named)?),
			TypeRef::Tuple(items) | TypeRef::Union(items) | TypeRef::Intersection(items) => {
				if matches!(type_ref, TypeRef::Intersection(_)) && items.is_empty() {
					return Err(unsupported_error(
						path,
						"a flattened type must have at least one member",
					));
				}
				if matches!(type_ref, TypeRef::Union(_)) && items.is_empty() {
					return Err(unsupported_error(
						path,
						"a union with no variants has no URL spelling",
					));
				}
				let mut children = Vec::with_capacity(items.len());
				for item in items {
					if matches!(type_ref, TypeRef::Intersection(_))
						&& !self.matches_shape(item, RequiredShape::Object)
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
					self.charge(path, field.name().len() + path.len())?;
					let field_path = join_diagnostic_path(path, field.name());
					if members.contains_key(field.name()) {
						return Err(unsupported_error(
							&field_path,
							"the field appears more than once",
						));
					}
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
			| TypeRef::Integer(_)
			| TypeRef::IntegerString(_)
			| TypeRef::Float32
			| TypeRef::StringLiteral(_)
	)
}

fn try_members_as_scalar(members: &[&TypeRef]) -> Option<SearchScalar> {
	match members {
		[TypeRef::Bool] => Some(SearchScalar::Boolean),
		[TypeRef::String] => Some(SearchScalar::String { values: None }),
		[TypeRef::Number] => Some(SearchScalar::Number),
		[TypeRef::Integer(domain)] => Some(SearchScalar::Integer(*domain)),
		[TypeRef::IntegerString(domain)] => Some(SearchScalar::IntegerString(*domain)),
		[TypeRef::Float32] => Some(SearchScalar::Float32),
		list if !list.is_empty()
			&& list
				.iter()
				.all(|member| matches!(member, TypeRef::StringLiteral(_))) =>
		{
			Some(SearchScalar::String {
				values: Some(
					list.iter()
						.map(|member| match member {
							TypeRef::StringLiteral(value) => value,
							_ => unreachable!(),
						})
						.collect::<BTreeSet<_>>()
						.into_iter()
						.cloned()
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
