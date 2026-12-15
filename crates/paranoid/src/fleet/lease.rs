//! Distributed leases backed directly by `paranoid_leases`.
//!
//! Leases support both pool-owned transactions (`&Pool<Write>`) and caller-owned transactions
//! (`&mut Tx<'_, Write>`), authorize renewals and releases strictly through a private 32-byte
//! secret token, store its domain-separated verifier in `token_hash`, and emit
//! monotonically increasing [`FencingToken`] values.

use std::fmt;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use sqlx::Row;
use tokio::time::Instant;

use crate::contract::constants as c;
use crate::db::audited_sql::{PgClockMicrosSql, PgStatementMicrosSql};
use crate::db::{
	Database, DatabaseError, Read, TransactionFailure, Tx, Write, owned_portable_query,
};
use crate::error::ParanoidError;
use crate::fleet::supervisor::{
	AcquireAttempt, ClaimBackend, ClaimContext, ClaimRenewalPolicy, OwnedClaim,
};
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::{PgLayout, V1LegacyLayout};
use crate::installation::mode::SharedRuntimeMode;
use crate::upgrade::from_v1::fleet::{
	LeaseIdentity, maybe_lazy_migrate_lease, read_v1_lease, release_lease_in_v1,
	try_acquire_lease_in_v1, try_renew_lease_in_v1,
};

/// Maximum accepted persisted lease key length, in bytes.
pub const MAX_LEASE_KEY_LEN: usize = 2048;

/// Maximum accepted lease holder identifier length, in bytes.
pub const MAX_HOLDER_ID_LEN: usize = 512;

/// Minimum accepted positive lease duration.
pub const MIN_CLAIM_DURATION: StdDuration = StdDuration::from_secs(1);

/// Longest claim whose expiry fits the database clock's supported range.
pub const MAX_CLAIM_DURATION: StdDuration = c::MAX_DATABASE_DELAY;

const LEASE_TOKEN_LEN: usize = 32;

mod model;
mod options;

pub(crate) use model::Token;
pub use model::{
	ClaimDuration, FencingToken, HolderId, HolderPrefix, LeaseKey, MAX_HOLDER_PREFIX_LEN,
};
pub use options::{PgLeaseAcquireWaitOptions, PgLeaseRunOptions};

pub(crate) fn hash_lease_token(token: &[u8; LEASE_TOKEN_LEN]) -> [u8; 32] {
	crate::capability::verifier(token, c::LEASE_TOKEN_HASH_CONTEXT)
}

/// One distributed lease backed by `paranoid_leases`.
///
/// At most one holder can hold a live claim for a key at a time. `try_acquire`, `try_renew`,
/// and `release` accept both `&Pool<Write>` and `&mut Tx<'_, Write>` so applications can compose
/// lease transitions atomically with application SQL.
#[derive(Clone)]
pub struct PgLease {
	ctx: Arc<RuntimeContext>,
	key: LeaseKey,
	domain: i16,
}

impl PgLease {
	pub(crate) fn new(ctx: Arc<RuntimeContext>, key: LeaseKey) -> Self {
		Self::new_with_domain(ctx, key, c::LEASE_DOMAIN_LEASE)
	}

	pub(crate) fn new_with_domain(ctx: Arc<RuntimeContext>, key: LeaseKey, domain: i16) -> Self {
		Self { ctx, key, domain }
	}

	/// Returns the lease's key.
	pub fn key(&self) -> &LeaseKey {
		&self.key
	}

