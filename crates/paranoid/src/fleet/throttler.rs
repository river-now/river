//! Shared rate, concurrency and circuit limits with independent settlement rights.
use super::gates::activity::{self, Activity, Charge, Circuit, Pending, Resource};
use super::gates::policy::{Controls, invalid_activity};
use super::gates::settlements::{LocalSettlements, Settlement};
use super::{PgGateGroup, PgGatePolicy};
use std::fmt;
use std::future::Future;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;
use subtle::ConstantTimeEq;

use tokio::time::Instant;

use crate::contract::constants as c;

use crate::db::{Database, Read, Tx, Write};
use crate::error::ParanoidError;
use crate::fleet::acquisition_capability::{AcquisitionCapability, RenewalTokens};
use crate::fleet::gates::{
	acquire_gate_permit_v2, decode_permit_release, hash_gate_probe_token, release_gate_permit_v2,
	release_permit_query, throttler_available_tokens,
};
use crate::fleet::lease::HolderId;
use crate::fleet::supervisor::{
	AcquireAttempt, AcquireWaitPolicy, ActiveClaimGuard, BackendAcquireResult, ClaimBackend,
	ClaimContext, ClaimFinalizeSettlement, ClaimHold, ClaimRegistration, ClaimRenewalPolicy,
	OwnedClaim, RenewalSchedule, RunUntilStoppedResult, SingleAcquireOutcome, TaskSupervisor,
	TryRunResult, WaitingAcquireOutcome,
};
use crate::fleet::{ClaimRelease, PgAcquireRetryInterval, ThrottlerKey};
use crate::installation::context::RuntimeContext;
use crate::installation::layout::PgLayout;
use crate::installation::lifecycle::RuntimeLifecycle;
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

/// One resource governed by a shared throttler policy. New admissions use
/// the active generation, even through handles from older binaries. Probes
/// use the window, heartbeat and renewal failure limit active at admission
/// and retain all three until they settle or lose authority.
/// Closed outcomes are independently authorized until settled or superseded.
/// The runtime reclaims abandoned settlements, and other instances can reclaim them
/// once its registration is lost.
///
/// A run does not interrupt its task when its concurrency slot or probe reservation ends, so
/// tasks must remain safe to overlap if they outlast their hold window. Consumed rate tokens are
/// never refunded.
#[derive(Clone)]
pub struct PgThrottler {
	ctx: Arc<RuntimeContext>,
	settlements: Arc<LocalSettlements>,
	key: ThrottlerKey,
	policy: Arc<PgGatePolicy<ThrottlerSettings>>,
	rate_limit_cost: NonZeroU32,
}

impl PgThrottler {
	pub(crate) fn new(group: PgGateGroup<ThrottlerSettings>, key: ThrottlerKey) -> Self {
		Self {
			ctx: group.ctx,
			settlements: group.settlements,
			policy: group.policy,
			key,
			rate_limit_cost: NonZeroU32::MIN,
		}
	}

