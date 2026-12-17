//! Per-resource activity is locked before taking an observation of policy and time.

use std::num::NonZeroU32;
use std::time::Duration;

use crate::db::PgRow;
use primitives_rs::rate_limit::token_bucket::{Config, Snapshot, TokenBucket};

use super::policy::{Controls, StoredPolicy, Version, decode_rate, invalid_activity, mismatch};
use super::{RateCharge, charge_token_bucket, pg_micros_to_biased_duration};
use crate::ParanoidError;
use crate::contract::constants as c;
use crate::db::audited_sql::PgClockMicrosSql;
use crate::db::bytea::Bytea;
use crate::db::{AccessMode, AuditedSqlBuilder, Read, Tx, Write, owned_portable_query};
use crate::fleet::acquisition_capability::AcquisitionCapability;
use crate::fleet::rate::ResolvedRateLimit;
use crate::fleet::rate::{BucketWrite, convert_bucket_to_config, decode_u128_be, excessive_cost};
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::PgLayout;
use crate::upgrade::from_v1::throttler::ImportedActivity;

#[derive(Clone, Copy)]
pub(in crate::fleet) struct Resource<'a> {
	pub group: &'a str,
	pub key: &'a [u8],
	pub generation: i64,
	pub controls: Controls,
}

pub(in crate::fleet) enum Circuit {
	Disabled,
	Closed {
		epoch: [u8; 32],
		failures: i32,
	},
	Open {
		opened_at: i64,
		failures: i32,
	},
	Probe {
		opened_at: i64,
		failures: i32,
		holder: String,
		token_hash: [u8; 32],
		expires_at: i64,
	},
}

impl Circuit {
	pub fn closed() -> Result<Self, ParanoidError> {
		Ok(Self::Closed {
			epoch: *AcquisitionCapability::generate()?.as_bytes(),
			failures: 0,
		})
	}
	pub fn failures(&self) -> i32 {
		match self {
			Self::Disabled => 0,
			Self::Closed { failures, .. }
			| Self::Open { failures, .. }
			| Self::Probe { failures, .. } => *failures,
		}
	}
	fn transition(&mut self, version: Version) {
		if let Self::Closed { failures, .. } = self
			&& let Some(limits) = version.controls.circuit
			&& *failures >= limits.threshold
		{
			*self = Self::Open {
				opened_at: version.activated,
				failures: *failures,
			};
		}
	}
}

pub(in crate::fleet) struct Activity {
	pub version: Version,
	pub now: i64,
	pub balance: Option<BucketWrite>,
	pub circuit: Circuit,
	pub live_slots: i64,
	pub reserved: bool,
	pub converted: bool,
}

pub(in crate::fleet) enum Charge {
	Allowed(BucketWrite),
	RetryAfter(Duration),
}

impl Activity {
	pub fn charge(&self, cost: NonZeroU32) -> Result<Charge, ParanoidError> {
		let config = self.version.controls.rate.ok_or_else(invalid_activity)?;
		if cost > config.capacity {
			return Err(excessive_cost());
		}
		let balance = self.balance.ok_or_else(invalid_activity)?;
		match charge_token_bucket(
			ResolvedRateLimit(config),
			u128::from_be_bytes(balance.credit_units),
			balance.refilled_at,
			self.now,
			cost,
		)
		.ok_or_else(invalid_activity)?
		{
			RateCharge::Allowed {
				credit_units,
				refilled_at_micros,
			} => {
				let bucket = TokenBucket::from_snapshot(
					config,
					Snapshot {
						credit_units,
						last_time: pg_micros_to_biased_duration(refilled_at_micros),
					},
				)
				.map_err(|_| invalid_activity())?;
				Ok(Charge::Allowed(BucketWrite::from_bucket(
					&bucket, self.now,
				)?))
			}
			RateCharge::Denied { retry_after } => Ok(Charge::RetryAfter(retry_after)),
		}
	}
}

pub(in crate::fleet) struct StoredActivity {
	group: Option<String>,
	format: Option<i16>,
	generation: Option<i64>,
	credit: Option<Bytea>,
	refilled: Option<i64>,
	expiry: Option<i64>,
	state: Option<i16>,
	epoch: Option<Bytea>,
	failures: Option<i32>,
	opened: Option<i64>,
	holder: Option<String>,
	probe: Option<Bytea>,
	probe_expiry: Option<i64>,
	imported_cap: Option<i32>,
	imported_refill: Option<i32>,
	imported_interval: Option<Bytea>,
	imported_slots: Option<i32>,
}

