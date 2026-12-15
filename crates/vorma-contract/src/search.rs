//! Wire contract for Vorma URL search parameter shapes and chain-wide key collision detection.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::contract::TRANSPORT_QUERY_KEYS;

fn is_false(value: &bool) -> bool {
	!*value
}

/// Top-level URL search parameter shape for a server view loader, client-only search
/// declaration, or `GET` API endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum SearchShape {
	/// A struct with named top-level fields, each owning one query key.
	Object {
		/// Named top-level fields keyed by query parameter name.
		fields: BTreeMap<String, SearchField>,
	},
	/// A map whose entries are stored directly as top-level query parameters.
	Record {
		/// Permitted top-level query keys.
		key: PermittedStrings,
		/// Value shape for each query entry.
		value: SearchFieldShape,
	},
}

impl SearchShape {
	/// Reports whether this shape is an empty struct that owns zero query keys.
	pub fn is_empty_object(&self) -> bool {
		matches!(self, Self::Object { fields } if fields.is_empty())
	}

	/// Reports whether this shape owns at least one query key (any non-empty
	/// object or any root map/record).
	pub fn is_active(&self) -> bool {
		!self.is_empty_object()
	}

	/// Reports whether decoding this shape parses any Form 3 JSON query field.
	pub fn has_json_fields(&self) -> bool {
		match self {
			Self::Object { fields } => fields
				.values()
				.any(|field| matches!(field.shape, SearchFieldShape::Json { .. })),
			Self::Record { value, .. } => matches!(value, SearchFieldShape::Json { .. }),
		}
	}

	/// Reports whether this shape owns the top-level query key `key`.
	pub fn owns_query_key(&self, key: &str) -> bool {
		match self {
			Self::Object { fields } => fields.contains_key(key),
			Self::Record { key: permitted, .. } => {
				!TRANSPORT_QUERY_KEYS.contains(&key) && permitted.allows(key)
			}
		}
	}
}

/// One top-level field of a [`SearchShape::Object`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchField {
	/// Encoding form and value type of the field.
	#[serde(flatten)]
	pub shape: SearchFieldShape,
	/// True when the field may be omitted from the URL query.
	#[serde(default, skip_serializing_if = "is_false")]
	pub optional: bool,
}

/// Encoding form for one top-level query key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum SearchFieldShape {
	/// Form 1: one plain query parameter carrying a scalar value.
	Scalar(SearchScalar),
	/// Form 2: repeated plain query parameters carrying non-nullable scalar items.
	ScalarArray {
		/// Scalar type of each repeated query parameter value.
		item: SearchScalar,
	},
	/// Form 3: one query parameter carrying compact canonical JSON.
	Json {
		/// Required outer JSON value kind.
		value: SearchJsonKind,
		/// Nested types for browser validation. Node zero describes the entire field.
		schema: Vec<SearchJsonNode>,
	},
}

/// A node in a JSON field's type graph. Indices refer to nodes in the same
/// field so recursive and shared types need only one definition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "kebab-case")]
pub enum SearchJsonNode {
	/// A JSON string.
	String,
	/// A specific string, including an enum tag.
	Literal(String),
	/// A finite number.
	Number,
	/// A boolean.
	Boolean,
	/// A null value.
	Null,
	/// A nullable value.
	Nullable(usize),
	/// A homogeneous array.
	Array(usize),
	/// A fixed sequence of values.
	Tuple(Vec<usize>),
	/// At least one member must match.
	Union(Vec<usize>),
	/// Every member must match.
	Intersection(Vec<usize>),
	/// A struct with named fields.
	Object(BTreeMap<String, SearchJsonField>),
	/// A map with string keys.
	Record {
		/// Allowed keys.
		key: PermittedStrings,
		/// Type of each value.
		item: usize,
	},
}

/// A field of a nested JSON object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchJsonField {
	/// Index of the field's type.
	pub node: usize,
	/// Whether the property may be absent.
	#[serde(default, skip_serializing_if = "is_false")]
	pub optional: bool,
}

/// Scalar type of a Form 1 value or a Form 2 repeated array item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum SearchScalar {
	/// UTF-8 string, optionally restricted to a finite set of string literals.
	String {
		/// Permitted literal values when restricted to a unit string enum.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		values: Option<Vec<String>>,
	},
	/// Finite JSON number.
	Number,
	/// Boolean accepting `true`, `false`, `1`, `0`, and `on` (ASCII case-insensitive).
	Boolean,
}

/// Required outer JSON value kind for a Form 3 query parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SearchJsonKind {
	/// JSON object (`{...}`).
	Object,
	/// JSON array (`[...]`) of non-scalar elements.
	Array,
}

