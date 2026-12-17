//! V1 cache coexistence and backfill.

use crate::contract::constants as c;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::{AccessMode, Tx, Write, owned_portable_query};
use crate::fleet::acquisition_capability::RenewalTokens;
use crate::fleet::cache::CacheWrite;
use crate::installation::context::RuntimeContext;
use crate::installation::layout::V1LegacyLayout;
use crate::installation::mode::{
	RuntimeMode, V1CachePayloadPolicy, V1PayloadEnvelope, V1PayloadRepresentation,
};
use crate::upgrade::from_v1::V1BridgeError;
use crate::upgrade::from_v1::codec::{
	DecodedV1CacheEntry, DecodedV1CachePayloadKind, cache_entry_key, cache_epoch_key,
	decode_cache_entry_body, decode_cache_epoch_body, encode_cache_entry_body,
	encode_cache_epoch_body,
};
use crate::upgrade::from_v1::detect::{V1AppScopeKind, namespace_for_kind};
use crate::upgrade::from_v1::fleet::{release_lease_in_v1_pinned, try_acquire_lease_in_v1_pinned};
use crate::upgrade::from_v1::v1_table::{
	delete_app_row_returning, insert_migrated_kv_row, insert_permanent_row_if_absent_now,
	lock_body, peek_body, read_app_row, upsert_permanent_row_now,
};

/// Schema identifier and readable representations declared by a V2 cache handle.
#[derive(Clone, Debug)]
pub(crate) struct V1CacheReaderCapabilities {
	pub(crate) identifier: &'static str,
	pub(crate) representations: Vec<V1PayloadRepresentation>,
}

impl V1CacheReaderCapabilities {
	pub(crate) fn from_schema(
		capabilities: primitives_rs::serialization::versioned_state::StateSchemaCapabilities<'_>,
	) -> Self {
		let mut representations = Vec::new();
		capabilities.for_each_representation(|version, capability| {
			representations.push(V1PayloadRepresentation {
				version,
				envelope: match capability.format {
					crate::kv::StateRepresentationFormat::Json => V1PayloadEnvelope::NativeJson,
					crate::kv::StateRepresentationFormat::Bytes => V1PayloadEnvelope::SourceBytes,
				},
			});
		});
		Self {
			identifier: capabilities.identifier(),
			representations,
		}
	}
}

/// One fresh cache entry read from legacy `paranoid_app`.
pub(crate) struct V1FreshCacheEntry {
	pub(crate) schema_version: u32,
	pub(crate) payload: Vec<u8>,
}

/// One cache entry row read from legacy `paranoid_app` during `V2Migrating`.
pub(crate) struct V1MigratingCacheEntry {
	pub(crate) epoch: i64,
	pub(crate) schema_version: u32,
	pub(crate) payload_kind: DecodedV1CachePayloadKind,
	pub(crate) payload: Vec<u8>,
	pub(crate) expires_at: Option<i64>,
	pub(crate) observed_at: i64,
}

/// Result of attempting cache fresh-check or compute-lease acquisition in `V1Coexisting`.
pub(crate) enum V1CacheAcquireOutcome {
	Fresh(V1FreshCacheEntry),
	Acquired {
		fencing_token: i64,
		expires_at: i64,
		epoch_at_acquire: i64,
	},
	Busy,
}

// ---------------------------------------------------------------------------
// CoalescingCache (`paranoid_fleet` epochs + `paranoid_app` entries)
// ---------------------------------------------------------------------------

/// Reads an unmigrated cache invalidation epoch from legacy `paranoid_fleet`.
pub(crate) async fn read_v1_cache_epoch_for_migrating(
	tx: &mut Tx<'_, impl AccessMode>,
	v1: &V1LegacyLayout,
	cache_key: &str,
) -> Result<Option<i64>, V1BridgeError> {
	let legacy_key = cache_epoch_key(cache_key);
	let Some(body) = peek_body(
		tx,
		&v1.fleet,
		c::V1_NAMESPACE_FLEET_CACHE_EPOCH,
		&legacy_key,
		c::CACHE_FETCH_LABEL,
	)
	.await?
	else {
		return Ok(None);
	};
	decode_cache_epoch_body(&body)
		.map(Some)
		.map_err(V1BridgeError::Decode)
}