impl StoredActivity {
	const WIDTH: usize = 17;
	pub fn read(row: &PgRow, offset: usize) -> Result<Self, crate::db::DriverError> {
		Ok(Self {
			group: row.try_get(offset)?,
			format: row.try_get(offset + 1)?,
			generation: row.try_get(offset + 2)?,
			credit: row.try_get(offset + 3)?,
			refilled: row.try_get(offset + 4)?,
			expiry: row.try_get(offset + 5)?,
			state: row.try_get(offset + 6)?,
			epoch: row.try_get(offset + 7)?,
			failures: row.try_get(offset + 8)?,
			opened: row.try_get(offset + 9)?,
			holder: row.try_get(offset + 10)?,
			probe: row.try_get(offset + 11)?,
			probe_expiry: row.try_get(offset + 12)?,
			imported_cap: row.try_get(offset + 13)?,
			imported_refill: row.try_get(offset + 14)?,
			imported_interval: row.try_get(offset + 15)?,
			imported_slots: row.try_get(offset + 16)?,
		})
	}

	fn with_legacy(self, old: &ImportedActivity) -> Self {
		Self {
			group: Some(
				self.group
					.unwrap_or_else(|| c::UNBOUND_GATE_POLICY.to_owned()),
			),
			format: Some(self.format.unwrap_or_else(write_format_version)),
			generation: Some(self.generation.unwrap_or_default()),
			credit: old.credit.map(|bytes| Bytea(bytes.to_vec())),
			refilled: old.refilled,
			expiry: Some(old.expires),
			state: Some(old.state),
			failures: Some(old.failures),
			epoch: old.epoch.map(|bytes| Bytea(bytes.to_vec())),
			opened: old.opened,
			holder: old.holder.clone(),
			probe: old.probe.map(|bytes| Bytea(bytes.to_vec())),
			probe_expiry: old.probe_expiry,
			imported_cap: old.capacity,
			imported_refill: old.refill,
			imported_interval: old.interval.map(|bytes| Bytea(bytes.to_vec())),
			imported_slots: old.slots,
		}
	}

