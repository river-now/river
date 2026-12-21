//! The supervisor owns managed claims from acquisition through settlement.
//! Only renewable claims need a background task. Observers check local expiry
//! and the owning lease's stop signal directly. If the caller drops a running future, the
//! runtime tracks a best-effort release until it finishes.

use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use crate::db::{Pool, Tx, Write, run_transaction_write};
use crate::installation::pending_grant::{PendingGrant, ReleaseOnAbandonment};
use primitives_rs::time::sleep_for;
use tokio::sync::{Mutex, oneshot, watch};
use tokio::time::{Instant, sleep_until};

use crate::error::{ClaimRelease, ParanoidError, TaskClaimRelease};
use crate::fleet::{PgAcquireRetryInterval, generate_jittered_acquire_retry_delay};
use crate::installation::lifecycle::{RuntimeLifecycle, RuntimeWorkGuard};

/// Local view of whether a managed claim is still held.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClaimStatus {
	/// The claim is locally confirmed live until `usable_until` (or without a local expiry when
	/// `None`).
	Held {
		/// Monotonic instant until which the claim is locally known to remain valid, if bounded.
		usable_until: Option<Instant>,
	},
	/// The claim expired, renewal failed, settlement ended, or the owner
	/// stopped the lease. Admitted managed work can drain during shutdown.
	Lost,
}

impl ClaimStatus {
	/// Returns `true` when the claim is still locally held.
	pub fn is_held(self) -> bool {
		matches!(self, Self::Held { .. })
	}

	/// Returns `true` when the claim is locally lost.
	pub fn is_lost(self) -> bool {
		matches!(self, Self::Lost)
	}

	// The runtime closes admission before it signals shutdown. A worker
	// can retain its existing lease throughout the grace period.
	fn check_start(self, admitting_work: bool) -> Result<(), ParanoidError> {
		if !admitting_work {
			return Err(ParanoidError::runtime_stopped());
		}
		if self.is_lost() {
			return Err(ParanoidError::claim_lost(
				"claim lost before the task started",
			));
		}
		Ok(())
	}
}

/// Context passed to a task while a managed Fleet primitive holds a claim, lease, slot, or permit.
pub struct ClaimContext<S = ()> {
	claim: S,
	loss: ClaimLossSignal,
}

impl<S> ClaimContext<S> {
	pub(crate) fn monitored(
		claim: S,
		status: watch::Receiver<ClaimStatus>,
		shutdown: watch::Receiver<bool>,
	) -> Self {
		Self {
			claim,
			loss: ClaimLossSignal::new(status, shutdown),
		}
	}

	/// Returns the diagnostic claim snapshot carried by this run.
	pub fn claim(&self) -> &S {
		&self.claim
	}

	/// Reports whether the claim is still locally held. Performs no database work.
	pub fn status(&self) -> ClaimStatus {
		self.loss.observe()
	}

	/// Returns `true` when the claim is locally lost. Performs no database work.
	pub fn is_lost(&self) -> bool {
		self.loss.is_lost()
	}

	/// Resolves as soon as the claim is locally lost, or immediately if already lost.
	pub async fn wait_until_lost(&self) {
		self.loss.wait_until_lost().await;
	}
}

impl<S: fmt::Debug> fmt::Debug for ClaimContext<S> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("ClaimContext")
			.field("claim", &self.claim)
			.field("status", &self.status())
			.finish()
	}
}

/// Whether a managed Fleet run detected claim loss during the task or at settlement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClaimHold {
	/// No loss was detected. This does not guarantee release succeeded.
	Held,
	/// The claim expired, renewal failed, the owner stopped the lease, or
	/// the database rejected the claim at completion.
	Lost,
}

impl ClaimHold {
	pub(crate) fn from_settlement(was_lost: bool, release: ClaimRelease) -> Self {
		if was_lost || release == ClaimRelease::NotHeld {
			Self::Lost
		} else {
			Self::Held
		}
	}
}

/// Outcome report for a task executed under a managed mutex or semaphore.
#[derive(Debug)]
#[non_exhaustive]
pub struct TaskResult<T, E> {
	/// The task's output.
	pub task: Result<T, E>,
	/// Whether Paranoid detected a loss of authority during the task or at completion.
	pub hold: ClaimHold,
	/// Whether releasing the claim was confirmed.
	pub release: ClaimRelease,
}

/// Result of a non-waiting Fleet task run (`try_run_task`).
#[derive(Debug)]
pub enum TryRunResult<R, B = ()> {
	/// Acquisition succeeded and the task ran.
	Ran(R),
	/// The resource was busy or denied admission, so the task did not run.
	Busy(B),
}

/// Result of a stoppable waiting Fleet task run (`run_task_until_stopped`).
#[derive(Debug)]
pub enum RunUntilStoppedResult<R> {
	/// Acquisition succeeded and the task ran.
	Ran(R),
	/// The stop signal resolved before acquisition succeeded, so the task did not run.
	Stopped,
}

/// A live claim managed by [`TaskSupervisor`].
pub(crate) trait OwnedClaim: Send + Sync + 'static {
	/// Local monotonic instant until which the claim is known to be live, or `None` when
	/// the claim has no expiring reservation (such as a rate-only throttler permit).
	fn usable_until(&self) -> Option<Instant>;

	/// The deadline of the renewable capability. A separate fixed permit
	/// can expire sooner and still ends the claim at its own deadline.
	fn renewal_deadline(&self) -> Option<Instant> {
		self.usable_until()
	}
}

