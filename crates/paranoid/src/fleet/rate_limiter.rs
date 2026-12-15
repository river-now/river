//! Expiring per-key token buckets with a persistent configuration per group backed directly by
//! `paranoid_rate_limit_groups` and `paranoid_rate_limit_buckets`.
//!
//! - Uses exact `u128` token-bucket arithmetic from `primitives_rs::rate_limit::token_bucket`.
//! - Steady-state denials lock the bucket without updating its balance.
//! - Supports both pool-owned transactions (`&Pool<Write>`) and caller-owned transactions
//!   (`&mut Tx<'_, Write>`).
//! - Provides bounded set-based expired-bucket cleanup via [`PgRateLimiter::cleanup_expired`].

use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::time::Duration;

use primitives_rs::rate_limit::token_bucket;
use primitives_rs::time::duration_from_nanos_u128;
use sqlx::Row;
use sqlx::postgres::PgRow;

mod combined;
pub use combined::PgRateLimitCharge;

use crate::contract::constants as c;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::bytea::Bytea;
use crate::db::{Database, Tx, Write, owned_portable_query};
use crate::error::ParanoidError;
use crate::fleet::RateLimit;
use crate::fleet::gates::{
	biased_duration_to_pg_micros as gates_biased_duration_to_pg_micros,
	decode_u128_be as gates_decode_u128_be, pg_micros_to_biased_duration,
};
use crate::installation::context::RuntimeContext;
use crate::installation::expiry::{ExpiryScope, expire_scoped};
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::PgLayout;
use crate::kv::{MIN_TTL, Ttl};

/// Maximum UTF-8 byte length of [`PgRateLimiterConfig::group`].
pub const MAX_RATE_LIMIT_GROUP_NAME_LEN: usize = 128;
/// Maximum size of an identity supplied to a rate limiter, in bytes.
pub const MAX_RATE_LIMIT_KEY_LEN: usize = 2048;

/// Configuration for opening a [`PgRateLimiter`] group.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PgRateLimiterConfig {
	/// A nonempty stable group name of up to [`MAX_RATE_LIMIT_GROUP_NAME_LEN`] UTF-8 bytes without NUL. Different groups
	/// have independent budgets.
	pub group: String,
	/// The positive configuration generation (at most `i64::MAX`). A higher generation atomically
	/// replaces the stored rate; handles from an older generation reject further charges; equal
	/// generations require equal rates.
	pub generation: NonZeroU64,
	/// The capacity and refill rate that every instance must use for this group.
	pub rate: RateLimit,
}

/// An atomic token charge for one key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PgRateLimitInput<'a> {
	/// The identity to limit. The maximum length is [`MAX_RATE_LIMIT_KEY_LEN`] bytes. An empty identity is allowed.
	pub key: &'a [u8],
	/// The number of tokens to consume, which must not exceed the configured capacity.
	pub cost: NonZeroU32,
}

/// A rate-limit result, calculated using the database clock while the bucket is locked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use = "check admission before doing rate-limited work"]
pub enum PgRateLimitResult {
	/// Every requested bucket consumed its requested credit.
	Allowed,
	/// No bucket spent credit. The longest required wait assumes no other consumption,
	/// configuration changes or database clock adjustments.
	RetryAfter(Duration),
}

/// Independent per-key rate budgets with bounded idle retention.
///
/// Rows in `paranoid_rate_limit_groups` retain each group's active and historical configuration
/// generations. Individual rows in `paranoid_rate_limit_buckets` reference their generation and
/// expire once full credit and [`MIN_TTL`] are both reached. [`PgRateLimiter::cleanup_expired`] reclaims expired
/// bucket rows in bounded batches.
#[derive(Clone)]
pub struct PgRateLimiter {
	ctx: Arc<RuntimeContext>,
	group: String,
	generation: NonZeroU64,
	generation_i64: i64,
	config: token_bucket::Config,
}

impl PgRateLimiter {
	/// Opens a group and atomically creates, validates, or upgrades its persistent configuration
	/// in `paranoid_rate_limit_groups`.
	pub(crate) async fn open(
		ctx: Arc<RuntimeContext>,
		database: impl Database<Write>,
		config: PgRateLimiterConfig,
	) -> Result<Self, ParanoidError> {
		let _work = ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;

		let validated = validate_open_config(&config)?;
		let layout = &ctx.layout;
		let group = &config.group;

		ctx.write(database, c::RATE_LIMITER_OPEN_GROUP_LABEL, async |tx| {
			open_group_v2(
				tx,
				layout,
				group,
				validated.generation_i64,
				validated.token_bucket_config,
			)
			.await
		})
		.await?;

		Ok(Self {
			ctx,
			group: config.group,
			generation: config.generation,
			generation_i64: validated.generation_i64,
			config: validated.token_bucket_config,
		})
	}

