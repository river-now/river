//! Stateless cross-origin request protection using W3C Fetch Metadata (`Sec-Fetch-Site`)
//! with an `Origin`-versus-authority fallback for browsers that do not send Fetch Metadata.
//!
//! This primitive enforces three rules on protected requests:
//! 1. When `Sec-Fetch-Site` is present, only `"same-origin"` or `"none"` is allowed unless
//!    the request's `Origin` matches an explicit trusted origin. Multiple or unrecognized
//!    `Sec-Fetch-Site` values are rejected.
//! 2. When `Sec-Fetch-Site` is absent and `Origin` is present, `Origin: null`, multiple
//!    `Origin` headers, malformed origins, and origins that do not match the request
//!    authority (`Host` header or request URI authority) are rejected unless the `Origin`
//!    matches an explicit trusted origin.
//! 3. When neither `Sec-Fetch-Site` nor `Origin` is present, the request is allowed so that
//!    non-browser callers (`curl`, server-to-server clients, mobile clients, and in-process
//!    tests) work without ceremony.

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

use crate::contract::{
	HTTP_HEADER_SEC_FETCH_SITE, HTTP_ORIGIN_NULL, SEC_FETCH_SITE_CROSS_SITE, SEC_FETCH_SITE_NONE,
	SEC_FETCH_SITE_SAME_ORIGIN, SEC_FETCH_SITE_SAME_SITE,
};
use http::header::{HOST, HeaderName, ORIGIN};
use http::request::Parts;
use http::{HeaderMap, Method, Request, Uri};

/// Maximum byte length of one configured or request origin value.
pub const MAX_TRUSTED_ORIGIN_SIZE: usize = 2048;

/// Maximum number of configured trusted cross-origin origins.
pub const MAX_TRUSTED_ORIGINS: usize = 128;

/// Maximum byte length of one request authority (`Host` header or URI authority).
const MAX_REQUEST_AUTHORITY_SIZE: usize = 1024;

const SEC_FETCH_SITE: HeaderName = HeaderName::from_static(HTTP_HEADER_SEC_FETCH_SITE);

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum OriginScheme {
	Http,
	Https,
}

impl OriginScheme {
	fn as_str(self) -> &'static str {
		match self {
			Self::Http => "http",
			Self::Https => "https",
		}
	}

	fn default_port(self) -> u16 {
		match self {
			Self::Http => 80,
			Self::Https => 443,
		}
	}
}

/// A parsed and normalized HTTP or HTTPS origin (`scheme://host[:port]`).
///
/// Default ports (`80` for `http`, `443` for `https`) are normalized out so that
/// `https://example.com:443` and `https://example.com` compare equal.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct TrustedOrigin {
	scheme: OriginScheme,
	host: String,
	port: Option<u16>,
}

/// Why an origin string could not be parsed as a [`TrustedOrigin`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrustedOriginError {
	/// The origin string exceeds [`MAX_TRUSTED_ORIGIN_SIZE`] bytes.
	TooLarge {
		/// Actual byte length of the input.
		actual: usize,
		/// Maximum allowed byte length.
		max: usize,
	},
	/// The origin scheme is not `http` or `https`.
	UnsupportedScheme,
	/// The origin is empty, contains credentials, path, query, fragment, whitespace,
	/// control characters, or an invalid host or port.
	InvalidSyntax,
}

impl fmt::Display for TrustedOriginError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::TooLarge { actual, max } => {
				write!(f, "origin length {actual} exceeds the limit of {max} bytes")
			}
			Self::UnsupportedScheme => f.write_str("origin scheme must be http or https"),
			Self::InvalidSyntax => {
				f.write_str("origin must have the form scheme://host or scheme://host:port")
			}
		}
	}
}

impl std::error::Error for TrustedOriginError {}

