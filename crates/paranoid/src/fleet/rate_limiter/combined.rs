use super::{
	Admission, BucketRow, BucketWrite, PgRateLimitInput, PgRateLimitResult, PgRateLimiter, decide,
	invalid_rate_limit_record,
};
use crate::contract::constants as c;
use crate::db::audited_sql::PgClockMicrosSql;
use crate::db::{Database, Tx, Write, owned_portable_query};
use crate::error::ParanoidError;
use crate::installation::format_fence::write_format_version;
use crate::installation::layout::PgLayout;
use std::num::NonZeroU32;
use std::sync::Arc;

/// One proposed charge in a call to [`PgRateLimiter::try_acquire_all`].
#[derive(Clone, Copy)]
#[must_use = "submit the charge to PgRateLimiter::try_acquire_all to spend credit"]
pub struct PgRateLimitCharge<'a> {
	limiter: &'a PgRateLimiter,
	input: PgRateLimitInput<'a>,
}

struct RateLimitChargeRequest<'a> {
	limiter: &'a PgRateLimiter,
	key: [u8; 32],
	cost: NonZeroU32,
}

impl PgRateLimiter {
	/// Describes one charge without spending credit.
	pub fn charge<'a>(&'a self, key: &'a [u8], cost: NonZeroU32) -> PgRateLimitCharge<'a> {
		PgRateLimitCharge {
			limiter: self,
			input: PgRateLimitInput { key, cost },
		}
	}

