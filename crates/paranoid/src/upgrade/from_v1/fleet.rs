//! V1 counter, lease, and cache epoch storage.

use crate::installation::mode::RuntimeMode;
use subtle::ConstantTimeEq;

use crate::contract::constants as c;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::bytea::Bytea;
use crate::db::{AccessMode, Tx, Write, owned_portable_query};
use crate::fleet::CappedIncrement;
use crate::fleet::acquisition_capability::RenewalTokens;
use crate::fleet::lease::hash_lease_token;

use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::write_format_version;
use crate::installation::layout::V1LegacyLayout;
use crate::upgrade::from_v1::V1BridgeError;
use crate::upgrade::from_v1::codec::{
	DecodedV1Lease, DecodedV1LeaseClaim, cache_epoch_key, decode_cache_epoch_body,
	decode_counter_body, decode_lease_body, encode_counter_body, encode_lease_body,
	encode_lease_index_fields, v2_lease_key_to_v1,
};
use crate::upgrade::from_v1::v1_table::{
	cleanup_placeholder, delete_row_returning_body_updated_at, insert_migrated_counter_row,
	lock_body_expires_with_clock, lock_body_with_clock, reserve_placeholder, update_permanent_row,
	upsert_permanent_row_clock_now,
};

// ---------------------------------------------------------------------------
// Counters (`paranoid_core` namespace `b"counters"`)
// ---------------------------------------------------------------------------

/// Reads a counter value in `V1Coexisting` mode after pinning `paranoid_control`.
///
/// Returns `Ok(None)` when not in `V1Coexisting` or cutover has fenced `paranoid_control`.
pub(crate) async fn fetch_counter_in_v1(
	tx: &mut Tx<'_, impl AccessMode>,
	v1: &V1LegacyLayout,
	key: &str,
) -> Result<Option<i64>, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(None);
	}
	let value = read_v1_counter(tx, v1, key).await?;
	Ok(Some(value.unwrap_or(0)))
}

/// Reads an unmigrated counter value from legacy `paranoid_core` when `mode == V2Migrating`.
pub(crate) async fn read_v1_counter_if_migrating(
	tx: &mut Tx<'_, impl AccessMode>,
	v1: &V1LegacyLayout,
	key: &str,
) -> Result<Option<i64>, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V2Migrating {
		return Ok(None);
	}
	read_v1_counter(tx, v1, key).await
}

async fn read_v1_counter(
	tx: &mut Tx<'_, impl AccessMode>,
	v1: &V1LegacyLayout,
	key: &str,
) -> Result<Option<i64>, V1BridgeError> {
	let sql = audited_sql!(
		"SELECT body, expires_at, {clock} \
		 FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) $2",
		table = &v1.core,
		clock = &PgStatementMicrosSql,
	);
	let row: Option<(Option<Bytea>, Option<i64>, i64)> = tx
		.fetch_optional_as(
			c::COUNTER_FETCH_VALUE_LABEL,
			owned_portable_query(sql)
				.bind_validated(c::V1_NAMESPACE_COUNTERS)
				.bind_validated(key.as_bytes()),
		)
		.await?;
	let Some((Some(Bytea(body)), expires_at, observed_at)) = row else {
		return Ok(None);
	};
	if expires_at.is_some_and(|expires_at_value| observed_at >= expires_at_value) {
		return Ok(None);
	}
	decode_counter_body(&body)
		.map(Some)
		.map_err(V1BridgeError::Decode)
}

