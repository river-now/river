//! Distributed rate limiter, concurrency limiter, and circuit breaker backed directly by
//! `paranoid_gates` (`GATE_KIND_THROTTLER`) and `paranoid_gate_permits`.
//!
//! - In steady state, rate and circuit denials lock the gate without updating its state.
//! - Rate tokens use exact `u128` arithmetic via [`primitives_rs::rate_limit::token_bucket`]
//!   persisted in `rate_credit_units` and `rate_refilled_at` with zero floating-point drift.
//! - Concurrency slots grow dynamically up to `capacity` (`1..=i32::MAX`) and are authorized
//!   strictly by private 32-byte capability tokens with domain-separated verifiers at rest.
//! - Half-open circuit probes are authorized strictly by a private 32-byte probe token hashed in
//!   `probe_token_hash`, renewed and finalized through [`TaskSupervisor`].

use std::fmt;
use std::future::Future;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use sqlx::Row;
use tokio::time::Instant;

use crate::contract::constants as c;
use crate::db::audited_sql::{PgClockMicrosSql, PgStatementMicrosSql};
use crate::db::bytea::Bytea;
use crate::db::{
	Database, DatabaseError, Read, TransactionFailure, Tx, Write, owned_portable_query,
};
use crate::error::ParanoidError;
use crate::fleet::acquisition_capability::AcquisitionCapability;
use crate::fleet::gates::{
	ThrottlerRateCharge, acquire_gate_permit_v2, charge_throttler_token_bucket, decode_u128_be,
	full_throttler_credit_units_be, hash_gate_probe_token, release_gate_permit_v2,
	throttler_available_tokens,
};
use crate::fleet::lease::HolderId;
use crate::fleet::supervisor::{
	AcquireAttempt, AcquireWaitPolicy, ActiveClaimGuard, ClaimBackend, ClaimContext,
	ClaimFinalizeSettlement, ClaimHold, ClaimRenewalPolicy, OwnedClaim, RunUntilStoppedResult,
	SingleAcquireOutcome, TaskSupervisor, TryRunResult, WaitingAcquireOutcome,
};
use crate::fleet::{ClaimRelease, PgAcquireRetryInterval, ThrottlerKey};
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::PgLayout;
use crate::invalid_input::InvalidInputError;
use crate::upgrade::from_v1::throttler::{
	V1ThrottlerAcquireOutcome, V1ThrottlerMutationOutcome, V1ThrottlerStatusOutcome,
	acquire_throttler_in_v1, fetch_throttler_status_in_v1, finalize_throttler_in_v1,
	lazy_migrate_throttler, read_v1_throttler_status_for_migrating, renew_throttler_probe_in_v1,
	reset_throttler_in_v1, set_throttler_circuit_manual_in_v1,
};

pub(crate) mod model;
pub(crate) mod settings;

pub(crate) use model::ThrottlerTaskOutcome;
pub use model::{
	CircuitState, ThrottlerDenial, ThrottlerSettlement, ThrottlerStatus, ThrottlerTaskResult,
};
pub use settings::{ThrottlerCircuitSettings, ThrottlerSettings};

/// One distributed Throttler backed by `paranoid_gates` and `paranoid_gate_permits`.
///
/// A run does not interrupt its task when its concurrency slot or probe reservation ends, so
/// tasks must remain safe to overlap if they outlast their hold window. Consumed rate tokens are
/// never refunded.
#[derive(Clone)]
pub struct PgThrottler {
	ctx: Arc<RuntimeContext>,
	key: ThrottlerKey,
	settings: ThrottlerSettings,
	rate_limit_cost: NonZeroU32,
}

impl PgThrottler {
	pub(crate) fn new(
		ctx: Arc<RuntimeContext>,
		key: ThrottlerKey,
		settings: ThrottlerSettings,
	) -> Self {
		Self {
			ctx,
			key,
			settings,
			rate_limit_cost: NonZeroU32::MIN,
		}
	}

	/// Sets the number of rate-limit tokens that each permitted run consumes atomically.
	///
	/// Fails with [`InvalidInputError`] when this handle has no rate limit or when `cost` exceeds
	/// the configured capacity.
	pub fn with_rate_limit_cost(mut self, cost: NonZeroU32) -> Result<Self, InvalidInputError> {
		if self
			.settings
			.rate()
			.is_none_or(|rate| cost.get() > rate.capacity())
		{
			return Err(InvalidInputError::new(
				"rate_limit_cost",
				"rate-limit cost requires a rate limit with sufficient capacity",
			));
		}
		self.rate_limit_cost = cost;
		Ok(self)
	}

	/// Returns the rate-limit token cost of each run through this handle.
	pub fn rate_limit_cost(&self) -> NonZeroU32 {
		self.rate_limit_cost
	}

	/// Returns the Throttler's key.
	pub fn key(&self) -> &ThrottlerKey {
		&self.key
	}

	/// Returns the shared limits and local probe renewal policy.
	pub fn settings(&self) -> &ThrottlerSettings {
		&self.settings
	}