	/// Charges all requested buckets or none of them. On denial the result gives
	/// the longest wait across all buckets at a single database timestamp.
	/// A denial can still convert old balances to the active configuration.
	/// A caller-owned transaction can commit unrelated writes after a denial.
	/// Rolling back the transaction also rolls back any charges.
	///
	/// Supply at least one charge. All limiters must belong to one runtime.
	/// Specify each (group, key) once and use its cost for multiple tokens.
	/// The operation orders locks internally. Within a larger transaction, include
	/// all shared budgets in one call to avoid taking locks in conflicting orders.
	///
	/// ```no_run
	/// # use paranoid::{db::{Pool, Write}, fleet::{PgRateLimiter, PgRateLimitResult}, ParanoidError};
	/// # use std::num::NonZeroU32;
	/// # async fn admit(pool: &Pool<Write>, accounts: &PgRateLimiter, organizations: &PgRateLimiter, account: &[u8], organization: &[u8]) -> Result<PgRateLimitResult, ParanoidError> {
	/// PgRateLimiter::try_acquire_all(pool, &[
	///     accounts.charge(account, NonZeroU32::MIN),
	///     organizations.charge(organization, NonZeroU32::MIN),
	/// ]).await
	/// # }
	/// ```
	pub async fn try_acquire_all(
		database: impl Database<Write>,
		charges: &[PgRateLimitCharge<'_>],
	) -> Result<PgRateLimitResult, ParanoidError> {
		let Some(first) = charges.first() else {
			return Err(ParanoidError::invalid_input(
				"charges",
				"provide at least one rate-limit charge",
			));
		};
		let ctx = &first.limiter.ctx;
		let _work = ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let mut requests = Vec::with_capacity(charges.len());
		for &PgRateLimitCharge { limiter, input } in charges {
			if !Arc::ptr_eq(ctx, &limiter.ctx) {
				return Err(ParanoidError::invalid_input(
					"charges",
					"all rate limiters must belong to one Paranoid runtime",
				));
			}
			requests.push(RateLimitChargeRequest {
				limiter,
				key: limiter.bucket_key(input)?,
				cost: input.cost,
			});
		}
		requests.sort_unstable_by(|a, b| {
			a.limiter
				.group
				.cmp(&b.limiter.group)
				.then(a.key.cmp(&b.key))
		});
		if requests.windows(2).any(|pair| {
			pair[0].key == pair[1].key && pair[0].limiter.group == pair[1].limiter.group
		}) {
			return Err(ParanoidError::invalid_input(
				"charges",
				"specify each rate-limit group and key only once",
			));
		}

		ctx.write_with_savepoint(database, c::RATE_LIMITER_CHARGE_LABEL, async |tx| {
			acquire_all(tx, &ctx.layout, &requests).await
		})
		.await
	}
}

async fn acquire_all(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	requests: &[RateLimitChargeRequest<'_>],
) -> Result<PgRateLimitResult, ParanoidError> {
	let (groups, keys): (Vec<_>, Vec<_>) = requests
		.iter()
		.map(|request| (request.limiter.group.clone(), request.key.to_vec()))
		.unzip();
	let generations: Vec<_> = requests
		.iter()
		.map(|request| request.limiter.generation_i64)
		.collect();
	let format_version = write_format_version();
	// A sorted SELECT FOR UPDATE would skip missing keys. A later insert could
	// then wait behind a transaction that acquired those keys in the opposite
	// order. PostgreSQL locks conflicting rows before testing the update filter.
	// New rows start expired. A denial removes them and a failure rolls back the reservation.
	// The second statement takes a fresh snapshot after all lock waits. Send
	// both statements in one simple query so this costs one round trip.
	let read = audited_sql!(
		"INSERT INTO {buckets} (group_name, bucket_key, format_version, generation, credit_units, refilled_at, expires_at) \
		 SELECT i.g, i.k, {format_version}, i.gen, $4, $5, $5 \
		 FROM ROWS FROM (pg_catalog.unnest($1::pg_catalog.text[]), pg_catalog.unnest($2::pg_catalog.bytea[]), \
		                 pg_catalog.unnest($3::pg_catalog.int8[])) AS i(g,k,gen) \
		 ORDER BY i.g COLLATE pg_catalog.\"C\" USING OPERATOR(pg_catalog.<), i.k USING OPERATOR(pg_catalog.<) \
		 ON CONFLICT (group_name, bucket_key) DO UPDATE SET generation = EXCLUDED.generation WHERE FALSE; \
		 WITH observation AS MATERIALIZED (SELECT {clock} AS now_micros) \
		 SELECT g.format_version, g.generation, g.capacity, g.tokens_per_interval, g.interval_nanos, observation.now_micros, \
		        b.format_version, b.generation, b.credit_units, b.refilled_at, b.expires_at, \
		        bg.format_version, bg.capacity, bg.tokens_per_interval, bg.interval_nanos \
		 FROM ROWS FROM (pg_catalog.unnest($1::pg_catalog.text[]), pg_catalog.unnest($2::pg_catalog.bytea[])) \
		      WITH ORDINALITY AS i(g,k,ord) \
		 CROSS JOIN observation \
		 JOIN {buckets} b ON b.group_name OPERATOR(pg_catalog.=) i.g COLLATE pg_catalog.\"C\" \
		                  AND b.bucket_key OPERATOR(pg_catalog.=) i.k \
		 CROSS JOIN LATERAL (SELECT format_version, generation, capacity, tokens_per_interval, interval_nanos FROM {groups} current_config \
		    WHERE current_config.group_name OPERATOR(pg_catalog.=) i.g COLLATE pg_catalog.\"C\" \
		    ORDER BY current_config.generation USING OPERATOR(pg_catalog.>) LIMIT 1) g \
		 LEFT JOIN {groups} bg ON bg.group_name OPERATOR(pg_catalog.=) i.g COLLATE pg_catalog.\"C\" \
		                      AND bg.generation OPERATOR(pg_catalog.=) b.generation \
		 ORDER BY i.ord USING OPERATOR(pg_catalog.<)",
		format_version = &format_version,
		clock = &PgClockMicrosSql,
		buckets = &layout.rate_limit_buckets,
		groups = &layout.rate_limit_groups,
	);
	let rows: Vec<BucketRow> = tx
		.fetch_all_as(
			c::RATE_LIMITER_CHARGE_LABEL,
			owned_portable_query(read)
				.bind_validated(groups)
				.bind_validated(keys)
				.bind_validated(generations)
				.bind_validated(0_u128.to_be_bytes().as_slice())
				.bind_validated(c::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT),
		)
		.await?;
	if rows.len() != requests.len() {
		return Err(invalid_rate_limit_record());
	}
	let mut decisions = Vec::with_capacity(rows.len());
	let mut wait = None;
	for (request, row) in requests.iter().zip(rows) {
		let reserved = row.stored.expiry == c::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT;
		let decision = decide(row, request.limiter, request.cost)?;
		if let Admission::RetryAfter(delay) = decision.admission {
			wait = wait.max(Some(delay));
		}
		decisions.push((request, decision, reserved));
	}
	let mut changes = Changes::default();
	for (request, decision, reserved) in decisions {
		match (wait, decision.admission) {
			(None, Admission::Allowed(write)) => changes.store(request, write),
			(None, Admission::RetryAfter(_)) => unreachable!("every denial contributes a wait"),
			(Some(_), _) if reserved => changes.remove_reservation(request),
			(Some(_), _) => {
				if let Some(write) = decision.conversion {
					changes.store(request, write);
				}
			}
		}
	}
	changes.apply(tx, layout).await?;
	Ok(wait.map_or(PgRateLimitResult::Allowed, PgRateLimitResult::RetryAfter))
}

#[derive(Default)]
struct Changes {
	groups: Vec<String>,
	keys: Vec<Vec<u8>>,
	generations: Vec<i64>,
	credits: Vec<Vec<u8>>,
	refills: Vec<i64>,
	expiries: Vec<i64>,
	reserved_groups: Vec<String>,
	reserved_keys: Vec<Vec<u8>>,
}

impl Changes {
	fn store(&mut self, request: &RateLimitChargeRequest<'_>, write: BucketWrite) {
		self.groups.push(request.limiter.group.clone());
		self.keys.push(request.key.to_vec());
		self.generations.push(request.limiter.generation_i64);
		self.credits.push(write.credit_units.to_vec());
		self.refills.push(write.refilled_at);
		self.expiries.push(write.expires_at);
	}

	fn remove_reservation(&mut self, request: &RateLimitChargeRequest<'_>) {
		self.reserved_groups.push(request.limiter.group.clone());
		self.reserved_keys.push(request.key.to_vec());
	}

	async fn apply(self, tx: &mut Tx<'_, Write>, layout: &PgLayout) -> Result<(), ParanoidError> {
		if self.groups.is_empty() && self.reserved_groups.is_empty() {
			return Ok(());
		}
		let sql = audited_sql!(
			"WITH removed AS (\
			 DELETE FROM {table} b USING ROWS FROM (pg_catalog.unnest($7::pg_catalog.text[]), \
			     pg_catalog.unnest($8::pg_catalog.bytea[])) AS r(g,k) \
			 WHERE b.group_name OPERATOR(pg_catalog.=) r.g COLLATE pg_catalog.\"C\" \
			   AND b.bucket_key OPERATOR(pg_catalog.=) r.k \
			   AND b.expires_at OPERATOR(pg_catalog.=) $9) \
			 UPDATE {table} b SET format_version = {format_version}, generation = i.gen, credit_units = i.credit, \
			 refilled_at = i.last_time, expires_at = i.expiry \
			 FROM ROWS FROM (pg_catalog.unnest($1::pg_catalog.text[]), pg_catalog.unnest($2::pg_catalog.bytea[]), \
			 pg_catalog.unnest($3::pg_catalog.int8[]), pg_catalog.unnest($4::pg_catalog.bytea[]), \
			 pg_catalog.unnest($5::pg_catalog.int8[]), pg_catalog.unnest($6::pg_catalog.int8[])) AS i(g,k,gen,credit,last_time,expiry) \
			 WHERE b.group_name OPERATOR(pg_catalog.=) i.g COLLATE pg_catalog.\"C\" AND b.bucket_key OPERATOR(pg_catalog.=) i.k",
			table = &layout.rate_limit_buckets,
			format_version = &write_format_version(),
		);
		tx.exec(
			c::RATE_LIMITER_CHARGE_LABEL,
			owned_portable_query(sql)
				.bind_validated(self.groups)
				.bind_validated(self.keys)
				.bind_validated(self.generations)
				.bind_validated(self.credits)
				.bind_validated(self.refills)
				.bind_validated(self.expiries)
				.bind_validated(self.reserved_groups)
				.bind_validated(self.reserved_keys)
				.bind_validated(c::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT),
		)
		.await?;
		Ok(())
	}
}
