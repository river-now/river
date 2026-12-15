//! Browser loader for dynamic JavaScript imports that require stylesheets.

use std::sync::LazyLock;

use serde::Serialize;

use crate::contract::{
	APPLY_PREPARED_STYLESHEET_SYMBOL_KEY, CSS_BUNDLE_ATTR, CSS_PERSISTENT_ATTR, CSS_PRELOAD_ATTR,
	HOST_HOOKS_SYMBOL_KEY, LAZY_STYLESHEET_SYMBOL_KEY,
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LazyStyleConfig {
	host_hooks_key: &'static str,
	lazy_prop_key: &'static str,
	apply_prop_key: &'static str,
	preload_attr: &'static str,
	bundle_attr: &'static str,
	persistent_attr: &'static str,
}

const FUNCTION_BODY_TEMPLATE: &str = r##"(moduleUrl, paths, importModule) {
	const CFG = __VORMA_LAZY_STYLE_CONFIG__;
	const hooks = globalThis[Symbol.for(CFG.hostHooksKey)];
	if (hooks && typeof hooks.loadStyledModule === "function") {
		return hooks.loadStyledModule(moduleUrl, paths, importModule);
	}
	const LAZY_PROP = Symbol.for(CFG.lazyPropKey);
	const APPLY_PROP = Symbol.for(CFG.applyPropKey);
	let preload;
	if (moduleUrl !== "") {
		preload = document.createElement("link");
		preload.rel = "modulepreload";
		preload.href = moduleUrl;
		document.head.append(preload);
	}

	const order = [...new Set(paths)];
	const links = [
		...document.head.querySelectorAll('link[rel~="stylesheet"]'),
	];
	const targets = order.map((path) => {
		const href = new URL(path, document.baseURI).href;
		return links.find((link) => {
			return (
				link.href === href &&
				!link.disabled &&
				(link[LAZY_PROP] ||
					link[APPLY_PROP] ||
					(!link.media && link.sheet))
			);
		});
	});
	let previous;
	const ready = order.map((path, index) => {
		let link = targets[index];
		let loaded;
		if (link) {
			loaded =
				link[LAZY_PROP] ||
				(link[APPLY_PROP] && link[APPLY_PROP]());
		} else {
			link = document.createElement("link");
			link.rel = "stylesheet";
			link.href = path;
			link.setAttribute(CFG.preloadAttr, path);
			loaded = new Promise((resolve) => {
				link.onload = () => {
					link.removeAttribute(CFG.preloadAttr);
					link.setAttribute(CFG.bundleAttr, path);
					resolve(true);
				};
				link.onerror = () => {
					link.remove();
					resolve(false);
				};
			});
			link[LAZY_PROP] = loaded;
			document.head.insertBefore(
				link,
				previous ? previous.nextSibling : targets.find(Boolean) || null,
			);
		}
		link.setAttribute(CFG.persistentAttr, "");
		previous = link;
		return loaded;
	});
	return Promise.allSettled(ready)
		.then(() => importModule())
		.finally(() => preload?.remove());
}
"##;

fn rendered_body() -> &'static str {
	static BODY: LazyLock<String> = LazyLock::new(|| {
		let config = LazyStyleConfig {
			host_hooks_key: HOST_HOOKS_SYMBOL_KEY,
			lazy_prop_key: LAZY_STYLESHEET_SYMBOL_KEY,
			apply_prop_key: APPLY_PREPARED_STYLESHEET_SYMBOL_KEY,
			preload_attr: CSS_PRELOAD_ATTR,
			bundle_attr: CSS_BUNDLE_ATTR,
			persistent_attr: CSS_PERSISTENT_ATTR,
		};
		let config_json =
			serde_json::to_string(&config).expect("lazy stylesheet config serializes");
		FUNCTION_BODY_TEMPLATE.replace("__VORMA_LAZY_STYLE_CONFIG__", &config_json)
	});
	&BODY
}

pub(super) fn export_module() -> &'static str {
	static MODULE: LazyLock<String> = LazyLock::new(|| {
		format!(
			"/** Fetches a dynamic module and its styles together. The module evaluates after the styles settle. */\nexport default function loadStyledModule{}",
			rendered_body()
		)
	});
	&MODULE
}

pub(super) fn inline_function(name: &str) -> String {
	format!("function {name}{}", rendered_body())
}