impl TrustedOrigin {
	/// Parses and normalizes an exact HTTP or HTTPS origin string.
	pub fn parse(input: &str) -> Result<Self, TrustedOriginError> {
		if input.len() > MAX_TRUSTED_ORIGIN_SIZE {
			return Err(TrustedOriginError::TooLarge {
				actual: input.len(),
				max: MAX_TRUSTED_ORIGIN_SIZE,
			});
		}
		if input.is_empty()
			|| input
				.bytes()
				.any(|byte| byte <= 0x20 || byte == 0x7f || byte == b'\\')
		{
			return Err(TrustedOriginError::InvalidSyntax);
		}
		let (raw_scheme, raw_authority) = input
			.split_once("://")
			.ok_or(TrustedOriginError::InvalidSyntax)?;
		let scheme = if raw_scheme.eq_ignore_ascii_case("http") {
			OriginScheme::Http
		} else if raw_scheme.eq_ignore_ascii_case("https") {
			OriginScheme::Https
		} else {
			return Err(TrustedOriginError::UnsupportedScheme);
		};
		if raw_authority.contains(['/', '?', '#', '@']) {
			return Err(TrustedOriginError::InvalidSyntax);
		}
		let authority = parse_authority(raw_authority).ok_or(TrustedOriginError::InvalidSyntax)?;
		let port = authority.port.filter(|&port| port != scheme.default_port());
		Ok(Self {
			scheme,
			host: authority.host,
			port,
		})
	}

	fn effective_port(&self) -> u16 {
		self.port.unwrap_or_else(|| self.scheme.default_port())
	}

	fn matches_request_authority(&self, request_authority: &RequestAuthority) -> bool {
		if self.host != request_authority.host {
			return false;
		}
		match request_authority.port {
			Some(request_port) => self.effective_port() == request_port,
			None => self.port.is_none(),
		}
	}
}

impl fmt::Display for TrustedOrigin {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}://{}", self.scheme.as_str(), self.host)?;
		if let Some(port) = self.port {
			write!(f, ":{port}")?;
		}
		Ok(())
	}
}

/// Why configuring [`CrossOriginProtection`] failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CrossOriginProtectionConfigError {
	/// More than [`MAX_TRUSTED_ORIGINS`] trusted origins were supplied.
	TooManyTrustedOrigins {
		/// Number of trusted origins supplied.
		actual: usize,
		/// Maximum number allowed.
		max: usize,
	},
}

impl fmt::Display for CrossOriginProtectionConfigError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::TooManyTrustedOrigins { actual, max } => {
				write!(
					f,
					"trusted origin count {actual} exceeds the limit of {max}"
				)
			}
		}
	}
}

impl std::error::Error for CrossOriginProtectionConfigError {}

/// Why a request failed cross-origin protection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CrossOriginRejection {
	/// The request sent `Sec-Fetch-Site: cross-site` from an untrusted origin.
	CrossSite,
	/// The request sent `Sec-Fetch-Site: same-site` from an untrusted origin.
	SameSite,
	/// The request sent multiple, non-UTF-8, or unrecognized `Sec-Fetch-Site` headers.
	MalformedSecFetchSite,
	/// The request sent `Origin: null` without `Sec-Fetch-Site`.
	NullOrigin,
	/// The request sent multiple, non-UTF-8, or syntactically invalid `Origin` headers.
	MalformedOrigin,
	/// The request sent `Origin` without `Sec-Fetch-Site`, and its host or port did not
	/// match the request authority.
	OriginMismatch,
	/// The request sent `Origin` without `Sec-Fetch-Site`, and neither a `Host` header nor
	/// a request URI authority was present.
	MissingRequestAuthority,
	/// The request sent duplicate, invalid, or conflicting `Host` and URI authorities.
	InvalidRequestAuthority,
}

impl fmt::Display for CrossOriginRejection {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::CrossSite => "cross-site request rejected by Fetch Metadata",
			Self::SameSite => "same-site cross-origin request rejected by Fetch Metadata",
			Self::MalformedSecFetchSite => "malformed or duplicate Sec-Fetch-Site header",
			Self::NullOrigin => "null Origin header rejected",
			Self::MalformedOrigin => "malformed or duplicate Origin header",
			Self::OriginMismatch => "Origin header does not match request host",
			Self::MissingRequestAuthority => {
				"request authority is missing so Origin cannot be verified"
			}
			Self::InvalidRequestAuthority => "request authority is invalid or conflicting",
		})
	}
}

impl std::error::Error for CrossOriginRejection {}