	pub fn resolve(
		self,
		group: &str,
		versions: &[Version],
		now: i64,
	) -> Result<Activity, ParanoidError> {
		let current = *versions.last().ok_or_else(invalid_activity)?;
		let controls = current.controls;
		if let Some(format) = self.format {
			check_row_format_version(format)?
		}
		let unbound = self.group.as_deref() == Some(c::UNBOUND_GATE_POLICY);
		if let Some(owner) = self.group.as_deref()
			&& !unbound
			&& owner != group
		{
			return Err(ParanoidError::config_mismatch(
				"the resource already belongs to another gate policy",
			));
		}
		let reserved =
			self.format.is_none() || self.expiry == Some(c::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT);
		// An application supplies a V1 resource's policy on first use.
		// Prior to that binding only its original rate is authoritative.
		let binding = [Version {
			activated: now,
			..current
		}];
		let versions = if unbound { &binding[..] } else { versions };
		let first = *versions.first().ok_or_else(invalid_activity)?;
		if self
			.generation
			.is_some_and(|generation| generation > current.generation)
		{
			return Err(mismatch());
		}
		if !reserved && !unbound && self.generation != Some(first.generation) {
			return Err(invalid_activity());
		}
		let imported_circuit = self.epoch.is_some();
		let mut circuit = if controls.circuit.is_none() {
			if self.epoch.is_some()
				|| self.state.is_some_and(|v| v != c::THROTTLER_CIRCUIT_CLOSED)
				|| self.failures.unwrap_or_default() != 0
			{
				return Err(mismatch());
			}
			Circuit::Disabled
		} else if reserved {
			Circuit::closed()?
		} else {
			let failures = self.failures.ok_or_else(invalid_activity)?;
			match self.state.ok_or_else(invalid_activity)? {
				c::THROTTLER_CIRCUIT_CLOSED => Circuit::Closed {
					epoch: self
						.epoch
						.ok_or_else(invalid_activity)?
						.0
						.try_into()
						.map_err(|_| invalid_activity())?,
					failures,
				},
				c::THROTTLER_CIRCUIT_OPEN => Circuit::Open {
					opened_at: self.opened.ok_or_else(invalid_activity)?,
					failures,
				},
				c::THROTTLER_CIRCUIT_HALF_OPEN => Circuit::Probe {
					opened_at: self.opened.ok_or_else(invalid_activity)?,
					failures,
					holder: self.holder.ok_or_else(invalid_activity)?,
					token_hash: self
						.probe
						.ok_or_else(invalid_activity)?
						.0
						.try_into()
						.map_err(|_| invalid_activity())?,
					expires_at: self.probe_expiry.ok_or_else(invalid_activity)?,
				},
				_ => return Err(invalid_activity()),
			}
		};

		let mut source = if unbound {
			decode_rate(
				self.imported_cap,
				self.imported_refill,
				self.imported_interval,
			)?
		} else {
			first.controls.rate
		};
		if unbound
			&& (self.imported_slots.is_some() != controls.concurrency.is_some()
				|| source.is_some() != controls.rate.is_some()
				|| imported_circuit != controls.circuit.is_some())
		{
			return Err(mismatch());
		}
		let mut balance = match (self.credit, self.refilled, self.expiry) {
			_ if reserved => None,
			(Some(Bytea(credit)), Some(refilled_at), Some(expires_at)) if source.is_some() => {
				Some(BucketWrite {
					credit_units: decode_u128_be(&credit)?.to_be_bytes(),
					refilled_at,
					expires_at,
				})
			}
			(None, None, _) if source.is_none() => None,
			_ => return Err(invalid_activity()),
		};
		if !reserved {
			for &version in &versions[usize::from(!unbound)..] {
				if !controls.same_controls(version.controls) {
					return Err(mismatch());
				}
				circuit.transition(version);
				if let Some(stored) = balance {
					let old = source.ok_or_else(invalid_activity)?;
					let new = version.controls.rate.ok_or_else(mismatch)?;
					// The instant a bucket would already have expired it becomes
					// indistinguishable from absence, including at later increases.
					if stored.expires_at <= version.activated
						&& stored.refilled_at <= version.activated
					{
						balance = None;
					} else if old != new {
						let converted = convert_bucket_to_config(
							old,
							Snapshot {
								credit_units: u128::from_be_bytes(stored.credit_units),
								last_time: pg_micros_to_biased_duration(stored.refilled_at),
							},
							new,
							pg_micros_to_biased_duration(version.activated),
						)?;
						balance = Some(BucketWrite::from_bucket(&converted, version.activated)?);
					}
				}
				source = version.controls.rate;
			}
		}
		if let Some(config) = controls.rate
			&& balance.is_none_or(|stored| stored.expires_at <= now && stored.refilled_at <= now)
		{
			let mut full = full_balance(config, now)?;
			// A conversion without spending cannot postpone an already expired
			// key's return to the initial state.
			full.expires_at = now;
			balance = Some(full);
		}
		Ok(Activity {
			version: current,
			now,
			balance,
			circuit,
			live_slots: 0,
			reserved,
			converted: !reserved && (unbound || current.generation != first.generation),
		})
	}
}

fn full_balance(config: Config, now: i64) -> Result<BucketWrite, ParanoidError> {
	let full = TokenBucket::new(config, pg_micros_to_biased_duration(now))
		.map_err(|_| invalid_activity())?;
	BucketWrite::from_bucket(&full, now)
}

struct Observation {
	ordinal: i64,
	version: StoredPolicy,
	activity: StoredActivity,
	now: i64,
	live_slots: i64,
	min_format: Option<i16>,
	max_format: Option<i16>,
}

impl crate::db::FromRow for Observation {
	fn from_row(row: &PgRow) -> Result<Self, crate::db::DriverError> {
		let observed = 1 + StoredPolicy::WIDTH + StoredActivity::WIDTH;
		Ok(Self {
			ordinal: row.try_get(0)?,
			version: StoredPolicy::read(row, 1)?,
			activity: StoredActivity::read(row, 1 + StoredPolicy::WIDTH)?,
			now: row.try_get(observed)?,
			live_slots: row.try_get(observed + 1)?,
			min_format: row.try_get(observed + 2)?,
			max_format: row.try_get(observed + 3)?,
		})
	}
}

