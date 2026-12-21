//! Bind a storage address once, after the application has checked authority.

use super::Paranoid;
use crate::InvalidInputError;
use crate::contract::constants as c;
use crate::installation::context::RuntimeContext;
use crate::kv::{MAX_KEY_LEN, RecordNamespace};
use std::marker::PhantomData;
use std::sync::Arc;

/// A stable application-defined data identity. Neither the identity nor its
/// Rust type proves membership, ownership, or permission.
///
/// Keep both parts public and stable for as long as any data, cursor, reader
/// or writer depends on them. Never reuse a retired identity for another owner.
pub trait StorageScope {
	/// A nonempty, persistent name unique to this scope type in the installation.
	const KIND: &'static str;

	/// Nonempty, canonical bytes unique to this scope within its kind.
	fn id(&self) -> &[u8];
}

/// A trusted factory for handles in one data scope. Give restricted code
/// only the operations it is authorized to use, keeping the factory, the
/// runtime, and any unrestricted SQL access in trusted code.
///
/// Use a separate caller identity for receipt recovery. Applications that
/// require current membership must check it with each operation, e.g. by
/// locking the membership row in the same transaction. A borrowed transaction
/// provides atomicity but cannot supply access predicates for application SQL.
///
/// Lend a restricted helper only its pre-bound handle and an opaque
/// [database](crate::db::Database) argument. A read operation cannot write,
/// and neither database bound grants arbitrary SQL execution.
///
/// ```compile_fail,E0277
/// use paranoid::{db::{Database, Read}, kv::{PgRaw, RecordKey}};
/// async fn remove(db: impl Database<Read>, raw: &PgRaw, key: &RecordKey) {
///     raw.delete(db, key).await.unwrap();
/// }
/// ```
///
/// ```compile_fail,E0277
/// use paranoid::db::{Database, Write, PortableQuery};
/// async fn run_sql(db: impl Database<Write>, query: PortableQuery) {
///     query.execute(db).await.unwrap();
/// }
/// ```
pub struct ScopedStorage<'a, S: StorageScope> {
	runtime: &'a Paranoid,
	scope: Vec<u8>,
	marker: PhantomData<fn() -> S>,
}

impl Paranoid {
	/// Bind one verified data identity. This copies the identity once and
	/// never asks the caller to repeat or prefix it on individual keys.
	/// All scoped operations require V2 storage admission. Opening a handle
	/// creates no durable registration. For records the framed namespace
	/// and local key or prefix together must fit [`MAX_KEY_LEN`]. Cache names
	/// and entry parts must fit the resulting lease key, and topic names
	/// and subscription keys must fit the resulting cursor key.
	pub fn for_scope<S: StorageScope>(
		&self,
		scope: &S,
	) -> Result<ScopedStorage<'_, S>, InvalidInputError> {
		let scope = scope_bytes(S::KIND, scope.id())?;
		Ok(ScopedStorage {
			runtime: self,
			scope,
			marker: PhantomData,
		})
	}
}

// Persistent framing: version | u16 collection length | collection |
// u16 kind length | kind | id. Lengths count bytes in big-endian order.
// No normalization, separators, digest fallback, or implicit type names.
const FRAME_HEADER: usize = size_of::<u8>() + size_of::<u16>();

fn too_long() -> InvalidInputError {
	InvalidInputError::new(
		"scope",
		"encoded storage namespace exceeds the key length limit",
	)
}

fn scope_bytes(kind: &str, id: &[u8]) -> Result<Vec<u8>, InvalidInputError> {
	if kind.is_empty() || id.is_empty() {
		return Err(InvalidInputError::new(
			"scope",
			"scope kind and id must be nonempty",
		));
	}
	let len = size_of::<u16>()
		.saturating_add(kind.len())
		.saturating_add(id.len());
	// Leave room for at least one collection byte.
	if len >= MAX_KEY_LEN - FRAME_HEADER {
		return Err(too_long());
	}
	let mut bytes = Vec::with_capacity(len);
	bytes.extend_from_slice(
		&u16::try_from(kind.len())
			.map_err(|_| too_long())?
			.to_be_bytes(),
	);
	bytes.extend_from_slice(kind.as_bytes());
	bytes.extend_from_slice(id);
	Ok(bytes)
}

fn encode_namespace(collection: &[u8], scope: &[u8]) -> Result<Vec<u8>, InvalidInputError> {
	let len = FRAME_HEADER
		.saturating_add(collection.len())
		.saturating_add(scope.len());
	if len > MAX_KEY_LEN {
		return Err(too_long());
	}
	let mut bytes = Vec::with_capacity(len);
	bytes.push(c::STORAGE_SCOPE_VERSION);
	bytes.extend_from_slice(
		&u16::try_from(collection.len())
			.map_err(|_| too_long())?
			.to_be_bytes(),
	);
	bytes.extend_from_slice(collection);
	bytes.extend_from_slice(scope);
	Ok(bytes)
}