async fn mutate_counter_in_v1<R>(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	key: &str,
	label: &'static str,
	compute_fn: impl FnOnce(i64) -> Result<Option<(i64, R)>, V1BridgeError>,
	unchanged_result: R,
) -> Result<Option<R>, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(None);
	}
	let key_bytes = key.as_bytes();
	reserve_placeholder(
		tx,
		&ctx.v1_layout.core,
		c::V1_NAMESPACE_COUNTERS,
		key_bytes,
		label,
	)
	.await?;
	let (body, expires_at, observed_at) = lock_body_expires_with_clock(
		tx,
		&ctx.v1_layout.core,
		c::V1_NAMESPACE_COUNTERS,
		key_bytes,
		label,
	)
	.await?;
	let current = match body {
		Some(bytes) if expires_at.is_none_or(|expires_at_value| observed_at < expires_at_value) => {
			decode_counter_body(&bytes).map_err(V1BridgeError::Decode)?
		}
		_ => 0,
	};
	match compute_fn(current) {
		Ok(Some((next, out))) => {
			let encoded = encode_counter_body(next).map_err(V1BridgeError::Decode)?;
			update_permanent_row(
				tx,
				&ctx.v1_layout.core,
				c::V1_NAMESPACE_COUNTERS,
				key_bytes,
				&encoded,
				observed_at,
				None,
				label,
			)
			.await?;
			Ok(Some(out))
		}
		Ok(None) => {
			cleanup_placeholder(
				tx,
				&ctx.v1_layout.core,
				c::V1_NAMESPACE_COUNTERS,
				key_bytes,
				label,
			)
			.await?;
			Ok(Some(unchanged_result))
		}
		Err(error) => {
			cleanup_placeholder(
				tx,
				&ctx.v1_layout.core,
				c::V1_NAMESPACE_COUNTERS,
				key_bytes,
				label,
			)
			.await?;
			Err(error)
		}
	}
}

/// Atomically adds `delta` to a counter in legacy `paranoid_core` during `V1Coexisting` only when
/// `current + delta <= cap` (or returns `Ok(Some(None))` when capped).
pub(crate) async fn increment_capped_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	key: &str,
	CappedIncrement { delta, cap }: CappedIncrement,
	label: &'static str,
) -> Result<Option<Option<i64>>, V1BridgeError> {
	mutate_counter_in_v1(
		tx,
		ctx,
		key,
		label,
		|current| match current.checked_add(delta) {
			None if delta > 0 => Ok(None),
			None => Err(V1BridgeError::ArithmeticOverflow),
			Some(next) if next > cap => Ok(None),
			Some(next) => Ok(Some((next, Some(next)))),
		},
		None,
	)
	.await
}

/// Replaces a counter's value in legacy `paranoid_core` during `V1Coexisting`.
pub(crate) async fn set_counter_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	key: &str,
	value: i64,
) -> Result<Option<i64>, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(None);
	}
	let encoded = encode_counter_body(value).map_err(V1BridgeError::Decode)?;
	upsert_permanent_row_clock_now(
		tx,
		&ctx.v1_layout.core,
		c::V1_NAMESPACE_COUNTERS,
		key.as_bytes(),
		&encoded,
		c::COUNTER_SET_VALUE_LABEL,
	)
	.await?;
	Ok(Some(value))
}

/// Atomically subtracts `i64::MIN` from a counter in legacy `paranoid_core` during `V1Coexisting`.
pub(crate) async fn subtract_i64_min_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	key: &str,
) -> Result<Option<i64>, V1BridgeError> {
	mutate_counter_in_v1(
		tx,
		ctx,
		key,
		c::COUNTER_DECREMENT_LABEL,
		|current| {
			let next = current
				.checked_sub(i64::MIN)
				.ok_or(V1BridgeError::ArithmeticOverflow)?;
			Ok(Some((next, next)))
		},
		0,
	)
	.await
}

/// Atomically moves one live counter row from legacy `paranoid_core` into `paranoid_counters`
/// when `ctx.mode == V2Migrating`. Expired legacy counter rows (`expires_at <= now`) are deleted
/// without being resurrected in V2.
pub(crate) async fn lazy_migrate_counter(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	key: &str,
) -> Result<(), V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V2Migrating {
		return Ok(());
	}
	let sql = audited_sql!(
		"DELETE FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) $2 \
		 RETURNING body, expires_at, updated_at, {clock}",
		table = &ctx.v1_layout.core,
		clock = &PgStatementMicrosSql,
	);
	type DeletedCounterRow = (Option<Bytea>, Option<i64>, Option<i64>, i64);
	let row: Option<DeletedCounterRow> = tx
		.fetch_optional_as(
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			owned_portable_query(sql)
				.bind_validated(c::V1_NAMESPACE_COUNTERS)
				.bind_validated(key.as_bytes()),
		)
		.await?;
	let Some((Some(Bytea(body)), expires_at, updated_at, now_micros)) = row else {
		return Ok(());
	};
	if expires_at.is_some_and(|expiry| expiry <= now_micros) {
		return Ok(());
	}
	let updated_at = updated_at.ok_or_else(|| {
		V1BridgeError::Decode("v1 counter row with body has NULL updated_at".to_owned())
	})?;
	let value = decode_counter_body(&body).map_err(V1BridgeError::Decode)?;
	insert_migrated_counter_row(tx, ctx, c::COUNTER_DOMAIN_COUNTER, key, value, updated_at).await?;
	Ok(())
}