/// Reads an unmigrated cache entry from legacy `paranoid_app` during `V2Migrating`.
pub(crate) async fn read_v1_cache_entry_for_migrating(
	tx: &mut Tx<'_, impl AccessMode>,
	ctx: &RuntimeContext,
	cache_key: &str,
	key_parts: &[String],
) -> Result<Option<V1MigratingCacheEntry>, V1BridgeError> {
	let bridge = tx.migrating_bridge();
	let namespace = namespace_for_kind(&bridge.app_scopes, V1AppScopeKind::CacheEntry);
	read_v1_cache_entry_raw(tx, &ctx.v1_layout, namespace, cache_key, key_parts).await
}

async fn read_v1_cache_entry_raw(
	tx: &mut Tx<'_, impl AccessMode>,
	v1: &V1LegacyLayout,
	namespace: Option<&[u8]>,
	cache_key: &str,
	key_parts: &[String],
) -> Result<Option<V1MigratingCacheEntry>, V1BridgeError> {
	let entry_key = cache_entry_key(cache_key, key_parts);
	let Some((body, expires_at, _updated_at, observed_at)) =
		read_app_row(tx, &v1.app, namespace, &entry_key, c::CACHE_FETCH_LABEL).await?
	else {
		return Ok(None);
	};
	let decoded = decode_cache_entry_body(&entry_key, &body).map_err(V1BridgeError::Decode)?;
	let schema_version = u32::try_from(decoded.schema_version).map_err(|_| {
		V1BridgeError::Decode(format!(
			"v1 cache entry schema_version {} must be positive",
			decoded.schema_version
		))
	})?;
	Ok(Some(V1MigratingCacheEntry {
		epoch: decoded.epoch,
		schema_version,
		payload_kind: decoded.payload_kind,
		payload: decoded.payload,
		expires_at,
		observed_at,
	}))
}

/// Reads a fresh cache entry in `V1Coexisting`. Outer `None` means not in v1 or cutover occurred.
pub(crate) async fn fetch_cache_in_v1(
	tx: &mut Tx<'_, impl AccessMode>,
	ctx: &RuntimeContext,
	cache_key: &str,
	key_parts: &[String],
	reader: &V1CacheReaderCapabilities,
) -> Result<Option<Option<V1FreshCacheEntry>>, V1BridgeError> {
	let Some(snapshot) = tx.v1_control() else {
		return Ok(None);
	};
	let Some(payload_policy) = snapshot.cache_payload_policy.as_ref() else {
		return Ok(Some(None));
	};
	validate_v1_cache_reader_policy(payload_policy, reader)?;
	let namespace = namespace_for_kind(&snapshot.app_scopes, V1AppScopeKind::CacheEntry);
	let current_epoch = read_v1_cache_epoch_for_migrating(tx, &ctx.v1_layout, cache_key)
		.await?
		.unwrap_or(0);
	let Some(entry) =
		read_v1_cache_entry_raw(tx, &ctx.v1_layout, namespace, cache_key, key_parts).await?
	else {
		return Ok(Some(None));
	};
	if entry.epoch < current_epoch
		|| entry
			.expires_at
			.is_some_and(|expires_at_value| expires_at_value <= entry.observed_at)
	{
		return Ok(Some(None));
	}
	validate_v1_cache_entry_payload(payload_policy, reader, &entry)?;
	Ok(Some(Some(V1FreshCacheEntry {
		schema_version: entry.schema_version,
		payload: entry.payload,
	})))
}

