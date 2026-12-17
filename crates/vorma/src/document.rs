//! Document contributions: what server view loaders and task middleware contribute to
//! the head and to the `html`, `head`, and `body` attributes, through the
//! document methods of [`crate::Render`] and [`crate::Continue`].
//!
//! Ordinary strings are data. Vorma escapes them for their output context:
//! text for element content and attribute escaping for attribute values.
//! Source and markup pass through only in an explicit `Dangerous*` form, and
//! each form is valid only in its own context, so a bare string never becomes
//! JavaScript, CSS, or markup, and an escape hatch never disables an
//! unrelated protection. [`HeadChild::Json`] supplies the whole content of a
//! script data block. Every attribute value, including a raw one, still
//! receives quotation and attribute escaping, so its contents cannot add
//! attributes.
//!
//! Preparation turns contributed content into lowercase names, attribute
//! values as text, and serialized inner HTML. Head deduplication, the initial
//! document, and the navigation payload all read prepared content, so the two
//! renderings agree.

pub use primitives_rs::html::{AttrValue, Child as HeadChild, Element as HeadElement};
pub(crate) use primitives_rs::html::{Attrs as AttrSettings, PreparedElement};
use std::collections::HashMap;
use std::fmt;
use vorma_contract::contract::{
	HEAD_MARKER_NAME, HTML_CLASS_ATTR, LINK_ELEMENT, RAW_HTML_MARKER_END, RAW_HTML_MARKER_START,
	REL_ATTR, THEME_META_DARK_ATTR, THEME_META_LIGHT_ATTR, THEME_PREFERENCE_DARK,
	THEME_PREFERENCE_LIGHT, THEME_PREFERENCE_SYSTEM,
};

/// One contribution to the head, as a result's `head_items` method returns
/// it: what one call of `add_head_element`, `remove_head_element`, or
/// `dangerous_add_head_raw_html` contributed.
#[derive(Clone, Debug, PartialEq)]
pub enum HeadItem {
	/// An element that `add_head_element` added.
	Element(HeadElement),
	/// An identity that `remove_head_element` removes from the elements that were
	/// placed before it.
	Remove(HeadElement),
	/// Markup that `dangerous_add_head_raw_html` added, which passes through
	/// without escaping or deduplication.
	///
	/// The markup has a key: the lowercase hexadecimal text of the first 16
	/// bytes of the BLAKE3 hash of the markup's UTF-8 bytes, 32 characters, so
	/// two items with the same markup have the same key. A document writes the
	/// item as the comment `<!--vorma-raw:KEY-->`, the markup unchanged, and
	/// the comment `<!--/vorma-raw:KEY-->`, with nothing between the comments
	/// and the markup, and a navigation payload carries the item as
	/// `{"rawHtml": "…", "key": "KEY"}`. The browser client recognizes the
	/// item by its key because a script in the markup can change the markup
	/// in the browser's DOM.
	DangerousRawHtml(String),
}

/// One handler's document contribution. Nested loaders' attributes merge one
/// attribute at a time, from parent to child; head items are appended in order
/// and then deduplicated.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct DocumentParts {
	pub(crate) html_attrs: Vec<(String, AttrValue)>,
	pub(crate) head_attrs: Vec<(String, AttrValue)>,
	pub(crate) head_items: Vec<HeadItem>,
	pub(crate) body_attrs: Vec<(String, AttrValue)>,
}

/// How a head deduplication rule matches one attribute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttrMatch {
	/// The attribute has exactly this value.
	Exact(String),
	/// The attribute is present with any value.
	Wildcard,
}

impl From<&str> for AttrMatch {
	fn from(value: &str) -> Self {
		Self::Exact(value.to_owned())
	}
}

impl From<String> for AttrMatch {
	fn from(value: String) -> Self {
		Self::Exact(value)
	}
}

/// What a later element with a head identity replaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadReplacement {
	/// A later element with the identity replaces the earlier one.
	LatestElement,
	/// The elements with the identity from the latest handler that contributes
	/// any replace all earlier ones, and all of that handler's own elements
	/// stay. The replacing set takes the place of the first element with the
	/// identity.
	LatestContribution,
}

