//! Every admission takes a shared lock on the active policy after locking its keys.
//! An activation waits for those admissions, then records one transition time.

use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use primitives_rs::rate_limit::token_bucket::Config;

use crate::db::PgRow;

use crate::ParanoidError;
use crate::contract::constants as c;
use crate::db::audited_sql::PgClockMicrosSql;
use crate::db::bytea::Bytea;
use crate::db::{Database, Tx, Write, owned_portable_query};
use crate::fleet::supervisor::RenewalSchedule;
use crate::fleet::{
	ConcurrencyLimit, PgSemaphore, PgThrottler, SemaphoreKey, ThrottlerKey, ThrottlerSettings,
};
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::PgLayout;
use crate::installation::mode::RuntimeMode;

/// Maximum UTF-8 length of a gate policy name.
pub const MAX_GATE_GROUP_NAME_LEN: usize = 128;

/// One version of the policy shared by a group of resources.
///
/// A higher generation takes effect atomically when the opening transaction
/// commits. A lower generation joins the active policy without changing it.
/// All handles use the active limits on subsequent admissions. The controls
/// (rate, concurrency, circuit) must stay the same, and equal generations
/// require identical shared settings. Hold windows on existing claims remain
/// in force. A probe retains its renewal interval and failure limit, while
/// later probes take all three values from the active policy. To revert
/// settings, open them under a higher generation.
///
/// Rate changes take effect at the activation's database timestamp, including
/// on idle keys. Each change preserves remaining tokens rounded down to the
/// new precision and clamped to the new capacity. A completely expired key
/// starts full. Changing policy does not close an open circuit or invalidate
/// outstanding outcomes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PgGatePolicy<S> {
	/// A stable name across processes and deployments, up to [MAX_GATE_GROUP_NAME_LEN]
	/// non-NUL UTF-8 bytes. Use one group per policy, never one per account.
	pub group: String,
	/// A positive, monotonically increasing number through i64::MAX.
	pub generation: NonZeroU64,
	/// Settings proposed by this binary.
	pub settings: S,
}

impl<S> PgGatePolicy<S> {
	pub(in crate::fleet) fn validate(&self) -> Result<i64, ParanoidError> {
		if self.group.is_empty()
			|| self.group.contains('\0')
			|| self.group.len() > MAX_GATE_GROUP_NAME_LEN
		{
			return Err(ParanoidError::invalid_input(
				"group",
				format!(
					"gate group must contain 1 to {MAX_GATE_GROUP_NAME_LEN} UTF-8 bytes without NUL"
				),
			));
		}
		i64::try_from(self.generation.get()).map_err(|_| {
			ParanoidError::invalid_input("generation", "gate generation exceeds i64::MAX")
		})
	}
}

/// A policy shared by independently limited semaphore or throttler keys.
/// Resource keys must be unique within the primitive, including across groups.
/// Reusing a live resource under a different policy fails.
#[derive(Clone)]
pub struct PgGateGroup<S> {
	pub(crate) settlements: Arc<super::settlements::LocalSettlements>,
	pub(crate) ctx: Arc<RuntimeContext>,
	pub(crate) policy: Arc<PgGatePolicy<S>>,
}

impl PgGateGroup<ThrottlerSettings> {
	/// Selects a resource without a database call. Keep its opaque key stable,
	/// including across the V1 upgrade.
	pub fn for_key(&self, key: ThrottlerKey) -> PgThrottler {
		PgThrottler::new(self.clone(), key)
	}
}

