//! Browser markup for the development event stream and rebuild overlay.

use primitives_rs::html::escaping::escape_json_text_for_html_script;
use vorma_contract::dev_assets::DevBrowserConfig;

use crate::contract::{
	DEV_CLIENT_SCRIPT_PATH, DEV_CONFIG_ELEMENT_ID, DEV_OVERLAY_CSS_PATH, HREF_ATTR,
	JSON_MEDIA_TYPE, LINK_ELEMENT, REL_ATTR, STYLESHEET_REL,
};

pub(super) fn head_html() -> String {
	format!(
		r#"<{LINK_ELEMENT} {REL_ATTR}="{STYLESHEET_REL}" {HREF_ATTR}="{DEV_OVERLAY_CSS_PATH}">"#
	)
}

pub(super) fn body_html(events_url: &str, revision: u64) -> String {
	let config = DevBrowserConfig::new(events_url, revision);
	let config_json = serde_json::to_string(&config).expect("dev browser config serializes");
	let escaped_json = escape_json_text_for_html_script(&config_json);
	format!(
		r#"<script id="{DEV_CONFIG_ELEMENT_ID}" type="{JSON_MEDIA_TYPE}">{escaped_json}</script><script type="module" src="{DEV_CLIENT_SCRIPT_PATH}"></script>"#
	)
}