	/// Reads the Throttler's current rate tokens, live concurrency slots, and circuit state in
	/// one SQL query. An absent Throttler reads as unused and is not created.
	pub async fn fetch_status(
		&self,
		database: impl Database<Read>,
	) -> Result<ThrottlerStatus, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let ctx = &self.ctx;
		let key = &self.key;
		let settings = self.settings;
		ctx.read(database, c::THROTTLER_FETCH_STATUS_LABEL, async |tx| {
			if let Some(outcome) =
				fetch_throttler_status_in_v1(tx, ctx, key.as_str(), settings).await?
			{
				return convert_v1_throttler_status(outcome);
			}
			if let Some(outcome) =
				read_v1_throttler_status_for_migrating(tx, ctx, key.as_str(), settings).await?
			{
				return convert_v1_throttler_status(outcome);
			}
			let v2_status = fetch_status_v2_optional(tx, &ctx.layout, key, settings).await?;
			if let Some(status) = v2_status {
				return Ok(status);
			}
			let rate_cap = settings.rate().map_or(0, |r| r.capacity());
			Ok(ThrottlerStatus {
				available_tokens: f64::from(rate_cap),
				available_whole_tokens: u64::from(rate_cap),
				rate_capacity: f64::from(rate_cap),
				current_concurrency: 0,
				concurrency_capacity: settings.concurrency().map_or(0, |c| c.capacity()),
				circuit_state: CircuitState::Closed,
				consecutive_failures: 0,
			})
		})
		.await
	}

	/// Resets the Throttler to unused: full rate tokens, no held concurrency slots, and a closed
	/// circuit with zero consecutive failures. Stored settings remain unchanged.
	pub async fn reset(&self, database: impl Database<Write>) -> Result<(), ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let ctx = &self.ctx;
		let key = &self.key;
		let settings = self.settings;
		ctx.write(database, c::THROTTLER_RELEASE_LABEL, async |tx| {
			if let Some(outcome) = reset_throttler_in_v1(tx, ctx, key.as_str(), settings).await? {
				return match outcome {
					V1ThrottlerMutationOutcome::Applied => Ok(()),
					V1ThrottlerMutationOutcome::SettingsMismatch => {
						Err(throttler_settings_mismatch())
					}
				};
			}
			lazy_migrate_throttler(tx, ctx, key.as_str()).await?;
			reset_throttler_v2(tx, &ctx.layout, key, settings).await
		})
		.await
	}

	/// Opens the Throttler's circuit. Fails with
	/// [`ParanoidErrorKind::InvalidState`](crate::ParanoidErrorKind::InvalidState) without database
	/// work when these settings have no circuit breaker.
	pub async fn open_circuit(&self, database: impl Database<Write>) -> Result<(), ParanoidError> {
		let Some(circuit) = self.settings.circuit() else {
			return Err(ParanoidError::invalid_state(
				"throttler has no circuit breaker configured",
			));
		};
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let ctx = &self.ctx;
		let key = &self.key;
		let settings = self.settings;
		ctx.write(database, c::THROTTLER_RECORD_OUTCOME_LABEL, async |tx| {
			if let Some(outcome) = set_throttler_circuit_manual_in_v1(
				tx,
				ctx,
				key.as_str(),
				settings,
				circuit.failure_threshold(),
				true,
			)
			.await?
			{
				return match outcome {
					V1ThrottlerMutationOutcome::Applied => Ok(()),
					V1ThrottlerMutationOutcome::SettingsMismatch => {
						Err(throttler_settings_mismatch())
					}
				};
			}
			lazy_migrate_throttler(tx, ctx, key.as_str()).await?;
			set_circuit_manual_v2(
				tx,
				&ctx.layout,
				key,
				settings,
				circuit.failure_threshold(),
				true,
			)
			.await
		})
		.await
	}

	/// Closes the Throttler's circuit. Fails with
	/// [`ParanoidErrorKind::InvalidState`](crate::ParanoidErrorKind::InvalidState) without database
	/// work when these settings have no circuit breaker.
	pub async fn close_circuit(&self, database: impl Database<Write>) -> Result<(), ParanoidError> {
		let Some(circuit) = self.settings.circuit() else {
			return Err(ParanoidError::invalid_state(
				"throttler has no circuit breaker configured",
			));
		};
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let ctx = &self.ctx;
		let key = &self.key;
		let settings = self.settings;
		ctx.write(database, c::THROTTLER_RECORD_OUTCOME_LABEL, async |tx| {
			if let Some(outcome) = set_throttler_circuit_manual_in_v1(
				tx,
				ctx,
				key.as_str(),
				settings,
				circuit.failure_threshold(),
				false,
			)
			.await?
			{
				return match outcome {
					V1ThrottlerMutationOutcome::Applied => Ok(()),
					V1ThrottlerMutationOutcome::SettingsMismatch => {
						Err(throttler_settings_mismatch())
					}
				};
			}
			lazy_migrate_throttler(tx, ctx, key.as_str()).await?;
			set_circuit_manual_v2(
				tx,
				&ctx.layout,
				key,
				settings,
				circuit.failure_threshold(),
				false,
			)
			.await
		})
		.await
	}

	/// Runs `task_fn` when the Throttler permits it, records the task's outcome, and releases
	/// the permit. A denied run returns without waiting. If a reset, manual change,
	/// or recovery supersedes the circuit that admitted the task, Paranoid returns
	/// the task result with `ClaimHold::Lost` and ignores the stale circuit outcome.
	pub fn try_run_task<T, E, TaskFn>(
		&self,
		task_fn: TaskFn,
	) -> impl Future<
		Output = Result<TryRunResult<ThrottlerTaskResult<T, E>, ThrottlerDenial>, ParanoidError>,
	>
	where
		TaskFn: AsyncFnOnce(ClaimContext) -> Result<T, E>,
	{
		let supervisor = self.supervisor();
		let has_circuit = self.settings.circuit().is_some();
		let task_fn = Box::new(task_fn);
		async move {
			match supervisor.acquire_once().await? {
				SingleAcquireOutcome::Acquired(guard) => Ok(TryRunResult::Ran(
					run_throttled(guard, task_fn, has_circuit).await?,
				)),
				SingleAcquireOutcome::Busy { detail } => Ok(TryRunResult::Busy(detail)),
				SingleAcquireOutcome::Rejected(never) => match never {},
			}
		}
	}

	/// Waits until the Throttler permits a run, then runs `task_fn`, records the task's outcome,
	/// and releases the permit.
	pub fn run_task<T, E, TaskFn>(
		&self,
		retry_interval: PgAcquireRetryInterval,
		task_fn: TaskFn,
	) -> impl Future<Output = Result<ThrottlerTaskResult<T, E>, ParanoidError>>
	where
		TaskFn: AsyncFnOnce(ClaimContext) -> Result<T, E>,
	{
		let supervisor = self.supervisor();
		let has_circuit = self.settings.circuit().is_some();
		let policy = AcquireWaitPolicy::FixedWithHint {
			interval: retry_interval,
		};
		let task_fn = Box::new(task_fn);
		async move {
			match supervisor.acquire_waiting(policy).await? {
				WaitingAcquireOutcome::Acquired(guard) => {
					run_throttled(guard, task_fn, has_circuit).await
				}
				WaitingAcquireOutcome::Rejected(never) => match never {},
				WaitingAcquireOutcome::Stopped => unreachable!("waiting without a stop signal"),
			}
		}
	}

	/// Waits until the Throttler permits a run or `stop_signal` resolves, then runs `task_fn`,
	/// records the task's outcome, and releases the permit.
	pub fn run_task_until_stopped<T, E, StopSignal, TaskFn>(
		&self,
		retry_interval: PgAcquireRetryInterval,
		stop_signal: StopSignal,
		task_fn: TaskFn,
	) -> impl Future<Output = Result<RunUntilStoppedResult<ThrottlerTaskResult<T, E>>, ParanoidError>>
	where
		StopSignal: Future<Output = ()>,
		TaskFn: AsyncFnOnce(ClaimContext) -> Result<T, E>,
	{
		let supervisor = self.supervisor();
		let has_circuit = self.settings.circuit().is_some();
		let policy = AcquireWaitPolicy::FixedWithHint {
			interval: retry_interval,
		};
		let task_fn = Box::new(task_fn);
		async move {
			match supervisor
				.acquire_until_stopped(policy, stop_signal)
				.await?
			{
				WaitingAcquireOutcome::Acquired(guard) => Ok(RunUntilStoppedResult::Ran(
					run_throttled(guard, task_fn, has_circuit).await?,
				)),
				WaitingAcquireOutcome::Rejected(never) => match never {},
				WaitingAcquireOutcome::Stopped => Ok(RunUntilStoppedResult::Stopped),
			}
		}
	}

	fn supervisor(&self) -> TaskSupervisor<ThrottlerClaimBackend> {
		TaskSupervisor::new(
			ThrottlerClaimBackend {
				ctx: Arc::clone(&self.ctx),
				key: self.key.clone(),
				settings: self.settings,
				rate_limit_cost: self.rate_limit_cost,
			},
			Arc::clone(&self.ctx.lifecycle),
		)
	}
}

impl fmt::Debug for PgThrottler {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgThrottler")
			.field("key", &self.key)
			.finish_non_exhaustive()
	}
}

async fn run_throttled<T, E, TaskFn>(
	guard: ActiveClaimGuard<ThrottlerClaimBackend>,
	task_fn: Box<TaskFn>,
	has_circuit: bool,
) -> Result<ThrottlerTaskResult<T, E>, ParanoidError>
where
	TaskFn: AsyncFnOnce(ClaimContext) -> Result<T, E>,
{
	let ctx = guard.context(|_| ()).await?;
	let task = Box::pin((*task_fn)(ctx)).await;
	let outcome = match &task {
		Ok(_) => ThrottlerTaskOutcome::Succeeded,
		Err(_) => ThrottlerTaskOutcome::Failed,
	};
	let (was_lost, release, settlement) = match guard.finalize_and_release(outcome, false).await {
		ClaimFinalizeSettlement::Finalized { was_lost, output } => {
			let settlement = if has_circuit {
				ThrottlerSettlement::Recorded
			} else {
				ThrottlerSettlement::NoCircuit
			};
			(was_lost, output, settlement)
		}
		ClaimFinalizeSettlement::ClaimLost { release } => {
			(true, release, ThrottlerSettlement::Superseded)
		}
		ClaimFinalizeSettlement::FinalizeFailed {
			error,
			was_lost,
			release,
		} => {
			let settlement = if error.commit_outcome_is_unknown() {
				ThrottlerSettlement::CommitUnknown(error)
			} else {
				ThrottlerSettlement::Failed(error)
			};
			(was_lost, release, settlement)
		}
	};
	Ok(ThrottlerTaskResult {
		task,
		hold: ClaimHold::from_settlement(was_lost, release),
		release,
		settlement,
	})
}

/// Circuit authority and slot authority can expire independently. An older
/// task can still report its result after a newer task reuses its slot.
pub(crate) enum ThrottlerFinalization {
	Complete,
	SlotLost,
	CircuitLost,
}

struct AcquiredSlot {
	slot_index: i32,
	capability: AcquisitionCapability,
	usable_until: Instant,
}

struct AcquiredProbe {
	token: AcquisitionCapability,
	usable_until: Instant,
}

pub(crate) enum CircuitGrant<P> {
	Disabled,
	Closed([u8; 32]),
	Probe(P),
}

impl<P> CircuitGrant<P> {
	fn probe(&self) -> Option<&P> {
		match self {
			Self::Probe(probe) => Some(probe),
			_ => None,
		}
	}
}

struct ThrottlerClaim {
	slot: Option<AcquiredSlot>,
	circuit: CircuitGrant<AcquiredProbe>,
}

impl OwnedClaim for ThrottlerClaim {
	fn usable_until(&self) -> Option<Instant> {
		match (&self.slot, self.circuit.probe()) {
			(Some(slot), Some(probe)) => Some(slot.usable_until.min(probe.usable_until)),
			(Some(slot), None) => Some(slot.usable_until),
			(None, Some(probe)) => Some(probe.usable_until),
			(None, None) => None,
		}
	}
}

struct ThrottlerClaimBackend {
	ctx: Arc<RuntimeContext>,
	key: ThrottlerKey,
	settings: ThrottlerSettings,
	rate_limit_cost: NonZeroU32,
}

impl ClaimBackend for ThrottlerClaimBackend {
	type Claim = ThrottlerClaim;
	type BusyDetail = ThrottlerDenial;
	type RejectReason = std::convert::Infallible;
	type FinalizeInput = ThrottlerTaskOutcome;
	type FinalizeOutput = ClaimRelease;

	fn renewal_policy(&self, claim: &Self::Claim) -> ClaimRenewalPolicy {
		if claim.circuit.probe().is_some() {
			let circuit = self.settings.circuit().expect("a probe requires a circuit");
			return ClaimRenewalPolicy::Renew {
				heartbeat_interval: circuit.probe_heartbeat_interval,
				max_consecutive_failures: circuit.max_consecutive_renewal_failures,
			};
		}
		ClaimRenewalPolicy::NoRenewal
	}