// ---------------------------------------------------------------------------
// Leases (`paranoid_core` namespace `b"leases"`)
// ---------------------------------------------------------------------------

/// One lease row decoded from legacy `paranoid_core`.
pub(crate) struct V1LeaseRow {
	pub(crate) last_fencing_token: i64,
	pub(crate) claim: Option<DecodedV1LeaseClaim>,
	pub(crate) observed_at: i64,
}

#[derive(Clone, Copy)]
pub(crate) struct LeaseIdentity<'a> {
	pub(crate) domain: i16,
	pub(crate) key: &'a str,
}

struct LeaseMapping<'a> {
	root: Option<&'a str>,
	cache: Option<&'a [u8]>,
}

impl<'a> LeaseMapping<'a> {
	fn from_tx(tx: &'a Tx<'_, impl AccessMode>) -> Self {
		use super::detect::{V1AppScopeKind, namespace_for_kind};
		use crate::installation::mode::OpenedStorage;
		let (scopes, source) = match tx.admitted_storage() {
			OpenedStorage::V1Coexisting(control) => (&control.app_scopes, &control.retired_v10),
			OpenedStorage::V2Migrating(bridge) => (&bridge.app_scopes, &bridge.retired_v10),
			_ => unreachable!("V1 lease access requires the migration bridge"),
		};
		Self {
			root: source.as_ref().map(|s| s.fleet_root.as_str()),
			cache: namespace_for_kind(scopes, V1AppScopeKind::CacheEntry),
		}
	}

	fn framework_key(&self, key: &str) -> Option<String> {
		self.cache
			.and_then(|namespace| super::codec::native_cache_lease_key(namespace, key))
			.or_else(|| super::codec::v1_lease_key_to_v2(self.root, key))
	}
}

/// Both backfill and foreground access must agree about the owner of each V1 key.
pub(crate) fn native_lease_identity(tx: &Tx<'_, impl AccessMode>, key: &str) -> (i16, String) {
	match LeaseMapping::from_tx(tx).framework_key(key) {
		Some(translated) => (c::LEASE_DOMAIN_LEASE, translated),
		None => (c::LEASE_DOMAIN_APPLICATION, key.to_owned()),
	}
}

impl LeaseIdentity<'_> {
	fn legacy_key(self, tx: &Tx<'_, impl AccessMode>) -> Option<String> {
		let mapping = LeaseMapping::from_tx(tx);
		match self.domain {
			c::LEASE_DOMAIN_APPLICATION => mapping
				.framework_key(self.key)
				.is_none()
				.then(|| self.key.to_owned()),
			c::LEASE_DOMAIN_LEASE if self.key.starts_with(c::CACHE_LEASE_KEY_PREFIX) => {
				super::codec::legacy_cache_lease_key(mapping.cache?, self.key)
			}
			c::LEASE_DOMAIN_LEASE => v2_lease_key_to_v1(mapping.root, self.key),
			_ => None,
		}
	}

	fn require_legacy_key(self, tx: &Tx<'_, impl AccessMode>) -> Result<String, V1BridgeError> {
		if self.domain == c::LEASE_DOMAIN_APPLICATION
			&& let Some(root) = LeaseMapping::from_tx(tx).root
		{
			// pre.14 can finalize the import while a grant is live. It moves
			// imported Once keys and switches named leases to native keys.
			let mut parts = self.key.split(c::KEY_SEPARATOR);
			let rekey = parts.next() == Some(root)
				&& parts.next() == Some(c::V10_ONCE_KEY_PART)
				&& parts.next() == Some(c::V10_MUTEX_KEY_PART)
				&& parts.count() == 2;
			if rekey || super::codec::v1_lease_key_to_v2(None, self.key).is_some() {
				return Err(V1BridgeError::precondition_failed(
					"pre.14 can reassign this lease during import finalization",
				));
			}
		}
		self.legacy_key(tx).ok_or_else(|| V1BridgeError::precondition_failed(
			"V1 cannot distinguish this lease from another lease domain. Use a different key or wait for V2 cutover."
		))
	}
}