/// Expected transport scheme policy for verifying `Origin` headers when `Sec-Fetch-Site`
/// is absent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OriginSchemePolicy {
	/// Requires `https://` when matching `Origin` against the request authority,
	/// including loopback hosts.
	Https,
	/// Requires `https://` for all non-loopback hosts, and permits `http://` on
	/// loopback hosts (`localhost`, `127.0.0.0/8`, and `[::1]`) for local development
	/// and local previews.
	HttpsOrLoopbackHttp,
}

impl OriginSchemePolicy {
	/// Returns whether an already parsed origin uses an allowed transport.
	pub fn allows(self, origin: &TrustedOrigin) -> bool {
		self.allows_scheme_for_host(origin.scheme, &origin.host)
	}

	fn allows_scheme_for_host(self, scheme: OriginScheme, host: &str) -> bool {
		match self {
			Self::Https => scheme == OriginScheme::Https,
			Self::HttpsOrLoopbackHttp => scheme == OriginScheme::Https || is_loopback_host(host),
		}
	}
}

/// Stateless W3C Fetch Metadata (`Sec-Fetch-Site`) and `Origin` verifier.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CrossOriginProtection {
	scheme_policy: OriginSchemePolicy,
	trusted_origins: Vec<TrustedOrigin>,
}

impl CrossOriginProtection {
	/// Creates a verifier with an explicit transport scheme policy and an explicit
	/// list of trusted cross-origin origins.
	///
	/// Pass an empty `Vec` to allow only same-origin browser requests and non-browser
	/// requests without `Sec-Fetch-Site` or `Origin`.
	pub fn new(
		scheme_policy: OriginSchemePolicy,
		mut trusted_origins: Vec<TrustedOrigin>,
	) -> Result<Self, CrossOriginProtectionConfigError> {
		if trusted_origins.len() > MAX_TRUSTED_ORIGINS {
			return Err(CrossOriginProtectionConfigError::TooManyTrustedOrigins {
				actual: trusted_origins.len(),
				max: MAX_TRUSTED_ORIGINS,
			});
		}
		trusted_origins.sort();
		trusted_origins.dedup();
		Ok(Self {
			scheme_policy,
			trusted_origins,
		})
	}

	/// Returns the configured scheme policy for `Origin`-fallback verification.
	pub const fn scheme_policy(&self) -> OriginSchemePolicy {
		self.scheme_policy
	}

	/// Returns the deduplicated, normalized trusted cross-origin origins.
	pub fn trusted_origins(&self) -> &[TrustedOrigin] {
		&self.trusted_origins
	}

	/// Verifies an HTTP request, allowing safe methods (`GET`, `HEAD`, `OPTIONS`) and
	/// enforcing Fetch Metadata and `Origin` checks on all other methods.
	pub fn check_request<B>(&self, request: &Request<B>) -> Result<(), CrossOriginRejection> {
		if is_safe_method(request.method()) {
			return Ok(());
		}
		self.verify_origin_headers(request.headers(), request.uri())
	}

	/// Verifies HTTP request parts, allowing safe methods (`GET`, `HEAD`, `OPTIONS`) and
	/// enforcing Fetch Metadata and `Origin` checks on all other methods.
	pub fn check_request_parts(&self, parts: &Parts) -> Result<(), CrossOriginRejection> {
		if is_safe_method(&parts.method) {
			return Ok(());
		}
		self.verify_origin_headers(&parts.headers, &parts.uri)
	}

