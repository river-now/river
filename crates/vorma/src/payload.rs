//! Server-side conversion from prepared document state into `vorma-contract`
//! wire payloads and rendering of the initial HTML document.

use std::collections::HashSet;

use primitives_rs::html::escaping::escape_json_text_for_html_script;
use vorma_contract::contract::{
	CRITICAL_CSS_ELEMENT_ID, CSS_BUNDLE_ATTR, CSS_PERSISTENT_ATTR, DATA_ELEMENT_ID,
	HEAD_MARKER_NAME, HEAD_REGION_ASSETS, HEAD_REGION_ITEMS, ROOT_ELEMENT_ID,
};
use vorma_contract::wire::{DocumentAttrsWire, HeadElWire, HeadItemWire, OrderedObject};

use crate::build_output::ClientModule;
use crate::document::{
	AttrSettings, PreparedDocument, PreparedEl, PreparedHead, PreparedHeadItem,
	create_raw_head_html_key, render_head_item,
};

fn to_el_wire(el: &PreparedEl) -> HeadElWire<'_> {
	HeadElWire {
		tag: el.tag(),
		attrs: OrderedObject(
			el.attrs()
				.iter()
				.map(|(name, value)| (name.as_str(), value.as_str()))
				.collect(),
		),
		html: el.inner_html(),
	}
}

pub(crate) fn to_head_wire(head: &PreparedHead) -> Vec<HeadItemWire<'_>> {
	head.items
		.iter()
		.map(|item| match item {
			PreparedHeadItem::El(el) => HeadItemWire::El(to_el_wire(el)),
			PreparedHeadItem::RawHtml(raw_html) => HeadItemWire::RawHtml {
				raw_html,
				key: create_raw_head_html_key(raw_html),
			},
		})
		.collect()
}

pub(crate) fn to_document_attrs_wire(document: &PreparedDocument) -> DocumentAttrsWire<'_> {
	DocumentAttrsWire {
		html: OrderedObject(document.html_attrs.resolve().collect()),
		head: OrderedObject(document.head_attrs.resolve().collect()),
		body: OrderedObject(document.body_attrs.resolve().collect()),
	}
}

/// The module and stylesheet URLs of an asset preload, in order and without
/// duplicates, without the client entry's own.
pub(crate) struct PreparedPreloadAssets<'a> {
	pub(crate) module_urls: Vec<&'a str>,
	pub(crate) css_bundle_urls: Vec<&'a str>,
}

/// The assets of `views` for an asset preload: each view's module, then its
/// static dependencies, and each view's stylesheets.
pub(crate) fn prepare_preload_assets<'a>(
	client_entry: &'a ClientModule,
	views: impl Iterator<Item = &'a ClientModule>,
) -> PreparedPreloadAssets<'a> {
	let mut seen_module_urls: HashSet<&str> = std::iter::once(client_entry.import_url.as_str())
		.chain(client_entry.dep_urls.iter().map(String::as_str))
		.collect();
	let mut seen_css_bundle_urls: HashSet<&str> = client_entry
		.css_bundle_urls
		.iter()
		.map(String::as_str)
		.collect();
	let mut module_urls = Vec::new();
	let mut css_bundle_urls = Vec::new();
	for view in views {
		for url in std::iter::once(view.import_url.as_str())
			.chain(view.dep_urls.iter().map(String::as_str))
		{
			if seen_module_urls.insert(url) {
				module_urls.push(url);
			}
		}
		for url in view.css_bundle_urls.iter().map(String::as_str) {
			if seen_css_bundle_urls.insert(url) {
				css_bundle_urls.push(url);
			}
		}
	}
	PreparedPreloadAssets {
		module_urls,
		css_bundle_urls,
	}
}