/// One application head identity evaluated before the built-in identities.
/// Structured elements with this tag and matching attributes occupy one
/// position, and the rule's [`HeadReplacement`] says what a later element
/// replaces there. Application rules run first so that an application can
/// override any built-in identity.
///
/// A handler removes an identity's elements with `remove_head_element`, which
/// accepts only an element that matches an application rule or a built-in
/// identity.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub struct HeadDedupeRule {
	pub(crate) tag: String,
	pub(crate) replacement: HeadReplacement,
	pub(crate) attrs: Vec<(String, AttrMatch)>,
}

impl HeadDedupeRule {
	/// Creates a rule that matches every element with this tag.
	pub fn new(tag: impl Into<String>, replacement: HeadReplacement) -> Self {
		Self {
			tag: tag.into(),
			replacement,
			attrs: Vec::new(),
		}
	}

	/// Sets the requirement for one attribute. A string requires exactly that
	/// value, and [`AttrMatch::Wildcard`] requires the attribute with any
	/// value.
	pub fn set_attr(mut self, name: impl Into<String>, matcher: impl Into<AttrMatch>) -> Self {
		let name = name.into();
		let matcher = matcher.into();
		if let Some((_, existing)) = self
			.attrs
			.iter_mut()
			.find(|(existing_name, _)| existing_name.eq_ignore_ascii_case(&name))
		{
			*existing = matcher;
		} else {
			self.attrs.push((name, matcher));
		}
		self
	}
}

/// Contributed document content that is invalid for its output context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DocumentError {
	/// Where the content was contributed, such as `head_children[2].children[0]`.
	pub(crate) path: String,
	pub(crate) msg: String,
}

impl fmt::Display for DocumentError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(formatter, "{}: {}", self.path, self.msg)
	}
}

impl std::error::Error for DocumentError {}

/// A prepared head item. Raw HTML passes through without deduplication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PreparedHeadItem {
	Element(PreparedElement),
	RawHtml(String),
}

/// A change to the head: placing an item, or removing an identity that
/// earlier contributions placed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HeadChange {
	Place(PreparedHeadItem),
	/// The element carries an identity's tag and attributes.
	Remove(PreparedElement),
}

/// A head change with the position of the contribution that made it, in
/// plan order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ContributedHeadChange {
	contribution: usize,
	change: HeadChange,
}

/// Prepared document contributions, merged in plan order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PreparedDocument {
	pub(crate) html_attrs: AttrSettings,
	pub(crate) head_attrs: AttrSettings,
	pub(crate) body_attrs: AttrSettings,
	head_changes: Vec<ContributedHeadChange>,
	/// How many handlers' contributions the document merges.
	contribution_count: usize,
}

impl PreparedDocument {
	/// Merges a later contribution: attributes one at a time, head changes
	/// appended with the later contributions numbered after the earlier ones.
	pub(crate) fn merge(&mut self, later: Self) {
		self.html_attrs.merge(later.html_attrs);
		self.head_attrs.merge(later.head_attrs);
		self.body_attrs.merge(later.body_attrs);
		let offset = self.contribution_count;
		self.head_changes
			.extend(
				later
					.head_changes
					.into_iter()
					.map(|change| ContributedHeadChange {
						contribution: change.contribution + offset,
						change: change.change,
					}),
			);
		self.contribution_count += later.contribution_count;
	}

	pub(crate) fn head_changes(&self) -> &[ContributedHeadChange] {
		&self.head_changes
	}
}