	/// Sets the number of rate-limit tokens that each permitted run consumes atomically.
	///
	/// Fails with [`InvalidInputError`] when this handle has no rate limit or when `cost` exceeds
	/// the largest supported capacity. Admission checks the active capacity.
	pub fn with_rate_limit_cost(mut self, cost: NonZeroU32) -> Result<Self, InvalidInputError> {
		if self.policy.settings.rate().is_none() || cost.get() > i32::MAX as u32 {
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

	/// Returns the policy proposed by this handle, including its proposed renewal schedule.
	pub fn policy(&self) -> &PgGatePolicy<ThrottlerSettings> {
		&self.policy
	}

	/// Reads the current rate tokens, live concurrency slots and circuit state.
	/// Reading an absent resource reports unused capacity and creates nothing.
	pub async fn fetch_status(
		&self,
		database: impl Database<Read>,
	) -> Result<ThrottlerStatus, ParanoidError> {
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		let ctx = &self.ctx;
		let key = &self.key;
		let settings = self.policy.settings;
		ctx.read(database, c::THROTTLER_FETCH_STATUS_LABEL, async |tx| {
			if let Some(outcome) =
				fetch_throttler_status_in_v1(tx, ctx, key.as_str(), settings).await?
			{
				self.policy
					.resource(key.as_str())
					.check_legacy_owner(tx, &ctx.layout, c::THROTTLER_FETCH_STATUS_LABEL)
					.await?;
				return convert_v1_throttler_status(outcome);
			}
			let legacy = read_v1_throttler_status_for_migrating(tx, ctx, key.as_str()).await?;
			let state = activity::status(
				tx,
				&ctx.layout,
				self.policy.resource(key.as_str()),
				legacy.as_ref(),
				c::THROTTLER_FETCH_STATUS_LABEL,
			)
			.await?;
			status(&state)
		})
		.await
	}

	/// Resets the Throttler to unused: full rate tokens, no held concurrency slots, and a closed
	/// circuit with zero consecutive failures. Stored settings remain unchanged.
	pub async fn reset(&self, database: impl Database<Write>) -> Result<(), ParanoidError> {
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		let ctx = &self.ctx;
		let key = &self.key;
		let settings = self.policy.settings;
		ctx.write_with_savepoint(database, c::THROTTLER_RELEASE_LABEL, async |tx| {
			if let Some(outcome) = reset_throttler_in_v1(tx, ctx, key.as_str(), settings).await? {
				return match outcome {
					V1ThrottlerMutationOutcome::Applied => {
						self.policy
							.resource(key.as_str())
							.check_legacy_owner(tx, &ctx.layout, c::THROTTLER_RELEASE_LABEL)
							.await
					}
					V1ThrottlerMutationOutcome::SettingsMismatch => {
						Err(throttler_settings_mismatch())
					}
				};
			}
			lazy_migrate_throttler(tx, ctx, key.as_str()).await?;
			self.policy
				.resource(key.as_str())
				.reset(tx, &ctx.layout, c::THROTTLER_RELEASE_LABEL)
				.await
				.map(|_| ())
		})
		.await
	}

	/// Opens the Throttler's circuit. Fails with
	/// [`ParanoidErrorKind::InvalidState`](crate::ParanoidErrorKind::InvalidState) without database
	/// work when these settings have no circuit breaker.
	pub async fn open_circuit(&self, database: impl Database<Write>) -> Result<(), ParanoidError> {
		let Some(circuit) = self.policy.settings.circuit() else {
			return Err(ParanoidError::invalid_state(
				"throttler has no circuit breaker configured",
			));
		};
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		let ctx = &self.ctx;
		let key = &self.key;
		let settings = self.policy.settings;
		ctx.write_with_savepoint(database, c::THROTTLER_RECORD_OUTCOME_LABEL, async |tx| {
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
					V1ThrottlerMutationOutcome::Applied => self
						.policy
						.resource(key.as_str())
						.bind_legacy(tx, &ctx.layout, c::THROTTLER_RECORD_OUTCOME_LABEL)
						.await
						.map(|_| ()),
					V1ThrottlerMutationOutcome::SettingsMismatch => {
						Err(throttler_settings_mismatch())
					}
				};
			}
			lazy_migrate_throttler(tx, ctx, key.as_str()).await?;
			set_circuit_manual_v2(tx, &ctx.layout, self.policy.resource(key.as_str()), true).await
		})
		.await
	}

