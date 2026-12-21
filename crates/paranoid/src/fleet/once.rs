//! Distributed run-once coordination backed by `paranoid_leases` (`LEASE_DOMAIN_ONCE`).
//!
//! Supports both non-atomic task runs ([`PgOnce::try_run_task`], [`PgOnce::run_task`],
//! [`PgOnce::run_task_until_stopped`]) and atomic SQL task runs
//! ([`PgOnce::try_run_task_atomically`]) where caller database work, completion recording, and
//! lease release commit in one PostgreSQL transaction.

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use crate::contract::constants as c;
use crate::db::audited_sql::{PgClockMicrosSql, PgStatementMicrosSql};
use crate::db::{
	AccessMode, BorrowedTx, Database, Read, TransactionFailure, Tx, Write,
	finish_pool_owned_write_transaction_and_preserve_rollback_error, owned_portable_query,
};
use crate::error::{ClaimRelease, ParanoidError};
use crate::fleet::OnceKey;
use crate::fleet::lease::{
	FencingToken, HolderId, LeaseKey, PgLease, PgLeaseAcquireWaitOptions, PgLeaseClaim,
	PgLeaseHolder, PgLeaseRunOptions, Token, hash_lease_token,
};
use crate::fleet::namespace_keys::once_lease_key;
use crate::fleet::supervisor::{
	AcquireAttempt, ActiveClaimGuard, BackendAcquireResult, ClaimBackend, ClaimContext,
	ClaimFinalizeSettlement, ClaimRegistration, ClaimRenewalPolicy, CustomFinalizeAction,
	SingleAcquireOutcome, TaskSupervisor, WaitingAcquireOutcome,
};
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::PgLayout;

/// One distributed run-once coordinator backed by `paranoid_leases`.
#[derive(Clone)]
pub struct PgOnce {
	ctx: Arc<RuntimeContext>,
	key: OnceKey,
	lease_key: LeaseKey,
	lease_options: PgLeaseRunOptions,
}

impl PgOnce {
	pub(crate) fn new(
		ctx: Arc<RuntimeContext>,
		key: OnceKey,
		lease_options: PgLeaseRunOptions,
	) -> Self {
		let lease_key = once_lease_key(&key);
		Self {
			ctx,
			key,
			lease_key,
			lease_options,
		}
	}

	/// Returns the Once's key.
	pub fn key(&self) -> &OnceKey {
		&self.key
	}

	/// Reads the recorded Once completion, if any.
	pub async fn fetch_completion(
		&self,
		database: impl Database<Read>,
	) -> Result<Option<PgOnceCompletion>, ParanoidError> {
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		let lease_key = &self.lease_key;
		let ctx = &self.ctx;
		if let Some(pool) = ctx.native_pool(&database) {
			let row = ctx
				.mode
				.read_optional_native_point(
					&ctx.layout,
					pool,
					c::ONCE_FETCH_COMPLETION_LABEL,
					None,
					completion_query(&ctx.layout, lease_key),
				)
				.await?;
			return decode_completion_row(row);
		}
		ctx.read(database, c::ONCE_FETCH_COMPLETION_LABEL, async |tx| {
			tx.storage_mode().require_v2_storage()?;
			fetch_completion_v2(tx, &ctx.layout, lease_key).await
		})
		.await
	}

	// A completed Once is immutable. On a miss the lease statement always
	// checks completion again under its own transaction before granting authority.
	async fn completed(&self) -> Result<Option<PgOnceCompletion>, ParanoidError> {
		if self.ctx.mode.load() != crate::installation::mode::RuntimeMode::V2Native {
			return Ok(None);
		}
		self.fetch_completion(&self.ctx.app_pool).await
	}

	async fn acquire_once(&self) -> Result<SingleAcquireOutcome<OnceClaimBackend>, ParanoidError> {
		if let Some(completion) = self.completed().await? {
			return Ok(SingleAcquireOutcome::Rejected(completion));
		}
		self.supervisor().acquire_once().await
	}

	async fn acquire_until_stopped(
		&self,
		wait_options: PgLeaseAcquireWaitOptions,
		stop_signal: impl Future<Output = ()>,
	) -> Result<WaitingAcquireOutcome<OnceClaimBackend>, ParanoidError> {
		tokio::pin!(stop_signal);
		let mut shutdown = self.ctx.lifecycle.subscribe_shutdown();
		tokio::select! {
			biased;
			_ = shutdown.wait_for(|stopped| *stopped) => return Err(ParanoidError::runtime_stopped()),
			() = &mut stop_signal => return Ok(WaitingAcquireOutcome::Stopped),
			completion = self.completed() => {
				if let Some(completion) = completion? {
					return Ok(WaitingAcquireOutcome::Rejected(completion));
				}
			}
		}
		self.supervisor()
			.acquire_until_stopped(wait_options.wait_policy(), stop_signal)
			.await
	}