impl DocumentParts {
	/// Checks every value against its output context and serializes the
	/// content that does not depend on other contributions. A removal must
	/// name one of `document_rules`' identities.
	pub(crate) fn prepare(
		self,
		document_rules: &DocumentRules,
	) -> Result<PreparedDocument, DocumentError> {
		let mut head_changes = Vec::with_capacity(self.head_items.len());
		for (index, item) in self.head_items.into_iter().enumerate() {
			let path = format!("head[{index}]");
			let change = match item {
				HeadItem::DangerousRawHtml(html) => {
					HeadChange::Place(PreparedHeadItem::RawHtml(html))
				}
				HeadItem::Element(element) => {
					let prepared = prepare_element(element, &path)?;
					validate_theme_meta(&prepared, document_rules, &path)?;
					HeadChange::Place(PreparedHeadItem::Element(prepared))
				}
				HeadItem::Remove(element) => {
					HeadChange::Remove(prepare_removal(element, document_rules, &path)?)
				}
			};
			head_changes.push(ContributedHeadChange {
				contribution: 0,
				change,
			});
		}
		let html_attrs = prepare_document_attrs("html", self.html_attrs)?;
		if document_rules.theme_enabled
			&& html_attrs.resolve().any(|(name, value)| {
				name == HTML_CLASS_ATTR
					&& value.split_ascii_whitespace().any(|class| {
						matches!(
							class,
							THEME_PREFERENCE_LIGHT
								| THEME_PREFERENCE_DARK
								| THEME_PREFERENCE_SYSTEM
						)
					})
			}) {
			return Err(document_error(
				format!("html_attrs.{HTML_CLASS_ATTR}"),
				"Vorma manages the light, dark, and system root classes when themes are enabled",
			));
		}
		Ok(PreparedDocument {
			html_attrs,
			head_attrs: prepare_document_attrs("head", self.head_attrs)?,
			body_attrs: prepare_document_attrs("body", self.body_attrs)?,
			head_changes,
			contribution_count: 1,
		})
	}
}

fn document_error(path: String, msg: impl Into<String>) -> DocumentError {
	DocumentError {
		path,
		msg: msg.into(),
	}
}

fn prepare_document_attrs(
	element: &str,
	attrs: Vec<(String, AttrValue)>,
) -> Result<AttrSettings, DocumentError> {
	AttrSettings::parse(attrs)
		.map_err(|error| document_error(format!("{element}_{}", error.path), error.msg))
}

fn validate_theme_meta(
	element: &PreparedElement,
	rules: &DocumentRules,
	path: &str,
) -> Result<(), DocumentError> {
	let read_attr_fn = |key: &str| {
		element
			.attrs()
			.iter()
			.find(|(name, _)| name == key)
			.map(|(_, value)| value.as_str())
	};
	let light = read_attr_fn(THEME_META_LIGHT_ATTR);
	let dark = read_attr_fn(THEME_META_DARK_ATTR);
	if light.is_none() && dark.is_none() {
		return Ok(());
	}
	if !rules.theme_enabled {
		return Err(document_error(
			path.to_owned(),
			"theme metadata requires an enabled document theme",
		));
	}
	if element.tag() != "meta"
		|| light.is_none()
		|| dark.is_none()
		|| read_attr_fn("name")
			.is_none_or(|name| name.trim().is_empty() || name == HEAD_MARKER_NAME)
		|| ["http-equiv", "charset", "content", "itemprop"]
			.iter()
			.any(|key| read_attr_fn(key).is_some())
	{
		return Err(document_error(
			path.to_owned(),
			"theme metadata requires a named meta element with light and dark values and no competing content or identity",
		));
	}
	Ok(())
}

fn prepare_element(element: HeadElement, path: &str) -> Result<PreparedElement, DocumentError> {
	element.prepare().map_err(|error| {
		document_error(
			format!(
				"{path}{}",
				error.path.strip_prefix("element").unwrap_or(&error.path)
			),
			error.msg,
		)
	})
}

/// A removal's element: only the tag and the attributes that the matched
/// identity names, without children.
fn prepare_removal(
	element: HeadElement,
	document_rules: &DocumentRules,
	path: &str,
) -> Result<PreparedElement, DocumentError> {
	if !element.children().is_empty() {
		return Err(document_error(
			format!("{path}.children"),
			"an element to remove carries no children",
		));
	}
	let prepared = prepare_element(element, path)?;
	let Some(rule) = document_rules.find_rule(&prepared) else {
		return Err(document_error(
			path.to_owned(),
			format!(
				"<{}> with these attributes matches no head identity; declare a HeadDedupeRule to make it removable",
				prepared.tag()
			),
		));
	};
	if let Some((name, _)) = prepared.attrs().iter().find(|(name, _)| {
		!rule
			.attrs
			.iter()
			.any(|(identity_name, _)| identity_name == name)
	}) {
		return Err(document_error(
			format!("{path}.attrs.{name}"),
			format!(
				"the {name} attribute is not part of the head identity of <{}>",
				prepared.tag()
			),
		));
	}
	Ok(prepared)
}

