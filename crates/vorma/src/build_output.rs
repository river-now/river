//! The build output that `vorma build` or `vorma dev` writes into the build
//! directory: the build metadata and the published static public assets.
//!
//! In production the build never changes. In development, `vorma dev`
//! republishes the metadata, Vorma reads the metadata again for each request,
//! and a request that starts after a publication uses the new build from
//! start to finish.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use http::HeaderValue;
use primitives_rs::html::escaping::escape_style_text_content;
use primitives_rs::http::csp::csp_sha512_inline_content_hash_source;
use primitives_rs::io::bounded_reads::{ReadError, ReadOptions, read_to_end_async};
use primitives_rs::serialization::json::{JsonError, JsonLimits, deserialize_slice};
use serde::Deserialize;
use tokio::sync::Mutex;
use vorma_contract::contract::{
	AssetBase, BUILD_METADATA_FILE_NAME, BUILD_METADATA_FORMAT_VERSION, BUILD_PUBLIC_DIR_NAME,
	BuildMetadataDocument, CSP_SOURCE_SELF, DEFAULT_ASSET_URL_PREFIX, DeclarationContractBody,
	ImmediatePackMetadata, UNNAMED_BUILD_QUERY_VALUE, VIEW_PAYLOAD_QUERY_KEY,
	is_canonical_browser_origin, is_valid_immediate_pack_id, is_valid_published_file_name,
};
pub(crate) use vorma_contract::contract::{ClientModuleMetadata as ClientModule, RuntimeMode};

use crate::csp::{CspPolicy, CspPolicyError, DefaultCsp};

/// Whether `text` is one or more visible ASCII characters, `!` through `~`.
pub(crate) fn is_visible_ascii(text: &str) -> bool {
	!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Maximum byte size of a `metadata.json` file read into memory.
const MAX_BUILD_METADATA_BYTES: usize = 64 * 1024 * 1024;

/// Maximum JSON container depth accepted when parsing `metadata.json`.
const MAX_BUILD_METADATA_DEPTH: usize = 32;

const BUILD_METADATA_JSON_LIMITS: JsonLimits = JsonLimits {
	max_size: MAX_BUILD_METADATA_BYTES,
	max_depth: MAX_BUILD_METADATA_DEPTH,
};

/// A build ID as Vorma sends it in `x-vorma-client-build-id`: one or more
/// visible ASCII characters, `!` through `~`, so it has no whitespace. The
/// browser client sends the ID back in the same header and compares the
/// header's text with its own ID, and a header carries these characters
/// unchanged.
///
/// The ID cannot be `_` because a page read with the query parameter
/// `vorma-json=_` names no build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClientBuildId {
	text: String,
	header_value: HeaderValue,
}

impl ClientBuildId {
	pub(crate) fn parse(text: String) -> Result<Self, String> {
		if text == UNNAMED_BUILD_QUERY_VALUE {
			return Err(format!(
				"the client build ID cannot be {text:?} because a page read with `{VIEW_PAYLOAD_QUERY_KEY}={text}` names no build"
			));
		}
		match HeaderValue::from_str(&text) {
			Ok(header_value) if is_visible_ascii(&text) => Ok(Self { text, header_value }),
			_ => Err(format!(
				"the client build ID {text:?} is not one or more visible ASCII characters"
			)),
		}
	}

	pub(crate) fn as_str(&self) -> &str {
		&self.text
	}

	pub(crate) fn header_value(&self) -> &HeaderValue {
		&self.header_value
	}
}

/// Build-directory integrity, including the complete declaration document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeclarationsHash {
	text: String,
}

impl DeclarationsHash {
	pub(crate) fn parse(text: String) -> Result<Self, String> {
		if is_visible_ascii(&text) {
			Ok(Self { text })
		} else {
			Err(format!(
				"the declarations hash {text:?} is not one or more visible ASCII characters"
			))
		}
	}

	pub(crate) fn as_str(&self) -> &str {
		&self.text
	}
}

/// Browser build assets loaded from a build directory or [`TestBuild`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BrowserBuildAssets {
	pub(crate) runtime_mode: RuntimeMode,
	/// The URL path under which the server serves the files of the build
	/// directory's `public` directory, such as `/` or `/static/`.
	pub(crate) asset_path_prefix: String,
	pub(crate) external_asset_origin: bool,
	/// The names of the files in the build directory's `public` directory
	/// that the static public assets layer serves under
	/// `asset_base_url`, each with the immutable
	/// cache policy.
	pub(crate) static_public_asset_file_names: HashSet<String>,
	/// The critical CSS. [`BuildSnapshot::new`] escapes it for a `<style>`
	/// element.
	pub(crate) critical_css: String,
	/// Development HTML injected into `<head>`; absent from production metadata.
	pub(crate) dev_head_html: Option<String>,
	/// Development HTML injected at the end of `<body>`; absent from production metadata.
	pub(crate) dev_body_html: Option<String>,
	/// Canonical origin shared by the readiness header and the page CSP.
	pub(crate) dev_events_origin: Option<HeaderValue>,
	pub(crate) client_entry: ClientModule,
	/// Each view's module, by the pattern that the view states.
	pub(crate) client_views: BTreeMap<String, ClientModule>,
	pub(crate) error_views: BTreeMap<String, ClientModule>,
	/// Optional module for the declared not-found view.
	pub(crate) not_found_view: Option<ClientModule>,
	/// Bundled immediate transition packs keyed by pack identifier.
	pub(crate) immediate_packs: BTreeMap<String, ImmediatePackMetadata>,
}