/// Permitted string keys for a [`SearchShape::Record`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "PermittedStringsWire", into = "PermittedStringsWire")]
pub enum PermittedStrings {
	/// Any UTF-8 string.
	Any,
	/// Only the listed literal strings.
	OneOf(Vec<String>),
}

impl PermittedStrings {
	/// Reports whether `candidate` is permitted.
	pub fn allows(&self, candidate: &str) -> bool {
		match self {
			Self::Any => true,
			Self::OneOf(values) => values.iter().any(|allowed| allowed == candidate),
		}
	}

	/// Returns the explicit list of permitted literal strings, if restricted.
	pub fn values(&self) -> Option<&[String]> {
		match self {
			Self::Any => None,
			Self::OneOf(values) => Some(values),
		}
	}
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum PermittedStringsWire {
	String {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		values: Option<Vec<String>>,
	},
}

impl From<PermittedStrings> for PermittedStringsWire {
	fn from(permitted: PermittedStrings) -> Self {
		match permitted {
			PermittedStrings::Any => Self::String { values: None },
			PermittedStrings::OneOf(values) => Self::String {
				values: Some(values),
			},
		}
	}
}

impl TryFrom<PermittedStringsWire> for PermittedStrings {
	type Error = &'static str;

	fn try_from(wire: PermittedStringsWire) -> Result<Self, Self::Error> {
		match wire {
			PermittedStringsWire::String { values: None } => Ok(Self::Any),
			PermittedStringsWire::String {
				values: Some(values),
			} => {
				if values.is_empty() {
					return Err("permitted string enum values cannot be empty");
				}
				Ok(Self::OneOf(values))
			}
		}
	}
}

/// Whether a search owner on a route chain belongs to a server loader or a
/// client-only search declaration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SearchOwnerKind {
	/// Server view loader search input.
	Server,
	/// Client-only search input (`client_only_search`).
	ClientOnly,
}

/// One search owner participating in a route chain.
#[derive(Clone, Copy, Debug)]
pub struct ChainSearchOwner<'a> {
	/// Route pattern of the view declaring this search input.
	pub pattern: &'a str,
	/// Optional source location diagnostic string.
	pub location: Option<&'a str>,
	/// Whether this owner is a server loader or a client-only search declaration.
	pub kind: SearchOwnerKind,
	/// Derived top-level search shape.
	pub shape: &'a SearchShape,
}

/// A top-level search key collision between two owners on the same route chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChainSearchCollision {
	/// A root map/record search owner shares a page with another active search owner.
	RecordWithOtherOwner {
		/// Route pattern of the view whose search input is a map/record.
		record_pattern: String,
		/// Optional source location of the record owner.
		record_location: Option<String>,
		/// Kind of the record owner.
		record_kind: SearchOwnerKind,
		/// Route pattern of the other active search owner on the chain.
		other_pattern: String,
		/// Kind of the other owner.
		other_kind: SearchOwnerKind,
		/// Route pattern of the page where both owners apply.
		page_pattern: String,
	},
	/// Two object search owners declare the same top-level query key on one route chain.
	DuplicateField {
		/// Shared top-level query parameter name.
		field: String,
		/// Earlier owner on the route chain.
		first_pattern: String,
		/// Kind of the earlier owner.
		first_kind: SearchOwnerKind,
		/// Later owner on the route chain (or client-only owner when on the same view as server).
		second_pattern: String,
		/// Optional source location of the later owner.
		second_location: Option<String>,
		/// Kind of the later owner.
		second_kind: SearchOwnerKind,
		/// Route pattern of the page where both owners apply.
		page_pattern: String,
	},
}

