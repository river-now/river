//! Type inspection and rewriting visitors for `TsGen` derive.

use syn::visit::Visit;
use syn::visit_mut::VisitMut;
use syn::{PathArguments, Type};

/// Replaces each listed lifetime with `'static`.
pub(crate) struct StaticLifetimeRewriter {
	pub(crate) lifetimes: Vec<syn::Ident>,
}

impl VisitMut for StaticLifetimeRewriter {
	fn visit_lifetime_mut(&mut self, lifetime: &mut syn::Lifetime) {
		if self.lifetimes.contains(&lifetime.ident) {
			*lifetime = syn::Lifetime::new("'static", lifetime.span());
		}
	}
}

pub(crate) struct ConcreteBounds<'a> {
	pub(crate) params: &'a [syn::Ident],
	pub(crate) types: Vec<Type>,
}

impl<'ast> Visit<'ast> for ConcreteBounds<'_> {
	fn visit_type(&mut self, ty: &'ast Type) {
		if let Type::Path(path) = ty
			&& (path.qself.is_some()
				|| (path.path.leading_colon.is_none()
					&& path
						.path
						.segments
						.first()
						.is_some_and(|first| self.params.contains(&first.ident))))
		{
			self.types.push(ty.clone());
			return;
		}
		syn::visit::visit_type(self, ty);
	}
}

pub(crate) struct SymbolicTypeRewriter<'a> {
	pub(crate) params: &'a [syn::Ident],
	pub(crate) replacements: &'a [syn::Ident],
	pub(crate) self_type: Option<Type>,
}

impl VisitMut for SymbolicTypeRewriter<'_> {
	fn visit_type_mut(&mut self, ty: &mut Type) {
		if let Type::Path(path) = ty
			&& path.qself.is_none()
		{
			if path.path.is_ident("Self")
				&& let Some(replacement) = &self.self_type
			{
				*ty = replacement.clone();
				return;
			}
			if let Some(index) = self
				.params
				.iter()
				.position(|param| path.path.is_ident(param))
			{
				let ident = &self.replacements[index];
				let param = &self.params[index];
				*ty = syn::parse_quote!(__ts_gen_markers::#ident<fn(&#param)>);
				return;
			}
		}
		syn::visit_mut::visit_type_mut(self, ty);
	}
}

struct GenericParameterFinder<'a> {
	params: &'a [syn::Ident],
	found: bool,
}

impl<'ast> Visit<'ast> for GenericParameterFinder<'_> {
	fn visit_type_path(&mut self, path: &'ast syn::TypePath) {
		if path.qself.is_none()
			&& (path.path.is_ident("Self")
				|| self.params.iter().any(|param| path.path.is_ident(param)))
		{
			self.found = true;
		}
		syn::visit::visit_type_path(self, path);
	}
}

pub(crate) struct GenericProjectionFinder<'a> {
	pub(crate) params: &'a [syn::Ident],
	pub(crate) found: bool,
}

impl<'ast> Visit<'ast> for GenericProjectionFinder<'_> {
	fn visit_type_path(&mut self, path: &'ast syn::TypePath) {
		let mut parameters = GenericParameterFinder {
			params: self.params,
			found: false,
		};
		parameters.visit_type_path(path);
		if (path.qself.is_some() && parameters.found)
			|| (path.qself.is_none()
				&& path.path.leading_colon.is_none()
				&& path.path.segments.len() > 1
				&& path
					.path
					.segments
					.first()
					.is_some_and(|first| self.params.contains(&first.ident)))
		{
			self.found = true;
		}
		syn::visit::visit_type_path(self, path);
	}
}

pub(crate) fn path_segments_match(path: &syn::Path, candidates: &[&[&str]]) -> bool {
	let len = path.segments.len();
	candidates.iter().any(|candidate| {
		if candidate.len() != len {
			return false;
		}
		if len == 1 && path.leading_colon.is_some() {
			return false;
		}
		path.segments
			.iter()
			.zip(*candidate)
			.enumerate()
			.all(|(index, (segment, expected))| {
				segment.ident == *expected
					&& (index + 1 == len || matches!(segment.arguments, PathArguments::None))
			})
	})
}