/// Whether this application serves browser documents and assets or only API
/// endpoints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BuildAssets {
	Browser(Box<BrowserBuildAssets>),
	ApiOnly,
}

/// Everything one build determines about its own output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BuildMetadata {
	pub(crate) client_build_id: ClientBuildId,
	/// The hash of the declarations that the build read from the server
	/// binary.
	pub(crate) declarations_hash: DeclarationsHash,
	/// Each static public asset's source key and its published URL path.
	/// Always empty for [`BuildAssets::ApiOnly`].
	pub(crate) static_public_asset_urls: Arc<StaticPublicAssets>,
	pub(crate) assets: BuildAssets,
}

impl BuildMetadata {
	pub(crate) fn api_only(hash: String) -> Result<Self, String> {
		Ok(Self {
			client_build_id: ClientBuildId::parse(hash.clone())?,
			declarations_hash: DeclarationsHash::parse(hash)?,
			static_public_asset_urls: Arc::default(),
			assets: BuildAssets::ApiOnly,
		})
	}

	pub(crate) fn browser(&self) -> Option<&BrowserBuildAssets> {
		match &self.assets {
			BuildAssets::Browser(browser) => Some(browser),
			BuildAssets::ApiOnly => None,
		}
	}

	pub(crate) fn runtime_mode(&self) -> Option<RuntimeMode> {
		self.browser().map(|browser| browser.runtime_mode)
	}
}

/// A Rust reference declared with [`crate::public_assets!`]. The server
/// contains only the name and digest. The published bytes stay in the browser
/// build.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PublicAsset {
	name: &'static str,
	pub(crate) digest: &'static str,
}

impl PublicAsset {
	/// Exact source path relative to the declared public directory.
	pub const fn name(self) -> &'static str {
		self.name
	}
}

#[doc(hidden)]
pub struct PublicAssetDigest(pub &'static str);

#[doc(hidden)]
pub const fn checked_public_asset(
	name: &'static str,
	PublicAssetDigest(digest): PublicAssetDigest,
) -> PublicAsset {
	PublicAsset { name, digest }
}

/// A reference does not belong to the application's verified public assets.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MissingPublicAsset(pub PublicAsset);

impl std::fmt::Display for MissingPublicAsset {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(
			formatter,
			"public asset {:?} is missing or differs from its registered contents",
			self.0.name
		)
	}
}
impl std::error::Error for MissingPublicAsset {}

/// Each static public asset's published URL by its source file name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StaticPublicAssets {
	urls: BTreeMap<String, String>,
	registration: AssetRegistration,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum AssetRegistration {
	#[default]
	Test,
	Verified(BTreeMap<String, String>),
}

impl StaticPublicAssets {
	pub(crate) fn agrees_with(&self, required: &BTreeMap<String, String>) -> bool {
		matches!(&self.registration, AssetRegistration::Verified(digests) if digests==required)
	}

	/// Resolves a compiler-checked reference registered on this application.
	/// Using another application's reference without registering it is an error.
	pub fn url(&self, asset: PublicAsset) -> Result<&str, MissingPublicAsset> {
		if let AssetRegistration::Verified(digests) = &self.registration
			&& digests.get(asset.name).map(String::as_str) != Some(asset.digest)
		{
			return Err(MissingPublicAsset(asset));
		}
		self.lookup(asset.name).ok_or(MissingPublicAsset(asset))
	}

	/// Looks up a dynamic or optional name, such as a theme-dependent icon.
	/// Use [`Self::url`] for required assets.
	pub fn lookup(&self, src_file_name: &str) -> Option<&str> {
		self.urls.get(src_file_name).map(String::as_str)
	}
}

/// Builds the assets from pairs of a source file name and a published URL,
/// for example in a test that calls a handler directly.
impl<Name: Into<String>, Url: Into<String>, const COUNT: usize> From<[(Name, Url); COUNT]>
	for StaticPublicAssets
{
	fn from(pairs: [(Name, Url); COUNT]) -> Self {
		pairs.into_iter().collect()
	}
}

impl<Name: Into<String>, Url: Into<String>> FromIterator<(Name, Url)> for StaticPublicAssets {
	fn from_iter<Pairs: IntoIterator<Item = (Name, Url)>>(pairs: Pairs) -> Self {
		Self {
			urls: pairs
				.into_iter()
				.map(|(name, url)| (name.into(), url.into()))
				.collect(),
			registration: AssetRegistration::Test,
		}
	}
}

