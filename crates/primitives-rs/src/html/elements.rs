//! HTML construction with context-specific escaping and explicit raw-content forms.
//!
//! Ordinary strings are text. JavaScript, CSS, HTML, and URLs with other than the
//! supported schemes require
//! a matching `DangerousRaw*` form. An SVG animation that targets a URL
//! attribute also requires `DangerousRawUrl`. These forms deliberately bypass
//! content checks. Attribute values still receive quotation and escaping,
//! and the source of a `<style>` element still cannot end its element.
//!
//! Attribute sets preserve explicit removals and merge in caller-selected order.
//! No document contribution, head identity, or navigation policy applies here.

use super::escaping::{
	write_escaped_attr, write_escaped_json_script, write_escaped_style, write_escaped_text,
};
use super::names::is_valid_html_name;
use crate::contract::html::{SVG_ANIMATION_ELEMENTS, TEXT_URL_SCHEMES, URL_ATTRS, VOID_ELEMENTS};
use std::fmt;

/// An attribute value.
///
/// Text is literal and receives attribute escaping. Integers convert to their
/// text. Booleans do not convert because a boolean HTML attribute is on
/// whenever it is present: a boolean attribute such as `defer` takes `""` to be
/// present or [`AttrValue::Unset`] to be removed, and an enumerated attribute
/// such as `aria-hidden` takes the text `"true"` or `"false"`. Event handler
/// attributes take
/// [`AttrValue::DangerousRawJs`], `style` takes [`AttrValue::DangerousRawCss`],
/// `srcdoc` takes [`AttrValue::DangerousRawHtml`], and a URL attribute takes
/// [`AttrValue::DangerousRawUrl`] for schemes other than HTTP, HTTPS, mailto, and tel. Relative
/// URLs need no raw form. The content of a meta refresh takes the raw URL form. The
/// `attributeName` of an SVG `set`, `animate`, `animateMotion`, or
/// `animateTransform` element takes [`AttrValue::DangerousRawUrl`] to name `href`
/// or `xlink:href` because the animation's `to`, `from`, and `values` text then
/// becomes that URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttrValue {
	/// Literal text.
	Text(String),
	/// Removes an earlier value of this attribute when attribute sets are merged.
	Unset,
	/// An authored URL or meta refresh directive, or an SVG animation
	/// `attributeName` that bypasses the check against animating a URL attribute.
	DangerousRawUrl(String),
	/// Authored JavaScript for an event handler attribute.
	DangerousRawJs(String),
	/// Authored CSS for a `style` attribute.
	DangerousRawCss(String),
	/// Authored HTML for a `srcdoc` attribute.
	DangerousRawHtml(String),
}

impl From<String> for AttrValue {
	fn from(value: String) -> Self {
		Self::Text(value)
	}
}

impl From<&str> for AttrValue {
	fn from(value: &str) -> Self {
		Self::Text(value.to_owned())
	}
}

macro_rules! integer_attr_value {
	($($integer:ty),* $(,)?) => {
		$(
			impl From<$integer> for AttrValue {
				fn from(value: $integer) -> Self {
					Self::Text(value.to_string())
				}
			}
		)*
	};
}

integer_attr_value!(i8, i16, i32, i64, isize, u8, u16, u32, u64, usize);

/// An HTML element, with the same shape at every depth.
#[derive(Clone, Debug, PartialEq)]
#[must_use]
pub struct Element {
	tag: String,
	attrs: Vec<(String, AttrValue)>,
	children: Vec<Child>,
}

impl Element {
	/// Returns the authored children.
	pub fn children(&self) -> &[Child] {
		&self.children
	}

	/// Checks output contexts and prepares this element for rendering.
	pub fn prepare(self) -> Result<PreparedElement, Error> {
		prepare_element(self, "element", ElementContext::ROOT)
	}