	/// Attempts once to acquire the Once's lease, runs `task_fn`, and atomically records
	/// completion and releases the lease on success.
	pub fn try_run_task<T, E, TaskFn>(
		&self,
		task_fn: TaskFn,
	) -> impl Future<Output = Result<PgOnceTryRunTaskResult<T, E>, ParanoidError>>
	where
		TaskFn: AsyncFnOnce(ClaimContext<PgLeaseHolder>) -> Result<T, E>,
	{
		self.try_run_task_boxed(Box::new(task_fn))
	}

	async fn try_run_task_boxed<T, E, TaskFn>(
		&self,
		task_fn: Box<TaskFn>,
	) -> Result<PgOnceTryRunTaskResult<T, E>, ParanoidError>
	where
		TaskFn: AsyncFnOnce(ClaimContext<PgLeaseHolder>) -> Result<T, E>,
	{
		match self.acquire_once().await? {
			SingleAcquireOutcome::Acquired(guard) => Ok(PgOnceTryRunTaskResult::Ran(
				run_acquired(guard, task_fn).await?,
			)),
			SingleAcquireOutcome::Busy { .. } => Ok(PgOnceTryRunTaskResult::AlreadyRunning),
			SingleAcquireOutcome::Rejected(completion) => {
				Ok(PgOnceTryRunTaskResult::AlreadyDone(completion))
			}
		}
	}

	/// Waits using `wait_options` until this run acquires the Once's lease or observes a recorded
	/// completion, then runs `task_fn` and records completion atomically with lease release.
	pub fn run_task<T, E, TaskFn>(
		&self,
		wait_options: PgLeaseAcquireWaitOptions,
		task_fn: TaskFn,
	) -> impl Future<Output = Result<PgOnceRunTaskResult<T, E>, ParanoidError>>
	where
		TaskFn: AsyncFnOnce(ClaimContext<PgLeaseHolder>) -> Result<T, E>,
	{
		self.run_task_boxed(wait_options, Box::new(task_fn))
	}

	async fn run_task_boxed<T, E, TaskFn>(
		&self,
		wait_options: PgLeaseAcquireWaitOptions,
		task_fn: Box<TaskFn>,
	) -> Result<PgOnceRunTaskResult<T, E>, ParanoidError>
	where
		TaskFn: AsyncFnOnce(ClaimContext<PgLeaseHolder>) -> Result<T, E>,
	{
		match self
			.acquire_until_stopped(wait_options, std::future::pending())
			.await?
		{
			WaitingAcquireOutcome::Acquired(guard) => Ok(PgOnceRunTaskResult::Ran(
				run_acquired(guard, task_fn).await?,
			)),
			WaitingAcquireOutcome::Rejected(completion) => {
				Ok(PgOnceRunTaskResult::AlreadyDone(completion))
			}
			WaitingAcquireOutcome::Stopped => {
				unreachable!("acquire_waiting without a stop signal never reports Stopped")
			}
		}
	}

	/// Waits using `wait_options` until this run acquires the Once's lease, observes a recorded
	/// completion, or `stop_signal` resolves, then runs `task_fn`.
	pub fn run_task_until_stopped<T, E, StopSignal, TaskFn>(
		&self,
		wait_options: PgLeaseAcquireWaitOptions,
		stop_signal: StopSignal,
		task_fn: TaskFn,
	) -> impl Future<Output = Result<PgOnceRunUntilStoppedResult<T, E>, ParanoidError>>
	where
		StopSignal: Future<Output = ()>,
		TaskFn: AsyncFnOnce(ClaimContext<PgLeaseHolder>) -> Result<T, E>,
	{
		self.run_task_until_stopped_boxed(wait_options, stop_signal, Box::new(task_fn))
	}