/// The stand-in for a client build that [`App::load_for_tests`](crate::App::load_for_tests)
/// loads so that a test can send requests to the application's service
/// without running `vorma build`.
///
/// The stand-in uses every declared route and supplies placeholder URLs for
/// its browser modules. It contains no files or critical CSS.
#[derive(Clone, Debug)]
pub struct TestBuild {
	/// The build's ID, which handlers read as `latest_known_client_build_id`
	/// and which a request's client build ID is compared with. As a build's ID,
	/// it must be one or more visible ASCII characters, `!` through `~`, so it
	/// has no whitespace, and it cannot be `_`, with which a page read names no
	/// build.
	pub client_build_id: String,
	/// The published URL of each static public asset by its source file name,
	/// which handlers read as `static_public_assets`. The service serves no
	/// file for these URLs.
	pub static_public_assets: StaticPublicAssets,
}

impl TestBuild {
	/// Builds placeholder client view module metadata for the declared view patterns.
	pub(crate) fn client_views(
		client_view_patterns: impl Iterator<Item = &'static str>,
	) -> BTreeMap<String, ClientModule> {
		client_view_patterns
			.enumerate()
			.map(|(index, pattern)| {
				(
					pattern.to_owned(),
					test_module(format!(
						"{DEFAULT_ASSET_URL_PREFIX}vorma-test-view-{index}.js"
					)),
				)
			})
			.collect()
	}

	/// Builds placeholder client module metadata for a declared not-found view.
	pub(crate) fn not_found_view(has_client_view: bool) -> Option<ClientModule> {
		has_client_view.then(|| {
			test_module(format!(
				"{DEFAULT_ASSET_URL_PREFIX}vorma-test-not-found-view.js"
			))
		})
	}

	/// Builds placeholder immediate-pack metadata for every declared pack.
	pub(crate) fn immediate_packs(
		contract: &DeclarationContractBody,
	) -> BTreeMap<String, ImmediatePackMetadata> {
		let mut packs = BTreeMap::new();
		for pack in &contract.immediate_packs {
			packs.insert(
				pack.id.clone(),
				ImmediatePackMetadata {
					styles: Vec::new(),
					import_url: format!("{DEFAULT_ASSET_URL_PREFIX}vorma-test-pack-{}.js", pack.id),
					dep_urls: Vec::new(),
					css_bundle_urls: Vec::new(),
				},
			);
		}
		packs
	}

	/// The metadata of the stand-in build with this client build ID, built
	/// for the declarations with this hash.
	pub(crate) fn into_metadata(
		self,
		client_build_id: ClientBuildId,
		declarations_hash: DeclarationsHash,
		client_view_patterns: impl Iterator<Item = &'static str>,
		has_not_found_client_view: bool,
		error_patterns: Vec<String>,
		immediate_packs: BTreeMap<String, ImmediatePackMetadata>,
	) -> BuildMetadata {
		BuildMetadata {
			client_build_id,
			declarations_hash,
			static_public_asset_urls: Arc::new(self.static_public_assets),
			assets: BuildAssets::Browser(Box::new(BrowserBuildAssets {
				runtime_mode: RuntimeMode::Prod,
				asset_path_prefix: DEFAULT_ASSET_URL_PREFIX.to_owned(),
				external_asset_origin: false,
				static_public_asset_file_names: HashSet::new(),
				critical_css: String::new(),
				dev_head_html: None,
				dev_body_html: None,
				dev_events_origin: None,
				client_entry: test_module(format!(
					"{DEFAULT_ASSET_URL_PREFIX}vorma-test-build-client-entry.js"
				)),
				client_views: Self::client_views(client_view_patterns),
				error_views: error_patterns
					.into_iter()
					.enumerate()
					.map(|(index, pattern)| {
						(
							pattern,
							test_module(format!(
								"{DEFAULT_ASSET_URL_PREFIX}vorma-test-error-{index}.js"
							)),
						)
					})
					.collect(),
				not_found_view: Self::not_found_view(has_not_found_client_view),
				immediate_packs,
			})),
		}
	}
}

fn test_module(import_url: String) -> ClientModule {
	ClientModule {
		import_url,
		dep_urls: Vec::new(),
		css_bundle_urls: Vec::new(),
	}
}

