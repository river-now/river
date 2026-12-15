//! Parsing for `#[serde(...)]`, `#[tsgen(...)]`, and `#[doc = "..."]` attributes.

use proc_macro2::Span;
use syn::PathArguments;
use syn::spanned::Spanned;

use crate::codegen::TypeGenerationPhase;
use crate::contract::{
	ATTR_DOC, ATTR_SERDE, ATTR_TSGEN, SERDE_CONTENT, SERDE_DEFAULT, SERDE_DENY_UNKNOWN_FIELDS,
	SERDE_DESERIALIZE, SERDE_DESERIALIZE_WITH, SERDE_FLATTEN, SERDE_RENAME, SERDE_RENAME_ALL,
	SERDE_RENAME_ALL_FIELDS, SERDE_SERIALIZE, SERDE_SERIALIZE_WITH, SERDE_SKIP,
	SERDE_SKIP_DESERIALIZING, SERDE_SKIP_SERIALIZING, SERDE_SKIP_SERIALIZING_IF, SERDE_TAG,
	SERDE_TRANSPARENT, SERDE_UNTAGGED, SERDE_WITH, TSGEN_CONCRETE,
};
use crate::rename::{RenameRule, parse_rename_rule};
use crate::shape::EnumRepresentation;
use crate::type_analysis::path_segments_match;

#[derive(Default)]
pub(crate) struct ContainerAttrs {
	pub(crate) concrete: bool,
	pub(crate) rename_all: PhaseRenameRules,
	pub(crate) rename_all_fields: PhaseRenameRules,
	rename_all_fields_span: Option<Span>,
	pub(crate) default: Option<Span>,
	pub(crate) transparent: Option<Span>,
	tag: Option<syn::LitStr>,
	content: Option<syn::LitStr>,
	untagged: Option<Span>,
}

impl ContainerAttrs {
	pub(crate) fn from_attrs(attrs: &[syn::Attribute]) -> syn::Result<Self> {
		let mut out = Self::default();
		let mut container_rename = PhaseNames::default();
		let mut deny_unknown_fields = false;
		for attr in attrs.iter().filter(|attr| attr.path().is_ident(ATTR_TSGEN)) {
			attr.parse_nested_meta(|meta| {
				if meta.path.is_ident(TSGEN_CONCRETE) {
					if out.concrete {
						return Err(meta.error("duplicate tsgen attribute `concrete`"));
					}
					out.concrete = true;
					Ok(())
				} else {
					Err(meta.error("unsupported tsgen attribute; expected concrete"))
				}
			})?;
		}
		for attr in attrs.iter().filter(|attr| attr.path().is_ident(ATTR_SERDE)) {
			attr.parse_nested_meta(|meta| {
				if meta.path.is_ident(SERDE_RENAME_ALL) {
					out.rename_all.merge(
						parse_rename_all(&meta)?,
						"serde rename_all rule",
						&meta.path,
					)?;
					return Ok(());
				}
				if meta.path.is_ident(SERDE_RENAME_ALL_FIELDS) {
					out.rename_all_fields.merge(
						parse_rename_all(&meta)?,
						"serde rename_all rule",
						&meta.path,
					)?;
					out.rename_all_fields_span = Some(meta.path.span());
					return Ok(());
				}
				if meta.path.is_ident(SERDE_TRANSPARENT) {
					if out.transparent.is_some() {
						return Err(meta.error("duplicate serde attribute `transparent`"));
					}
					out.transparent = Some(meta.path.span());
					return Ok(());
				}
				if meta.path.is_ident(SERDE_RENAME) {
					container_rename.merge(
						parse_phase_names(&meta)?,
						"serde attribute `rename`",
						&meta.path,
					)?;
					return Ok(());
				}
				if meta.path.is_ident(SERDE_DEFAULT) {
					if out.default.is_some() {
						return Err(meta.error("duplicate serde attribute `default`"));
					}
					if meta.input.peek(syn::Token![=]) {
						let value = meta.value()?;
						let _: syn::LitStr = value.parse()?;
					}
					out.default = Some(meta.path.span());
					return Ok(());
				}
				if meta.path.is_ident(SERDE_TAG) {
					if out.tag.is_some() {
						return Err(meta.error("duplicate serde attribute `tag`"));
					}
					out.tag = Some(meta.value()?.parse()?);
					return Ok(());
				}
				if meta.path.is_ident(SERDE_CONTENT) {
					if out.content.is_some() {
						return Err(meta.error("duplicate serde attribute `content`"));
					}
					out.content = Some(meta.value()?.parse()?);
					return Ok(());
				}
				if meta.path.is_ident(SERDE_UNTAGGED) {
					if out.untagged.is_some() {
						return Err(meta.error("duplicate serde attribute `untagged`"));
					}
					out.untagged = Some(meta.path.span());
					return Ok(());
				}
				if meta.path.is_ident(SERDE_DENY_UNKNOWN_FIELDS) {
					if deny_unknown_fields {
						return Err(meta.error("duplicate serde attribute `deny_unknown_fields`"));
					}
					deny_unknown_fields = true;
					// This attribute makes decoding stricter without changing the
					// fields or the TypeScript value types that the decoder accepts.
					return Ok(());
				}
				Err(meta.error(
					"unsupported serde container attribute for TsGen derive; the derive supports rename, rename_all, rename_all_fields, default, transparent, tag, content, untagged, and deny_unknown_fields, and a type with another serde container attribute needs a manual TsGen implementation",
				))
			})?;
		}
		Ok(out)
	}

