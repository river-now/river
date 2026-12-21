//! HTTP cache selection for Vorma routes.
//!
//! Vorma adds its own variation to each dynamic response, including fallbacks.
//! If a host can answer first on the same URL, apply [`vary`] there too.
//! Forward the full query string and request headers. A shared cache must key on
//! every selected field (including absence) or bypass caching for that traffic.
//! Keep the response's metadata on rewrites and conditional replies.
//!
//! Server handlers default to `no-store`, even for public operations.
//! [`crate::PublicWithResponseReuse`] permits reuse only when all matching
//! callers may share a result. Each matching middleware must also allow reuse.
//! HTTP freshness and client reuse windows apply independently. Each can
//! skip the server. Use [`crate::Public`] for public results that vary by
//! caller, such as a greeting in a preferred language. Use an
//! [`crate::AccessPolicy`] when a caller needs permission to receive the data.
//!
//! On rollout and rollback, purge shared
//! entries that lack variation, rotate incompatible validators and allow old
//! writers' fresh and stale windows to drain. Until then, bypass affected
//! browser caches with Fetch's `no-store` mode or use fresh URLs.

use http::header::{ACCEPT, CACHE_CONTROL, ETAG, LAST_MODIFIED, VARY};
use http::{HeaderMap, HeaderName, HeaderValue};
use primitives_rs::__internal::contract::HTTP_HEADER_LAST_EVENT_ID;
pub use primitives_rs::http::conditional_responses::{
	EtagConfig, EtagConfigError, EtagLayer, EtagStrength,
};
use std::sync::LazyLock;
use vorma_contract::contract::{
	API_REDIRECT_VERSION_HEADER_NAME, COHERENCE_HEADER, ENDPOINT_ETAG_CONTEXT,
	NO_STORE_CACHE_CONTROL, PROTOCOL_VERSION,
};

use crate::finalize::{
	ACCEPTS_CLIENT_REDIRECT_HEADER, API_VERSION_HEADER, CLIENT_BUILD_ID_HEADER,
	CLIENT_REDIRECT_HEADER, CLIENT_REDIRECT_STATUS_HEADER, CONTRACT_VERSION_HEADER,
	NO_OUTPUT_HEADER, PROTOCOL_VERSION_HEADER, RUNTIME_VERSION_HEADER,
};

pub(crate) const VERSION_HEADERS: [HeaderName; 5] = [
	PROTOCOL_VERSION_HEADER,
	API_VERSION_HEADER,
	CLIENT_BUILD_ID_HEADER,
	CONTRACT_VERSION_HEADER,
	RUNTIME_VERSION_HEADER,
];

// Both development probes and static assets can yield to a typed request.
// A live marker reserves an operation even without any version headers.
fn routing_headers() -> impl Iterator<Item = HeaderName> {
	VERSION_HEADERS
		.into_iter()
		.chain([HeaderName::from_static(COHERENCE_HEADER)])
}

struct Variation {
	names: Vec<HeaderName>,
	value: HeaderValue,
}

impl Variation {
	fn new(names: impl IntoIterator<Item = HeaderName>) -> Self {
		let names: Vec<_> = names.into_iter().collect();
		let value = vary_value(names.iter());
		Self { names, value }
	}

	fn merge(&self, headers: &mut HeaderMap) {
		if !headers.contains_key(VARY) {
			headers.insert(VARY, self.value.clone());
			return;
		}
		let mut missing = self.names.iter().collect::<Vec<_>>();
		for line in headers.get_all(VARY) {
			for field in line.as_bytes().split(|&byte| byte == b',') {
				let name = field.trim_ascii();
				if name == b"*" {
					return;
				}
				missing.retain(|field| !name.eq_ignore_ascii_case(field.as_str().as_bytes()));
			}
		}
		if !missing.is_empty() {
			headers.append(VARY, vary_value(missing.into_iter()));
		}
	}
}

fn vary_value<'a>(names: impl Iterator<Item = &'a HeaderName>) -> HeaderValue {
	let value = names.map(HeaderName::as_str).collect::<Vec<_>>().join(", ");
	HeaderValue::from_str(&value).expect("a list of header names is a header value")
}