pub(crate) async fn read_v1_lease(
	tx: &mut Tx<'_, impl AccessMode>,
	v1: &V1LegacyLayout,
	identity: LeaseIdentity<'_>,
) -> Result<Option<V1LeaseRow>, V1BridgeError> {
	let v1_key = match tx.storage_mode() {
		RuntimeMode::V1Coexisting => identity.require_legacy_key(tx)?,
		RuntimeMode::V2Migrating => {
			let Some(key) = identity.legacy_key(tx) else {
				return Ok(None);
			};
			key
		}
		RuntimeMode::V2Native => return Ok(None),
	};
	let sql = audited_sql!(
		"SELECT body, {clock} \
		 FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) $2",
		table = &v1.core,
		clock = &PgStatementMicrosSql,
	);
	let row: Option<(Option<Bytea>, i64)> = tx
		.fetch_optional_as(
			c::LEASE_FETCH_HOLDER_LABEL,
			owned_portable_query(sql)
				.bind_validated(c::V1_NAMESPACE_LEASES)
				.bind_validated(v1_key.as_bytes()),
		)
		.await?;
	let Some((Some(Bytea(body)), observed_at)) = row else {
		return Ok(None);
	};
	let decoded = decode_lease_body(&body).map_err(V1BridgeError::Decode)?;
	Ok(Some(V1LeaseRow {
		last_fencing_token: decoded.last_fencing_token,
		claim: decoded.claim,
		observed_at,
	}))
}

/// Attempts to acquire a lease in legacy `paranoid_core` during `V1Coexisting`.
pub(crate) async fn try_acquire_lease_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	identity: LeaseIdentity<'_>,
	holder_id: &str,
	token: &[u8; 32],
	duration_micros: i64,
) -> Result<Option<Option<(i64, i64)>>, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(None);
	}
	let key = identity.require_legacy_key(tx)?;
	try_acquire_lease_in_v1_pinned(tx, ctx, &key, holder_id, token, duration_micros)
		.await
		.map(Some)
}

/// Attempts to acquire a lease in legacy `paranoid_core` when `paranoid_control` has already been
/// pinned active in `tx`.
pub(crate) async fn try_acquire_lease_in_v1_pinned(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	key: &str,
	holder_id: &str,
	token: &[u8; 32],
	duration_micros: i64,
) -> Result<Option<(i64, i64)>, V1BridgeError> {
	let key_bytes = key.as_bytes();
	reserve_placeholder(
		tx,
		&ctx.v1_layout.core,
		c::V1_NAMESPACE_LEASES,
		key_bytes,
		c::LEASE_ACQUIRE_LABEL,
	)
	.await?;
	let (body, observed_at) = lock_body_with_clock(
		tx,
		&ctx.v1_layout.core,
		c::V1_NAMESPACE_LEASES,
		key_bytes,
		c::LEASE_ACQUIRE_LABEL,
	)
	.await?
	.ok_or_else(|| {
		V1BridgeError::Decode("v1 lease reservation row disappeared before lock".to_owned())
	})?;

	let prev_fence = match body {
		None => 0_i64,
		Some(bytes) => {
			let current = decode_lease_body(&bytes).map_err(V1BridgeError::Decode)?;
			if current
				.claim
				.as_ref()
				.is_some_and(|claim| observed_at < claim.expires_at)
			{
				return Ok(None);
			}
			current.last_fencing_token
		}
	};

	let Some(next_fence) = prev_fence.checked_add(1) else {
		cleanup_placeholder(
			tx,
			&ctx.v1_layout.core,
			c::V1_NAMESPACE_LEASES,
			key_bytes,
			c::LEASE_ACQUIRE_LABEL,
		)
		.await?;
		return Err(V1BridgeError::Decode(
			"v1 lease fencing token exhausted i64::MAX".to_owned(),
		));
	};
	let Some(expires_at) = observed_at.checked_add(duration_micros) else {
		cleanup_placeholder(
			tx,
			&ctx.v1_layout.core,
			c::V1_NAMESPACE_LEASES,
			key_bytes,
			c::LEASE_ACQUIRE_LABEL,
		)
		.await?;
		return Err(V1BridgeError::Decode(
			"v1 lease expiration timestamp overflowed i64::MAX".to_owned(),
		));
	};

	let updated = DecodedV1Lease {
		last_fencing_token: next_fence,
		claim: Some(DecodedV1LeaseClaim {
			holder_id: holder_id.to_owned(),
			fencing_token: next_fence,
			lease_token: *token,
			expires_at,
		}),
	};
	write_v1_lease_row(
		tx,
		&ctx.v1_layout,
		key_bytes,
		&updated,
		Some(expires_at),
		observed_at,
		c::LEASE_ACQUIRE_LABEL,
	)
	.await?;
	Ok(Some((next_fence, expires_at)))
}