	fn acquisition(&self) -> (&crate::db::Pool<Write>, &'static str) {
		(&self.ctx.app_pool, c::THROTTLER_ACQUIRE_LABEL)
	}

	async fn try_acquire(
		&self,
		tx: &mut Tx<'_, Write>,
	) -> Result<AcquireAttempt<Self::Claim, Self::BusyDetail, Self::RejectReason>, ParanoidError>
	{
		let holder_id =
			if self.settings.concurrency().is_some() || self.settings.circuit().is_some() {
				Some(crate::fleet::HolderPrefix::generate_holder_id_for_prefix(
					&self.ctx.holder_prefix,
				)?)
			} else {
				None
			};
		let slot_capability = if self.settings.concurrency().is_some() {
			Some(AcquisitionCapability::generate()?)
		} else {
			None
		};
		let probe_capability = if self.settings.circuit().is_some() {
			Some(AcquisitionCapability::generate()?)
		} else {
			None
		};
		let slot_deadline = self
			.settings
			.concurrency()
			.map(|limit| {
				crate::invalid_input::local_deadline("max_hold_duration", limit.max_hold_duration())
			})
			.transpose()?;
		let probe_deadline = self
			.settings
			.circuit()
			.map(|settings| {
				crate::invalid_input::local_deadline("probe_window", settings.probe_window())
			})
			.transpose()?;
		let ctx = &self.ctx;
		let key = &self.key;
		let settings = self.settings;
		let cost = self.rate_limit_cost;
		let layout = &ctx.layout;
		let holder_ref = holder_id.as_ref();
		let slot_cap_ref = slot_capability.as_ref();
		let probe_cap_ref = probe_capability.as_ref();

		let sql_outcome = ctx
			.write(tx, c::THROTTLER_ACQUIRE_LABEL, async |tx| {
				if let Some(outcome) = acquire_throttler_in_v1(
					tx,
					ctx,
					key.as_str(),
					settings,
					cost,
					holder_ref.map(HolderId::as_str),
					slot_cap_ref.map(AcquisitionCapability::as_bytes),
					probe_cap_ref.map(AcquisitionCapability::as_bytes),
				)
				.await?
				{
					return match outcome {
						V1ThrottlerAcquireOutcome::Acquired {
							slot_index,
							circuit,
						} => Ok(ThrottlerAcquireSqlOutcome::Acquired {
							slot_index,
							circuit,
						}),
						V1ThrottlerAcquireOutcome::Throttled { retry_after } => {
							Ok(ThrottlerAcquireSqlOutcome::Throttled { retry_after })
						}
						V1ThrottlerAcquireOutcome::CircuitOpen => {
							Ok(ThrottlerAcquireSqlOutcome::CircuitOpen)
						}
						V1ThrottlerAcquireOutcome::SettingsMismatch => {
							Err(throttler_settings_mismatch())
						}
					};
				}
				lazy_migrate_throttler(tx, ctx, key.as_str()).await?;
				acquire_throttler_v2(
					tx,
					layout,
					key,
					settings,
					cost,
					holder_ref,
					slot_cap_ref,
					probe_cap_ref,
				)
				.await
			})
			.await?;

		Ok(match sql_outcome {
			ThrottlerAcquireSqlOutcome::Acquired {
				slot_index,
				circuit,
			} => {
				let slot = match (slot_index, slot_capability, slot_deadline) {
					(Some(slot_index), Some(capability), Some(usable_until)) => {
						Some(AcquiredSlot {
							slot_index,
							capability,
							usable_until,
						})
					}
					_ => None,
				};
				let circuit = match circuit {
					CircuitGrant::Disabled => CircuitGrant::Disabled,
					CircuitGrant::Closed(epoch) => CircuitGrant::Closed(epoch),
					CircuitGrant::Probe(()) => {
						let token = probe_capability.expect("a probe requires a capability");

						CircuitGrant::Probe(AcquiredProbe {
							token,
							usable_until: probe_deadline.expect("a probe requires a circuit"),
						})
					}
				};
				AcquireAttempt::Acquired(ThrottlerClaim { slot, circuit })
			}
			ThrottlerAcquireSqlOutcome::Throttled { retry_after } => AcquireAttempt::Busy {
				retry_after_hint: retry_after,
				detail: ThrottlerDenial::Throttled { retry_after },
			},
			ThrottlerAcquireSqlOutcome::CircuitOpen => AcquireAttempt::Busy {
				retry_after_hint: None,
				detail: ThrottlerDenial::CircuitOpen,
			},
		})
	}

	async fn try_renew(&self, claim: &Self::Claim) -> Result<Option<Self::Claim>, ParanoidError> {
		let Some(probe) = claim.circuit.probe() else {
			return Ok(None);
		};
		let Some(circuit) = self.settings.circuit() else {
			return Ok(None);
		};
		let next_token = AcquisitionCapability::generate()?;
		let probe_usable_until =
			crate::invalid_input::local_deadline("probe_window", circuit.probe_window())?;
		let ctx = &self.ctx;
		let key = &self.key;
		let settings = self.settings;
		let layout = &ctx.layout;
		let current_bytes = probe.token.as_bytes();
		let next_bytes = next_token.as_bytes();
		let probe_max_hold_micros = circuit.probe_max_hold_micros();

		let renewed = ctx
			.write(&ctx.background_pool, c::THROTTLER_RENEW_LABEL, async |tx| {
				if let Some(renewed) = renew_throttler_probe_in_v1(
					tx,
					ctx,
					key.as_str(),
					settings,
					current_bytes,
					next_bytes,
					probe_max_hold_micros,
				)
				.await?
				{
					return Ok(renewed);
				}
				lazy_migrate_throttler(tx, ctx, key.as_str()).await?;
				renew_probe_v2(
					tx,
					layout,
					key,
					current_bytes,
					next_bytes,
					probe_max_hold_micros,
				)
				.await
			})
			.await?;

		if !renewed {
			return Ok(None);
		}
		let slot = claim.slot.as_ref().map(|s| AcquiredSlot {
			slot_index: s.slot_index,
			capability: s.capability.clone(),
			usable_until: s.usable_until,
		});

		Ok(Some(ThrottlerClaim {
			slot,
			circuit: CircuitGrant::Probe(AcquiredProbe {
				token: next_token,
				usable_until: probe_usable_until,
			}),
		}))
	}

	async fn release(&self, claim: &Self::Claim) -> Result<bool, ParanoidError> {
		if claim.slot.is_none() && claim.circuit.probe().is_none() {
			return Ok(true);
		}
		self.finalize_and_release(claim, ThrottlerTaskOutcome::NotExecuted)
			.await
			.map(|release_result| release_result == Some(ClaimRelease::Released))
	}

	async fn finalize_and_release(
		&self,
		claim: &Self::Claim,
		outcome: Self::FinalizeInput,
	) -> Result<Option<Self::FinalizeOutput>, ParanoidError> {
		let needs_circuit_write = match (self.settings.circuit(), claim.circuit.probe(), outcome) {
			(None, _, _) => false,
			(Some(_), None, ThrottlerTaskOutcome::NotExecuted) => false,
			(Some(_), _, _) => true,
		};
		if claim.slot.is_none() && !needs_circuit_write {
			return Ok(Some(ClaimRelease::Released));
		}
		let ctx = &self.ctx;
		let key = &self.key;
		let layout = &ctx.layout;
		let settings = self.settings;
		let owned = ctx
			.write(
				&ctx.background_pool,
				c::THROTTLER_RECORD_OUTCOME_LABEL,
				async |tx| {
					let slot_ref = claim
						.slot
						.as_ref()
						.map(|s| (s.slot_index, s.capability.as_bytes()));
					let grant = match &claim.circuit {
						CircuitGrant::Disabled => CircuitGrant::Disabled,
						CircuitGrant::Closed(epoch) => CircuitGrant::Closed(*epoch),
						CircuitGrant::Probe(probe) => CircuitGrant::Probe(probe.token.as_bytes()),
					};
					if let Some(v1_owned) = finalize_throttler_in_v1(
						tx,
						ctx,
						key.as_str(),
						settings,
						slot_ref,
						grant,
						outcome,
					)
					.await?
					{
						return Ok(v1_owned);
					}
					lazy_migrate_throttler(tx, ctx, key.as_str()).await?;
					finalize_throttler_v2(tx, layout, key, settings, claim, outcome).await
				},
			)
			.await?;
		Ok(match owned {
			ThrottlerFinalization::Complete => Some(ClaimRelease::Released),
			ThrottlerFinalization::SlotLost => Some(ClaimRelease::NotHeld),
			ThrottlerFinalization::CircuitLost => None,
		})
	}
}

enum ThrottlerAcquireSqlOutcome {
	Acquired {
		slot_index: Option<i32>,
		circuit: CircuitGrant<()>,
	},
	Throttled {
		retry_after: Option<Duration>,
	},
	CircuitOpen,
}