/// Outcome of one [`ClaimBackend::try_acquire`] attempt.
pub(crate) enum AcquireAttempt<C, D = (), R = Infallible> {
	/// The claim was acquired.
	Acquired(C),
	/// Another holder currently occupies the resource or quota is temporarily exhausted.
	Busy {
		/// Optional refill or backoff hint reported by the backend.
		retry_after_hint: Option<Duration>,
		/// Backend-specific busy classification.
		detail: D,
	},
	/// Acquisition ended permanently without waiting (for example an already-completed Once
	/// or a fresh cache hit).
	Rejected(R),
}

impl<C, D, R> AcquireAttempt<C, D, R> {
	fn map_claim<T>(self, mapper: impl FnOnce(C) -> T) -> AcquireAttempt<T, D, R> {
		match self {
			Self::Acquired(claim) => AcquireAttempt::Acquired(mapper(claim)),
			Self::Busy {
				retry_after_hint,
				detail,
			} => AcquireAttempt::Busy {
				retry_after_hint,
				detail,
			},
			Self::Rejected(reason) => AcquireAttempt::Rejected(reason),
		}
	}
}

/// Renewal and expiry monitoring behavior for an acquired claim.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClaimRenewalPolicy {
	/// The claim has no heartbeat. Observers check shutdown and any deadline directly.
	NoRenewal,
	/// Periodic renewal every `heartbeat_interval`, giving up once `max_consecutive_failures`
	/// consecutive retryable failures before `COMMIT` occur.
	Renew(RenewalSchedule),
}

/// Immutable for the lifetime of a grant, including replacement capabilities.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RenewalSchedule {
	pub window: Duration,
	pub heartbeat_interval: Duration,
	pub max_consecutive_failures: NonZeroU32,
}

/// Retry schedule while [`TaskSupervisor`] waits for a busy resource.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AcquireWaitPolicy {
	/// Exponential backoff doubling the next base delay up to `max`, with symmetric jitter.
	ExponentialJittered { next: Duration, max: Duration },
	/// Fixed retry interval, honoring a backend `retry_after_hint` when present.
	FixedWithHint { interval: PgAcquireRetryInterval },
}

impl AcquireWaitPolicy {
	fn retry_base(&mut self) -> (Duration, Option<Duration>) {
		match self {
			Self::ExponentialJittered { next, max } => {
				let base = *next;
				*next = base.saturating_mul(2).min(*max);
				(base, Some(*max))
			}
			Self::FixedWithHint { interval } => (interval.as_duration(), None),
		}
	}

	pub(super) fn retry_delay(
		&mut self,
		retry_after_hint: Option<Duration>,
	) -> Result<Duration, ParanoidError> {
		if let Self::FixedWithHint { interval } = self
			&& let Some(hint) = retry_after_hint
		{
			// Spread retries after the refill. Bound the random delay by
			// the smaller of the normal retry spread and the hint's spread.
			let room = crate::contract::constants::MAX_DATABASE_DELAY
				.checked_sub(hint)
				.ok_or_else(|| {
					ParanoidError::invalid_input(
						"retry_after",
						"rate hint exceeds the database clock domain",
					)
				})?;
			let base = interval.as_duration().min(hint).min(room);
			let offset = generate_jittered_acquire_retry_delay(base, None)?.abs_diff(base);
			return Ok(hint + offset.min(room));
		}
		let (base, max) = self.retry_base();
		generate_jittered_acquire_retry_delay(base, max)
	}
}

/// Typed acquisition outcome for a [`ClaimBackend`].
pub(crate) type BackendAcquireResult<B> = Result<
	AcquireAttempt<
		PendingClaim<B>,
		<B as ClaimBackend>::BusyDetail,
		<B as ClaimBackend>::RejectReason,
	>,
	ParanoidError,
>;

/// Storage backend plugged into [`TaskSupervisor`].
pub(crate) trait ClaimBackend: Sized + Send + Sync + 'static {
	/// Live claim capability returned on acquisition and updated on renewal.
	type Claim: OwnedClaim;
	/// Backend-specific detail attached to [`AcquireAttempt::Busy`].
	type BusyDetail: Send + 'static;
	/// Terminal non-error rejection payload attached to [`AcquireAttempt::Rejected`].
	type RejectReason: Send + 'static;
	/// Payload committed atomically with claim release in [`Self::finalize_and_release`].
	type FinalizeInput: Send + 'static;
	/// Output produced by [`Self::finalize_and_release`].
	type FinalizeOutput: Send + 'static;

	/// Selects renewal or expiry monitoring for `claim`.
	fn renewal_policy(&self, claim: &Self::Claim) -> ClaimRenewalPolicy;

	/// Returns whether a failed renewal error is transient before `COMMIT` and safe to retry.
	fn is_retryable_renewal_error(&self, error: &ParanoidError) -> bool {
		error.is_transient()
	}

	/// Successful acquisitions must be registered on the granting transaction
	/// before its commit. Busy and rejected attempts have no cleanup obligation.
	fn try_acquire(
		&self,
		registration: ClaimRegistration<Self>,
	) -> impl Future<Output = BackendAcquireResult<Self>> + Send;

	/// Attempts to renew `claim`. On an uncertain commit, retain both possible
	/// tokens on the claim for settlement. Return `Ok(None)` on confirmed loss.
	fn try_renew(
		&self,
		claim: &mut Self::Claim,
	) -> impl Future<Output = Result<Option<Self::Claim>, ParanoidError>> + Send;

	/// Releases `claim`. Returning `Ok(false)` indicates the claim was no longer held.
	fn release(
		&self,
		claim: &Self::Claim,
	) -> impl Future<Output = Result<bool, ParanoidError>> + Send;

	/// Atomically records `input` and releases `claim` in one transaction.
	/// Returning `Ok(None)` indicates `claim` was no longer held when finalizing.
	fn finalize_and_release(
		&self,
		claim: &Self::Claim,
		input: Self::FinalizeInput,
	) -> impl Future<Output = Result<Option<Self::FinalizeOutput>, ParanoidError>> + Send;
}