/// Attempts to renew a live lease in legacy `paranoid_core` during `V1Coexisting`.
pub(crate) async fn try_renew_lease_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	identity: LeaseIdentity<'_>,
	token: &[u8; 32],
	next_token: &crate::fleet::lease::Token,
	duration_micros: i64,
) -> Result<Option<Option<i64>>, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(None);
	}
	let v1_key = identity.require_legacy_key(tx)?;
	let Some((Some(bytes), observed_at)) = lock_body_with_clock(
		tx,
		&ctx.v1_layout.core,
		c::V1_NAMESPACE_LEASES,
		v1_key.as_bytes(),
		c::LEASE_RENEW_LABEL,
	)
	.await?
	else {
		return Ok(Some(None));
	};

	let current = decode_lease_body(&bytes).map_err(V1BridgeError::Decode)?;
	let Some(mut claim) = current.claim else {
		return Ok(Some(None));
	};
	if observed_at >= claim.expires_at || !bool::from(claim.lease_token.ct_eq(token)) {
		return Ok(Some(None));
	}

	let new_expires_at = observed_at
		.checked_add(duration_micros)
		.ok_or_else(|| V1BridgeError::Decode("v1 lease renewal overflowed i64::MAX".to_owned()))?;
	claim.expires_at = new_expires_at;
	claim.lease_token = *next_token.as_bytes();
	let updated = DecodedV1Lease {
		last_fencing_token: current.last_fencing_token,
		claim: Some(claim),
	};
	write_v1_lease_row(
		tx,
		&ctx.v1_layout,
		v1_key.as_bytes(),
		&updated,
		Some(new_expires_at),
		observed_at,
		c::LEASE_RENEW_LABEL,
	)
	.await?;
	Ok(Some(Some(new_expires_at)))
}

/// Attempts to release a live lease in legacy `paranoid_core` during `V1Coexisting`, preserving
/// its durable `last_fencing_token` history.
pub(crate) async fn release_lease_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	identity: LeaseIdentity<'_>,
	tokens: RenewalTokens<&[u8; 32]>,
) -> Result<Option<bool>, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(None);
	}
	let key = identity.require_legacy_key(tx)?;
	release_lease_in_v1_pinned(tx, ctx, &key, tokens)
		.await
		.map(Some)
}

/// Attempts to release a live lease in legacy `paranoid_core` when `paranoid_control` has already
/// been pinned active in `tx`.
pub(crate) async fn release_lease_in_v1_pinned(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	v1_key: &str,
	tokens: RenewalTokens<&[u8; 32]>,
) -> Result<bool, V1BridgeError> {
	let Some((Some(bytes), observed_at)) = lock_body_with_clock(
		tx,
		&ctx.v1_layout.core,
		c::V1_NAMESPACE_LEASES,
		v1_key.as_bytes(),
		c::LEASE_RELEASE_LABEL,
	)
	.await?
	else {
		return Ok(false);
	};

	let current = decode_lease_body(&bytes).map_err(V1BridgeError::Decode)?;
	let is_matching_live = current.claim.as_ref().is_some_and(|claim| {
		observed_at < claim.expires_at && tokens.matches(|token| claim.lease_token.ct_eq(*token))
	});
	if !is_matching_live {
		return Ok(false);
	}

	let released = DecodedV1Lease {
		last_fencing_token: current.last_fencing_token,
		claim: None,
	};
	write_v1_lease_row(
		tx,
		&ctx.v1_layout,
		v1_key.as_bytes(),
		&released,
		None,
		observed_at,
		c::LEASE_RELEASE_LABEL,
	)
	.await?;
	Ok(true)
}

async fn write_v1_lease_row(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	key: &[u8],
	lease: &DecodedV1Lease,
	claim_expires_at: Option<i64>,
	updated_at: i64,
	label: &'static str,
) -> Result<(), V1BridgeError> {
	let encoded = encode_lease_body(lease).map_err(V1BridgeError::Decode)?;
	let index_fields = encode_lease_index_fields(claim_expires_at);
	update_permanent_row(
		tx,
		&v1.core,
		c::V1_NAMESPACE_LEASES,
		key,
		&encoded,
		updated_at,
		Some(&index_fields),
		label,
	)
	.await?;
	Ok(())
}