impl<S: StorageScope> ScopedStorage<'_, S> {
	pub(crate) fn context(&self) -> Arc<RuntimeContext> {
		self.runtime.ctx.clone()
	}

	pub(crate) fn namespace(
		&self,
		collection: &RecordNamespace,
	) -> Result<RecordNamespace, InvalidInputError> {
		let bytes = encode_namespace(collection.as_bytes(), &self.scope)?;
		Ok(RecordNamespace::new(bytes).expect("framed namespace is nonempty"))
	}
}

impl<'a> crate::installation::layout::NativeCollection<'a> {
	/// The capture trigger matches the same versioned collection prefix.
	/// Never register a scope ID or shorten the actual proof identity.
	pub(crate) fn registration_name(self) -> Option<&'a [u8]> {
		if !matches!(
			self.domain,
			c::KV_DOMAIN_SCOPED_RAW
				| c::KV_DOMAIN_SCOPED_DOCUMENT
				| c::KV_DOMAIN_SCOPED_ENCRYPTED_RAW
				| c::KV_DOMAIN_SCOPED_ENCRYPTED_DOCUMENT
		) {
			return Some(self.namespace);
		}
		let [c::STORAGE_SCOPE_VERSION, high, low, ..] = self.namespace else {
			return None;
		};
		let len = usize::from(u16::from_be_bytes([*high, *low]));
		let (name, scope) = self.namespace.split_at_checked(FRAME_HEADER + len)?;
		let [high, low, data @ ..] = scope else {
			return None;
		};
		let kind_len = usize::from(u16::from_be_bytes([*high, *low]));
		(len > 0
			&& kind_len > 0
			&& kind_len < data.len()
			&& self.namespace.len() <= MAX_KEY_LEN
			&& str::from_utf8(&data[..kind_len]).is_ok())
		.then_some(name)
	}
}

impl<S: StorageScope> ScopedStorage<'_, S> {
	// Public Fleet names are single key parts. The leading separator is
	// impossible there. Never return the internal key via a public getter.
	fn fleet_name(&self, name: &str) -> Result<String, InvalidInputError> {
		use primitives_rs::encoding::binary_to_text::ByteEncoding;
		let namespace = encode_namespace(name.as_bytes(), &self.scope)?;
		let mut storage = c::KEY_SEPARATOR.to_owned();
		storage.push_str(&ByteEncoding::Base64UrlUnpadded.encode(&namespace));
		if storage.len() > MAX_KEY_LEN {
			return Err(too_long());
		}
		Ok(storage)
	}

	/// Open an isolated cache. Entries, local fills, distributed leases and
	/// invalidation use the same scope. An explicit whole-cache invalidation
	/// retains one durable epoch for this scoped name to fence old fills.
	/// Cleanup removes obsolete entries even when they had no expiration.
	pub fn coalescing_cache<T, C>(
		&self,
		config: super::PgCoalescingCacheConfig<T, C>,
	) -> Result<super::PgCoalescingCache<T, C>, InvalidInputError> {
		let name = self.fleet_name(config.key.as_str())?;
		self.runtime.coalescing_cache(config)?.bind_scope(name)
	}

	/// Read only this scoped cache, with no computation or invalidation rights.
	pub fn coalescing_cache_reader<T, C>(
		&self,
		key: super::CoalescingCacheKey,
		schema: Arc<super::StateSchema<T, C>>,
	) -> Result<super::PgCoalescingCache<T, C, super::CacheReader>, InvalidInputError> {
		let name = self.fleet_name(key.as_str())?;
		self.runtime
			.coalescing_cache_reader(key, schema)?
			.bind_scope(name)
	}

	/// Open a scoped topic. Publishing maintains a durable head for this
	/// scoped name even after event expiration. Each used subscription
	/// retains its own cursor. Never recycle these identities.
	pub fn topic<T, C>(
		&self,
		config: super::PgTopicConfig<T, C>,
	) -> Result<super::PgTopic<T, C>, InvalidInputError> {
		let name = self.fleet_name(config.key.as_str())?;
		Ok(self.runtime.topic(config)?.bind_scope(name))
	}

	/// Bind a subscription without granting publication or access to other cursors.
	pub fn topic_subscription<T, C>(
		&self,
		topic_key: super::TopicKey,
		subscription_key: super::SubscriptionKey,
		schema: Arc<super::StateSchema<T, C>>,
	) -> Result<super::PgTopicSubscription<T, C>, InvalidInputError> {
		let name = self.fleet_name(topic_key.as_str())?;
		super::PgTopicSubscription::new(
			self.context(),
			super::TopicKey::scoped(name),
			subscription_key,
			schema,
		)
	}
}
