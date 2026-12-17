//! TypeScript declaration rendering.
//!
//! [`render_local_type_def`] renders one [`TypeDef`] as a module-local
//! TypeScript type declaration, preceded by a JSDoc comment when the
//! definition has documentation text. [`render_type_ref`] renders one
//! [`TypeRef`] as a TypeScript type expression. An object type renders with
//! one property per line, indented with one tab per nesting level, and a
//! documented property is preceded by its JSDoc comment.

use crate::contract::{TSGEN_ARRAY_TYPE_NAME, TSGEN_GLOBAL_THIS, TSGEN_RECORD_TYPE_NAME};
pub use crate::contract::{
	TSGEN_BLOB_TYPE_NAME as BLOB_TYPE_NAME, TSGEN_FORM_DATA_TYPE_NAME as FORM_DATA_TYPE_NAME,
};
use crate::tsgen::declarations::{
	FieldPresence, ObjectField as FieldDef, RawTypeScriptPart as RawTsPart,
	TypeDeclaration as TypeDef, TypeExpression as TypeRef,
};

/// Error from rendering TypeScript declarations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TsContractError {
	/// Empty, noncanonical or unsafe integral bounds.
	InvalidIntegerDomain,
	/// The declared length cannot be represented by a JavaScript array.
	InvalidArrayLength,
	/// A declaration or type parameter has an invalid name.
	///
	/// Type names must be TypeScript identifiers. They cannot use reserved
	/// words, the global namespace `globalThis`, or the platform types `Array`,
	/// `Record`, `Blob`, and `FormData`.
	InvalidTypeName {
		/// Rejected type name.
		name: String,
	},
	/// A named type reference violates the same identifier rules as a
	/// declaration or type parameter (see [`Self::InvalidTypeName`]).
	InvalidTypeReferenceName {
		/// Rejected type reference name.
		name: String,
	},
	/// An object contains two fields with the same property name.
	DuplicatePropertyName {
		/// The repeated property name.
		name: String,
	},
	/// A Rust integer domain cannot be rendered losslessly as a JS number.
	IntegerRangeExceedsJsPrecision {
		/// Rejected Rust integer primitive.
		rust_type: String,
		/// The path of property names, joined with `.`, from the rendered
		/// type to the rejected integer. `None` when the rendered type is the
		/// integer itself.
		field: Option<String>,
	},
}

impl std::fmt::Display for TsContractError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::InvalidIntegerDomain => f.write_str(
				"invalid integer domain or numeric bounds beyond JavaScript's safe range",
			),
			Self::InvalidArrayLength => {
				f.write_str("a JavaScript array cannot exceed 4294967295 items")
			}
			Self::DuplicatePropertyName { name } => {
				write!(f, "duplicate TypeScript property name {name:?}")
			}
			Self::InvalidTypeName { name } => write!(f, "invalid TypeScript type name {name:?}"),
			Self::InvalidTypeReferenceName { name } => {
				write!(f, "invalid TypeScript type reference name {name:?}")
			}
			Self::IntegerRangeExceedsJsPrecision { rust_type, field } => {
				match field {
					Some(field) => write!(
						f,
						"the field `{field}` has the Rust integer type {rust_type}"
					)?,
					None => write!(f, "the Rust integer type {rust_type} appears")?,
				}
				write!(
					f,
					", which JavaScript would round because it reads JSON numbers as doubles. Use IntegerString<{rust_type}>, which crosses the wire as decimal text, or a 32-bit integer type (i32 or u32) when the range allows"
				)
			}
		}
	}
}

impl std::error::Error for TsContractError {}