impl fmt::Display for ChainSearchCollision {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::RecordWithOtherOwner {
				record_pattern,
				record_location,
				other_pattern,
				other_kind,
				page_pattern,
				..
			} => {
				let prefix = record_location
					.as_deref()
					.map_or_else(String::new, |location| format!("{location} "));
				match other_kind {
					SearchOwnerKind::Server => write!(
						f,
						"{prefix}views {record_pattern:?}: its search input is a map, which reads every key of a query, and the server view loader {other_pattern:?} reads search input for the same page {page_pattern:?}; make the map a named field of a struct, so that each loader reads only its own keys"
					),
					SearchOwnerKind::ClientOnly => write!(
						f,
						"view {other_pattern:?}: its client-only search input collides with the server search input of server view loader {record_pattern:?} on page {page_pattern:?}; the server search input is a map, which reads every key of a query; make the map a named field of a struct"
					),
				}
			}
			Self::DuplicateField {
				field,
				first_pattern,
				first_kind,
				second_pattern,
				second_location,
				second_kind,
				page_pattern,
			} => match (first_kind, second_kind) {
				(SearchOwnerKind::Server, SearchOwnerKind::Server) => {
					let prefix = second_location
						.as_deref()
						.map_or_else(String::new, |location| format!("{location} "));
					write!(
						f,
						"{prefix}views {second_pattern:?}: search field {field:?} collides with the server search input of server view loader {first_pattern:?} on page {page_pattern:?}; rename one of the fields so every search owner on a route chain owns distinct top-level keys"
					)
				}
				(SearchOwnerKind::Server, SearchOwnerKind::ClientOnly) => write!(
					f,
					"view {second_pattern:?}: client-only search field {field:?} collides with the server search input of server view loader {first_pattern:?} on page {page_pattern:?}"
				),
				(SearchOwnerKind::ClientOnly, SearchOwnerKind::Server) => write!(
					f,
					"view {first_pattern:?}: client-only search field {field:?} collides with the server search input of server view loader {second_pattern:?} on page {page_pattern:?}"
				),
				(SearchOwnerKind::ClientOnly, SearchOwnerKind::ClientOnly) => write!(
					f,
					"view {second_pattern:?}: client-only search field {field:?} collides with the client-only search input of view {first_pattern:?} on page {page_pattern:?}"
				),
			},
		}
	}
}

/// Checks every route chain for top-level search key collisions across all
/// server view loaders and client-only search declarations.
///
/// Each entry in `chains` is `(page_pattern, owners_in_chain_order)`. Every
/// collision pair is reported at most once (at the first page chain where it
/// occurs).
pub fn find_chain_search_collisions<'a>(
	chains: impl IntoIterator<Item = (&'a str, Vec<ChainSearchOwner<'a>>)>,
) -> Vec<ChainSearchCollision> {
	let mut collisions = Vec::new();
	let mut reported_records: HashSet<(SearchOwnerKind, String, SearchOwnerKind, String)> =
		HashSet::new();
	let mut reported_fields: HashSet<(SearchOwnerKind, String, SearchOwnerKind, String, String)> =
		HashSet::new();

	for (page_pattern, owners) in chains {
		let active: Vec<ChainSearchOwner<'a>> = owners
			.into_iter()
			.filter(|owner| owner.shape.is_active())
			.collect();
		for (index, left) in active.iter().enumerate() {
			for right in &active[index + 1..] {
				match (left.shape, right.shape) {
					(SearchShape::Record { .. }, _) => {
						let key = (
							left.kind,
							left.pattern.to_owned(),
							right.kind,
							right.pattern.to_owned(),
						);
						if reported_records.insert(key) {
							collisions.push(ChainSearchCollision::RecordWithOtherOwner {
								record_pattern: left.pattern.to_owned(),
								record_location: left.location.map(str::to_owned),
								record_kind: left.kind,
								other_pattern: right.pattern.to_owned(),
								other_kind: right.kind,
								page_pattern: page_pattern.to_owned(),
							});
						}
					}
					(_, SearchShape::Record { .. }) => {
						let key = (
							right.kind,
							right.pattern.to_owned(),
							left.kind,
							left.pattern.to_owned(),
						);
						if reported_records.insert(key) {
							collisions.push(ChainSearchCollision::RecordWithOtherOwner {
								record_pattern: right.pattern.to_owned(),
								record_location: right.location.map(str::to_owned),
								record_kind: right.kind,
								other_pattern: left.pattern.to_owned(),
								other_kind: left.kind,
								page_pattern: page_pattern.to_owned(),
							});
						}
					}
					(
						SearchShape::Object {
							fields: left_fields,
						},
						SearchShape::Object {
							fields: right_fields,
						},
					) => {
						for field in left_fields.keys() {
							if !right_fields.contains_key(field) {
								continue;
							}
							let key = (
								left.kind,
								left.pattern.to_owned(),
								right.kind,
								right.pattern.to_owned(),
								field.clone(),
							);
							if reported_fields.insert(key) {
								collisions.push(ChainSearchCollision::DuplicateField {
									field: field.clone(),
									first_pattern: left.pattern.to_owned(),
									first_kind: left.kind,
									second_pattern: right.pattern.to_owned(),
									second_location: right.location.map(str::to_owned),
									second_kind: right.kind,
									page_pattern: page_pattern.to_owned(),
								});
							}
						}
					}
				}
			}
		}
	}

	collisions
}