	pub(crate) fn reject_enum_attrs(&self) -> syn::Result<()> {
		if let Some(tag) = &self.tag {
			return Err(syn::Error::new_spanned(
				tag,
				"TsGen derive does not support serde(tag) on a struct; use a manual TsGen implementation",
			));
		}
		if let Some(content) = &self.content {
			return Err(syn::Error::new_spanned(
				content,
				"serde(content) can only be used on enums",
			));
		}
		if let Some(span) = self.untagged {
			return Err(syn::Error::new(
				span,
				"serde(untagged) can only be used on enums",
			));
		}
		if let Some(span) = self.rename_all_fields_span {
			return Err(syn::Error::new(
				span,
				"serde(rename_all_fields) can only be used on enums",
			));
		}
		Ok(())
	}

	pub(crate) fn reject_struct_attrs(&self) -> syn::Result<()> {
		if let Some(span) = self.default {
			return Err(syn::Error::new(
				span,
				"serde(default) can only be used on structs",
			));
		}
		if let Some(span) = self.transparent {
			return Err(syn::Error::new(
				span,
				"serde(transparent) can only be used on structs",
			));
		}
		Ok(())
	}

	pub(crate) fn enum_representation(&self) -> syn::Result<EnumRepresentation> {
		match (&self.tag, &self.content, self.untagged) {
			(None, None, None) => Ok(EnumRepresentation::External),
			(Some(tag), None, None) => Ok(EnumRepresentation::Internal { tag: tag.value() }),
			(Some(tag), Some(content), None) => {
				if tag.value() == content.value() {
					return Err(syn::Error::new_spanned(
						content,
						"serde(tag) and serde(content) must name different fields",
					));
				}
				Ok(EnumRepresentation::Adjacent {
					tag: tag.value(),
					content: content.value(),
				})
			}
			(None, None, Some(_)) => Ok(EnumRepresentation::Untagged),
			(None, Some(content), None) => Err(syn::Error::new_spanned(
				content,
				"serde(content) requires serde(tag)",
			)),
			(_, _, Some(span)) => Err(syn::Error::new(
				span,
				"an untagged enum cannot have serde(tag) or serde(content)",
			)),
		}
	}
}

/// What the derive macro reads from a field's `skip_serializing_if` predicate.
#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(crate) enum SkipSerializingIf {
	/// The field has no predicate, so the serialize phase always writes the field.
	#[default]
	Never,
	/// The predicate's path ends in `Option::is_none`, so the serialize phase writes an
	/// `Option` field only for `Some`.
	OptionIsNone,
	/// Another predicate, which the derive macro does not evaluate.
	OtherPredicate,
}