	/// Closes the Throttler's circuit. Fails with
	/// [`ParanoidErrorKind::InvalidState`](crate::ParanoidErrorKind::InvalidState) without database
	/// work when these settings have no circuit breaker.
	pub async fn close_circuit(&self, database: impl Database<Write>) -> Result<(), ParanoidError> {
		let Some(circuit) = self.policy.settings.circuit() else {
			return Err(ParanoidError::invalid_state(
				"throttler has no circuit breaker configured",
			));
		};
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		let ctx = &self.ctx;
		let key = &self.key;
		let settings = self.policy.settings;
		ctx.write_with_savepoint(database, c::THROTTLER_RECORD_OUTCOME_LABEL, async |tx| {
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
					V1ThrottlerMutationOutcome::Applied => self
						.policy
						.resource(key.as_str())
						.bind_legacy(tx, &ctx.layout, c::THROTTLER_RECORD_OUTCOME_LABEL)
						.await
						.map(|_| ()),
					V1ThrottlerMutationOutcome::SettingsMismatch => {
						Err(throttler_settings_mismatch())
					}
				};
			}
			lazy_migrate_throttler(tx, ctx, key.as_str()).await?;
			set_circuit_manual_v2(tx, &ctx.layout, self.policy.resource(key.as_str()), false).await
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
		let has_circuit = self.policy.settings.circuit().is_some();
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
		let has_circuit = self.policy.settings.circuit().is_some();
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
		let has_circuit = self.policy.settings.circuit().is_some();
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
				settlements: Arc::clone(&self.settlements),
				key: self.key.clone(),
				policy: Arc::clone(&self.policy),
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
	Ok(settle_throttled(guard, task, has_circuit).await)
}

async fn settle_throttled<T, E>(
	guard: ActiveClaimGuard<ThrottlerClaimBackend>,
	task: Result<T, E>,
	has_circuit: bool,
) -> ThrottlerTaskResult<T, E> {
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
	ThrottlerTaskResult {
		task,
		hold: ClaimHold::from_settlement(was_lost, release),
		release,
		settlement,
	}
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
	schedule: RenewalSchedule,
	token: RenewalTokens<AcquisitionCapability>,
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
	settlement: Option<Settlement>,
	slot: Option<AcquiredSlot>,
	circuit: CircuitGrant<AcquiredProbe>,
}

impl OwnedClaim for ThrottlerClaim {
	fn renewal_deadline(&self) -> Option<Instant> {
		self.circuit.probe().map(|probe| probe.usable_until)
	}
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
	settlements: Arc<LocalSettlements>,
	key: ThrottlerKey,
	policy: Arc<PgGatePolicy<ThrottlerSettings>>,
	rate_limit_cost: NonZeroU32,
}

impl ClaimBackend for ThrottlerClaimBackend {
	type Claim = ThrottlerClaim;
	type BusyDetail = ThrottlerDenial;
	type RejectReason = std::convert::Infallible;
	type FinalizeInput = ThrottlerTaskOutcome;
	type FinalizeOutput = ClaimRelease;

	fn renewal_policy(&self, claim: &Self::Claim) -> ClaimRenewalPolicy {
		match claim.circuit.probe() {
			Some(probe) => ClaimRenewalPolicy::Renew(probe.schedule),
			None => ClaimRenewalPolicy::NoRenewal,
		}
	}

