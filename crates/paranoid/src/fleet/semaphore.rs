//! Distributed dynamic-capacity semaphore backed by `paranoid_gates` (`GATE_KIND_SEMAPHORE`)
//! and `paranoid_gate_permits`, coordinated by [`TaskSupervisor`].

pub mod model;

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use tokio::time::Instant;

use crate::contract::constants as c;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::{Database, Read, Tx, Write, owned_portable_query};
use crate::error::ParanoidError;
use crate::fleet::ConcurrencyLimit;
use crate::fleet::acquisition_capability::AcquisitionCapability;
use crate::fleet::gates::{acquire_gate_permit_v2, release_gate_permit_v2};
use crate::fleet::supervisor::{
	AcquireAttempt, AcquireWaitPolicy, ClaimBackend, ClaimContext, ClaimRenewalPolicy, OwnedClaim,
	RunUntilStoppedResult, TaskResult, TaskSupervisor, TryRunResult,
};
use crate::fleet::{HolderId, PgAcquireRetryInterval, SemaphoreKey};
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::PgLayout;
pub use model::{SemaphoreClaimSnapshot, SemaphoreStatus};

/// One distributed dynamic-capacity semaphore backed by `paranoid_gates` and
/// `paranoid_gate_permits`.
///
/// Semaphore slots have a fixed maximum hold window and are not renewed automatically. A run
/// watches local slot expiry and runtime shutdown, and releases its slot on task completion or
/// future drop using its private 32-byte capability token.
#[derive(Clone)]
pub struct PgSemaphore {
	ctx: Arc<RuntimeContext>,
	key: SemaphoreKey,
	settings: ConcurrencyLimit,
}

impl PgSemaphore {
	pub(crate) fn new(
		ctx: Arc<RuntimeContext>,
		key: SemaphoreKey,
		settings: ConcurrencyLimit,
	) -> Self {
		Self { ctx, key, settings }
	}

	/// Returns the semaphore's key.
	pub fn key(&self) -> &SemaphoreKey {
		&self.key
	}

	/// Returns the settings verified against `paranoid_gates` on every operation.
	pub fn settings(&self) -> &ConcurrencyLimit {
		&self.settings
	}

	/// Reads the count of live slots and the configured capacity in one `SELECT`.
	///
	/// An absent semaphore reports `current_count = 0` without creating a row.
	pub async fn fetch_status(
		&self,
		database: impl Database<Read>,
	) -> Result<SemaphoreStatus, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let ctx = &self.ctx;
		let key = &self.key;
		let settings = self.settings;
		let layout = &ctx.layout;
		let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;

