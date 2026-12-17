//! Content-Security-Policy header assembly from Vorma's build-derived
//! [`CspSources`].

use std::borrow::Cow;
use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;

use http::HeaderValue;
use vorma_contract::contract::{
	CSP_DIRECTIVE_BASE_URI, CSP_DIRECTIVE_CONNECT_SRC, CSP_DIRECTIVE_DEFAULT_SRC,
	CSP_DIRECTIVE_FONT_SRC, CSP_DIRECTIVE_FORM_ACTION, CSP_DIRECTIVE_FRAME_ANCESTORS,
	CSP_DIRECTIVE_IMG_SRC, CSP_DIRECTIVE_SCRIPT_SRC, CSP_DIRECTIVE_STYLE_SRC,
	CSP_DIRECTIVE_WORKER_SRC, CSP_SOURCE_NONE, CSP_SOURCE_SELF,
};

use crate::build_output::{BuildSnapshot, CspSources, push_unique_csp_source, to_csp_hash};
use crate::document::{PreparedHead, PreparedHeadItem};

/// Validation error returned when serializing an invalid [`CspPolicy`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CspPolicyError {
	/// A CSP directive name was empty or contained characters outside ASCII
	/// letters, ASCII digits, and `-`.
	InvalidDirectiveName {
		/// Invalid directive name.
		name: String,
	},
	/// A value-bearing CSP directive was configured with zero source tokens.
	/// Use [`CspPolicy::set_flag_directive`] for valueless directives, or pass
	/// `["'none'"]` to block all sources on a fetch directive.
	EmptyDirectiveValues {
		/// Directive name with no source tokens.
		directive: String,
	},
	/// A CSP directive value token was empty or contained whitespace, `;`, `,`,
	/// or non-visible ASCII characters.
	InvalidSourceToken {
		/// Directive name containing the invalid token.
		directive: String,
		/// Invalid token.
		token: String,
	},
}

impl fmt::Display for CspPolicyError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::InvalidDirectiveName { name } => {
				write!(formatter, "invalid CSP directive name {name:?}")
			}
			Self::EmptyDirectiveValues { directive } => {
				write!(
					formatter,
					"CSP directive {directive:?} has no source tokens; use set_flag_directive for valueless directives or pass \"'none'\""
				)
			}
			Self::InvalidSourceToken { directive, token } => {
				write!(
					formatter,
					"invalid CSP source token {token:?} in directive {directive:?}"
				)
			}
		}
	}
}

impl StdError for CspPolicyError {}

