//! Policy activation, per-key activity, and capability-authorized permit operations.

pub(super) mod activity;
pub(crate) mod cleanup;
pub(crate) mod policy;
pub(crate) mod settlements;

use std::num::NonZeroU32;
use std::time::Duration;

use primitives_rs::rate_limit::token_bucket::{Admission, Snapshot, TakeInput, TokenBucket};

use crate::contract::constants as c;
use crate::db::audited_sql::PgClockMicrosSql;
use crate::db::{Tx, Write, owned_portable_query};
use crate::error::ParanoidError;
use crate::fleet::HolderId;
use crate::fleet::rate::ResolvedRateLimit;
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::PgLayout;

pub(crate) fn hash_gate_permit_token(token: &[u8; 32]) -> [u8; 32] {
	crate::capability::verifier(token, c::GATE_PERMIT_TOKEN_HASH_CONTEXT)
}

pub(crate) fn hash_gate_probe_token(token: &[u8; 32]) -> [u8; 32] {
	crate::capability::verifier(token, c::GATE_PROBE_TOKEN_HASH_CONTEXT)
}

/// The caller locks the gate before this statement. Count all live permits,
/// including those above a reduced capacity. The first difference between
/// the sorted slot numbers and their zero-based positions identifies a gap.
/// Expiry and release can remove any slot without changing other holders.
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
	admitted_at_micros: i64,
	label: &'static str,
) -> Result<Option<i32>, ParanoidError> {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let token_hash = hash_gate_permit_token(capability_token);

	let sql = audited_sql!(
		"WITH db_clock AS MATERIALIZED (SELECT $6::pg_catalog.int8 AS now_micros), \
		 slots AS MATERIALIZED ( \
			SELECT format_version, slot_index, expires_at \
			FROM {permits_t} WHERE gate_kind OPERATOR(pg_catalog.=) {gate_kind} \
			 AND gate_key OPERATOR(pg_catalog.=) $1 \
		 ), versions AS ( \
			SELECT pg_catalog.min(format_version) AS oldest, pg_catalog.max(format_version) AS newest FROM slots \
		 ), live AS ( \
			SELECT slot_index, pg_catalog.row_number() OVER (ORDER BY slot_index) OPERATOR(pg_catalog.-) 1 AS position \
			FROM slots, db_clock WHERE expires_at OPERATOR(pg_catalog.>) now_micros \
		 ), available AS ( \
			SELECT COALESCE(pg_catalog.min(position) FILTER (WHERE slot_index OPERATOR(pg_catalog.>) position), \
			 pg_catalog.count(*))::pg_catalog.int4 AS free_slot FROM live \
			HAVING pg_catalog.count(*) OPERATOR(pg_catalog.<) $2 \
		 ), granted AS ( \
			INSERT INTO {permits_t} AS target (gate_kind, gate_key, slot_index, format_version, holder_id, token_hash, expires_at, updated_at) \
			SELECT {gate_kind}, $1, available.free_slot, {format_version}, $3, $4, \
			 db_clock.now_micros OPERATOR(pg_catalog.+) $5, db_clock.now_micros \
			FROM available, db_clock, versions \
			WHERE versions.oldest IS NULL OR (versions.oldest OPERATOR(pg_catalog.>=) 1 AND versions.newest OPERATOR(pg_catalog.<=) {max_format_version}) \
			ON CONFLICT (gate_kind, gate_key, slot_index) DO UPDATE SET \
				format_version = EXCLUDED.format_version, holder_id = EXCLUDED.holder_id, token_hash = EXCLUDED.token_hash, \
				expires_at = EXCLUDED.expires_at, updated_at = EXCLUDED.updated_at \
			WHERE target.expires_at OPERATOR(pg_catalog.<=) EXCLUDED.updated_at \
			  AND target.format_version OPERATOR(pg_catalog.>=) 1 AND target.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			RETURNING slot_index \
		 ) SELECT oldest, newest, (SELECT slot_index FROM granted) FROM versions",
		permits_t = &layout.gate_permits,
		gate_kind = &gate_kind,
		format_version = &format_version,
		max_format_version = &max_format_version,
	);
	let (oldest, newest, claimed): (Option<i16>, Option<i16>, Option<i32>) = tx
		.fetch_one_as(
			label,
			owned_portable_query(&sql)
				.bind_validated(gate_key.as_bytes())
				.bind_validated(capacity)
				.bind_validated(holder_id.as_str())
				.bind_validated(token_hash.as_slice())
				.bind_validated(max_hold_micros)
				.bind_validated(admitted_at_micros),
		)
		.await?;
	for found in [oldest, newest].into_iter().flatten() {
		check_row_format_version(found)?;
	}
	Ok(claimed)
}