		ctx.read(database, c::SEMAPHORE_FETCH_STATUS_LABEL, async |tx| {
			crate::upgrade::from_v1::detect::require_v2_storage(tx)?;
			let kind = c::GATE_KIND_SEMAPHORE;
			let sql = audited_sql!(
				"WITH db_clock AS MATERIALIZED (SELECT {clock} AS now_micros), \
				 sem AS ( \
					SELECT format_version, concurrency_capacity, concurrency_max_hold_micros \
					FROM {gates_t} \
					WHERE kind OPERATOR(pg_catalog.=) {kind} \
					  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
				 ), \
				 slot_stats AS ( \
					SELECT \
						pg_catalog.max( \
							CASE \
								WHEN s.format_version OPERATOR(pg_catalog.<) 1 \
								  OR s.format_version OPERATOR(pg_catalog.>) {max_format_version} \
								THEN s.format_version \
								ELSE NULL::pg_catalog.int2 \
							END \
						) AS bad_slot_format_version, \
						pg_catalog.count(*) FILTER ( \
							WHERE s.expires_at IS NOT NULL \
							  AND s.expires_at OPERATOR(pg_catalog.>) db_clock.now_micros \
						)::pg_catalog.int8 AS live_count \
					FROM {permits_t} AS s, db_clock \
					WHERE s.gate_kind OPERATOR(pg_catalog.=) {kind} \
					  AND s.gate_key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
				 ) \
				 SELECT \
					sem.format_version, \
					sem.concurrency_capacity, \
					sem.concurrency_max_hold_micros, \
					slot_stats.bad_slot_format_version, \
					slot_stats.live_count \
				 FROM (SELECT 1) AS _one \
				 LEFT JOIN sem ON TRUE \
				 CROSS JOIN slot_stats",
				gates_t = &layout.gates,
				permits_t = &layout.gate_permits,
				kind = &kind,
				clock = &PgStatementMicrosSql,
				max_format_version = &max_format_version,
			);
			let row = tx
				.fetch_one_as(
					c::SEMAPHORE_FETCH_STATUS_LABEL,
					owned_portable_query(&sql).bind_validated(key.as_str()),
				)
				.await?;
			let current_count = decode_semaphore_count(row, settings)?;
			Ok(SemaphoreStatus {
				current_count,
				capacity: settings.capacity(),
			})
		})
		.await
	}

	/// Clears every occupied slot of this semaphore while preserving its stored settings,
	/// returning the number of cleared slots.
	pub async fn reset(&self, database: impl Database<Write>) -> Result<u64, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let ctx = &self.ctx;
		let key = &self.key;
		let settings = self.settings;
		let layout = &ctx.layout;
		let format_version = write_format_version();
		let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;

		ctx.write(database, c::SEMAPHORE_RELEASE_LABEL, async |tx| {
			crate::upgrade::from_v1::detect::require_v2_storage(tx)?;
			let kind = c::GATE_KIND_SEMAPHORE;
			let sql = audited_sql!(
				"WITH db_clock AS MATERIALIZED (SELECT {clock} AS now_micros), \
				 sem AS MATERIALIZED ( \
					SELECT format_version, concurrency_capacity, concurrency_max_hold_micros \
					FROM {gates_t} \
					WHERE kind OPERATOR(pg_catalog.=) {kind} \
					  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
				 ), \
				 bad_slot AS MATERIALIZED ( \
					SELECT pg_catalog.max(format_version) AS max_format_version \
					FROM {permits_t} \
					WHERE gate_kind OPERATOR(pg_catalog.=) {kind} \
					  AND gate_key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
					  AND (format_version OPERATOR(pg_catalog.<) 1 OR format_version OPERATOR(pg_catalog.>) {max_format_version}) \
				 ), \
				 cleared AS ( \
					UPDATE {permits_t} \
					SET \
						format_version = {format_version}, \
						holder_id = NULL, \
						token_hash = NULL, \
						expires_at = NULL, \
						updated_at = (SELECT now_micros FROM db_clock) \
					WHERE gate_kind OPERATOR(pg_catalog.=) {kind} \
					  AND gate_key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
					  AND (holder_id IS NOT NULL OR token_hash IS NOT NULL OR expires_at IS NOT NULL) \
					  AND NOT EXISTS (SELECT 1 FROM bad_slot WHERE max_format_version IS NOT NULL) \
					  AND NOT EXISTS ( \
						SELECT 1 FROM sem \
						WHERE format_version OPERATOR(pg_catalog.<) 1 \
						   OR format_version OPERATOR(pg_catalog.>) {max_format_version} \
						   OR concurrency_capacity IS DISTINCT FROM $2 \
						   OR concurrency_max_hold_micros IS DISTINCT FROM $3 \
					  ) \
					RETURNING 1 \
				 ) \
				 SELECT \
					sem.format_version, \
					sem.concurrency_capacity, \
					sem.concurrency_max_hold_micros, \
					(SELECT max_format_version FROM bad_slot) AS bad_slot_format_version, \
					(SELECT pg_catalog.count(*) FROM cleared)::pg_catalog.int8 AS cleared_count \
				 FROM (SELECT 1) AS _one \
				 LEFT JOIN sem ON TRUE",
				gates_t = &layout.gates,
				permits_t = &layout.gate_permits,
				kind = &kind,
				clock = &PgStatementMicrosSql,
				format_version = &format_version,
				max_format_version = &max_format_version,
			);
			let row = tx
				.fetch_one_as(
					c::SEMAPHORE_RELEASE_LABEL,
					owned_portable_query(&sql)
						.bind_validated(key.as_str())
						.bind_validated(settings.capacity_i32())
						.bind_validated(settings.max_hold_micros()),
				)
				.await?;
			decode_semaphore_count(row, settings)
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
				settings: self.settings,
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
			.field("settings", &self.settings)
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
	settings: ConcurrencyLimit,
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

	fn acquisition(&self) -> (&crate::db::Pool<Write>, &'static str) {
		(&self.ctx.app_pool, c::SEMAPHORE_ACQUIRE_LABEL)
	}

	async fn try_acquire(
		&self,
		tx: &mut Tx<'_, Write>,
	) -> Result<AcquireAttempt<Self::Claim, Self::BusyDetail, Self::RejectReason>, ParanoidError>
	{
		let holder_id =
			crate::fleet::HolderPrefix::generate_holder_id_for_prefix(&self.ctx.holder_prefix)?;
		let capability = AcquisitionCapability::generate()?;
		let usable_until = crate::invalid_input::local_deadline(
			"max_hold_duration",
			self.settings.max_hold_duration(),
		)?;
		let ctx = &self.ctx;
		let key = &self.key;
		let settings = self.settings;
		let layout = &ctx.layout;

		let acquired = ctx
			.write(tx, c::SEMAPHORE_ACQUIRE_LABEL, async |tx| {
				crate::upgrade::from_v1::detect::require_v2_storage(tx)?;
				ensure_semaphore_settings_v2(tx, layout, key, settings).await?;
				acquire_gate_permit_v2(
					tx,
					layout,
					c::GATE_KIND_SEMAPHORE,
					key.as_str(),
					settings.capacity_i32(),
					settings.max_hold_micros(),
					&holder_id,
					capability.as_bytes(),
					None,
					c::SEMAPHORE_ACQUIRE_LABEL,
				)
				.await
			})
			.await?;

		match acquired {
			Some(slot_index) => Ok(AcquireAttempt::Acquired(SemaphoreSlotClaim {
				semaphore_key: self.key.clone(),
				slot_index,
				holder_id,
				capability,
				usable_until,
			})),
			None => Ok(AcquireAttempt::Busy {
				retry_after_hint: None,
				detail: (),
			}),
		}
	}

	async fn try_renew(&self, _claim: &Self::Claim) -> Result<Option<Self::Claim>, ParanoidError> {
		Ok(None)
	}

	async fn release(&self, claim: &Self::Claim) -> Result<bool, ParanoidError> {
		let ctx = &self.ctx;
		let layout = &ctx.layout;
		let key = &self.key;
		let slot_index = claim.slot_index;
		let token = claim.capability.as_bytes();
		ctx.write(
			&ctx.background_pool,
			c::SEMAPHORE_RELEASE_LABEL,
			async |tx| {
				crate::upgrade::from_v1::detect::require_v2_storage(tx)?;
				release_gate_permit_v2(
					tx,
					layout,
					c::GATE_KIND_SEMAPHORE,
					key.as_str(),
					slot_index,
					token,
					true,
					c::SEMAPHORE_RELEASE_LABEL,
				)
				.await
			},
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

async fn ensure_semaphore_settings_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &SemaphoreKey,
	settings: ConcurrencyLimit,
) -> Result<(), ParanoidError> {
	let format_version = write_format_version();
	let kind = c::GATE_KIND_SEMAPHORE;
	let sql = audited_sql!(
		"WITH db_clock AS MATERIALIZED (SELECT {clock} AS now_micros), \
		 existing AS MATERIALIZED ( \
			SELECT format_version, concurrency_capacity, concurrency_max_hold_micros \
			FROM {table} \
			WHERE kind OPERATOR(pg_catalog.=) {kind} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ), \
		 inserted AS ( \
			INSERT INTO {table} (kind, key, format_version, concurrency_capacity, concurrency_max_hold_micros, updated_at) \
			SELECT {kind}, $1::pg_catalog.text COLLATE pg_catalog.\"C\", {format_version}, $2, $3, db_clock.now_micros \
			FROM db_clock \
			WHERE NOT EXISTS (SELECT 1 FROM existing) \
			ON CONFLICT (kind, key) DO NOTHING \
			RETURNING format_version, concurrency_capacity, concurrency_max_hold_micros \
		 ) \
		 SELECT \
			COALESCE(existing.format_version, inserted.format_version) AS format_version, \
			COALESCE(existing.concurrency_capacity, inserted.concurrency_capacity) AS cap, \
			COALESCE(existing.concurrency_max_hold_micros, inserted.concurrency_max_hold_micros) AS max_hold_micros \
		 FROM (SELECT 1) AS _one \
		 LEFT JOIN existing ON TRUE \
		 LEFT JOIN inserted ON TRUE",
		table = &layout.gates,
		kind = &kind,
		clock = &PgStatementMicrosSql,
		format_version = &format_version,
	);
	let (found_format_version, cap, hold): (Option<i16>, Option<i32>, Option<i64>) = tx
		.fetch_one_as(
			c::SEMAPHORE_ACQUIRE_LABEL,
			owned_portable_query(&sql)
				.bind_validated(key.as_str())
				.bind_validated(settings.capacity_i32())
				.bind_validated(settings.max_hold_micros()),
		)
		.await?;
	let (actual_format_version, cap, max_hold_micros) = if let Some(format_version) =
		found_format_version
	{
		(format_version, cap, hold)
	} else {
		// A competing insertion may not yet be visible to the original snapshot.
		let fallback_sql = audited_sql!(
			"SELECT format_version, concurrency_capacity, concurrency_max_hold_micros \
				 FROM {table} \
				 WHERE kind OPERATOR(pg_catalog.=) {kind} \
				   AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\"",
			table = &layout.gates,
			kind = &kind,
		);
		tx.fetch_one_as(
			c::SEMAPHORE_ACQUIRE_LABEL,
			owned_portable_query(&fallback_sql).bind_validated(key.as_str()),
		)
		.await?
	};
	check_row_format_version(actual_format_version)?;
	if cap != Some(settings.capacity_i32()) || max_hold_micros != Some(settings.max_hold_micros()) {
		return Err(semaphore_settings_mismatch());
	}
	Ok(())
}

fn semaphore_settings_mismatch() -> ParanoidError {
	ParanoidError::config_mismatch(
		"semaphore settings do not match stored settings in paranoid_gates",
	)
}

type SemaphoreCountRow = (Option<i16>, Option<i32>, Option<i64>, Option<i16>, i64);

fn decode_semaphore_count(
	(version, capacity, hold, bad_slot_version, count): SemaphoreCountRow,
	settings: ConcurrencyLimit,
) -> Result<u64, ParanoidError> {
	if let Some(version) = version {
		check_row_format_version(version)?;
		if capacity != Some(settings.capacity_i32()) || hold != Some(settings.max_hold_micros()) {
			return Err(semaphore_settings_mismatch());
		}
	}
	if let Some(version) = bad_slot_version {
		check_row_format_version(version)?;
	}
	u64::try_from(count).map_err(|_| ParanoidError::invalid_state("negative semaphore count"))
}
