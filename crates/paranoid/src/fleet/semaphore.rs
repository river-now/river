//! Distributed concurrency limits with shared versioned policies.
pub mod model;

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use tokio::time::Instant;

use super::gates::activity;
use super::{PgGateGroup, PgGatePolicy};
use crate::contract::constants as c;
use crate::db::{Database, Read, Write};
use crate::error::ParanoidError;
use crate::fleet::ConcurrencyLimit;
use crate::fleet::acquisition_capability::AcquisitionCapability;
use crate::fleet::gates::{acquire_gate_permit_v2, decode_permit_release, release_permit_query};
use crate::fleet::supervisor::{
	AcquireAttempt, AcquireWaitPolicy, BackendAcquireResult, ClaimBackend, ClaimContext,
	ClaimRegistration, ClaimRenewalPolicy, OwnedClaim, RunUntilStoppedResult, TaskResult,
	TaskSupervisor, TryRunResult,
};
use crate::fleet::{HolderId, PgAcquireRetryInterval, SemaphoreKey};
use crate::installation::context::RuntimeContext;
pub use model::{SemaphoreClaimSnapshot, SemaphoreStatus};

/// One resource governed by a shared semaphore policy.
///
/// Semaphore slots have a fixed maximum hold window and are not renewed automatically. A run
/// watches local slot expiry and runtime shutdown, and releases its slot on task completion or
/// future drop using its private 32-byte capability token.
#[derive(Clone)]
pub struct PgSemaphore {
	ctx: Arc<RuntimeContext>,
	key: SemaphoreKey,
	policy: Arc<PgGatePolicy<ConcurrencyLimit>>,
}

impl PgSemaphore {
	pub(crate) fn new(group: PgGateGroup<ConcurrencyLimit>, key: SemaphoreKey) -> Self {
		Self {
			ctx: group.ctx,
			policy: group.policy,
			key,
		}
	}

	/// Returns the resource key.
	pub fn key(&self) -> &SemaphoreKey {
		&self.key
	}

	/// This binary's proposal. Use [Self::fetch_status] for the active capacity.
	pub fn policy(&self) -> &PgGatePolicy<ConcurrencyLimit> {
		&self.policy
	}

	/// Reports active capacity and live slots, including holders above a reduced capacity.
	pub async fn fetch_status(
		&self,
		database: impl Database<Read>,
	) -> Result<SemaphoreStatus, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let label = c::SEMAPHORE_FETCH_STATUS_LABEL;
		self.ctx
			.read(database, label, async |tx| {
				tx.storage_mode().require_v2_storage()?;
				let state = activity::status(
					tx,
					&self.ctx.layout,
					self.policy.resource(self.key.as_str()),
					None,
					label,
				)
				.await?;
				Ok(SemaphoreStatus {
					current_count: state.live_slots.cast_unsigned(),
					capacity: state
						.version
						.controls
						.concurrency
						.expect("semaphore policy")
						.capacity(),
				})
			})
			.await
	}

	/// Revokes all slots on this resource without changing its policy.
	pub async fn reset(&self, database: impl Database<Write>) -> Result<u64, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let label = c::SEMAPHORE_RELEASE_LABEL;
		self.ctx
			.write_with_savepoint(database, label, async |tx| {
				tx.storage_mode().require_v2_storage()?;
				self.policy
					.resource(self.key.as_str())
					.reset(tx, &self.ctx.layout, label)
					.await
			})
			.await
	}

	/// Attempts once to acquire a slot, runs `task_fn`, and releases the slot.
	pub fn try_run_task<T, E, TaskFn>(
		&self,
		task_fn: TaskFn,
	) -> impl Future<Output = Result<TryRunResult<TaskResult<T, E>>, ParanoidError>>
	where
		TaskFn: AsyncFnOnce(ClaimContext<SemaphoreClaimSnapshot>) -> Result<T, E>,
	{
		let supervisor = self.supervisor();
		let task_fn = Box::new(task_fn);
		async move {
			supervisor
				.try_run_release_boxed(SemaphoreSlotClaim::snapshot, task_fn)
				.await
		}
	}

	/// Waits using `retry_interval` until a slot is acquired, runs `task_fn`, and releases it.
	pub fn run_task<T, E, TaskFn>(
		&self,
		retry_interval: PgAcquireRetryInterval,
		task_fn: TaskFn,
	) -> impl Future<Output = Result<TaskResult<T, E>, ParanoidError>>
	where
		TaskFn: AsyncFnOnce(ClaimContext<SemaphoreClaimSnapshot>) -> Result<T, E>,
	{
		let supervisor = self.supervisor();
		let wait_policy = AcquireWaitPolicy::FixedWithHint {
			interval: retry_interval,
		};
		let task_fn = Box::new(task_fn);
		async move {
			supervisor
				.run_waiting_release_boxed(wait_policy, SemaphoreSlotClaim::snapshot, task_fn)
				.await
		}
	}

	/// Waits using `retry_interval` until a slot is acquired or `stop_signal` resolves, then
	/// runs `task_fn` and releases the slot.
	pub fn run_task_until_stopped<T, E, StopSignal, TaskFn>(
		&self,
		retry_interval: PgAcquireRetryInterval,
		stop_signal: StopSignal,
		task_fn: TaskFn,
	) -> impl Future<Output = Result<RunUntilStoppedResult<TaskResult<T, E>>, ParanoidError>>
	where
		StopSignal: Future<Output = ()>,
		TaskFn: AsyncFnOnce(ClaimContext<SemaphoreClaimSnapshot>) -> Result<T, E>,
	{
		let supervisor = self.supervisor();
		let wait_policy = AcquireWaitPolicy::FixedWithHint {
			interval: retry_interval,
		};
		let task_fn = Box::new(task_fn);
		async move {
			supervisor
				.run_until_stopped_release_boxed(
					wait_policy,
					stop_signal,
					SemaphoreSlotClaim::snapshot,
					task_fn,
				)
				.await
		}
	}

	fn supervisor(&self) -> TaskSupervisor<SemaphoreClaimBackend> {
		TaskSupervisor::new(
			SemaphoreClaimBackend {
				ctx: Arc::clone(&self.ctx),
				key: self.key.clone(),
				policy: Arc::clone(&self.policy),
			},
			Arc::clone(&self.ctx.lifecycle),
		)
	}
}