/// Match the capability and check the deadline against the post-lock clock.
pub(crate) async fn release_gate_permit_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	gate_kind: i16,
	gate_key: &str,
	slot_index: i32,
	capability_token: &[u8; 32],
	label: &'static str,
) -> Result<bool, ParanoidError> {
	let query = release_permit_query(layout, gate_kind, gate_key, slot_index, capability_token);
	let row = crate::installation::context::RuntimeContext::write_admitted_point(tx, label, query)
		.await?;
	decode_permit_release(row)
}

pub(super) fn release_permit_query(
	layout: &PgLayout,
	gate_kind: i16,
	gate_key: &str,
	slot_index: i32,
	capability_token: &[u8; 32],
) -> crate::db::PortableQuery {
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let token_hash = hash_gate_permit_token(capability_token);
	let sql = audited_sql!(
		"existing AS MATERIALIZED ( \
			SELECT format_version \
			FROM {permits_t} \
			WHERE gate_kind OPERATOR(pg_catalog.=) {gate_kind} \
			  AND gate_key OPERATOR(pg_catalog.=) $1 \
			  AND slot_index OPERATOR(pg_catalog.=) $2 \
			  AND EXISTS (SELECT 1 FROM eligible) FOR UPDATE \
		 ), \
		 db_clock AS MATERIALIZED (SELECT {clock} AS now_micros FROM existing), \
		 removed AS ( \
			DELETE FROM {permits_t} \
			WHERE gate_kind OPERATOR(pg_catalog.=) {gate_kind} \
			  AND gate_key OPERATOR(pg_catalog.=) $1 \
			  AND slot_index OPERATOR(pg_catalog.=) $2 \
			  AND format_version OPERATOR(pg_catalog.>=) 1 \
			  AND format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND token_hash OPERATOR(pg_catalog.=) $3 \
			  AND expires_at OPERATOR(pg_catalog.>) (SELECT now_micros FROM db_clock) \
			RETURNING 1 AS did_release \
		 ) \
		 SELECT \
			(SELECT format_version FROM existing) AS existing_format_version, \
			EXISTS (SELECT 1 FROM removed) AS released, admission.* FROM admission",
		permits_t = &layout.gate_permits,
		gate_kind = &gate_kind,
		clock = &PgClockMicrosSql,
		max_format_version = &max_format_version,
	);
	owned_portable_query(&sql)
		.bind_validated(gate_key.as_bytes())
		.bind_validated(slot_index)
		.bind_validated(token_hash.as_slice())
}

pub(super) fn decode_permit_release(
	(existing_format_version, released): (Option<i16>, bool),
) -> Result<bool, ParanoidError> {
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

/// Returns the duration required for an empty throttler token bucket to refill to full capacity.
pub(crate) fn throttler_full_refill_duration(rate: ResolvedRateLimit) -> Duration {
	let config = rate.0;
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
	rate: ResolvedRateLimit,
	credit_units: u128,
	refilled_at_micros: i64,
	now_micros: i64,
) -> Option<(u128, i64)> {
	let config = rate.0;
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
	rate: ResolvedRateLimit,
	credit_units: u128,
	refilled_at_micros: i64,
	now_micros: i64,
) -> Option<(f64, u64)> {
	let config = rate.0;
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

/// Result of charging a token bucket through [`primitives_rs::rate_limit::token_bucket`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RateCharge {
	/// Charge succeeded; persist the updated `(credit_units, refilled_at_micros)`.
	Allowed {
		credit_units: u128,
		refilled_at_micros: i64,
	},
	/// Charge denied; caller should wait at least `retry_after` before retrying.
	Denied { retry_after: Duration },
}

/// Refills and attempts to charge `cost` tokens from a persisted bucket at `now_micros`.
///
/// Accounts for backwards database clock jumps by adding the clock deficit to `retry_after`,
/// rounds `retry_after` up to whole microseconds so waiting on PostgreSQL's microsecond clock
/// succeeds. Round the bounded refill delay before adding any clock deficit, which can
/// itself span all of `u64` microseconds.
pub(crate) fn charge_token_bucket(
	rate: ResolvedRateLimit,
	credit_units: u128,
	refilled_at_micros: i64,
	now_micros: i64,
	cost: NonZeroU32,
) -> Option<RateCharge> {
	let config = rate.0;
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
			Some(RateCharge::Allowed {
				credit_units: bucket_snapshot.credit_units,
				refilled_at_micros: next_refilled_at,
			})
		}
		Admission::RetryAfter(delay) => {
			let micros = primitives_rs::time::duration_to_ceil_micros_u64(delay).ok()?;
			let retry_after = clock_delay.checked_add(Duration::from_micros(micros))?;
			Some(RateCharge::Denied { retry_after })
		}
		Admission::ExceedsCapacity => None,
	}
}
