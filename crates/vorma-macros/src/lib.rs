//! Correctness macros for typed Vorma declarations.
//!
//! This crate is an internal implementation crate of `vorma`. Application
//! developers should depend on `vorma` instead of depending on this crate
//! directly.

#![deny(missing_docs)]
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use primitives_rs::path_matcher::Segment;
use proc_macro2::Span;
use quote::quote;
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{Attribute, Ident, LitStr, Token, Type, Visibility, braced, parse_macro_input};
use vorma_contract::contract::CARGO_MANIFEST_DIR_ENV;
use vorma_contract::{compile_api_pattern, compile_view_pattern};

const SEARCH_OPTION_KEYWORD: &str = "search";
const SPLAT_FIELD_NAME: &str = "splat_values";

struct PublicAssetDeclaration {
	visibility: Visibility,
	name: Ident,
	root: LitStr,
	files: Vec<(Ident, LitStr)>,
}

impl Parse for PublicAssetDeclaration {
	fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
		let visibility = input.parse()?;
		input.parse::<Token![struct]>()?;
		let name = input.parse()?;
		input.parse::<Token![=]>()?;
		let root = input.parse()?;
		let entries;
		braced!(entries in input);
		let mut files = Vec::new();
		while !entries.is_empty() {
			let item = entries.parse()?;
			entries.parse::<Token![=]>()?;
			files.push((item, entries.parse()?));
			if !entries.is_empty() {
				entries.parse::<Token![,]>()?;
			}
		}
		if files.is_empty() {
			return Err(input.error("declare one or more public asset references"));
		}
		Ok(Self {
			visibility,
			name,
			root,
			files,
		})
	}
}

/// Declare references relative to a public directory in the server's package.
/// The directory resolves from `CARGO_MANIFEST_DIR`. Register the group on
/// the app with `.public_assets(Icons)` and resolve individual references
/// with `ctx.static_public_assets.url(Icons::FAVICON)`.
///
/// ```text
/// vorma::public_assets! {
///     pub struct Icons = "../public" {
///         FAVICON = "favicon.svg",
///         ADD = "icons/add.svg",
///     }
/// }
/// ```
#[proc_macro]
pub fn public_assets(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
	let declaration = parse_macro_input!(input as PublicAssetDeclaration);
	expand_public_assets(declaration)
		.unwrap_or_else(syn::Error::into_compile_error)
		.into()
}

