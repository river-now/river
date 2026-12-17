//! Form field validation for server declarations and offline clients.
use primitives_rs::tsgen::{FieldPresence, TypeDef, TypeGraph, TypeRef};
/// A chain that follows more named references than there are definitions contains a cycle.
fn resolve_form_definition<'a>(
	key: &str,
	defs: &'a [TypeDef],
	remaining_defs: &mut usize,
) -> Result<&'a TypeRef, &'static str> {
	*remaining_defs = remaining_defs.checked_sub(1).ok_or("a recursive type")?;
	let index = defs
		.binary_search_by(|def| def.key().cmp(key))
		.map_err(|_| "a type that the declarations do not define")?;
	Ok(defs[index].type_ref())
}

/// Checks that the form decoder can read an input type of this shape: a
/// struct with fields that the decoder can read.
pub fn check_form_fields(graph: &TypeGraph) -> Result<(), String> {
	let mut type_ref = &graph.root;
	let defs = &graph.type_defs;
	let mut remaining_defs = defs.len();
	while let TypeRef::Named { key, .. } = type_ref {
		type_ref = resolve_form_definition(key, defs, &mut remaining_defs)?;
	}
	let TypeRef::Object(fields) = type_ref else {
		return Err(
			"form input must be a struct with named fields, without flattened fields".to_owned(),
		);
	};
	for field in fields {
		check_form_field(field.type_ref(), defs, field.presence()).map_err(|problem| {
			format!(
				"the form field `{}` is {problem}, which form input cannot read",
				field.name()
			)
		})?;
	}
	Ok(())
}

/// Checks one field's type. A field takes several parts only when it is a
/// sequence at its top, so a sequence inside a sequence is not
/// readable.
fn check_form_field<'a>(
	mut type_ref: &'a TypeRef,
	defs: &'a [TypeDef],
	presence: FieldPresence,
) -> Result<(), &'static str> {
	let mut allow_sequence = true;
	let mut nullable = false;
	let mut remaining_defs = defs.len();
	loop {
		type_ref = match type_ref {
			TypeRef::Bool
			| TypeRef::String
			| TypeRef::Number
			| TypeRef::Integer(_)
			| TypeRef::IntegerString(_)
			| TypeRef::Float32
			| TypeRef::WideInteger { .. }
			| TypeRef::Blob
			| TypeRef::StringLiteral(_) => return Ok(()),
			TypeRef::Nullable(inner) => {
				nullable = true;
				inner
			}
			TypeRef::Array(inner) | TypeRef::FixedArray { item: inner, .. } => {
				if !allow_sequence {
					return Err("a sequence inside a sequence");
				}
				if matches!(type_ref, TypeRef::FixedArray { length: 0, .. })
					&& (nullable || presence == FieldPresence::Required)
				{
					return Err(if nullable {
						"a nullable zero-length array whose present value has no form representation"
					} else {
						"a required zero-length array with no form representation"
					});
				}
				allow_sequence = false;
				inner
			}
			TypeRef::Union(members)
				if !members.is_empty()
					&& members
						.iter()
						.all(|member| matches!(member, TypeRef::StringLiteral(_))) =>
			{
				return Ok(());
			}
			TypeRef::Object(_) => return Err("a nested struct"),
			TypeRef::Record(_) => return Err("a map"),
			TypeRef::Tuple(_) => return Err("a tuple"),
			TypeRef::Intersection(_) => return Err("a flattened struct"),
			TypeRef::Union(_) => return Err("an enum with data"),
			TypeRef::Undefined | TypeRef::Null => return Err("an empty value"),
			TypeRef::Unknown | TypeRef::Raw(_) => return Err("a value of unknown shape"),
			TypeRef::FormData => return Err("a form"),
			TypeRef::Parameter(_) | TypeRef::Documented { .. } => {
				return Err("an unresolved type expression");
			}
			TypeRef::Named { key, .. } => resolve_form_definition(key, defs, &mut remaining_defs)?,
		};
	}
}