	async fn run_task_until_stopped_boxed<T, E, StopSignal, TaskFn>(
		&self,
		wait_options: PgLeaseAcquireWaitOptions,
		stop_signal: StopSignal,
		task_fn: Box<TaskFn>,
	) -> Result<PgOnceRunUntilStoppedResult<T, E>, ParanoidError>
	where
		StopSignal: Future<Output = ()>,
		TaskFn: AsyncFnOnce(ClaimContext<PgLeaseHolder>) -> Result<T, E>,
	{
		match self
			.acquire_until_stopped(wait_options, stop_signal)
			.await?
		{
			WaitingAcquireOutcome::Acquired(guard) => Ok(PgOnceRunUntilStoppedResult::Ran(
				run_acquired(guard, task_fn).await?,
			)),
			WaitingAcquireOutcome::Rejected(completion) => {
				Ok(PgOnceRunUntilStoppedResult::AlreadyDone(completion))
			}
			WaitingAcquireOutcome::Stopped => Ok(PgOnceRunUntilStoppedResult::Stopped),
		}
	}

	/// Attempts once to acquire the Once's lease and executes `task_fn` inside the same
	/// PostgreSQL transaction that records completion and releases the lease in `paranoid_leases`.
	///
	/// If `task_fn` returns `Err`, leadership is lost, or completion recording fails, the
	/// transaction rolls back so neither caller SQL nor the Once completion commits.
	/// A missing commit acknowledgement leaves both outcomes unknown.
	pub fn try_run_task_atomically<T, E, TaskFn>(
		&self,
		task_fn: TaskFn,
	) -> impl Future<Output = Result<PgOnceTryRunTaskResult<T, E>, ParanoidError>>
	where
		TaskFn: AsyncFnOnce(ClaimContext<PgLeaseHolder>, BorrowedTx<'_, '_>) -> Result<T, E>,
	{
		self.try_run_task_atomically_boxed(Box::new(task_fn))
	}