fn expand_public_assets(
	declaration: PublicAssetDeclaration,
) -> syn::Result<proc_macro2::TokenStream> {
	let PublicAssetDeclaration {
		visibility,
		name,
		root,
		files,
	} = declaration;
	let root_path = std::path::PathBuf::from(root.value());
	if root_path.as_os_str().is_empty() || root_path.is_absolute() {
		return Err(syn::Error::new(
			root.span(),
			"expected a directory relative to the Cargo manifest",
		));
	}
	let manifest = std::env::var_os(CARGO_MANIFEST_DIR_ENV)
		.ok_or_else(|| syn::Error::new(root.span(), "Cargo manifest directory is missing"))?;
	let directory = std::path::PathBuf::from(manifest)
		.join(&root_path)
		.canonicalize()
		.map_err(|error| {
			syn::Error::new(
				root.span(),
				format!("invalid public asset directory: {error}"),
			)
		})?;
	let count = files.len();
	let mut constants = Vec::new();
	let mut checks = Vec::new();
	let mut names = Vec::new();
	for (item, path) in files {
		let source = path.value();
		if !vorma_contract::contract::is_valid_published_file_name(&source)
			|| source
				.split('/')
				.any(|component| !vorma_contract::contract::is_public_asset_component(component))
		{
			return Err(syn::Error::new(
				path.span(),
				"invalid relative public asset name",
			));
		}
		let invalid = |error: std::io::Error| {
			syn::Error::new(
				path.span(),
				format!("cannot read public asset {source:?}: {error}"),
			)
		};
		let file = directory.join(&source).canonicalize().map_err(invalid)?;
		if !file.strip_prefix(&directory).is_ok_and(|relative| {
			relative.iter().all(|part| {
				part.to_str()
					.is_some_and(vorma_contract::contract::is_public_asset_component)
			})
		}) {
			return Err(syn::Error::new(
				path.span(),
				"asset resolves outside the public directory or to a private file",
			));
		}
		if !std::fs::metadata(&file).map_err(invalid)?.is_file() {
			return Err(syn::Error::new(
				path.span(),
				format!("expected a regular public asset file at {source:?}"),
			));
		}
		let digest =
			vorma_contract::contract::public_asset_digest(&std::fs::read(file).map_err(invalid)?);
		// A procedural macro read alone produces no Cargo dependency edge.
		// Ask rustc for the length so that its depfile tracks edits and deletions
		// without retaining asset bytes in the runtime executable.
		checks.push(quote! {
			const _: ::core::primitive::usize = ::core::include_bytes!(
				::core::concat!(::core::env!(#CARGO_MANIFEST_DIR_ENV), "/", #root, "/", #path)
			).len();
		});
		constants.push(quote! {
			#[doc = ::core::concat!("Required public asset ", #path)]
			pub const #item: ::vorma::PublicAsset = ::vorma::__internal::checked_public_asset(
				#path, ::vorma::__internal::PublicAssetDigest(#digest),
			);
		});
		names.push(item);
	}
	Ok(quote! {
		#(#checks)*
		#[doc = ::core::concat!("Required public asset references under ", #root)]
		#visibility struct #name;
		impl #name { #(#constants)* }
		impl ::std::iter::IntoIterator for #name{
			type Item=::vorma::PublicAsset;
			type IntoIter=::std::array::IntoIter<Self::Item,#count>;
			fn into_iter(self)->Self::IntoIter{
				::std::iter::IntoIterator::into_iter([#(Self::#names),*])
			}
		}
	})
}

struct TypedParamField {
	name: Ident,
	ty: Type,
}

impl Parse for TypedParamField {
	fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
		let name: Ident = input.parse()?;
		input.parse::<Token![:]>()?;
		let ty: Type = input.parse()?;
		Ok(Self { name, ty })
	}
}

struct PatternDeclaration {
	attrs: Vec<Attribute>,
	visibility: Visibility,
	name: Ident,
	pattern: LitStr,
	typed_params: Vec<TypedParamField>,
	search_option: Option<(Span, Type)>,
}

impl Parse for PatternDeclaration {
	fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
		let attrs = input.call(Attribute::parse_outer)?;
		let visibility = input.parse()?;
		input.parse::<Token![struct]>()?;
		let name = input.parse()?;
		input.parse::<Token![=]>()?;
		let pattern = input.parse()?;
		let mut typed_params = Vec::new();
		if input.peek(syn::token::Brace) {
			let content;
			braced!(content in input);
			let fields: Punctuated<TypedParamField, Token![,]> =
				content.parse_terminated(TypedParamField::parse, Token![,])?;
			typed_params = fields.into_iter().collect();
		}
		let mut search_option = None;
		if input.peek(Token![,]) {
			input.parse::<Token![,]>()?;
			let keyword: Ident = input.parse()?;
			if keyword != SEARCH_OPTION_KEYWORD {
				return Err(syn::Error::new(
					keyword.span(),
					format!("expected `{SEARCH_OPTION_KEYWORD} = <Type>` after `,`"),
				));
			}
			input.parse::<Token![=]>()?;
			search_option = Some((keyword.span(), input.parse()?));
		}
		if input.peek(Token![;]) {
			input.parse::<Token![;]>()?;
		}
		Ok(Self {
			attrs,
			visibility,
			name,
			pattern,
			typed_params,
			search_option,
		})
	}
}

/// Declares a view pattern and the struct of its params.
///
/// `vorma::view_pattern!(pub struct UserParams = "/users/:user_id");` checks the
/// pattern and generates `pub struct UserParams { pub user_id: String }` and
/// `UserParams::PATTERN`. For a pattern that ends in a splat, the struct also
/// has the field `splat_values: Vec<String>`. The struct derives `Clone`,
/// `Debug`, `PartialEq`, `Eq`, and `Hash`, and attributes written before
/// `struct`, such as doc comments and further derives, apply to it.
/// `vorma::PageTarget::new` accepts the struct.
///
/// Vorma decodes each matched segment before it reaches the struct, so a
/// param or a splat value can contain `/` (from `%2F`) and other characters
/// that a path segment would not spell. An application must not use a param or a
/// splat value as a file path without checking it.
#[proc_macro]
pub fn view_pattern(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
	let declaration = parse_macro_input!(input as PatternDeclaration);
	expand(declaration, PatternKind::View)
		.unwrap_or_else(syn::Error::into_compile_error)
		.into()
}