	/// Returns the rate-limiter group name.
	pub fn group(&self) -> &str {
		&self.group
	}

	/// Returns the handle's configuration generation.
	pub fn generation(&self) -> NonZeroU64 {
		self.generation
	}

	fn bucket_key(&self, input: PgRateLimitInput<'_>) -> Result<[u8; 32], ParanoidError> {
		if input.key.len() > MAX_RATE_LIMIT_KEY_LEN {
			return Err(ParanoidError::invalid_input(
				"key",
				format!("rate limit key exceeds {MAX_RATE_LIMIT_KEY_LEN} bytes"),
			));
		}
		if input.cost > self.config.capacity {
			return Err(excessive_cost());
		}
		Ok(derive_bucket_key(input.key))
	}

	/// Charges one key under a row lock. Use [`Self::try_acquire_all`] when all
	/// requested charges must succeed together.
	///
	/// A steady-state denial takes one database round trip after admission.
	/// Caller-owned transactions also use a savepoint so that a failed charge
	/// cannot leave a newly reserved bucket behind.
	/// PostgreSQL can write to the WAL when it locks a row. If the bucket uses
	/// an older configuration generation, its first charge under the newer
	/// generation converts remaining credit monotonically (clamped to the new capacity, never
	/// creating credit) and writes the converted bucket row even if that charge is denied. Stale
	/// handles from an older generation fail with
	/// [`ParanoidErrorKind::ConfigMismatch`](crate::ParanoidErrorKind::ConfigMismatch). Backwards
	/// database-clock adjustments neither create credit nor shorten retention.
	pub async fn try_acquire(
		&self,
		database: impl Database<Write>,
		input: PgRateLimitInput<'_>,
	) -> Result<PgRateLimitResult, ParanoidError> {
		Self::try_acquire_all(database, &[self.charge(input.key, input.cost)]).await
	}

	/// Examines up to the requested number of expired rows and skips locked
	/// rows. A zero count can mean that all examined rows were locked.
	pub async fn cleanup_expired(
		&self,
		database: impl Database<Write>,
		limit: NonZeroU32,
	) -> Result<u64, ParanoidError> {
		let ctx = &self.ctx;
		let _work = ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let label = c::RATE_LIMITER_CLEANUP_EXPIRED_LABEL;
		ctx.write(database, label, async |tx| {
			Ok(u64::from(
				expire_scoped(tx, ctx, ExpiryScope::Buckets(&self.group), limit, label)
					.await?
					.deleted,
			))
		})
		.await
	}
}

impl fmt::Debug for PgRateLimiter {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgRateLimiter")
			.field("group", &self.group)
			.field("generation", &self.generation)
			.finish_non_exhaustive()
	}
}

#[derive(Debug)]
struct ValidatedOpenConfig {
	generation_i64: i64,
	token_bucket_config: token_bucket::Config,
}

fn excessive_cost() -> ParanoidError {
	ParanoidError::invalid_input("cost", "token cost exceeds bucket capacity")
}

fn rate_limit_config_mismatch() -> ParanoidError {
	ParanoidError::config_mismatch("keyed rate-limit group configuration does not match")
}

fn invalid_rate_limit_record() -> ParanoidError {
	ParanoidError::invalid_state("invalid or missing keyed rate-limit record")
}

fn validate_open_config(
	config: &PgRateLimiterConfig,
) -> Result<ValidatedOpenConfig, ParanoidError> {
	if config.group.is_empty()
		|| config.group.len() > MAX_RATE_LIMIT_GROUP_NAME_LEN
		|| config.group.contains('\0')
	{
		return Err(ParanoidError::invalid_input(
			"group",
			format!(
				"rate limit group must contain 1 to {MAX_RATE_LIMIT_GROUP_NAME_LEN} UTF-8 bytes without NUL"
			),
		));
	}
	let generation_i64 = i64::try_from(config.generation.get()).map_err(|_| {
		ParanoidError::invalid_input("generation", "rate limit generation exceeds i64::MAX")
	})?;
	let (token_bucket_config, refill) = config.rate.bucket()?;
	Ttl::expires_after(refill.max(MIN_TTL)).map_err(|_| {
		ParanoidError::invalid_input(
			"rate.interval",
			"full refill time exceeds the supported bucket lifetime",
		)
	})?;

	Ok(ValidatedOpenConfig {
		generation_i64,
		token_bucket_config,
	})
}

