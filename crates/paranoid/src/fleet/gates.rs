//! Shared storage primitives for Fleet gates (`PgSemaphore` and `PgThrottler`) backed by
//! `paranoid_gates` and `paranoid_gate_permits`, plus shared PostgreSQL token-bucket persistence
//! helpers on [`primitives_rs::rate_limit::token_bucket`].

use std::num::NonZeroU32;
use std::time::Duration;

use primitives_rs::rate_limit::token_bucket::{self, Admission, Snapshot, TakeInput, TokenBucket};

use crate::contract::constants as c;
use crate::db::audited_sql::PgClockMicrosSql;
use crate::db::{Tx, Write, owned_portable_query};
use crate::error::ParanoidError;
use crate::fleet::HolderId;
use crate::fleet::throttler::model::ResolvedThrottlerRateLimit;
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::PgLayout;

pub(crate) fn hash_gate_permit_token(token: &[u8; 32]) -> [u8; 32] {
	crate::capability::verifier(token, c::GATE_PERMIT_TOKEN_HASH_CONTEXT)
}

pub(crate) fn hash_gate_probe_token(token: &[u8; 32]) -> [u8; 32] {
	crate::capability::verifier(token, c::GATE_PROBE_TOKEN_HASH_CONTEXT)
}

/// Acquires one concurrency permit slot in `paranoid_gate_permits` for `(gate_kind, gate_key)`.
///
/// 1. First attempts to reuse an existing free or expired slot `< capacity` OR insert `next_index`
///    optimistically (`ON CONFLICT DO NOTHING`) in one statement without taking a parent lock.
/// 2. Only when a concurrent growth race hits `ON CONFLICT DO NOTHING` while `next_index < capacity`
///    does it serialize on the parent `paranoid_gates` row (`FOR UPDATE` in a separate statement
///    so PostgreSQL `READ COMMITTED` refreshes the snapshot) and re-run the acquire query.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn acquire_gate_permit_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	gate_kind: i16,
	gate_key: &str,
	capacity: i32,
	max_hold_micros: i64,
	holder_id: &HolderId,
	capability_token: &[u8; 32],
	parent_now_micros: Option<i64>,
	label: &'static str,
) -> Result<Option<i32>, ParanoidError> {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let token_hash = hash_gate_permit_token(capability_token);

	let sql = audited_sql!(
		"WITH db_clock AS MATERIALIZED (SELECT COALESCE($6::pg_catalog.int8, {clock}) AS now_micros), \
		 slot_stats AS MATERIALIZED ( \
			SELECT \
				pg_catalog.min(format_version) AS min_format_version, \
				pg_catalog.max(format_version) AS max_format_version, \
				COALESCE(pg_catalog.max(slot_index) OPERATOR(pg_catalog.+) 1::pg_catalog.int4, 0::pg_catalog.int4) AS next_index \
			FROM {permits_t} \
			WHERE gate_kind OPERATOR(pg_catalog.=) {gate_kind} \
			  AND gate_key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ), \
		 candidate AS ( \
			SELECT slot_index \
			FROM {permits_t}, db_clock \
			WHERE gate_kind OPERATOR(pg_catalog.=) {gate_kind} \
			  AND gate_key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			  AND slot_index OPERATOR(pg_catalog.<) $2 \
			  AND format_version OPERATOR(pg_catalog.>=) 1 \
			  AND format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND (expires_at IS NULL OR expires_at OPERATOR(pg_catalog.<=) db_clock.now_micros) \
			ORDER BY slot_index USING OPERATOR(pg_catalog.<) \
			LIMIT 1 \
			FOR UPDATE SKIP LOCKED \
		 ), \
		 reused AS ( \
			UPDATE {permits_t} AS s \
			SET \
				format_version = {format_version}, \
				holder_id = $3::pg_catalog.text COLLATE pg_catalog.\"C\", \
				token_hash = $4, \
				expires_at = (SELECT now_micros FROM db_clock) OPERATOR(pg_catalog.+) $5, \
				updated_at = (SELECT now_micros FROM db_clock) \
			FROM candidate \
			WHERE s.gate_kind OPERATOR(pg_catalog.=) {gate_kind} \
			  AND s.gate_key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			  AND s.slot_index OPERATOR(pg_catalog.=) candidate.slot_index \
			  AND NOT EXISTS ( \
				SELECT 1 FROM slot_stats \
				WHERE min_format_version OPERATOR(pg_catalog.<) 1 OR max_format_version OPERATOR(pg_catalog.>) {max_format_version} \
			  ) \
			RETURNING s.slot_index \
		 ), \
		 inserted AS ( \
			INSERT INTO {permits_t} ( \
				gate_kind, gate_key, slot_index, format_version, holder_id, token_hash, expires_at, updated_at \
			) \
			SELECT \
				{gate_kind}, \
				$1::pg_catalog.text COLLATE pg_catalog.\"C\", \
				slot_stats.next_index, \
				{format_version}, \
				$3::pg_catalog.text COLLATE pg_catalog.\"C\", \
				$4, \
				db_clock.now_micros OPERATOR(pg_catalog.+) $5, \
				db_clock.now_micros \
			FROM slot_stats, db_clock \
			WHERE slot_stats.next_index OPERATOR(pg_catalog.<) $2 \
			  AND NOT EXISTS (SELECT 1 FROM reused) \
			  AND NOT EXISTS ( \
				SELECT 1 FROM slot_stats \
				WHERE min_format_version OPERATOR(pg_catalog.<) 1 OR max_format_version OPERATOR(pg_catalog.>) {max_format_version} \
			  ) \
			ON CONFLICT (gate_kind, gate_key, slot_index) DO NOTHING \
			RETURNING slot_index \
		 ) \
		 SELECT \
			slot_stats.min_format_version, \
			slot_stats.max_format_version, \
			COALESCE((SELECT slot_index FROM reused), (SELECT slot_index FROM inserted)) AS slot_index, \
			slot_stats.next_index \
		 FROM slot_stats",
		permits_t = &layout.gate_permits,
		gate_kind = &gate_kind,
		clock = &PgClockMicrosSql,
		format_version = &format_version,
		max_format_version = &max_format_version,
	);
	let mut parent_locked = parent_now_micros.is_some();
	loop {
		let (min_format_version, max_format_version, claimed, next_index): (
			Option<i16>,
			Option<i16>,
			Option<i32>,
			i32,
		) = tx
			.fetch_one_as(
				label,
				owned_portable_query(&sql)
					.bind_validated(gate_key)
					.bind_validated(capacity)
					.bind_validated(holder_id.as_str())
					.bind_validated(token_hash.as_slice())
					.bind_validated(max_hold_micros)
					.bind_validated(parent_now_micros),
			)
			.await?;
		for found in [min_format_version, max_format_version]
			.into_iter()
			.flatten()
		{
			check_row_format_version(found)?;
		}
		if claimed.is_some() || next_index >= capacity {
			return Ok(claimed);
		}
		if !parent_locked {
			let lock_parent_sql = audited_sql!(
				"SELECT 1 FROM {gates_t} \
			 WHERE kind OPERATOR(pg_catalog.=) {gate_kind} \
			   AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			 FOR UPDATE",
				gates_t = &layout.gates,
				gate_kind = &gate_kind,
			);
			tx.exec(
				label,
				owned_portable_query(&lock_parent_sql).bind_validated(gate_key),
			)
			.await?;
			parent_locked = true;
		}
	}
}

