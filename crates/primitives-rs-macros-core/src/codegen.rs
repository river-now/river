//! Token generation for `#[derive(TsGen)]`.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::ext::IdentExt;
use syn::visit::Visit;
use syn::visit_mut::VisitMut;
use syn::{GenericParam, Type};

use crate::attrs::{ContainerAttrs, collect_doc_comment};
use crate::shape::Shape;
use crate::type_analysis::{ConcreteBounds, StaticLifetimeRewriter, SymbolicTypeRewriter};

#[derive(Clone, Copy)]
pub(crate) enum TypeGenerationPhase {
	Serialize,
	Deserialize,
}

impl TypeGenerationPhase {
	pub(crate) fn type_phase_tokens(self) -> TokenStream {
		match self {
			Self::Serialize => quote! { __ts_gen::TypePhase::Serialize },
			Self::Deserialize => quote! { __ts_gen::TypePhase::Deserialize },
		}
	}
}

/// The TypeScript expression of one phase of a shape and its validation checks.
pub(crate) struct TypeGenerationTokens {
	pub(crate) type_ref: TokenStream,
	pub(crate) checks: Vec<TokenStream>,
}

pub(crate) struct MergedContentMessages<'a> {
	pub(crate) typed_map: &'a str,
	pub(crate) null: Option<&'a str>,
	pub(crate) optional: Option<&'a str>,
	pub(crate) non_object: &'a str,
	pub(crate) nullable_param: &'a str,
}

/// Expands the derive macro for `input`. The generated code names the TypeScript
/// generation module through `tsgen_module`, the path to that module in the
/// crate that the application depends on, such as `::primitives_rs::tsgen`.
///
/// Errors are returned as `compile_error!` token streams so callers do not
/// couple their public interface to this crate's `syn` major version.
pub fn expand_ts_gen(
	input: TokenStream,
	tsgen_module: &TokenStream,
) -> Result<TokenStream, TokenStream> {
	let parsed = syn::parse2::<syn::DeriveInput>(input).map_err(syn::Error::into_compile_error)?;
	expand_ts_gen_input(parsed, tsgen_module).map_err(syn::Error::into_compile_error)
}