/// Everything the initial document renders.
pub(crate) struct DocumentInput<'a> {
	pub(crate) theme: Option<&'a crate::theme::ThemeScript>,
	pub(crate) html_attrs: &'a AttrSettings,
	pub(crate) head_attrs: &'a AttrSettings,
	pub(crate) body_attrs: &'a AttrSettings,
	pub(crate) head: &'a PreparedHead,
	pub(crate) critical_css: &'a str,
	pub(crate) dev_head_html: Option<&'a str>,
	pub(crate) dev_body_html: Option<&'a str>,
	pub(crate) entry_css: &'a [String],
	pub(crate) error_css: &'a [String],
	pub(crate) routes: &'a [vorma_contract::wire::RouteRecordWire<'a>],
	pub(crate) module_preload_urls: Vec<&'a str>,
	pub(crate) entry_import_url: &'a str,
	pub(crate) payload_json: &'a str,
}

fn render_start_tag(tag: &str, attrs: &AttrSettings) -> String {
	let mut html = format!("<{tag}");
	html.push_str(&attrs.render());
	html.push('>');
	html
}

fn el(tag: &str, attrs: &[(&str, &str)]) -> primitives_rs::html::El {
	use primitives_rs::html::{AttrValue, El};
	let mut el = El::new(tag);
	for (name, value) in attrs {
		// Build-generated asset URLs may use any application-configured scheme.
		let value = match *name {
			"href" | "src" => AttrValue::DangerousRawUrl((*value).to_owned()),
			_ => AttrValue::Text((*value).to_owned()),
		};
		el = el.set_attr(*name, value);
	}
	el
}

fn render_asset_el(el: primitives_rs::html::El) -> String {
	el.render()
		.expect("framework element names and attribute contexts are valid")
}

/// Serializes the fixed document structure after head deduplication.
pub(crate) fn render_document(input: DocumentInput<'_>) -> String {
	let mut assets = Vec::new();
	if !input.critical_css.is_empty() {
		// Critical CSS is the build's own compiled output.
		assets.push(el("style", &[("id", CRITICAL_CSS_ELEMENT_ID)]).add_child(
			primitives_rs::html::Child::DangerousRawCss(input.critical_css.to_owned()),
		));
	}
	let mut seen_css = HashSet::new();
	for (href, entry) in input.entry_css.iter().map(|url| (url, true)).chain(
		input
			.routes
			.iter()
			.flat_map(|route| route.css_bundles)
			.chain(input.error_css)
			.map(|url| (url, false)),
	) {
		if seen_css.insert(href) {
			let mut attrs = vec![
				("rel", "stylesheet"),
				("href", href.as_str()),
				(CSS_BUNDLE_ATTR, href),
			];
			if entry {
				attrs.push((CSS_PERSISTENT_ATTR, ""));
			}
			assets.push(el("link", &attrs));
		}
	}
	for href in &input.module_preload_urls {
		assets.push(el("link", &[("rel", "modulepreload"), ("href", href)]));
	}
	let join = |items: Vec<String>| items.join("\n");
	let sections = [
		(
			HEAD_REGION_ITEMS,
			join(input.head.items.iter().map(render_head_item).collect()),
		),
		(
			HEAD_REGION_ASSETS,
			join(assets.into_iter().map(render_asset_el).collect()),
		),
	];
	let head_html = sections
		.iter()
		.map(|(region, content)| {
			let marker = render_asset_el(el(
				"meta",
				&[("name", HEAD_MARKER_NAME), ("content", *region)],
			));
			format!("{marker}\n{content}")
		})
		.collect::<Vec<_>>()
		.join("\n");
	let body_html = [
		el("div", &[("id", ROOT_ELEMENT_ID)]),
		el(
			"script",
			&[("id", DATA_ELEMENT_ID), ("type", "application/json")],
		)
		.add_child(primitives_rs::html::Child::DangerousRawJs(
			escape_json_text_for_html_script(input.payload_json),
		)),
		el(
			"script",
			&[("type", "module"), ("src", input.entry_import_url)],
		),
	]
	.into_iter()
	.map(render_asset_el)
	.collect::<Vec<_>>()
	.join("\n");
	[
		"<!doctype html>\n",
		&render_start_tag("html", input.html_attrs),
		&render_start_tag("head", input.head_attrs),
		input.theme.map_or("", |script| script.html.as_str()),
		&head_html,
		input.dev_head_html.unwrap_or_default(),
		"</head>",
		&render_start_tag("body", input.body_attrs),
		&body_html,
		input.dev_body_html.unwrap_or_default(),
		"</body></html>",
	]
	.concat()
}
