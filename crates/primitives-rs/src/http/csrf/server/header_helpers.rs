//! Header reading and writing helpers for the CSRF layer.
//!
//! These helpers read the submitted token from request headers and
//! append `Set-Cookie` headers to a response without competing with a cookie
//! that the response already sets.

use super::*;

pub(super) fn submitted_token<'a>(
	headers: &'a HeaderMap,
	header_name: &HeaderName,
) -> Result<&'a str, Error> {
	let Some(value) = single_header_value(headers, header_name, "submitted token")? else {
		return Err(Error::TokenMissing);
	};
	let token = value.to_str().map_err(Error::SubmittedTokenHeaderDecode)?;
	if token.is_empty() {
		return Err(Error::TokenMissing);
	}
	if token.len() > MAX_CSRF_SUBMITTED_TOKEN_SIZE {
		return Err(Error::SubmittedTokenTooLarge {
			actual: token.len(),
			max: MAX_CSRF_SUBMITTED_TOKEN_SIZE,
		});
	}
	Ok(token)
}

/// Prepare all values before invoking the application's response callback.
pub(super) fn renewal_headers(cookies: &[Cookie<'_>]) -> Result<Vec<HeaderValue>, Error> {
	cookies
		.iter()
		.map(|cookie| {
			crate::http::cookies::headers::to_set_cookie_header(cookie).map_err(Error::from)
		})
		.collect()
}

/// All renewal headers use the same token cookie name. An application
/// response that already sets that name owns it.
pub(super) fn append_set_cookie_headers(
	headers: &mut HeaderMap,
	name: &str,
	values: Vec<HeaderValue>,
) {
	if values.is_empty() || response_already_sets_cookie(headers, name) {
		return;
	}
	headers.insert(
		http::header::CACHE_CONTROL,
		HeaderValue::from_static(crate::contract::CSRF_TOKEN_CACHE_CONTROL),
	);
	for value in values {
		headers.append(SET_COOKIE, value);
	}
}

fn response_already_sets_cookie(headers: &HeaderMap, name: &str) -> bool {
	headers
		.get_all(SET_COOKIE)
		.iter()
		.any(|value| set_cookie_name(value.as_bytes()) == Some(name.as_bytes()))
}

fn set_cookie_name(value: &[u8]) -> Option<&[u8]> {
	let value = crate::http::syntax::trim_leading_ows_bytes(value);
	let equals = value.iter().position(|byte| *byte == b'=')?;
	let name = crate::http::syntax::trim_trailing_ows_bytes(&value[..equals]);
	(!name.is_empty()).then_some(name)
}

pub(super) fn header_to_nonempty_str<'a>(
	headers: &'a HeaderMap,
	header_name: &HeaderName,
	label: &'static str,
) -> Result<Option<&'a str>, Error> {
	let Some(value) = single_header_value(headers, header_name, label)? else {
		return Ok(None);
	};
	let value = value
		.to_str()
		.map_err(|source| Error::HeaderDecode { label, source })?;
	if value.is_empty() {
		return Err(Error::EmptyHeader { label });
	}
	Ok(Some(value))
}

fn single_header_value<'a>(
	headers: &'a HeaderMap,
	header_name: &HeaderName,
	label: &'static str,
) -> Result<Option<&'a HeaderValue>, Error> {
	let mut values = headers.get_all(header_name).iter();
	let Some(value) = values.next() else {
		return Ok(None);
	};
	if values.next().is_some() {
		return Err(Error::DuplicateHeader { label });
	}
	Ok(Some(value))
}
