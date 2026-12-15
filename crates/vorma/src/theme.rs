use primitives_rs::html::{AttrValue, Child, Element};
use vorma_contract::contract::{
	THEME_CONFIG_ATTR, THEME_DARK_MEDIA_QUERY, THEME_PREFERENCE_DARK, THEME_PREFERENCE_LIGHT,
	THEME_PREFERENCE_SYSTEM, THEME_STORAGE_KEY,
};

/// The theme preference that Vorma uses when local storage has no valid value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemePreference {
	/// Use the light theme.
	Light,
	/// Use the dark theme.
	Dark,
	/// Follow the browser's preferred color scheme.
	#[default]
	System,
}

impl ThemePreference {
	/// The preference value in local storage and on the document root.
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Light => THEME_PREFERENCE_LIGHT,
			Self::Dark => THEME_PREFERENCE_DARK,
			Self::System => THEME_PREFERENCE_SYSTEM,
		}
	}
}

/// Overrides for [`crate::AppBuilder::theme_with`]. The defaults match [`crate::AppBuilder::theme`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemeConfig {
	/// Applications on the same origin share preferences unless they choose different keys.
	pub storage_key: String,
	/// Initial preference when storage is missing, invalid, or inaccessible.
	pub default_preference: ThemePreference,
}

impl Default for ThemeConfig {
	fn default() -> Self {
		Self {
			storage_key: THEME_STORAGE_KEY.to_owned(),
			default_preference: ThemePreference::System,
		}
	}
}

#[derive(Debug)]
pub(crate) struct ThemeScript {
	pub(crate) html: String,
	pub(crate) hash: String,
}

impl ThemeScript {
	pub(crate) fn new(config: &ThemeConfig) -> Self {
		// Both startup and the scoped client read this attribute. JSON preserves
		// control characters in storage keys across HTML parsing.
		let values =
			serde_json::to_string(&(&config.storage_key, config.default_preference.as_str()))
				.expect("string tuple");
		let script = format!(
			r#"(function(){{
const [key,initial]=JSON.parse(document.currentScript.getAttribute("{THEME_CONFIG_ATTR}"));
const light="{THEME_PREFERENCE_LIGHT}",dark="{THEME_PREFERENCE_DARK}",system="{THEME_PREFERENCE_SYSTEM}";
let preference=initial;
try{{const stored=window.localStorage.getItem(key);if(stored===light||stored===dark||stored===system)preference=stored;}}catch{{}}
const classes=document.documentElement.classList;
classes.remove(light,dark,system);classes.add(preference);
if(preference===system)classes.add(window.matchMedia("{THEME_DARK_MEDIA_QUERY}").matches?dark:light);
}})();"#
		);
		let hash = crate::build_output::to_csp_hash(&script);
		let html = Element::new("script")
			.set_attr(THEME_CONFIG_ATTR, AttrValue::Text(values))
			.add_child(Child::DangerousRawJs(script))
			.render()
			.expect("Vorma's theme script is valid HTML");
		Self { html, hash }
	}
}