	async fn try_run_task_atomically_boxed<T, E, TaskFn>(
		&self,
		task_fn: Box<TaskFn>,
	) -> Result<PgOnceTryRunTaskResult<T, E>, ParanoidError>
	where
		TaskFn: AsyncFnOnce(ClaimContext<PgLeaseHolder>, BorrowedTx<'_, '_>) -> Result<T, E>,
	{
		let guard = match self.acquire_once().await? {
			SingleAcquireOutcome::Acquired(guard) => guard,
			SingleAcquireOutcome::Busy { .. } => return Ok(PgOnceTryRunTaskResult::AlreadyRunning),
			SingleAcquireOutcome::Rejected(completion) => {
				return Ok(PgOnceTryRunTaskResult::AlreadyDone(completion));
			}
		};

		let mut tx = match self
			.ctx
			.app_pool
			.begin_labeled_transaction(c::ONCE_COMPLETE_LABEL)
			.await
		{
			Ok(tx) => tx,
			Err(db_err) => {
				let _ = guard.release().await;
				return Err(ParanoidError::from_database_error(
					db_err.with_operation_label(c::ONCE_COMPLETE_LABEL),
				));
			}
		};

		let admission = async {
			self.ctx.admit(&mut tx).await?;
			guard.context(PgLeaseClaim::to_holder).await
		}
		.await;
		let task_ctx = match admission {
			Ok(context) => context,
			Err(error) => {
				let result = finish_pool_owned_write_transaction_and_preserve_rollback_error(
					c::ONCE_COMPLETE_LABEL,
					tx,
					Err(error),
					ParanoidError::from_database_error,
					ParanoidError::from_rollback_failure,
				)
				.await;
				let _ = guard.release().await;
				return result;
			}
		};
		self.ctx.lifecycle.admit_callback(&mut tx);
		let task_output = Box::pin((*task_fn)(task_ctx, BorrowedTx(&mut tx))).await;

		if let Err(app_err) = task_output {
			enum TaskFailedRollback {
				RolledBack,
				RollbackFailed(ParanoidError),
			}
			let rollback_result = finish_pool_owned_write_transaction_and_preserve_rollback_error(
				c::ONCE_COMPLETE_LABEL,
				tx,
				Err::<(), TaskFailedRollback>(TaskFailedRollback::RolledBack),
				|db_err| {
					TaskFailedRollback::RollbackFailed(ParanoidError::from_database_error(db_err))
				},
				|_, rollback_error| {
					TaskFailedRollback::RollbackFailed(ParanoidError::from_database_error(
						rollback_error,
					))
				},
			)
			.await;
			let settlement = guard.release().await;
			let completion = match rollback_result {
				Ok(()) | Err(TaskFailedRollback::RolledBack) => PgOnceCompletionResult::TaskFailed,
				Err(TaskFailedRollback::RollbackFailed(error)) => {
					PgOnceCompletionResult::Failed(error)
				}
			};
			return Ok(PgOnceTryRunTaskResult::Ran(PgOnceTaskResult {
				task: Err(app_err),
				completion,
				release: settlement.release,
			}));
		}

		let ctx = Arc::clone(&self.ctx);
		let lease_key = self.lease_key.clone();
		let (completion, release) = guard
			.finish_with_custom_finalize(async move |claim, was_lost| {
				enum AtomicRollback {
					Lost,
					AlreadyRecorded(PgOnceCompletion),
					Failed(ParanoidError),
				}
				let step_result: Result<PgOnceCompletion, AtomicRollback> = if was_lost {
					Err(AtomicRollback::Lost)
				} else {
					match complete_and_release_in_tx(&mut tx, &ctx.layout, &lease_key, claim).await
					{
						Ok(Some(OnceFinalizeOutcome::Recorded(completion))) => Ok(completion),
						Ok(Some(OnceFinalizeOutcome::AlreadyRecorded(existing))) => {
							Err(AtomicRollback::AlreadyRecorded(existing))
						}
						Ok(None) => Err(AtomicRollback::Lost),
						Err(error) => Err(AtomicRollback::Failed(error)),
					}
				};
				let lease_was_confirmed_not_held =
					!was_lost && matches!(step_result, Err(AtomicRollback::Lost));
				match finish_pool_owned_write_transaction_and_preserve_rollback_error(
					c::ONCE_COMPLETE_LABEL,
					tx,
					step_result,
					|db_err| AtomicRollback::Failed(ParanoidError::from_database_error(db_err)),
					|primary, rollback_error| match primary {
						AtomicRollback::Failed(error) => AtomicRollback::Failed(
							ParanoidError::from_rollback_failure(error, rollback_error),
						),
						AtomicRollback::Lost | AtomicRollback::AlreadyRecorded(_) => {
							AtomicRollback::Failed(ParanoidError::from_database_error(
								rollback_error,
							))
						}
					},
				)
				.await
				{
					Ok(completion) => (
						PgOnceCompletionResult::Recorded(completion),
						CustomFinalizeAction::AlreadySettled(ClaimRelease::Released),
					),
					Err(AtomicRollback::AlreadyRecorded(existing)) => (
						PgOnceCompletionResult::AlreadyRecorded(existing),
						CustomFinalizeAction::AlreadySettled(ClaimRelease::NotHeld),
					),
					Err(AtomicRollback::Lost) => (
						PgOnceCompletionResult::LeadershipLost,
						if lease_was_confirmed_not_held {
							CustomFinalizeAction::AlreadySettled(ClaimRelease::NotHeld)
						} else {
							CustomFinalizeAction::ReleaseNow
						},
					),
					Err(AtomicRollback::Failed(error)) => {
						let action = if error.commit_outcome_is_unknown() {
							CustomFinalizeAction::AlreadySettled(ClaimRelease::Unconfirmed)
						} else {
							CustomFinalizeAction::ReleaseNow
						};
						(PgOnceCompletionResult::Failed(error), action)
					}
				}
			})
			.await;

		Ok(PgOnceTryRunTaskResult::Ran(PgOnceTaskResult {
			task: task_output,
			completion,
			release,
		}))
	}

	fn supervisor(&self) -> TaskSupervisor<OnceClaimBackend> {
		TaskSupervisor::new(
			OnceClaimBackend {
				ctx: Arc::clone(&self.ctx),
				lease_key: self.lease_key.clone(),
				options: self.lease_options,
			},
			Arc::clone(&self.ctx.lifecycle),
		)
	}
}

impl fmt::Debug for PgOnce {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgOnce")
			.field("key", &self.key)
			.finish()
	}
}