/// Declares an API pattern and the struct of its params.
///
/// `vorma::api_pattern!(pub struct UserApiParams = "/api/users/:user_id");`
/// checks the pattern and generates
/// `pub struct UserApiParams { pub user_id: String }` and
/// `UserApiParams::PATTERN`. For a pattern that ends in a splat, the
/// struct also has the field `splat_values: Vec<String>`. The struct derives
/// `Clone`, `Debug`, `PartialEq`, `Eq`, and `Hash`, and attributes written
/// before `struct`, such as doc comments and further derives, apply to it. One
/// struct serves every endpoint with the pattern, whatever its method.
/// `vorma::ApiEndpointTarget::new` accepts the struct.
///
/// Vorma decodes each matched segment before it reaches the struct, so a
/// param or a splat value can contain `/` (from `%2F`) and other characters
/// that a path segment would not spell. An application must not use a param or a
/// splat value as a file path without checking it.
#[proc_macro]
pub fn api_pattern(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
	let declaration = parse_macro_input!(input as PatternDeclaration);
	expand(declaration, PatternKind::ApiEndpoint)
		.unwrap_or_else(syn::Error::into_compile_error)
		.into()
}

#[derive(Clone, Copy)]
enum PatternKind {
	View,
	ApiEndpoint,
}

fn to_field_ident(name: &str, span: Span) -> syn::Result<Ident> {
	if name == SPLAT_FIELD_NAME {
		return Err(syn::Error::new(
			span,
			format!(
				"the parameter name `{SPLAT_FIELD_NAME}` is reserved for the splat field; rename the parameter"
			),
		));
	}
	let refused = matches!(name, "self" | "Self" | "super" | "crate" | "_");
	if refused || syn::parse_str::<Ident>(&format!("r#{name}")).is_err() {
		return Err(syn::Error::new(
			span,
			format!("the parameter name {name:?} cannot be a Rust field name"),
		));
	}
	Ok(Ident::new_raw(name, span))
}