	/// Fetches the current live holder at the database clock reading, if any.
	///
	/// The returned holder snapshot is diagnostic only and grants no mutation authority.
	pub async fn fetch_live_holder(
		&self,
		database: impl Database<Read>,
	) -> Result<Option<PgLeaseHolder>, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		fetch_live_lease_holder_detached_in_domain(
			database,
			&self.ctx.layout,
			&self.ctx.v1_layout,
			&self.ctx.mode,
			self.domain,
			&self.key,
		)
		.await
	}

	/// Acquires the lease for `duration` when no live claim holds it.
	///
	/// Accepts either `&Pool<Write>` or a caller's `&mut Tx<'_, Write>`.
	pub async fn try_acquire(
		&self,
		database: impl Database<Write>,
		duration: ClaimDuration,
	) -> Result<Option<PgLeaseClaim>, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let holder_id = HolderPrefix::generate_holder_id_for_prefix(&self.ctx.holder_prefix)?;
		let lease_token = Token::generate()?;
		let usable_until = duration.deadline()?;
		let key = &self.key;
		let domain = self.domain;
		let identity = LeaseIdentity {
			domain,
			key: key.as_str(),
		};
		let ctx = &self.ctx;

		let acquired = ctx
			.write(database, c::LEASE_ACQUIRE_LABEL, async |tx| {
				if let Some(v1_result) = try_acquire_lease_in_v1(
					tx,
					ctx,
					identity,
					holder_id.as_str(),
					lease_token.as_bytes(),
					duration.positive_micros(),
				)
				.await?
				{
					return v1_result
						.map(|(fencing_raw, expires_at)| {
							Ok((FencingToken::from_i64(fencing_raw)?, expires_at))
						})
						.transpose();
				}
				maybe_lazy_migrate_lease(tx, ctx, identity).await?;
				try_acquire_lease_v2(
					tx,
					&ctx.layout,
					domain,
					key,
					&holder_id,
					lease_token.as_bytes(),
					duration,
				)
				.await
			})
			.await?;

		Ok(acquired.map(|(fencing_token, expires_at_unix_micros)| {
			PgLeaseClaim::from_parts(
				self.key.clone(),
				holder_id,
				fencing_token,
				lease_token,
				expires_at_unix_micros,
				usable_until,
			)
		}))
	}

	/// Extends a live claim by `duration` from the database clock and rotates its private token.
	///
	/// Returns `Ok(None)` when `claim` no longer holds the lease. Accepts either `&Pool<Write>` or
	/// a caller's `&mut Tx<'_, Write>`.
	pub async fn try_renew(
		&self,
		database: impl Database<Write>,
		claim: &PgLeaseClaim,
		duration: ClaimDuration,
	) -> Result<Option<PgLeaseClaim>, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		if claim.key() != &self.key {
			return Ok(None);
		}
		let next_token = Token::generate()?;
		let usable_until = duration.deadline()?;
		let key = &self.key;
		let domain = self.domain;
		let identity = LeaseIdentity {
			domain,
			key: key.as_str(),
		};
		let ctx = &self.ctx;

		let renewed = ctx
			.write(database, c::LEASE_RENEW_LABEL, async |tx| {
				if let Some(v1_result) = try_renew_lease_in_v1(
					tx,
					ctx,
					identity,
					claim.token_bytes(),
					&next_token,
					duration.positive_micros(),
				)
				.await?
				{
					return Ok(v1_result.map(|expires_at| (claim.fencing_token(), expires_at)));
				}
				maybe_lazy_migrate_lease(tx, ctx, identity).await?;
				try_renew_lease_v2(
					tx,
					&ctx.layout,
					domain,
					key,
					claim.token_bytes(),
					next_token.as_bytes(),
					duration,
				)
				.await
			})
			.await?;

		Ok(renewed.map(|(fencing_token, expires_at_unix_micros)| {
			PgLeaseClaim::from_parts(
				self.key.clone(),
				claim.holder_id().clone(),
				fencing_token,
				next_token,
				expires_at_unix_micros,
				usable_until,
			)
		}))
	}

	/// Releases a live claim while retaining durable fencing token history.
	///
	/// Returns `Ok(false)` when `claim` no longer held the lease. Accepts either `&Pool<Write>` or
	/// a caller's `&mut Tx<'_, Write>`.
	pub async fn release(
		&self,
		database: impl Database<Write>,
		claim: &PgLeaseClaim,
	) -> Result<bool, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_cleanup()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		if claim.key() != &self.key {
			return Ok(false);
		}
		let key = &self.key;
		let domain = self.domain;
		let identity = LeaseIdentity {
			domain,
			key: key.as_str(),
		};
		let ctx = &self.ctx;
		ctx.write(database, c::LEASE_RELEASE_LABEL, async |tx| {
			if let Some(released) =
				release_lease_in_v1(tx, ctx, identity, claim.token_bytes()).await?
			{
				return Ok(released);
			}
			maybe_lazy_migrate_lease(tx, ctx, identity).await?;
			release_lease_v2(tx, &ctx.layout, domain, key, claim.token_bytes()).await
		})
		.await
	}
}

impl fmt::Debug for PgLease {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgLease")
			.field("key", &self.key)
			.finish()
	}
}