/// Deletes a cache entry from legacy `paranoid_app` in `V1Coexisting`.
pub(crate) async fn delete_cache_entry_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	cache_key: &str,
	key_parts: &[String],
) -> Result<Option<bool>, V1BridgeError> {
	let Some(snapshot) = tx.v1_control() else {
		return Ok(None);
	};
	let namespace = namespace_for_kind(&snapshot.app_scopes, V1AppScopeKind::CacheEntry);
	delete_v1_cache_entry_raw(tx, &ctx.v1_layout, namespace, cache_key, key_parts)
		.await
		.map(Some)
}

/// Deletes an unmigrated cache entry from legacy `paranoid_app` when `ctx.mode == V2Migrating`.
pub(crate) async fn delete_v1_cache_entry_for_migrating(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	cache_key: &str,
	key_parts: &[String],
) -> Result<bool, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V2Migrating {
		return Ok(false);
	}
	let bridge = tx.migrating_bridge();
	let namespace = namespace_for_kind(&bridge.app_scopes, V1AppScopeKind::CacheEntry);
	delete_v1_cache_entry_raw(tx, &ctx.v1_layout, namespace, cache_key, key_parts).await
}

async fn delete_v1_cache_entry_raw(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	namespace: Option<&[u8]>,
	cache_key: &str,
	key_parts: &[String],
) -> Result<bool, V1BridgeError> {
	let Some(namespace) = namespace else {
		return Ok(false);
	};
	let entry_key = cache_entry_key(cache_key, key_parts);
	let sql = audited_sql!(
		"DELETE FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) $2 \
		   AND body IS NOT NULL \
		 RETURNING 1::pg_catalog.int4",
		table = &v1.app,
	);
	let rows = tx
		.fetch_all(
			c::CACHE_EVICT_LABEL,
			owned_portable_query(sql)
				.bind_validated(namespace)
				.bind_validated(entry_key.as_slice()),
		)
		.await?;
	Ok(!rows.is_empty())
}

/// Increments a cache invalidation epoch in legacy `paranoid_fleet` in `V1Coexisting`.
pub(crate) async fn invalidate_all_cache_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	cache_key: &str,
) -> Result<Option<()>, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V1Coexisting {
		return Ok(None);
	}
	let legacy_key = cache_epoch_key(cache_key);
	let table = &ctx.v1_layout.fleet;
	let namespace = c::V1_NAMESPACE_FLEET_CACHE_EPOCH;
	let label = c::CACHE_INVALIDATE_ALL_LABEL;
	let first = encode_cache_epoch_body(1).map_err(V1BridgeError::Decode)?;
	if !insert_permanent_row_if_absent_now(tx, table, namespace, &legacy_key, &first, label).await?
	{
		let epoch = match lock_body(tx, table, namespace, &legacy_key, label).await? {
			Some(body) => decode_cache_epoch_body(&body).map_err(V1BridgeError::Decode)?,
			None => 0,
		};
		let next = epoch
			.checked_add(1)
			.ok_or_else(|| V1BridgeError::Decode("V1 cache epoch reached i64::MAX".to_owned()))?;
		let body = encode_cache_epoch_body(next).map_err(V1BridgeError::Decode)?;
		upsert_permanent_row_now(tx, table, namespace, &legacy_key, &body, label).await?;
	}
	Ok(Some(()))
}

pub(super) fn validate_v1_cache_reader_policy(
	policy: &V1CachePayloadPolicy,
	reader: &V1CacheReaderCapabilities,
) -> Result<(), V1BridgeError> {
	match policy {
		V1CachePayloadPolicy::Opaque => {
			if !reader.representations.iter().any(|rep| rep.version == 1) {
				return Err(V1BridgeError::config_mismatch(
					"V1 opaque cache scope requires a schema reader for version 1",
				));
			}
			Ok(())
		}
		V1CachePayloadPolicy::Schema {
			identifier,
			required_readers,
			..
		} => {
			if identifier != reader.identifier {
				return Err(V1BridgeError::config_mismatch(format!(
					"V1 cache scope records schema {identifier:?}, got {:?}",
					reader.identifier
				)));
			}
			for required in required_readers {
				if !reader.representations.contains(required) {
					return Err(V1BridgeError::config_mismatch(format!(
						"V1 cache scope for schema {identifier:?} requires reading version {} with {:?} envelope",
						required.version, required.envelope
					)));
				}
			}
			Ok(())
		}
	}
}