	async fn try_acquire(
		&self,
		registration: ClaimRegistration<Self>,
	) -> BackendAcquireResult<Self> {
		registration
			.in_transaction(&self.ctx.app_pool, c::THROTTLER_ACQUIRE_LABEL, async |tx| {
				let holder_id = if self.policy.settings.concurrency().is_some()
					|| self.policy.settings.circuit().is_some()
				{
					Some(crate::fleet::HolderPrefix::generate_holder_id_for_prefix(
						&self.ctx.holder_prefix,
					)?)
				} else {
					None
				};
				let slot_capability = if self.policy.settings.concurrency().is_some() {
					Some(AcquisitionCapability::generate()?)
				} else {
					None
				};
				let probe_capability = if self.policy.settings.circuit().is_some() {
					Some(AcquisitionCapability::generate()?)
				} else {
					None
				};
				let started = Instant::now();
				let resource = self.policy.resource(self.key.as_str());
				let ctx = &self.ctx;
				let key = &self.key;
				let settings = self.policy.settings;
				let cost = self.rate_limit_cost;
				let layout = &ctx.layout;
				let holder_ref = holder_id.as_ref();
				let slot_cap_ref = slot_capability.as_ref();
				let probe_cap_ref = probe_capability.as_ref();

				let sql_outcome = ctx
					.write(tx, c::THROTTLER_ACQUIRE_LABEL, async |tx| {
						if tx.v1_control().is_some() {
							if settings.rate().is_some_and(|r| cost.get() > r.capacity()) {
								return Err(super::rate::excessive_cost());
							}
							// Legacy binding requires identical hold windows. The active
							// policy can supply a different heartbeat schedule only.
							ClaimDeadlines::new(started, resource.controls)?;
						}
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
							let controls = resource
								.bind_legacy(tx, layout, c::THROTTLER_ACQUIRE_LABEL)
								.await?;
							return match outcome {
								V1ThrottlerAcquireOutcome::Acquired {
									slot_index,
									circuit,
								} => {
									if matches!(circuit, CircuitGrant::Closed(_)) {
										activity::record_pending(
											tx,
											layout,
											resource.key,
											Pending {
												instance_id: &ctx.instance_id,
												capability: probe_cap_ref
													.ok_or_else(invalid_activity)?,
											},
										)
										.await?;
									}
									Ok(ThrottlerAcquireSqlOutcome::Acquired {
										slot_index,
										circuit,
										deadlines: ClaimDeadlines::new(started, controls)?,
									})
								}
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
							ctx,
							resource,
							started,
							key,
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
						deadlines,
					} => {
						let slot = match (slot_index, slot_capability, deadlines.slot) {
							(Some(slot_index), Some(capability), Some(usable_until)) => {
								Some(AcquiredSlot {
									slot_index,
									capability,
									usable_until,
								})
							}
							(None, None, None) => None,
							_ => return Err(invalid_activity()),
						};
						let settlement = if matches!(circuit, CircuitGrant::Closed(_)) {
							Some(Settlement::new(
								Arc::clone(&self.settlements),
								probe_capability.clone().ok_or_else(invalid_activity)?,
							))
						} else {
							None
						};
						let circuit = match circuit {
							CircuitGrant::Disabled => CircuitGrant::Disabled,
							CircuitGrant::Closed(epoch) => CircuitGrant::Closed(epoch),
							CircuitGrant::Probe(()) => {
								let (schedule, usable_until) =
									deadlines.probe.ok_or_else(invalid_activity)?;
								CircuitGrant::Probe(AcquiredProbe {
									token: RenewalTokens::Confirmed(
										probe_capability.ok_or_else(invalid_activity)?,
									),
									schedule,
									usable_until,
								})
							}
						};
						AcquireAttempt::Acquired(ThrottlerClaim {
							slot,
							circuit,
							settlement,
						})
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
			})
			.await
	}

	async fn try_renew(
		&self,
		claim: &mut Self::Claim,
	) -> Result<Option<Self::Claim>, ParanoidError> {
		let CircuitGrant::Probe(probe) = &mut claim.circuit else {
			return Ok(None);
		};
		let next_token = AcquisitionCapability::generate()?;
		let probe_usable_until =
			crate::invalid_input::local_deadline("probe_window", probe.schedule.window)?;
		let ctx = &self.ctx;
		let key = &self.key;
		let settings = self.policy.settings;
		let layout = &ctx.layout;
		let current_bytes = probe.token.confirmed().as_bytes();
		let next_bytes = next_token.as_bytes();
		let probe_max_hold_micros = probe.schedule.window.as_micros() as i64;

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
					self.policy.resource(key.as_str()),
					current_bytes,
					next_bytes,
					probe_max_hold_micros,
				)
				.await
			})
			.await;
		if let Err(error) = renewed {
			if error.commit_outcome_is_unknown() {
				probe.token = RenewalTokens::CommitUnknown {
					confirmed: probe.token.confirmed().clone(),
					proposed: next_token,
				};
			}
			return Err(error);
		}
		if !renewed? {
			return Ok(None);
		}
		let slot = claim.slot.as_ref().map(|s| AcquiredSlot {
			slot_index: s.slot_index,
			capability: s.capability.clone(),
			usable_until: s.usable_until,
		});

		Ok(Some(ThrottlerClaim {
			settlement: None,
			slot,
			circuit: CircuitGrant::Probe(AcquiredProbe {
				schedule: probe.schedule,
				token: RenewalTokens::Confirmed(next_token),
				usable_until: probe_usable_until,
			}),
		}))
	}