/// Observers check shutdown and the local deadline even if no renewal task runs.
#[derive(Clone)]
pub(crate) struct ClaimLossSignal {
	rx: watch::Receiver<ClaimStatus>,
	shutdown: watch::Receiver<bool>,
}

impl ClaimLossSignal {
	pub(super) fn new(rx: watch::Receiver<ClaimStatus>, shutdown: watch::Receiver<bool>) -> Self {
		Self { rx, shutdown }
	}
	/// Observes current local authority without database work.
	pub(crate) fn observe(&self) -> ClaimStatus {
		if *self.shutdown.borrow() || self.rx.has_changed().is_err() {
			return ClaimStatus::Lost;
		}
		match *self.rx.borrow() {
			ClaimStatus::Held {
				usable_until: Some(until),
			} if Instant::now() >= until => ClaimStatus::Lost,
			other => other,
		}
	}

	/// Returns `true` when the claim is locally observed to be lost or past its `usable_until`.
	pub(crate) fn is_lost(&self) -> bool {
		matches!(self.observe(), ClaimStatus::Lost)
	}

	/// Resolves as soon as the claim is lost, or immediately if already lost.
	pub(crate) async fn wait_until_lost(&self) {
		let mut rx = self.rx.clone();
		let mut shutdown = self.shutdown.clone();
		loop {
			let status = *rx.borrow_and_update();
			let ClaimStatus::Held { usable_until } = status else {
				return;
			};
			let expiry = async {
				if let Some(until) = usable_until {
					sleep_until(until).await;
				} else {
					std::future::pending::<()>().await;
				}
			};
			tokio::select! {
				biased;
				_ = shutdown.wait_for(|stopped| *stopped) => return,
				changed = rx.changed() => if changed.is_err() { return; },
				() = expiry => if !rx.has_changed().unwrap_or(false) { return; },
			}
		}
	}
}

/// Result of releasing an [`ActiveClaimGuard`] without finalization payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ClaimSettlement {
	/// Whether authority was lost before release began.
	pub(crate) was_lost: bool,
	/// Whether release was confirmed.
	pub(crate) release: ClaimRelease,
}

/// Result of finalizing and releasing an [`ActiveClaimGuard`].
pub(crate) enum ClaimFinalizeSettlement<O> {
	/// The finalization transaction committed. The output reports what it applied.
	Finalized { output: O, was_lost: bool },
	/// Authority was lost before or during finalization; no finalization committed.
	ClaimLost { release: ClaimRelease },
	/// Finalization failed with `error`.
	FinalizeFailed {
		error: ParanoidError,
		was_lost: bool,
		release: ClaimRelease,
	},
}

/// Outcome of a single non-waiting acquisition attempt.
pub(crate) enum SingleAcquireOutcome<B: ClaimBackend> {
	Acquired(ActiveClaimGuard<B>),
	Busy { detail: B::BusyDetail },
	Rejected(B::RejectReason),
}

/// Outcome of a waiting acquisition with an optional stop signal.
pub(crate) enum WaitingAcquireOutcome<B: ClaimBackend> {
	Acquired(ActiveClaimGuard<B>),
	Rejected(B::RejectReason),
	Stopped,
}

/// Explicit lifecycle state machine of one owned claim.
enum DriverLifecycle<C> {
	/// Claim is active; background monitor may renew it or mark it lost.
	Active { claim: C },
	/// Claim authority was lost locally, and the claim has not yet been settled.
	Lost { claim: C },
	/// Background monitor has stopped; the foreground caller is finalizing or releasing the claim,
	/// keeping `claim` stored here so `ActiveClaimGuard::drop` can still release it if cancelled
	/// mid-await.
	Settling { claim: C, was_lost: bool },
	/// Claim has been settled or handed off to the drop-time fallback release task.
	Settled,
}

impl<C> DriverLifecycle<C> {
	fn active_claim(&self) -> Option<&C> {
		match self {
			Self::Active { claim } => Some(claim),
			Self::Lost { .. } | Self::Settling { .. } | Self::Settled => None,
		}
	}

	fn claim_ref(&self) -> Option<&C> {
		match self {
			Self::Active { claim } | Self::Lost { claim } | Self::Settling { claim, .. } => {
				Some(claim)
			}
			Self::Settled => None,
		}
	}

	fn replace_active_claim(&mut self, renewed: C) {
		if let Self::Active { claim } = self {
			*claim = renewed;
		}
	}

	fn mark_lost(&mut self) -> bool {
		let prior = std::mem::replace(self, Self::Settled);
		match prior {
			Self::Active { claim } => {
				*self = Self::Lost { claim };
				true
			}
			other => {
				*self = other;
				false
			}
		}
	}

