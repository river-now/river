//! A single record event invalidates both the record and its collection.

use super::snapshot::Changes;
use crate::contract::constants as c;
use crate::installation::layout::NativeCollection;
use primitives_rs::coherence::DependencyKey;

// Reserve space for the domain, namespace length, and record or collection tag.
pub(super) const MAX_NAMESPACE_AND_KEY_BYTES: usize =
	primitives_rs::coherence::MAX_DEPENDENCY_IDENTITY_BYTES
		- size_of::<i16>()
		- size_of::<u32>()
		- size_of::<u8>();

pub(super) fn native_scope(identity: &[u8]) -> Option<NativeCollection<'_>> {
	let (domain, body) = identity.split_at_checked(size_of::<i16>())?;
	let domain = i16::from_be_bytes(domain.try_into().ok()?);
	match domain {
		c::COHERENCE_COUNTER => {
			(!body.is_empty() && str::from_utf8(body).is_ok()).then_some(NativeCollection::COUNTERS)
		}
		c::KV_DOMAIN_RAW
		| c::KV_DOMAIN_ENCRYPTED_RAW
		| c::KV_DOMAIN_DOCUMENT
		| c::KV_DOMAIN_ENCRYPTED_DOCUMENT => {
			let (length, body) = body.split_at_checked(size_of::<u32>())?;
			let length = u32::from_be_bytes(length.try_into().ok()?) as usize;
			let (namespace, key) = body.split_at_checked(length)?;
			(!namespace.is_empty() && matches!(key, [0] | [1, ..]))
				.then_some(NativeCollection { domain, namespace })
		}
		_ => None,
	}
}

pub(super) fn counter_key(key: &[u8]) -> Option<DependencyKey> {
	DependencyKey::native(&[&c::COHERENCE_COUNTER.to_be_bytes()[..], key].concat()).ok()
}

pub(super) fn record_key(
	domain: i16,
	namespace: &[u8],
	key: Option<&[u8]>,
) -> Option<DependencyKey> {
	if namespace.len().checked_add(key.unwrap_or_default().len())? > MAX_NAMESPACE_AND_KEY_BYTES {
		return None;
	}
	let namespace_len = u32::try_from(namespace.len()).ok()?;
	let identity = [
		&domain.to_be_bytes()[..],
		&namespace_len.to_be_bytes(),
		namespace,
		&[u8::from(key.is_some())],
		key.unwrap_or_default(),
	]
	.concat();
	DependencyKey::native(&identity).ok()
}

pub(super) fn decode_changes(changes: &mut Changes, payload: &[u8]) -> Option<()> {
	let (domain, payload) = payload.split_at_checked(size_of::<i16>())?;
	match i16::from_be_bytes(domain.try_into().ok()?) {
		c::COHERENCE_SQL => {
			let key = DependencyKey::from_bytes(payload).ok()?;
			key.namespace()?;
			changes.insert(key);
		}
		c::COHERENCE_COUNTER => {
			changes.insert(counter_key(payload)?);
		}
		domain @ (c::KV_DOMAIN_RAW
		| c::KV_DOMAIN_ENCRYPTED_RAW
		| c::KV_DOMAIN_DOCUMENT
		| c::KV_DOMAIN_ENCRYPTED_DOCUMENT) => {
			let (namespace_len, payload) = payload.split_at_checked(size_of::<u32>())?;
			let (namespace, key) = payload
				.split_at_checked(u32::from_be_bytes(namespace_len.try_into().ok()?) as usize)?;
			changes.insert(record_key(domain, namespace, None)?);
			changes.insert(record_key(domain, namespace, Some(key))?);
		}
		_ => return None,
	}
	Some(())
}