/// A raw head HTML item is written between two comments that carry its key.
pub(crate) fn render_head_item(item: &PreparedHeadItem) -> String {
	match item {
		PreparedHeadItem::Element(element) => element.render(),
		PreparedHeadItem::RawHtml(html) => {
			let key = create_raw_head_html_key(html);
			format!("<!--{RAW_HTML_MARKER_START}{key}-->{html}<!--{RAW_HTML_MARKER_END}{key}-->")
		}
	}
}

/// The key of a raw head HTML item: the lowercase hexadecimal text of the
/// first 16 bytes of the BLAKE3 hash of the item's HTML.
pub(crate) fn create_raw_head_html_key(html: &str) -> String {
	blake3::hash(html.as_bytes()).to_hex()[..32].to_owned()
}

/// The deduplicated head items in authored order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PreparedHead {
	pub(crate) items: Vec<PreparedHeadItem>,
}

struct CompiledHeadRule {
	priority: usize,
	replacement: HeadReplacement,
	attrs: Vec<(String, AttrMatch)>,
}

pub(crate) struct DocumentRules {
	by_tag: HashMap<String, Vec<CompiledHeadRule>>,
	theme_enabled: bool,
}

fn built_in_head_rules() -> Vec<HeadDedupeRule> {
	use HeadReplacement::{LatestContribution, LatestElement};
	let mut rules = vec![HeadDedupeRule::new("title", LatestElement)];
	for name in [
		"description",
		"viewport",
		"robots",
		"color-scheme",
		"referrer",
	] {
		rules.push(
			HeadDedupeRule::new("meta", LatestElement)
				.set_attr("name", AttrMatch::Exact(name.to_owned())),
		);
	}
	rules.push(
		HeadDedupeRule::new("meta", LatestContribution)
			.set_attr("name", AttrMatch::Exact("theme-color".to_owned())),
	);
	rules.push(HeadDedupeRule::new("meta", LatestElement).set_attr("charset", AttrMatch::Wildcard));
	rules.push(
		HeadDedupeRule::new(LINK_ELEMENT, LatestContribution)
			.set_attr(REL_ATTR, AttrMatch::Exact("icon".to_owned())),
	);
	rules.push(
		HeadDedupeRule::new(LINK_ELEMENT, LatestElement)
			.set_attr(REL_ATTR, AttrMatch::Exact("canonical".to_owned())),
	);
	for property in [
		"og:title",
		"og:description",
		"og:url",
		"og:type",
		"og:locale",
		"og:site_name",
		"og:determiner",
	] {
		rules.push(
			HeadDedupeRule::new("meta", LatestElement)
				.set_attr("property", AttrMatch::Exact(property.to_owned())),
		);
	}
	rules
}

/// What identifies a structured head element: the rule that matches it, or
/// its whole shape when no rule matches.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum HeadIdentity {
	Rule(usize),
	Shape(ElementShape),
}

/// A head identity retains its position after removal and owns elements only while occupied.
enum IdentitySlot {
	Vacant,
	Occupied {
		contribution: usize,
		elements: Vec<PreparedElement>,
	},
}

enum HeadSlot {
	Raw(String),
	Identity(IdentitySlot),
}

impl DocumentRules {
	/// Compiles the application's rules and then the built-in rules, preserving
	/// priority within each tag so that application rules can override built-in
	/// rules.
	pub(crate) fn new(
		application_rules: Vec<HeadDedupeRule>,
		theme_enabled: bool,
	) -> Result<Self, String> {
		let mut by_tag: HashMap<String, Vec<CompiledHeadRule>> = HashMap::new();
		let rules = application_rules.into_iter().chain(built_in_head_rules());
		for (priority, rule) in rules.enumerate() {
			for name in std::iter::once(&rule.tag).chain(rule.attrs.iter().map(|(name, _)| name)) {
				if !primitives_rs::html::names::is_valid_html_name(name) {
					return Err(format!(
						"head deduplication rule {priority} contains an invalid HTML name {name:?}"
					));
				}
			}
			by_tag
				.entry(rule.tag.to_ascii_lowercase())
				.or_default()
				.push(CompiledHeadRule {
					priority,
					replacement: rule.replacement,
					attrs: rule
						.attrs
						.into_iter()
						.map(|(name, value)| (name.to_ascii_lowercase(), value))
						.collect(),
				});
		}
		Ok(Self {
			by_tag,
			theme_enabled,
		})
	}