	async fn release(&self, claim: &Self::Claim) -> Result<bool, ParanoidError> {
		if claim.slot.is_none() && matches!(claim.circuit, CircuitGrant::Disabled) {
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
		if claim.slot.is_none() && matches!(claim.circuit, CircuitGrant::Disabled) {
			return Ok(Some(ClaimRelease::Released));
		}
		let ctx = &self.ctx;
		let key = &self.key;
		let layout = &ctx.layout;
		let settings = self.policy.settings;
		if let Some(slot) = &claim.slot
			&& matches!(claim.circuit, CircuitGrant::Disabled)
			&& ctx.mode.load() == crate::installation::mode::RuntimeMode::V2Native
		{
			let released = ctx
				.write_single(
					&ctx.background_pool,
					c::THROTTLER_RECORD_OUTCOME_LABEL,
					async |_| Ok(None),
					|| {
						release_permit_query(
							layout,
							c::GATE_KIND_THROTTLER,
							key.as_str(),
							slot.slot_index,
							slot.capability.as_bytes(),
						)
					},
					async |_, row| decode_permit_release(row),
				)
				.await?;
			return Ok(Some(if released {
				ClaimRelease::Released
			} else {
				ClaimRelease::NotHeld
			}));
		}
		let (owned, authorized) = ctx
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
						CircuitGrant::Probe(probe) => {
							CircuitGrant::Probe(probe.token.map(AcquisitionCapability::as_bytes))
						}
					};
					let authorized = match &claim.settlement {
						Some(receipt) => {
							activity::take_pending(
								tx,
								layout,
								key.as_str().as_bytes(),
								&receipt.capability,
							)
							.await?
						}
						None => true,
					};
					let outcome = if authorized {
						outcome
					} else {
						ThrottlerTaskOutcome::NotExecuted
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
						return Ok((
							if authorized {
								v1_owned
							} else {
								ThrottlerFinalization::CircuitLost
							},
							authorized,
						));
					}
					lazy_migrate_throttler(tx, ctx, key.as_str()).await?;
					let owned = finalize_throttler_v2(
						tx,
						layout,
						self.policy.resource(key.as_str()),
						key,
						claim,
						outcome,
						authorized,
					)
					.await?;
					Ok::<_, ParanoidError>((owned, authorized))
				},
			)
			.await?;
		if authorized && let Some(receipt) = &claim.settlement {
			receipt.confirmed()
		}
		Ok(match owned {
			ThrottlerFinalization::Complete => Some(ClaimRelease::Released),
			ThrottlerFinalization::SlotLost => Some(ClaimRelease::NotHeld),
			ThrottlerFinalization::CircuitLost => None,
		})
	}
}

struct ClaimDeadlines {
	slot: Option<Instant>,
	probe: Option<(RenewalSchedule, Instant)>,
}

impl ClaimDeadlines {
	fn new(started: Instant, controls: Controls) -> Result<Self, ParanoidError> {
		let slot = controls
			.concurrency
			.map(|limit| {
				started
					.checked_add(limit.max_hold_duration())
					.ok_or_else(|| {
						ParanoidError::overflow(
							"throttler permit deadline exceeds the local monotonic clock",
						)
					})
			})
			.transpose()?;
		let probe = controls
			.circuit
			.map(|circuit| {
				started
					.checked_add(circuit.renewal.window)
					.map(|deadline| (circuit.renewal, deadline))
					.ok_or_else(|| {
						ParanoidError::overflow(
							"throttler probe deadline exceeds the local monotonic clock",
						)
					})
			})
			.transpose()?;
		Ok(Self { slot, probe })
	}
}