async fn run_acquired<T, E, TaskFn>(
	guard: ActiveClaimGuard<OnceClaimBackend>,
	task_fn: Box<TaskFn>,
) -> Result<PgOnceTaskResult<T, E>, ParanoidError>
where
	TaskFn: AsyncFnOnce(ClaimContext<PgLeaseHolder>) -> Result<T, E>,
{
	let task_ctx = guard.context(PgLeaseClaim::to_holder).await?;
	let output = Box::pin((*task_fn)(task_ctx)).await;
	if output.is_err() {
		let settlement = guard.release().await;
		return Ok(PgOnceTaskResult {
			task: output,
			completion: PgOnceCompletionResult::TaskFailed,
			release: settlement.release,
		});
	}
	Ok(match guard.finalize_and_release((), true).await {
		ClaimFinalizeSettlement::Finalized {
			output: outcome, ..
		} => {
			let (completion, release) = match outcome {
				OnceFinalizeOutcome::Recorded(c) => {
					(PgOnceCompletionResult::Recorded(c), ClaimRelease::Released)
				}
				OnceFinalizeOutcome::AlreadyRecorded(c) => (
					PgOnceCompletionResult::AlreadyRecorded(c),
					ClaimRelease::NotHeld,
				),
			};
			PgOnceTaskResult {
				task: output,
				completion,
				release,
			}
		}
		ClaimFinalizeSettlement::ClaimLost { release } => PgOnceTaskResult {
			task: output,
			completion: PgOnceCompletionResult::LeadershipLost,
			release,
		},
		ClaimFinalizeSettlement::FinalizeFailed { error, release, .. } => PgOnceTaskResult {
			task: output,
			completion: PgOnceCompletionResult::Failed(error),
			release,
		},
	})
}

enum OnceFinalizeOutcome {
	Recorded(PgOnceCompletion),
	AlreadyRecorded(PgOnceCompletion),
}

struct OnceClaimBackend {
	ctx: Arc<RuntimeContext>,
	lease_key: LeaseKey,
	options: PgLeaseRunOptions,
}

impl ClaimBackend for OnceClaimBackend {
	type Claim = PgLeaseClaim;
	type BusyDetail = ();
	type RejectReason = PgOnceCompletion;
	type FinalizeInput = ();
	type FinalizeOutput = OnceFinalizeOutcome;

	fn renewal_policy(&self, _claim: &Self::Claim) -> ClaimRenewalPolicy {
		self.options.renewal_policy()
	}

	async fn try_acquire(
		&self,
		registration: ClaimRegistration<Self>,
	) -> BackendAcquireResult<Self> {
		let holder_id =
			crate::fleet::HolderPrefix::generate_holder_id_for_prefix(&self.ctx.holder_prefix)?;
		let lease_token = Token::generate()?;
		let duration = self.options.claim_duration();
		let usable_until = duration.deadline()?;
		let ctx = &self.ctx;
		let lease_key = &self.lease_key;

		ctx.write_single_then(
			&ctx.app_pool,
			c::LEASE_ACQUIRE_LABEL,
			async |tx| {
				tx.storage_mode().require_v2_storage()?;
				Ok(None)
			},
			|| {
				once_grant_query(
					&ctx.layout,
					lease_key,
					&holder_id,
					lease_token.as_bytes(),
					duration.positive_micros(),
				)
			},
			async |tx, row| validate_once_grant(tx, &ctx.layout, lease_key, row).await,
			|tx, outcome| {
				registration.register(
					tx,
					match outcome {
						OnceAcquireSqlOutcome::AlreadyDone(completion) => {
							AcquireAttempt::Rejected(completion)
						}
						OnceAcquireSqlOutcome::Acquired {
							fencing_token,
							expires_at,
						} => AcquireAttempt::Acquired(PgLeaseClaim::from_parts(
							self.lease_key.clone(),
							holder_id.clone(),
							fencing_token,
							lease_token.clone(),
							expires_at,
							usable_until,
						)),
						OnceAcquireSqlOutcome::Busy => AcquireAttempt::Busy {
							retry_after_hint: None,
							detail: (),
						},
					},
				)
			},
		)
		.await
	}

	async fn try_renew(
		&self,
		claim: &mut Self::Claim,
	) -> Result<Option<Self::Claim>, ParanoidError> {
		PgLease::new_with_domain(
			Arc::clone(&self.ctx),
			self.lease_key.clone(),
			c::LEASE_DOMAIN_ONCE,
		)
		.renew_managed(claim, self.options.claim_duration())
		.await
	}

	async fn release(&self, claim: &Self::Claim) -> Result<bool, ParanoidError> {
		PgLease::new_with_domain(
			Arc::clone(&self.ctx),
			self.lease_key.clone(),
			c::LEASE_DOMAIN_ONCE,
		)
		.release(&self.ctx.background_pool, claim)
		.await
	}

	async fn finalize_and_release(
		&self,
		claim: &Self::Claim,
		_input: (),
	) -> Result<Option<Self::FinalizeOutput>, ParanoidError> {
		let ctx = &self.ctx;
		let lease_key = &self.lease_key;
		ctx.write_single(
			&ctx.background_pool,
			c::ONCE_COMPLETE_LABEL,
			async |_| Ok(None),
			|| once_complete_query(&ctx.layout, lease_key, claim),
			async |_, row| decode_once_completion_outcome(row),
		)
		.await
	}
}