impl SkipSerializingIf {
	fn from_predicate(predicate: &syn::LitStr) -> Self {
		let is_standard_option_is_none = predicate.parse::<syn::Path>().is_ok_and(|path| {
			let last_is_plain = path
				.segments
				.last()
				.is_some_and(|segment| matches!(segment.arguments, PathArguments::None));
			let not_rooted_two_segment =
				!(path.segments.len() == 2 && path.leading_colon.is_some());
			last_is_plain
				&& not_rooted_two_segment
				&& path_segments_match(
					&path,
					&[
						&["Option", "is_none"],
						&["std", "option", "Option", "is_none"],
						&["core", "option", "Option", "is_none"],
					],
				)
		});
		if is_standard_option_is_none {
			Self::OptionIsNone
		} else {
			Self::OtherPredicate
		}
	}
}

#[derive(Default)]
pub(crate) struct FieldAttrs {
	pub(crate) rename: PhaseNames,
	pub(crate) skips: Skips,
	pub(crate) skip_serializing_if: SkipSerializingIf,
	pub(crate) default: bool,
	pub(crate) flatten: bool,
}

impl FieldAttrs {
	pub(crate) fn from_attrs(attrs: &[syn::Attribute]) -> syn::Result<Self> {
		reject_tsgen_attrs(attrs, "a field")?;
		let mut out = Self::default();
		for attr in attrs.iter().filter(|attr| attr.path().is_ident(ATTR_SERDE)) {
			attr.parse_nested_meta(|meta| {
				if meta.path.is_ident(SERDE_RENAME) {
					out.rename.merge(
						parse_phase_names(&meta)?,
						"serde attribute `rename`",
						&meta.path,
					)?;
					return Ok(());
				}
				if out.skips.parse(&meta)? {
					return Ok(());
				}
				if meta.path.is_ident(SERDE_SKIP_SERIALIZING_IF) {
					if out.skip_serializing_if != SkipSerializingIf::Never {
						return Err(meta.error("duplicate serde attribute `skip_serializing_if`"));
					}
					let value = meta.value()?;
					let predicate: syn::LitStr = value.parse()?;
					out.skip_serializing_if = SkipSerializingIf::from_predicate(&predicate);
					return Ok(());
				}
				if meta.path.is_ident(SERDE_DEFAULT) {
					if out.default {
						return Err(meta.error("duplicate serde attribute `default`"));
					}
					if meta.input.peek(syn::Token![=]) {
						let value = meta.value()?;
						let _: syn::LitStr = value.parse()?;
					}
					out.default = true;
					return Ok(());
				}
				if meta.path.is_ident(SERDE_FLATTEN) {
					if out.flatten {
						return Err(meta.error("duplicate serde attribute `flatten`"));
					}
					out.flatten = true;
					return Ok(());
				}
				if meta.path.is_ident(SERDE_SERIALIZE_WITH)
					|| meta.path.is_ident(SERDE_DESERIALIZE_WITH)
					|| meta.path.is_ident(SERDE_WITH)
				{
					return Err(meta.error(
						"custom serde codecs are not supported by TsGen derive; use a manual TsGen implementation",
					));
				}
				Err(meta.error(
					"unsupported serde field attribute for TsGen derive; the derive supports rename, skip, skip_serializing, skip_deserializing, skip_serializing_if, default, and flatten, and a type with another serde field attribute needs a manual TsGen implementation",
				))
			})?;
		}
		Ok(out)
	}
}

#[derive(Default)]
pub(crate) struct VariantAttrs {
	pub(crate) rename: PhaseNames,
	/// Rules for the fields of a struct variant.
	pub(crate) rename_all: PhaseRenameRules,
	pub(crate) skips: Skips,
}

impl VariantAttrs {
	pub(crate) fn from_attrs(attrs: &[syn::Attribute]) -> syn::Result<Self> {
		reject_tsgen_attrs(attrs, "an enum variant")?;
		let mut out = Self::default();
		for attr in attrs.iter().filter(|attr| attr.path().is_ident(ATTR_SERDE)) {
			attr.parse_nested_meta(|meta| {
				if meta.path.is_ident(SERDE_RENAME) {
					out.rename.merge(
						parse_phase_names(&meta)?,
						"serde attribute `rename`",
						&meta.path,
					)?;
					return Ok(());
				}
				if meta.path.is_ident(SERDE_RENAME_ALL) {
					out.rename_all.merge(
						parse_rename_all(&meta)?,
						"serde rename_all rule",
						&meta.path,
					)?;
					return Ok(());
				}
				if out.skips.parse(&meta)? {
					return Ok(());
				}
				Err(meta.error(
					"unsupported serde enum variant attribute for TsGen derive; the derive supports rename, rename_all, skip, skip_serializing, and skip_deserializing, and a type with another serde variant attribute needs a manual TsGen implementation",
				))
			})?;
		}
		Ok(out)
	}
}