enum ThrottlerAcquireSqlOutcome {
	Acquired {
		slot_index: Option<i32>,
		circuit: CircuitGrant<()>,
		deadlines: ClaimDeadlines,
	},
	Throttled {
		retry_after: Option<Duration>,
	},
	CircuitOpen,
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

fn status(state: &Activity) -> Result<ThrottlerStatus, ParanoidError> {
	let controls = state.version.controls;
	let (available_tokens, available_whole_tokens) = match (state.balance, controls.rate) {
		(Some(balance), Some(rate)) => throttler_available_tokens(
			crate::fleet::rate::ResolvedRateLimit(rate),
			u128::from_be_bytes(balance.credit_units),
			balance.refilled_at,
			state.now,
		)
		.ok_or_else(invalid_activity)?,
		(None, None) => (0., 0),
		_ => return Err(invalid_activity()),
	};
	let circuit_state = match &state.circuit {
		Circuit::Disabled | Circuit::Closed { .. } => CircuitState::Closed,
		Circuit::Probe { expires_at, .. } if *expires_at > state.now => CircuitState::HalfOpen,
		Circuit::Probe { .. } | Circuit::Open { .. } => CircuitState::Open,
	};
	Ok(ThrottlerStatus {
		available_tokens,
		available_whole_tokens,
		rate_capacity: controls.rate.map_or(0., |r| f64::from(r.capacity.get())),
		current_concurrency: state
			.live_slots
			.try_into()
			.map_err(|_| invalid_activity())?,
		concurrency_capacity: controls.concurrency.map_or(0, |c| c.capacity()),
		circuit_state,
		consecutive_failures: state.circuit.failures() as u32,
	})
}

async fn set_circuit_manual_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	resource: Resource<'_>,
	open: bool,
) -> Result<(), ParanoidError> {
	let label = c::THROTTLER_RECORD_OUTCOME_LABEL;
	let mut state = resource.lock(tx, layout, label).await?;
	if state.reserved && !open {
		return resource.discard_reservation(tx, layout, label).await;
	}
	state.circuit = if open {
		Circuit::Open {
			failures: state
				.version
				.controls
				.circuit
				.ok_or_else(invalid_activity)?
				.threshold,
			opened_at: state.now,
		}
	} else {
		Circuit::closed()?
	};
	resource.store(tx, layout, &state, None, label).await
}

#[allow(clippy::too_many_arguments)]
async fn acquire_throttler_v2(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	resource: Resource<'_>,
	started: Instant,
	key: &ThrottlerKey,
	cost: NonZeroU32,
	holder: Option<&HolderId>,
	slot_capability: Option<&AcquisitionCapability>,
	circuit_capability: Option<&AcquisitionCapability>,
) -> Result<ThrottlerAcquireSqlOutcome, ParanoidError> {
	let layout = &ctx.layout;
	let label = c::THROTTLER_ACQUIRE_LABEL;
	let mut state = resource.lock(tx, layout, label).await?;
	let controls = state.version.controls;
	let deadlines = ClaimDeadlines::new(started, controls)?;
	let now = state.now;
	let charge = controls.rate.map(|_| state.charge(cost)).transpose()?;
	let grant = match &state.circuit {
		Circuit::Disabled => Some(CircuitGrant::Disabled),
		Circuit::Closed { epoch, .. } => Some(CircuitGrant::Closed(*epoch)),
		Circuit::Open { opened_at, .. } => {
			let limits = controls.circuit.ok_or_else(invalid_activity)?;
			(now >= opened_at.saturating_add(limits.recovery_micros))
				.then_some(CircuitGrant::Probe(()))
		}
		Circuit::Probe { expires_at, .. } => {
			(*expires_at <= now).then_some(CircuitGrant::Probe(()))
		}
	};
	let mut next_balance = None;
	let mut slot_index = None;
	let mut denial = None;
	if grant.is_some() {
		if let Some(charge) = charge {
			match charge {
				Charge::Allowed(balance) => next_balance = Some(balance),
				Charge::RetryAfter(delay) => {
					denial = Some(ThrottlerAcquireSqlOutcome::Throttled {
						retry_after: Some(delay),
					})
				}
			}
		}
		if denial.is_none()
			&& let Some(limit) = controls.concurrency
		{
			slot_index = acquire_gate_permit_v2(
				tx,
				layout,
				c::GATE_KIND_THROTTLER,
				key.as_str(),
				limit.capacity_i32(),
				limit.max_hold_micros(),
				holder.ok_or_else(invalid_activity)?,
				slot_capability.ok_or_else(invalid_activity)?.as_bytes(),
				now,
				label,
			)
			.await?;
			if slot_index.is_none() {
				denial = Some(ThrottlerAcquireSqlOutcome::Throttled { retry_after: None })
			}
		}
	} else {
		denial = Some(ThrottlerAcquireSqlOutcome::CircuitOpen)
	}
	if let Some(denial) = denial {
		if state.converted || state.reserved {
			resource.store(tx, layout, &state, None, label).await?
		}
		return Ok(denial);
	}
	let grant = grant.ok_or_else(invalid_activity)?;
	let pending = match &grant {
		CircuitGrant::Disabled => None,
		CircuitGrant::Closed(_) => Some(Pending {
			instance_id: &ctx.instance_id,
			capability: circuit_capability.ok_or_else(invalid_activity)?,
		}),
		CircuitGrant::Probe(()) => {
			let (Circuit::Open {
				opened_at,
				failures,
			}
			| Circuit::Probe {
				opened_at,
				failures,
				..
			}) = state.circuit
			else {
				return Err(invalid_activity());
			};
			state.circuit = Circuit::Probe {
				opened_at,
				failures,
				holder: holder.ok_or_else(invalid_activity)?.as_str().to_owned(),
				token_hash: hash_gate_probe_token(
					circuit_capability.ok_or_else(invalid_activity)?.as_bytes(),
				),
				expires_at: now
					.checked_add(
						controls
							.circuit
							.ok_or_else(invalid_activity)?
							.renewal
							.window
							.as_micros() as i64,
					)
					.ok_or_else(invalid_activity)?,
			};
			None
		}
	};
	state.balance = next_balance;
	resource.store(tx, layout, &state, pending, label).await?;
	Ok(ThrottlerAcquireSqlOutcome::Acquired {
		slot_index,
		circuit: grant,
		deadlines,
	})
}

