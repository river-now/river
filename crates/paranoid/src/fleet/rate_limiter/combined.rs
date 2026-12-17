use super::{PgRateLimitInput, PgRateLimitResult, PgRateLimiter};
use crate::contract::constants as c;
use crate::db::{Database, Tx, Write, owned_portable_query};
use crate::error::ParanoidError;
use crate::fleet::gates::{
	activity::{self, Charge, Resource},
	policy::{Controls, invalid_activity},
};
use crate::fleet::rate::BucketWrite;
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
	let resources: Vec<_> = requests
		.iter()
		.map(|request| Resource {
			group: &request.limiter.group,
			key: &request.key,
			generation: request.limiter.generation_i64,
			controls: Controls {
				kind: c::GATE_KIND_RATE_LIMITER,
				rate: Some(request.limiter.config),
				concurrency: None,
				circuit: None,
			},
		})
		.collect();
	let rows = activity::lock(tx, layout, &resources, c::RATE_LIMITER_CHARGE_LABEL).await?;
	let mut decisions = Vec::with_capacity(rows.len());
	let mut wait = None;
	for (request, row) in requests.iter().zip(rows) {
		let decision = row.charge(request.cost)?;
		if let Charge::RetryAfter(delay) = decision {
			wait = wait.max(Some(delay))
		}
		decisions.push((request, row, decision));
	}
	let mut changes = Changes::default();
	for (request, row, decision) in decisions {
		match (wait, decision) {
			(None, Charge::Allowed(write)) => changes.store(request, row.version.generation, write),
			(None, Charge::RetryAfter(_)) => unreachable!("all denials contribute a wait"),
			(Some(_), _) if row.reserved => changes.remove_reservation(request),
			(Some(_), _) if row.converted => changes.store(
				request,
				row.version.generation,
				row.balance.ok_or_else(invalid_activity)?,
			),
			_ => (),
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
	fn store(&mut self, request: &RateLimitChargeRequest<'_>, generation: i64, write: BucketWrite) {
		self.groups.push(request.limiter.group.clone());
		self.keys.push(request.key.to_vec());
		self.generations.push(generation);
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
			 WHERE b.kind OPERATOR(pg_catalog.=) {limiter} AND b.group_name OPERATOR(pg_catalog.=) r.g COLLATE pg_catalog.\"C\" \
			   AND b.bucket_key OPERATOR(pg_catalog.=) r.k \
			   AND b.expires_at OPERATOR(pg_catalog.=) $9) \
			 UPDATE {table} b SET format_version = {format_version}, generation = i.gen, credit_units = i.credit, \
			 refilled_at = i.last_time, expires_at = i.expiry \
			 FROM ROWS FROM (pg_catalog.unnest($1::pg_catalog.text[]), pg_catalog.unnest($2::pg_catalog.bytea[]), \
			 pg_catalog.unnest($3::pg_catalog.int8[]), pg_catalog.unnest($4::pg_catalog.bytea[]), \
			 pg_catalog.unnest($5::pg_catalog.int8[]), pg_catalog.unnest($6::pg_catalog.int8[])) AS i(g,k,gen,credit,last_time,expiry) \
			 WHERE b.kind OPERATOR(pg_catalog.=) {limiter} AND b.group_name OPERATOR(pg_catalog.=) i.g COLLATE pg_catalog.\"C\" AND b.bucket_key OPERATOR(pg_catalog.=) i.k",
			table = &layout.gate_activity,
			limiter = &c::GATE_KIND_RATE_LIMITER,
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