enum OnceAcquireSqlOutcome {
	AlreadyDone(PgOnceCompletion),
	Acquired {
		fencing_token: FencingToken,
		expires_at: i64,
	},
	Busy,
}

async fn fetch_completion_v2(
	tx: &mut Tx<'_, impl AccessMode>,
	layout: &PgLayout,
	lease_key: &LeaseKey,
) -> Result<Option<PgOnceCompletion>, ParanoidError> {
	decode_completion_row(
		tx.fetch_optional_as(
			c::ONCE_FETCH_COMPLETION_LABEL,
			completion_query(layout, lease_key),
		)
		.await?,
	)
}

fn completion_query(layout: &PgLayout, lease_key: &LeaseKey) -> crate::db::PortableQuery {
	let domain = c::LEASE_DOMAIN_ONCE;
	let sql = audited_sql!(
		"SELECT format_version, completion_holder_id, completion_fencing_token, completed_at \
		 FROM {table} \
		 WHERE domain OPERATOR(pg_catalog.=) {domain} \
		   AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\"",
		table = &layout.leases,
		domain = &domain,
	);
	owned_portable_query(sql).bind_validated(lease_key.as_str())
}

type CompletionRow = (i16, Option<String>, Option<i64>, Option<i64>);

fn decode_completion_row(
	row: Option<CompletionRow>,
) -> Result<Option<PgOnceCompletion>, ParanoidError> {
	let Some((format_version, holder, fencing, at)) = row else {
		return Ok(None);
	};
	check_row_format_version(format_version)?;
	decode_optional_completion(holder, fencing, at)
}

fn once_grant_query(
	layout: &PgLayout,
	lease_key: &LeaseKey,
	holder_id: &HolderId,
	lease_token: &[u8; 32],
	duration_micros: i64,
) -> crate::db::PortableQuery {
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let domain = c::LEASE_DOMAIN_ONCE;
	let token_hash = hash_lease_token(lease_token);
	let sql = audited_sql!(
		"db_clock AS MATERIALIZED (SELECT {clock} AS now_micros), \
		 existing AS MATERIALIZED ( \
			SELECT format_version, completion_holder_id, completion_fencing_token, completed_at, expires_at \
			FROM {lease_t} \
			WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ), \
		 grantable AS MATERIALIZED ( \
			SELECT $1::pg_catalog.text AS requested_key FROM eligible, db_clock \
			WHERE NOT EXISTS ( \
				SELECT 1 FROM existing \
				WHERE format_version OPERATOR(pg_catalog.<) 1 \
				   OR format_version OPERATOR(pg_catalog.>) {max_format_version} \
				   OR completed_at IS NOT NULL \
				   OR (expires_at IS NOT NULL AND expires_at OPERATOR(pg_catalog.>) db_clock.now_micros) \
			) \
		 ), \
		 acquired AS MATERIALIZED ( \
			SELECT granted.grant_token AS last_fencing_token, granted.grant_expires_at AS expires_at \
			FROM grantable e CROSS JOIN LATERAL {schema} . {grant_lease}( \
				{domain}, e.requested_key, $2::pg_catalog.text, $3::pg_catalog.bytea, $4::pg_catalog.int8, \
				NULL::pg_catalog.bytea, NULL::pg_catalog.bytea, NULL::pg_catalog.int8, \
				{write_format}, {max_format_version} \
			) granted \
		 ) \
		 SELECT \
			existing.format_version, \
			existing.completion_holder_id, \
			existing.completion_fencing_token, \
			existing.completed_at, \
			acquired.last_fencing_token, \
			acquired.expires_at, admission.* \
		 FROM admission \
		 LEFT JOIN existing ON TRUE \
		 LEFT JOIN acquired ON TRUE",
		lease_t = &layout.leases,
		domain = &domain,
		clock = &PgStatementMicrosSql,
		schema = layout.schema(),
		grant_lease = &layout.grant_lease,
		write_format = &write_format_version(),
		max_format_version = &max_format_version,
	);
	owned_portable_query(&sql)
		.bind_validated(lease_key.as_str())
		.bind_validated(holder_id.as_str())
		.bind_validated(token_hash.as_slice())
		.bind_validated(duration_micros)
}

type OnceGrantRow = (
	Option<i16>,
	Option<String>,
	Option<i64>,
	Option<i64>,
	Option<i64>,
	Option<i64>,
);