struct LoadedThrottlerRow {
	rate_credit_units: Option<Vec<u8>>,
	rate_refilled_at: Option<i64>,
	circuit_state: i16,
	circuit_epoch: Option<[u8; 32]>,
	opened_at: Option<i64>,
	probe_expires_at: Option<i64>,
	now_micros: i64,
}

fn throttler_settings_mismatch() -> ParanoidError {
	ParanoidError::config_mismatch("stored throttler settings do not match this handle")
}

fn convert_v1_throttler_status(
	outcome: V1ThrottlerStatusOutcome,
) -> Result<ThrottlerStatus, ParanoidError> {
	match outcome {
		V1ThrottlerStatusOutcome::Matched {
			available_tokens,
			available_whole_tokens,
			rate_capacity,
			current_concurrency,
			concurrency_capacity,
			circuit_state,
			consecutive_failures,
		} => Ok(ThrottlerStatus {
			available_tokens,
			available_whole_tokens,
			rate_capacity,
			current_concurrency,
			concurrency_capacity,
			circuit_state,
			consecutive_failures,
		}),
		V1ThrottlerStatusOutcome::SettingsMismatch => Err(throttler_settings_mismatch()),
	}
}

async fn fetch_status_v2_optional(
	tx: &mut Tx<'_, Read>,
	layout: &PgLayout,
	key: &ThrottlerKey,
	settings: ThrottlerSettings,
) -> Result<Option<ThrottlerStatus>, ParanoidError> {
	let kind = c::GATE_KIND_THROTTLER;
	let sql = audited_sql!(
		"WITH db_clock AS MATERIALIZED (SELECT {clock} AS now_micros), \
		 slot_stats AS ( \
			SELECT \
				pg_catalog.min(format_version) AS min_slot_format_version, \
				pg_catalog.max(format_version) AS max_slot_format_version, \
				pg_catalog.count(*) FILTER ( \
					WHERE token_hash IS NOT NULL \
					  AND expires_at OPERATOR(pg_catalog.>) (SELECT now_micros FROM db_clock) \
				) AS live_slots \
			FROM {permits_t} \
			WHERE gate_kind OPERATOR(pg_catalog.=) {kind} \
			  AND gate_key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ) \
		 SELECT \
			t.format_version, \
			t.rate_capacity, t.rate_tokens_per_interval, t.rate_interval_micros, \
			t.concurrency_capacity, t.concurrency_max_hold_micros, \
			t.circuit_failure_threshold, t.circuit_open_duration_micros, t.circuit_probe_max_hold_micros, \
			t.rate_credit_units, t.rate_refilled_at, \
			t.circuit_state, t.consecutive_failures, t.opened_at, t.probe_expires_at, \
			db_clock.now_micros, \
			slot_stats.min_slot_format_version, slot_stats.max_slot_format_version, slot_stats.live_slots \
		 FROM db_clock \
		 CROSS JOIN slot_stats \
		 LEFT JOIN {gates_t} AS t \
			ON t.kind OPERATOR(pg_catalog.=) {kind} \
		   AND t.key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\"",
		gates_t = &layout.gates,
		permits_t = &layout.gate_permits,
		kind = &kind,
		clock = &PgStatementMicrosSql,
	);
	let row = tx
		.fetch_one(
			c::THROTTLER_FETCH_STATUS_LABEL,
			owned_portable_query(&sql).bind_validated(key.as_str()),
		)
		.await
		.map_err(ParanoidError::from_database_error)?;

	let min_slot_format_version: Option<i16> = row
		.try_get(16)
		.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?;
	let max_slot_format_version: Option<i16> = row
		.try_get(17)
		.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?;
	if let Some(format_version) = min_slot_format_version {
		check_row_format_version(format_version)?;
	}
	if let Some(format_version) = max_slot_format_version {
		check_row_format_version(format_version)?;
	}

	let throttler_format_version: Option<i16> = row
		.try_get(0)
		.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?;
	let Some(throttler_format_version) = throttler_format_version else {
		return Ok(None);
	};
	check_row_format_version(throttler_format_version)?;

	let matches = settings.matches_persisted(settings::PersistedThrottlerSettings {
		rate_capacity: row
			.try_get(1)
			.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?,
		rate_tokens_per_interval: row
			.try_get(2)
			.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?,
		rate_interval_micros: row
			.try_get(3)
			.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?,
		concurrency_capacity: row
			.try_get(4)
			.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?,
		concurrency_max_hold_micros: row
			.try_get(5)
			.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?,
		circuit_failure_threshold: row
			.try_get(6)
			.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?,
		circuit_open_duration_micros: row
			.try_get(7)
			.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?,
		circuit_probe_max_hold_micros: row
			.try_get(8)
			.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?,
	});
	if !matches {
		return Err(throttler_settings_mismatch());
	}

	let rate_credit_units: Option<Bytea> = row
		.try_get(9)
		.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?;
	let rate_refilled_at: Option<i64> = row
		.try_get(10)
		.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?;
	let circuit_state_raw: i16 = row
		.try_get(11)
		.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?;
	let consecutive_failures: i32 = row
		.try_get(12)
		.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?;
	let probe_expires_at: Option<i64> = row
		.try_get(14)
		.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?;
	let now_micros: i64 = row
		.try_get(15)
		.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?;
	let live_slots: i64 = row
		.try_get(18)
		.map_err(|e| decode_error(c::THROTTLER_FETCH_STATUS_LABEL, sql.as_str(), e))?;

	let (available_tokens, available_whole_tokens, rate_capacity) = match settings.rate() {
		Some(rate) => {
			let (Some(Bytea(credit_bytes)), Some(ts)) = (rate_credit_units, rate_refilled_at)
			else {
				return Err(ParanoidError::invalid_state(
					"throttler row is missing rate bucket state",
				));
			};
			let credit_units = decode_u128_be(&credit_bytes).ok_or_else(|| {
				ParanoidError::invalid_state("throttler rate_credit_units has invalid byte length")
			})?;
			let (avail, whole) = throttler_available_tokens(rate, credit_units, ts, now_micros)
				.ok_or_else(|| {
					ParanoidError::invalid_state("throttler rate bucket state is out of range")
				})?;
			(avail, whole, f64::from(rate.capacity()))
		}
		None => (0.0, 0, 0.0),
	};

	let circuit_state = if settings.circuit().is_some() {
		match circuit_state_raw {
			c::THROTTLER_CIRCUIT_CLOSED => CircuitState::Closed,
			c::THROTTLER_CIRCUIT_OPEN => CircuitState::Open,
			c::THROTTLER_CIRCUIT_HALF_OPEN => {
				if probe_expires_at.is_some_and(|expires_at_value| now_micros < expires_at_value) {
					CircuitState::HalfOpen
				} else {
					CircuitState::Open
				}
			}
			other => {
				return Err(ParanoidError::invalid_state(format!(
					"unknown throttler circuit_state {other}"
				)));
			}
		}
	} else {
		CircuitState::Closed
	};

	let current_concurrency = u32::try_from(live_slots.max(0)).unwrap_or(u32::MAX);
	let consecutive_failures = u32::try_from(consecutive_failures)
		.map_err(|_| ParanoidError::invalid_state("throttler consecutive_failures is negative"))?;

	Ok(Some(ThrottlerStatus {
		available_tokens,
		available_whole_tokens,
		rate_capacity,
		current_concurrency,
		concurrency_capacity: settings.concurrency().map_or(0, |c| c.capacity()),
		circuit_state,
		consecutive_failures,
	}))
}