	/// Transitions `Active` or `Lost` into `Settling`, preserving the claim inside the state
	/// machine across foreground finalize/release awaits.
	fn begin_settling(&mut self, observed_lost: bool) -> bool {
		let prior = std::mem::replace(self, Self::Settled);
		match prior {
			Self::Active { claim } => {
				*self = Self::Settling {
					claim,
					was_lost: observed_lost,
				};
				observed_lost
			}
			Self::Lost { claim } => {
				*self = Self::Settling {
					claim,
					was_lost: true,
				};
				true
			}
			Self::Settling { claim, was_lost } => {
				let lost = was_lost || observed_lost;
				*self = Self::Settling {
					claim,
					was_lost: lost,
				};
				lost
			}
			Self::Settled => unreachable!("ActiveClaimGuard settles its claim exactly once"),
		}
	}

	/// Extracts any unsettled claim (from `Active`, `Lost`, or interrupted `Settling`) for
	/// drop-time fallback release, transitioning to `Settled`.
	fn take_unsettled_claim(&mut self) -> Option<C> {
		match std::mem::replace(self, Self::Settled) {
			Self::Active { claim } | Self::Lost { claim } | Self::Settling { claim, .. } => {
				Some(claim)
			}
			Self::Settled => None,
		}
	}

	fn finish_settled(&mut self) {
		*self = Self::Settled;
	}
}

struct SharedLifecycle<C> {
	state: Mutex<DriverLifecycle<C>>,
}

struct RenewalTask {
	stop: oneshot::Sender<()>,
	task: tokio::task::JoinHandle<()>,
}

impl RenewalTask {
	async fn stop(self) {
		drop(self.stop);
		let _ = self.task.await;
	}
}

/// Explicit foreground ownership state of an [`ActiveClaimGuard`].
enum ActiveGuardState {
	Running {
		renewal_task: Option<RenewalTask>,
		work_guard: RuntimeWorkGuard,
	},
	Settled,
}

/// Active managed claim with automatic background renewal/expiry monitoring and drop-time
/// abandonment release.
pub(crate) struct ActiveClaimGuard<B: ClaimBackend> {
	backend: Arc<B>,
	shared: Arc<SharedLifecycle<B::Claim>>,
	authority_tx: watch::Sender<ClaimStatus>,
	shutdown_rx: watch::Receiver<bool>,
	guard_state: ActiveGuardState,
}

impl<B: ClaimBackend> ActiveClaimGuard<B> {
	fn start(
		backend: Arc<B>,
		claim: B::Claim,
		work_guard: RuntimeWorkGuard,
		shutdown_rx: watch::Receiver<bool>,
	) -> Self {
		let lifecycle_runtime = work_guard.lifecycle();
		let policy = backend.renewal_policy(&claim);
		let usable_until = claim.usable_until();
		// The lease can outlive admission. Never begin a new grant after
		// the runtime has stopped admitting work.
		let already_lost = usable_until.is_some_and(|until| Instant::now() >= until)
			|| !lifecycle_runtime.is_running()
			|| *shutdown_rx.borrow();

		let state = if already_lost {
			DriverLifecycle::Lost { claim }
		} else {
			DriverLifecycle::Active { claim }
		};

		let initial_status = if already_lost {
			ClaimStatus::Lost
		} else {
			ClaimStatus::Held { usable_until }
		};
		let (authority_tx, _) = watch::channel(initial_status);
		let shared = Arc::new(SharedLifecycle {
			state: Mutex::new(state),
		});

		let renewal_task = match policy {
			ClaimRenewalPolicy::Renew(schedule) if !already_lost => {
				let (stop, stop_rx) = oneshot::channel();
				let task = lifecycle_runtime.executor().spawn(run_background_monitor(
					Arc::clone(&backend),
					Arc::clone(&shared),
					authority_tx.clone(),
					stop_rx,
					shutdown_rx.clone(),
					schedule,
				));
				Some(RenewalTask { stop, task })
			}
			_ => None,
		};

		Self {
			backend,
			shared,
			authority_tx,
			shutdown_rx,
			guard_state: ActiveGuardState::Running {
				renewal_task,
				work_guard,
			},
		}
	}

	/// Observes claim authority without database access.
	pub(crate) fn loss_signal(&self) -> ClaimLossSignal {
		ClaimLossSignal::new(self.authority_tx.subscribe(), self.shutdown_rx.clone())
	}

	/// Builds a [`ClaimContext`] carrying `snapshot_fn(claim)` and this guard's loss signal.
	pub(crate) async fn context<S>(
		&self,
		snapshot_fn: impl FnOnce(&B::Claim) -> S,
	) -> Result<ClaimContext<S>, ParanoidError> {
		let snapshot = {
			let state = self.shared.state.lock().await;
			let claim = state
				.claim_ref()
				.expect("the guard retains its claim until settlement");
			snapshot_fn(claim)
		};
		let loss = self.loss_signal();
		// COMMIT, connection acquisition and renewal can delay a task past
		// its local deadline. Never start a callback after known loss.
		let ActiveGuardState::Running { work_guard, .. } = &self.guard_state else {
			unreachable!("settlement consumes the guard")
		};
		let status = loss.observe();
		let lease_stopped = *self.shutdown_rx.borrow();
		status.check_start(!lease_stopped && work_guard.lifecycle().is_running())?;
		Ok(ClaimContext {
			claim: snapshot,
			loss,
		})
	}

	async fn stop_background(&mut self) -> bool {
		if let ActiveGuardState::Running { renewal_task, .. } = &mut self.guard_state
			&& let Some(task) = renewal_task.take()
		{
			task.stop().await;
		}
		self.loss_signal().is_lost()
	}