/// Rejects `#[tsgen(...)]` on `position`, such as a field, given that the
/// derive macro reads `tsgen` attributes only on the type that derives `TsGen`.
fn reject_tsgen_attrs(attrs: &[syn::Attribute], position: &str) -> syn::Result<()> {
	match attrs.iter().find(|attr| attr.path().is_ident(ATTR_TSGEN)) {
		Some(attr) => Err(syn::Error::new_spanned(
			attr,
			format!(
				"#[tsgen(...)] is accepted only on the type that derives TsGen, not on {position}"
			),
		)),
		None => Ok(()),
	}
}

/// `#[serde(skip)]`, `#[serde(skip_serializing)]`, and
/// `#[serde(skip_deserializing)]` on a field or variant.
#[derive(Default)]
pub(crate) struct Skips {
	skip: bool,
	skip_serializing: bool,
	skip_deserializing: bool,
}

impl Skips {
	/// Records `meta` and returns `Ok(true)` when it is one of the skip
	/// attributes.
	fn parse(&mut self, meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<bool> {
		let (slot, name) = if meta.path.is_ident(SERDE_SKIP) {
			(&mut self.skip, SERDE_SKIP)
		} else if meta.path.is_ident(SERDE_SKIP_SERIALIZING) {
			(&mut self.skip_serializing, SERDE_SKIP_SERIALIZING)
		} else if meta.path.is_ident(SERDE_SKIP_DESERIALIZING) {
			(&mut self.skip_deserializing, SERDE_SKIP_DESERIALIZING)
		} else {
			return Ok(false);
		};
		if *slot {
			return Err(meta.error(format!("duplicate serde attribute `{name}`")));
		}
		*slot = true;
		Ok(true)
	}

	/// Returns `true` when no skip attribute removes the field or variant
	/// from `phase`.
	pub(crate) fn retains(&self, phase: TypeGenerationPhase) -> bool {
		!self.skip
			&& match phase {
				TypeGenerationPhase::Serialize => !self.skip_serializing,
				TypeGenerationPhase::Deserialize => !self.skip_deserializing,
			}
	}
}

/// Values configured independently for the serialize and deserialize phases.
#[derive(Clone, Copy)]
pub(crate) struct PhasePair<T> {
	pub(crate) serialize: Option<T>,
	pub(crate) deserialize: Option<T>,
}

impl<T> Default for PhasePair<T> {
	fn default() -> Self {
		Self {
			serialize: None,
			deserialize: None,
		}
	}
}

impl<T> PhasePair<T> {
	fn merge(
		&mut self,
		other: Self,
		kind: &str,
		spanned: &impl quote::ToTokens,
	) -> syn::Result<()> {
		if let Some(serialize) = other.serialize {
			if self.serialize.is_some() {
				return Err(syn::Error::new_spanned(
					spanned,
					format!("duplicate {kind} for serialize"),
				));
			}
			self.serialize = Some(serialize);
		}
		if let Some(deserialize) = other.deserialize {
			if self.deserialize.is_some() {
				return Err(syn::Error::new_spanned(
					spanned,
					format!("duplicate {kind} for deserialize"),
				));
			}
			self.deserialize = Some(deserialize);
		}
		Ok(())
	}

	pub(crate) fn for_phase(self, phase: TypeGenerationPhase) -> Option<T> {
		match phase {
			TypeGenerationPhase::Serialize => self.serialize,
			TypeGenerationPhase::Deserialize => self.deserialize,
		}
	}