/// Fetches a lease's live holder without a live runtime handle (used by `DetachedObserver`).
pub(crate) async fn fetch_live_lease_holder_detached(
	database: impl Database<Read>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
	mode: &SharedRuntimeMode,
	key: &LeaseKey,
) -> Result<Option<PgLeaseHolder>, ParanoidError> {
	fetch_live_lease_holder_detached_in_domain(
		database,
		layout,
		v1_layout,
		mode,
		c::LEASE_DOMAIN_APPLICATION,
		key,
	)
	.await
}

async fn fetch_live_lease_holder_detached_in_domain(
	database: impl Database<Read>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
	mode: &SharedRuntimeMode,
	domain: i16,
	key: &LeaseKey,
) -> Result<Option<PgLeaseHolder>, ParanoidError> {
	mode.read(
		database,
		c::LEASE_FETCH_HOLDER_LABEL,
		layout,
		v1_layout,
		async |tx| {
			let identity = LeaseIdentity {
				domain,
				key: key.as_str(),
			};
			if let Some(row) = read_v1_lease(tx, v1_layout, identity).await? {
				return v1_lease_row_to_holder(key, row);
			}
			if tx.storage_mode() == crate::installation::mode::RuntimeMode::V1Coexisting {
				return Ok(None);
			}
			fetch_lease_holder_v2(tx, layout, domain, key).await
		},
	)
	.await
}

fn v1_lease_row_to_holder(
	key: &LeaseKey,
	row: crate::upgrade::from_v1::fleet::V1LeaseRow,
) -> Result<Option<PgLeaseHolder>, ParanoidError> {
	let Some(claim) = &row.claim else {
		return Ok(None);
	};
	if claim.expires_at <= row.observed_at {
		return Ok(None);
	}
	let holder_id = HolderId::new(claim.holder_id.clone()).map_err(|error| {
		ParanoidError::invalid_state(format!(
			"persisted coordination holder identifier is invalid: {error}"
		))
	})?;
	let fencing_token = FencingToken::from_i64(row.last_fencing_token)?;
	Ok(Some(PgLeaseHolder::from_parts(
		key.clone(),
		holder_id,
		fencing_token,
		claim.expires_at,
	)))
}

async fn fetch_lease_holder_v2(
	tx: &mut Tx<'_, Read>,
	layout: &PgLayout,
	domain: i16,
	key: &LeaseKey,
) -> Result<Option<PgLeaseHolder>, ParanoidError> {
	let sql = audited_sql!(
		"WITH db_clock AS MATERIALIZED (SELECT {clock} AS now_micros) \
		 SELECT l.format_version, l.last_fencing_token, l.holder_id, l.expires_at, db_clock.now_micros \
		 FROM {table} AS l, db_clock \
		 WHERE l.domain OPERATOR(pg_catalog.=) {domain} \
		   AND l.key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\"",
		table = &layout.leases,
		domain = &domain,
		clock = &PgStatementMicrosSql,
	);
	let row = tx
		.fetch_optional(
			c::LEASE_FETCH_HOLDER_LABEL,
			owned_portable_query(&sql).bind_validated(key.as_str()),
		)
		.await
		.map_err(ParanoidError::from_database_error)?;
	let Some(row) = row else {
		return Ok(None);
	};
	let format_version: i16 = row
		.try_get(0)
		.map_err(|e| decode_error(c::LEASE_FETCH_HOLDER_LABEL, sql.as_str(), e))?;
	check_row_format_version(format_version)?;
	let fencing_raw: i64 = row
		.try_get(1)
		.map_err(|e| decode_error(c::LEASE_FETCH_HOLDER_LABEL, sql.as_str(), e))?;
	let holder_raw: Option<String> = row
		.try_get(2)
		.map_err(|e| decode_error(c::LEASE_FETCH_HOLDER_LABEL, sql.as_str(), e))?;
	let expires_at: Option<i64> = row
		.try_get(3)
		.map_err(|e| decode_error(c::LEASE_FETCH_HOLDER_LABEL, sql.as_str(), e))?;
	let now_micros: i64 = row
		.try_get(4)
		.map_err(|e| decode_error(c::LEASE_FETCH_HOLDER_LABEL, sql.as_str(), e))?;

	let (Some(holder_text), Some(expires_at)) = (holder_raw, expires_at) else {
		return Ok(None);
	};
	if expires_at <= now_micros {
		return Ok(None);
	}
	let holder_id = HolderId::new(holder_text).map_err(|error| {
		ParanoidError::invalid_state(format!(
			"persisted coordination holder identifier is invalid: {error}"
		))
	})?;
	let fencing_token = FencingToken::from_i64(fencing_raw)?;
	Ok(Some(PgLeaseHolder::from_parts(
		key.clone(),
		holder_id,
		fencing_token,
		expires_at,
	)))
}