	async fn lock_and_begin_settling<'a>(
		shared: &'a SharedLifecycle<B::Claim>,
		authority_tx: &watch::Sender<ClaimStatus>,
		observed_lost: bool,
	) -> tokio::sync::MutexGuard<'a, DriverLifecycle<B::Claim>> {
		let mut state = shared.state.lock().await;
		if observed_lost {
			state.mark_lost();
			authority_tx.send_replace(ClaimStatus::Lost);
		}
		state.begin_settling(observed_lost);
		state
	}

	/// Releases the claim without a finalize payload.
	pub(crate) async fn release(self) -> ClaimSettlement {
		let (was_lost, result) = self.release_with_error().await;
		ClaimSettlement {
			was_lost,
			release: result.status(),
		}
	}

	pub(super) async fn release_with_error(mut self) -> (bool, TaskClaimRelease) {
		let observed_lost = self.stop_background().await;
		let (was_lost, outcome) = {
			let mut state =
				Self::lock_and_begin_settling(&self.shared, &self.authority_tx, observed_lost)
					.await;
			let DriverLifecycle::Settling { claim, was_lost } = &*state else {
				unreachable!("begin_settling transitions to Settling");
			};
			let was_lost = *was_lost;
			let outcome = match self.backend.release(claim).await {
				Ok(true) => TaskClaimRelease::Released,
				Ok(false) => TaskClaimRelease::NotHeld,
				Err(error) => TaskClaimRelease::Failed(error),
			};
			state.finish_settled();
			(was_lost, outcome)
		};
		self.guard_state = ActiveGuardState::Settled;
		(was_lost, outcome)
	}

	/// Atomically finalizes with `input` and releases the claim.
	///
	/// When `skip_if_already_lost` is `true` and authority was already lost locally,
	/// skips finalization and releases the claim instead.
	pub(crate) async fn finalize_and_release(
		mut self,
		input: B::FinalizeInput,
		skip_if_already_lost: bool,
	) -> ClaimFinalizeSettlement<B::FinalizeOutput> {
		let observed_lost = self.stop_background().await;
		let settlement = {
			let mut state =
				Self::lock_and_begin_settling(&self.shared, &self.authority_tx, observed_lost)
					.await;
			let DriverLifecycle::Settling { claim, was_lost } = &*state else {
				unreachable!("begin_settling transitions to Settling");
			};
			let was_lost = *was_lost;
			let settlement = if skip_if_already_lost && was_lost {
				let release = match self.backend.release(claim).await {
					Ok(true) => ClaimRelease::Released,
					Ok(false) => ClaimRelease::NotHeld,
					Err(_) => ClaimRelease::Unconfirmed,
				};
				ClaimFinalizeSettlement::ClaimLost { release }
			} else {
				match self.backend.finalize_and_release(claim, input).await {
					Ok(Some(output)) => ClaimFinalizeSettlement::Finalized { output, was_lost },
					Ok(None) => {
						self.authority_tx.send_replace(ClaimStatus::Lost);
						ClaimFinalizeSettlement::ClaimLost {
							release: ClaimRelease::NotHeld,
						}
					}
					Err(error) => {
						let release = if error.commit_outcome_is_unknown() {
							ClaimRelease::Unconfirmed
						} else {
							match self.backend.release(claim).await {
								Ok(true) => ClaimRelease::Released,
								Ok(false) => ClaimRelease::NotHeld,
								Err(_) => ClaimRelease::Unconfirmed,
							}
						};
						ClaimFinalizeSettlement::FinalizeFailed {
							error,
							was_lost,
							release,
						}
					}
				}
			};
			state.finish_settled();
			settlement
		};
		self.guard_state = ActiveGuardState::Settled;
		settlement
	}

	/// Stops background renewal, hands the latest claim to `finalize_fn` (such as an already-open
	/// caller transaction), and optionally runs a best-effort release if `finalize_fn` requests one.
	pub(crate) async fn finish_with_custom_finalize<R, F>(
		mut self,
		finalize_fn: F,
	) -> (R, ClaimRelease)
	where
		F: AsyncFnOnce(&B::Claim, bool) -> (R, CustomFinalizeAction),
	{
		let observed_lost = self.stop_background().await;
		let (result, release) = {
			let mut state =
				Self::lock_and_begin_settling(&self.shared, &self.authority_tx, observed_lost)
					.await;
			let DriverLifecycle::Settling { claim, was_lost } = &*state else {
				unreachable!("begin_settling transitions to Settling");
			};
			let was_lost = *was_lost;
			let (result, action) = finalize_fn(claim, was_lost).await;
			let release = match action {
				CustomFinalizeAction::AlreadySettled(outcome) => outcome,
				CustomFinalizeAction::ReleaseNow => match self.backend.release(claim).await {
					Ok(true) => ClaimRelease::Released,
					Ok(false) => ClaimRelease::NotHeld,
					Err(_) => ClaimRelease::Unconfirmed,
				},
			};
			state.finish_settled();
			(result, release)
		};
		self.guard_state = ActiveGuardState::Settled;
		(result, release)
	}
}

/// Follow-up release directive for [`ActiveClaimGuard::finish_with_custom_finalize`].
pub(crate) enum CustomFinalizeAction {
	/// The custom transaction already released (or confirmed loss/uncertainty of) the claim.
	AlreadySettled(ClaimRelease),
	/// The custom transaction rolled back before releasing the claim; run a best-effort release.
	ReleaseNow,
}