impl PgGateGroup<ConcurrencyLimit> {
	/// Selects a resource without a database call.
	pub fn for_key(&self, key: SemaphoreKey) -> PgSemaphore {
		PgSemaphore::new(self.clone(), key)
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CircuitLimits {
	pub threshold: i32,
	pub recovery_micros: i64,
	pub renewal: RenewalSchedule,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Controls {
	pub kind: i16,
	pub rate: Option<Config>,
	pub concurrency: Option<ConcurrencyLimit>,
	pub circuit: Option<CircuitLimits>,
}

impl From<ThrottlerSettings> for Controls {
	fn from(settings: ThrottlerSettings) -> Self {
		Self {
			kind: c::GATE_KIND_THROTTLER,
			rate: settings.rate().map(|rate| rate.0),
			concurrency: settings.concurrency(),
			circuit: settings.circuit().map(|circuit| CircuitLimits {
				threshold: circuit.failure_threshold() as i32,
				recovery_micros: circuit.open_duration_micros(),
				renewal: RenewalSchedule {
					window: Duration::from_micros(circuit.probe_max_hold_micros().cast_unsigned()),
					heartbeat_interval: circuit.probe_heartbeat_interval,
					max_consecutive_failures: circuit.max_consecutive_renewal_failures,
				},
			}),
		}
	}
}

impl From<ConcurrencyLimit> for Controls {
	fn from(limit: ConcurrencyLimit) -> Self {
		Self {
			kind: c::GATE_KIND_SEMAPHORE,
			rate: None,
			concurrency: Some(limit),
			circuit: None,
		}
	}
}

impl Controls {
	// V1 stores the limits, but not the owner's local renewal schedule.
	pub fn same_v1_limits(self, other: Self) -> bool {
		let circuit_limits = |c: CircuitLimits| (c.threshold, c.recovery_micros, c.renewal.window);
		self.kind == other.kind
			&& self.rate == other.rate
			&& self.concurrency == other.concurrency
			&& self.circuit.map(circuit_limits) == other.circuit.map(circuit_limits)
	}

	pub fn same_controls(self, other: Self) -> bool {
		self.kind == other.kind
			&& self.rate.is_some() == other.rate.is_some()
			&& self.concurrency.is_some() == other.concurrency.is_some()
			&& self.circuit.is_some() == other.circuit.is_some()
	}
}

pub(in crate::fleet) fn mismatch() -> ParanoidError {
	ParanoidError::config_mismatch(
		"gate policy has different controls or conflicting settings for the same version",
	)
}

pub(in crate::fleet) fn invalid_activity() -> ParanoidError {
	ParanoidError::invalid_state("invalid or missing gate activity or policy history")
}

pub(in crate::fleet) fn decode_rate(
	capacity: Option<i32>,
	refill: Option<i32>,
	interval: Option<Bytea>,
) -> Result<Option<Config>, ParanoidError> {
	match (capacity, refill, interval) {
		(None, None, None) => Ok(None),
		(Some(capacity), Some(refill), Some(Bytea(bytes))) => {
			let rate = crate::fleet::RateLimit {
				capacity: capacity.try_into().map_err(|_| invalid_activity())?,
				tokens_per_interval: refill.try_into().map_err(|_| invalid_activity())?,
				interval: primitives_rs::time::duration_from_nanos_u128(
					super::decode_u128_be(&bytes).ok_or_else(invalid_activity)?,
				)
				.map_err(|_| invalid_activity())?,
			};
			Ok(Some(rate.bucket().map_err(|_| invalid_activity())?))
		}
		_ => Err(invalid_activity()),
	}
}

pub(in crate::fleet) struct StoredPolicy {
	format: i16,
	kind: i16,
	generation: i64,
	activated: i64,
	capacity: Option<i32>,
	refill: Option<i32>,
	interval: Option<Bytea>,
	slots: Option<i32>,
	hold: Option<i64>,
	threshold: Option<i32>,
	recovery: Option<i64>,
	probe: Option<i64>,
	heartbeat_nanos: Option<Bytea>,
	renewal_failures: Option<i64>,
}

impl StoredPolicy {
	pub const WIDTH: usize = 14;
	pub fn read(row: &PgRow, offset: usize) -> Result<Self, crate::db::DriverError> {
		Ok(Self {
			format: row.try_get(offset)?,
			kind: row.try_get(offset + 1)?,
			generation: row.try_get(offset + 2)?,
			activated: row.try_get(offset + 3)?,
			capacity: row.try_get(offset + 4)?,
			refill: row.try_get(offset + 5)?,
			interval: row.try_get(offset + 6)?,
			slots: row.try_get(offset + 7)?,
			hold: row.try_get(offset + 8)?,
			threshold: row.try_get(offset + 9)?,
			recovery: row.try_get(offset + 10)?,
			probe: row.try_get(offset + 11)?,
			heartbeat_nanos: row.try_get(offset + 12)?,
			renewal_failures: row.try_get(offset + 13)?,
		})
	}
	pub fn decode(self) -> Result<Version, ParanoidError> {
		check_row_format_version(self.format)?;
		let concurrency = match (self.slots, self.hold) {
			(None, None) => None,
			(Some(cap), Some(hold)) if cap > 0 && hold > 0 => Some(
				ConcurrencyLimit::new(cap as u32, Duration::from_micros(hold as u64))
					.map_err(|_| invalid_activity())?,
			),
			_ => return Err(invalid_activity()),
		};
		let circuit = match (
			self.threshold,
			self.recovery,
			self.probe,
			self.heartbeat_nanos,
			self.renewal_failures,
		) {
			(None, None, None, None, None) => None,
			(
				Some(threshold),
				Some(recovery_micros),
				Some(probe_micros),
				Some(Bytea(nanos)),
				Some(failures),
			) if threshold > 0 && recovery_micros > 0 && probe_micros > 0 => {
				let window = Duration::from_micros(probe_micros.cast_unsigned());
				let heartbeat_interval = primitives_rs::time::duration_from_nanos_u128(
					super::decode_u128_be(&nanos).ok_or_else(invalid_activity)?,
				)
				.map_err(|_| invalid_activity())?;
				if heartbeat_interval.is_zero()
					|| heartbeat_interval >= window
					|| window > crate::fleet::MAX_SETTINGS_DURATION
					|| Duration::from_micros(recovery_micros.cast_unsigned())
						> crate::fleet::MAX_SETTINGS_DURATION
				{
					return Err(invalid_activity());
				}
				Some(CircuitLimits {
					threshold,
					recovery_micros,
					renewal: RenewalSchedule {
						window,
						heartbeat_interval,
						max_consecutive_failures: u32::try_from(failures)
							.ok()
							.and_then(std::num::NonZeroU32::new)
							.ok_or_else(invalid_activity)?,
					},
				})
			}
			_ => return Err(invalid_activity()),
		};
		Ok(Version {
			generation: self.generation,
			activated: self.activated,
			controls: Controls {
				kind: self.kind,
				rate: decode_rate(self.capacity, self.refill, self.interval)?,
				concurrency,
				circuit,
			},
		})
	}
}

impl crate::db::FromRow for StoredPolicy {
	fn from_row(row: &PgRow) -> Result<Self, crate::db::DriverError> {
		Self::read(row, 0)
	}
}

#[derive(Clone, Copy)]
pub(in crate::fleet) struct Version {
	pub generation: i64,
	pub activated: i64,
	pub controls: Controls,
}

pub(crate) async fn open_group<S: Copy + Into<Controls>>(
	ctx: Arc<RuntimeContext>,
	settlements: Arc<super::settlements::LocalSettlements>,
	database: impl Database<Write>,
	policy: PgGatePolicy<S>,
) -> Result<PgGateGroup<S>, ParanoidError> {
	let generation = policy.validate()?;
	let controls = policy.settings.into();
	activate(&ctx, database, &policy.group, generation, controls).await?;
	Ok(PgGateGroup {
		ctx,
		settlements,
		policy: Arc::new(policy),
	})
}

pub(in crate::fleet) async fn activate(
	ctx: &RuntimeContext,
	database: impl Database<Write>,
	group: &str,
	generation: i64,
	controls: Controls,
) -> Result<(), ParanoidError> {
	let _work = ctx
		.lifecycle
		.enter_work()
		.ok_or_else(ParanoidError::runtime_stopped)?;
	ctx.write(database, c::GATE_OPEN_POLICY_LABEL, async |tx| {
		let coexisting = tx.storage_mode() == RuntimeMode::V1Coexisting;
		if controls.kind == c::GATE_KIND_SEMAPHORE {
			tx.storage_mode().require_v2_storage()?;
		}
		if controls.kind == c::GATE_KIND_THROTTLER && coexisting {
			use crate::upgrade::from_v1::throttler;
			throttler::validate_concurrency(controls.concurrency)?;
			if let Some(rate) = controls.rate {
				throttler::validate_rate(rate)?;
			}
		}
		activate_locked(tx, &ctx.layout, group, generation, controls, coexisting).await
	})
	.await
}

async fn activate_locked(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	group: &str,
	generation: i64,
	controls: Controls,
	coexisting: bool,
) -> Result<(), ParanoidError> {
	let label = c::GATE_OPEN_POLICY_LABEL;
	loop {
		let select = audited_sql!(
			"SELECT format_version, kind, generation, activated_at, capacity, tokens_per_interval, interval_nanos, \
			 concurrency_capacity, concurrency_max_hold_micros, circuit_failure_threshold, circuit_open_duration_micros, \
			 circuit_probe_max_hold_micros, circuit_probe_heartbeat_nanos, circuit_probe_failure_limit FROM {policies} \
			 WHERE group_name OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" AND superseded_at IS NULL FOR UPDATE",
			policies = &layout.gate_policies,
		);
		let stored = tx
			.fetch_optional_as::<StoredPolicy>(
				label,
				owned_portable_query(select).bind_validated(group),
			)
			.await?
			.map(StoredPolicy::decode)
			.transpose()?;
		if let Some(existing) = stored {
			if !controls.same_controls(existing.controls)
				|| (generation == existing.generation && controls != existing.controls)
			{
				return Err(mismatch());
			}
			if coexisting
				&& controls.kind == c::GATE_KIND_THROTTLER
				&& !controls.same_v1_limits(existing.controls)
			{
				return Err(ParanoidError::precondition_failed(
					"throttler settings cannot change while V1 can charge the same keys",
				));
			}
			if generation <= existing.generation {
				return Ok(());
			}
		}
		// The unique partial index arbitrates first opens at different generations.
		// A concurrent upgrade can also remove the old head during the SELECT's
		// lock wait. A conflict requires a new snapshot, never a blind overwrite.
		let insert = audited_sql!(
			"WITH retired AS (UPDATE {policies} SET superseded_at = GREATEST(activated_at, {clock}) \
			  WHERE group_name OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" AND generation OPERATOR(pg_catalog.=) $14 \
			  AND superseded_at IS NULL RETURNING superseded_at) \
			 INSERT INTO {policies} (group_name, generation, format_version, kind, capacity, tokens_per_interval, interval_nanos, \
			  concurrency_capacity, concurrency_max_hold_micros, circuit_failure_threshold, circuit_open_duration_micros, \
			  circuit_probe_max_hold_micros, circuit_probe_heartbeat_nanos, circuit_probe_failure_limit, activated_at) \
			 SELECT $1, $2, {format}, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, COALESCE((SELECT superseded_at FROM retired), {clock}) \
			 ON CONFLICT DO NOTHING",
			policies = &layout.gate_policies,
			clock = &PgClockMicrosSql,
			format = &write_format_version(),
		);
		let heartbeat = controls
			.circuit
			.map(|c| c.renewal.heartbeat_interval.as_nanos().to_be_bytes());
		let interval = controls
			.rate
			.map(|r| r.refill_period.as_nanos().to_be_bytes());
		let result = tx
			.exec(
				label,
				owned_portable_query(insert)
					.bind_validated(group)
					.bind_validated(generation)
					.bind_validated(controls.kind)
					.bind_validated(controls.rate.map(|r| r.capacity.get() as i32))
					.bind_validated(controls.rate.map(|r| r.refill_tokens.get() as i32))
					.bind_validated(interval.as_ref().map(|bytes| bytes.as_slice()))
					.bind_validated(controls.concurrency.map(ConcurrencyLimit::capacity_i32))
					.bind_validated(controls.concurrency.map(ConcurrencyLimit::max_hold_micros))
					.bind_validated(controls.circuit.map(|c| c.threshold))
					.bind_validated(controls.circuit.map(|c| c.recovery_micros))
					.bind_validated(
						controls
							.circuit
							.map(|c| c.renewal.window.as_micros() as i64),
					)
					.bind_validated(heartbeat.as_ref().map(|bytes| bytes.as_slice()))
					.bind_validated(
						controls
							.circuit
							.map(|c| i64::from(c.renewal.max_consecutive_failures.get())),
					)
					.bind_validated(stored.map(|old| old.generation)),
			)
			.await?;
		if result.rows_affected() == 1 {
			return Ok(());
		}
	}
}

impl<S> PgGatePolicy<S> {
	pub(in crate::fleet) fn resource<'a>(&'a self, key: &'a str) -> super::activity::Resource<'a>
	where
		S: Copy + Into<Controls>,
	{
		super::activity::Resource {
			group: &self.group,
			key: key.as_bytes(),
			generation: self.generation.get() as i64,
			controls: self.settings.into(),
		}
	}
}