pub(in crate::fleet) async fn lock(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	resources: &[Resource<'_>],
	label: &'static str,
) -> Result<Vec<Activity>, ParanoidError> {
	observe(tx, layout, resources, label, true, None).await
}

pub(in crate::fleet) async fn status(
	tx: &mut Tx<'_, Read>,
	layout: &PgLayout,
	resource: Resource<'_>,
	legacy: Option<&ImportedActivity>,
	label: &'static str,
) -> Result<Activity, ParanoidError> {
	observe(tx, layout, &[resource], label, false, legacy)
		.await?
		.pop()
		.ok_or_else(invalid_activity)
}

async fn observe(
	tx: &mut Tx<'_, impl AccessMode>,
	layout: &PgLayout,
	resources: &[Resource<'_>],
	label: &'static str,
	lock: bool,
	legacy: Option<&ImportedActivity>,
) -> Result<Vec<Activity>, ParanoidError> {
	let kind = resources[0].controls.kind;
	let limiter = kind == c::GATE_KIND_RATE_LIMITER;
	let (groups, keys): (Vec<_>, Vec<_>) = resources
		.iter()
		.map(|r| (r.group.to_owned(), r.key.to_vec()))
		.unzip();
	let mut sql = AuditedSqlBuilder::new();
	if lock {
		// Reserve absent keys in the same order as existing ones. An ON CONFLICT
		// filter still takes the row lock. A fresh snapshot then sees any commit
		// made during the wait. Send both statements in one round trip.
		sql.push_text("INSERT INTO ");
		sql.push_argument(&layout.gate_activity);
		sql.push_text(
			" (group_name, bucket_key, kind, format_version, generation, expires_at) SELECT g,k,",
		);
		sql.push_argument(&kind);
		sql.push_text(",");
		sql.push_argument(&write_format_version());
		sql.push_text(",0,");
		sql.push_argument(&c::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT);
		sql.push_text(" FROM ROWS FROM (pg_catalog.unnest($1::pg_catalog.text[]),pg_catalog.unnest($2::pg_catalog.bytea[])) i(g,k) \
			ORDER BY g COLLATE pg_catalog.\"C\",k ON CONFLICT ");
		if limiter {
			sql.push_text("(group_name,bucket_key) WHERE kind OPERATOR(pg_catalog.=) ");
			sql.push_argument(&kind);
		} else {
			sql.push_text("(kind,bucket_key) WHERE kind OPERATOR(pg_catalog.<>) ");
			sql.push_argument(&c::GATE_KIND_RATE_LIMITER);
		}
		sql.push_text(" DO UPDATE SET generation=EXCLUDED.generation WHERE FALSE; ");
	}
	sql.push_text("WITH head AS MATERIALIZED (SELECT group_name,generation FROM ");
	sql.push_argument(&layout.gate_policies);
	sql.push_text(
		" WHERE group_name OPERATOR(pg_catalog.=) ANY($1::pg_catalog.text[] COLLATE pg_catalog.\"C\") \
		AND superseded_at IS NULL ORDER BY group_name",
	);
	if lock {
		sql.push_text(" FOR SHARE")
	}
	sql.push_text("), observation AS MATERIALIZED (SELECT ");
	sql.push_argument(&PgClockMicrosSql);
	sql.push_text(" AS now_micros FROM head HAVING pg_catalog.count(*) OPERATOR(pg_catalog.>) 0) \
		SELECT i.ord, v.format_version,v.kind,v.generation,v.activated_at,v.capacity,v.tokens_per_interval,v.interval_nanos,\
		v.concurrency_capacity,v.concurrency_max_hold_micros,v.circuit_failure_threshold,v.circuit_open_duration_micros,v.circuit_probe_max_hold_micros,v.circuit_probe_heartbeat_nanos,v.circuit_probe_failure_limit, \
		b.group_name,b.format_version,b.generation,b.credit_units,b.refilled_at,b.expires_at,b.circuit_state,b.circuit_epoch,b.consecutive_failures,\
		b.opened_at,b.probe_holder_id,b.probe_token_hash,b.probe_expires_at,b.imported_capacity,b.imported_refill,b.imported_interval_nanos,b.imported_slots, \
		observation.now_micros, ");
	if lock || limiter {
		sql.push_text("0::pg_catalog.int8,NULL::pg_catalog.int2,NULL::pg_catalog.int2 ")
	} else {
		sql.push_text("s.live_slots,s.min_format,s.max_format ")
	}
	sql.push_text("FROM ROWS FROM (pg_catalog.unnest($1::pg_catalog.text[]),pg_catalog.unnest($2::pg_catalog.bytea[])) WITH ORDINALITY i(g,k,ord) \
		CROSS JOIN observation JOIN head ON head.group_name OPERATOR(pg_catalog.=) i.g COLLATE pg_catalog.\"C\" LEFT JOIN ");
	sql.push_argument(&layout.gate_activity);
	sql.push_text(
		" b ON b.bucket_key OPERATOR(pg_catalog.=) i.k AND b.kind OPERATOR(pg_catalog.=) ",
	);
	sql.push_argument(&kind);
	if limiter {
		sql.push_text(" AND b.group_name OPERATOR(pg_catalog.=) head.group_name")
	}
	sql.push_text(" JOIN ");
	sql.push_argument(&layout.gate_policies);
	sql.push_text(" v ON v.group_name OPERATOR(pg_catalog.=) head.group_name AND v.generation OPERATOR(pg_catalog.>=) \
		CASE WHEN b.generation IS NULL OR b.expires_at OPERATOR(pg_catalog.=) ");
	sql.push_argument(&c::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT);
	sql.push_text(" THEN head.generation ELSE LEAST(b.generation,head.generation) END ");
	if !lock && !limiter {
		sql.push_text("CROSS JOIN LATERAL (SELECT pg_catalog.count(*) FILTER (WHERE expires_at OPERATOR(pg_catalog.>) observation.now_micros) AS live_slots, \
			pg_catalog.min(format_version) AS min_format,pg_catalog.max(format_version) AS max_format FROM ");
		sql.push_argument(&layout.gate_permits);
		sql.push_text(" WHERE gate_kind OPERATOR(pg_catalog.=) ");
		sql.push_argument(&kind);
		sql.push_text(" AND gate_key OPERATOR(pg_catalog.=) i.k) s ");
	}
	sql.push_text(" ORDER BY i.ord,v.generation");
	let sql = sql.finish();
	loop {
		let query = owned_portable_query(&sql)
			.bind_validated(groups.clone())
			.bind_validated(keys.clone());
		let rows = tx.fetch_all_as::<Observation>(label, query).await?;
		let mut activities = Vec::with_capacity(resources.len());
		let mut rows = rows.into_iter().peekable();
		for (index, resource) in resources.iter().enumerate() {
			if !rows
				.peek()
				.is_some_and(|row| row.ordinal == index as i64 + 1)
			{
				break;
			}
			let mut first = rows.next().expect("checked above");
			// A backfill may have won since the legacy SELECT. Prefer the
			// native row when complete. NULL expiry marks a binding only.
			if first.activity.expiry.is_none()
				&& let Some(old) = legacy
			{
				first.activity = first.activity.with_legacy(old);
				first.live_slots = old.live_slots;
			}
			let mut versions = vec![first.version.decode()?];
			while rows.peek().is_some_and(|row| row.ordinal == first.ordinal) {
				versions.push(rows.next().expect("checked above").version.decode()?);
			}
			let active = versions.last().ok_or_else(invalid_activity)?;
			if !active.controls.same_controls(resource.controls)
				|| active.generation < resource.generation
				|| (active.generation == resource.generation
					&& active.controls != resource.controls)
			{
				return Err(mismatch());
			}
			if lock && first.activity.format.is_none() {
				return Err(invalid_activity());
			}
			for format in [first.min_format, first.max_format].into_iter().flatten() {
				check_row_format_version(format)?
			}
			let mut activity = first
				.activity
				.resolve(resource.group, &versions, first.now)?;
			activity.live_slots = first.live_slots;
			activities.push(activity);
		}
		if activities.len() == resources.len() {
			return Ok(activities);
		}
		// An activation can retire the old head while FOR SHARE waits. Re-read
		// under a fresh snapshot. A rolled-back open is a real missing policy.
		if !lock {
			return Err(invalid_activity());
		}
		require_active_policy(tx, layout, resources[activities.len()].group, label).await?;
	}
}

async fn require_active_policy(
	tx: &mut Tx<'_, impl AccessMode>,
	layout: &PgLayout,
	group: &str,
	label: &'static str,
) -> Result<(), ParanoidError> {
	let check = audited_sql!(
		"SELECT EXISTS (SELECT 1 FROM {policies} WHERE group_name OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" AND superseded_at IS NULL)",
		policies = &layout.gate_policies
	);
	if !tx
		.fetch_one_scalar::<bool>(label, owned_portable_query(check).bind_validated(group))
		.await?
	{
		return Err(invalid_activity());
	}
	Ok(())
}

struct LegacyBinding {
	policy: StoredPolicy,
	owner: String,
	format: i16,
}

impl crate::db::FromRow for LegacyBinding {
	fn from_row(row: &PgRow) -> Result<Self, crate::db::DriverError> {
		Ok(Self {
			policy: StoredPolicy::read(row, 0)?,
			owner: row.try_get(StoredPolicy::WIDTH)?,
			format: row.try_get(StoredPolicy::WIDTH + 1)?,
		})
	}
}

impl Resource<'_> {
	/// The V1 activity row is locked until this transaction finishes. Retain
	/// the association only, so coexisting processes always charge V1.
	pub async fn bind_legacy(
		self,
		tx: &mut Tx<'_, Write>,
		layout: &PgLayout,
		label: &'static str,
	) -> Result<Controls, ParanoidError> {
		// Hold a shared lock across commit so a concurrent activation and
		// cleanup cannot retire this generation before our binding is visible.
		let sql = audited_sql!(
			"WITH head AS MATERIALIZED (SELECT format_version,kind,generation,activated_at,capacity,tokens_per_interval,interval_nanos, \
			 concurrency_capacity,concurrency_max_hold_micros,circuit_failure_threshold,circuit_open_duration_micros,circuit_probe_max_hold_micros,circuit_probe_heartbeat_nanos,circuit_probe_failure_limit \
			 FROM {policies} WHERE group_name OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" AND superseded_at IS NULL FOR SHARE), \
			 inserted AS (INSERT INTO {activity} (group_name,bucket_key,kind,format_version,generation) \
			 SELECT $1,$2,{kind},{format},generation FROM head ON CONFLICT DO NOTHING RETURNING group_name,format_version), \
			 binding AS (SELECT group_name,format_version FROM inserted UNION ALL SELECT group_name,format_version FROM {activity} \
			 WHERE kind OPERATOR(pg_catalog.=) {kind} AND bucket_key OPERATOR(pg_catalog.=) $2) \
			 SELECT head.*,binding.* FROM head CROSS JOIN binding",
			policies = &layout.gate_policies,
			activity = &layout.gate_activity,
			kind = &c::GATE_KIND_THROTTLER,
			format = &write_format_version(),
		);
		loop {
			let row = tx
				.fetch_optional_as::<LegacyBinding>(
					label,
					owned_portable_query(&sql)
						.bind_validated(self.group)
						.bind_validated(self.key),
				)
				.await?;
			let Some(binding) = row else {
				require_active_policy(tx, layout, self.group, label).await?;
				continue;
			};
			check_row_format_version(binding.format)?;
			let active = binding.policy.decode()?;
			if binding.owner != self.group
				|| self.generation > active.generation
				|| !active.controls.same_v1_limits(self.controls)
				|| (self.generation == active.generation && active.controls != self.controls)
			{
				return Err(mismatch());
			}
			return Ok(active.controls);
		}
	}

	pub async fn check_legacy_owner(
		self,
		tx: &mut Tx<'_, impl AccessMode>,
		layout: &PgLayout,
		label: &'static str,
	) -> Result<(), ParanoidError> {
		let sql = audited_sql!(
			"SELECT group_name,format_version FROM {activity} WHERE kind OPERATOR(pg_catalog.=) {kind} AND bucket_key OPERATOR(pg_catalog.=) $1",
			activity = &layout.gate_activity,
			kind = &c::GATE_KIND_THROTTLER
		);
		if let Some((owner, format)) = tx
			.fetch_optional_as::<(String, i16)>(
				label,
				owned_portable_query(sql).bind_validated(self.key),
			)
			.await?
		{
			check_row_format_version(format)?;
			if owner != self.group {
				return Err(mismatch());
			}
		}
		Ok(())
	}

	pub async fn lock(
		self,
		tx: &mut Tx<'_, Write>,
		layout: &PgLayout,
		label: &'static str,
	) -> Result<Activity, ParanoidError> {
		lock(tx, layout, &[self], label)
			.await?
			.pop()
			.ok_or_else(invalid_activity)
	}

	/// Stale claims and manual closes must not recreate a deleted resource.
	pub async fn discard_reservation(
		self,
		tx: &mut Tx<'_, Write>,
		layout: &PgLayout,
		label: &'static str,
	) -> Result<(), ParanoidError> {
		let sql = audited_sql!(
			"DELETE FROM {activity} WHERE kind OPERATOR(pg_catalog.=) $1 AND bucket_key OPERATOR(pg_catalog.=) $2 AND expires_at OPERATOR(pg_catalog.=) {absent}",
			activity = &layout.gate_activity,
			absent = &c::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT
		);
		tx.exec(
			label,
			owned_portable_query(sql)
				.bind_validated(self.controls.kind)
				.bind_validated(self.key),
		)
		.await?;
		Ok(())
	}

	pub async fn reset(
		self,
		tx: &mut Tx<'_, Write>,
		layout: &PgLayout,
		label: &'static str,
	) -> Result<u64, ParanoidError> {
		self.lock(tx, layout, label).await?;
		// A separate snapshot sees all grants that committed during the gate wait.
		let sql = audited_sql!(
			"WITH versions AS MATERIALIZED (SELECT pg_catalog.min(format_version) AS oldest,pg_catalog.max(format_version) AS newest \
			FROM {permits} WHERE gate_kind OPERATOR(pg_catalog.=) $1 AND gate_key OPERATOR(pg_catalog.=) $2), \
			valid AS (SELECT 1 FROM versions WHERE oldest IS NULL OR (oldest OPERATOR(pg_catalog.>=) 1 AND newest OPERATOR(pg_catalog.<=) {max_format})), \
			cleared AS (DELETE FROM {permits} WHERE gate_kind OPERATOR(pg_catalog.=) $1 AND gate_key OPERATOR(pg_catalog.=) $2 AND EXISTS (SELECT 1 FROM valid) RETURNING 1), \
			removed AS (DELETE FROM {activity} WHERE kind OPERATOR(pg_catalog.=) $1 AND bucket_key OPERATOR(pg_catalog.=) $2 AND EXISTS (SELECT 1 FROM valid)) \
			SELECT oldest,newest,(SELECT pg_catalog.count(*) FROM cleared) FROM versions",
			permits = &layout.gate_permits,
			activity = &layout.gate_activity,
			max_format = &c::MAX_SUPPORTED_FORMAT_VERSION,
		);
		let (oldest, newest, cleared): (Option<i16>, Option<i16>, i64) = tx
			.fetch_one_as(
				label,
				owned_portable_query(sql)
					.bind_validated(self.controls.kind)
					.bind_validated(self.key),
			)
			.await?;
		for version in [oldest, newest].into_iter().flatten() {
			check_row_format_version(version)?
		}
		Ok(cleared.cast_unsigned())
	}

	pub async fn store(
		self,
		tx: &mut Tx<'_, Write>,
		layout: &PgLayout,
		activity: &Activity,
		settlement: Option<Pending<'_>>,
		label: &'static str,
	) -> Result<(), ParanoidError> {
		let (state, epoch, opened, holder, token, expiry) = match &activity.circuit {
			Circuit::Disabled => (c::THROTTLER_CIRCUIT_CLOSED, None, None, None, None, None),
			Circuit::Closed { epoch, .. } => (
				c::THROTTLER_CIRCUIT_CLOSED,
				Some(epoch.as_slice()),
				None,
				None,
				None,
				None,
			),
			Circuit::Open { opened_at, .. } => (
				c::THROTTLER_CIRCUIT_OPEN,
				None,
				Some(*opened_at),
				None,
				None,
				None,
			),
			Circuit::Probe {
				opened_at,
				holder,
				token_hash,
				expires_at,
				..
			} => (
				c::THROTTLER_CIRCUIT_HALF_OPEN,
				None,
				Some(*opened_at),
				Some(holder.as_str()),
				Some(token_hash.as_slice()),
				Some(*expires_at),
			),
		};
		let hash = settlement.as_ref().map(|s| settlement_hash(s.capability));
		let instance = settlement.map(|s| s.instance_id.as_bytes().as_slice());
		let sql = audited_sql!(
			"WITH pending AS (INSERT INTO {pending} (bucket_key,token_hash,format_version,instance_id) \
			 SELECT $1,$15,{format},$16 WHERE $15::pg_catalog.bytea IS NOT NULL) \
			 UPDATE {activity} SET group_name=$2,format_version={format},generation=$3,credit_units=$4,refilled_at=$5,expires_at=$6, \
			  circuit_state=$7,circuit_epoch=$8,consecutive_failures=$9,opened_at=$10,probe_holder_id=$11,probe_token_hash=$12,probe_expires_at=$13,\
			  imported_capacity=NULL,imported_refill=NULL,imported_interval_nanos=NULL,imported_slots=NULL \
			 WHERE kind OPERATOR(pg_catalog.=) $14 AND bucket_key OPERATOR(pg_catalog.=) $1",
			pending = &layout.gate_settlements,
			activity = &layout.gate_activity,
			format = &write_format_version(),
		);
		let result = tx
			.exec(
				label,
				owned_portable_query(sql)
					.bind_validated(self.key)
					.bind_validated(self.group)
					.bind_validated(activity.version.generation)
					.bind_validated(activity.balance.as_ref().map(|b| b.credit_units.as_slice()))
					.bind_validated(activity.balance.map(|b| b.refilled_at))
					.bind_validated(activity.balance.map_or(activity.now, |b| b.expires_at))
					.bind_validated(state)
					.bind_validated(epoch)
					.bind_validated(activity.circuit.failures())
					.bind_validated(opened)
					.bind_validated(holder)
					.bind_validated(token)
					.bind_validated(expiry)
					.bind_validated(self.controls.kind)
					.bind_validated(hash.as_ref().map(|h| h.as_slice()))
					.bind_validated(instance),
			)
			.await?;
		if result.rows_affected() != 1 {
			return Err(invalid_activity());
		}
		Ok(())
	}
}