pub(super) fn validate_v1_cache_entry_payload(
	policy: &V1CachePayloadPolicy,
	reader: &V1CacheReaderCapabilities,
	entry: &V1MigratingCacheEntry,
) -> Result<(), V1BridgeError> {
	match (policy, &entry.payload_kind) {
		(V1CachePayloadPolicy::Opaque, DecodedV1CachePayloadKind::Opaque) => Ok(()),
		(V1CachePayloadPolicy::Opaque, DecodedV1CachePayloadKind::Schema { identifier, .. }) => {
			Err(V1BridgeError::Decode(format!(
				"V1 opaque cache scope contains schema payload {identifier:?}"
			)))
		}
		(V1CachePayloadPolicy::Schema { identifier, .. }, DecodedV1CachePayloadKind::Opaque) => {
			Err(V1BridgeError::Decode(format!(
				"V1 schema cache scope {identifier:?} contains an opaque payload"
			)))
		}
		(
			V1CachePayloadPolicy::Schema {
				identifier,
				required_readers,
				..
			},
			DecodedV1CachePayloadKind::Schema {
				identifier: entry_identifier,
				envelope,
			},
		) => {
			if entry_identifier != identifier {
				return Err(V1BridgeError::Decode(format!(
					"V1 cache entry records schema {entry_identifier:?}, expected {identifier:?}"
				)));
			}
			let representation = V1PayloadRepresentation {
				version: entry.schema_version,
				envelope: *envelope,
			};
			if !required_readers.contains(&representation) {
				return Err(V1BridgeError::Decode(format!(
					"V1 cache entry for schema {identifier:?} uses version {} with {:?} envelope outside the installed reader policy",
					representation.version, representation.envelope
				)));
			}
			if !reader.representations.contains(&representation) {
				return Err(V1BridgeError::config_mismatch(format!(
					"V1 cache entry for schema {identifier:?} uses version {} with {:?} envelope, which this cache schema does not read",
					representation.version, representation.envelope
				)));
			}
			Ok(())
		}
	}
}

pub(super) fn validate_v1_cache_writer(
	policy: &V1CachePayloadPolicy,
	schema_identifier: &str,
	schema_version: u32,
	is_json: bool,
) -> Result<(), V1BridgeError> {
	match policy {
		V1CachePayloadPolicy::Opaque => {
			if schema_version != 1 {
				return Err(V1BridgeError::config_mismatch(format!(
					"V1 opaque cache scope supports only schema version 1, got version {schema_version}"
				)));
			}
			Ok(())
		}
		V1CachePayloadPolicy::Schema {
			identifier, writer, ..
		} => {
			if identifier != schema_identifier {
				return Err(V1BridgeError::config_mismatch(format!(
					"V1 cache scope records schema {identifier:?}, got {schema_identifier:?}"
				)));
			}
			let envelope = if is_json {
				V1PayloadEnvelope::NativeJson
			} else {
				V1PayloadEnvelope::SourceBytes
			};
			let wanted = V1PayloadRepresentation {
				version: schema_version,
				envelope,
			};
			if *writer != wanted {
				return Err(V1BridgeError::config_mismatch(format!(
					"V1 cache scope for schema {identifier:?} does not allow writing version {schema_version} with {envelope:?} envelope"
				)));
			}
			Ok(())
		}
	}
}