/// For each Content-Security-Policy directive, every source that Vorma's own
/// content needs. Each source is complete and quoted where CSP requires it,
/// such as `'self'` or `'sha512-…'`, so an application can put a list into its
/// directive as it is. A directive that Vorma's content does not use has an
/// empty list.
///
/// Build-derived sources are identical across requests of one build or
/// development session:
///
/// - `script_src` contains `'self'`, for the browser modules that pages load,
///   the optional theme script hashes, and any external origins (`scheme://authority` or scheme-relative
///   `authority`) of built script URLs. Development and production share
///   identical `script_src` values because development browser controls load
///   from an external same-origin module.
/// - `style_src` contains `'self'`, for the stylesheets that pages load, the
///   SHA-512 hash of any critical CSS that pages inline, and any external
///   origins of built stylesheet URLs. When Vorma assembles the default
///   `Content-Security-Policy` header for an HTML document response, it also
///   appends the SHA-512 hash of every surviving framework-managed structured
///   `<style>` head element (`HeadElement`) for that response.
/// - `connect_src` contains `'self'`, for the navigation and endpoint requests
///   that the browser client makes, plus the loopback HTTP event stream origin
///   under `vorma dev`.
/// - `img_src` and `font_src` contain `'self'`, for the files that built
///   stylesheets reference, plus any external origins of built image and font
///   asset URLs.
/// - `worker_src` is empty.
///
/// An endpoint call has no inline content, so the middleware context of an
/// endpoint call has empty lists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CspSources {
	/// Sources for `script-src`.
	pub script_src: Vec<String>,
	/// Sources for `style-src`.
	pub style_src: Vec<String>,
	/// Sources for `connect-src`.
	pub connect_src: Vec<String>,
	/// Sources for `img-src`.
	pub img_src: Vec<String>,
	/// Sources for `font-src`.
	pub font_src: Vec<String>,
	/// Sources for `worker-src`.
	pub worker_src: Vec<String>,
}

/// One build's metadata with the values that every request served from it
/// uses.
#[derive(Debug)]
pub(crate) struct BuildSnapshot {
	/// Only browser builds publish an executable module graph.
	pub(crate) runtime_version: Option<HeaderValue>,
	pub(crate) theme: Option<Arc<crate::theme::ThemeScript>>,
	pub(crate) metadata: BuildMetadata,
	/// The sources that a page response needs for Vorma's own content.
	pub(crate) page_csp_sources: Arc<CspSources>,
	/// Precomputed strict default `Content-Security-Policy` header value for
	/// HTML document responses without extra structured `<style>` head elements.
	pub(crate) default_strict_csp_header: Result<HeaderValue, CspPolicyError>,
	/// Each snapshot belongs to one loaded app and shares its baseline check
	/// across all requests. Document rendering still evaluates custom policies.
	default_csp_check: OnceLock<Result<(), Arc<CspPolicyError>>>,
}

/// The quoted hash source of the content of an inline `<style>` or `<script>`
/// element that Vorma writes, as a browser hashes the text that it builds from
/// that content.
pub(crate) fn to_csp_hash(content: &str) -> String {
	quote_csp_source(&csp_sha512_inline_content_hash_source(content))
}

fn quote_csp_source(source: &str) -> String {
	format!("'{source}'")
}

impl BuildSnapshot {
	/// HTML serialization and the page CSP hash both use the same escaped style text.
	/// The development stylesheet response uses the original CSS bytes.
	pub(crate) fn new(
		metadata: BuildMetadata,
		theme: Option<Arc<crate::theme::ThemeScript>>,
	) -> Self {
		let runtime_version = metadata
			.browser()
			.map(|browser| browser_runtime_version(browser, &metadata.client_build_id));
		let mut sources = read_csp_sources(&metadata);
		if let Some(script) = &theme {
			push_unique_csp_source(&mut sources.script_src, script.hash.clone());
			push_unique_csp_source(&mut sources.script_src, script.metadata_hash.clone());
		}
		let page_csp_sources = Arc::new(sources);
		let default_strict_csp_header =
			HeaderValue::try_from(CspPolicy::strict_defaults(&page_csp_sources));
		Self {
			runtime_version,
			theme,
			page_csp_sources,
			default_strict_csp_header,
			default_csp_check: OnceLock::new(),
			metadata,
		}
	}

	pub(crate) fn validate_default_csp(
		&self,
		policy: &DefaultCsp,
	) -> Result<(), Arc<CspPolicyError>> {
		self.default_csp_check
			.get_or_init(|| {
				match policy {
					DefaultCsp::Strict => self
						.default_strict_csp_header
						.as_ref()
						.map(|_| ())
						.map_err(Clone::clone),
					DefaultCsp::Custom(policy_fn) => {
						HeaderValue::try_from(policy_fn(&self.page_csp_sources)).map(|_| ())
					}
					DefaultCsp::DangerousDisabled => Ok(()),
				}
				.map_err(Arc::new)
			})
			.clone()
	}
}

