//! Static development browser assets and configuration wire types shared by
//! `vorma` and `vorma-build`.

use std::sync::LazyLock;

use serde::Serialize;

use crate::contract::{
	CRITICAL_CSS_ELEMENT_ID, CSS_BUNDLE_ATTR, CSS_PRELOAD_ATTR, DEV_CONFIG_ELEMENT_ID,
	DEV_CRITICAL_CSS_PATH, DEV_CSS_LINKS_EVENT, DEV_EVENT_CSS, DEV_EVENT_CSS_LINKS,
	DEV_EVENT_ERROR, DEV_EVENT_READY, DEV_EVENT_REBUILDING, DEV_EVENT_RELOAD, DEV_EVENT_REVALIDATE,
	DEV_EVENTS_ORIGIN_HEADER, DEV_OVERLAY_ELEMENT_ID, DEV_READINESS_PATH, DEV_REVALIDATE_EVENT,
	DEV_SNAPSHOT_EVENT, HOST_HOOKS_SYMBOL_KEY,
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
			events_url,
			snapshot_event: DEV_SNAPSHOT_EVENT,
			revision,
			readiness_path: DEV_READINESS_PATH,
			events_origin_header: DEV_EVENTS_ORIGIN_HEADER,
			overlay_id: DEV_OVERLAY_ELEMENT_ID,
			critical_css_id: CRITICAL_CSS_ELEMENT_ID,
			critical_css_query_prefix: format!("{DEV_CRITICAL_CSS_PATH}?"),
			css_bundle_attr: CSS_BUNDLE_ATTR,
			css_preload_attr: CSS_PRELOAD_ATTR,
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
		const TEMPLATE: &str = r##"(() => {
	const configEl = document.getElementById(__VORMA_DEV_CONFIG_ID__);
	if (!configEl || !configEl.textContent) return;
	let CFG;
	try {
		CFG = JSON.parse(configEl.textContent);
	} catch {
		return;
	}
	const events = new EventSource(CFG.eventsUrl);
	const hostHooks = () => globalThis[Symbol.for(CFG.hostHooksKey)];
	let overlay;
	let pendingCritical;
	let criticalSwapSeq = 0;
	function show(message, error) {
		if (!overlay) {
			overlay = document.createElement("div");
			overlay.id = CFG.overlayId;
			document.body.append(overlay);
		}
		overlay.textContent = message;
		overlay.setAttribute("role", error ? "alert" : "status");
	}
	function clear() {
		overlay?.remove();
		overlay = undefined;
	}
	function swapCritical() {
		pendingCritical?.remove();
		const current = document.getElementById(CFG.criticalCssId);
		const next = document.createElement("link");
		pendingCritical = next;
		next.rel = "stylesheet";
		next.href = CFG.criticalCssQueryPrefix + Date.now() + "-" + (++criticalSwapSeq);
		next.onload = () => {
			if (pendingCritical !== next) return;
			current?.remove();
			next.id = CFG.criticalCssId;
			pendingCritical = undefined;
			clear();
		};
		next.onerror = () => {
			if (pendingCritical !== next) return;
			next.remove();
			pendingCritical = undefined;
			show("Stylesheet update failed.", true);
		};
		if (current) current.after(next);
		else document.head.prepend(next);
	}
	// Events describe consecutive builds. The applied link can lag behind
	// several builds if a download fails or another edit arrives first.
	const latestByLink = new WeakMap();
	const pendingLinks = new WeakSet();
	function swapLinks(pairs) {
		if (!Array.isArray(pairs) || pairs.length === 0) {
			window.location.reload();
			return;
		}
		const replacements = new Map(pairs);
		const links = Array.from(document.querySelectorAll('link[rel="stylesheet"]'));
		for (const link of links) {
			if (pendingLinks.has(link) || link.hasAttribute(CFG.cssPreloadAttr)) continue;
			const previous = latestByLink.get(link);
			const newHref = replacements.get((previous ?? link).getAttribute("href"));
			if (!newHref) continue;
			previous?.remove();
			if (link.getAttribute("href") === newHref) {
				latestByLink.delete(link);
				continue;
			}
			const next = link.cloneNode();
			next.setAttribute("href", newHref);
			next.removeAttribute(CFG.cssBundleAttr);
			latestByLink.set(link, next);
			pendingLinks.add(next);
			next.onload = () => {
				if (latestByLink.get(link) !== next || !link.isConnected ||
					link.hasAttribute(CFG.cssPreloadAttr)) {
					next.remove();
					return;
				}
				latestByLink.delete(link);
				pendingLinks.delete(next);
				if (link.hasAttribute(CFG.cssBundleAttr)) {
					next.setAttribute(CFG.cssBundleAttr, newHref);
					hostHooks()?.onDevStylesheetReplaced?.({ previous: link, next });
				}
				link.remove();
			};
			next.onerror = () => {
				next.remove();
				if (latestByLink.get(link) === next && link.isConnected) {
					show("Stylesheet update failed.", true);
				}
			};
			link.after(next);
		}
		clear();
		const hooks = hostHooks();
		if (hooks && typeof hooks.onDevCssLinks === "function") {
			hooks.onDevCssLinks(pairs);
		} else {
			window.dispatchEvent(new Event(CFG.cssLinksEvent));
		}
	}
	let revision = CFG.revision;
	function applyUpdate(event, snapshot) {
		let msg;
		try {
			msg = JSON.parse(event.data);
		} catch {
			return;
		}
		const next = Number(event.lastEventId);
		if (msg.kind === CFG.kinds.error) {
			console.error("[vorma dev] Build error:", msg.msg);
			show(msg.msg, true);
			return;
		}
		if (msg.kind === CFG.kinds.rebuilding) {
			show("Rebuilding…", false);
			return;
		}
		// The server can serve a document before the runner announces its revision.
		if (next === revision && event.lastEventId !== "") {
			clear();
			return;
		}
		// A stylesheet replacement or revalidation is relative to the
		// previous build. A larger gap requires a fresh document.
		if (next !== revision + 1) {
			window.location.reload();
			return;
		}
		revision = next;
		switch (msg.kind) {
			case CFG.kinds.ready: clear(); break;
			case CFG.kinds.css: swapCritical(); break;
			case CFG.kinds.cssLinks: swapLinks(msg.replacements); break;
			case CFG.kinds.revalidate:
				clear();
				{
					const hooks = hostHooks();
					if (hooks && typeof hooks.onDevRevalidate === "function") {
						hooks.onDevRevalidate();
					} else if (snapshot) {
						window.location.reload();
					} else {
						window.dispatchEvent(new Event(CFG.revalidateEvent));
					}
				}
				break;
			case CFG.kinds.reload: window.location.reload(); break;
		}
	}
	// A restarted runner can choose a new loopback port. Only a new
	// document can authorize that port under the development CSP.
	events.onerror = async () => {
		try {
			const response = await fetch(CFG.readinessPath, {
				cache: "no-store", redirect: "error", method: "HEAD",
			});
			const origin = response.headers.get(CFG.eventsOriginHeader);
			if (response.ok && origin && origin !== new URL(CFG.eventsUrl).origin) {
				events.close();
				window.location.reload();
			}
		} catch {
			// EventSource will retry while the application is unavailable.
		}
	};
	events.addEventListener(CFG.snapshotEvent, event => applyUpdate(event, true));
	events.onmessage = event => applyUpdate(event, false);
})();
"##;
		let config_id = serde_json::to_string(DEV_CONFIG_ELEMENT_ID)
			.expect("dev config element ID serializes as a JSON string");
		TEMPLATE.replace("__VORMA_DEV_CONFIG_ID__", &config_id)
	});
	SCRIPT.as_str()
}

/// Returns the external development rebuild overlay stylesheet served at
/// [`crate::contract::DEV_OVERLAY_CSS_PATH`].
pub fn dev_overlay_css() -> &'static str {
	static CSS: LazyLock<String> = LazyLock::new(|| {
		format!(
			r##"#{DEV_OVERLAY_ELEMENT_ID}{{position:fixed;bottom:16px;right:16px;left:16px;max-width:min(720px,calc(100vw - 32px));max-height:min(60vh,calc(100vh - 32px));margin-left:auto;overflow:auto;z-index:2147483647;background:#222;color:#fff;padding:10px 16px;border-radius:4px;font:13px/1.4 ui-monospace,SFMono-Regular,Menlo,monospace;white-space:pre-wrap;overflow-wrap:anywhere;box-sizing:border-box}}#{DEV_OVERLAY_ELEMENT_ID}[role="status"]{{left:auto;font:14px system-ui;white-space:normal}}#{DEV_OVERLAY_ELEMENT_ID}[role="alert"]{{background:#700}}"##
		)
	});
	CSS.as_str()
}
