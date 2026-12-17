//! Static development browser assets and configuration wire types shared by
//! `vorma` and `vorma-build`.

use std::sync::LazyLock;

use serde::Serialize;

use crate::contract::{
	CRITICAL_CSS_ELEMENT_ID, CSS_BUNDLE_ATTR, CSS_PERSISTENT_ATTR, CSS_PRELOAD_ATTR,
	CSS_UNAPPLIED_MEDIA, DATA_ELEMENT_ID, DEV_BROWSER_BINDINGS, DEV_CONFIG_ELEMENT_ID,
	DEV_CRITICAL_CSS_PATH, DEV_CSS_HANDOFF_SYMBOL_KEY, DEV_CSS_LINKS_EVENT, DEV_EVENT_CSS,
	DEV_EVENT_CSS_LINKS, DEV_EVENT_ERROR, DEV_EVENT_READY, DEV_EVENT_REBUILDING, DEV_EVENT_RELOAD,
	DEV_EVENT_REVALIDATE, DEV_EVENTS_ORIGIN_HEADER, DEV_OVERLAY_ALERT_ROLE, DEV_OVERLAY_ELEMENT_ID,
	DEV_OVERLAY_STATUS_ROLE, DEV_READINESS_PATH, DEV_REVALIDATE_EVENT, DEV_SNAPSHOT_EVENT,
	DevBrowserBindings, HOST_HOOKS_SYMBOL_KEY, LAZY_STYLESHEET_SYMBOL_KEY,
	REQUESTED_STYLESHEET_SYMBOL_KEY,
};

/// Wire names for development Server-Sent Events `kind` discriminants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DevEventKinds {
	/// Event kind emitted while a rebuild is running.
	pub rebuilding: &'static str,
	/// Event kind emitted when a build or server step fails.
	pub error: &'static str,
	/// Event kind emitted when the development server is ready.
	pub ready: &'static str,
	/// Event kind emitted when critical CSS can swap in place.
	pub css: &'static str,
	/// Event kind emitted when plain CSS bundle links can swap in place.
	pub css_links: &'static str,
	/// Event kind emitted when client data should revalidate in place.
	pub revalidate: &'static str,
	/// Event kind emitted when the browser must perform a full reload.
	pub reload: &'static str,
}

/// Runtime configuration serialized into `<script id="vorma-dev-config" type="application/json">`
/// and read by the external development control ES module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DevBrowserConfig<'a> {
	#[serde(flatten)]
	bindings: DevBrowserBindings,
	/// Loopback SSE URL for development updates.
	pub events_url: &'a str,
	/// SSE event name for the initial development state.
	pub snapshot_event: &'static str,
	/// Last development update included in this document.
	pub revision: u64,
	/// Same-origin development endpoint that identifies a new event server.
	pub readiness_path: &'static str,
	/// Response header containing the active event server origin.
	pub events_origin_header: &'static str,
	/// Initial page payload with references to CSS outside the current view.
	pub data_element_id: &'static str,
	/// Element ID of the rebuild status overlay container.
	pub overlay_id: &'static str,
	/// Element ID of the inline critical CSS `<style>` element.
	pub critical_css_id: &'static str,
	/// Query prefix used to cache-bust live critical CSS reloads.
	pub critical_css_query_prefix: String,
	/// Attribute name marking active Vorma-managed stylesheet links.
	pub css_bundle_attr: &'static str,
	/// Attribute name marking preloaded Vorma-managed stylesheet links.
	pub css_preload_attr: &'static str,
	/// Attribute marking stylesheets that stay active across navigations.
	pub css_persistent_attr: &'static str,
	/// Media query that lets a stylesheet load without applying it.
	pub css_unapplied_media: &'static str,
	/// Document hook for resolving dynamic imports and handing development CSS to each host.
	pub css_handoff_key: &'static str,
	/// Pending dynamic imports can follow a live stylesheet replacement.
	pub lazy_prop_key: &'static str,
	/// The requested URL remains on the applied link across host changes.
	pub requested_stylesheet_key: &'static str,
	/// Global symbol registry key for registered `NavigationHost` hooks.
	pub host_hooks_key: &'static str,
	/// Window event name dispatched for in-place revalidation when no host hook is registered.
	pub revalidate_event: &'static str,
	/// Window event name dispatched after plain CSS link replacement when no host hook is registered.
	pub css_links_event: &'static str,
	/// Wire names of development SSE event kinds.
	pub kinds: DevEventKinds,
}