/// A running document can accept fresh leaves and styles. It cannot reuse an
/// entry or an independently imported singleton (e.g. a React context) with
/// different bytes. Include the shared static imports of views and immediate
/// packs even when the entry does not import those dependencies.
fn browser_runtime_version(browser: &BrowserBuildAssets, build_id: &ClientBuildId) -> HeaderValue {
	let entry = &browser.client_entry;
	if browser.runtime_mode == RuntimeMode::Dev {
		// The dev publisher reuses an ID only for a verified live transition.
		// These changes replace the entire affected view graph together. A
		// critical style can also be replaced independently of the JS graph.
		// Keep every potentially retained module in the identity.
		let identity = serde_json::to_vec(&(
			build_id.as_str(),
			&entry.import_url,
			&entry.dep_urls,
			browser
				.error_views
				.iter()
				.map(|(pattern, module)| (pattern, &module.import_url, &module.dep_urls))
				.collect::<Vec<_>>(),
			browser
				.not_found_view
				.as_ref()
				.map(|view| (&view.import_url, &view.dep_urls)),
			browser
				.immediate_packs
				.iter()
				.map(|(id, module)| (id, &module.import_url, &module.dep_urls))
				.collect::<Vec<_>>(),
		))
		.expect("development module identities serialize");
		return HeaderValue::try_from(blake3::hash(&identity).to_hex().as_str())
			.expect("hex runtime identity");
	}
	let mut shared = std::collections::BTreeSet::new();
	let mut owners = std::collections::BTreeMap::new();
	let views = browser
		.client_views
		.values()
		.chain(browser.error_views.values())
		.chain(&browser.not_found_view)
		.map(|module| (&module.import_url, &module.dep_urls));
	let packs = browser
		.immediate_packs
		.values()
		.map(|pack| (&pack.import_url, &pack.dep_urls));
	for (import_url, dep_urls) in views.chain(packs) {
		for url in std::iter::once(import_url).chain(dep_urls) {
			if let Some(owner) = owners.insert(url, import_url)
				&& owner != import_url
			{
				shared.insert(url);
			}
		}
	}
	let identity = serde_json::to_vec(&(
		&entry.import_url,
		&entry.dep_urls,
		&entry.css_bundle_urls,
		&browser.critical_css,
		shared,
	))
	.expect("browser module identities serialize");
	HeaderValue::try_from(blake3::hash(&identity).to_hex().as_str()).expect("hex runtime identity")
}

fn read_csp_sources(metadata: &BuildMetadata) -> CspSources {
	let own_origin = || vec![CSP_SOURCE_SELF.to_owned()];
	let mut sources = CspSources {
		script_src: own_origin(),
		// The browser inserts structured navigation rules through the CSSOM
		// of an empty style element. No future CSS text needs inline permission.
		style_src: vec![CSP_SOURCE_SELF.to_owned(), to_csp_hash("")],
		connect_src: own_origin(),
		img_src: own_origin(),
		font_src: own_origin(),
		worker_src: Vec::new(),
	};
	if let Some(browser) = metadata.browser() {
		if !browser.critical_css.is_empty() {
			sources
				.style_src
				.push(to_csp_hash(&escape_style_text_content(
					&browser.critical_css,
				)));
		}
		if let Some(origin) = &browser.dev_events_origin {
			sources
				.connect_src
				.push(origin.to_str().expect("ASCII event origin").to_owned());
		}
		for module in std::iter::once(&browser.client_entry)
			.chain(browser.client_views.values())
			.chain(browser.error_views.values())
			.chain(browser.not_found_view.iter())
		{
			for script_url in std::iter::once(&module.import_url).chain(module.dep_urls.iter()) {
				if let Some(origin) = extract_external_csp_source(script_url) {
					push_unique_csp_source(&mut sources.script_src, origin);
				}
			}
			for style_url in &module.css_bundle_urls {
				if let Some(origin) = extract_external_csp_source(style_url) {
					push_unique_csp_source(&mut sources.style_src, origin);
				}
			}
		}
		for pack in browser.immediate_packs.values() {
			for script_url in std::iter::once(&pack.import_url).chain(pack.dep_urls.iter()) {
				if let Some(origin) = extract_external_csp_source(script_url) {
					push_unique_csp_source(&mut sources.script_src, origin);
				}
			}
			for style_url in &pack.css_bundle_urls {
				if let Some(origin) = extract_external_csp_source(style_url) {
					push_unique_csp_source(&mut sources.style_src, origin);
				}
			}
		}
	}
	for asset_url in metadata.static_public_asset_urls.urls.values() {
		record_static_public_asset_csp_source(&mut sources, asset_url);
	}
	sources
}

pub(crate) fn push_unique_csp_source(sources: &mut Vec<String>, candidate: String) {
	if !sources.iter().any(|existing| existing == &candidate) {
		sources.push(candidate);
	}
}

fn extract_external_csp_source(url: &str) -> Option<String> {
	if let Some(rest) = url.strip_prefix("//") {
		let authority = extract_host_authority(rest)?;
		return Some(authority.to_owned());
	}
	if let Some((scheme, rest)) = url.split_once("://") {
		if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
			return None;
		}
		let authority = extract_host_authority(rest)?;
		return Some(format!("{}://{authority}", scheme.to_ascii_lowercase()));
	}
	None
}