	/// Checks output contexts and renders this element.
	pub fn render(self) -> Result<String, Error> {
		let mut html = String::new();
		render_element_into(self, "element", ElementContext::ROOT, &mut html)?;
		Ok(html)
	}

	/// Creates an element without attributes or children.
	pub fn new(tag: impl Into<String>) -> Self {
		Self {
			tag: tag.into(),
			attrs: Vec::new(),
			children: Vec::new(),
		}
	}

	/// Sets an attribute, which replaces an earlier value of that attribute.
	pub fn set_attr(mut self, name: impl Into<String>, value: impl Into<AttrValue>) -> Self {
		self.attrs.push((name.into(), value.into()));
		self
	}

	/// Adds a child after the existing ones.
	pub fn add_child(mut self, child: impl Into<Child>) -> Self {
		self.children.push(child.into());
		self
	}

	/// Creates a `<title>` element containing `text`.
	pub fn title(text: impl Into<String>) -> Self {
		Self::new("title").add_child(text.into())
	}

	/// Creates `<meta charset="utf-8">`.
	pub fn meta_charset_utf8() -> Self {
		Self::new("meta").set_attr("charset", "utf-8")
	}

	/// Creates `<meta name="…" content="…">`.
	pub fn meta_name(name: impl Into<String>, content: impl Into<AttrValue>) -> Self {
		Self::new("meta")
			.set_attr("name", name.into())
			.set_attr("content", content)
	}

	/// Creates `<meta property="…" content="…">`.
	pub fn meta_property(property: impl Into<String>, content: impl Into<AttrValue>) -> Self {
		Self::new("meta")
			.set_attr("property", property.into())
			.set_attr("content", content)
	}

	/// Creates `<link rel="canonical" href="…">`.
	pub fn link_canonical(href: impl Into<AttrValue>) -> Self {
		Self::new("link")
			.set_attr("rel", "canonical")
			.set_attr("href", href)
	}

	/// Creates `<script type="application/ld+json">` with JSON-escaped content.
	pub fn json_ld(value: serde_json::Value) -> Self {
		Self::new("script")
			.set_attr("type", crate::contract::HTML_JSON_LD_MEDIA_TYPE)
			.add_child(Child::Json(value))
	}
}

/// A child of an HTML element: text, an element, the JSON content of a script
/// data block, complete script or style source, or markup that passes
/// through unchanged.
#[derive(Clone, Debug, PartialEq)]
pub enum Child {
	/// Text, which receives text escaping.
	Text(String),
	/// A nested element.
	Element(Element),
	/// The whole content of a `<script>` data block. The script's `type`
	/// remains an ordinary attribute.
	Json(serde_json::Value),
	/// Complete script source, valid only inside `<script>`. Inside HTML
	/// `<script>`, the renderer inserts the source verbatim. Inside foreign
	/// `<svg>` or `<math>` `<script>` (which HTML5 parses in DATA state), the
	/// renderer writes it through
	/// [`escape_text_content`](super::escaping::escape_text_content) so that
	/// tags cannot break out of foreign content while the HTML parser decodes
	/// character references back to the exact script text.
	DangerousRawJs(String),
	/// Complete stylesheet source, valid only inside `<style>`. Inside HTML
	/// `<style>`, the renderer writes it through
	/// [`escape_style_text_content`](super::escaping::escape_style_text_content)
	/// so that the source cannot end its element early and keeps its meaning as
	/// CSS. Inside foreign `<svg>` or `<math>` `<style>` (which HTML5 parses in
	/// DATA state), the renderer writes it through
	/// [`escape_text_content`](super::escaping::escape_text_content) so that
	/// tags cannot break out of foreign content while the HTML parser decodes
	/// character references back to the exact CSS text.
	DangerousRawCss(String),
	/// Markup inserted unchanged.
	DangerousRawHtml(String),
}

impl From<&str> for Child {
	fn from(value: &str) -> Self {
		Self::Text(value.to_owned())
	}
}

impl From<String> for Child {
	fn from(value: String) -> Self {
		Self::Text(value)
	}
}