async fn try_acquire_lease_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	domain: i16,
	key: &LeaseKey,
	holder_id: &HolderId,
	lease_token: &[u8; LEASE_TOKEN_LEN],
	duration: ClaimDuration,
) -> Result<Option<(FencingToken, i64)>, ParanoidError> {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let token_hash = hash_lease_token(lease_token);
	let sql = audited_sql!(
		"WITH db_clock AS MATERIALIZED (SELECT {clock} AS now_micros), \
		 existing AS MATERIALIZED ( \
			SELECT format_version, expires_at FROM {table} \
			WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ), \
		 upserted AS ( \
			INSERT INTO {table} AS tbl ( \
				domain, key, format_version, last_fencing_token, holder_id, token_hash, expires_at, updated_at \
			) \
			SELECT \
				{domain}, \
				$1::pg_catalog.text COLLATE pg_catalog.\"C\", \
				{format_version}, \
				1::pg_catalog.int8, \
				$2::pg_catalog.text COLLATE pg_catalog.\"C\", \
				$3, \
				db_clock.now_micros OPERATOR(pg_catalog.+) $4, \
				db_clock.now_micros \
			FROM db_clock \
			WHERE NOT EXISTS ( \
				SELECT 1 FROM existing \
				WHERE format_version OPERATOR(pg_catalog.<) 1 \
				   OR format_version OPERATOR(pg_catalog.>) {max_format_version} \
				   OR (expires_at IS NOT NULL AND expires_at OPERATOR(pg_catalog.>) db_clock.now_micros) \
			) \
			ON CONFLICT (domain, key) DO UPDATE SET \
				format_version = EXCLUDED.format_version, \
				last_fencing_token = tbl.last_fencing_token OPERATOR(pg_catalog.+) 1::pg_catalog.int8, \
				holder_id = EXCLUDED.holder_id, \
				token_hash = EXCLUDED.token_hash, \
				(updated_at, expires_at) = ( \
					SELECT now_micros, now_micros OPERATOR(pg_catalog.+) $4 \
					FROM (SELECT {grant_clock} AS now_micros) AS granted \
				) \
			WHERE tbl.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND tbl.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND (tbl.expires_at IS NULL OR tbl.expires_at OPERATOR(pg_catalog.<=) {grant_clock}) \
			RETURNING last_fencing_token, expires_at \
		 ) \
		 SELECT \
			(SELECT format_version FROM existing) AS existing_format_version, \
			EXISTS ( \
				SELECT 1 FROM existing \
				WHERE expires_at IS NOT NULL AND expires_at OPERATOR(pg_catalog.>) (SELECT now_micros FROM db_clock) \
			) AS existing_held, \
			upserted.last_fencing_token, \
			upserted.expires_at \
		 FROM (SELECT 1) AS _one \
		 LEFT JOIN upserted ON TRUE",
		table = &layout.leases,
		domain = &domain,
		clock = &PgStatementMicrosSql,
		grant_clock = &PgClockMicrosSql,
		format_version = &format_version,
		max_format_version = &max_format_version,
	);
	let row = tx
		.fetch_one(
			c::LEASE_ACQUIRE_LABEL,
			owned_portable_query(&sql)
				.bind_validated(key.as_str())
				.bind_validated(holder_id.as_str())
				.bind_validated(token_hash.as_slice())
				.bind_validated(duration.positive_micros()),
		)
		.await
		.map_err(ParanoidError::from_database_error)?;
	let existing_format_version: Option<i16> = row
		.try_get(0)
		.map_err(|e| decode_error(c::LEASE_ACQUIRE_LABEL, sql.as_str(), e))?;
	if let Some(found) = existing_format_version {
		check_row_format_version(found)?;
	}
	let existing_held: bool = row
		.try_get(1)
		.map_err(|e| decode_error(c::LEASE_ACQUIRE_LABEL, sql.as_str(), e))?;
	let fencing_raw: Option<i64> = row
		.try_get(2)
		.map_err(|e| decode_error(c::LEASE_ACQUIRE_LABEL, sql.as_str(), e))?;
	let expires_at: Option<i64> = row
		.try_get(3)
		.map_err(|e| decode_error(c::LEASE_ACQUIRE_LABEL, sql.as_str(), e))?;
	if let (Some(fencing_raw), Some(expires_at)) = (fencing_raw, expires_at) {
		let fencing_token = FencingToken::from_i64(fencing_raw)?;
		return Ok(Some((fencing_token, expires_at)));
	}
	if !existing_held {
		verify_lease_format_version_after_race(tx, layout, domain, key, c::LEASE_ACQUIRE_LABEL)
			.await?;
	}
	Ok(None)
}