impl<B: ClaimBackend> Drop for ActiveClaimGuard<B> {
	fn drop(&mut self) {
		let ActiveGuardState::Running {
			renewal_task,
			work_guard,
		} = std::mem::replace(&mut self.guard_state, ActiveGuardState::Settled)
		else {
			return;
		};
		self.authority_tx.send_replace(ClaimStatus::Lost);
		let backend = Arc::clone(&self.backend);
		let shared = Arc::clone(&self.shared);
		work_guard.spawn(async move {
			if let Some(task) = renewal_task {
				task.stop().await;
			}
			let claim = {
				let mut state = shared.state.lock().await;
				state.take_unsettled_claim()
			};
			if let Some(claim) = claim {
				let _ = backend.release(&claim).await;
			}
		});
	}
}

async fn run_background_monitor<B: ClaimBackend>(
	backend: Arc<B>,
	shared: Arc<SharedLifecycle<B::Claim>>,
	authority_tx: watch::Sender<ClaimStatus>,
	mut stop_rx: oneshot::Receiver<()>,
	mut shutdown_rx: watch::Receiver<bool>,
	schedule: RenewalSchedule,
) {
	let mark_lost = async |shared: &Arc<SharedLifecycle<B::Claim>>,
	                       authority_tx: &watch::Sender<ClaimStatus>| {
		let mut state = shared.state.lock().await;
		state.mark_lost();
		authority_tx.send_replace(ClaimStatus::Lost);
	};

	let mut consecutive_failures: u32 = 0;
	loop {
		if !matches!(stop_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
			return;
		}
		if *shutdown_rx.borrow() {
			mark_lost(&shared, &authority_tx).await;
			return;
		}
		let deadlines = {
			let state = shared.state.lock().await;
			state
				.active_claim()
				.and_then(|claim| claim.usable_until().zip(claim.renewal_deadline()))
		};
		let Some((until, renewal_deadline)) = deadlines else {
			return;
		};
		let now = Instant::now();
		if now >= until {
			mark_lost(&shared, &authority_tx).await;
			return;
		}
		// Schedule from the conservative start of the grant or renewal.
		// Time spent waiting for its commit already consumed the window.
		// Retryable failures have no new grant and wait a fresh interval.
		let next_renew = if consecutive_failures == 0 {
			renewal_deadline
				.checked_sub(schedule.window - schedule.heartbeat_interval)
				.unwrap_or(now)
		} else {
			now.checked_add(schedule.heartbeat_interval)
				.unwrap_or(until)
		};

		tokio::select! {
			biased;
			_ = &mut stop_rx => return,
			changed = shutdown_rx.changed() => {
				if changed.is_err() || *shutdown_rx.borrow() {
					mark_lost(&shared, &authority_tx).await;
					return;
				}
			}
			() = sleep_until(until) => {
				mark_lost(&shared, &authority_tx).await;
				return;
			}
			() = sleep_until(next_renew) => {}
		}

		if !matches!(stop_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
			return;
		}
		if *shutdown_rx.borrow() {
			mark_lost(&shared, &authority_tx).await;
			return;
		}

		let mut state = shared.state.lock().await;
		let DriverLifecycle::Active { claim } = &mut *state else {
			return;
		};
		match backend.try_renew(claim).await {
			Ok(Some(renewed)) => {
				let new_until = renewed.usable_until();
				state.replace_active_claim(renewed);
				consecutive_failures = 0;
				// A delayed reply cannot restore authority after a caller could
				// observe expiry. Keep the renewed capability for cleanup.
				authority_tx.send_modify(|status| {
					let now = Instant::now();
					if status.is_lost() || now >= until || new_until.is_none_or(|u| now >= u) {
						state.mark_lost();
						*status = ClaimStatus::Lost;
					} else {
						*status = ClaimStatus::Held {
							usable_until: new_until,
						};
					}
				});
				if state.active_claim().is_none() {
					return;
				}
			}
			Ok(None) => {
				state.mark_lost();
				authority_tx.send_replace(ClaimStatus::Lost);
				return;
			}
			Err(error) => {
				let can_retry = backend.is_retryable_renewal_error(&error)
					&& !error.commit_outcome_is_unknown();
				consecutive_failures = consecutive_failures.saturating_add(1);
				let still_usable = state
					.active_claim()
					.and_then(OwnedClaim::usable_until)
					.is_none_or(|u| Instant::now() < u);
				if !can_retry
					|| consecutive_failures >= schedule.max_consecutive_failures.get()
					|| !still_usable
				{
					state.mark_lost();
					authority_tx.send_replace(ClaimStatus::Lost);
					return;
				}
			}
		}
	}
}

/// A single-use handoff from the caller to the granting transaction.
pub(crate) struct ClaimRegistration<B: ClaimBackend> {
	backend: Arc<B>,
	work: RuntimeWorkGuard,
}

impl<B: ClaimBackend> ClaimRegistration<B> {
	pub(crate) fn register(
		self,
		tx: &mut Tx<'_, Write>,
		attempt: AcquireAttempt<B::Claim, B::BusyDetail, B::RejectReason>,
	) -> AcquireAttempt<PendingClaim<B>, B::BusyDetail, B::RejectReason> {
		attempt.map_claim(|claim| {
			PendingGrant::arm(
				tx,
				self.work,
				ManagedClaim {
					backend: self.backend,
					claim,
				},
			)
		})
	}