async fn validate_once_grant(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	lease_key: &LeaseKey,
	(format_version, holder, fencing, at, fencing_raw, expires_at): OnceGrantRow,
) -> Result<OnceAcquireSqlOutcome, ParanoidError> {
	if let Some(found) = format_version {
		check_row_format_version(found)?;
	}
	if let Some(completion) = decode_optional_completion(holder, fencing, at)? {
		return Ok(OnceAcquireSqlOutcome::AlreadyDone(completion));
	}
	if fencing_raw.is_some() != expires_at.is_some() {
		return Err(super::lease::incomplete_grant());
	}
	if let (Some(fencing_raw), Some(expires_at)) = (fencing_raw, expires_at) {
		let fencing_token = FencingToken::from_native(fencing_raw)?;
		return Ok(OnceAcquireSqlOutcome::Acquired {
			fencing_token,
			expires_at,
		});
	}

	// Re-check row after a conflict race: a concurrent holder may have completed the Once or
	// written a newer unsupported format_version between `existing` and `INSERT`.
	if let Some(completion) = fetch_completion_v2(tx, layout, lease_key).await? {
		return Ok(OnceAcquireSqlOutcome::AlreadyDone(completion));
	}
	Ok(OnceAcquireSqlOutcome::Busy)
}

async fn complete_and_release_in_tx(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	lease_key: &LeaseKey,
	claim: &PgLeaseClaim,
) -> Result<Option<OnceFinalizeOutcome>, ParanoidError> {
	let row = RuntimeContext::write_admitted_point(
		tx,
		c::ONCE_COMPLETE_LABEL,
		once_complete_query(layout, lease_key, claim),
	)
	.await?;
	decode_once_completion_outcome(row)
}

fn once_complete_query(
	layout: &PgLayout,
	lease_key: &LeaseKey,
	claim: &PgLeaseClaim,
) -> crate::db::PortableQuery {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let domain = c::LEASE_DOMAIN_ONCE;
	let token_hash = hash_lease_token(claim.token_bytes());
	let sql = audited_sql!(
		"existing AS MATERIALIZED ( \
			SELECT format_version, completion_holder_id, completion_fencing_token, completed_at \
			FROM {lease_t} \
			WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			AND EXISTS (SELECT 1 FROM eligible) FOR UPDATE \
		 ), \
		 db_clock AS MATERIALIZED (SELECT {clock} AS now_micros FROM existing), \
		 updated AS ( \
			UPDATE {lease_t} \
			SET \
				format_version = {format_version}, \
				holder_id = NULL, \
				token_hash = NULL, \
				expires_at = NULL, \
				completed_at = (SELECT now_micros FROM db_clock), \
				completion_holder_id = $3::pg_catalog.text COLLATE pg_catalog.\"C\", \
				completion_fencing_token = last_fencing_token, \
				updated_at = (SELECT now_micros FROM db_clock) \
			WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			  AND format_version OPERATOR(pg_catalog.>=) 1 \
			  AND format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND completed_at IS NULL AND completion_holder_id IS NULL AND completion_fencing_token IS NULL \
			  AND token_hash OPERATOR(pg_catalog.=) $2 \
			  AND expires_at OPERATOR(pg_catalog.>) (SELECT now_micros FROM db_clock) \
			RETURNING completion_holder_id, completion_fencing_token, completed_at \
		 ) \
		 SELECT \
			existing.format_version, \
			existing.completion_holder_id, \
			existing.completion_fencing_token, \
			existing.completed_at, \
			updated.completion_holder_id, \
			updated.completion_fencing_token, \
			updated.completed_at, admission.* \
		 FROM admission \
		 LEFT JOIN existing ON TRUE \
		 LEFT JOIN updated ON TRUE",
		lease_t = &layout.leases,
		domain = &domain,
		clock = &PgClockMicrosSql,
		format_version = &format_version,
		max_format_version = &max_format_version,
	);
	owned_portable_query(&sql)
		.bind_validated(lease_key.as_str())
		.bind_validated(token_hash.as_slice())
		.bind_validated(claim.holder_id().as_str())
}

type OnceCompletionRow = (
	Option<i16>,
	Option<String>,
	Option<i64>,
	Option<i64>,
	Option<String>,
	Option<i64>,
	Option<i64>,
);