async fn try_renew_lease_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	domain: i16,
	key: &LeaseKey,
	current_token: &[u8; LEASE_TOKEN_LEN],
	next_token: &[u8; LEASE_TOKEN_LEN],
	duration: ClaimDuration,
) -> Result<Option<(FencingToken, i64)>, ParanoidError> {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let current_hash = hash_lease_token(current_token);
	let next_hash = hash_lease_token(next_token);
	let sql = audited_sql!(
		"WITH existing AS MATERIALIZED ( \
			SELECT format_version FROM {table} \
			WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			FOR UPDATE \
		 ), \
		 db_clock AS MATERIALIZED (SELECT {clock} AS now_micros FROM existing), \
		 updated AS ( \
			UPDATE {table} \
			SET \
				format_version = {format_version}, \
				token_hash = $3, \
				expires_at = (SELECT now_micros FROM db_clock) OPERATOR(pg_catalog.+) $4, \
				updated_at = (SELECT now_micros FROM db_clock) \
			WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			  AND format_version OPERATOR(pg_catalog.>=) 1 \
			  AND format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND token_hash OPERATOR(pg_catalog.=) $2 \
			  AND expires_at OPERATOR(pg_catalog.>) (SELECT now_micros FROM db_clock) \
			RETURNING last_fencing_token, expires_at \
		 ) \
		 SELECT \
			(SELECT format_version FROM existing) AS existing_format_version, \
			updated.last_fencing_token, \
			updated.expires_at \
		 FROM (SELECT 1) AS _one \
		 LEFT JOIN updated ON TRUE",
		table = &layout.leases,
		domain = &domain,
		clock = &PgClockMicrosSql,
		format_version = &format_version,
		max_format_version = &max_format_version,
	);
	let row = tx
		.fetch_one(
			c::LEASE_RENEW_LABEL,
			owned_portable_query(&sql)
				.bind_validated(key.as_str())
				.bind_validated(current_hash.as_slice())
				.bind_validated(next_hash.as_slice())
				.bind_validated(duration.positive_micros()),
		)
		.await
		.map_err(ParanoidError::from_database_error)?;
	let existing_format_version: Option<i16> = row
		.try_get(0)
		.map_err(|e| decode_error(c::LEASE_RENEW_LABEL, sql.as_str(), e))?;
	if let Some(found) = existing_format_version {
		check_row_format_version(found)?;
	}
	let fencing_raw: Option<i64> = row
		.try_get(1)
		.map_err(|e| decode_error(c::LEASE_RENEW_LABEL, sql.as_str(), e))?;
	let expires_at: Option<i64> = row
		.try_get(2)
		.map_err(|e| decode_error(c::LEASE_RENEW_LABEL, sql.as_str(), e))?;
	match (fencing_raw, expires_at) {
		(Some(fencing_raw), Some(expires_at)) => {
			let fencing_token = FencingToken::from_i64(fencing_raw)?;
			Ok(Some((fencing_token, expires_at)))
		}
		_ => Ok(None),
	}
}