impl fmt::Debug for PgSemaphore {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgSemaphore")
			.field("key", &self.key)
			.field("policy", &self.policy)
			.finish()
	}
}

struct SemaphoreSlotClaim {
	semaphore_key: SemaphoreKey,
	slot_index: i32,
	holder_id: HolderId,
	capability: AcquisitionCapability,
	usable_until: Instant,
}

impl SemaphoreSlotClaim {
	fn snapshot(&self) -> SemaphoreClaimSnapshot {
		let index = u32::try_from(self.slot_index).expect("a permit slot index is nonnegative");
		SemaphoreClaimSnapshot {
			semaphore_key: self.semaphore_key.clone(),
			slot_index: index,
			holder_id: self.holder_id.clone(),
		}
	}
}

impl OwnedClaim for SemaphoreSlotClaim {
	fn usable_until(&self) -> Option<Instant> {
		Some(self.usable_until)
	}
}

struct SemaphoreClaimBackend {
	ctx: Arc<RuntimeContext>,
	key: SemaphoreKey,
	policy: Arc<PgGatePolicy<ConcurrencyLimit>>,
}

impl ClaimBackend for SemaphoreClaimBackend {
	type Claim = SemaphoreSlotClaim;
	type BusyDetail = ();
	type RejectReason = std::convert::Infallible;
	type FinalizeInput = ();
	type FinalizeOutput = ();

	fn renewal_policy(&self, _claim: &Self::Claim) -> ClaimRenewalPolicy {
		ClaimRenewalPolicy::NoRenewal
	}

	async fn try_acquire(
		&self,
		registration: ClaimRegistration<Self>,
	) -> BackendAcquireResult<Self> {
		registration
			.in_transaction(&self.ctx.app_pool, c::SEMAPHORE_ACQUIRE_LABEL, async |tx| {
				let holder_id = crate::fleet::HolderPrefix::generate_holder_id_for_prefix(
					&self.ctx.holder_prefix,
				)?;
				let capability = AcquisitionCapability::generate()?;
				let ctx = &self.ctx;
				let resource = self.policy.resource(self.key.as_str());
				let label = c::SEMAPHORE_ACQUIRE_LABEL;
				let started = Instant::now();
				let acquired = ctx
					.write(tx, label, async |tx| {
						tx.storage_mode().require_v2_storage()?;
						let state = resource.lock(tx, &ctx.layout, label).await?;
						let limit = state
							.version
							.controls
							.concurrency
							.expect("semaphore policy");
						let usable_until = started
							.checked_add(limit.max_hold_duration())
							.ok_or_else(|| {
								ParanoidError::overflow("semaphore deadline overflow")
							})?;
						let slot = acquire_gate_permit_v2(
							tx,
							&ctx.layout,
							c::GATE_KIND_SEMAPHORE,
							self.key.as_str(),
							limit.capacity_i32(),
							limit.max_hold_micros(),
							&holder_id,
							capability.as_bytes(),
							state.now,
							label,
						)
						.await?;
						if slot.is_some() || state.reserved || state.converted {
							resource.store(tx, &ctx.layout, &state, None, label).await?
						}
						Ok::<_, ParanoidError>(slot.map(|slot| (slot, usable_until)))
					})
					.await?;

				match acquired {
					Some((slot_index, usable_until)) => {
						Ok(AcquireAttempt::Acquired(SemaphoreSlotClaim {
							semaphore_key: self.key.clone(),
							slot_index,
							holder_id,
							capability,
							usable_until,
						}))
					}
					None => Ok(AcquireAttempt::Busy {
						retry_after_hint: None,
						detail: (),
					}),
				}
			})
			.await
	}

	async fn try_renew(
		&self,
		_claim: &mut Self::Claim,
	) -> Result<Option<Self::Claim>, ParanoidError> {
		Ok(None)
	}

	async fn release(&self, claim: &Self::Claim) -> Result<bool, ParanoidError> {
		let ctx = &self.ctx;
		let layout = &ctx.layout;
		let key = &self.key;
		let slot_index = claim.slot_index;
		let token = claim.capability.as_bytes();
		ctx.write_single(
			&ctx.background_pool,
			c::SEMAPHORE_RELEASE_LABEL,
			async |tx| {
				tx.storage_mode().require_v2_storage()?;
				Ok(None)
			},
			|| {
				release_permit_query(
					layout,
					c::GATE_KIND_SEMAPHORE,
					key.as_str(),
					slot_index,
					token,
				)
			},
			async |_, row| decode_permit_release(row),
		)
		.await
	}

	async fn finalize_and_release(
		&self,
		claim: &Self::Claim,
		_input: (),
	) -> Result<Option<()>, ParanoidError> {
		let released = self.release(claim).await?;
		Ok(released.then_some(()))
	}
}