async fn renew_probe_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	resource: Resource<'_>,
	current: &[u8; 32],
	next: &[u8; 32],
	hold_micros: i64,
) -> Result<bool, ParanoidError> {
	let label = c::THROTTLER_RENEW_LABEL;
	let mut state = resource.lock(tx, layout, label).await?;
	let mut renewed = false;
	if let Circuit::Probe {
		token_hash,
		expires_at,
		..
	} = &mut state.circuit
		&& *expires_at > state.now
		&& bool::from(token_hash.ct_eq(&hash_gate_probe_token(current)))
	{
		*token_hash = hash_gate_probe_token(next);
		*expires_at = state
			.now
			.checked_add(hold_micros)
			.ok_or_else(invalid_activity)?;
		renewed = true;
	}
	if state.reserved {
		resource.discard_reservation(tx, layout, label).await?
	} else if renewed || state.converted {
		resource.store(tx, layout, &state, None, label).await?
	}
	Ok(renewed)
}

fn settle_circuit(
	state: &mut Activity,
	grant: &CircuitGrant<AcquiredProbe>,
	outcome: ThrottlerTaskOutcome,
) -> Result<bool, ParanoidError> {
	let limits = state
		.version
		.controls
		.circuit
		.ok_or_else(invalid_activity)?;
	let now = state.now;
	state.circuit = match (&state.circuit, grant) {
		(Circuit::Closed { epoch, failures }, CircuitGrant::Closed(expected))
			if bool::from(epoch.ct_eq(expected)) =>
		{
			let count = match outcome {
				ThrottlerTaskOutcome::NotExecuted => return Ok(true),
				ThrottlerTaskOutcome::Succeeded => 0,
				ThrottlerTaskOutcome::Failed => failures.saturating_add(1),
			};
			if count >= limits.threshold {
				Circuit::Open {
					opened_at: now,
					failures: count,
				}
			} else {
				Circuit::Closed {
					epoch: *epoch,
					failures: count,
				}
			}
		}
		(
			Circuit::Probe {
				token_hash,
				expires_at,
				opened_at,
				failures,
				..
			},
			CircuitGrant::Probe(probe),
		) if *expires_at > now
			&& probe
				.token
				.matches(|token| token_hash.ct_eq(&hash_gate_probe_token(token.as_bytes()))) =>
		{
			match outcome {
				ThrottlerTaskOutcome::NotExecuted => Circuit::Open {
					opened_at: *opened_at,
					failures: *failures,
				},
				ThrottlerTaskOutcome::Succeeded => Circuit::closed()?,
				ThrottlerTaskOutcome::Failed => Circuit::Open {
					opened_at: now,
					failures: failures.saturating_add(1),
				},
			}
		}
		_ => return Ok(false),
	};
	Ok(true)
}