async fn release_lease_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	domain: i16,
	key: &LeaseKey,
	current_token: &[u8; LEASE_TOKEN_LEN],
) -> Result<bool, ParanoidError> {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let current_hash = hash_lease_token(current_token);
	let sql = audited_sql!(
		"WITH existing AS MATERIALIZED ( \
			SELECT format_version FROM {table} \
			WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			FOR UPDATE \
		 ), \
		 db_clock AS MATERIALIZED (SELECT {clock} AS now_micros FROM existing), \
		 updated AS ( \
			UPDATE {table} \
			SET \
				format_version = {format_version}, \
				holder_id = NULL, \
				token_hash = NULL, \
				expires_at = NULL, \
				updated_at = (SELECT now_micros FROM db_clock) \
			WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			  AND format_version OPERATOR(pg_catalog.>=) 1 \
			  AND format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND token_hash OPERATOR(pg_catalog.=) $2 \
			  AND expires_at OPERATOR(pg_catalog.>) (SELECT now_micros FROM db_clock) \
			RETURNING 1 AS did_release \
		 ) \
		 SELECT \
			(SELECT format_version FROM existing) AS existing_format_version, \
			EXISTS (SELECT 1 FROM updated) AS released",
		table = &layout.leases,
		domain = &domain,
		clock = &PgClockMicrosSql,
		format_version = &format_version,
		max_format_version = &max_format_version,
	);
	let row = tx
		.fetch_one(
			c::LEASE_RELEASE_LABEL,
			owned_portable_query(&sql)
				.bind_validated(key.as_str())
				.bind_validated(current_hash.as_slice()),
		)
		.await
		.map_err(ParanoidError::from_database_error)?;
	let existing_format_version: Option<i16> = row
		.try_get(0)
		.map_err(|e| decode_error(c::LEASE_RELEASE_LABEL, sql.as_str(), e))?;
	if let Some(found) = existing_format_version {
		check_row_format_version(found)?;
	}
	let released: bool = row
		.try_get(1)
		.map_err(|e| decode_error(c::LEASE_RELEASE_LABEL, sql.as_str(), e))?;
	Ok(released)
}

async fn verify_lease_format_version_after_race(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	domain: i16,
	key: &LeaseKey,
	label: &'static str,
) -> Result<(), ParanoidError> {
	let sql = audited_sql!(
		"SELECT format_version FROM {table} \
		 WHERE domain OPERATOR(pg_catalog.=) {domain} \
		   AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\"",
		table = &layout.leases,
		domain = &domain,
	);
	let row = tx
		.fetch_optional(
			label,
			owned_portable_query(&sql).bind_validated(key.as_str()),
		)
		.await
		.map_err(ParanoidError::from_database_error)?;
	if let Some(row) = row {
		let format_version: i16 = row
			.try_get(0)
			.map_err(|e| decode_error(label, sql.as_str(), e))?;
		check_row_format_version(format_version)?;
	}
	Ok(())
}

fn decode_error(label: &'static str, sql: &str, error: sqlx::Error) -> ParanoidError {
	ParanoidError::database(DatabaseError::for_statement(label, sql, error))
}

/// A live lease claim carrying the private 32-byte capability token required to renew or release.
#[derive(Debug)]
pub struct PgLeaseClaim {
	key: LeaseKey,
	holder_id: HolderId,
	fencing_token: FencingToken,
	lease_token: Token,
	expires_at_unix_micros: i64,
	usable_until: Instant,
}

impl PgLeaseClaim {
	pub(crate) fn from_parts(
		key: LeaseKey,
		holder_id: HolderId,
		fencing_token: FencingToken,
		lease_token: Token,
		expires_at_unix_micros: i64,
		usable_until: Instant,
	) -> Self {
		Self {
			key,
			holder_id,
			fencing_token,
			lease_token,
			expires_at_unix_micros,
			usable_until,
		}
	}

	/// Returns the lease's key.
	pub fn key(&self) -> &LeaseKey {
		&self.key
	}

	/// Returns the claim's diagnostic holder label (grants no authority).
	pub fn holder_id(&self) -> &HolderId {
		&self.holder_id
	}

	/// Returns this claim's positive monotonic fencing token.
	pub fn fencing_token(&self) -> FencingToken {
		self.fencing_token
	}

	/// Returns the claim expiration timestamp as Unix microseconds on the database clock.
	pub fn expires_at_unix_micros(&self) -> i64 {
		self.expires_at_unix_micros
	}

	/// Returns the local renewal deadline estimated from the request start.
	/// Only a database check establishes current ownership. Clock skew, rollback,
	/// release, or a token rotation can invalidate this estimate.
	pub fn usable_until(&self) -> Instant {
		self.usable_until
	}

	pub(crate) fn token_bytes(&self) -> &[u8; LEASE_TOKEN_LEN] {
		self.lease_token.as_bytes()
	}

	pub(crate) fn to_holder(&self) -> PgLeaseHolder {
		PgLeaseHolder::from_parts(
			self.key.clone(),
			self.holder_id.clone(),
			self.fencing_token,
			self.expires_at_unix_micros,
		)
	}
}

