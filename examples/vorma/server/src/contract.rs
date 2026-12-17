/// Liveness route owned by the host server.
pub const HEALTH_PATH: &str = "/healthz";

pub const OK_STATUS: &str = "ok";
pub const NOT_FOUND_BODY: &str = "Not found";
pub const NO_SNIFF: &str = "nosniff";
pub const NO_REFERRER: &str = "no-referrer";
pub const FALLBACK_CSP: &str = "default-src 'none'; frame-ancestors 'none'; sandbox";

pub(crate) const LANG: &str = "lang";
pub(crate) const ENGLISH: &str = "en";
pub(crate) const LINK: &str = "link";
pub(crate) const REL: &str = "rel";
pub(crate) const ICON: &str = "icon";
pub(crate) const TYPE: &str = "type";
pub(crate) const SVG: &str = "image/svg+xml";
pub(crate) const HREF: &str = "href";
pub(crate) const WORKSPACE_PACK_ID: &str = "workspace";
pub(crate) const SITE_TITLE: &str = "Vorma renderer example";
pub(crate) const WORKSPACE_NAME: &str = "Workspace";
pub(crate) const ROOT_VIEW: &str = "client/views/root.tsx";
pub(crate) const HOME_VIEW: &str = "client/views/home.tsx";
pub(crate) const ABOUT_VIEW: &str = "client/views/about.tsx";
pub(crate) const WORKSPACE_VIEW: &str = "client/views/workspace.tsx";
pub(crate) const WORKSPACE_SECTION_VIEW: &str = "client/views/workspace-section.tsx";
pub(crate) const WORKSPACE_NOTES_VIEW: &str = "client/views/workspace-notes.tsx";
pub(crate) const META: &str = "meta";
pub(crate) const NAME: &str = "name";
pub(crate) const VIEWPORT: &str = "viewport";
pub(crate) const CONTENT: &str = "content";
pub(crate) const DEVICE_VIEWPORT: &str = "width=device-width, initial-scale=1";

vorma::public_assets! {
	pub(crate) struct Assets = "../public" {
		FAVICON = "favicon.svg",
	}
}