/// Check the names, object fields and supported numeric range of an
/// expression without emitting source. Raw expressions remain trusted.
pub fn validate_type_ref<K>(reference: &TypeRef<K>) -> Result<(), TsContractError> {
	let mut pending = vec![(reference, Vec::<&str>::new())];
	while let Some((expr, path)) = pending.pop() {
		match expr {
			TypeRef::Named { name, .. } if !is_valid_type_name(name) => {
				return Err(TsContractError::InvalidTypeReferenceName { name: name.clone() });
			}
			TypeRef::Parameter(name) => validate_type_name(name)?,
			TypeRef::FixedArray { length, .. } if u32::try_from(*length).is_err() => {
				return Err(TsContractError::InvalidArrayLength);
			}
			TypeRef::Integer(domain) if !domain.is_valid() => {
				return Err(TsContractError::InvalidIntegerDomain);
			}
			TypeRef::IntegerString(domain) if !domain.is_valid() => {
				return Err(TsContractError::InvalidIntegerDomain);
			}
			TypeRef::WideInteger { rust_type } => {
				return Err(TsContractError::IntegerRangeExceedsJsPrecision {
					rust_type: rust_type.clone(),
					field: (!path.is_empty()).then(|| path.join(".")),
				});
			}
			TypeRef::Object(fields) => {
				let mut names = std::collections::HashSet::with_capacity(fields.len());
				for field in fields {
					if !names.insert(field.name()) {
						return Err(TsContractError::DuplicatePropertyName {
							name: field.name().to_owned(),
						});
					}
					let mut nested = path.clone();
					nested.push(field.name());
					pending.push((field.type_ref(), nested));
				}
			}
			_ => expr.visit_children(&mut |nested| pending.push((nested, path.clone()))),
		}
	}
	Ok(())
}

/// Check a declaration without rendering a TypeScript string.
pub fn validate_type_def<K>(def: &TypeDef<K>) -> Result<(), TsContractError> {
	validate_type_name(def.name())?;
	for parameter in def.type_params() {
		validate_type_name(parameter)?;
	}
	validate_type_ref(def.type_ref())
}

/// Render one type definition as a module-local TypeScript declaration,
/// `type {name} = ...;`, and append it to `source`.
///
/// The output starts with a JSDoc comment when the definition has
/// documentation text and always ends with one newline. On error, `source`
/// can end with part of the declaration.
pub fn render_local_type_def<K>(
	type_def: &TypeDef<K>,
	source: &mut String,
) -> Result<(), TsContractError> {
	render_type_def(type_def, false, source)
}

/// Render one exported declaration, preserving its JSDoc and generic parameters.
///
/// On error, `source` can end with part of the declaration.
pub fn render_exported_type_def<K>(
	type_def: &TypeDef<K>,
	source: &mut String,
) -> Result<(), TsContractError> {
	render_type_def(type_def, true, source)
}

fn render_type_def<K>(
	type_def: &TypeDef<K>,
	exported: bool,
	source: &mut String,
) -> Result<(), TsContractError> {
	validate_type_def(type_def)?;
	render_jsdoc(type_def.docs(), 0, source);
	if exported {
		source.push_str("export ");
	}
	let name = type_def.name();
	source.push_str("type ");
	source.push_str(name);
	if !type_def.type_params().is_empty() {
		source.push('<');
		for (index, param) in type_def.type_params().iter().enumerate() {
			if index > 0 {
				source.push_str(", ");
			}
			source.push_str(param);
		}
		source.push('>');
	}
	source.push_str(" = ");
	write_type_ref(type_def.type_ref(), 0, source);
	source.push_str(";\n");
	Ok(())
}

/// Render a type reference as a TypeScript type expression.
pub fn render_type_ref<K>(type_ref: &TypeRef<K>) -> Result<String, TsContractError> {
	validate_type_ref(type_ref)?;
	let mut source = String::new();
	write_type_ref(type_ref, 0, &mut source);
	Ok(source)
}