async fn open_group_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	group: &str,
	generation: i64,
	token_bucket_config: token_bucket::Config,
) -> Result<(), ParanoidError> {
	let format_version = write_format_version();
	let capacity = token_bucket_config.capacity.get() as i32;
	let tokens_per_interval = token_bucket_config.refill_tokens.get() as i32;
	let interval_nanos = token_bucket_config.refill_period.as_nanos().to_be_bytes();

	loop {
		let select_sql = audited_sql!(
			"SELECT format_version, generation, capacity, tokens_per_interval, interval_nanos \
			 FROM {table} \
			 WHERE group_name COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			 ORDER BY generation USING OPERATOR(pg_catalog.>) \
			 LIMIT 1 \
			 FOR UPDATE",
			table = &layout.rate_limit_groups,
		);
		if let Some((
			stored_format_version,
			stored_gen,
			stored_cap,
			stored_tpi,
			Bytea(stored_interval),
		)) = tx
			.fetch_optional_as::<(i16, i64, i32, i32, Bytea)>(
				c::RATE_LIMITER_OPEN_GROUP_LABEL,
				owned_portable_query(select_sql).bind_validated(group),
			)
			.await?
		{
			check_row_format_version(stored_format_version)?;
			let stored_interval = decode_u128_be(&stored_interval)?;

			if stored_gen > generation {
				return Err(rate_limit_config_mismatch());
			}
			if stored_gen == generation {
				if stored_cap != capacity
					|| stored_tpi != tokens_per_interval
					|| stored_interval != token_bucket_config.refill_period.as_nanos()
				{
					return Err(rate_limit_config_mismatch());
				}
				return Ok(());
			}
		}

		// Preserve earlier configurations for credit conversion. Recheck the
		// latest generation after any lock wait, including concurrent first opens.
		let insert_sql = audited_sql!(
			"INSERT INTO {table} ( \
				group_name, generation, format_version, capacity, \
				tokens_per_interval, interval_nanos, updated_at \
			 ) \
			 SELECT \
				$1::pg_catalog.text COLLATE pg_catalog.\"C\", $2, {format_version}, $3, $4, $5, {clock} \
			 WHERE NOT EXISTS ( \
				SELECT 1 FROM {table} \
				WHERE group_name COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
				  AND generation OPERATOR(pg_catalog.>=) $2 \
			 ) \
			 ON CONFLICT (group_name, generation) DO NOTHING",
			table = &layout.rate_limit_groups,
			clock = &PgStatementMicrosSql,
			format_version = &format_version,
		);
		let result = tx
			.exec(
				c::RATE_LIMITER_OPEN_GROUP_LABEL,
				owned_portable_query(insert_sql)
					.bind_validated(group)
					.bind_validated(generation)
					.bind_validated(capacity)
					.bind_validated(tokens_per_interval)
					.bind_validated(interval_nanos.as_slice()),
			)
			.await?;
		if result.rows_affected() == 1 {
			return Ok(());
		}
	}
}

// Both paths select the current group, database time, locked bucket and source generation.
struct BucketRow {
	group_format: i16,
	generation: i64,
	capacity: i32,
	refill: i32,
	interval: Bytea,
	now_micros: i64,
	stored: StoredBucket,
}

struct StoredBucket {
	format: i16,
	generation: i64,
	credit: Bytea,
	last: i64,
	expiry: i64,
	source: Option<SourceRate>,
}

struct SourceRate {
	format: i16,
	capacity: i32,
	refill: i32,
	interval: Bytea,
}

impl sqlx::FromRow<'_, PgRow> for BucketRow {
	fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
		let source = if let Some(format) = row.try_get(11)? {
			Some(SourceRate {
				format,
				capacity: row.try_get(12)?,
				refill: row.try_get(13)?,
				interval: row.try_get(14)?,
			})
		} else {
			None
		};
		let stored = StoredBucket {
			format: row.try_get(6)?,
			generation: row.try_get(7)?,
			credit: row.try_get(8)?,
			last: row.try_get(9)?,
			expiry: row.try_get(10)?,
			source,
		};
		Ok(Self {
			group_format: row.try_get(0)?,
			generation: row.try_get(1)?,
			capacity: row.try_get(2)?,
			refill: row.try_get(3)?,
			interval: row.try_get(4)?,
			now_micros: row.try_get(5)?,
			stored,
		})
	}
}