pub(in crate::fleet) struct Pending<'a> {
	pub instance_id: &'a primitives_rs::id::time_sortable::SortableId,
	pub capability: &'a AcquisitionCapability,
}

pub(super) fn settlement_hash(capability: &AcquisitionCapability) -> [u8; 32] {
	crate::capability::verifier(capability.as_bytes(), c::GATE_SETTLEMENT_TOKEN_HASH_CONTEXT)
}

pub(in crate::fleet) async fn record_pending(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &[u8],
	pending: Pending<'_>,
) -> Result<(), ParanoidError> {
	let sql = audited_sql!(
		"INSERT INTO {pending} (bucket_key,token_hash,format_version,instance_id) VALUES ($1,$2,{format},$3)",
		pending = &layout.gate_settlements,
		format = &write_format_version()
	);
	tx.exec(
		c::THROTTLER_ACQUIRE_LABEL,
		owned_portable_query(sql)
			.bind_validated(key)
			.bind_validated(settlement_hash(pending.capability).as_slice())
			.bind_validated(pending.instance_id.as_bytes().as_slice()),
	)
	.await?;
	Ok(())
}

pub(in crate::fleet) async fn take_pending(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &[u8],
	capability: &AcquisitionCapability,
) -> Result<bool, ParanoidError> {
	let sql = audited_sql!(
		"WITH locked AS MATERIALIZED (SELECT format_version FROM {pending} WHERE bucket_key OPERATOR(pg_catalog.=) $1 AND token_hash OPERATOR(pg_catalog.=) $2 FOR UPDATE), \
		 removed AS (DELETE FROM {pending} WHERE bucket_key OPERATOR(pg_catalog.=) $1 AND token_hash OPERATOR(pg_catalog.=) $2 AND \
		 EXISTS (SELECT 1 FROM locked WHERE format_version OPERATOR(pg_catalog.>=) 1 AND format_version OPERATOR(pg_catalog.<=) {max_format}) RETURNING 1) SELECT (SELECT format_version FROM locked), EXISTS (SELECT 1 FROM removed)",
		pending = &layout.gate_settlements,
		max_format = &c::MAX_SUPPORTED_FORMAT_VERSION,
	);
	let (format, taken): (Option<i16>, bool) = tx
		.fetch_one_as(
			c::THROTTLER_RECORD_OUTCOME_LABEL,
			owned_portable_query(sql)
				.bind_validated(key)
				.bind_validated(settlement_hash(capability).as_slice()),
		)
		.await?;
	if let Some(format) = format {
		check_row_format_version(format)?
	}
	Ok(taken)
}