/// Appends `type_ref` to `source`. `depth` is the object nesting level of
/// the position where the expression starts, which sets the indentation of
/// an object's properties and closing brace.
fn write_type_ref<K>(type_ref: &TypeRef<K>, depth: usize, source: &mut String) {
	match transparent_inner(type_ref) {
		TypeRef::Undefined => source.push_str("undefined"),
		TypeRef::Null => source.push_str("null"),
		TypeRef::Unknown => source.push_str("unknown"),
		TypeRef::Bool => source.push_str("boolean"),
		TypeRef::String | TypeRef::IntegerString(_) => source.push_str("string"),
		TypeRef::Number | TypeRef::Float32 | TypeRef::Integer(_) => source.push_str("number"),
		TypeRef::WideInteger { .. } => unreachable!("integer range checked before rendering"),
		TypeRef::Named {
			name, type_args, ..
		} => {
			source.push_str(name);
			if !type_args.is_empty() {
				source.push('<');
				for (index, arg) in type_args.iter().enumerate() {
					if index > 0 {
						source.push_str(", ");
					}
					write_type_ref(arg, depth, source);
				}
				source.push('>');
			}
		}
		TypeRef::Parameter(name) => {
			source.push_str(name);
		}
		TypeRef::Documented { docs, type_ref } => {
			source.push_str("(\n");
			render_jsdoc(Some(docs), depth + 1, source);
			push_indent(depth + 1, source);
			write_type_ref(type_ref, depth + 1, source);
			source.push('\n');
			push_indent(depth, source);
			source.push(')');
		}
		TypeRef::FixedArray { length, item } => {
			source.push_str("(readonly (");
			write_type_ref(item, depth, source);
			source.push_str(")[] & { readonly length: ");
			source.push_str(&length.to_string());
			source.push_str(" })");
		}
		TypeRef::Array(element) => {
			source.push_str(TSGEN_ARRAY_TYPE_NAME);
			source.push('<');
			write_type_ref(element, depth, source);
			source.push('>');
		}
		TypeRef::Record(record) => {
			// TypeScript rejects a recursive reference through the global
			// Record alias (TS2456). A mapped type permits that recursion.
			source.push_str("{ [");
			source.push_str(&key_binding(&record.value));
			source.push_str(" in ");
			write_type_ref(&record.key, depth, source);
			source.push_str("]: ");
			write_type_ref(&record.value, depth, source);
			source.push_str(" }");
		}
		TypeRef::FormData => source.push_str(FORM_DATA_TYPE_NAME),
		TypeRef::Blob => source.push_str(BLOB_TYPE_NAME),
		TypeRef::Nullable(inner) => {
			write_operand(inner, Operator::Union, depth, source);
			source.push_str(" | null");
		}
		TypeRef::Union(members) => {
			if members.is_empty() {
				source.push_str("never");
			}
			for (index, member) in members.iter().enumerate() {
				if index > 0 {
					source.push_str(" | ");
				}
				write_operand(member, Operator::Union, depth, source);
			}
		}
		TypeRef::Intersection(members) => {
			if members.is_empty() {
				source.push_str("unknown");
			}
			for (index, member) in members.iter().enumerate() {
				if index > 0 {
					source.push_str(" & ");
				}
				write_operand(member, Operator::Intersection, depth, source);
			}
		}
		TypeRef::Object(fields) => write_object(fields, depth, source),
		TypeRef::Tuple(items) => {
			source.push('[');
			for (index, item) in items.iter().enumerate() {
				if index > 0 {
					source.push_str(", ");
				}
				write_type_ref(item, depth, source);
			}
			source.push(']');
		}
		TypeRef::StringLiteral(value) => source.push_str(&quoted(value)),
		TypeRef::Raw(parts) => {
			for part in parts {
				match part {
					RawTsPart::Text(text) => source.push_str(text),
					RawTsPart::TypeRef(type_ref) => write_type_ref(type_ref, depth, source),
				}
			}
		}
	}
}

/// Only wrappers that emit syntax can affect the precedence of an expression.
fn transparent_inner<K>(mut expr: &TypeRef<K>) -> &TypeRef<K> {
	loop {
		expr = match expr {
			TypeRef::Union(parts) | TypeRef::Intersection(parts) if parts.len() == 1 => &parts[0],
			TypeRef::Documented { docs, type_ref } if docs.trim().is_empty() => type_ref,
			_ => return expr,
		};
	}
}

enum Operator {
	Union,
	Intersection,
}

/// Groups expressions when an enclosing operator could change their meaning.
fn write_operand<K>(type_ref: &TypeRef<K>, operator: Operator, depth: usize, source: &mut String) {
	let type_ref = transparent_inner(type_ref);
	// An intersection binds more tightly than a union. Raw text may contain
	// even lower-precedence syntax such as a function return type.
	let parenthesize = match type_ref {
		TypeRef::Raw(_) => true,
		TypeRef::Nullable(_) => matches!(operator, Operator::Intersection),
		TypeRef::Union(parts) => !parts.is_empty() && matches!(operator, Operator::Intersection),
		_ => false,
	};
	if parenthesize {
		source.push('(');
	}
	write_type_ref(type_ref, depth, source);
	if parenthesize {
		source.push(')');
	}
}