/// Checks freshness or acquires the cache compute lease in `V1Coexisting`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn try_acquire_cache_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	cache_key: &str,
	key_parts: &[String],
	lease_key: &str,
	holder_id: &str,
	lease_token: &[u8; 32],
	duration_micros: i64,
	reader: &V1CacheReaderCapabilities,
	writer_version: u32,
	writer_is_json: bool,
) -> Result<Option<V1CacheAcquireOutcome>, V1BridgeError> {
	let Some(snapshot) = tx.v1_control() else {
		return Ok(None);
	};
	let namespace = namespace_for_kind(&snapshot.app_scopes, V1AppScopeKind::CacheEntry)
		.ok_or_else(|| {
			V1BridgeError::precondition_failed("the V1 installation has no cache scope")
		})?;
	let payload_policy = snapshot.cache_payload_policy.as_ref().ok_or_else(|| {
		V1BridgeError::precondition_failed("the V1 installation has no cache payload policy")
	})?;
	validate_v1_cache_reader_policy(payload_policy, reader)?;
	validate_v1_cache_writer(
		payload_policy,
		reader.identifier,
		writer_version,
		writer_is_json,
	)?;
	let current_epoch = read_v1_cache_epoch_for_migrating(tx, &ctx.v1_layout, cache_key)
		.await?
		.unwrap_or(0);
	if let Some(entry) =
		read_v1_cache_entry_raw(tx, &ctx.v1_layout, Some(namespace), cache_key, key_parts).await?
		&& entry.epoch >= current_epoch
		&& entry
			.expires_at
			.is_none_or(|expiry| expiry > entry.observed_at)
	{
		validate_v1_cache_entry_payload(payload_policy, reader, &entry)?;
		return Ok(Some(V1CacheAcquireOutcome::Fresh(V1FreshCacheEntry {
			schema_version: entry.schema_version,
			payload: entry.payload,
		})));
	}
	let lease_key = super::codec::legacy_cache_lease_key(namespace, lease_key).ok_or_else(|| V1BridgeError::precondition_failed(
			"V1 requires an irreversible digest for this cache lease. Wait for V2 cutover before computing this entry."
		))?;
	let outcome = match try_acquire_lease_in_v1_pinned(
		tx,
		ctx,
		&lease_key,
		holder_id,
		lease_token,
		duration_micros,
	)
	.await?
	{
		Some((fencing_token, expires_at)) => {
			// A V1 publisher may commit between the miss and acquisition. A
			// first-ever grant has no preceding publisher to check.
			if fencing_token > 1
				&& let Some(Some(entry)) =
					fetch_cache_in_v1(tx, ctx, cache_key, key_parts, reader).await?
			{
				release_lease_in_v1_pinned(
					tx,
					ctx,
					&lease_key,
					RenewalTokens::Confirmed(lease_token),
				)
				.await?;
				return Ok(Some(V1CacheAcquireOutcome::Fresh(entry)));
			}
			V1CacheAcquireOutcome::Acquired {
				fencing_token,
				expires_at,
				epoch_at_acquire: current_epoch,
			}
		}
		None => V1CacheAcquireOutcome::Busy,
	};
	Ok(Some(outcome))
}