	pub(crate) async fn in_transaction(
		self,
		pool: &Pool<Write>,
		label: &'static str,
		acquire_fn: impl AsyncFnOnce(
			&mut Tx<'_, Write>,
		) -> Result<
			AcquireAttempt<B::Claim, B::BusyDetail, B::RejectReason>,
			ParanoidError,
		>,
	) -> BackendAcquireResult<B> {
		run_transaction_write(pool, label, async |tx| {
			let attempt = acquire_fn(tx).await?;
			Ok(self.register(tx, attempt))
		})
		.await
	}
}

type PendingClaim<B> = PendingGrant<ManagedClaim<B>>;

pub(crate) struct ManagedClaim<B: ClaimBackend> {
	backend: Arc<B>,
	claim: B::Claim,
}

impl<B: ClaimBackend> ReleaseOnAbandonment for ManagedClaim<B> {
	async fn release_if_undelivered(&self) {
		let _ = self.backend.release(&self.claim).await;
	}
}

pub(super) fn require_claim_runtime() -> Result<(), ParanoidError> {
	tokio::runtime::Handle::try_current()
		.map(|_| ())
		.map_err(|error| {
			ParanoidError::internal_with_source(
				"managed claim execution requires an active Tokio runtime",
				error,
			)
		})
}

/// Unified owned-claim supervisor parameterized by a [`ClaimBackend`].
pub(crate) struct TaskSupervisor<B: ClaimBackend> {
	backend: Arc<B>,
	lifecycle: Arc<RuntimeLifecycle>,
	lease_stop: watch::Receiver<bool>,
}

impl<B: ClaimBackend> TaskSupervisor<B> {
	/// Builds a new supervisor for `backend` bound to `lifecycle`.
	pub(crate) fn new(backend: B, lifecycle: Arc<RuntimeLifecycle>) -> Self {
		Self {
			backend: Arc::new(backend),
			lease_stop: lifecycle.subscribe_shutdown(),
			lifecycle,
		}
	}

	/// Close acquisition at runtime shutdown as usual. Already admitted
	/// work may retain its claim through the owning worker's grace period.
	/// An independent runtime always controls the lifetime of its own grants.
	pub(super) fn drain_with_worker(
		mut self,
		owner: &Arc<RuntimeLifecycle>,
		lease_stop: &watch::Receiver<bool>,
	) -> Self {
		if Arc::ptr_eq(owner, &self.lifecycle) {
			self.lease_stop = lease_stop.clone();
		}
		self
	}

	/// Attempts to acquire the claim once without waiting.
	pub(crate) async fn acquire_once(&self) -> Result<SingleAcquireOutcome<B>, ParanoidError> {
		match self.guarded_attempt().await {
			Ok(AcquireAttempt::Acquired(guard)) => Ok(SingleAcquireOutcome::Acquired(guard)),
			Ok(AcquireAttempt::Busy { detail, .. }) => Ok(SingleAcquireOutcome::Busy { detail }),
			Ok(AcquireAttempt::Rejected(reason)) => Ok(SingleAcquireOutcome::Rejected(reason)),
			Err(error) => Err(error),
		}
	}

	/// Waits until the claim is acquired, rejected, runtime shuts down, or `stop_signal` resolves.
	///
	/// If `stop_signal` or runtime shutdown resolves while an acquisition RPC is in flight,
	/// any claim acquired by that abandoned attempt is immediately released in the background.
	pub(crate) async fn acquire_until_stopped<StopSignal>(
		&self,
		mut wait_policy: AcquireWaitPolicy,
		stop_signal: StopSignal,
	) -> Result<WaitingAcquireOutcome<B>, ParanoidError>
	where
		StopSignal: Future<Output = ()>,
	{
		let mut shutdown_rx = self.lifecycle.subscribe_shutdown();
		if *shutdown_rx.borrow() {
			return Err(ParanoidError::runtime_stopped());
		}
		tokio::pin!(stop_signal);

		loop {
			let attempt_result = self
				.run_cancellable_attempt(&mut stop_signal, &mut shutdown_rx)
				.await?;
			let Some(attempt) = attempt_result else {
				return Ok(WaitingAcquireOutcome::Stopped);
			};
			let retry_after_hint = match attempt {
				AcquireAttempt::Acquired(guard) => {
					return Ok(WaitingAcquireOutcome::Acquired(guard));
				}
				AcquireAttempt::Rejected(reason) => {
					return Ok(WaitingAcquireOutcome::Rejected(reason));
				}
				AcquireAttempt::Busy {
					retry_after_hint, ..
				} => retry_after_hint,
			};

			let sleep_delay = wait_policy.retry_delay(retry_after_hint)?;

			tokio::select! {
				biased;
				() = &mut stop_signal => return Ok(WaitingAcquireOutcome::Stopped),
				changed = shutdown_rx.changed() => {
					if changed.is_err() || *shutdown_rx.borrow() {
						return Err(ParanoidError::runtime_stopped());
					}
				}
				() = sleep_for(sleep_delay) => {}
			}
		}
	}

	/// Waits until the claim is acquired, rejected, or runtime shuts down.
	pub(crate) async fn acquire_waiting(
		&self,
		wait_policy: AcquireWaitPolicy,
	) -> Result<WaitingAcquireOutcome<B>, ParanoidError> {
		self.acquire_until_stopped(wait_policy, std::future::pending())
			.await
	}