fn write_object<K>(fields: &[FieldDef<K>], depth: usize, source: &mut String) {
	if fields.is_empty() {
		source.push_str(TSGEN_RECORD_TYPE_NAME);
		source.push_str("<never, never>");
		return;
	}
	source.push_str("{\n");
	for field in fields {
		render_jsdoc(field.docs(), depth + 1, source);
		push_indent(depth + 1, source);
		source.push_str(&render_property_name(field.name()));
		if field.presence() == FieldPresence::Optional {
			source.push('?');
		}
		source.push_str(": ");
		write_type_ref(field.type_ref(), depth + 1, source);
		source.push_str(";\n");
	}
	push_indent(depth, source);
	source.push('}');
}

// A mapped type binds its index name in the value. Avoid capturing
// references to declarations or generic parameters with the same name.
fn key_binding<K>(value: &TypeRef<K>) -> String {
	let mut names = std::collections::BTreeSet::new();
	let mut pending = vec![value];
	while let Some(expr) = pending.pop() {
		match expr {
			TypeRef::Named { name, .. } | TypeRef::Parameter(name) => {
				names.insert(name.as_str());
			}
			// Opaque source may reference any valid identifier. Use a
			// contextual keyword that cannot stand alone as a type.
			TypeRef::Raw(_) => return "keyof".to_owned(),
			_ => {}
		}
		expr.visit_children(&mut |nested| pending.push(nested));
	}
	let mut name = "key".to_owned();
	let mut suffix = 1;
	while names.contains(name.as_str()) {
		name = format!("key{suffix}");
		suffix += 1;
	}
	name
}

fn push_indent(depth: usize, source: &mut String) {
	for _ in 0..depth {
		source.push('\t');
	}
}

/// Emit a jsdoc block for `docs` when present, indented to `depth`.
///
/// Single-line docs that fit use `/** Text. */`; multi-line docs use a block.
/// Any `*/` sequence inside the text is escaped so it cannot terminate the
/// comment. Undocumented items emit nothing.
fn render_jsdoc(docs: Option<&str>, depth: usize, source: &mut String) {
	let Some(docs) = docs else {
		return;
	};
	if docs.trim().is_empty() {
		return;
	}
	let escaped = docs.replace("*/", "*\\/").replace("\r\n", "\n");
	let trimmed = escaped
		.strip_suffix(['\n', '\r', '\u{2028}', '\u{2029}'])
		.unwrap_or(&escaped);
	let lines: Vec<&str> = trimmed
		.split(['\n', '\r', '\u{2028}', '\u{2029}'])
		.collect();
	if lines.len() == 1 && !lines[0].is_empty() && lines[0].len() <= 80 {
		push_indent(depth, source);
		source.push_str("/** ");
		source.push_str(lines[0]);
		source.push_str(" */\n");
		return;
	}
	push_indent(depth, source);
	source.push_str("/**\n");
	for line in lines {
		push_indent(depth, source);
		source.push_str(" *");
		if !line.is_empty() {
			source.push(' ');
			source.push_str(line);
		}
		source.push('\n');
	}
	push_indent(depth, source);
	source.push_str(" */\n");
}

fn render_property_name(name: &str) -> String {
	if is_valid_property_identifier(name) {
		return name.to_owned();
	}
	quoted(name)
}

fn validate_type_name(name: &str) -> Result<(), TsContractError> {
	if !is_valid_type_name(name) {
		return Err(TsContractError::InvalidTypeName {
			name: name.to_owned(),
		});
	}
	Ok(())
}

/// Checks identifiers for declarations, type parameters, and named references.
/// Reserved words, `globalThis`, and platform type names used in generated code are unavailable.
pub(crate) fn is_valid_type_name(name: &str) -> bool {
	is_valid_type_identifier(name)
		&& !super::is_ts_identifier_reserved(name)
		&& !matches!(
			name,
			TSGEN_GLOBAL_THIS
				| TSGEN_ARRAY_TYPE_NAME
				| TSGEN_RECORD_TYPE_NAME
				| FORM_DATA_TYPE_NAME
				| BLOB_TYPE_NAME
		)
}

fn is_valid_type_identifier(name: &str) -> bool {
	let mut chars = name.chars();
	match chars.next() {
		Some(ch) if ch == '_' || ch == '$' || ch.is_ascii_alphabetic() => {}
		_ => return false,
	}
	chars.all(|ch| ch == '_' || ch == '$' || ch.is_ascii_alphanumeric())
}

fn is_valid_property_identifier(name: &str) -> bool {
	is_valid_type_identifier(name)
}

fn quoted(value: &str) -> String {
	serde_json::to_string(value).expect("serializing a string literal should not fail")
}
