//! Parsed serde shape model for structs and enums.

use std::collections::HashSet;

use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::Type;
use syn::ext::IdentExt;
use syn::visit::Visit;
use syn::visit_mut::VisitMut;

use crate::attrs::{
	ContainerAttrs, FieldAttrs, PhaseRenameRules, SkipSerializingIf, VariantAttrs,
	collect_doc_comment,
};
use crate::codegen::{
	MergedContentMessages, TypeGenerationPhase, TypeGenerationTokens, flattened_type_ref_tokens,
	merged_content_check_tokens, object_tokens, required_field_tokens, tuple_tokens,
	type_ref_tokens,
};
use crate::contract::ATTR_SERDE;
use crate::rename::RenameRule;
use crate::type_analysis::{GenericProjectionFinder, SymbolicTypeRewriter};

/// The `serde` shape of a derived type.
pub(crate) enum Shape {
	/// A struct with named fields.
	Record(NamedFields),
	/// A tuple struct with zero or at least two fields, which `serde`
	/// writes as a JSON array.
	Tuple(Vec<Type>),
	/// A newtype struct or a `#[serde(transparent)]` struct, which `serde`
	/// writes as its one field.
	Inner(Box<Type>),
	/// A unit struct, which `serde` writes as `null`.
	Unit,
	Enum {
		representation: EnumRepresentation,
		/// The container's `rename_all` rules, which apply to variant names.
		rename_all: PhaseRenameRules,
		variants: Vec<Variant>,
	},
}

/// How `serde` represents an enum's variants.
pub(crate) enum EnumRepresentation {
	/// `serde`'s default: `"Unit"` or `{ "Variant": content }`.
	External,
	/// `#[serde(tag = "...")]`: `{ "tag": "Variant", ...fields }`.
	Internal { tag: String },
	/// `#[serde(tag = "...", content = "...")]`:
	/// `{ "tag": "Variant", "content": content }`.
	Adjacent { tag: String, content: String },
	/// `#[serde(untagged)]`: the content alone.
	Untagged,
}

pub(crate) struct Variant {
	docs: Option<String>,
	rust_name: String,
	span: Span,
	attrs: VariantAttrs,
	fields: VariantFields,
}

enum VariantFields {
	Unit,
	Newtype {
		ty: Box<Type>,
		concrete_ty: Box<Type>,
	},
	Tuple(Vec<Type>),
	Named(NamedFields),
}

/// The named fields of a struct or a struct variant.
pub(crate) struct NamedFields {
	fields: Vec<NamedField>,
	rename_all: PhaseRenameRules,
	/// Whether the container has `#[serde(default)]`.
	default: bool,
}

struct NamedField {
	rust_name: String,
	ty: Type,
	concrete_ty: Type,
	attrs: FieldAttrs,
	docs: Option<String>,
}