/// Atomically moves one lease row from legacy `paranoid_core` into `paranoid_leases` when
/// `ctx.mode == V2Migrating`.
pub(crate) async fn maybe_lazy_migrate_lease(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	identity: LeaseIdentity<'_>,
) -> Result<(), V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V2Migrating {
		return Ok(());
	}
	lazy_migrate_lease(tx, ctx, identity).await
}

/// Atomically moves one lease row from legacy `paranoid_core` into `paranoid_leases`.
pub(crate) async fn lazy_migrate_lease(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	identity: LeaseIdentity<'_>,
) -> Result<(), V1BridgeError> {
	let Some(v1_key) = identity.legacy_key(tx) else {
		return Ok(());
	};
	let Some((body, updated_at)) = delete_row_returning_body_updated_at(
		tx,
		&ctx.v1_layout.core,
		c::V1_NAMESPACE_LEASES,
		v1_key.as_bytes(),
		"lease",
	)
	.await?
	else {
		return Ok(());
	};
	let lease = decode_lease_body(&body).map_err(V1BridgeError::Decode)?;
	insert_migrated_lease(tx, ctx, identity, &lease, updated_at).await?;
	Ok(())
}

/// Migrates a V1 lease and hashes its live capability token.
pub(crate) async fn insert_migrated_lease(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	identity: LeaseIdentity<'_>,
	lease: &DecodedV1Lease,
	updated_at: i64,
) -> Result<(), V1BridgeError> {
	// The native sequence exceeds every V1 token. An unheld V1 lease
	// needs no row to preserve its grant order.
	if lease.claim.is_none() {
		return Ok(());
	}
	let format_version = write_format_version();
	let token_hash = lease
		.claim
		.as_ref()
		.map(|claim| hash_lease_token(&claim.lease_token));
	let insert_sql = audited_sql!(
		"INSERT INTO {table} (\
			domain, key, format_version, last_fencing_token, holder_id, token_hash, expires_at, updated_at\
		) VALUES ({domain}, $1, {format_version}, $2, $3, $4, $5, $6)",
		table = &ctx.layout.leases,
		domain = &identity.domain,
		format_version = &format_version,
	);
	tx.exec(
		c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
		owned_portable_query(insert_sql)
			.bind_validated(identity.key)
			.bind_validated(lease.last_fencing_token)
			.bind_validated(lease.claim.as_ref().map(|c| c.holder_id.as_str()))
			.bind_validated(token_hash.as_ref().map(|hash| hash.as_slice()))
			.bind_validated(lease.claim.as_ref().map(|c| c.expires_at))
			.bind_validated(updated_at),
	)
	.await
	.map(|_| ())
	.map_err(V1BridgeError::Database)
}

// ---------------------------------------------------------------------------
// Fleet scalars (`paranoid_fleet`) coexistence & lazy migration
// ---------------------------------------------------------------------------

/// Atomically moves one cache invalidation epoch row from legacy `paranoid_fleet` into
/// `paranoid_counters` when `ctx.mode == V2Migrating`.
pub(crate) async fn maybe_lazy_migrate_cache_epoch(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	key: &str,
) -> Result<(), V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V2Migrating {
		return Ok(());
	}
	lazy_migrate_cache_epoch(tx, ctx, key).await
}

/// Atomically moves one cache invalidation epoch row from legacy `paranoid_fleet` into
/// `paranoid_counters`.
pub(crate) async fn lazy_migrate_cache_epoch(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	key: &str,
) -> Result<(), V1BridgeError> {
	let Some((body, updated_at)) = delete_row_returning_body_updated_at(
		tx,
		&ctx.v1_layout.fleet,
		c::V1_NAMESPACE_FLEET_CACHE_EPOCH,
		&cache_epoch_key(key),
		"cache epoch",
	)
	.await?
	else {
		return Ok(());
	};
	let value = decode_cache_epoch_body(&body).map_err(V1BridgeError::Decode)?;
	insert_migrated_counter_row(
		tx,
		ctx,
		c::COUNTER_DOMAIN_CACHE_EPOCH,
		key,
		value,
		updated_at,
	)
	.await?;
	Ok(())
}