	fn find_rule(&self, element: &PreparedElement) -> Option<&CompiledHeadRule> {
		self.by_tag.get(element.tag())?.iter().find(|rule| {
			rule.attrs.iter().all(|(name, expected)| {
				element
					.attrs()
					.iter()
					.find(|(actual_name, _)| actual_name == name)
					.is_some_and(|(_, actual)| match expected {
						AttrMatch::Exact(expected) => actual == expected,
						AttrMatch::Wildcard => true,
					})
			})
		})
	}

	/// Applies the head changes in order and preserves authored order.
	///
	/// A structured element takes the position of its identity. A
	/// `LatestElement` identity holds one element, which a later element
	/// replaces. A `LatestContribution` identity holds the elements of one
	/// contribution, which a later contribution's element replaces; the later
	/// contribution's other elements with the identity join it. A removal
	/// empties the identity and keeps its
	/// position. An element that no rule matches is identified by its whole
	/// shape. Raw HTML passes through in order.
	pub(crate) fn deduplicate(&self, changes: &[ContributedHeadChange]) -> PreparedHead {
		let mut slots: Vec<HeadSlot> = Vec::with_capacity(changes.len());
		let mut slot_by_identity: HashMap<HeadIdentity, usize> = HashMap::new();
		for ContributedHeadChange {
			contribution,
			change,
		} in changes
		{
			match change {
				HeadChange::Place(PreparedHeadItem::RawHtml(html)) => {
					slots.push(HeadSlot::Raw(html.clone()));
				}
				HeadChange::Place(PreparedHeadItem::Element(element)) => {
					let (identity, replacement) = match self.find_rule(element) {
						Some(rule) => (HeadIdentity::Rule(rule.priority), rule.replacement),
						None => (
							HeadIdentity::Shape(ElementShape::of(element)),
							HeadReplacement::LatestElement,
						),
					};
					match slot_by_identity.get(&identity) {
						None => {
							slot_by_identity.insert(identity, slots.len());
							slots.push(HeadSlot::Identity(IdentitySlot::Occupied {
								contribution: *contribution,
								elements: vec![element.clone()],
							}));
						}
						Some(&index) => {
							let HeadSlot::Identity(slot) = &mut slots[index] else {
								unreachable!("an identity maps to an identity slot");
							};
							match slot {
								IdentitySlot::Occupied {
									contribution: own,
									elements,
								} if replacement == HeadReplacement::LatestContribution
									&& *own == *contribution =>
								{
									elements.push(element.clone())
								}
								_ => {
									*slot = IdentitySlot::Occupied {
										contribution: *contribution,
										elements: vec![element.clone()],
									}
								}
							}
						}
					}
				}
				HeadChange::Remove(element) => {
					let Some(rule) = self.find_rule(element) else {
						continue;
					};
					if let Some(&index) = slot_by_identity.get(&HeadIdentity::Rule(rule.priority)) {
						let HeadSlot::Identity(slot) = &mut slots[index] else {
							unreachable!("an identity maps to an identity slot");
						};
						*slot = IdentitySlot::Vacant;
					}
				}
			}
		}
		let items = slots
			.into_iter()
			.flat_map(|slot| match slot {
				HeadSlot::Raw(html) => vec![PreparedHeadItem::RawHtml(html)],
				HeadSlot::Identity(IdentitySlot::Occupied { elements, .. }) => elements
					.into_iter()
					.map(PreparedHeadItem::Element)
					.collect(),
				HeadSlot::Identity(IdentitySlot::Vacant) => Vec::new(),
			})
			.collect();
		PreparedHead { items }
	}
}

/// A structural identity for an element, independent of attribute order.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ElementShape {
	tag: String,
	attrs: Vec<(String, String)>,
	inner_html: String,
}

impl ElementShape {
	fn of(element: &PreparedElement) -> Self {
		let mut attrs = element.attrs().to_vec();
		attrs.sort_by(|left, right| left.0.cmp(&right.0));
		Self {
			tag: element.tag().to_owned(),
			attrs,
			inner_html: element.inner_html().to_owned(),
		}
	}
}