impl From<Element> for Child {
	fn from(value: Element) -> Self {
		Self::Element(value)
	}
}

/// HTML content that is invalid for its output context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
	/// The path to the invalid value, such as `element.children[2]`.
	pub path: String,
	/// A description of the invalid value and its required output context.
	pub msg: String,
}

impl fmt::Display for Error {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(formatter, "{}: {}", self.path, self.msg)
	}
}

impl std::error::Error for Error {}

/// An element with checked names, attributes, and serialized children.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedElement {
	tag: String,
	/// Attribute values as text, in authored order.
	attrs: Vec<(String, String)>,
	inner_html: String,
}

impl PreparedElement {
	/// Returns the lowercase tag.
	pub fn tag(&self) -> &str {
		&self.tag
	}
	/// Returns attribute names and unescaped values in authored order.
	pub fn attrs(&self) -> &[(String, String)] {
		&self.attrs
	}
	/// Returns serialized children.
	pub fn inner_html(&self) -> &str {
		&self.inner_html
	}
	/// Serializes this element, escaping attribute values once.
	pub fn render(&self) -> String {
		render_element(self)
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AttrSetting {
	Set(String),
	Unset,
}

/// Attribute settings in first-set order. Explicit removals are retained so
/// that a later merge can remove an earlier value, and a later setting replaces
/// an earlier one in place.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attrs(Vec<(String, AttrSetting)>);

impl Attrs {
	/// Checks attributes and retains explicit removals for later composition.
	///
	/// Because the destination tag is not known when standalone attributes are
	/// parsed, `attributeName` is checked conservatively as an SVG animation
	/// target and requires [`AttrValue::DangerousRawUrl`] to name `href` or
	/// `xlink:href`. Use [`Element`] for a meta refresh so that the renderer can
	/// check its content together with its directive.
	pub fn parse(attrs: impl IntoIterator<Item = (String, AttrValue)>) -> Result<Self, Error> {
		let mut settings = Self::default();
		for (authored_name, value) in attrs {
			let name = authored_name.to_ascii_lowercase();
			let prepared = prepare_attr_value(
				ElementSite {
					scope: AttrScope::StandaloneAttrs,
					path: "attrs",
				},
				&name,
				value,
			)?;
			settings.set(name, prepared);
		}
		Ok(settings)
	}

	/// Serializes attributes, excluding explicit removals and escaping values once.
	pub fn render(&self) -> String {
		let mut html = String::new();
		write_attrs(&mut html, self.resolve());
		html
	}

	fn set(&mut self, name: String, value: AttrSetting) {
		match self.0.iter_mut().find(|(existing, _)| *existing == name) {
			Some(entry) => entry.1 = value,
			None => self.0.push((name, value)),
		}
	}

	/// Applies later settings, preserving first-set order and explicit removals.
	pub fn merge(&mut self, later: Self) {
		for (name, value) in later.0 {
			self.set(name, value);
		}
	}

	/// The resolved attributes, without removed ones.
	pub fn resolve(&self) -> impl Iterator<Item = (&str, &str)> {
		self.0.iter().filter_map(|(name, setting)| match setting {
			AttrSetting::Set(value) => Some((name.as_str(), value.as_str())),
			AttrSetting::Unset => None,
		})
	}
}

fn html_error(path: String, msg: impl Into<String>) -> Error {
	Error {
		path,
		msg: msg.into(),
	}
}

#[derive(Clone, Copy)]
enum AttrScope<'a> {
	Element(&'a str),
	MetaRefresh,
	StandaloneAttrs,
}

impl<'a> AttrScope<'a> {
	fn display_tag(self) -> &'a str {
		match self {
			Self::Element(tag) => tag,
			Self::MetaRefresh => "meta",
			Self::StandaloneAttrs => "element",
		}
	}
}

/// Where an element or standalone attribute set is: its scope and the path that messages name.
#[derive(Clone, Copy)]
struct ElementSite<'a> {
	scope: AttrScope<'a>,
	path: &'a str,
}