/// Releases one concurrency permit slot in `paranoid_gate_permits`, matching `token_hash`.
///
/// When `require_unexpired` is `true` (`PgSemaphore`), release locks the slot `FOR UPDATE`, reads
/// the post-lock database clock, and returns `Ok(false)` if the slot already expired. When
/// `require_unexpired` is `false` (`PgThrottler`), release succeeds whenever `token_hash` still
/// matches even if the hold window already elapsed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn release_gate_permit_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	gate_kind: i16,
	gate_key: &str,
	slot_index: i32,
	capability_token: &[u8; 32],
	require_unexpired: bool,
	label: &'static str,
) -> Result<bool, ParanoidError> {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let token_hash = hash_gate_permit_token(capability_token);
	let sql = audited_sql!(
		"WITH existing AS MATERIALIZED ( \
			SELECT format_version \
			FROM {permits_t} \
			WHERE gate_kind OPERATOR(pg_catalog.=) {gate_kind} \
			  AND gate_key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			  AND slot_index OPERATOR(pg_catalog.=) $2 \
			FOR UPDATE \
		 ), \
		 db_clock AS MATERIALIZED (SELECT {clock} AS now_micros FROM existing), \
		 updated AS ( \
			UPDATE {permits_t} \
			SET \
				format_version = {format_version}, \
				holder_id = NULL, \
				token_hash = NULL, \
				expires_at = NULL, \
				updated_at = (SELECT now_micros FROM db_clock) \
			WHERE gate_kind OPERATOR(pg_catalog.=) {gate_kind} \
			  AND gate_key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			  AND slot_index OPERATOR(pg_catalog.=) $2 \
			  AND format_version OPERATOR(pg_catalog.>=) 1 \
			  AND format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND token_hash OPERATOR(pg_catalog.=) $3 \
			  AND (NOT $4::pg_catalog.bool OR expires_at OPERATOR(pg_catalog.>) (SELECT now_micros FROM db_clock)) \
			RETURNING 1 AS did_release \
		 ) \
		 SELECT \
			(SELECT format_version FROM existing) AS existing_format_version, \
			EXISTS (SELECT 1 FROM updated) AS released",
		permits_t = &layout.gate_permits,
		gate_kind = &gate_kind,
		clock = &PgClockMicrosSql,
		format_version = &format_version,
		max_format_version = &max_format_version,
	);
	let (existing_format_version, released): (Option<i16>, bool) = tx
		.fetch_one_as(
			label,
			owned_portable_query(&sql)
				.bind_validated(gate_key)
				.bind_validated(slot_index)
				.bind_validated(token_hash.as_slice())
				.bind_validated(require_unexpired),
		)
		.await?;
	if let Some(found) = existing_format_version {
		check_row_format_version(found)?;
	}
	Ok(released)
}