fn extract_host_authority(rest: &str) -> Option<&str> {
	let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
	let host_port = authority
		.rsplit_once('@')
		.map_or(authority, |(_, host_port)| host_port);
	(!host_port.is_empty()).then_some(host_port)
}

fn record_static_public_asset_csp_source(sources: &mut CspSources, url: &str) {
	let Some(origin) = extract_external_csp_source(url) else {
		return;
	};
	let path = url.split(['?', '#']).next().unwrap_or(url);
	let extension = path
		.rsplit_once('.')
		.map_or("", |(_, extension)| extension)
		.to_ascii_lowercase();
	match extension.as_str() {
		"woff" | "woff2" | "ttf" | "otf" | "ttc" => {
			push_unique_csp_source(&mut sources.font_src, origin);
		}
		"avif" | "bmp" | "gif" | "ico" | "jpg" | "jpeg" | "png" | "svg" | "webp" => {
			push_unique_csp_source(&mut sources.img_src, origin);
		}
		"css" => {
			push_unique_csp_source(&mut sources.style_src, origin);
		}
		"js" | "mjs" => {
			push_unique_csp_source(&mut sources.script_src, origin);
		}
		_ => {}
	}
}

/// The build output is missing or unreadable.
#[derive(Debug)]
pub(crate) struct BuildOutputError {
	pub(crate) message: String,
	pub(crate) source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl fmt::Display for BuildOutputError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str(&self.message)
	}
}

impl std::error::Error for BuildOutputError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		self.source
			.as_deref()
			.map(|source| source as &(dyn std::error::Error + 'static))
	}
}

/// The build directory and its current build.
pub(crate) struct BuildOutput {
	source: BuildSource,
}

enum BuildSource {
	Prod {
		public_dir: PathBuf,
		snapshot: Arc<BuildSnapshot>,
	},
	Dev {
		metadata_path: PathBuf,
		public_dir: PathBuf,
		current: Mutex<DevBuildReads>,
	},
	InMemory {
		snapshot: Arc<BuildSnapshot>,
	},
}

struct DevBuildReads {
	build: DevBuild,
	sequence: u64,
}

#[derive(Clone)]
pub(crate) struct BuildRead {
	pub(crate) sequence: u64,
	pub(crate) result: Result<Arc<BuildSnapshot>, Arc<BuildOutputError>>,
}

struct ParsedBuild {
	bytes: Vec<u8>,
	snapshot: Arc<BuildSnapshot>,
}

/// A rejected observation retains the last parsed build and its exact failure.
enum DevBuild {
	Ready {
		current: Arc<ParsedBuild>,
	},
	Rejected {
		current: Arc<ParsedBuild>,
		bytes: Vec<u8>,
		error: Arc<BuildOutputError>,
	},
}

impl DevBuild {
	fn current(&self) -> &Arc<ParsedBuild> {
		match self {
			Self::Ready { current } | Self::Rejected { current, .. } => current,
		}
	}
}

impl BuildOutput {
	/// Reads the build output that the build directory holds.
	pub(crate) async fn load(
		build_dir: &Path,
		theme: Option<&crate::ThemeConfig>,
	) -> Result<(Self, Arc<BuildSnapshot>), BuildOutputError> {
		let metadata_path = build_dir.join(BUILD_METADATA_FILE_NAME);
		let bytes = read_metadata_bytes(&metadata_path)
			.await
			.map_err(|error| match error {
				ReadError::Io(io_error) if io_error.kind() == ErrorKind::NotFound => {
					BuildOutputError {
						message: format!(
							"Vorma found no {BUILD_METADATA_FILE_NAME} in the build directory {}. Run vorma build or vorma dev before starting the application.",
							build_dir.display()
						),
						source: Some(Box::new(io_error)),
					}
				}
				other => BuildOutputError {
					message: format!("Vorma could not read {}: {other}", metadata_path.display()),
					source: Some(Box::new(other)),
				},
			})?;
		let metadata = parse_metadata(&metadata_path, &bytes)?;
		let snapshot = Arc::new(BuildSnapshot::new(
			metadata,
			theme.map(crate::theme::ThemeScript::new).map(Arc::new),
		));
		let public_dir = build_dir.join(BUILD_PUBLIC_DIR_NAME);
		let source = match snapshot
			.metadata
			.runtime_mode()
			.expect("disk build metadata always represents a browser build")
		{
			RuntimeMode::Prod => BuildSource::Prod {
				public_dir,
				snapshot: Arc::clone(&snapshot),
			},
			RuntimeMode::Dev => BuildSource::Dev {
				metadata_path,
				public_dir,
				current: Mutex::new(DevBuildReads {
					sequence: 0,
					build: DevBuild::Ready {
						current: Arc::new(ParsedBuild {
							bytes,
							snapshot: Arc::clone(&snapshot),
						}),
					},
				}),
			},
		};
		Ok((Self { source }, snapshot))
	}

