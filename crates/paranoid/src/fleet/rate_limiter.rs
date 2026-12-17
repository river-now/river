//! Keyed, expiring rate budgets. All decisions use the gate policy active
//! after every requested key has been locked.

use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::time::Duration;

use primitives_rs::rate_limit::token_bucket;

mod combined;
pub use combined::PgRateLimitCharge;

use super::gates::policy::{Controls, activate};
use super::rate::excessive_cost;
use crate::contract::constants as c;
use crate::db::{Database, Write};
use crate::error::ParanoidError;
use crate::fleet::{PgGatePolicy, RateLimit};
use crate::installation::context::RuntimeContext;
use crate::installation::expiry::{ExpiryScope, expire_scoped};

/// Maximum size of an identity supplied to a rate limiter, in bytes.
pub const MAX_RATE_LIMIT_KEY_LEN: usize = 2048;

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
/// Opening or charging with an older generation follows the active policy.
/// Keys in distinct groups have independent balances. Cleanup reclaims an
/// idle bucket when full credit and [crate::kv::MIN_TTL] have both been reached.
#[derive(Clone)]
pub struct PgRateLimiter {
	ctx: Arc<RuntimeContext>,
	group: String,
	generation: NonZeroU64,
	generation_i64: i64,
	config: token_bucket::Config,
}

impl PgRateLimiter {
	pub(crate) async fn open(
		ctx: Arc<RuntimeContext>,
		database: impl Database<Write>,
		config: PgGatePolicy<RateLimit>,
	) -> Result<Self, ParanoidError> {
		let validated = validate_open_config(&config)?;
		activate(
			&ctx,
			database,
			&config.group,
			validated.generation_i64,
			Controls {
				kind: c::GATE_KIND_RATE_LIMITER,
				rate: Some(validated.token_bucket_config),
				concurrency: None,
				circuit: None,
			},
		)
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

	/// Returns the generation proposed by this handle, which can be older than the active policy.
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
		if input.cost.get() > i32::MAX as u32 {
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
	/// creating credit) and writes the converted bucket row even if that charge is denied. A cost above
	/// the active capacity fails without spending credit. Backwards
	/// database-clock adjustments neither create credit nor shorten retention.
	pub async fn try_acquire(
		&self,
		database: impl Database<Write>,
		input: PgRateLimitInput<'_>,
	) -> Result<PgRateLimitResult, ParanoidError> {
		Self::try_acquire_all(database, &[self.charge(input.key, input.cost)]).await
	}

	/// Examines up to the requested number of expired rows on the active
	/// generation, skipping locked rows. Use [`crate::Paranoid::cleanup`]
	/// to advance older generations before reclaiming their idle balances.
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
		Ok(u64::from(
			expire_scoped(
				database,
				ctx,
				ExpiryScope::Buckets(&self.group),
				limit,
				label,
			)
			.await?
			.deleted,
		))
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

fn validate_open_config(
	config: &PgGatePolicy<RateLimit>,
) -> Result<ValidatedOpenConfig, ParanoidError> {
	Ok(ValidatedOpenConfig {
		generation_i64: config.validate()?,
		token_bucket_config: config.settings.bucket()?,
	})
}

fn derive_bucket_key(key: &[u8]) -> [u8; 32] {
	blake3::derive_key(c::RATE_LIMITER_KEY_HASH_CONTEXT, key)
}