// ---------------------------------------------------------------------------
// Shared PostgreSQL `primitives_rs::rate_limit::token_bucket` persistence helpers
// ---------------------------------------------------------------------------

/// Maps a signed PostgreSQL Unix-microsecond timestamp into a non-negative `Duration` biased by
/// `-i64::MIN` so that every `i64` timestamp maps monotonically to a `Duration`.
pub(crate) fn pg_micros_to_biased_duration(micros: i64) -> Duration {
	Duration::from_micros((i128::from(micros) - i128::from(i64::MIN)) as u64)
}

/// Converts a biased `Duration` back into a signed PostgreSQL Unix-microsecond timestamp.
pub(crate) fn biased_duration_to_pg_micros(duration: Duration) -> Option<i64> {
	let unsigned: u64 = duration.as_micros().try_into().ok()?;
	let signed = i128::from(unsigned) + i128::from(i64::MIN);
	i64::try_from(signed).ok()
}

/// Decodes a 16-byte big-endian `u128` stored in PostgreSQL `BYTEA`.
pub(crate) fn decode_u128_be(bytes: &[u8]) -> Option<u128> {
	let raw: [u8; 16] = bytes.try_into().ok()?;
	Some(u128::from_be_bytes(raw))
}

/// Converts a validated [`ResolvedThrottlerRateLimit`] into a [`token_bucket::Config`] using the
/// persisted microsecond refill interval.
pub(crate) fn throttler_token_bucket_config(
	rate: ResolvedThrottlerRateLimit,
) -> token_bucket::Config {
	token_bucket::Config {
		capacity: NonZeroU32::new(rate.capacity())
			.expect("validated throttler rate capacity is positive"),
		refill_tokens: NonZeroU32::new(rate.tokens_per_interval())
			.expect("validated throttler tokens_per_interval is positive"),
		refill_period: Duration::from_micros(rate.interval_micros() as u64),
	}
}

/// Returns the full-bucket credit units (`capacity * interval_nanos`) encoded as 16 big-endian bytes.
pub(crate) fn full_throttler_credit_units_be(rate: ResolvedThrottlerRateLimit) -> [u8; 16] {
	let config = throttler_token_bucket_config(rate);
	let bucket = TokenBucket::new(config, Duration::ZERO)
		.expect("validated throttler rate fits within TokenBucket bounds");
	bucket.snapshot().credit_units.to_be_bytes()
}

/// Returns the duration required for an empty throttler token bucket to refill to full capacity.
pub(crate) fn throttler_full_refill_duration(rate: ResolvedThrottlerRateLimit) -> Duration {
	let config = throttler_token_bucket_config(rate);
	let bucket = TokenBucket::from_snapshot(
		config,
		Snapshot {
			credit_units: 0,
			last_time: Duration::ZERO,
		},
	)
	.expect("validated throttler rate fits within TokenBucket bounds");
	bucket.time_until_full()
}

/// Refills a persisted throttler token bucket to `now_micros` and returns the updated
/// `(credit_units, refilled_at_micros)`.
pub(crate) fn refill_throttler_token_bucket(
	rate: ResolvedThrottlerRateLimit,
	credit_units: u128,
	refilled_at_micros: i64,
	now_micros: i64,
) -> Option<(u128, i64)> {
	let config = throttler_token_bucket_config(rate);
	let mut bucket = TokenBucket::from_snapshot(
		config,
		Snapshot {
			credit_units,
			last_time: pg_micros_to_biased_duration(refilled_at_micros),
		},
	)
	.ok()?;
	bucket.refill(pg_micros_to_biased_duration(now_micros));
	let bucket_snapshot = bucket.snapshot();
	let next_refilled_at = biased_duration_to_pg_micros(bucket_snapshot.last_time)?;
	Some((bucket_snapshot.credit_units, next_refilled_at))
}