	/// An API-only app or a production build for tests. Neither has a build
	/// directory or files for static public assets.
	pub(crate) fn from_snapshot(snapshot: Arc<BuildSnapshot>) -> Self {
		Self {
			source: BuildSource::InMemory { snapshot },
		}
	}

	pub(crate) fn is_dev(&self) -> bool {
		matches!(self.source, BuildSource::Dev { .. })
	}

	/// The directory that holds the published static public assets.
	pub(crate) fn public_dir(&self) -> Option<&Path> {
		match &self.source {
			BuildSource::Prod { public_dir, .. } | BuildSource::Dev { public_dir, .. } => {
				Some(public_dir)
			}
			BuildSource::InMemory { .. } => None,
		}
	}

	/// Reuse the request's previous read while it is current. A fresh read gets
	/// its sequence under the same lock so that plan updates can follow read order.
	pub(crate) async fn read_snapshot(&self, cached: Option<BuildRead>) -> BuildRead {
		match &self.source {
			BuildSource::Prod { snapshot, .. } | BuildSource::InMemory { snapshot } => BuildRead {
				sequence: 0,
				result: Ok(Arc::clone(snapshot)),
			},
			BuildSource::Dev {
				metadata_path,
				current,
				..
			} => {
				let mut current = current.lock().await;
				if let Some(cached) = cached
					&& cached.sequence == current.sequence
				{
					return cached;
				}
				let result = read_dev_snapshot(metadata_path, &mut current.build).await;
				current.sequence += 1;
				BuildRead {
					sequence: current.sequence,
					result,
				}
			}
		}
	}
}

async fn read_metadata_bytes(path: &Path) -> Result<Vec<u8>, ReadError> {
	let mut file = tokio::fs::File::open(path).await.map_err(ReadError::Io)?;
	let mut bytes = Vec::new();
	read_to_end_async(
		&mut file,
		&mut bytes,
		ReadOptions {
			max_size: MAX_BUILD_METADATA_BYTES,
		},
	)
	.await?;
	Ok(bytes)
}

/// Reads the development build's metadata file and updates the state of the
/// development build, which the caller holds locked.
async fn read_dev_snapshot(
	metadata_path: &Path,
	state: &mut DevBuild,
) -> Result<Arc<BuildSnapshot>, Arc<BuildOutputError>> {
	let bytes = match read_metadata_bytes(metadata_path).await {
		Ok(bytes) => bytes,
		Err(error) => {
			return Err(report_build_output_error(BuildOutputError {
				message: format!("Vorma could not read {}", metadata_path.display()),
				source: Some(Box::new(error)),
			}));
		}
	};
	if bytes == state.current().bytes {
		let current = Arc::clone(state.current());
		let snapshot = Arc::clone(&current.snapshot);
		*state = DevBuild::Ready { current };
		return Ok(snapshot);
	}
	if let DevBuild::Rejected {
		bytes: failed_bytes,
		error,
		..
	} = &*state
		&& *failed_bytes == bytes
	{
		return Err(Arc::clone(error));
	}
	let metadata = parse_metadata(metadata_path, &bytes).and_then(|metadata| {
		if metadata.runtime_mode() != Some(RuntimeMode::Dev) {
			return Err(BuildOutputError {
				message: format!(
					"{} holds a production build in a development process",
					metadata_path.display()
				),
				source: None,
			});
		}
		if metadata.declarations_hash != state.current().snapshot.metadata.declarations_hash
			|| metadata.static_public_asset_urls.registration
				!= state
					.current()
					.snapshot
					.metadata
					.static_public_asset_urls
					.registration
		{
			return Err(BuildOutputError {
				message: format!(
					"{} was built for different server declarations",
					metadata_path.display()
				),
				source: None,
			});
		}
		Ok(metadata)
	});
	match metadata {
		Ok(metadata) => {
			let snapshot = Arc::new(BuildSnapshot::new(
				metadata,
				state.current().snapshot.theme.clone(),
			));
			*state = DevBuild::Ready {
				current: Arc::new(ParsedBuild {
					bytes,
					snapshot: Arc::clone(&snapshot),
				}),
			};
			Ok(snapshot)
		}
		Err(error) => {
			let error = report_build_output_error(error);
			*state = DevBuild::Rejected {
				current: Arc::clone(state.current()),
				bytes,
				error: Arc::clone(&error),
			};
			Err(error)
		}
	}
}

fn report_build_output_error(error: BuildOutputError) -> Arc<BuildOutputError> {
	tracing::error!(
		error = &error as &(dyn std::error::Error + 'static),
		"Vorma could not read the build"
	);
	Arc::new(error)
}

/// The only field that every format of the metadata file shares.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MetadataFormat {
	format_version: Option<u32>,
}