struct BucketWrite {
	credit_units: [u8; 16],
	refilled_at: i64,
	expires_at: i64,
}

impl BucketWrite {
	fn from_bucket(
		bucket: &token_bucket::TokenBucket,
		now_micros: i64,
	) -> Result<Self, ParanoidError> {
		let snapshot = bucket.snapshot();
		let refilled_at = biased_duration_to_pg_micros(snapshot.last_time)?;
		let full_ttl = Ttl::expires_after(bucket.time_until_full().max(MIN_TTL))
			.map_err(|_| invalid_rate_limit_record())?;
		let full_ttl_micros = full_ttl
			.positive_micros()
			.ok_or_else(invalid_rate_limit_record)?;
		let min_ttl_micros = Ttl::expires_after(MIN_TTL)
			.map_err(|_| invalid_rate_limit_record())?
			.positive_micros()
			.ok_or_else(invalid_rate_limit_record)?;
		let full_expiry = refilled_at
			.checked_add(full_ttl_micros)
			.ok_or_else(invalid_rate_limit_record)?;
		let min_expiry = now_micros
			.checked_add(min_ttl_micros)
			.ok_or_else(invalid_rate_limit_record)?;
		Ok(Self {
			credit_units: snapshot.credit_units.to_be_bytes(),
			refilled_at,
			expires_at: full_expiry.max(min_expiry),
		})
	}
}

enum Admission {
	Allowed(BucketWrite),
	RetryAfter(Duration),
}

struct Decision {
	admission: Admission,
	// Conversion persists even when a different bucket denies the request.
	conversion: Option<BucketWrite>,
}

fn decide(
	row: BucketRow,
	limiter: &PgRateLimiter,
	cost: NonZeroU32,
) -> Result<Decision, ParanoidError> {
	let generation = limiter.generation_i64;
	let config = limiter.config;
	check_row_format_version(row.group_format)?;
	if row.generation != generation
		|| decode_stored_rate_config(row.capacity, row.refill, &row.interval.0)? != config
	{
		return Err(rate_limit_config_mismatch());
	}
	let now_micros = row.now_micros;
	let now = pg_micros_to_biased_duration(now_micros);
	let fresh =
		|| token_bucket::TokenBucket::new(config, now).map_err(|_| invalid_rate_limit_record());
	let stored = row.stored;
	check_row_format_version(stored.format)?;
	if stored.generation > generation {
		return Err(rate_limit_config_mismatch());
	}
	if let Some(source) = &stored.source {
		check_row_format_version(source.format)?;
	}
	let mut bucket = if stored.expiry <= now_micros && stored.last <= now_micros {
		fresh()?
	} else {
		let snapshot = token_bucket::Snapshot {
			credit_units: decode_u128_be(&stored.credit.0)?,
			last_time: pg_micros_to_biased_duration(stored.last),
		};
		if stored.generation == generation {
			token_bucket::TokenBucket::from_snapshot(config, snapshot)
				.map_err(|_| invalid_rate_limit_record())?
		} else {
			let source = stored.source.ok_or_else(invalid_rate_limit_record)?;
			let old =
				decode_stored_rate_config(source.capacity, source.refill, &source.interval.0)?;
			convert_bucket_to_config(old, snapshot, config, now)?
		}
	};
	let conversion = if stored.generation != generation {
		bucket.refill(now);
		Some(BucketWrite::from_bucket(&bucket, now_micros)?)
	} else {
		None
	};
	let admission = match bucket.try_take(token_bucket::TakeInput { tokens: cost, now }) {
		token_bucket::Admission::Allowed => {
			Admission::Allowed(BucketWrite::from_bucket(&bucket, now_micros)?)
		}
		token_bucket::Admission::RetryAfter(delay) => {
			let rounded = Duration::from_micros(
				primitives_rs::time::duration_to_ceil_micros_u64(delay)
					.map_err(|_| invalid_rate_limit_record())?,
			);
			let clock_delay = bucket.snapshot().last_time.saturating_sub(now);
			Admission::RetryAfter(
				clock_delay
					.checked_add(rounded)
					.ok_or_else(invalid_rate_limit_record)?,
			)
		}
		token_bucket::Admission::ExceedsCapacity => return Err(excessive_cost()),
	};
	Ok(Decision {
		admission,
		conversion,
	})
}