impl<'a> DevBrowserConfig<'a> {
	/// Builds the runtime development browser configuration for `events_url`.
	pub fn new(events_url: &'a str, revision: u64) -> Self {
		Self {
			bindings: DEV_BROWSER_BINDINGS,
			events_url,
			snapshot_event: DEV_SNAPSHOT_EVENT,
			revision,
			readiness_path: DEV_READINESS_PATH,
			events_origin_header: DEV_EVENTS_ORIGIN_HEADER,
			data_element_id: DATA_ELEMENT_ID,
			overlay_id: DEV_OVERLAY_ELEMENT_ID,
			critical_css_id: CRITICAL_CSS_ELEMENT_ID,
			critical_css_query_prefix: format!("{DEV_CRITICAL_CSS_PATH}?"),
			css_bundle_attr: CSS_BUNDLE_ATTR,
			css_preload_attr: CSS_PRELOAD_ATTR,
			css_persistent_attr: CSS_PERSISTENT_ATTR,
			css_unapplied_media: CSS_UNAPPLIED_MEDIA,
			css_handoff_key: DEV_CSS_HANDOFF_SYMBOL_KEY,
			lazy_prop_key: LAZY_STYLESHEET_SYMBOL_KEY,
			requested_stylesheet_key: REQUESTED_STYLESHEET_SYMBOL_KEY,
			host_hooks_key: HOST_HOOKS_SYMBOL_KEY,
			revalidate_event: DEV_REVALIDATE_EVENT,
			css_links_event: DEV_CSS_LINKS_EVENT,
			kinds: DevEventKinds {
				rebuilding: DEV_EVENT_REBUILDING,
				error: DEV_EVENT_ERROR,
				ready: DEV_EVENT_READY,
				css: DEV_EVENT_CSS,
				css_links: DEV_EVENT_CSS_LINKS,
				revalidate: DEV_EVENT_REVALIDATE,
				reload: DEV_EVENT_RELOAD,
			},
		}
	}
}

/// Returns the external development browser control ES module served at
/// [`crate::contract::DEV_CLIENT_SCRIPT_PATH`].
pub fn dev_client_script() -> &'static str {
	static SCRIPT: LazyLock<String> = LazyLock::new(|| {
		const SOURCE: &str = include_str!("dev-client.js");
		let config_id = serde_json::to_string(DEV_CONFIG_ELEMENT_ID)
			.expect("dev config element ID serializes as a JSON string");
		format!("{SOURCE}\nstartDevClient({config_id});\n")
	});
	SCRIPT.as_str()
}

/// Returns the external development rebuild overlay stylesheet served at
/// [`crate::contract::DEV_OVERLAY_CSS_PATH`].
pub fn dev_overlay_css() -> &'static str {
	static CSS: LazyLock<String> = LazyLock::new(|| {
		format!(
			r##"#{DEV_OVERLAY_ELEMENT_ID}{{position:fixed;bottom:16px;right:16px;left:16px;max-width:min(720px,calc(100vw - 32px));max-height:min(60vh,calc(100vh - 32px));margin-left:auto;overflow:auto;z-index:2147483647;background:#222;color:#fff;padding:10px 16px;border-radius:4px;font:13px/1.4 ui-monospace,SFMono-Regular,Menlo,monospace;white-space:pre-wrap;overflow-wrap:anywhere;box-sizing:border-box}}#{DEV_OVERLAY_ELEMENT_ID}[role="{DEV_OVERLAY_STATUS_ROLE}"]{{left:auto;font:14px system-ui;white-space:normal}}#{DEV_OVERLAY_ELEMENT_ID}[role="{DEV_OVERLAY_ALERT_ROLE}"]{{background:#700}}"##
		)
	});
	CSS.as_str()
}