async fn finalize_throttler_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	resource: Resource<'_>,
	key: &ThrottlerKey,
	claim: &ThrottlerClaim,
	outcome: ThrottlerTaskOutcome,
	authorized: bool,
) -> Result<ThrottlerFinalization, ParanoidError> {
	let mut accepted = authorized;
	if accepted && !matches!(claim.circuit, CircuitGrant::Disabled) {
		let label = c::THROTTLER_RECORD_OUTCOME_LABEL;
		let mut state = resource.lock(tx, layout, label).await?;
		let previous = state.circuit.failures();
		accepted = settle_circuit(&mut state, &claim.circuit, outcome)?;
		if state.reserved {
			resource.discard_reservation(tx, layout, label).await?
		} else if state.converted
			|| (accepted
				&& (previous != state.circuit.failures() || claim.circuit.probe().is_some()))
		{
			resource.store(tx, layout, &state, None, label).await?;
		}
	}
	if let Some(slot) = &claim.slot {
		let released = release_gate_permit_v2(
			tx,
			layout,
			c::GATE_KIND_THROTTLER,
			key.as_str(),
			slot.slot_index,
			slot.capability.as_bytes(),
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

/// The caller must either release without running or settle the provider
/// outcome. The guard handles abandonment during either path.
pub(crate) struct ProviderPermit {
	guard: ActiveClaimGuard<ThrottlerClaimBackend>,
	has_circuit: bool,
}

impl ProviderPermit {
	pub(crate) async fn context(&self) -> Result<ClaimContext, ParanoidError> {
		self.guard.context(|_| ()).await
	}

	pub(crate) async fn release(self) -> ClaimRelease {
		self.guard.release().await.release
	}

	pub(crate) async fn finish(self, result: Result<(), ()>) -> ThrottlerTaskResult<(), ()> {
		settle_throttled(self.guard, result, self.has_circuit).await
	}
}

pub(crate) enum ProviderAdmission {
	Acquired(ProviderPermit),
	Busy {
		denial: ThrottlerDenial,
		retry_after: Duration,
	},
	Stopped,
}

impl PgThrottler {
	/// One interruptible attempt. The durable caller owns scheduling after
	/// a denial, using the same hint or jitter as a waiting Fleet caller.
	pub(crate) async fn acquire_provider_permit(
		&self,
		interval: PgAcquireRetryInterval,
		stop: impl Future<Output = ()>,
		owner: &Arc<RuntimeLifecycle>,
		lease_stop: &tokio::sync::watch::Receiver<bool>,
	) -> Result<ProviderAdmission, ParanoidError> {
		let mut shutdown = self.ctx.lifecycle.subscribe_shutdown();
		tokio::pin!(stop);
		let attempt = self
			.supervisor()
			.drain_with_worker(owner, lease_stop)
			.run_cancellable_attempt(&mut stop, &mut shutdown)
			.await?;
		Ok(match attempt {
			Some(AcquireAttempt::Acquired(guard)) => ProviderAdmission::Acquired(ProviderPermit {
				guard,
				has_circuit: self.policy.settings.circuit().is_some(),
			}),
			Some(AcquireAttempt::Busy {
				detail,
				retry_after_hint,
			}) => ProviderAdmission::Busy {
				denial: detail,
				retry_after: AcquireWaitPolicy::FixedWithHint { interval }
					.retry_delay(retry_after_hint)?,
			},
			Some(AcquireAttempt::Rejected(never)) => match never {},
			None => ProviderAdmission::Stopped,
		})
	}
}