fn expand_ts_gen_input(
	mut input: syn::DeriveInput,
	tsgen_module: &TokenStream,
) -> syn::Result<TokenStream> {
	let container = ContainerAttrs::from_attrs(&input.attrs)?;
	let container_docs = collect_doc_comment(&input.attrs);
	let ident = input.ident.clone();
	let type_name = ident.unraw().to_string();

	// `TsGen` requires `'static`, so the implementation is for the type with
	// every lifetime parameter set to `'static`.
	let self_type_args = input
		.generics
		.params
		.iter()
		.map(|param| match param {
			GenericParam::Lifetime(_) => quote! { 'static },
			GenericParam::Type(param) => {
				let ident = &param.ident;
				quote! { #ident }
			}
			GenericParam::Const(param) => {
				let ident = &param.ident;
				quote! { #ident }
			}
		})
		.collect::<Vec<_>>();
	let mut static_lifetimes = StaticLifetimeRewriter {
		lifetimes: input
			.generics
			.lifetimes()
			.map(|param| param.lifetime.ident.clone())
			.collect(),
	};
	static_lifetimes.visit_data_mut(&mut input.data);
	static_lifetimes.visit_generics_mut(&mut input.generics);
	let mut generics = input.generics;
	generics.params = generics
		.params
		.into_iter()
		.filter(|param| !matches!(param, GenericParam::Lifetime(_)))
		.collect();
	let type_params = generics
		.type_params()
		.map(|param| param.ident.clone())
		.collect::<Vec<_>>();
	for type_param in type_params.iter().filter(|_| !container.concrete) {
		generics
			.make_where_clause()
			.predicates
			.push(syn::parse_quote! { #type_param: __ts_gen::TsGen });
	}
	let const_params: Vec<_> = generics
		.const_params()
		.map(|param| param.ident.clone())
		.collect();

	let symbolic_params: Vec<_> = type_params
		.iter()
		.map(|param| format_ident!("__TsGen{}", param))
		.collect();

	let mut shape = Shape::parse(input.data, &ident, &container)?;
	// Traverse concrete dependencies before substituting symbolic parameters.
	// A recursive edge must revisit exactly the original Rust instantiation,
	// never a marker wrapped in another marker.
	let dependencies = |phase| {
		shape
			.rendered_types(Some(phase))
			.into_iter()
			.map(|ty| collect_type_defs_tokens(ty, phase))
			.collect::<Vec<_>>()
	};
	let serialize_collect = dependencies(TypeGenerationPhase::Serialize);
	let deserialize_collect = dependencies(TypeGenerationPhase::Deserialize);
	// Transparent deserialization forwards even Serde's missing-field
	// deserializer to the concrete inner type. Ordinary newtypes do not.
	let field_presence = match &shape {
		Shape::Inner(ty) if container.transparent.is_some() => quote! {
			const DESERIALIZE_FIELD_PRESENCE: __ts_gen::FieldPresence =
				<#ty as __ts_gen::TsGen>::DESERIALIZE_FIELD_PRESENCE;
		},
		_ => quote! {},
	};
	if !container.concrete {
		shape.check_generic_projections(&type_params)?;
		let mut concrete_self: Type = if self_type_args.is_empty() {
			syn::parse_quote!(#ident)
		} else {
			syn::parse_quote!(#ident<#(#self_type_args),*>)
		};
		let mut rewriter = SymbolicTypeRewriter {
			params: &type_params,
			replacements: &symbolic_params,
			self_type: None,
		};
		rewriter.visit_type_mut(&mut concrete_self);
		rewriter.self_type = Some(concrete_self);
		shape.rewrite_template_types(&mut rewriter);
	}
	if container.concrete {
		let mut bounds = ConcreteBounds {
			params: &type_params,
			types: Vec::new(),
		};
		for ty in shape.rendered_types(None) {
			bounds.visit_type(ty);
		}
		for ty in bounds.types {
			generics
				.make_where_clause()
				.predicates
				.push(syn::parse_quote!(#ty: __ts_gen::TsGen));
		}
		generics
			.make_where_clause()
			.predicates
			.push(syn::parse_quote!(Self: ::std::marker::Send + ::std::marker::Sync + 'static));
	}
	let serialize = shape.phase_tokens(TypeGenerationPhase::Serialize, &type_name);
	let deserialize = shape.phase_tokens(TypeGenerationPhase::Deserialize, &type_name);
	let (impl_generics, _, where_clause) = generics.split_for_impl();
	let self_type = if self_type_args.is_empty() {
		quote! { #ident }
	} else {
		quote! { #ident<#(#self_type_args),*> }
	};
	let serialize_phase = TypeGenerationPhase::Serialize.type_phase_tokens();
	let deserialize_phase = TypeGenerationPhase::Deserialize.type_phase_tokens();
	let TypeGenerationTokens {
		type_ref: serialize_type_ref,
		checks: serialize_checks,
	} = serialize;
	let TypeGenerationTokens {
		type_ref: deserialize_type_ref,
		checks: deserialize_checks,
	} = deserialize;
	let type_name_lit = syn::LitStr::new(&type_name, ident.span());
	let const_values = quote! { ::std::vec![#(::std::format!("{:?}", #const_params)),*].join(",") };
	let base_key_expr = if container.concrete {
		quote! { ::std::any::type_name::<Self>() }
	} else if const_params.is_empty() {
		quote! { ::core::concat!(::core::module_path!(), "::", #type_name_lit) }
	} else {
		quote! {
			::std::format!(
				"{}<{}>",
				::core::concat!(::core::module_path!(), "::", #type_name_lit),
				#const_values
			)
		}
	};
	let type_name_expr = if const_params.is_empty() {
		quote! { #type_name_lit }
	} else {
		let const_names: Vec<_> = const_params
			.iter()
			.map(|param| param.unraw().to_string())
			.collect();
		quote! {
			__ts_gen::declarations::__internal::const_generic_export_name(
				#type_name_lit,
				&[#((#const_names, ::std::format!("{:?}", #const_params))),*],
			)
		}
	};
	let exported_params = if container.concrete {
		&[][..]
	} else {
		type_params.as_slice()
	};
	let param_names: Vec<_> = exported_params
		.iter()
		.map(|param| param.unraw().to_string())
		.collect();
	let identity = quote! {
		let (key, name) = __ts_gen::declarations::__internal::phase_identity(
			__ts_gen::TypeIdentity { registry_key: &#base_key_expr, export_name: &#type_name_expr },
			phase,
			&[#(<#exported_params as __ts_gen::TsGen>::DESERIALIZE_FIELD_PRESENCE),*],
		);
		let identity = __ts_gen::TypeIdentity { registry_key: &key, export_name: &name };
	};
	let set_docs = container_docs
		.as_deref()
		.map(|docs| quote! { .set_docs(#docs) });
	let type_ref_for = quote! {
		fn type_ref_for(phase: __ts_gen::TypePhase) -> __ts_gen::TypeRef {
			#identity
			__ts_gen::TypeRef::generic(
				identity,
				::std::vec![#(<#exported_params as __ts_gen::TsGen>::type_ref_for(phase)),*],
			)
		}
	};
	let collect_type_defs_for = quote! {
		fn collect_type_defs_for(phase: __ts_gen::TypePhase, registry: &mut __ts_gen::TypeRegistry) -> __ts_gen::Result<()> {
			registry.collect_type::<Self>(phase, |registry| {
				#identity
				match phase {
					#serialize_phase => {
						#(#serialize_checks)*
						registry.try_define(__ts_gen::TypeDef::new(identity, #serialize_type_ref)
							.set_type_params(::std::vec![#(::std::string::String::from(#param_names)),*]) #set_docs)?;
						#(#serialize_collect)*
					}
					#deserialize_phase => {
						#(#deserialize_checks)*
						registry.try_define(__ts_gen::TypeDef::new(identity, #deserialize_type_ref)
							.set_type_params(::std::vec![#(::std::string::String::from(#param_names)),*]) #set_docs)?;
						#(#deserialize_collect)*
					}
				}
				#(<#exported_params as __ts_gen::TsGen>::collect_type_defs_for(phase, registry)?;)*
				::core::result::Result::Ok(())
			})
		}
	};

	let marker_names: Vec<_> = type_params
		.iter()
		.map(|param| param.unraw().to_string())
		.collect();
	let markers = if container.concrete || type_params.is_empty() {
		quote! {}
	} else {
		quote! {
			mod __ts_gen_markers {
				use #tsgen_module as __ts_gen;
				#(
					#[derive(
						::core::clone::Clone,
						::core::marker::Copy,
						::core::fmt::Debug,
						::core::cmp::Eq,
						::core::cmp::PartialEq,
						::core::cmp::Ord,
						::core::cmp::PartialOrd,
						::core::hash::Hash,
					)]
					pub struct #symbolic_params<F>(::core::marker::PhantomData<F>);
					impl<F> ::core::default::Default for #symbolic_params<F> {
						fn default() -> Self { Self(::core::marker::PhantomData) }
					}
					impl<T: __ts_gen::TsGen + ?Sized> __ts_gen::TsGen for #symbolic_params<fn(&T)> {
						const DESERIALIZE_FIELD_PRESENCE: __ts_gen::FieldPresence =
							T::DESERIALIZE_FIELD_PRESENCE;
						fn type_ref() -> __ts_gen::TypeRef { __ts_gen::TypeRef::Parameter(::std::string::String::from(#marker_names)) }
					}
				)*
			}
		}
	};

	Ok(quote! {
		const _: () = {
		use #tsgen_module as __ts_gen;
		#markers

		impl #impl_generics __ts_gen::TsGen for #self_type #where_clause {
			#field_presence

			fn type_ref() -> __ts_gen::TypeRef {
				<Self as __ts_gen::TsGen>::type_ref_for(#serialize_phase)
			}

			fn collect_type_defs(
				registry: &mut __ts_gen::TypeRegistry,
			) -> ::std::result::Result<(), __ts_gen::Error> {
				<Self as __ts_gen::TsGen>::collect_type_defs_for(#serialize_phase, registry)
			}

			#type_ref_for

			#collect_type_defs_for
		}
		};
	})
}

pub(crate) fn type_ref_tokens(ty: &Type, phase: TypeGenerationPhase) -> TokenStream {
	let phase = phase.type_phase_tokens();
	quote! { <#ty as __ts_gen::TsGen>::type_ref_for(#phase) }
}

pub(crate) fn collect_type_defs_tokens(ty: &Type, phase: TypeGenerationPhase) -> TokenStream {
	let phase = phase.type_phase_tokens();
	quote! {
		<#ty as __ts_gen::TsGen>::collect_type_defs_for(#phase, registry)?;
	}
}

pub(crate) fn object_tokens(fields: &[TokenStream]) -> TokenStream {
	quote! { __ts_gen::TypeRef::Object(::std::vec![#(#fields),*]) }
}

pub(crate) fn required_field_tokens(name: &str, type_ref: &TokenStream) -> TokenStream {
	quote! {
		__ts_gen::FieldDef::new(
			#name,
			#type_ref,
			__ts_gen::FieldPresence::Required,
		)
	}
}

pub(crate) fn tuple_tokens(
	field_types: &[Type],
	phase: TypeGenerationPhase,
) -> TypeGenerationTokens {
	let items = field_types.iter().map(|ty| type_ref_tokens(ty, phase));
	TypeGenerationTokens {
		type_ref: quote! { __ts_gen::TypeRef::Tuple(::std::vec![#(#items),*]) },
		checks: Vec::new(),
	}
}

/// A flattened field contributes its type's object to an intersection.
/// `serde` writes nothing for a flattened `None`, so a nullable type
/// contributes either its non-null type or an empty object.
pub(crate) fn flattened_type_ref_tokens(ty: &Type, phase: TypeGenerationPhase) -> TokenStream {
	let type_ref = type_ref_tokens(ty, phase);
	quote! {
		__ts_gen::declarations::__internal::flatten_type_ref(#type_ref)
	}
}

pub(crate) fn merged_content_check_tokens(
	template_ty: &Type,
	concrete_ty: &Type,
	phase: TypeGenerationPhase,
	messages: MergedContentMessages<'_>,
) -> TokenStream {
	let template_ref = type_ref_tokens(template_ty, phase);
	let concrete_ref = type_ref_tokens(concrete_ty, phase);
	let typed_map = messages.typed_map;
	let null = match messages.null {
		Some(msg) => quote! { ::core::option::Option::Some(#msg) },
		None => quote! { ::core::option::Option::None },
	};
	let optional = match messages.optional {
		Some(msg) => quote! { ::core::option::Option::Some(#msg) },
		None => quote! { ::core::option::Option::None },
	};
	let non_object = messages.non_object;
	let nullable_param = messages.nullable_param;
	quote! {
		__ts_gen::declarations::__internal::validate_merged_content(
			#template_ref,
			#concrete_ref,
			__ts_gen::declarations::__internal::MergedContentMessages {
				typed_map: #typed_map,
				null: #null,
				optional: #optional,
				non_object: #non_object,
				nullable_param: #nullable_param,
			},
		)?;
	}
}