async fn load_throttler_for_update(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &ThrottlerKey,
	settings: ThrottlerSettings,
	label: &'static str,
) -> Result<Option<LoadedThrottlerRow>, ParanoidError> {
	let kind = c::GATE_KIND_THROTTLER;
	let sql = audited_sql!(
		"WITH locked AS MATERIALIZED ( \
			SELECT \
				format_version, \
				rate_capacity, rate_tokens_per_interval, rate_interval_micros, \
				concurrency_capacity, concurrency_max_hold_micros, \
				circuit_failure_threshold, circuit_open_duration_micros, circuit_probe_max_hold_micros, \
				rate_credit_units, rate_refilled_at, \
				circuit_state, opened_at, probe_expires_at, circuit_epoch \
			FROM {table} \
			WHERE kind OPERATOR(pg_catalog.=) {kind} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			FOR UPDATE \
		 ) \
		 SELECT \
			format_version, \
			rate_capacity, rate_tokens_per_interval, rate_interval_micros, \
			concurrency_capacity, concurrency_max_hold_micros, \
			circuit_failure_threshold, circuit_open_duration_micros, circuit_probe_max_hold_micros, \
			rate_credit_units, rate_refilled_at, \
			circuit_state, opened_at, probe_expires_at, circuit_epoch, \
			{clock} AS now_micros \
		 FROM locked",
		table = &layout.gates,
		kind = &kind,
		clock = &PgClockMicrosSql,
	);
	let row = tx
		.fetch_optional(
			label,
			owned_portable_query(&sql).bind_validated(key.as_str()),
		)
		.await
		.map_err(ParanoidError::from_database_error)?;
	let Some(row) = row else {
		return Ok(None);
	};

	let format_version: i16 = row
		.try_get(0)
		.map_err(|e| decode_error(label, sql.as_str(), e))?;
	check_row_format_version(format_version)?;

	let matches = settings.matches_persisted(settings::PersistedThrottlerSettings {
		rate_capacity: row
			.try_get(1)
			.map_err(|e| decode_error(label, sql.as_str(), e))?,
		rate_tokens_per_interval: row
			.try_get(2)
			.map_err(|e| decode_error(label, sql.as_str(), e))?,
		rate_interval_micros: row
			.try_get(3)
			.map_err(|e| decode_error(label, sql.as_str(), e))?,
		concurrency_capacity: row
			.try_get(4)
			.map_err(|e| decode_error(label, sql.as_str(), e))?,
		concurrency_max_hold_micros: row
			.try_get(5)
			.map_err(|e| decode_error(label, sql.as_str(), e))?,
		circuit_failure_threshold: row
			.try_get(6)
			.map_err(|e| decode_error(label, sql.as_str(), e))?,
		circuit_open_duration_micros: row
			.try_get(7)
			.map_err(|e| decode_error(label, sql.as_str(), e))?,
		circuit_probe_max_hold_micros: row
			.try_get(8)
			.map_err(|e| decode_error(label, sql.as_str(), e))?,
	});
	if !matches {
		return Err(throttler_settings_mismatch());
	}

	let rate_credit_units: Option<Bytea> = row
		.try_get(9)
		.map_err(|e| decode_error(label, sql.as_str(), e))?;
	Ok(Some(LoadedThrottlerRow {
		rate_credit_units: rate_credit_units.map(|Bytea(bytes)| bytes),
		rate_refilled_at: row
			.try_get(10)
			.map_err(|e| decode_error(label, sql.as_str(), e))?,
		circuit_state: row
			.try_get(11)
			.map_err(|e| decode_error(label, sql.as_str(), e))?,
		opened_at: row
			.try_get(12)
			.map_err(|e| decode_error(label, sql.as_str(), e))?,
		probe_expires_at: row
			.try_get(13)
			.map_err(|e| decode_error(label, sql.as_str(), e))?,
		circuit_epoch: row
			.try_get::<Option<Bytea>, _>(14)
			.map_err(|e| decode_error(label, sql.as_str(), e))?
			.map(|bytes| {
				bytes
					.0
					.try_into()
					.map_err(|_| ParanoidError::invalid_state("invalid circuit epoch"))
			})
			.transpose()?,
		now_micros: row
			.try_get(15)
			.map_err(|e| decode_error(label, sql.as_str(), e))?,
	}))
}

fn fresh_circuit_epoch(settings: ThrottlerSettings) -> Result<Option<[u8; 32]>, ParanoidError> {
	settings
		.circuit()
		.map(|_| AcquisitionCapability::generate().map(|cap| *cap.as_bytes()))
		.transpose()
}

async fn try_insert_initial_throttler(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &ThrottlerKey,
	settings: ThrottlerSettings,
	label: &'static str,
) -> Result<Option<LoadedThrottlerRow>, ParanoidError> {
	let format_version = write_format_version();
	let kind = c::GATE_KIND_THROTTLER;
	let rate_cap = settings.rate().map(|r| r.capacity() as i32);
	let rate_tpi = settings.rate().map(|r| r.tokens_per_interval() as i32);
	let rate_interval = settings.rate().map(|r| r.interval_micros());
	let concurrency_capacity = settings.concurrency().map(|c| c.capacity() as i32);
	let concurrency_max_hold_micros = settings.concurrency().map(|c| c.max_hold_micros());
	let circ_thresh = settings.circuit().map(|c| c.failure_threshold() as i32);
	let circ_open = settings.circuit().map(|c| c.open_duration_micros());
	let circ_probe = settings.circuit().map(|c| c.probe_max_hold_micros());
	let initial_credit = settings
		.rate()
		.map(|r| full_throttler_credit_units_be(r).to_vec());
	let has_rate = settings.rate().is_some();
	let circuit_epoch = fresh_circuit_epoch(settings)?;

	let sql = audited_sql!(
		"WITH db_clock AS MATERIALIZED (SELECT {clock} AS now_micros) \
		 INSERT INTO {table} ( \
			kind, key, format_version, \
			rate_capacity, rate_tokens_per_interval, rate_interval_micros, \
			concurrency_capacity, concurrency_max_hold_micros, \
			circuit_failure_threshold, circuit_open_duration_micros, circuit_probe_max_hold_micros, \
			rate_credit_units, rate_refilled_at, \
			circuit_state, consecutive_failures, opened_at, circuit_epoch, \
			probe_holder_id, probe_token_hash, probe_expires_at, \
			updated_at \
		 ) \
		 SELECT \
			{kind}, $1::pg_catalog.text COLLATE pg_catalog.\"C\", {format_version}, \
			$2, $3, $4, \
			$5, $6, \
			$7, $8, $9, \
			$10, CASE WHEN $11 THEN db_clock.now_micros ELSE NULL::pg_catalog.int8 END, \
			0::pg_catalog.int2, 0::pg_catalog.int4, NULL::pg_catalog.int8, $12, \
			NULL::pg_catalog.text, NULL::pg_catalog.bytea, NULL::pg_catalog.int8, \
			db_clock.now_micros \
		 FROM db_clock \
		 ON CONFLICT (kind, key) DO NOTHING \
		 RETURNING updated_at",
		table = &layout.gates,
		kind = &kind,
		clock = &PgStatementMicrosSql,
		format_version = &format_version,
	);
	let row = tx
		.fetch_optional(
			label,
			owned_portable_query(&sql)
				.bind_validated(key.as_str())
				.bind_validated(rate_cap)
				.bind_validated(rate_tpi)
				.bind_validated(rate_interval)
				.bind_validated(concurrency_capacity)
				.bind_validated(concurrency_max_hold_micros)
				.bind_validated(circ_thresh)
				.bind_validated(circ_open)
				.bind_validated(circ_probe)
				.bind_validated(initial_credit.as_deref())
				.bind_validated(has_rate)
				.bind_validated(circuit_epoch.as_ref().map(|e| e.as_slice())),
		)
		.await
		.map_err(ParanoidError::from_database_error)?;

	let Some(row) = row else {
		return Ok(None);
	};
	let now_micros: i64 = row
		.try_get(0)
		.map_err(|e| decode_error(label, sql.as_str(), e))?;
	Ok(Some(LoadedThrottlerRow {
		rate_credit_units: initial_credit,
		rate_refilled_at: has_rate.then_some(now_micros),
		circuit_state: c::THROTTLER_CIRCUIT_CLOSED,
		circuit_epoch,
		opened_at: None,
		probe_expires_at: None,
		now_micros,
	}))
}