fn decode_once_completion_outcome(
	(format_version, old_holder, old_fencing, old_at, new_holder, new_fencing, new_at): OnceCompletionRow,
) -> Result<Option<OnceFinalizeOutcome>, ParanoidError> {
	if let Some(found) = format_version {
		check_row_format_version(found)?;
	}
	if let Some(done) = decode_optional_completion(old_holder, old_fencing, old_at)? {
		return Ok(Some(OnceFinalizeOutcome::AlreadyRecorded(done)));
	}
	Ok(decode_optional_completion(new_holder, new_fencing, new_at)?
		.map(OnceFinalizeOutcome::Recorded))
}

fn decode_optional_completion(
	holder: Option<String>,
	fencing: Option<i64>,
	at: Option<i64>,
) -> Result<Option<PgOnceCompletion>, ParanoidError> {
	match (holder, fencing, at) {
		(None, None, None) => Ok(None),
		(Some(holder), Some(fencing), Some(at)) => decode_completion(holder, fencing, at).map(Some),
		_ => Err(ParanoidError::invalid_state(
			"a Once completion requires its holder, fencing token and timestamp together",
		)),
	}
}

fn decode_completion(
	holder_text: String,
	fencing_raw: i64,
	completed_at: i64,
) -> Result<PgOnceCompletion, ParanoidError> {
	let holder_id = HolderId::new(holder_text).map_err(|error| {
		ParanoidError::invalid_state(format!(
			"persisted Once holder identifier is invalid: {error}"
		))
	})?;
	let fencing_token = FencingToken::from_native(fencing_raw)?;
	Ok(PgOnceCompletion {
		finished_at_unix_micros: completed_at,
		holder_id,
		fencing_token,
	})
}

/// Result of [`PgOnce::run_task`].
#[derive(Debug)]
pub enum PgOnceRunTaskResult<T, E> {
	/// This run executed the task.
	Ran(PgOnceTaskResult<T, E>),
	/// A completion was already recorded, so the task did not run.
	AlreadyDone(PgOnceCompletion),
}

/// Result of [`PgOnce::run_task_until_stopped`].
#[derive(Debug)]
pub enum PgOnceRunUntilStoppedResult<T, E> {
	/// This run executed the task.
	Ran(PgOnceTaskResult<T, E>),
	/// A completion was already recorded, so the task did not run.
	AlreadyDone(PgOnceCompletion),
	/// The stop signal resolved before this run acquired the lease.
	Stopped,
}

/// Result of [`PgOnce::try_run_task`] and [`PgOnce::try_run_task_atomically`].
#[derive(Debug)]
pub enum PgOnceTryRunTaskResult<T, E> {
	/// This run executed the task.
	Ran(PgOnceTaskResult<T, E>),
	/// A completion was already recorded, so the task did not run.
	AlreadyDone(PgOnceCompletion),
	/// Another holder currently holds the Once's lease.
	AlreadyRunning,
}

/// Outcome report for a task executed by [`PgOnce`].
#[derive(Debug)]
#[non_exhaustive]
pub struct PgOnceTaskResult<T, E> {
	/// The task's output.
	pub task: Result<T, E>,
	/// Whether completion was recorded in `paranoid_leases`.
	pub completion: PgOnceCompletionResult,
	/// Whether lease release was confirmed.
	pub release: ClaimRelease,
}

/// Whether [`PgOnce`] recorded completion after its task returned.
#[derive(Debug)]
pub enum PgOnceCompletionResult {
	/// This run recorded the completion.
	Recorded(PgOnceCompletion),
	/// Another run had already recorded completion.
	AlreadyRecorded(PgOnceCompletion),
	/// The task returned `Err`, so completion was not recorded.
	TaskFailed,
	/// Leadership was lost before completion could commit.
	LeadershipLost,
	/// Recording completion failed. Check [`ParanoidError::commit_outcome_is_unknown`]
	/// before assuming the transaction rolled back.
	Failed(ParanoidError),
}

/// A recorded completion in `paranoid_leases`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PgOnceCompletion {
	finished_at_unix_micros: i64,
	holder_id: HolderId,
	fencing_token: FencingToken,
}

impl PgOnceCompletion {
	/// Returns when the completion was recorded in Unix microseconds on the database clock.
	pub fn finished_at_unix_micros(&self) -> i64 {
		self.finished_at_unix_micros
	}

	/// Returns the diagnostic holder label of the run that recorded the completion.
	pub fn holder_id(&self) -> &HolderId {
		&self.holder_id
	}

	/// Returns the positive fencing token of the claim that recorded the completion.
	pub fn fencing_token(&self) -> FencingToken {
		self.fencing_token
	}
}