	/// Enforces Fetch Metadata (`Sec-Fetch-Site`) and `Origin` checks unconditionally,
	/// regardless of HTTP method.
	pub fn verify_origin_headers(
		&self,
		headers: &HeaderMap,
		uri: &Uri,
	) -> Result<(), CrossOriginRejection> {
		let mut fetch_site_values = headers.get_all(&SEC_FETCH_SITE).iter();
		if let Some(first_value) = fetch_site_values.next() {
			if fetch_site_values.next().is_some() {
				return Err(CrossOriginRejection::MalformedSecFetchSite);
			}
			let value = first_value
				.to_str()
				.map_err(|_| CrossOriginRejection::MalformedSecFetchSite)?;
			return match value {
				SEC_FETCH_SITE_SAME_ORIGIN | SEC_FETCH_SITE_NONE => Ok(()),
				SEC_FETCH_SITE_CROSS_SITE => {
					if self.request_origin_is_trusted(headers) {
						Ok(())
					} else {
						Err(CrossOriginRejection::CrossSite)
					}
				}
				SEC_FETCH_SITE_SAME_SITE => {
					if self.request_origin_is_trusted(headers) {
						Ok(())
					} else {
						Err(CrossOriginRejection::SameSite)
					}
				}
				_ => Err(CrossOriginRejection::MalformedSecFetchSite),
			};
		}

		let mut origin_values = headers.get_all(ORIGIN).iter();
		let Some(first_origin) = origin_values.next() else {
			return Ok(());
		};
		if origin_values.next().is_some() {
			return Err(CrossOriginRejection::MalformedOrigin);
		}
		let raw_origin = first_origin
			.to_str()
			.map_err(|_| CrossOriginRejection::MalformedOrigin)?;
		if raw_origin == HTTP_ORIGIN_NULL {
			return Err(CrossOriginRejection::NullOrigin);
		}
		let origin =
			TrustedOrigin::parse(raw_origin).map_err(|_| CrossOriginRejection::MalformedOrigin)?;
		if self.is_trusted_origin(&origin) {
			return Ok(());
		}
		let request_target = extract_request_target(headers, uri)?;
		if let Some(uri_scheme) = request_target.scheme
			&& origin.scheme != uri_scheme
		{
			return Err(CrossOriginRejection::OriginMismatch);
		}
		if !self
			.scheme_policy
			.allows_scheme_for_host(origin.scheme, &request_target.authority.host)
		{
			return Err(CrossOriginRejection::OriginMismatch);
		}
		if origin.matches_request_authority(&request_target.authority) {
			Ok(())
		} else {
			Err(CrossOriginRejection::OriginMismatch)
		}
	}

	fn is_trusted_origin(&self, origin: &TrustedOrigin) -> bool {
		self.trusted_origins.binary_search(origin).is_ok()
	}

	fn request_origin_is_trusted(&self, headers: &HeaderMap) -> bool {
		if self.trusted_origins.is_empty() {
			return false;
		}
		let mut values = headers.get_all(ORIGIN).iter();
		let Some(first) = values.next() else {
			return false;
		};
		if values.next().is_some() {
			return false;
		}
		let Ok(raw_origin) = first.to_str() else {
			return false;
		};
		let Ok(origin) = TrustedOrigin::parse(raw_origin) else {
			return false;
		};
		self.is_trusted_origin(&origin)
	}
}

fn is_safe_method(method: &Method) -> bool {
	matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

#[derive(Debug, Eq, PartialEq)]
struct RequestAuthority {
	host: String,
	port: Option<u16>,
}

#[derive(Debug, Eq, PartialEq)]
struct RequestTarget {
	scheme: Option<OriginScheme>,
	authority: RequestAuthority,
}

fn extract_request_target(
	headers: &HeaderMap,
	uri: &Uri,
) -> Result<RequestTarget, CrossOriginRejection> {
	let uri_scheme = match uri.scheme() {
		None => None,
		Some(scheme) if scheme.as_str().eq_ignore_ascii_case("http") => Some(OriginScheme::Http),
		Some(scheme) if scheme.as_str().eq_ignore_ascii_case("https") => Some(OriginScheme::Https),
		Some(_) => return Err(CrossOriginRejection::InvalidRequestAuthority),
	};
	let mut host_values = headers.get_all(HOST).iter();
	let host_authority = match (host_values.next(), host_values.next()) {
		(None, _) => None,
		(Some(_), Some(_)) => return Err(CrossOriginRejection::InvalidRequestAuthority),
		(Some(value), None) => {
			let text = value
				.to_str()
				.map_err(|_| CrossOriginRejection::InvalidRequestAuthority)?;
			if text.len() > MAX_REQUEST_AUTHORITY_SIZE {
				return Err(CrossOriginRejection::InvalidRequestAuthority);
			}
			Some(parse_authority(text).ok_or(CrossOriginRejection::InvalidRequestAuthority)?)
		}
	};
	let uri_authority = match uri.authority() {
		None => {
			if uri_scheme.is_some() {
				return Err(CrossOriginRejection::InvalidRequestAuthority);
			}
			None
		}
		Some(authority) => {
			let text = authority.as_str();
			if text.len() > MAX_REQUEST_AUTHORITY_SIZE {
				return Err(CrossOriginRejection::InvalidRequestAuthority);
			}
			let mut parsed =
				parse_authority(text).ok_or(CrossOriginRejection::InvalidRequestAuthority)?;
			if let Some(scheme) = uri_scheme {
				parsed.port = parsed.port.filter(|&port| port != scheme.default_port());
			}
			Some(parsed)
		}
	};
	let authority = match (host_authority, uri_authority) {
		(None, None) => return Err(CrossOriginRejection::MissingRequestAuthority),
		(Some(authority), None) | (None, Some(authority)) => authority,
		(Some(mut host), Some(uri_auth)) => {
			if let Some(scheme) = uri_scheme {
				host.port = host.port.filter(|&port| port != scheme.default_port());
			}
			if host == uri_auth {
				host
			} else {
				return Err(CrossOriginRejection::InvalidRequestAuthority);
			}
		}
	};
	Ok(RequestTarget {
		scheme: uri_scheme,
		authority,
	})
}

fn is_loopback_host(host: &str) -> bool {
	if host == "localhost" {
		return true;
	}
	if let Some(inner) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
		return inner.parse::<Ipv6Addr>().is_ok_and(|ip| {
			ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
		});
	}
	host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
}