impl Shape {
	pub(crate) fn parse(
		data: syn::Data,
		ident: &syn::Ident,
		container: &ContainerAttrs,
	) -> syn::Result<Self> {
		match data {
			syn::Data::Union(data) => Err(syn::Error::new_spanned(
				data.union_token,
				"TsGen derive does not support unions; use a manual TsGen implementation for a union",
			)),
			syn::Data::Struct(data) => {
				container.reject_enum_attrs()?;
				if container.transparent.is_some() {
					let fields = data.fields.iter().collect::<Vec<_>>();
					let [field] = fields.as_slice() else {
						return Err(syn::Error::new_spanned(
							ident,
							"serde(transparent) requires exactly one field for TsGen derive",
						));
					};
					// Parsing rejects field codecs and unknown attributes with their
					// own messages first.
					FieldAttrs::from_attrs(&field.attrs)?;
					if let Some(attr) = field
						.attrs
						.iter()
						.find(|attr| attr.path().is_ident(ATTR_SERDE))
					{
						return Err(syn::Error::new_spanned(
							attr,
							"TsGen derive does not support serde attributes on the field of a serde(transparent) struct; use a manual TsGen implementation",
						));
					}
					return Ok(Self::Inner(Box::new(field.ty.clone())));
				}
				match data.fields {
					syn::Fields::Named(fields) => Ok(Self::Record(NamedFields::parse(
						fields.named,
						container.rename_all,
						container.default.is_some(),
						None,
					)?)),
					syn::Fields::Unnamed(fields) if fields.unnamed.len() == 1 => Ok(Self::Inner(
						Box::new(parse_unnamed_field(&fields.unnamed[0])?),
					)),
					syn::Fields::Unnamed(fields) => Ok(Self::Tuple(
						fields
							.unnamed
							.iter()
							.map(parse_unnamed_field)
							.collect::<syn::Result<_>>()?,
					)),
					syn::Fields::Unit => Ok(Self::Unit),
				}
			}
			syn::Data::Enum(data) => {
				container.reject_struct_attrs()?;
				let representation = container.enum_representation()?;
				let variants = data
					.variants
					.into_iter()
					.filter_map(|variant| {
						Variant::parse(variant, container, &representation).transpose()
					})
					.collect::<syn::Result<Vec<_>>>()?;
				if !matches!(representation, EnumRepresentation::Untagged) {
					for phase in [
						TypeGenerationPhase::Serialize,
						TypeGenerationPhase::Deserialize,
					] {
						let mut seen = HashSet::new();
						for variant in &variants {
							if !variant.attrs.skips.retains(phase) {
								continue;
							}
							let wire_name = variant.attrs.rename.resolve(
								phase,
								&variant.rust_name,
								container.rename_all.for_phase(phase),
								RenameRule::apply_to_variant,
							);
							if !seen.insert(wire_name.clone()) {
								return Err(syn::Error::new(
									variant.span,
									format!(
										"duplicate serialized enum variant name {wire_name:?} in TsGen derive"
									),
								));
							}
						}
					}
				}
				Ok(Self::Enum {
					representation,
					rename_all: container.rename_all,
					variants,
				})
			}
		}
	}

	pub(crate) fn rewrite_template_types(&mut self, rewriter: &mut SymbolicTypeRewriter<'_>) {
		match self {
			Self::Record(fields) => fields.rewrite_template_types(rewriter),
			Self::Enum { variants, .. } => {
				for variant in variants {
					match &mut variant.fields {
						VariantFields::Unit => {}
						VariantFields::Newtype { ty, .. } => rewriter.visit_type_mut(ty),
						VariantFields::Tuple(field_types) => {
							for ty in field_types {
								rewriter.visit_type_mut(ty);
							}
						}
						VariantFields::Named(fields) => fields.rewrite_template_types(rewriter),
					}
				}
			}
			Self::Tuple(field_types) => {
				for ty in field_types {
					rewriter.visit_type_mut(ty);
				}
			}
			Self::Inner(ty) => rewriter.visit_type_mut(ty),
			Self::Unit => {}
		}
	}

	pub(crate) fn rendered_types(&self, phase: Option<TypeGenerationPhase>) -> Vec<&Type> {
		let mut types = Vec::new();
		match self {
			Self::Record(fields) => types.extend(fields.rendered_types(phase)),
			Self::Enum { variants, .. } => {
				for variant in variants {
					if phase.is_some_and(|phase| !variant.attrs.skips.retains(phase)) {
						continue;
					}
					match &variant.fields {
						VariantFields::Unit => {}
						VariantFields::Newtype { ty, .. } => types.push(ty),
						VariantFields::Tuple(field_types) => types.extend(field_types),
						VariantFields::Named(fields) => types.extend(fields.rendered_types(phase)),
					}
				}
			}
			Self::Tuple(field_types) => types.extend(field_types),
			Self::Inner(ty) => types.push(ty),
			Self::Unit => {}
		}
		types
	}