#[allow(clippy::too_many_arguments)]
async fn acquire_throttler_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &ThrottlerKey,
	settings: ThrottlerSettings,
	cost: NonZeroU32,
	holder_id: Option<&HolderId>,
	slot_capability: Option<&AcquisitionCapability>,
	probe_capability: Option<&AcquisitionCapability>,
) -> Result<ThrottlerAcquireSqlOutcome, ParanoidError> {
	let loaded = loop {
		if let Some(row) =
			load_throttler_for_update(tx, layout, key, settings, c::THROTTLER_ACQUIRE_LABEL).await?
		{
			break row;
		}
		if let Some(inserted) =
			try_insert_initial_throttler(tx, layout, key, settings, c::THROTTLER_ACQUIRE_LABEL)
				.await?
		{
			break inserted;
		}
	};

	let now_micros = loaded.now_micros;

	// 1. Circuit evaluation (before charging tokens).
	let grant = if let Some(circuit) = settings.circuit() {
		match loaded.circuit_state {
			c::THROTTLER_CIRCUIT_CLOSED => CircuitGrant::Closed(
				loaded
					.circuit_epoch
					.ok_or_else(|| ParanoidError::invalid_state("closed circuit lacks an epoch"))?,
			),
			c::THROTTLER_CIRCUIT_OPEN => {
				let opened_at = loaded.opened_at.ok_or_else(|| {
					ParanoidError::invalid_state("open throttler circuit is missing opened_at")
				})?;
				let ready_at = opened_at.saturating_add(circuit.open_duration_micros());
				if now_micros < ready_at {
					return Ok(ThrottlerAcquireSqlOutcome::CircuitOpen);
				}
				CircuitGrant::Probe(())
			}
			c::THROTTLER_CIRCUIT_HALF_OPEN => {
				if loaded
					.probe_expires_at
					.is_some_and(|expires_at_value| now_micros < expires_at_value)
				{
					return Ok(ThrottlerAcquireSqlOutcome::CircuitOpen);
				}
				CircuitGrant::Probe(())
			}
			other => {
				return Err(ParanoidError::invalid_state(format!(
					"unknown throttler circuit_state {other}"
				)));
			}
		}
	} else {
		CircuitGrant::Disabled
	};

	let is_probe = grant.probe().is_some();
	// 2. Exact u128 rate-limit evaluation via `primitives_rs::rate_limit::token_bucket`.
	let next_bucket = if let Some(rate) = settings.rate() {
		let (Some(credit_bytes), Some(ts)) =
			(loaded.rate_credit_units.as_deref(), loaded.rate_refilled_at)
		else {
			return Err(ParanoidError::invalid_state(
				"throttler row is missing rate bucket state",
			));
		};
		let credit_units = decode_u128_be(credit_bytes).ok_or_else(|| {
			ParanoidError::invalid_state("throttler rate_credit_units has invalid byte length")
		})?;
		match charge_throttler_token_bucket(rate, credit_units, ts, now_micros, cost).ok_or_else(
			|| ParanoidError::invalid_state("throttler rate bucket state is out of range"),
		)? {
			ThrottlerRateCharge::Allowed {
				credit_units,
				refilled_at_micros,
			} => Some((credit_units.to_be_bytes(), refilled_at_micros)),
			ThrottlerRateCharge::Denied { retry_after } => {
				return Ok(ThrottlerAcquireSqlOutcome::Throttled {
					retry_after: Some(retry_after),
				});
			}
		}
	} else {
		None
	};

	// 3. Concurrency slot acquisition BEFORE mutating rate/probe so concurrency denial never
	// burns rate tokens or reserves a probe. Parent `paranoid_gates` row is already locked `FOR UPDATE`.
	let acquired_slot_index = if let Some(concurrency) = settings.concurrency() {
		let holder = holder_id.expect("concurrency throttler generates a holder_id");
		let slot_capability =
			slot_capability.expect("concurrency throttler generates a slot capability");
		let Some(slot_index) = acquire_gate_permit_v2(
			tx,
			layout,
			c::GATE_KIND_THROTTLER,
			key.as_str(),
			concurrency.capacity() as i32,
			concurrency.max_hold_micros(),
			holder,
			slot_capability.as_bytes(),
			Some(now_micros),
			c::THROTTLER_ACQUIRE_LABEL,
		)
		.await?
		else {
			return Ok(ThrottlerAcquireSqlOutcome::Throttled { retry_after: None });
		};
		Some(slot_index)
	} else {
		None
	};

	// 4. Persist rate deduction and/or half-open probe reservation in 1 UPDATE.
	if next_bucket.is_some() || is_probe {
		let format_version = write_format_version();
		let kind = c::GATE_KIND_THROTTLER;
		let new_credit = next_bucket
			.as_ref()
			.map(|(bytes, _)| bytes.as_slice())
			.or(loaded.rate_credit_units.as_deref());
		let new_refilled = next_bucket.map(|(_, ts)| ts).or(loaded.rate_refilled_at);
		let new_circuit_state = if is_probe {
			c::THROTTLER_CIRCUIT_HALF_OPEN
		} else {
			loaded.circuit_state
		};
		let probe_token_hash = if is_probe {
			let probe_capability =
				probe_capability.expect("circuit throttler generates a probe capability");
			Some(hash_gate_probe_token(probe_capability.as_bytes()))
		} else {
			None
		};
		let (probe_holder, probe_expires_at) = if is_probe {
			let circuit = settings.circuit().expect("probe requires circuit settings");
			let holder = holder_id.expect("circuit throttler generates a holder_id");
			let expires_at_value = now_micros
				.checked_add(circuit.probe_max_hold_micros())
				.ok_or_else(|| {
					ParanoidError::overflow("probe expiration timestamp overflowed i64")
				})?;
			(Some(holder.as_str()), Some(expires_at_value))
		} else {
			(None, None)
		};

		let sql = audited_sql!(
			"UPDATE {table} \
			 SET \
				format_version = {format_version}, \
				rate_credit_units = $2, \
				rate_refilled_at = $3, \
				circuit_state = $4, \
				probe_holder_id = CASE WHEN $5 THEN $6::pg_catalog.text COLLATE pg_catalog.\"C\" ELSE probe_holder_id END, \
				probe_token_hash = CASE WHEN $5 THEN $7 ELSE probe_token_hash END, \
				probe_expires_at = CASE WHEN $5 THEN $8 ELSE probe_expires_at END, \
				updated_at = $9 \
			 WHERE kind OPERATOR(pg_catalog.=) {kind} \
			   AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\"",
			table = &layout.gates,
			kind = &kind,
			format_version = &format_version,
		);
		tx.exec(
			c::THROTTLER_ACQUIRE_LABEL,
			owned_portable_query(sql)
				.bind_validated(key.as_str())
				.bind_validated(new_credit)
				.bind_validated(new_refilled)
				.bind_validated(new_circuit_state)
				.bind_validated(is_probe)
				.bind_validated(probe_holder)
				.bind_validated(probe_token_hash.as_ref().map(|h| h.as_slice()))
				.bind_validated(probe_expires_at)
				.bind_validated(now_micros),
		)
		.await
		.map_err(ParanoidError::from_database_error)?;
	}

	Ok(ThrottlerAcquireSqlOutcome::Acquired {
		slot_index: acquired_slot_index,
		circuit: grant,
	})
}

async fn renew_probe_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &ThrottlerKey,
	current_token: &[u8; 32],
	next_token: &[u8; 32],
	probe_max_hold_micros: i64,
) -> Result<bool, ParanoidError> {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let kind = c::GATE_KIND_THROTTLER;
	let half_open = c::THROTTLER_CIRCUIT_HALF_OPEN;
	let current_hash = hash_gate_probe_token(current_token);
	let next_hash = hash_gate_probe_token(next_token);
	let sql = audited_sql!(
		"WITH existing AS MATERIALIZED ( \
			SELECT format_version FROM {table} \
			WHERE kind OPERATOR(pg_catalog.=) {kind} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			FOR UPDATE \
		 ), \
		 db_clock AS MATERIALIZED (SELECT {clock} AS now_micros FROM existing), \
		 updated AS ( \
			UPDATE {table} \
			SET \
				format_version = {format_version}, \
				probe_token_hash = $3, \
				probe_expires_at = (SELECT now_micros FROM db_clock) OPERATOR(pg_catalog.+) $4, \
				updated_at = (SELECT now_micros FROM db_clock) \
			WHERE kind OPERATOR(pg_catalog.=) {kind} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			  AND format_version OPERATOR(pg_catalog.>=) 1 \
			  AND format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND circuit_state OPERATOR(pg_catalog.=) {half_open} \
			  AND probe_token_hash OPERATOR(pg_catalog.=) $2 \
			  AND probe_expires_at OPERATOR(pg_catalog.>) (SELECT now_micros FROM db_clock) \
			RETURNING 1 AS renewed \
		 ) \
		 SELECT (SELECT format_version FROM existing), EXISTS (SELECT 1 FROM updated)",
		table = &layout.gates,
		kind = &kind,
		clock = &PgClockMicrosSql,
		format_version = &format_version,
		max_format_version = &max_format_version,
		half_open = &half_open,
	);
	let row = tx
		.fetch_one(
			c::THROTTLER_RENEW_LABEL,
			owned_portable_query(&sql)
				.bind_validated(key.as_str())
				.bind_validated(current_hash.as_slice())
				.bind_validated(next_hash.as_slice())
				.bind_validated(probe_max_hold_micros),
		)
		.await
		.map_err(ParanoidError::from_database_error)?;
	let existing_format_version: Option<i16> = row
		.try_get(0)
		.map_err(|e| decode_error(c::THROTTLER_RENEW_LABEL, sql.as_str(), e))?;
	if let Some(found) = existing_format_version {
		check_row_format_version(found)?;
	}
	let renewed: bool = row
		.try_get(1)
		.map_err(|e| decode_error(c::THROTTLER_RENEW_LABEL, sql.as_str(), e))?;
	Ok(renewed)
}

async fn finalize_throttler_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &ThrottlerKey,
	settings: ThrottlerSettings,
	claim: &ThrottlerClaim,
	outcome: ThrottlerTaskOutcome,
) -> Result<ThrottlerFinalization, ParanoidError> {
	// Acquisition and reset lock the gate before any permit. Release an
	// owned slot even when a reset or another transition invalidated the result.
	let accepted = finalize_circuit_v2(tx, layout, key, settings, claim, outcome).await?;
	if let Some(slot) = &claim.slot {
		let released = release_gate_permit_v2(
			tx,
			layout,
			c::GATE_KIND_THROTTLER,
			key.as_str(),
			slot.slot_index,
			slot.capability.as_bytes(),
			false,
			c::THROTTLER_RELEASE_LABEL,
		)
		.await?;
		if accepted && !released {
			return Ok(ThrottlerFinalization::SlotLost);
		}
	}
	Ok(if accepted {
		ThrottlerFinalization::Complete
	} else {
		ThrottlerFinalization::CircuitLost
	})
}