	// Keep the wait in the caller's future. Arm cleanup before COMMIT and
	// transfer ownership to the monitor only after PostgreSQL confirms it.
	async fn guarded_attempt(
		&self,
	) -> Result<AcquireAttempt<ActiveClaimGuard<B>, B::BusyDetail, B::RejectReason>, ParanoidError>
	{
		// Foreground retries and loss waits use the caller's timer. Validate
		// the context here without retaining it for renewal or cleanup.
		require_claim_runtime()?;
		let work = self
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let attempt = self
			.backend
			.try_acquire(ClaimRegistration {
				backend: Arc::clone(&self.backend),
				work,
			})
			.await?;
		Ok(attempt.map_claim(|pending| {
			let (grant, work) = pending.disarm();
			ActiveClaimGuard::start(grant.backend, grant.claim, work, self.lease_stop.clone())
		}))
	}

	pub(super) async fn run_cancellable_attempt<StopSignal>(
		&self,
		stop_signal: &mut std::pin::Pin<&mut StopSignal>,
		shutdown_rx: &mut watch::Receiver<bool>,
	) -> Result<
		Option<AcquireAttempt<ActiveClaimGuard<B>, B::BusyDetail, B::RejectReason>>,
		ParanoidError,
	>
	where
		StopSignal: Future<Output = ()>,
	{
		if *shutdown_rx.borrow() {
			return Err(ParanoidError::runtime_stopped());
		}
		if std::future::poll_fn(|cx| {
			std::task::Poll::Ready(stop_signal.as_mut().poll(cx).is_ready())
		})
		.await
		{
			return Ok(None);
		}
		let attempt = self.guarded_attempt();
		tokio::pin!(attempt);
		loop {
			tokio::select! {
				biased;
				() = stop_signal.as_mut() => return Ok(None),
				changed = shutdown_rx.changed() => {
					if changed.is_err() || *shutdown_rx.borrow() {
						return Err(ParanoidError::runtime_stopped());
					}
				}
				result = &mut attempt => return result.map(Some),
			}
		}
	}
}

impl<B: ClaimBackend<RejectReason = Infallible>> TaskSupervisor<B> {
	/// Runs a boxed task once under an acquired claim and releases the claim when the task returns.
	pub(crate) async fn try_run_release_boxed<S, T, E, TaskFn>(
		&self,
		snapshot_fn: impl FnOnce(&B::Claim) -> S,
		task_fn: Box<TaskFn>,
	) -> Result<TryRunResult<TaskResult<T, E>, B::BusyDetail>, ParanoidError>
	where
		TaskFn: AsyncFnOnce(ClaimContext<S>) -> Result<T, E>,
	{
		match self.acquire_once().await? {
			SingleAcquireOutcome::Acquired(guard) => Ok(TryRunResult::Ran(
				run_guard_release_boxed(guard, snapshot_fn, task_fn).await?,
			)),
			SingleAcquireOutcome::Busy { detail } => Ok(TryRunResult::Busy(detail)),
			SingleAcquireOutcome::Rejected(never) => match never {},
		}
	}

	/// Waits to acquire a claim, runs a boxed task, and releases the claim when the task returns.
	pub(crate) async fn run_waiting_release_boxed<S, T, E, TaskFn>(
		&self,
		wait_policy: AcquireWaitPolicy,
		snapshot_fn: impl FnOnce(&B::Claim) -> S,
		task_fn: Box<TaskFn>,
	) -> Result<TaskResult<T, E>, ParanoidError>
	where
		TaskFn: AsyncFnOnce(ClaimContext<S>) -> Result<T, E>,
	{
		match self.acquire_waiting(wait_policy).await? {
			WaitingAcquireOutcome::Acquired(guard) => {
				run_guard_release_boxed(guard, snapshot_fn, task_fn).await
			}
			WaitingAcquireOutcome::Rejected(never) => match never {},
			WaitingAcquireOutcome::Stopped => {
				unreachable!("acquire_waiting without stop signal never reports Stopped")
			}
		}
	}

	/// Waits until acquired or `stop_signal` resolves, runs a boxed task, and releases the claim.
	pub(crate) async fn run_until_stopped_release_boxed<S, T, E, StopSignal, TaskFn>(
		&self,
		wait_policy: AcquireWaitPolicy,
		stop_signal: StopSignal,
		snapshot_fn: impl FnOnce(&B::Claim) -> S,
		task_fn: Box<TaskFn>,
	) -> Result<RunUntilStoppedResult<TaskResult<T, E>>, ParanoidError>
	where
		StopSignal: Future<Output = ()>,
		TaskFn: AsyncFnOnce(ClaimContext<S>) -> Result<T, E>,
	{
		match self.acquire_until_stopped(wait_policy, stop_signal).await? {
			WaitingAcquireOutcome::Acquired(guard) => Ok(RunUntilStoppedResult::Ran(
				run_guard_release_boxed(guard, snapshot_fn, task_fn).await?,
			)),
			WaitingAcquireOutcome::Stopped => Ok(RunUntilStoppedResult::Stopped),
			WaitingAcquireOutcome::Rejected(never) => match never {},
		}
	}
}

async fn run_guard_release_boxed<B, S, T, E, TaskFn>(
	guard: ActiveClaimGuard<B>,
	snapshot_fn: impl FnOnce(&B::Claim) -> S,
	task_fn: Box<TaskFn>,
) -> Result<TaskResult<T, E>, ParanoidError>
where
	B: ClaimBackend,
	TaskFn: AsyncFnOnce(ClaimContext<S>) -> Result<T, E>,
{
	let ctx = guard.context(snapshot_fn).await?;
	let task = Box::pin((*task_fn)(ctx)).await;
	let settlement = guard.release().await;
	Ok(TaskResult {
		task,
		hold: ClaimHold::from_settlement(settlement.was_lost, settlement.release),
		release: settlement.release,
	})
}