fn is_valid_directive_name(name: &str) -> bool {
	!name.is_empty()
		&& name
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn is_valid_source_token(token: &str) -> bool {
	!token.is_empty()
		&& token
			.bytes()
			.all(|byte| matches!(byte, 0x21..=0x7E) && byte != b';' && byte != b',')
}

fn sources_or_none(sources: &[String]) -> Vec<String> {
	if sources.is_empty() {
		vec![CSP_SOURCE_NONE.to_owned()]
	} else {
		sources.to_vec()
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DirectiveValue {
	Sources(Vec<String>),
	Flag,
}

/// A Content-Security-Policy header builder that starts from Vorma's required
/// sources and lets an application extend or replace directives.
///
/// `CspPolicy` implements `TryFrom<CspPolicy> for http::HeaderValue`, so it can
/// be passed directly to `set_header(header::CONTENT_SECURITY_POLICY, policy)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[must_use]
pub struct CspPolicy {
	directives: Vec<(String, DirectiveValue)>,
}

impl CspPolicy {
	/// Creates an empty policy with no directives.
	pub fn new() -> Self {
		Self::default()
	}

	/// Creates a strict default policy that admits the sources that Vorma needs
	/// for page scripts, styles, API requests, images, fonts, and development
	/// sessions, and denies unlisted directives (`default-src 'none'`,
	/// `base-uri 'none'`, `frame-ancestors 'none'`, `form-action 'self'`,
	/// `worker-src 'none'`).
	///
	/// Because `style-src` omits `'unsafe-inline'`, HTML `style="..."`
	/// attributes (including `setAttribute("style", ...)`) are blocked, while
	/// direct JavaScript CSSOM style property updates (such as React's
	/// `style={{ ... }}`) continue to work and surviving structured `<style>`
	/// head elements (`HeadElement`) are hashed automatically with `SHA-512`.
	/// The empty stylesheet hash lets the client create a sheet and insert
	/// new structured rules during navigation. Raw HTML receives no such handling.
	/// External image URLs, `data:` URLs, external fonts, external API or
	/// WebSocket origins, `<video>`/`<audio>` media, embedded iframes, web
	/// workers, and third-party scripts are blocked until you extend the policy
	/// through [`crate::AppBuilder::csp_policy`] or a per-route
	/// `Content-Security-Policy` header.
	pub fn strict_defaults(sources: &CspSources) -> Self {
		Self::new()
			.set_directive(CSP_DIRECTIVE_DEFAULT_SRC, [CSP_SOURCE_NONE])
			.set_directive(
				CSP_DIRECTIVE_SCRIPT_SRC,
				sources_or_none(&sources.script_src),
			)
			.set_directive(CSP_DIRECTIVE_STYLE_SRC, sources_or_none(&sources.style_src))
			.set_directive(
				CSP_DIRECTIVE_CONNECT_SRC,
				sources_or_none(&sources.connect_src),
			)
			.set_directive(CSP_DIRECTIVE_IMG_SRC, sources_or_none(&sources.img_src))
			.set_directive(CSP_DIRECTIVE_FONT_SRC, sources_or_none(&sources.font_src))
			.set_directive(
				CSP_DIRECTIVE_WORKER_SRC,
				sources_or_none(&sources.worker_src),
			)
			.set_directive(CSP_DIRECTIVE_BASE_URI, [CSP_SOURCE_NONE])
			.set_directive(CSP_DIRECTIVE_FRAME_ANCESTORS, [CSP_SOURCE_NONE])
			.set_directive(CSP_DIRECTIVE_FORM_ACTION, [CSP_SOURCE_SELF])
	}

	/// Sets or replaces the values for one value-bearing CSP directive,
	/// preserving directive order when replacing an existing directive.
	///
	/// Passing an empty iterator fails validation when formatting the policy.
	/// Use [`Self::set_flag_directive`] for valueless directives such as
	/// `upgrade-insecure-requests` or `sandbox`, or pass `["'none'"]` to block
	/// all sources on a fetch directive.
	pub fn set_directive<Value: Into<String>>(
		mut self,
		name: impl Into<String>,
		values: impl IntoIterator<Item = Value>,
	) -> Self {
		let name = name.into();
		let values = DirectiveValue::Sources(values.into_iter().map(Into::into).collect());
		if let Some((_, existing)) = self
			.directives
			.iter_mut()
			.find(|(existing_name, _)| existing_name.eq_ignore_ascii_case(&name))
		{
			*existing = values;
		} else {
			self.directives.push((name, values));
		}
		self
	}

	/// Sets or replaces a valueless flag directive such as
	/// `upgrade-insecure-requests` or `sandbox`, preserving directive order
	/// when replacing an existing directive.
	pub fn set_flag_directive(mut self, name: impl Into<String>) -> Self {
		let name = name.into();
		if let Some((_, existing)) = self
			.directives
			.iter_mut()
			.find(|(existing_name, _)| existing_name.eq_ignore_ascii_case(&name))
		{
			*existing = DirectiveValue::Flag;
		} else {
			self.directives.push((name, DirectiveValue::Flag));
		}
		self
	}

	/// Authorizes these exact inline script contents under `script-src`.
	/// Pass only application-trusted JavaScript. Vorma hashes the text as the
	/// browser parses it and quotes the resulting SHA-512 source.
	pub fn allow_inline_script(self, trusted_script: &str) -> Self {
		self.add_sources(CSP_DIRECTIVE_SCRIPT_SRC, [to_csp_hash(trusted_script)])
	}

	/// Appends additional sources to a CSP directive. If the directive is absent,
	/// adds it. If the directive holds only `'none'` or is a valueless flag
	/// directive, replaces it with the added sources.
	pub fn add_sources<Value: Into<String>>(
		mut self,
		directive: impl Into<String>,
		sources: impl IntoIterator<Item = Value>,
	) -> Self {
		let directive = directive.into();
		let mut additions = Vec::new();
		for source in sources.into_iter().map(Into::into) {
			if !additions.contains(&source) {
				additions.push(source);
			}
		}
		if additions.is_empty() {
			return self;
		}
		if let Some((_, existing)) = self
			.directives
			.iter_mut()
			.find(|(existing_name, _)| existing_name.eq_ignore_ascii_case(&directive))
		{
			match existing {
				DirectiveValue::Flag => {
					*existing = DirectiveValue::Sources(additions);
				}
				DirectiveValue::Sources(values) => {
					if values.len() == 1 && values[0].eq_ignore_ascii_case(CSP_SOURCE_NONE) {
						values.clear();
					}
					for source in additions {
						if !values.contains(&source) {
							values.push(source);
						}
					}
				}
			}
		} else {
			self.directives
				.push((directive, DirectiveValue::Sources(additions)));
		}
		self
	}

	/// Formats this policy as a `Content-Security-Policy` header value string
	/// after validating every directive name and source token.
	pub fn to_header_value(&self) -> Result<String, CspPolicyError> {
		let mut formatted = Vec::with_capacity(self.directives.len());
		for (name, value) in &self.directives {
			if !is_valid_directive_name(name) {
				return Err(CspPolicyError::InvalidDirectiveName { name: name.clone() });
			}
			match value {
				DirectiveValue::Flag => formatted.push(name.clone()),
				DirectiveValue::Sources(values) => {
					if values.is_empty() {
						return Err(CspPolicyError::EmptyDirectiveValues {
							directive: name.clone(),
						});
					}
					for token in values {
						if !is_valid_source_token(token) {
							return Err(CspPolicyError::InvalidSourceToken {
								directive: name.clone(),
								token: token.clone(),
							});
						}
					}
					formatted.push(format!("{name} {}", values.join(" ")));
				}
			}
		}
		Ok(formatted.join("; "))
	}
}

impl TryFrom<CspPolicy> for HeaderValue {
	type Error = CspPolicyError;

	fn try_from(policy: CspPolicy) -> Result<Self, Self::Error> {
		let value = policy.to_header_value()?;
		Ok(HeaderValue::from_str(&value)
			.expect("validated CSP directive names and source tokens are printable ASCII"))
	}
}

impl CspSources {
	/// Builds a strict default [`CspPolicy`] from these Vorma CSP sources.
	pub fn strict_policy(&self) -> CspPolicy {
		CspPolicy::strict_defaults(self)
	}
}

/// Default `Content-Security-Policy` header policy for HTML document responses
/// when no task middleware or server view loader explicitly sets a
/// `Content-Security-Policy` response header.
///
/// [`App::builder`](crate::App::builder) defaults to [`Self::Strict`]. Start
/// from `sources.strict_policy()` inside [`Self::Custom`] (or
/// [`AppBuilder::csp_policy`](crate::AppBuilder::csp_policy)) whenever your
/// application needs additional external origins (such as CDN images, fonts,
/// external `connect-src` APIs, iframes, or workers) instead of disabling CSP.
#[derive(Clone, Default)]
pub enum DefaultCsp {
	/// Emit [`CspPolicy::strict_defaults`] computed from each HTML document
	/// response's [`CspSources`], which combines build-derived sources with
	/// SHA-512 hashes of surviving framework-managed structured `<style>` head
	/// elements (`HeadElement`; `DangerousRawHtml` entries are never hashed).
	///
	/// Development and production emit identical `script-src` and `style-src`
	/// policies because development browser scripts and overlay styles are
	/// served as external same-origin modules.
	#[default]
	Strict,
	/// Vorma checks the callback's [`CspPolicy`] against each build's
	/// [`CspSources`] before accepting that build. It calls the callback
	/// again with each HTML document's sources to produce the default header.
	///
	/// Prefer extending `sources.strict_policy()` (for example with
	/// [`CspPolicy::add_sources`]) so that Vorma's build-derived asset
	/// origins and `<style>` hashes stay included automatically.
	Custom(Arc<dyn Fn(&CspSources) -> CspPolicy + Send + Sync>),
	/// Omit the default `Content-Security-Policy` header on HTML document
	/// responses. Use this only when an upstream reverse proxy or custom
	/// middleware manages the full policy itself.
	DangerousDisabled,
}

impl DefaultCsp {
	/// Creates a [`Self::Custom`] default CSP configuration from `policy_fn`.
	pub fn custom(policy_fn: impl Fn(&CspSources) -> CspPolicy + Send + Sync + 'static) -> Self {
		Self::Custom(Arc::new(policy_fn))
	}
}

impl fmt::Debug for DefaultCsp {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Strict => formatter.write_str("DefaultCsp::Strict"),
			Self::Custom(_) => formatter.write_str("DefaultCsp::Custom(..)"),
			Self::DangerousDisabled => formatter.write_str("DefaultCsp::DangerousDisabled"),
		}
	}
}

/// Extends `base` with SHA-512 hash sources for surviving framework-managed
/// structured `<style>` elements in `head`.
///
/// `PreparedHeadItem::RawHtml` entries and non-`<style>` elements are never
/// hashed. Returns `Cow::Borrowed(base)` when `head` has no structured
/// `<style>` elements.
pub(crate) fn csp_sources_for_head<'a>(
	base: &'a CspSources,
	head: &PreparedHead,
) -> Cow<'a, CspSources> {
	let mut extended: Option<CspSources> = None;
	for item in &head.items {
		if let PreparedHeadItem::Element(element) = item
			&& element.tag() == "style"
		{
			let hash = to_csp_hash(element.inner_html());
			let sources = extended.get_or_insert_with(|| base.clone());
			push_unique_csp_source(&mut sources.style_src, hash);
		}
	}
	match extended {
		Some(sources) => Cow::Owned(sources),
		None => Cow::Borrowed(base),
	}
}

/// Resolves the default `Content-Security-Policy` header value for an HTML
/// document response when no handler explicitly set `Content-Security-Policy`.
pub(crate) fn resolve_default_csp_header(
	default_csp: &DefaultCsp,
	snapshot: &BuildSnapshot,
	head: &PreparedHead,
) -> Result<Option<HeaderValue>, CspPolicyError> {
	match default_csp {
		DefaultCsp::DangerousDisabled => Ok(None),
		DefaultCsp::Strict => match csp_sources_for_head(&snapshot.page_csp_sources, head) {
			Cow::Borrowed(_) => snapshot.default_strict_csp_header.clone().map(Some),
			Cow::Owned(sources) => {
				HeaderValue::try_from(CspPolicy::strict_defaults(&sources)).map(Some)
			}
		},
		DefaultCsp::Custom(policy_fn) => {
			let sources = csp_sources_for_head(&snapshot.page_csp_sources, head);
			HeaderValue::try_from(policy_fn(&sources)).map(Some)
		}
	}
}