async fn finalize_circuit_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &ThrottlerKey,
	settings: ThrottlerSettings,
	claim: &ThrottlerClaim,
	outcome: ThrottlerTaskOutcome,
) -> Result<bool, ParanoidError> {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let kind = c::GATE_KIND_THROTTLER;
	let Some(circuit) = settings.circuit() else {
		return Ok(true);
	};
	let closed = c::THROTTLER_CIRCUIT_CLOSED;
	let open = c::THROTTLER_CIRCUIT_OPEN;
	let half_open = c::THROTTLER_CIRCUIT_HALF_OPEN;
	let threshold = circuit.failure_threshold() as i32;
	let max_i32 = i32::MAX;

	match (claim.circuit.probe(), outcome) {
		(None, ThrottlerTaskOutcome::NotExecuted) => Ok(true),
		(Some(probe), ThrottlerTaskOutcome::NotExecuted) => {
			let probe_hash = hash_gate_probe_token(probe.token.as_bytes());
			// Clear the abandoned probe while keeping `opened_at` so another probe can run immediately.
			let sql = audited_sql!(
				"WITH existing AS MATERIALIZED ( \
					SELECT format_version FROM {table} \
					WHERE kind OPERATOR(pg_catalog.=) {kind} \
					  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
					FOR UPDATE \
				 ), \
				 db_clock AS MATERIALIZED (SELECT {clock} AS now_micros FROM existing), \
				 updated AS ( \
					UPDATE {table} \
					SET \
						format_version = {format_version}, \
						circuit_state = {open}, \
						probe_holder_id = NULL, \
						probe_token_hash = NULL, \
						probe_expires_at = NULL, \
						updated_at = (SELECT now_micros FROM db_clock) \
					WHERE kind OPERATOR(pg_catalog.=) {kind} \
					  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
					  AND format_version OPERATOR(pg_catalog.>=) 1 \
					  AND format_version OPERATOR(pg_catalog.<=) {max_format_version} \
					  AND circuit_state OPERATOR(pg_catalog.=) {half_open} \
					  AND probe_token_hash OPERATOR(pg_catalog.=) $2 \
					RETURNING 1 \
				 ) \
				 SELECT (SELECT format_version FROM existing), EXISTS (SELECT 1 FROM updated)",
				table = &layout.gates,
				kind = &kind,
				clock = &PgClockMicrosSql,
				format_version = &format_version,
				max_format_version = &max_format_version,
				open = &open,
				half_open = &half_open,
			);
			let row = tx
				.fetch_one(
					c::THROTTLER_RECORD_OUTCOME_LABEL,
					owned_portable_query(&sql)
						.bind_validated(key.as_str())
						.bind_validated(probe_hash.as_slice()),
				)
				.await
				.map_err(ParanoidError::from_database_error)?;
			if let Some(found) = row
				.try_get::<Option<i16>, _>(0)
				.map_err(|e| decode_error(c::THROTTLER_RECORD_OUTCOME_LABEL, sql.as_str(), e))?
			{
				check_row_format_version(found)?;
			}
			let cleared: bool = row
				.try_get(1)
				.map_err(|e| decode_error(c::THROTTLER_RECORD_OUTCOME_LABEL, sql.as_str(), e))?;
			Ok(cleared)
		}
		(Some(probe), ThrottlerTaskOutcome::Succeeded) => {
			let next = AcquisitionCapability::generate()?;
			let probe_hash = hash_gate_probe_token(probe.token.as_bytes());
			let sql = audited_sql!(
				"WITH existing AS MATERIALIZED ( \
					SELECT format_version FROM {table} \
					WHERE kind OPERATOR(pg_catalog.=) {kind} \
					  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
					FOR UPDATE \
				 ), \
				 db_clock AS MATERIALIZED (SELECT {clock} AS now_micros FROM existing), \
				 updated AS ( \
					UPDATE {table} \
					SET \
						format_version = {format_version}, \
						circuit_state = {closed}, \
						circuit_epoch = $3, \
						consecutive_failures = 0::pg_catalog.int4, \
						opened_at = NULL, \
						probe_holder_id = NULL, \
						probe_token_hash = NULL, \
						probe_expires_at = NULL, \
						updated_at = (SELECT now_micros FROM db_clock) \
					WHERE kind OPERATOR(pg_catalog.=) {kind} \
					  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
					  AND format_version OPERATOR(pg_catalog.>=) 1 \
					  AND format_version OPERATOR(pg_catalog.<=) {max_format_version} \
					  AND circuit_state OPERATOR(pg_catalog.=) {half_open} \
					  AND probe_token_hash OPERATOR(pg_catalog.=) $2 \
					  AND probe_expires_at OPERATOR(pg_catalog.>) (SELECT now_micros FROM db_clock) \
					RETURNING 1 \
				 ) \
				 SELECT (SELECT format_version FROM existing), EXISTS (SELECT 1 FROM updated)",
				table = &layout.gates,
				kind = &kind,
				clock = &PgClockMicrosSql,
				format_version = &format_version,
				max_format_version = &max_format_version,
				closed = &closed,
				half_open = &half_open,
			);
			let row = tx
				.fetch_one(
					c::THROTTLER_RECORD_OUTCOME_LABEL,
					owned_portable_query(&sql)
						.bind_validated(key.as_str())
						.bind_validated(probe_hash.as_slice())
						.bind_validated(next.as_bytes().as_slice()),
				)
				.await
				.map_err(ParanoidError::from_database_error)?;
			if let Some(found) = row
				.try_get::<Option<i16>, _>(0)
				.map_err(|e| decode_error(c::THROTTLER_RECORD_OUTCOME_LABEL, sql.as_str(), e))?
			{
				check_row_format_version(found)?;
			}
			let applied: bool = row
				.try_get(1)
				.map_err(|e| decode_error(c::THROTTLER_RECORD_OUTCOME_LABEL, sql.as_str(), e))?;
			Ok(applied)
		}
		(Some(probe), ThrottlerTaskOutcome::Failed) => {
			let probe_hash = hash_gate_probe_token(probe.token.as_bytes());
			let sql = audited_sql!(
				"WITH existing AS MATERIALIZED ( \
					SELECT format_version FROM {table} \
					WHERE kind OPERATOR(pg_catalog.=) {kind} \
					  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
					FOR UPDATE \
				 ), \
				 db_clock AS MATERIALIZED (SELECT {clock} AS now_micros FROM existing), \
				 updated AS ( \
					UPDATE {table} \
					SET \
						format_version = {format_version}, \
						circuit_state = {open}, \
						consecutive_failures = CASE \
							WHEN consecutive_failures OPERATOR(pg_catalog.<) {max_i32} \
								THEN GREATEST(consecutive_failures OPERATOR(pg_catalog.+) 1::pg_catalog.int4, $3) \
							ELSE {max_i32} \
						END, \
						opened_at = (SELECT now_micros FROM db_clock), \
						probe_holder_id = NULL, \
						probe_token_hash = NULL, \
						probe_expires_at = NULL, \
						updated_at = (SELECT now_micros FROM db_clock) \
					WHERE kind OPERATOR(pg_catalog.=) {kind} \
					  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
					  AND format_version OPERATOR(pg_catalog.>=) 1 \
					  AND format_version OPERATOR(pg_catalog.<=) {max_format_version} \
					  AND circuit_state OPERATOR(pg_catalog.=) {half_open} \
					  AND probe_token_hash OPERATOR(pg_catalog.=) $2 \
					  AND probe_expires_at OPERATOR(pg_catalog.>) (SELECT now_micros FROM db_clock) \
					RETURNING 1 \
				 ) \
				 SELECT (SELECT format_version FROM existing), EXISTS (SELECT 1 FROM updated)",
				table = &layout.gates,
				kind = &kind,
				clock = &PgClockMicrosSql,
				format_version = &format_version,
				max_format_version = &max_format_version,
				open = &open,
				half_open = &half_open,
				max_i32 = &max_i32,
			);
			let row = tx
				.fetch_one(
					c::THROTTLER_RECORD_OUTCOME_LABEL,
					owned_portable_query(&sql)
						.bind_validated(key.as_str())
						.bind_validated(probe_hash.as_slice())
						.bind_validated(threshold),
				)
				.await
				.map_err(ParanoidError::from_database_error)?;
			if let Some(found) = row
				.try_get::<Option<i16>, _>(0)
				.map_err(|e| decode_error(c::THROTTLER_RECORD_OUTCOME_LABEL, sql.as_str(), e))?
			{
				check_row_format_version(found)?;
			}
			let applied: bool = row
				.try_get(1)
				.map_err(|e| decode_error(c::THROTTLER_RECORD_OUTCOME_LABEL, sql.as_str(), e))?;
			Ok(applied)
		}
		(None, ThrottlerTaskOutcome::Succeeded | ThrottlerTaskOutcome::Failed) => {
			let CircuitGrant::Closed(epoch) = &claim.circuit else {
				return Err(ParanoidError::invalid_state("missing closed circuit grant"));
			};
			let failed = matches!(outcome, ThrottlerTaskOutcome::Failed);
			// Read the row after any lock wait. Even a success that needs no
			// write must verify that the same closed circuit admitted the task.
			let sql = audited_sql!(
				"WITH locked AS MATERIALIZED ( \
					SELECT format_version, circuit_state, circuit_epoch, consecutive_failures \
					FROM {table} WHERE kind OPERATOR(pg_catalog.=) {kind} \
					  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
					FOR UPDATE \
				 ), accepted AS MATERIALIZED ( \
					SELECT {clock} AS now_micros, consecutive_failures AS previous, \
						CASE WHEN NOT $3::pg_catalog.bool THEN 0::pg_catalog.int4 \
						     WHEN consecutive_failures OPERATOR(pg_catalog.<) {max_i32} \
						     THEN consecutive_failures OPERATOR(pg_catalog.+) 1::pg_catalog.int4 \
						     ELSE {max_i32} END AS failures \
					FROM locked WHERE circuit_state OPERATOR(pg_catalog.=) {closed} \
					  AND circuit_epoch OPERATOR(pg_catalog.=) $2 \
					  AND format_version OPERATOR(pg_catalog.>=) 1 \
					  AND format_version OPERATOR(pg_catalog.<=) {max_format_version} \
				 ), updated AS ( \
					UPDATE {table} SET format_version = {format_version}, consecutive_failures = a.failures, \
						circuit_state = CASE WHEN a.failures OPERATOR(pg_catalog.>=) $4 THEN {open} ELSE {closed} END, \
						opened_at = CASE WHEN a.failures OPERATOR(pg_catalog.>=) $4 THEN a.now_micros ELSE NULL END, \
						updated_at = a.now_micros \
					FROM accepted a WHERE kind OPERATOR(pg_catalog.=) {kind} \
					  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
					  AND a.previous OPERATOR(pg_catalog.<>) a.failures \
					RETURNING 1 \
				 ) SELECT (SELECT format_version FROM locked), EXISTS (SELECT 1 FROM accepted)",
				table = &layout.gates,
				kind = &kind,
				clock = &PgClockMicrosSql,
				format_version = &format_version,
				max_format_version = &max_format_version,
				closed = &closed,
				open = &open,
				max_i32 = &max_i32,
			);
			let (format, accepted): (Option<i16>, bool) = tx
				.fetch_one_as(
					c::THROTTLER_RECORD_OUTCOME_LABEL,
					owned_portable_query(sql)
						.bind_validated(key.as_str())
						.bind_validated(epoch.as_slice())
						.bind_validated(failed)
						.bind_validated(threshold),
				)
				.await?;
			if let Some(found) = format {
				check_row_format_version(found)?;
			}
			Ok(accepted)
		}
	}
}