fn is_void_element(tag: &str) -> bool {
	VOID_ELEMENTS.contains(&tag)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RawAttrCtx {
	Url,
	Js,
	Css,
	Html,
}

impl RawAttrCtx {
	fn form_name(self) -> &'static str {
		match self {
			Self::Url => "DangerousRawUrl",
			Self::Js => "DangerousRawJs",
			Self::Css => "DangerousRawCss",
			Self::Html => "DangerousRawHtml",
		}
	}
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AttrCtx {
	Url,
	RefreshContent,
	/// The `attributeName` of an SVG animation element or standalone attribute set.
	AnimationTarget,
	Js,
	Css,
	Html,
	Text,
}

impl AttrCtx {
	fn of(scope: AttrScope<'_>, name: &str) -> Self {
		if matches!(scope, AttrScope::MetaRefresh) && name == "content" {
			Self::RefreshContent
		} else if URL_ATTRS.contains(&name) {
			Self::Url
		} else if name == "attributename"
			&& match scope {
				AttrScope::Element(tag) => SVG_ANIMATION_ELEMENTS.contains(&tag),
				AttrScope::StandaloneAttrs => true,
				AttrScope::MetaRefresh => false,
			} {
			Self::AnimationTarget
		} else if name.starts_with("on") {
			Self::Js
		} else if name == "style" {
			Self::Css
		} else if name == "srcdoc" {
			Self::Html
		} else {
			Self::Text
		}
	}

	/// The raw form that this context accepts, if any.
	fn raw_form_ctx(self) -> Option<RawAttrCtx> {
		match self {
			Self::Url | Self::RefreshContent | Self::AnimationTarget => Some(RawAttrCtx::Url),
			Self::Js => Some(RawAttrCtx::Js),
			Self::Css => Some(RawAttrCtx::Css),
			Self::Html => Some(RawAttrCtx::Html),
			Self::Text => None,
		}
	}
}

/// Checks an explicit URL scheme after the URL parser's leading control and
/// embedded tab and newline normalization. Relative references have no scheme.
fn allows_text_url(value: &str) -> bool {
	let value = value.trim_start_matches(|ch: char| ch <= ' ');
	let Some((prefix, _)) = value.split_once(':') else {
		return true;
	};
	let scheme = prefix
		.bytes()
		.filter(|b| !matches!(b, b'\t' | b'\r' | b'\n'));
	let mut chars = scheme.clone();
	if !chars.next().is_some_and(|b| b.is_ascii_alphabetic())
		|| !chars.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
	{
		return true;
	}
	TEXT_URL_SCHEMES.iter().any(|allowed| {
		scheme
			.clone()
			.map(|b| b.to_ascii_lowercase())
			.eq(allowed.bytes())
	})
}

/// Recognizes an `attributeName` value that makes an SVG animation set a URL
/// attribute: `href` or `xlink:href` in any ASCII case, after trimming ASCII
/// whitespace.
fn is_url_attr_name(value: &str) -> bool {
	let name = value.trim_ascii();
	name.eq_ignore_ascii_case("href") || name.eq_ignore_ascii_case("xlink:href")
}

/// Checks a value against its attribute context before escaping it.
fn prepare_attr_value(
	site: ElementSite<'_>,
	name: &str,
	value: AttrValue,
) -> Result<AttrSetting, Error> {
	let ElementSite { scope, path } = site;
	let element = scope.display_tag();
	let location = || format!("{path}.{name}");
	if !is_valid_html_name(name) {
		return Err(html_error(
			location(),
			format!("{name:?} is not an attribute name"),
		));
	}
	let ctx = AttrCtx::of(scope, name);
	let (form_ctx, text) = match value {
		AttrValue::Unset => return Ok(AttrSetting::Unset),
		AttrValue::Text(text) => (None, text),
		AttrValue::DangerousRawUrl(text) => (Some(RawAttrCtx::Url), text),
		AttrValue::DangerousRawJs(text) => (Some(RawAttrCtx::Js), text),
		AttrValue::DangerousRawCss(text) => (Some(RawAttrCtx::Css), text),
		AttrValue::DangerousRawHtml(text) => (Some(RawAttrCtx::Html), text),
	};
	match form_ctx {
		Some(form_ctx) if Some(form_ctx) == ctx.raw_form_ctx() => Ok(AttrSetting::Set(text)),
		Some(form_ctx) => Err(html_error(
			location(),
			format!(
				"{} is not valid for the {name} attribute of <{element}>",
				form_ctx.form_name()
			),
		)),
		None if matches!(scope, AttrScope::StandaloneAttrs)
			&& name == "http-equiv"
			&& text.eq_ignore_ascii_case("refresh") =>
		{
			Err(html_error(
				location(),
				"use a meta element to set a refresh directive and its content",
			))
		}
		None if matches!(
			ctx,
			AttrCtx::Js | AttrCtx::Css | AttrCtx::Html | AttrCtx::RefreshContent
		) =>
		{
			Err(html_error(
				location(),
				format!(
					"the {name} attribute of <{element}> takes {}, not text",
					ctx.raw_form_ctx()
						.expect("source attributes require a raw form")
						.form_name()
				),
			))
		}
		None if ctx == AttrCtx::Url && !allows_text_url(&text) => Err(html_error(
			location(),
			format!(
				"the {name} attribute of <{element}> requires DangerousRawUrl for this URL scheme"
			),
		)),
		None if ctx == AttrCtx::AnimationTarget && is_url_attr_name(&text) => Err(html_error(
			location(),
			format!(
				"the {name} attribute of <{element}> cannot name a URL attribute; use DangerousRawUrl to supply one intentionally"
			),
		)),
		None => Ok(AttrSetting::Set(text)),
	}
}

/// An element's attributes as text, in authored order, without `Unset` ones.
fn prepare_element_attrs(
	site: ElementSite<'_>,
	attrs: Vec<(String, AttrValue)>,
) -> Result<Vec<(String, String)>, Error> {
	let mut settings = Attrs::default();
	for (authored_name, value) in attrs {
		let name = authored_name.to_ascii_lowercase();
		let prepared = prepare_attr_value(site, &name, value)?;
		settings.set(name, prepared);
	}
	Ok(settings
		.0
		.into_iter()
		.filter_map(|(name, setting)| match setting {
			AttrSetting::Set(value) => Some((name, value)),
			AttrSetting::Unset => None,
		})
		.collect())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ElementNamespace {
	Html,
	ForeignSvg,
	ForeignMath,
	MathTextIntegrationPoint,
	MathAnnotationXml,
}

impl ElementNamespace {
	/// Reports whether a direct child start tag `tag` is parsed using HTML
	/// insertion rules rather than WHATWG HTML5 foreign-content rules.
	fn uses_html_rules_for_child(self, tag: &str) -> bool {
		match self {
			Self::Html => true,
			Self::MathTextIntegrationPoint => !matches!(tag, "mglyph" | "malignmark"),
			Self::MathAnnotationXml => tag == "svg",
			Self::ForeignSvg | Self::ForeignMath => false,
		}
	}

	fn child_namespace(self, tag: &str, attrs: &[(String, String)]) -> Self {
		if self.uses_html_rules_for_child(tag) {
			return match tag {
				"svg" => Self::ForeignSvg,
				"math" => Self::ForeignMath,
				_ => Self::Html,
			};
		}
		match self {
			Self::ForeignSvg => match tag {
				// WHATWG HTML5 SVG HTML integration points.
				"foreignobject" | "desc" | "title" => Self::Html,
				_ => Self::ForeignSvg,
			},
			Self::ForeignMath | Self::MathAnnotationXml | Self::MathTextIntegrationPoint => {
				match tag {
					// WHATWG HTML5 MathML text integration points.
					"mi" | "mo" | "mn" | "ms" | "mtext" => Self::MathTextIntegrationPoint,
					"annotation-xml"
						if attrs.iter().any(|(name, value)| {
							name == "encoding"
								&& (value.eq_ignore_ascii_case("text/html")
									|| value.eq_ignore_ascii_case("application/xhtml+xml"))
						}) =>
					{
						Self::Html
					}
					"annotation-xml" => Self::MathAnnotationXml,
					_ => Self::ForeignMath,
				}
			}
			Self::Html => unreachable!("HTML parent always uses HTML child rules"),
		}
	}
}

/// Reports whether a start tag triggers WHATWG HTML5 foreign-content breakout,
/// popping open SVG or MathML ancestors back to the HTML namespace.
fn is_foreign_content_breakout_start_tag(tag: &str, attrs: &[(String, String)]) -> bool {
	if matches!(
		tag,
		"b" | "big"
			| "blockquote"
			| "body"
			| "br"
			| "center"
			| "code"
			| "dd"
			| "div"
			| "dl"
			| "dt"
			| "em"
			| "embed"
			| "h1"
			| "h2"
			| "h3"
			| "h4"
			| "h5"
			| "h6"
			| "head"
			| "hr"
			| "i"
			| "img"
			| "li"
			| "listing"
			| "menu"
			| "meta"
			| "nobr"
			| "ol"
			| "p"
			| "pre"
			| "ruby"
			| "s"
			| "small"
			| "span"
			| "strong"
			| "strike"
			| "sub"
			| "sup"
			| "table"
			| "tt"
			| "u"
			| "ul"
			| "var"
	) {
		return true;
	}
	tag == "font"
		&& attrs
			.iter()
			.any(|(name, _)| matches!(name.as_str(), "color" | "face" | "size"))
}

#[derive(Clone, Copy)]
struct ElementContext {
	namespace: ElementNamespace,
	inside_noscript: bool,
}

impl ElementContext {
	const ROOT: Self = Self {
		namespace: ElementNamespace::Html,
		inside_noscript: false,
	};

	fn for_children(self, tag: &str, attrs: &[(String, String)]) -> Self {
		Self {
			namespace: self.namespace.child_namespace(tag, attrs),
			inside_noscript: self.inside_noscript
				|| (self.namespace.uses_html_rules_for_child(tag) && tag == "noscript"),
		}
	}
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ContentCtx {
	Script,
	Style,
	RawText,
	EscapableText,
	Markup,
}

impl ContentCtx {
	fn of(namespace: ElementNamespace, tag: &str) -> Self {
		if namespace.uses_html_rules_for_child(tag) {
			match tag {
				"script" => Self::Script,
				"style" => Self::Style,
				"xmp" | "iframe" | "noembed" | "noframes" => Self::RawText,
				"title" | "textarea" => Self::EscapableText,
				_ => Self::Markup,
			}
		} else {
			match tag {
				"script" => Self::Script,
				"style" => Self::Style,
				_ => Self::Markup,
			}
		}
	}
}

fn check_and_prepare_element_header(
	element_tag: String,
	element_attrs: Vec<(String, AttrValue)>,
	path: &str,
	context: ElementContext,
) -> Result<(String, Vec<(String, String)>), Error> {
	let tag = element_tag.to_ascii_lowercase();
	if !is_valid_html_name(&tag) {
		return Err(html_error(
			path.to_owned(),
			format!("{element_tag:?} is not an element name"),
		));
	}
	if context.namespace.uses_html_rules_for_child(&tag) && tag == "plaintext" {
		return Err(html_error(
			path.to_owned(),
			"<plaintext> consumes the rest of the document and has no closing tag; use DangerousRawHtml to author it explicitly",
		));
	}
	let refresh = tag == "meta"
		&& element_attrs
			.iter()
			.rev()
			.find(|(name, _)| name.eq_ignore_ascii_case("http-equiv"))
			.is_some_and(
				|(_, value)| matches!(value, AttrValue::Text(text) if text.eq_ignore_ascii_case("refresh")),
			);
	let attrs = prepare_element_attrs(
		ElementSite {
			scope: if refresh {
				AttrScope::MetaRefresh
			} else {
				AttrScope::Element(&tag)
			},
			path: &format!("{path}.attrs"),
		},
		element_attrs,
	)?;
	if !context.namespace.uses_html_rules_for_child(&tag)
		&& is_foreign_content_breakout_start_tag(&tag, &attrs)
	{
		return Err(html_error(
			path.to_owned(),
			format!(
				"<{tag}> breaks out of foreign SVG or MathML content in HTML5 parsers; place it inside an HTML integration point instead"
			),
		));
	}
	Ok((tag, attrs))
}

fn prepare_element(
	element: Element,
	path: &str,
	context: ElementContext,
) -> Result<PreparedElement, Error> {
	let (tag, attrs) = check_and_prepare_element_header(element.tag, element.attrs, path, context)?;
	let child_context = context.for_children(&tag, &attrs);
	let mut inner_html = String::new();
	render_children_into(
		&tag,
		path,
		context,
		child_context,
		element.children,
		&mut inner_html,
	)?;
	preserve_leading_newline(context, &tag, &mut inner_html, 0);
	Ok(PreparedElement {
		tag,
		attrs,
		inner_html,
	})
}

fn preserve_leading_newline(context: ElementContext, tag: &str, out: &mut String, start: usize) {
	// The HTML parser normalizes leading CR/CRLF to LF and removes one initial LF in these elements.
	if context.namespace.uses_html_rules_for_child(tag)
		&& matches!(tag, "textarea" | "pre" | "listing")
		&& out[start..].starts_with(['\n', '\r'])
	{
		out.insert(start, '\n');
	}
}

fn render_element_into(
	element: Element,
	path: &str,
	context: ElementContext,
	out: &mut String,
) -> Result<(), Error> {
	let (tag, attrs) = check_and_prepare_element_header(element.tag, element.attrs, path, context)?;
	let child_context = context.for_children(&tag, &attrs);
	out.push('<');
	out.push_str(&tag);
	write_attrs(
		out,
		attrs
			.iter()
			.map(|(name, value)| (name.as_str(), value.as_str())),
	);
	out.push('>');
	if context.namespace.uses_html_rules_for_child(&tag) && is_void_element(&tag) {
		if !element.children.is_empty() {
			return Err(html_error(
				format!("{path}.children"),
				format!("<{tag}> cannot have children"),
			));
		}
		return Ok(());
	}
	let inner_start = out.len();
	render_children_into(&tag, path, context, child_context, element.children, out)?;
	preserve_leading_newline(context, &tag, out, inner_start);
	out.push_str("</");
	out.push_str(&tag);
	out.push('>');
	Ok(())
}

/// Serializes the children of one element directly into `rendered`, checking
/// each child against the element's content context and namespace.
fn render_children_into(
	tag: &str,
	path: &str,
	context: ElementContext,
	child_context: ElementContext,
	children: Vec<Child>,
	rendered: &mut String,
) -> Result<(), Error> {
	let uses_html_rules = context.namespace.uses_html_rules_for_child(tag);
	if !children.is_empty() && uses_html_rules && is_void_element(tag) {
		return Err(html_error(
			format!("{path}.children"),
			format!("<{tag}> cannot have children"),
		));
	}
	let ctx = ContentCtx::of(context.namespace, tag);
	let inner_start = rendered.len();
	let mut stylesheet = String::new();
	let count = children.len();
	for (index, child) in children.into_iter().enumerate() {
		let location = format!("{path}.children[{index}]");
		match child {
			Child::Json(value) => {
				if ctx != ContentCtx::Script {
					return Err(html_error(
						location,
						format!("a Json child is valid only in <script>, not <{tag}>"),
					));
				}
				if count != 1 {
					return Err(html_error(
						location,
						"a Json child must be the only child of its <script>",
					));
				}
				write_escaped_json_script(&value.to_string(), rendered);
			}
			Child::DangerousRawJs(source) => {
				if ctx != ContentCtx::Script {
					return Err(html_error(
						location,
						format!("DangerousRawJs is valid only in <script>, not <{tag}>"),
					));
				}
				if uses_html_rules {
					rendered.push_str(&source);
				} else {
					write_escaped_text(&source, rendered);
				}
			}
			Child::DangerousRawCss(source) => {
				if ctx != ContentCtx::Style {
					return Err(html_error(
						location,
						format!("DangerousRawCss is valid only in <style>, not <{tag}>"),
					));
				}
				if stylesheet.is_empty() {
					stylesheet = source;
				} else {
					stylesheet.push_str(&source);
				}
			}
			Child::DangerousRawHtml(markup) => {
				if !matches!(ctx, ContentCtx::Markup | ContentCtx::RawText) {
					return Err(html_error(
						location,
						format!("DangerousRawHtml is not valid in <{tag}>"),
					));
				}
				rendered.push_str(&markup);
			}
			Child::Text(text) => match ctx {
				ContentCtx::RawText => {
					return Err(html_error(
						location,
						format!(
							"<{tag}> content takes DangerousRawHtml because HTML text escaping does not apply in this context"
						),
					));
				}
				ContentCtx::Script => {
					return Err(html_error(
						location,
						"<script> content takes DangerousRawJs or Json, not text",
					));
				}
				ContentCtx::Style => {
					return Err(html_error(
						location,
						"<style> content takes DangerousRawCss, not text",
					));
				}
				ContentCtx::EscapableText | ContentCtx::Markup => {
					write_escaped_text(&text, rendered);
				}
			},
			Child::Element(element) => {
				if ctx != ContentCtx::Markup {
					return Err(html_error(
						location,
						format!("<{tag}> cannot contain elements"),
					));
				}
				render_element_into(element, &location, child_context, rendered)?;
			}
		}
	}
	if ctx == ContentCtx::Style {
		if context.namespace.uses_html_rules_for_child(tag) {
			write_escaped_style(&stylesheet, context.inside_noscript, rendered);
		} else {
			write_escaped_text(&stylesheet, rendered);
		}
	}
	if context.namespace.uses_html_rules_for_child(tag)
		&& tag == "noscript"
		&& rendered.as_bytes()[inner_start..]
			.windows(b"</noscript".len() + 1)
			.any(|window| {
				let (name, delimiter) = window.split_at(b"</noscript".len());
				name.eq_ignore_ascii_case(b"</noscript")
					&& matches!(
						delimiter[0],
						b' ' | b'\t' | b'\n' | b'\x0c' | b'\r' | b'/' | b'>'
					)
			}) {
		return Err(html_error(
			format!("{path}.children"),
			"noscript content contains a closing noscript tag",
		));
	}
	Ok(())
}

/// Serializes a prepared element; its attribute values are escaped once, here.
fn render_element(element: &PreparedElement) -> String {
	let mut html = format!("<{}", element.tag);
	write_attrs(
		&mut html,
		element
			.attrs
			.iter()
			.map(|(name, value)| (name.as_str(), value.as_str())),
	);
	html.push('>');
	if !is_void_element(&element.tag) {
		html.push_str(&element.inner_html);
		html.push_str("</");
		html.push_str(&element.tag);
		html.push('>');
	}
	html
}

/// Writes ` name="value"` for each attribute, escaping each value once.
fn write_attrs<'a>(html: &mut String, attrs: impl Iterator<Item = (&'a str, &'a str)>) {
	for (name, value) in attrs {
		html.push(' ');
		html.push_str(name);
		html.push_str("=\"");
		write_escaped_attr(value, html);
		html.push('"');
	}
}
