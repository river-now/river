//! Form endpoint contracts and generated browser input types.

use bytes::Bytes;
use futures_util::stream::BoxStream;
use primitives_rs::tsgen::{
	self as tsgen, TsGen, TypeDef, TypeGraph, TypePhase, TypeRef, TypeRegistry,
};
use std::error::Error as StdError;

pub use primitives_rs::http::form_data::UploadedFile;

/// A request body as a stream of chunks.
#[doc(hidden)]
pub type FormBody = BoxStream<'static, Result<Bytes, Box<dyn StdError + Send + Sync>>>;

/// Endpoint input read from the request body as a form and deserialized into `Fields`.
///
/// The request's `Content-Type` must be `multipart/form-data` or
/// `application/x-www-form-urlencoded`; any other, or none, gets a 415
/// failure, and the handler does not run. Duplicate content-type headers,
/// malformed form parameters, and missing or invalid multipart boundaries
/// fail with status 400. The configured body-size limit includes multipart
/// headers, boundaries, and trailing bytes. A
/// multipart part with a `filename` or `filename*` parameter is an
/// [`UploadedFile`]; every other part is text. Parts map onto `Fields` by name:
///
/// - A field takes the single part of its name. Several parts are an error.
/// - An `Option<_>` field admits an absent part. A present part is `Some`,
///   even when its text is empty.
/// - A `Vec<_>` field takes every part of its name in request order. An absent
///   repeated part needs `#[serde(default)]`.
/// - Text targeted at an integer, float, `bool`, or `char` parses with that
///   type's `FromStr`, so a `bool` accepts exactly `true` or `false`. Text also
///   names a unit enum variant, and a newtype struct reads its inner type.
/// - An [`UploadedFile`] field requires a file part, and any other field
///   requires text.
/// - Unknown parts are ignored unless `Fields` denies unknown fields.
///
/// `Fields` derives [`TsGen`], and a client call to the endpoint takes
/// `formInput`, which is a `FormData` or an object with the TypeScript shape of
/// the Rust `Fields`: [`UploadedFile`] is a `Blob`, an `Option<_>` field is
/// optional, and a `Vec<_>` field is an array. `Fields` must be a struct with named
/// fields, and each field must be a scalar, a unit enum, a newtype of one, an
/// [`UploadedFile`], an `Option<_>` of one of these or of a `Vec<_>`, or a
/// `Vec<_>` of one of these or of an `Option<_>`. A field of another shape,
/// such as a nested struct, a map, a tuple, or a flattened struct, is an error
/// in the declaration contract, which fails the build.
///
/// Input that does not fit `Fields` fails the request with status 400. A body that
/// cannot be read fails it with status 413 when a body limit stopped it and
/// with status 400 otherwise.
#[derive(Clone, Debug)]
pub struct FormInput<Fields>(pub Fields);

impl<Fields: TsGen> TsGen for FormInput<Fields> {
	fn type_ref() -> TypeRef {
		Fields::type_ref()
	}

	fn collect_type_defs(registry: &mut TypeRegistry) -> tsgen::Result<()> {
		collect_form_type_defs::<Fields>(TypePhase::Deserialize, registry)
	}

	fn type_ref_for(phase: TypePhase) -> TypeRef {
		Fields::type_ref_for(phase)
	}

	fn collect_type_defs_for(phase: TypePhase, registry: &mut TypeRegistry) -> tsgen::Result<()> {
		collect_form_type_defs::<Fields>(phase, registry)
	}
}

/// Collects `Fields`'s definitions into `registry` after checking that the form
/// decoder can read every field of `Fields`.
fn collect_form_type_defs<Fields: TsGen>(
	phase: TypePhase,
	registry: &mut TypeRegistry,
) -> tsgen::Result<()> {
	let mut collected = TypeRegistry::default();
	Fields::collect_type_defs_for(phase, &mut collected)?;
	let graph = TypeGraph::new(Fields::type_ref_for(phase), &collected)?;
	check_form_fields(&graph.root, &graph.type_defs).map_err(tsgen::Error::new)?;
	let defs = collected.into_defs();
	for def in defs {
		registry.try_define(def)?;
	}
	Ok(())
}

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
fn check_form_fields<'a>(mut type_ref: &'a TypeRef, defs: &'a [TypeDef]) -> Result<(), String> {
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
		check_form_field(field.type_ref(), defs).map_err(|problem| {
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
) -> Result<(), &'static str> {
	let mut allow_sequence = true;
	let mut remaining_defs = defs.len();
	loop {
		type_ref = match type_ref {
			TypeRef::Bool
			| TypeRef::String
			| TypeRef::Number
			| TypeRef::Integer
			| TypeRef::WideInteger { .. }
			| TypeRef::Blob
			| TypeRef::StringLiteral(_) => return Ok(()),
			TypeRef::Nullable(inner) => inner,
			TypeRef::Array(inner) if allow_sequence => {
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
			TypeRef::Array(_) => return Err("a sequence inside a sequence"),
			TypeRef::Object(_) => return Err("a nested struct"),
			TypeRef::Record(_) => return Err("a map"),
			TypeRef::Tuple(_) => return Err("a tuple"),
			TypeRef::Intersection(_) => return Err("a flattened struct"),
			TypeRef::Union(_) => return Err("an enum with data"),
			TypeRef::Undefined | TypeRef::Null => return Err("an empty value"),
			TypeRef::Unknown | TypeRef::Raw(_) => return Err("a value of unknown shape"),
			TypeRef::FormData => return Err("a form"),
			TypeRef::Parameter(_) | TypeRef::Documented { .. } => {
				unreachable!("TypeGraph contains concrete undocumented expressions")
			}
			TypeRef::Named { key, .. } => resolve_form_definition(key, defs, &mut remaining_defs)?,
		};
	}
}