fn parse_authority(raw: &str) -> Option<RequestAuthority> {
	if raw.is_empty()
		|| raw.bytes().any(|byte| {
			byte <= 0x20 || byte == 0x7f || matches!(byte, b'/' | b'?' | b'#' | b'@' | b'\\')
		}) {
		return None;
	}
	if let Some(after_open) = raw.strip_prefix('[') {
		let close = after_open.find(']')?;
		let ipv6_str = &after_open[..close];
		let ipv6 = ipv6_str.parse::<Ipv6Addr>().ok()?;
		let remainder = &after_open[close + 1..];
		let port = parse_optional_port(remainder)?;
		// Browsers serialize mapped addresses in hexadecimal. Rust's
		// Display implementation uses a dotted decimal IPv4 suffix.
		let host = if ipv6.to_ipv4_mapped().is_some() {
			let [.., high, low] = ipv6.segments();
			format!("[::ffff:{high:x}:{low:x}]")
		} else {
			format!("[{ipv6}]")
		};
		return Some(RequestAuthority { host, port });
	}
	let (raw_host, port) = match raw.split_once(':') {
		Some((host_part, port_part)) => {
			if port_part.contains(':') {
				return None;
			}
			(host_part, Some(parse_port_digits(port_part)?))
		}
		None => (raw, None),
	};
	let host = normalize_non_ipv6_host(raw_host)?;
	Some(RequestAuthority { host, port })
}

fn parse_optional_port(remainder: &str) -> Option<Option<u16>> {
	if remainder.is_empty() {
		return Some(None);
	}
	let digits = remainder.strip_prefix(':')?;
	Some(Some(parse_port_digits(digits)?))
}

fn parse_port_digits(digits: &str) -> Option<u16> {
	if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
		return None;
	}
	if digits.len() > 1 && digits.starts_with('0') {
		return None;
	}
	let port = digits.parse::<u16>().ok()?;
	(port != 0).then_some(port)
}

fn normalize_non_ipv6_host(raw_host: &str) -> Option<String> {
	if raw_host.is_empty() || raw_host.len() > 255 {
		return None;
	}
	if let Ok(ipv4) = raw_host.parse::<Ipv4Addr>() {
		return Some(ipv4.to_string());
	}
	if raw_host.starts_with('.') || raw_host.ends_with('.') || raw_host.contains("..") {
		return None;
	}
	if !raw_host
		.bytes()
		.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
	{
		return None;
	}
	// Reject non-canonical numeric IPv4 forms such as `0177.0.0.1`, `127.1`, or
	// `0x7f.1` where the final label is decimal or hexadecimal.
	if crate::has_numeric_final_label(raw_host) {
		return None;
	}
	for label in raw_host.split('.') {
		if label.is_empty() || label.starts_with('-') || label.ends_with('-') {
			return None;
		}
	}
	Some(raw_host.to_ascii_lowercase())
}