/// Converts a legacy v1 throttler `(tokens_whole, tokens_frac_num)` balance (with denominator
/// `interval_micros`) into exact `token_bucket::Snapshot::credit_units` (with denominator
/// `interval_micros * 1_000` nanoseconds).
pub(crate) fn v1_throttler_tokens_to_credit_units(
	interval_micros: i64,
	whole: i64,
	fraction_numerator: i64,
) -> Option<u128> {
	if interval_micros <= 0
		|| whole < 0
		|| fraction_numerator < 0
		|| fraction_numerator >= interval_micros
	{
		return None;
	}
	let period_nanos = u128::from(interval_micros as u64) * 1_000;
	let whole_units = u128::from(whole as u64).checked_mul(period_nanos)?;
	let fractional_units = u128::from(fraction_numerator as u64) * 1_000;
	whole_units.checked_add(fractional_units)
}

/// Converts `token_bucket::Snapshot::credit_units` back into legacy v1 `(tokens_whole, tokens_frac_num)`
/// for `V1Coexisting` writes.
pub(crate) fn credit_units_to_v1_throttler_tokens(
	interval_micros: i64,
	credit_units: u128,
) -> Option<(i64, i64)> {
	if interval_micros <= 0 {
		return None;
	}
	let period_nanos = u128::from(interval_micros as u64) * 1_000;
	let whole = i64::try_from(credit_units / period_nanos).ok()?;
	let fraction_numerator = i64::try_from((credit_units % period_nanos) / 1_000).ok()?;
	Some((whole, fraction_numerator))
}

/// Refills a persisted throttler token bucket to `now_micros` and returns `(available_tokens_f64, available_whole_tokens)`.
pub(crate) fn throttler_available_tokens(
	rate: ResolvedThrottlerRateLimit,
	credit_units: u128,
	refilled_at_micros: i64,
	now_micros: i64,
) -> Option<(f64, u64)> {
	let config = throttler_token_bucket_config(rate);
	let mut bucket = TokenBucket::from_snapshot(
		config,
		Snapshot {
			credit_units,
			last_time: pg_micros_to_biased_duration(refilled_at_micros),
		},
	)
	.ok()?;
	bucket.refill(pg_micros_to_biased_duration(now_micros));
	let snapshot = bucket.snapshot();
	let period_nanos = config.refill_period.as_nanos();
	let whole = (snapshot.credit_units / period_nanos) as u64;
	let remainder = snapshot.credit_units % period_nanos;
	let fractional = (whole as f64) + (remainder as f64) / (period_nanos as f64);
	Some((fractional, whole))
}

/// Result of charging a throttler token bucket through [`primitives_rs::rate_limit::token_bucket`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ThrottlerRateCharge {
	/// Charge succeeded; persist the updated `(credit_units, refilled_at_micros)`.
	Allowed {
		credit_units: u128,
		refilled_at_micros: i64,
	},
	/// Charge denied; caller should wait at least `retry_after` before retrying.
	Denied { retry_after: Duration },
}

/// Refills and attempts to charge `cost` tokens from a persisted throttler bucket at `now_micros`.
///
/// Accounts for backwards database clock jumps by adding the clock deficit to `retry_after`,
/// rounds `retry_after` up to whole microseconds so waiting on PostgreSQL's microsecond clock
/// succeeds. Round the bounded refill delay before adding any clock deficit, which can
/// itself span all of `u64` microseconds.
pub(crate) fn charge_throttler_token_bucket(
	rate: ResolvedThrottlerRateLimit,
	credit_units: u128,
	refilled_at_micros: i64,
	now_micros: i64,
	cost: NonZeroU32,
) -> Option<ThrottlerRateCharge> {
	let config = throttler_token_bucket_config(rate);
	let last_time = pg_micros_to_biased_duration(refilled_at_micros);
	let mut bucket = TokenBucket::from_snapshot(
		config,
		Snapshot {
			credit_units,
			last_time,
		},
	)
	.ok()?;
	let now_duration = pg_micros_to_biased_duration(now_micros);
	let clock_delay = last_time.saturating_sub(now_duration);
	match bucket.try_take(TakeInput {
		tokens: cost,
		now: now_duration,
	}) {
		Admission::Allowed => {
			let bucket_snapshot = bucket.snapshot();
			let next_refilled_at = biased_duration_to_pg_micros(bucket_snapshot.last_time)?;
			Some(ThrottlerRateCharge::Allowed {
				credit_units: bucket_snapshot.credit_units,
				refilled_at_micros: next_refilled_at,
			})
		}
		Admission::RetryAfter(delay) => {
			let micros = primitives_rs::time::duration_to_ceil_micros_u64(delay).ok()?;
			let retry_after = clock_delay.checked_add(Duration::from_micros(micros))?;
			Some(ThrottlerRateCharge::Denied { retry_after })
		}
		Admission::ExceedsCapacity => None,
	}
}