/// Atomically verifies/releases the compute lease and publishes a cache entry in `V1Coexisting`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn publish_cache_and_release_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	cache_key: &str,
	key_parts: &[String],
	lease_key: &str,
	lease_token: &[u8; 32],
	epoch_at_acquire: i64,
	schema_identifier: &str,
	schema_version: i32,
	is_json: bool,
	payload: &[u8],
	ttl_micros: Option<i64>,
) -> Result<Option<CacheWrite>, V1BridgeError> {
	let snapshot = tx.v1_control().expect("V1 admission pins the control row");
	let schema_version = u32::try_from(schema_version).map_err(|_| {
		V1BridgeError::Decode(format!(
			"cache schema_version {schema_version} must be positive"
		))
	})?;
	let namespace = namespace_for_kind(&snapshot.app_scopes, V1AppScopeKind::CacheEntry);
	let namespace = namespace.ok_or_else(|| {
		V1BridgeError::precondition_failed("the V1 installation has no cache scope")
	})?;
	let payload_policy = snapshot.cache_payload_policy.as_ref().ok_or_else(|| {
		V1BridgeError::precondition_failed("the V1 installation has no cache payload policy")
	})?;
	validate_v1_cache_writer(payload_policy, schema_identifier, schema_version, is_json)?;
	let entry_key = cache_entry_key(cache_key, key_parts);
	let encoded_body = encode_cache_entry_body(
		payload_policy,
		cache_key,
		key_parts,
		epoch_at_acquire,
		schema_identifier,
		schema_version,
		is_json,
		payload,
	)
	.map_err(V1BridgeError::Decode)?;

	let lease_key =
		super::codec::legacy_cache_lease_key(namespace, lease_key).ok_or_else(|| {
			V1BridgeError::precondition_failed("V1 cannot represent this cache lease")
		})?;
	if !release_lease_in_v1_pinned(tx, ctx, &lease_key, RenewalTokens::Confirmed(lease_token))
		.await?
	{
		return Ok(None);
	}
	if read_v1_cache_epoch_for_migrating(tx, &ctx.v1_layout, cache_key)
		.await?
		.unwrap_or(0)
		> epoch_at_acquire
	{
		return Ok(Some(CacheWrite::Invalidated));
	}
	let upsert_sql = audited_sql!(
		"WITH db_clock AS MATERIALIZED (SELECT {clock} AS now_micros) \
		 INSERT INTO {table} (namespace, key, body, expires_at, updated_at, index_fields) \
		 SELECT $1, $2, $3, \
		        CASE WHEN $4::pg_catalog.int8 IS NULL THEN NULL::pg_catalog.int8 \
		             ELSE db_clock.now_micros OPERATOR(pg_catalog.+) $4::pg_catalog.int8 END, \
		        db_clock.now_micros, \
		        '{{}}'::pg_catalog.jsonb \
		 FROM db_clock \
		 ON CONFLICT (namespace, key) DO UPDATE SET \
			body = EXCLUDED.body, \
			expires_at = EXCLUDED.expires_at, \
			updated_at = EXCLUDED.updated_at, \
			index_fields = EXCLUDED.index_fields",
		table = &ctx.v1_layout.app,
		clock = &PgStatementMicrosSql,
	);
	tx.exec(
		c::CACHE_PUBLISH_LABEL,
		owned_portable_query(upsert_sql)
			.bind_validated(namespace)
			.bind_validated(entry_key.as_slice())
			.bind_validated(encoded_body.as_slice())
			.bind_validated(ttl_micros),
	)
	.await?;
	Ok(Some(CacheWrite::Stored))
}

/// Atomically moves one unmigrated cache entry from legacy `paranoid_app` into
/// `paranoid_kv` during `V2Migrating`.
pub(crate) async fn lazy_migrate_cache_entry(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	cache_key: &str,
	key_parts: &[String],
) -> Result<(), V1BridgeError> {
	let bridge = tx.migrating_bridge();
	let namespace = namespace_for_kind(&bridge.app_scopes, V1AppScopeKind::CacheEntry);
	let entry_key = cache_entry_key(cache_key, key_parts);
	let Some((body, expires_at, updated_at, _now_micros)) =
		delete_app_row_returning(tx, &ctx.v1_layout.app, namespace, &entry_key, "cache entry")
			.await?
	else {
		return Ok(());
	};
	let decoded = decode_cache_entry_body(&entry_key, &body).map_err(V1BridgeError::Decode)?;
	insert_migrated_cache_entry(tx, ctx, &decoded, expires_at, updated_at).await?;
	Ok(())
}

/// Inserts one decoded v1 coalescing cache entry into `paranoid_kv` under
/// `KV_DOMAIN_CACHE_ENTRY`.
pub(crate) async fn insert_migrated_cache_entry(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	entry: &DecodedV1CacheEntry,
	expires_at: Option<i64>,
	updated_at: i64,
) -> Result<(), V1BridgeError> {
	insert_migrated_kv_row(
		tx,
		ctx,
		c::KV_DOMAIN_CACHE_ENTRY,
		entry.cache.as_bytes(),
		crate::fleet::namespace_keys::cache_record_key(&entry.key),
		Some(entry.schema_version),
		Some(entry.epoch),
		&entry.payload,
		expires_at,
		updated_at,
	)
	.await
}