	/// Rejects associated projections that cannot be expressed by a TS parameter.
	pub(crate) fn check_generic_projections(&self, params: &[syn::Ident]) -> syn::Result<()> {
		for ty in self.rendered_types(None) {
			let mut finder = GenericProjectionFinder {
				params,
				found: false,
			};
			finder.visit_type(ty);
			if finder.found {
				return Err(syn::Error::new_spanned(
					ty,
					"TsGen derive cannot represent a generic associated type projection; use a type parameter for the wire value or implement TsGen for the concrete shape",
				));
			}
		}
		Ok(())
	}

	pub(crate) fn phase_tokens(
		&self,
		phase: TypeGenerationPhase,
		type_name: &str,
	) -> TypeGenerationTokens {
		match self {
			Self::Record(fields) => fields.phase_tokens(phase, Vec::new(), type_name),
			Self::Tuple(field_types) => tuple_tokens(field_types, phase),
			Self::Inner(ty) => TypeGenerationTokens {
				type_ref: type_ref_tokens(ty, phase),
				checks: Vec::new(),
			},
			Self::Unit => TypeGenerationTokens {
				type_ref: quote! { __ts_gen::TypeRef::Null },
				checks: Vec::new(),
			},
			Self::Enum {
				representation,
				rename_all,
				variants,
			} => {
				let mut members = Vec::new();
				let mut checks = Vec::new();
				for variant in variants {
					if let Some(tokens) =
						variant.phase_tokens(phase, representation, *rename_all, type_name)
					{
						let type_ref = tokens.type_ref;
						members.push(match &variant.docs {
							Some(docs) => {
								quote! { __ts_gen::TypeRef::documented(#type_ref, #docs) }
							}
							None => type_ref,
						});
						checks.extend(tokens.checks);
					}
				}
				TypeGenerationTokens {
					type_ref: quote! {
						__ts_gen::TypeRef::Union(::std::vec![#(#members),*])
					},
					checks,
				}
			}
		}
	}
}

impl Variant {
	fn parse(
		variant: syn::Variant,
		container: &ContainerAttrs,
		representation: &EnumRepresentation,
	) -> syn::Result<Option<Self>> {
		let attrs = VariantAttrs::from_attrs(&variant.attrs)?;
		if !attrs.skips.retains(TypeGenerationPhase::Serialize)
			&& !attrs.skips.retains(TypeGenerationPhase::Deserialize)
		{
			return Ok(None);
		}
		let reserved_tag = match representation {
			EnumRepresentation::Internal { tag } => Some(tag.as_str()),
			_ => None,
		};
		let fields = match &variant.fields {
			syn::Fields::Unit => VariantFields::Unit,
			syn::Fields::Unnamed(fields) if fields.unnamed.len() == 1 => {
				let ty = parse_unnamed_field(&fields.unnamed[0])?;
				VariantFields::Newtype {
					concrete_ty: Box::new(ty.clone()),
					ty: Box::new(ty),
				}
			}
			syn::Fields::Unnamed(fields) => {
				if matches!(representation, EnumRepresentation::Internal { .. }) {
					return Err(syn::Error::new_spanned(
						&variant,
						"serde(tag = \"...\") cannot be used with tuple variants because serde does not support them in an internally tagged enum",
					));
				}
				VariantFields::Tuple(
					fields
						.unnamed
						.iter()
						.map(parse_unnamed_field)
						.collect::<syn::Result<_>>()?,
				)
			}
			syn::Fields::Named(fields) => VariantFields::Named(NamedFields::parse(
				fields.named.clone(),
				attrs.rename_all.or(container.rename_all_fields),
				false,
				reserved_tag,
			)?),
		};
		Ok(Some(Self {
			rust_name: variant.ident.unraw().to_string(),
			span: variant.ident.span(),
			docs: collect_doc_comment(&variant.attrs),
			attrs,
			fields,
		}))
	}

	fn phase_tokens(
		&self,
		phase: TypeGenerationPhase,
		representation: &EnumRepresentation,
		rename_all: PhaseRenameRules,
		type_name: &str,
	) -> Option<TypeGenerationTokens> {
		if !self.attrs.skips.retains(phase) {
			return None;
		}
		let name = self.attrs.rename.resolve(
			phase,
			&self.rust_name,
			rename_all.for_phase(phase),
			RenameRule::apply_to_variant,
		);
		let tag_value = quote! { __ts_gen::TypeRef::string_literal(#name) };
		let content = match &self.fields {
			VariantFields::Unit => None,
			VariantFields::Newtype { ty, concrete_ty } => {
				let mut checks = Vec::new();
				// `serde` writes the tag into the object that the content
				// writes.
				if let EnumRepresentation::Internal { tag } = representation {
					let variant = format!("{type_name}::{}", self.rust_name);
					checks.push(merged_content_check_tokens(
						ty,
						concrete_ty,
						phase,
						MergedContentMessages {
							typed_map: &format!(
								"TsGen cannot describe the newtype variant {variant} of an internally tagged enum because its content is a map with values other than serde_json::Value, and TypeScript would require the tag field {tag:?} to have the map's value type; use a struct or a map with serde_json::Value values as the content"
							),
							null: Some(&format!(
								"TsGen cannot describe the newtype variant {variant} of an internally tagged enum because its content serializes as null, and serde writes only the tag field {tag:?} for it; make {} a unit variant",
								self.rust_name
							)),
							optional: Some(&format!(
								"TsGen cannot describe the newtype variant {variant} of an internally tagged enum because serde cannot serialize an optional value in a tagged newtype variant"
							)),
							non_object: &format!(
								"TsGen cannot describe the newtype variant {variant} of an internally tagged enum because its content is not an object or map; serde can only serialize structs and maps in that position"
							),
							nullable_param: &format!(
								"TsGen cannot describe the generic newtype variant {variant} of an internally tagged enum when its type parameter is instantiated with a nullable type; wrap the parameter in Option or use #[tsgen(concrete)]"
							),
						},
					));
				}
				Some(TypeGenerationTokens {
					type_ref: type_ref_tokens(ty, phase),
					checks,
				})
			}
			VariantFields::Tuple(field_types) => Some(tuple_tokens(field_types, phase)),
			VariantFields::Named(fields) => {
				let description = format!("{type_name}::{}", self.rust_name);
				// An internally tagged struct variant writes its tag as the
				// first field of its own object.
				if let EnumRepresentation::Internal { tag } = representation {
					return Some(fields.phase_tokens(
						phase,
						vec![required_field_tokens(tag, &tag_value)],
						&description,
					));
				}
				Some(fields.phase_tokens(phase, Vec::new(), &description))
			}
		};
		let (content_type_ref, checks) = match content {
			Some(TypeGenerationTokens { type_ref, checks }) => (Some(type_ref), checks),
			None => (None, Vec::new()),
		};
		let type_ref = match (representation, content_type_ref) {
			(EnumRepresentation::External, None) => tag_value,
			(EnumRepresentation::External, Some(content)) => {
				object_tokens(&[required_field_tokens(&name, &content)])
			}
			(
				EnumRepresentation::Internal { tag } | EnumRepresentation::Adjacent { tag, .. },
				None,
			) => object_tokens(&[required_field_tokens(tag, &tag_value)]),
			// This arm handles a newtype variant. `serde` writes the
			// tag into the object that the newtype's content writes.
			(EnumRepresentation::Internal { tag }, Some(content)) => {
				let tag_object = object_tokens(&[required_field_tokens(tag, &tag_value)]);
				quote! {
					__ts_gen::TypeRef::Intersection(::std::vec![#tag_object, #content])
				}
			}
			(
				EnumRepresentation::Adjacent {
					tag,
					content: content_key,
				},
				Some(content),
			) => {
				// Serde passes missing adjacent content to the newtype field's
				// deserializer, just as it does for a missing struct field.
				let content_field = match (phase, &self.fields) {
					(TypeGenerationPhase::Deserialize, VariantFields::Newtype { ty, .. }) => {
						quote! {
							__ts_gen::FieldDef::new(
								#content_key,
								#content,
								<#ty as __ts_gen::TsGen>::DESERIALIZE_FIELD_PRESENCE,
							)
						}
					}
					_ => required_field_tokens(content_key, &content),
				};
				object_tokens(&[required_field_tokens(tag, &tag_value), content_field])
			}
			(EnumRepresentation::Untagged, None) => {
				quote! { __ts_gen::TypeRef::Null }
			}
			(EnumRepresentation::Untagged, Some(content)) => content,
		};
		Some(TypeGenerationTokens { type_ref, checks })
	}
}

impl NamedFields {
	fn parse(
		fields: syn::punctuated::Punctuated<syn::Field, syn::Token![,]>,
		rename_all: PhaseRenameRules,
		default: bool,
		reserved_tag: Option<&str>,
	) -> syn::Result<Self> {
		let mut seen_serialize = HashSet::new();
		let mut seen_deserialize = HashSet::new();
		if let Some(tag) = reserved_tag {
			seen_serialize.insert(tag.to_owned());
			seen_deserialize.insert(tag.to_owned());
		}
		let fields = fields
			.into_iter()
			.map(|field| {
				let attrs = FieldAttrs::from_attrs(&field.attrs)?;
				if attrs.flatten
					&& (attrs.rename.serialize.is_some()
						|| attrs.rename.deserialize.is_some()
						|| attrs.skip_serializing_if != SkipSerializingIf::Never
						|| attrs.default)
				{
					return Err(syn::Error::new_spanned(
						&field,
						"TsGen derive does not support serde(rename), serde(skip_serializing_if), or serde(default) on a serde(flatten) field",
					));
				}
				let Some(ident) = &field.ident else {
					return Err(syn::Error::new_spanned(&field, "expected a named field"));
				};
				let rust_name = ident.unraw().to_string();
				if !attrs.flatten {
					for (phase, seen) in [
						(TypeGenerationPhase::Serialize, &mut seen_serialize),
						(TypeGenerationPhase::Deserialize, &mut seen_deserialize),
					] {
						if !attrs.skips.retains(phase) {
							continue;
						}
						let wire_name = attrs.rename.resolve(
							phase,
							&rust_name,
							rename_all.for_phase(phase),
							RenameRule::apply_to_field,
						);
						if !seen.insert(wire_name.clone()) {
							return Err(syn::Error::new_spanned(
								&field,
								format!(
									"duplicate serialized field name {wire_name:?} in TsGen derive"
								),
							));
						}
					}
				}
				Ok(NamedField {
					rust_name,
					docs: collect_doc_comment(&field.attrs),
					concrete_ty: field.ty.clone(),
					ty: field.ty,
					attrs,
				})
			})
			.collect::<syn::Result<_>>()?;
		Ok(Self {
			fields,
			rename_all,
			default,
		})
	}

	fn rewrite_template_types(&mut self, rewriter: &mut SymbolicTypeRewriter<'_>) {
		for field in &mut self.fields {
			rewriter.visit_type_mut(&mut field.ty);
		}
	}

	/// Without a phase, include every field rendered by at least one phase.
	fn rendered_types(&self, phase: Option<TypeGenerationPhase>) -> impl Iterator<Item = &Type> {
		self.fields
			.iter()
			.filter(move |field| match phase {
				Some(phase) => field.attrs.skips.retains(phase),
				None => {
					field.attrs.skips.retains(TypeGenerationPhase::Serialize)
						|| field.attrs.skips.retains(TypeGenerationPhase::Deserialize)
				}
			})
			.map(|field| &field.ty)
	}

	/// `leading_fields` are object fields that precede the struct's own
	/// fields, such as an internally tagged variant's tag. `description`
	/// names the struct or variant in errors.
	fn phase_tokens(
		&self,
		phase: TypeGenerationPhase,
		leading_fields: Vec<TokenStream>,
		description: &str,
	) -> TypeGenerationTokens {
		let mut object_fields = leading_fields;
		let mut flattened = Vec::new();
		let mut checks = Vec::new();
		for field in &self.fields {
			if !field.attrs.skips.retains(phase) {
				continue;
			}
			if field.attrs.flatten {
				flattened.push(flattened_type_ref_tokens(&field.ty, phase));
				checks.push(merged_content_check_tokens(
					&field.ty,
					&field.concrete_ty,
					phase,
					MergedContentMessages {
						typed_map: &format!(
							"TsGen cannot describe the flattened field {} of {description} because it is a map with values other than serde_json::Value, and TypeScript would require every property of the object to have the map's value type",
							field.rust_name
						),
						null: None,
						optional: None,
						non_object: &format!(
							"TsGen cannot describe the flattened field {} of {description} because its type is not an object or map; serde can only flatten structs and maps",
							field.rust_name
						),
						nullable_param: &format!(
							"TsGen cannot describe the generic flattened field {} of {description} when its type parameter is instantiated with a nullable type; wrap the parameter in Option or use #[tsgen(concrete)]",
							field.rust_name
						),
					},
				));
				continue;
			}
			let name = field.attrs.rename.resolve(
				phase,
				&field.rust_name,
				self.rename_all.for_phase(phase),
				RenameRule::apply_to_field,
			);
			let ty = &field.ty;
			let presence = match phase {
				TypeGenerationPhase::Serialize
					if field.attrs.skip_serializing_if == SkipSerializingIf::Never =>
				{
					quote! { __ts_gen::FieldPresence::Required }
				}
				TypeGenerationPhase::Deserialize if !self.default && !field.attrs.default => {
					quote! { <#ty as __ts_gen::TsGen>::DESERIALIZE_FIELD_PRESENCE }
				}
				_ => quote! { __ts_gen::FieldPresence::Optional },
			};
			let type_ref = type_ref_tokens(ty, phase);
			let type_ref = match (phase, field.attrs.skip_serializing_if) {
				// Let Rust resolve aliases before removing the outer Option.
				(TypeGenerationPhase::Serialize, SkipSerializingIf::OptionIsNone) => quote! {
					match #type_ref {
						__ts_gen::TypeRef::Nullable(inner) => *inner,
						other => other,
					}
				},
				_ => type_ref,
			};
			let set_docs = field.docs.as_deref().map(|docs| {
				let docs = syn::LitStr::new(docs, Span::call_site());
				quote! { .set_docs(#docs) }
			});
			object_fields.push(quote! {
				__ts_gen::FieldDef::new(#name, #type_ref, #presence)#set_docs
			});
		}
		let type_ref = match (object_fields.is_empty(), flattened.len()) {
			(_, 0) => object_tokens(&object_fields),
			(true, 1) => flattened
				.into_iter()
				.next()
				.expect("single flattened field"),
			(true, _) => quote! {
				__ts_gen::TypeRef::Intersection(::std::vec![#(#flattened),*])
			},
			(false, _) => {
				let object = object_tokens(&object_fields);
				quote! {
					__ts_gen::TypeRef::Intersection(::std::vec![#object, #(#flattened),*])
				}
			}
		};
		TypeGenerationTokens { type_ref, checks }
	}
}

/// Parses an unnamed field of a tuple struct, a newtype struct, or a tuple or
/// newtype variant.
fn parse_unnamed_field(field: &syn::Field) -> syn::Result<Type> {
	// Parsing rejects field codecs and unknown attributes with their own
	// messages first.
	FieldAttrs::from_attrs(&field.attrs)?;
	if let Some(attr) = field
		.attrs
		.iter()
		.find(|attr| attr.path().is_ident(ATTR_SERDE))
	{
		return Err(syn::Error::new_spanned(
			attr,
			"TsGen derive does not support serde attributes on the fields of tuple structs, newtype structs, or tuple or newtype variants; use a manual TsGen implementation",
		));
	}
	Ok(field.ty.clone())
}