fn expand(
	declaration: PatternDeclaration,
	kind: PatternKind,
) -> syn::Result<proc_macro2::TokenStream> {
	let PatternDeclaration {
		attrs,
		visibility,
		name,
		pattern,
		typed_params,
		search_option,
	} = declaration;
	if matches!(kind, PatternKind::ApiEndpoint)
		&& let Some((search_span, _)) = &search_option
	{
		return Err(syn::Error::new(
			*search_span,
			format!(
				"`{SEARCH_OPTION_KEYWORD} = <Type>` is supported on `view_pattern!` declarations only"
			),
		));
	}
	let search_type = search_option.map(|(_, ty)| ty);
	let span = pattern.span();
	let compiled = match kind {
		PatternKind::View => compile_view_pattern(&pattern.value()).map(|p| p.into_pattern()),
		PatternKind::ApiEndpoint => compile_api_pattern(&pattern.value()).map(|p| p.into_pattern()),
	}
	.map_err(|message| syn::Error::new(span, message))?;
	let mut param_names = Vec::new();
	let mut param_fields = Vec::new();
	let mut has_splat = false;
	for segment in compiled.segments() {
		match segment {
			Segment::Dynamic { param_name } => {
				param_fields.push(to_field_ident(param_name, span)?);
				param_names.push(param_name.clone());
			}
			Segment::Splat => has_splat = true,
			Segment::Static { .. } | Segment::Index => {}
		}
	}
	let mut typed_map: BTreeMap<String, Type> = BTreeMap::new();
	for typed_field in typed_params {
		let raw_name = typed_field.name.to_string();
		let normalized = raw_name.strip_prefix("r#").unwrap_or(&raw_name).to_owned();
		if !param_names.contains(&normalized) {
			return Err(syn::Error::new(
				typed_field.name.span(),
				format!(
					"typed parameter `{normalized}` is not declared in pattern `{}`",
					pattern.value()
				),
			));
		}
		if typed_map
			.insert(normalized.clone(), typed_field.ty)
			.is_some()
		{
			return Err(syn::Error::new(
				typed_field.name.span(),
				format!("typed parameter `{normalized}` is declared more than once"),
			));
		}
	}

	let mut field_defs = Vec::with_capacity(param_names.len());
	let mut take_fields = Vec::with_capacity(param_names.len());
	let mut into_pairs = Vec::with_capacity(param_names.len());
	for (param_name, field_ident) in param_names.iter().zip(param_fields.iter()) {
		if let Some(ty) = typed_map.get(param_name) {
			field_defs.push(quote! {
				#[doc = ::core::concat!("The decoded and parsed `", #param_name, "` parameter.")]
				pub #field_ident: #ty,
			});
			take_fields.push(quote! {
				#field_ident: decoded_match.take_parsed_param::<#ty>(#param_name)?,
			});
			into_pairs.push(quote! {
				(::std::string::String::from(#param_name), ::std::string::ToString::to_string(&self.#field_ident)),
			});
		} else {
			field_defs.push(quote! {
				#[doc = ::core::concat!("The decoded `", #param_name, "` parameter. It can contain `/`, so it is not safe to use as a file path without checking.")]
				pub #field_ident: ::std::string::String,
			});
			take_fields.push(quote! {
				#field_ident: decoded_match.take_param(#param_name)?,
			});
			into_pairs.push(quote! {
				(::std::string::String::from(#param_name), self.#field_ident),
			});
		}
	}

	let (params_trait, pattern_description) = match kind {
		PatternKind::View => (quote!(::vorma::ViewPatternParams), "view pattern"),
		PatternKind::ApiEndpoint => (quote!(::vorma::ApiPatternParams), "API pattern"),
	};
	let splat_ident = Ident::new(SPLAT_FIELD_NAME, span);
	let splat_field = has_splat.then(|| {
		quote! {
			#[doc = "The path segments that the splat matched, decoded. A value can contain `/`, so it is not safe to use as a file path without checking."]
			pub #splat_ident: ::std::vec::Vec<::std::string::String>,
		}
	});
	let take_splat = has_splat.then(|| quote!(#splat_ident: decoded_match.take_splat_values(),));
	let give_splat = if has_splat {
		quote!(self.#splat_ident)
	} else {
		quote!(::std::vec::Vec::new())
	};
	let into_decoded_match = quote! {
		fn into_decoded_match(self) -> ::vorma::__internal::DecodedMatch {
			::vorma::__internal::DecodedMatch::new(
				::std::vec![#(#into_pairs)*],
				#give_splat,
			)
		}
	};
	let search_impl = search_type.map(|search_ty| {
		quote! {
			impl ::vorma::ViewPatternSearch for #name {
				type Search = #search_ty;
			}
		}
	});
	Ok(quote! {
		#[derive(
			::core::clone::Clone,
			::core::fmt::Debug,
			::core::cmp::PartialEq,
			::core::cmp::Eq,
			::core::hash::Hash,
		)]
		#[doc = ::core::concat!("The params of the ", #pattern_description, " `", #pattern, "`.")]
		#(#attrs)*
		#visibility struct #name {
			#(#field_defs)*
			#splat_field
		}

		impl #name {
			#[doc = ::core::concat!("The pattern `", #pattern, "`.")]
			pub const PATTERN: &'static str = #pattern;
		}

		impl #params_trait for #name {
			const PATTERN: &'static str = #pattern;

			fn from_decoded_match(
				mut decoded_match: ::vorma::__internal::DecodedMatch,
			) -> ::std::result::Result<Self, ::vorma::ParamDecodeError> {
				let _ = &mut decoded_match;
				::std::result::Result::Ok(Self {
					#(#take_fields)*
					#take_splat
				})
			}

			#into_decoded_match
		}

		#search_impl
	})
}

/// Derive the TypeScript generation trait for a serializable Rust type.
///
/// This is the `primitives-rs` `TsGen` derive with generated code that reaches
/// the runtime through `::vorma::tsgen`, so an application that depends only on
/// `vorma` can use it. `vorma` re-exports it as `vorma::TsGen`, together with
/// the trait. The derive reads the `serde` attributes of the type and supports
/// the same shapes and attributes as `primitives_rs::tsgen::TsGen`, which
/// documents them.
#[proc_macro_derive(TsGen, attributes(serde, tsgen))]
pub fn derive_ts_gen(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
	primitives_rs_macros_core::expand_ts_gen(input.into(), &quote! { ::vorma::tsgen })
		.unwrap_or_else(|err| err)
		.into()
}