async fn reset_throttler_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &ThrottlerKey,
	settings: ThrottlerSettings,
) -> Result<(), ParanoidError> {
	let Some(loaded) =
		load_throttler_for_update(tx, layout, key, settings, c::THROTTLER_RELEASE_LABEL).await?
	else {
		return Ok(());
	};
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let kind = c::GATE_KIND_THROTTLER;
	let closed = c::THROTTLER_CIRCUIT_CLOSED;
	let full_credit = settings.rate().map(full_throttler_credit_units_be);
	let refilled_at = settings.rate().map(|_| loaded.now_micros);
	let epoch = fresh_circuit_epoch(settings)?;

	let sql = audited_sql!(
		"WITH slot_format_version AS MATERIALIZED ( \
			SELECT \
				pg_catalog.min(format_version) AS min_format_version, \
				pg_catalog.max(format_version) AS max_format_version \
			FROM {permits_t} \
			WHERE gate_kind OPERATOR(pg_catalog.=) {kind} \
			  AND gate_key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ), \
		 cleared_slots AS ( \
			UPDATE {permits_t} \
			SET \
				format_version = {format_version}, \
				holder_id = NULL, \
				token_hash = NULL, \
				expires_at = NULL, \
				updated_at = $4 \
			WHERE gate_kind OPERATOR(pg_catalog.=) {kind} \
			  AND gate_key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			  AND NOT EXISTS ( \
				SELECT 1 FROM slot_format_version \
				WHERE min_format_version OPERATOR(pg_catalog.<) 1 OR max_format_version OPERATOR(pg_catalog.>) {max_format_version} \
			  ) \
			RETURNING 1 \
		 ), \
		 reset_row AS ( \
			UPDATE {gates_t} \
			SET \
				format_version = {format_version}, \
				rate_credit_units = $2, \
				rate_refilled_at = $3, \
				circuit_epoch = $5, \
				circuit_state = {closed}, \
				consecutive_failures = 0::pg_catalog.int4, \
				opened_at = NULL, \
				probe_holder_id = NULL, \
				probe_token_hash = NULL, \
				probe_expires_at = NULL, \
				updated_at = $4 \
			WHERE kind OPERATOR(pg_catalog.=) {kind} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			  AND NOT EXISTS ( \
				SELECT 1 FROM slot_format_version \
				WHERE min_format_version OPERATOR(pg_catalog.<) 1 OR max_format_version OPERATOR(pg_catalog.>) {max_format_version} \
			  ) \
			RETURNING 1 \
		 ) \
		 SELECT slot_format_version.min_format_version, slot_format_version.max_format_version \
		 FROM slot_format_version",
		gates_t = &layout.gates,
		permits_t = &layout.gate_permits,
		kind = &kind,
		format_version = &format_version,
		max_format_version = &max_format_version,
		closed = &closed,
	);
	let row = tx
		.fetch_one(
			c::THROTTLER_RELEASE_LABEL,
			owned_portable_query(&sql)
				.bind_validated(key.as_str())
				.bind_validated(full_credit.as_ref().map(|b| b.as_slice()))
				.bind_validated(refilled_at)
				.bind_validated(loaded.now_micros)
				.bind_validated(epoch.as_ref().map(|e| e.as_slice())),
		)
		.await
		.map_err(ParanoidError::from_database_error)?;
	if let Some(found) = row
		.try_get::<Option<i16>, _>(0)
		.map_err(|e| decode_error(c::THROTTLER_RELEASE_LABEL, sql.as_str(), e))?
	{
		check_row_format_version(found)?;
	}
	if let Some(found) = row
		.try_get::<Option<i16>, _>(1)
		.map_err(|e| decode_error(c::THROTTLER_RELEASE_LABEL, sql.as_str(), e))?
	{
		check_row_format_version(found)?;
	}
	Ok(())
}

async fn set_circuit_manual_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &ThrottlerKey,
	settings: ThrottlerSettings,
	failure_threshold: u32,
	open_circuit: bool,
) -> Result<(), ParanoidError> {
	let loaded = loop {
		if let Some(row) =
			load_throttler_for_update(tx, layout, key, settings, c::THROTTLER_RECORD_OUTCOME_LABEL)
				.await?
		{
			break row;
		}
		if !open_circuit {
			// Closing an absent throttler is already closed; avoid creating a row.
			return Ok(());
		}
		if let Some(inserted) = try_insert_initial_throttler(
			tx,
			layout,
			key,
			settings,
			c::THROTTLER_RECORD_OUTCOME_LABEL,
		)
		.await?
		{
			break inserted;
		}
	};

	let format_version = write_format_version();
	let kind = c::GATE_KIND_THROTTLER;
	let target_state = if open_circuit {
		c::THROTTLER_CIRCUIT_OPEN
	} else {
		c::THROTTLER_CIRCUIT_CLOSED
	};
	let target_failures = if open_circuit {
		failure_threshold as i32
	} else {
		0_i32
	};
	let target_opened_at = open_circuit.then_some(loaded.now_micros);
	let epoch = fresh_circuit_epoch(settings)?;

	let sql = audited_sql!(
		"UPDATE {table} \
		 SET \
			format_version = {format_version}, \
			circuit_state = $2, \
			circuit_epoch = $6, \
			consecutive_failures = $3, \
			opened_at = $4, \
			probe_holder_id = NULL, \
			probe_token_hash = NULL, \
			probe_expires_at = NULL, \
			updated_at = $5 \
		 WHERE kind OPERATOR(pg_catalog.=) {kind} \
		   AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\"",
		table = &layout.gates,
		kind = &kind,
		format_version = &format_version,
	);
	tx.exec(
		c::THROTTLER_RECORD_OUTCOME_LABEL,
		owned_portable_query(sql)
			.bind_validated(key.as_str())
			.bind_validated(target_state)
			.bind_validated(target_failures)
			.bind_validated(target_opened_at)
			.bind_validated(loaded.now_micros)
			.bind_validated(epoch.as_ref().map(|e| e.as_slice())),
	)
	.await
	.map_err(ParanoidError::from_database_error)?;
	Ok(())
}

fn decode_error(label: &'static str, sql: &str, error: sqlx::Error) -> ParanoidError {
	ParanoidError::database(DatabaseError::for_statement(label, sql, error))
}