	/// Returns these values, with each unset phase taking its value from `fallback`.
	pub(crate) fn or(self, fallback: Self) -> Self {
		Self {
			serialize: self.serialize.or(fallback.serialize),
			deserialize: self.deserialize.or(fallback.deserialize),
		}
	}
}

/// The names from `#[serde(rename = "...")]` or
/// `#[serde(rename(serialize = "...", deserialize = "..."))]`.
pub(crate) type PhaseNames = PhasePair<String>;

impl PhaseNames {
	/// Returns the name for `phase`: the explicit name, or `rust_name` with
	/// `rule` applied by `apply`.
	pub(crate) fn resolve(
		&self,
		phase: TypeGenerationPhase,
		rust_name: &str,
		rule: Option<RenameRule>,
		apply: fn(RenameRule, &str) -> String,
	) -> String {
		let name = match phase {
			TypeGenerationPhase::Serialize => &self.serialize,
			TypeGenerationPhase::Deserialize => &self.deserialize,
		};
		name.clone().unwrap_or_else(|| {
			rule.map_or_else(|| rust_name.to_owned(), |rule| apply(rule, rust_name))
		})
	}
}

fn parse_phase_names(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<PhaseNames> {
	let (serialize, deserialize) = parse_phase_values(meta)?;
	Ok(PhaseNames {
		serialize: serialize.map(|value| value.value()),
		deserialize: deserialize.map(|value| value.value()),
	})
}

/// The rules from `#[serde(rename_all = "...")]` or
/// `#[serde(rename_all(serialize = "...", deserialize = "..."))]`, and the
/// same forms of `rename_all_fields`.
pub(crate) type PhaseRenameRules = PhasePair<RenameRule>;

fn parse_rename_all(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<PhaseRenameRules> {
	let (serialize, deserialize) = parse_phase_values(meta)?;
	Ok(PhaseRenameRules {
		serialize: serialize.as_ref().map(parse_rename_rule).transpose()?,
		deserialize: deserialize.as_ref().map(parse_rename_rule).transpose()?,
	})
}

/// Parses `name = "..."`, which applies to both phases, or
/// `name(serialize = "...", deserialize = "...")`.
fn parse_phase_values(
	meta: &syn::meta::ParseNestedMeta<'_>,
) -> syn::Result<(Option<syn::LitStr>, Option<syn::LitStr>)> {
	if meta.input.peek(syn::Token![=]) {
		let value: syn::LitStr = meta.value()?.parse()?;
		return Ok((Some(value.clone()), Some(value)));
	}
	let mut serialize = None;
	let mut deserialize = None;
	meta.parse_nested_meta(|nested| {
		let value: syn::LitStr = nested.value()?.parse()?;
		if nested.path.is_ident(SERDE_SERIALIZE) {
			if serialize.is_some() {
				return Err(nested.error("duplicate serde phase `serialize`"));
			}
			serialize = Some(value);
			return Ok(());
		}
		if nested.path.is_ident(SERDE_DESERIALIZE) {
			if deserialize.is_some() {
				return Err(nested.error("duplicate serde phase `deserialize`"));
			}
			deserialize = Some(value);
			return Ok(());
		}
		Err(nested.error("unsupported serde phase for TsGen derive"))
	})?;
	if serialize.is_none() && deserialize.is_none() {
		return Err(meta.error("expected serialize or deserialize phase"));
	}
	Ok((serialize, deserialize))
}

/// Collect every `#[doc = "..."]` attribute into one documentation string.
///
/// A Rust `///` comment desugars to `#[doc = "..."]` with a leading space on
/// each line. This function removes that space from each line, joins the
/// lines with newlines, and returns `None` for empty or whitespace-only
/// documentation.
pub(crate) fn collect_doc_comment(attrs: &[syn::Attribute]) -> Option<String> {
	let mut lines = Vec::new();
	for attr in attrs {
		if !attr.path().is_ident(ATTR_DOC) {
			continue;
		}
		let syn::Meta::NameValue(meta) = &attr.meta else {
			continue;
		};
		let syn::Expr::Lit(syn::ExprLit {
			lit: syn::Lit::Str(lit),
			..
		}) = &meta.value
		else {
			continue;
		};
		let value = lit.value();
		let trimmed = value.strip_prefix(' ').unwrap_or(&value);
		lines.push(trimmed.to_owned());
	}
	if lines.is_empty() {
		return None;
	}
	let joined = lines.join("\n");
	if joined.trim().is_empty() {
		None
	} else {
		Some(joined)
	}
}