fn parse_dev_events_origin(value: &str) -> Option<HeaderValue> {
	// The browser compares this header with URL.origin, which uses canonical spelling.
	if !is_canonical_browser_origin(value) {
		return None;
	}
	HeaderValue::from_str(value).ok()
}

fn parse_metadata(path: &Path, bytes: &[u8]) -> Result<BuildMetadata, BuildOutputError> {
	let not_metadata = |error: JsonError| BuildOutputError {
		message: format!("{} is not Vorma build metadata", path.display()),
		source: Some(Box::new(error)),
	};
	let version_mismatch = |found: Option<u32>| {
		let found = found.map_or_else(|| "none".to_owned(), |version| version.to_string());
		BuildOutputError {
			message: format!(
				"{} has build metadata format version {found}, but this version of the vorma crate reads format version {BUILD_METADATA_FORMAT_VERSION}. Rebuild with matching versions of the vorma-build and vorma crates.",
				path.display()
			),
			source: None,
		}
	};
	// Fast path: deserialize the complete metadata in a single JSON pass.
	let doc: BuildMetadataDocument = match deserialize_slice(bytes, BUILD_METADATA_JSON_LIMITS) {
		Ok(doc) => doc,
		Err(error) => {
			if let Ok(format) =
				deserialize_slice::<MetadataFormat>(bytes, BUILD_METADATA_JSON_LIMITS)
				&& format.format_version != Some(BUILD_METADATA_FORMAT_VERSION)
			{
				return Err(version_mismatch(format.format_version));
			}
			return Err(not_metadata(error));
		}
	};
	if doc.format_version != BUILD_METADATA_FORMAT_VERSION {
		return Err(version_mismatch(Some(doc.format_version)));
	}
	let client_build_id =
		ClientBuildId::parse(doc.client_build_id).map_err(|problem| BuildOutputError {
			message: format!("{} is invalid: {problem}", path.display()),
			source: None,
		})?;
	let declarations_hash =
		DeclarationsHash::parse(doc.declarations_hash).map_err(|problem| BuildOutputError {
			message: format!("{} is invalid: {problem}", path.display()),
			source: None,
		})?;
	let Some(base) = AssetBase::parse(&doc.asset_base_url) else {
		return Err(BuildOutputError {
			message: format!("{} has an invalid asset base URL", path.display()),
			source: None,
		});
	};
	for required in doc.required_public_assets.keys() {
		if doc
			.static_public_asset_urls
			.get(required)
			.is_none_or(String::is_empty)
		{
			return Err(BuildOutputError {
				message: format!(
					"{} is missing the required public asset {required:?}",
					path.display()
				),
				source: None,
			});
		}
	}
	for file_name in &doc.static_public_asset_file_names {
		if !is_valid_published_file_name(file_name) {
			return Err(BuildOutputError {
				message: format!(
					"{} is invalid: staticPublicAssetFileNames contains an invalid relative path {file_name:?}",
					path.display()
				),
				source: None,
			});
		}
	}
	if doc.runtime_mode == RuntimeMode::Prod
		&& (doc.dev_head_html.is_some() || doc.dev_body_html.is_some() || doc.dev_csp.is_some())
	{
		return Err(BuildOutputError {
			message: format!(
				"{} is invalid: production build metadata must not contain devHeadHtml, devBodyHtml, or devCsp",
				path.display()
			),
			source: None,
		});
	}
	let dev_events_origin = doc.dev_csp.map(|csp| {
		parse_dev_events_origin(&csp.events_origin).ok_or_else(|| BuildOutputError {
			message: format!(
				"{} has an invalid development event origin. Expected a canonical HTTPS or loopback HTTP origin.",
				path.display()
			),
			source: None,
		})
	}).transpose()?;
	for id in doc.immediate_packs.keys() {
		if !is_valid_immediate_pack_id(id) {
			return Err(BuildOutputError {
				message: format!(
					"{} is invalid: invalid immediate pack ID {id:?}",
					path.display()
				),
				source: None,
			});
		}
	}
	Ok(BuildMetadata {
		client_build_id,
		declarations_hash,
		static_public_asset_urls: Arc::new(StaticPublicAssets {
			urls: doc.static_public_asset_urls,
			registration: AssetRegistration::Verified(doc.required_public_assets),
		}),
		assets: BuildAssets::Browser(Box::new(BrowserBuildAssets {
			runtime_mode: doc.runtime_mode,
			asset_path_prefix: base.path.to_owned(),
			external_asset_origin: base.origin.is_some(),
			static_public_asset_file_names: doc
				.static_public_asset_file_names
				.into_iter()
				.collect(),
			critical_css: doc.critical_css,
			dev_head_html: doc.dev_head_html,
			dev_body_html: doc.dev_body_html,
			dev_events_origin,
			client_entry: doc.client_entry,
			client_views: doc.client_views,
			error_views: doc.error_views,
			not_found_view: doc.not_found_view,
			immediate_packs: doc.immediate_packs,
		})),
	})
}