fn derive_bucket_key(key: &[u8]) -> [u8; 32] {
	blake3::derive_key(c::RATE_LIMITER_KEY_HASH_CONTEXT, key)
}

fn biased_duration_to_pg_micros(duration: Duration) -> Result<i64, ParanoidError> {
	gates_biased_duration_to_pg_micros(duration).ok_or_else(invalid_rate_limit_record)
}

fn decode_u128_be(bytes: &[u8]) -> Result<u128, ParanoidError> {
	gates_decode_u128_be(bytes).ok_or_else(invalid_rate_limit_record)
}

fn decode_stored_rate_config(
	capacity: i32,
	tokens_per_interval: i32,
	interval_nanos_bytes: &[u8],
) -> Result<token_bucket::Config, ParanoidError> {
	let capacity = u32::try_from(capacity)
		.ok()
		.and_then(NonZeroU32::new)
		.ok_or_else(invalid_rate_limit_record)?;
	let refill_tokens = u32::try_from(tokens_per_interval)
		.ok()
		.and_then(NonZeroU32::new)
		.ok_or_else(invalid_rate_limit_record)?;
	let interval_nanos = decode_u128_be(interval_nanos_bytes)?;
	let refill_period =
		duration_from_nanos_u128(interval_nanos).map_err(|_| invalid_rate_limit_record())?;
	if refill_period.is_zero() {
		return Err(invalid_rate_limit_record());
	}
	Ok(token_bucket::Config {
		capacity,
		refill_tokens,
		refill_period,
	})
}

/// Converts a live bucket from an older configuration generation into `new_config`.
///
/// Advances refill under `old_config` up to `now` (never moving time backwards), then rescales
/// remaining credit monotonically with floor rounding and clamps to `new_config.capacity`. This
/// never creates credit on a generation upgrade.
fn convert_bucket_to_config(
	old_config: token_bucket::Config,
	old_snapshot: token_bucket::Snapshot,
	new_config: token_bucket::Config,
	now: Duration,
) -> Result<token_bucket::TokenBucket, ParanoidError> {
	let mut old_bucket = token_bucket::TokenBucket::from_snapshot(old_config, old_snapshot)
		.map_err(|_| invalid_rate_limit_record())?;
	if old_config == new_config {
		return Ok(old_bucket);
	}
	old_bucket.refill(now);
	let refilled = old_bucket.snapshot();
	let new_credit_units = rescale_credit_units_floor(
		refilled.credit_units,
		old_config.refill_period.as_nanos(),
		new_config.capacity,
		new_config.refill_period.as_nanos(),
	);
	token_bucket::TokenBucket::from_snapshot(
		new_config,
		token_bucket::Snapshot {
			credit_units: new_credit_units,
			last_time: refilled.last_time,
		},
	)
	.map_err(|_| invalid_rate_limit_record())
}

fn rescale_credit_units_floor(
	old_credit_units: u128,
	old_period_nanos: u128,
	new_capacity: NonZeroU32,
	new_period_nanos: u128,
) -> u128 {
	debug_assert!(old_period_nanos > 0);
	debug_assert!(new_period_nanos > 0);
	let whole_tokens = old_credit_units / old_period_nanos;
	let cap_tokens = u128::from(new_capacity.get());
	if whole_tokens >= cap_tokens {
		return cap_tokens * new_period_nanos;
	}
	if old_period_nanos == new_period_nanos {
		return old_credit_units;
	}
	let fractional_token_credit_units = old_credit_units % old_period_nanos;
	whole_tokens * new_period_nanos
		+ mul_div_floor_u128(
			fractional_token_credit_units,
			new_period_nanos,
			old_period_nanos,
		)
}

/// Computes `floor(a * b / d)` exactly without overflow for `0 <= a < d` and `d > 0`.
fn mul_div_floor_u128(a: u128, b: u128, d: u128) -> u128 {
	debug_assert!(d > 0);
	debug_assert!(a < d);
	if a == 0 || b == 0 {
		return 0;
	}
	if let Some(prod) = a.checked_mul(b) {
		return prod / d;
	}
	let (lo, hi) = a.carrying_mul(b, 0);
	debug_assert!(hi < d);
	let mut remainder = hi;
	let mut quotient = 0u128;
	for shift in (0..128).rev() {
		let carry = remainder >> 127;
		remainder = (remainder << 1) | ((lo >> shift) & 1);
		if carry != 0 || remainder >= d {
			remainder = remainder.wrapping_sub(d);
			quotient |= 1u128 << shift;
		}
	}
	quotient
}