static DYNAMIC_VARIATION: LazyLock<Variation> = LazyLock::new(|| {
	Variation::new(routing_headers().chain([
		ACCEPT,
		ACCEPTS_CLIENT_REDIRECT_HEADER,
		HeaderName::from_static(HTTP_HEADER_LAST_EVENT_ID),
	]))
});

/// Add the request headers that can select a different Vorma response.
/// Apply on overlapping host routes, including ordinary requests without
/// version headers. Keeps application variation and `Vary: *` intact.
pub fn vary(headers: &mut HeaderMap) {
	DYNAMIC_VARIATION.merge(headers);
}

pub(crate) fn vary_on_routing_headers(headers: &mut HeaderMap) {
	static VARIATION: LazyLock<Variation> = LazyLock::new(|| Variation::new(routing_headers()));
	VARIATION.merge(headers);
}

pub(crate) fn requests_typed_stream(headers: &HeaderMap) -> bool {
	headers.contains_key(API_VERSION_HEADER)
		&& headers
			.get_all(ACCEPT)
			.iter()
			.any(|accept| accept == primitives_rs::__internal::contract::SSE_MEDIA_TYPE)
}

pub(crate) fn prohibits_storage(headers: &HeaderMap) -> bool {
	headers.contains_key(http::header::SET_COOKIE)
		|| headers
			.get_all(CACHE_CONTROL)
			.iter()
			.any(primitives_rs::http::conditional_responses::cache_control_prevents_storage)
}

pub(crate) fn prevent_storage(headers: &mut HeaderMap) {
	headers.insert(
		CACHE_CONTROL,
		HeaderValue::from_static(NO_STORE_CACHE_CONTROL),
	);
	headers.remove(ETAG);
	headers.remove(LAST_MODIFIED);
}

/// Create a bounded Primitives body validator that includes Vorma's response
/// versions and redirect metadata, even on an empty body. Wrap the service so
/// admission and authorization run before validation. Existing ETags must
/// already identify the right representation. See [`EtagLayer`] for ordering
/// with compression and other middleware.
pub fn etag_layer(mut config: EtagConfig) -> Result<EtagLayer, EtagConfigError> {
	config
		.additional_representation_header_names
		.extend(VERSION_HEADERS);
	config.additional_representation_header_names.extend([
		CLIENT_REDIRECT_HEADER,
		CLIENT_REDIRECT_STATUS_HEADER,
		HeaderName::from_static(API_REDIRECT_VERSION_HEADER_NAME),
		NO_OUTPUT_HEADER,
	]);
	EtagLayer::new(config)
}

pub(crate) const REPRESENTATION_HEADERS: [HeaderName; 5] = [
	http::header::CONTENT_LANGUAGE,
	http::header::CONTENT_TYPE,
	http::header::CONTENT_ENCODING,
	http::header::CONTENT_DISPOSITION,
	NO_OUTPUT_HEADER,
];

pub(crate) struct ValidatorHeaders<'a> {
	pub(crate) request: &'a HeaderMap,
	pub(crate) representation: &'a HeaderMap,
}

pub(crate) fn endpoint_etag(
	version: &HeaderValue,
	revision: &[u8],
	headers: ValidatorHeaders<'_>,
) -> HeaderValue {
	let mut hash = blake3::Hasher::new_derive_key(ENDPOINT_ETAG_CONTEXT);
	for part in [PROTOCOL_VERSION.as_bytes(), version.as_bytes(), revision] {
		hash.update(&(part.len() as u64).to_le_bytes());
		hash.update(part);
	}
	for (fields, name) in std::iter::once((headers.request, http::header::ACCEPT_LANGUAGE)).chain(
		REPRESENTATION_HEADERS
			.into_iter()
			.map(|name| (headers.representation, name)),
	) {
		let values = fields.get_all(name);
		hash.update(&(values.iter().count() as u64).to_le_bytes());
		for value in values {
			hash.update(&(value.as_bytes().len() as u64).to_le_bytes());
			hash.update(value.as_bytes());
		}
	}
	HeaderValue::from_str(&format!("W/\"{}\"", hash.finalize().to_hex()))
		.expect("a hexadecimal weak entity tag is a header value")
}
