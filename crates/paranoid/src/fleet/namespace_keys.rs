use crate::contract::constants as c;
use crate::invalid_input::InvalidInputError;

use super::{CoalescingCacheKey, CronKey, KvKeyPrefix, LeaseKey, MutexKey, OnceKey};

pub(crate) fn mutex_lease_key(mutex_key: &MutexKey) -> LeaseKey {
	LeaseKey::from_parts([c::MUTEX_LEASE_KEY_PREFIX, mutex_key.as_str()])
		.expect("a validated MutexKey always yields a valid LeaseKey")
}

pub(crate) fn cron_lease_key(cron_key: &CronKey) -> LeaseKey {
	LeaseKey::from_parts([c::CRON_LEASE_KEY_PREFIX, cron_key.as_str()])
		.expect("a validated CronKey always yields a valid LeaseKey")
}

pub(crate) fn once_lease_key(once_key: &OnceKey) -> LeaseKey {
	let once_key = once_key.as_str();
	LeaseKey::from_parts_or_digest(
		[c::ONCE_LEASE_KEY_PREFIX, once_key],
		c::ONCE_DIGEST_LEASE_KEY_PREFIX,
		|| {
			let mut framed =
				Vec::with_capacity(c::ONCE_LEASE_KEY_PREFIX.len() + 1 + once_key.len());
			framed.extend_from_slice(c::ONCE_LEASE_KEY_PREFIX.as_bytes());
			framed.push(0);
			framed.extend_from_slice(once_key.as_bytes());
			framed
		},
	)
	.expect("a validated OnceKey always yields a valid LeaseKey")
}

/// The cache and its lease share a bounded storage key. The cache name and
/// the entry tuple can each fit the key limit while their concatenation
/// exceeds PostgreSQL's index entry limit.
pub(crate) fn cache_lease_key(
	cache_key: &CoalescingCacheKey,
	entry_parts: &[String],
) -> Result<LeaseKey, InvalidInputError> {
	if let Some(name) = cache_key.scoped_name() {
		return LeaseKey::from_parts(
			[c::SCOPED_CACHE_LEASE_KEY_PREFIX, name]
				.into_iter()
				.chain(entry_parts.iter().map(String::as_str)),
		);
	}
	let mut parts = Vec::with_capacity(2 + entry_parts.len());
	parts.push(c::CACHE_LEASE_KEY_PREFIX);
	parts.push(cache_key.as_str());
	for part in entry_parts {
		parts.push(part.as_str());
	}
	LeaseKey::from_parts_or_digest(
		parts.iter().copied(),
		c::CACHE_DIGEST_LEASE_KEY_PREFIX,
		|| {
			let mut framed = Vec::new();
			framed.extend_from_slice(c::CACHE_LEASE_KEY_PREFIX.as_bytes());
			framed.push(0);
			framed.extend_from_slice(cache_key.as_str().as_bytes());
			for part in entry_parts {
				framed.push(0);
				framed.extend_from_slice(part.as_bytes());
			}
			framed
		},
	)
}

/// The namespace stores the cache name. Keep the leading separator on a
/// literal suffix so that no suffix can equal a digest lease key. Storing
/// the full literal lease key would duplicate a potentially long name in
/// every index and could exceed PostgreSQL's index tuple size limit.
pub(crate) fn cache_record_key(lease: &LeaseKey) -> &[u8] {
	let key = lease.as_str();
	let (prefix, rest) = key
		.split_once(c::KEY_SEPARATOR)
		.expect("cache lease prefix");
	if prefix == c::CACHE_DIGEST_LEASE_KEY_PREFIX {
		return key.as_bytes();
	}
	debug_assert!(matches!(
		prefix,
		c::CACHE_LEASE_KEY_PREFIX | c::SCOPED_CACHE_LEASE_KEY_PREFIX
	));
	let end = rest.find(c::KEY_SEPARATOR).expect("cache name terminator");
	&rest.as_bytes()[end..]
}

pub(super) fn validated_cache_key_parts<S, I>(
	key_parts: I,
) -> Result<Vec<String>, InvalidInputError>
where
	S: AsRef<str>,
	I: IntoIterator<Item = S>,
{
	let key_parts = key_parts
		.into_iter()
		.map(|part| part.as_ref().to_owned())
		.collect::<Vec<_>>();
	if !key_parts.is_empty() {
		KvKeyPrefix::from_parts(key_parts.iter().map(String::as_str))?;
	}
	Ok(key_parts)
}