impl OwnedClaim for PgLeaseClaim {
	fn usable_until(&self) -> Option<Instant> {
		Some(self.usable_until)
	}
}

/// Non-secret diagnostic snapshot of a lease's current live holder.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PgLeaseHolder {
	key: LeaseKey,
	holder_id: HolderId,
	fencing_token: FencingToken,
	expires_at_unix_micros: i64,
}

impl PgLeaseHolder {
	pub(crate) fn from_parts(
		key: LeaseKey,
		holder_id: HolderId,
		fencing_token: FencingToken,
		expires_at_unix_micros: i64,
	) -> Self {
		Self {
			key,
			holder_id,
			fencing_token,
			expires_at_unix_micros,
		}
	}

	/// Returns the lease's key.
	pub fn key(&self) -> &LeaseKey {
		&self.key
	}

	/// Returns the holder's diagnostic label.
	pub fn holder_id(&self) -> &HolderId {
		&self.holder_id
	}

	/// Returns the holder's positive fencing token.
	pub fn fencing_token(&self) -> FencingToken {
		self.fencing_token
	}

	/// Returns when the holder's claim expires in Unix microseconds on the database clock.
	pub fn expires_at_unix_micros(&self) -> i64 {
		self.expires_at_unix_micros
	}
}

impl ClaimContext<PgLeaseHolder> {
	/// Returns the diagnostic lease holder snapshot captured when this task started.
	pub fn holder(&self) -> &PgLeaseHolder {
		self.claim()
	}
}

/// [`ClaimBackend`] adapter backed by [`PgLease`] for `PgMutex`, `PgCron`, and Queue cleanup.
pub(crate) struct LeaseClaimBackend {
	lease: PgLease,
	acquire_pool: crate::db::Pool<crate::db::Write>,
	claim_duration: ClaimDuration,
	renewal_policy: ClaimRenewalPolicy,
}

impl LeaseClaimBackend {
	pub(crate) fn new(ctx: Arc<RuntimeContext>, key: LeaseKey, options: PgLeaseRunOptions) -> Self {
		let acquire_pool = ctx.app_pool.clone();
		Self {
			lease: PgLease::new(ctx, key),
			acquire_pool,
			claim_duration: options.claim_duration(),
			renewal_policy: options.renewal_policy(),
		}
	}

	pub(crate) fn new_on_background_pool(
		ctx: Arc<RuntimeContext>,
		key: LeaseKey,
		claim_duration: ClaimDuration,
		renewal_policy: ClaimRenewalPolicy,
	) -> Self {
		let acquire_pool = ctx.background_pool.clone();
		Self {
			lease: PgLease::new(ctx, key),
			acquire_pool,
			claim_duration,
			renewal_policy,
		}
	}
}

impl ClaimBackend for LeaseClaimBackend {
	type Claim = PgLeaseClaim;
	type BusyDetail = ();
	type RejectReason = std::convert::Infallible;
	type FinalizeInput = ();
	type FinalizeOutput = ();

	fn renewal_policy(&self, _claim: &Self::Claim) -> ClaimRenewalPolicy {
		self.renewal_policy
	}

	fn acquisition(&self) -> (&crate::db::Pool<Write>, &'static str) {
		(&self.acquire_pool, c::LEASE_ACQUIRE_LABEL)
	}

	async fn try_acquire(
		&self,
		tx: &mut Tx<'_, Write>,
	) -> Result<AcquireAttempt<Self::Claim, Self::BusyDetail, Self::RejectReason>, ParanoidError>
	{
		match self.lease.try_acquire(tx, self.claim_duration).await? {
			Some(claim) => Ok(AcquireAttempt::Acquired(claim)),
			None => Ok(AcquireAttempt::Busy {
				retry_after_hint: None,
				detail: (),
			}),
		}
	}

	async fn try_renew(&self, claim: &Self::Claim) -> Result<Option<Self::Claim>, ParanoidError> {
		self.lease
			.try_renew(&self.lease.ctx.background_pool, claim, self.claim_duration)
			.await
	}

	async fn release(&self, claim: &Self::Claim) -> Result<bool, ParanoidError> {
		self.lease
			.release(&self.lease.ctx.background_pool, claim)
			.await
	}

	async fn finalize_and_release(
		&self,
		claim: &Self::Claim,
		_input: (),
	) -> Result<Option<()>, ParanoidError> {
		let released = self.release(claim).await?;
		Ok(released.then_some(()))
	}
}
