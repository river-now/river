//! Application permission and application work are distinct. A machine
//! claim is never sufficient permission to run application code.
use super::worker::Locked;
use super::*;
use crate::TaskError;
use crate::db::pool::SavepointDisposition;
use crate::db::{LockingReadTx, Tx};
use crate::fleet::{ClaimContext, PgAcquireRetryInterval, PgThrottler};
use primitives_rs::coherence::LocalDeadline;
use primitives_rs::state_machine::{EffectAttempt, Recovery};
use std::convert::Infallible;

/// When a provider admission is being checked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExternalCheck {
	/// Before committing ownership of the attempted operation.
	Reserve,
	/// After obtaining any requested permit, before invoking provider code.
	Invoke,
}

/// A single exact operation. Only the named action may run on approval.
pub enum AuthorizedAction<'a, M: Machine> {
	/// A transaction-local effect.
	Atomic(&'a M::Atomic),
	/// A database attempt that can block.
	Waitable(&'a M::Waitable),
	/// A dispatch, retry or reconciliation of a durable request.
	External {
		/// Typed request decoded from its persisted representation.
		request: &'a M::Effect,
		/// Exact operation and worker attempt.
		attempt: EffectAttempt,
		/// Distinguishes retry permission from permission to inspect.
		action: ExternalAction,
		/// Recheck changing permissions at each stage.
		check: ExternalCheck,
	},
}

/// Current authorization applies independently of the pinned workflow version.
pub struct AuthorizationRequest<'a, M: Machine> {
	check: Arc<()>,
	/// Installation, kind, ID and incarnation. These are identifiers only.
	pub instance: &'a MachineInstance,
	/// The operation's durable input, including any stored permission limits.
	pub snapshot: &'a MachineSnapshot<M::State>,
	/// The one action that needs permission.
	pub action: AuthorizedAction<'a, M>,
}

/// A durable grant chosen from this invocation's checkpoint. Applications
/// own the meaning of its scope, permitted actions, limits and validity.
pub struct DurableGrant {
	check: Arc<()>,
	validity: GrantValidity,
}

/// Time limit included in the persisted grant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GrantValidity {
	/// No time limit. The other scope restrictions still apply.
	Unbounded,
	/// Permission ends at this exclusive database time.
	UntilUnixMicros(i64),
}

impl DurableGrant {
	/// Exclusive expiry declared by the application.
	pub fn expires_at_unix_micros(&self) -> Option<i64> {
		match self.validity {
			GrantValidity::Unbounded => None,
			GrantValidity::UntilUnixMicros(expiry_micros) => Some(expiry_micros),
		}
	}
}

impl<O> Authorization<O> {
	pub(super) fn expiry_micros(&self) -> Option<i64> {
		match self {
			Self::Durable(grant) => grant.expires_at_unix_micros(),
			_ => None,
		}
	}
}

/// Bound local dispatch by the remaining lifetime observed on PostgreSQL.
/// If delivery must occur before a deadline, the provider must enforce it.
pub(super) async fn check_expiry(
	tx: &mut Tx<'_, Write>,
	expiry_micros: Option<i64>,
) -> Result<Option<LocalDeadline>, ParanoidError> {
	let Some(expiry_micros) = expiry_micros else {
		return Ok(None);
	};
	let observed = tokio::time::Instant::now();
	let now_micros = super::waitable::clock_micros(tx).await?;
	if expiry_micros <= now_micros {
		return Err(ParanoidError::claim_lost("durable machine grant expired"));
	}
	let remaining = std::time::Duration::from_micros(expiry_micros.abs_diff(now_micros));
	Ok(Some(LocalDeadline::after(observed, remaining)))
}

impl<M: Machine> AuthorizationRequest<'_, M> {
	/// Select a persisted grant and verify it for this exact operation.
	/// Store the complete scope and limits in the checkpoint. Do not store
	/// live session credentials. Use [`Authorization::Current`] instead if
	/// a new authorization decision is required on every attempt.
	pub fn durable_grant<G: ?Sized>(
		&self,
		select_fn: fn(&M::State) -> Option<&G>,
		permits_fn: impl FnOnce(&G, &Self) -> Option<GrantValidity>,
	) -> Option<DurableGrant> {
		let grant = select_fn(&self.snapshot.state)?;
		Some(DurableGrant {
			check: self.check.clone(),
			validity: permits_fn(grant, self)?,
		})
	}
}

/// The decision for this invocation. A policy service failure is an error,
/// never evidence of a final refusal.
#[must_use]
pub enum Authorization<O> {
	/// The caller established current permission in the supplied transaction.
	/// All locks protecting this decision remain held through commit.
	Current,
	/// The checkpoint authorizes this exact action within its stored limits.
	Durable(DurableGrant),
	/// A permanent refusal takes effect at this decision. The runner
	/// rolls back the check's SQL and releases its locks. If an earlier
	/// invocation may have reached the provider, the runner preserves
	/// that evidence and withholds this invocation without advancing.
	Denied(O),
	/// Withhold this invocation and retain the operation for a later check.
	Deferred,
}

/// Provider observation for the throttler's circuit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderHealth {
	/// The provider interaction succeeded, which can include a domain rejection.
	Succeeded,
	/// The interaction failed, regardless of possible delivery.
	Failed,
}

/// The worker acquires a permit before its final permission check and
/// checks the permit again before it invokes the provider. A busy response
/// schedules a new attempt and frees the worker.
///
/// A fixed concurrency hold can expire while the provider is still running.
/// Another worker can then enter. Observe [`ExternalClaim::permit`] separately
/// from the machine claim. Losing the permit does not revoke authority to
/// record a result. Cancelling a call cannot recall a request that the
/// provider may have received. If overlapping effects must be impossible,
/// the provider must enforce exclusion when it applies the effect.
pub struct ProviderGate<O> {
	/// This provider call requires a permit from this throttler.
	pub throttler: PgThrottler,
	/// Retry interval used to reschedule a busy request.
	pub retry_interval: PgAcquireRetryInterval,
	/// Classify provider health independently of business success and
	/// uncertainty about delivery. Used only for circuit settlement.
	pub classify_fn: fn(&ExternalResult<O>) -> ProviderHealth,
	/// Observe the permit outcome after the machine step settles. A forced
	/// interruption before settlement can prevent this call. Return promptly. This
	/// callback must not retry the provider operation. A panic cannot replace
	/// the step result. Managed workers report it separately. For manual
	/// execution use [`PgMachine::run_next_after`] and inspect
	/// [`MachinePoll::gate_report_panicked`].
	pub report_fn: Arc<dyn Fn(GatedEffect) + Send + Sync>,
}

/// Loaded by the worker independently of the checkpoint's behavior version.
/// Check permissions under database locks or equivalent commit-time guards.
/// Have concurrently deployed workers consult the same current authority.
/// Never perform the operation itself in a permission check.
pub trait MachinePolicy<M: Machine> {
	/// Called in the action's transaction. Establish any current authority
	/// in this transaction and do not retain the borrowed transaction.
	/// Lock mutable policy records with Paranoid locking reads or application SQL.
	/// Application SQL runs with the transaction's PostgreSQL privileges.
	/// Do not execute writes here, including through SQL functions.
	fn authorize(
		&self,
		tx: LockingReadTx<'_, '_>,
		request: AuthorizationRequest<'_, M>,
	) -> impl Future<Output = Result<Authorization<M::Outcome>, TaskError<M::Error>>> + Send;

	/// A retry requires both the original and current provider guarantees.
	/// Choose [`Recovery::Idempotent`] only when every possible delivery,
	/// including overlap and late arrivals, produces at most one effect. A
	/// time-limited deduplication cache cannot establish this guarantee.
	fn recovery(
		&self,
		_instance: &MachineInstance,
		_request: &M::Effect,
		_history: DispatchHistory,
	) -> Recovery {
		Recovery::Reconcile
	}

	/// Select a [`ProviderGate`] for this attempt, if needed. The runner
	/// checks permission again after admission. A permit can expire during
	/// the call, so the provider must tolerate or prevent overlapping effects.
	fn gate(
		&self,
		_claim: &ExternalClaim,
		_request: &M::Effect,
	) -> Option<ProviderGate<M::Outcome>> {
		None
	}
}

/// Database attempt implementation. Machines with an uninhabited waitable
/// action need no implementation of this trait.
pub trait WaitableActions<M: Machine> {
	/// Write only through the supplied attempt. A block or rejection must
	/// leave no external effects.
	fn waitable(
		&self,
		step: &mut WaitableStep<'_, '_>,
		intent: M::Waitable,
	) -> impl Future<Output = crate::AttemptResult<M::Outcome, M::Outcome, M::Error>> + Send;
}

impl<M: Machine<Waitable = Infallible>, A: Sync> WaitableActions<M> for A {
	async fn waitable(
		&self,
		_step: &mut WaitableStep<'_, '_>,
		intent: Infallible,
	) -> crate::AttemptResult<M::Outcome, M::Outcome, M::Error> {
		match intent {}
	}
}

/// Transactional implementation for machines that declare atomic actions.
pub trait AtomicActions<M: Machine> {
	/// Use only the supplied transaction for all effects. Failure rolls the
	/// action back together with the checkpoint.
	fn atomic(
		&self,
		step: &mut AtomicStep<'_, '_>,
		intent: M::Atomic,
	) -> impl Future<Output = Result<M::Outcome, TaskError<M::Error>>> + Send;
}

impl<M: Machine<Atomic = Infallible>, A: Sync> AtomicActions<M> for A {
	async fn atomic(
		&self,
		_: &mut AtomicStep<'_, '_>,
		intent: Infallible,
	) -> Result<M::Outcome, TaskError<M::Error>> {
		match intent {}
	}
}

/// Provider implementation for machines that declare external requests.
pub trait ExternalActions<M: Machine> {
	/// Send the persisted request with its logical operation ID. Reacquire
	/// transport credentials. Never retry on your own. If revocation must
	/// prevent late delivery, have the provider enforce current authority.
	fn external(
		&self,
		claim: ClaimContext<ExternalClaim>,
		request: M::Effect,
	) -> impl Future<Output = ExternalResult<M::Outcome>> + Send;
	/// Resolve an earlier operation without dispatching it. A negative
	/// lookup is inconclusive while an earlier request can still arrive.
	fn reconcile(
		&self,
		claim: ClaimContext<ExternalClaim>,
		request: M::Effect,
	) -> impl Future<Output = ExternalResult<M::Outcome>> + Send;
}

impl<M: Machine<Effect = Infallible>, A: Sync> ExternalActions<M> for A {
	async fn external(
		&self,
		_: ClaimContext<ExternalClaim>,
		request: Infallible,
	) -> ExternalResult<M::Outcome> {
		match request {}
	}
	async fn reconcile(
		&self,
		_: ClaimContext<ExternalClaim>,
		request: Infallible,
	) -> ExternalResult<M::Outcome> {
		match request {}
	}
}

/// The same actions run under single-step and managed execution. Implement
/// only the action traits used by this machine. Declare unused inputs as
/// [`Infallible`] to omit them.
pub trait MachineActions<M: Machine>:
	AtomicActions<M> + WaitableActions<M> + ExternalActions<M>
{
}
impl<M: Machine, A: AtomicActions<M> + WaitableActions<M> + ExternalActions<M>> MachineActions<M>
	for A
{
}

impl<M: Machine, C> PgMachine<M, C> {
	pub(super) fn address(&self, locked: &Locked<M::State>) -> MachineInstance {
		MachineInstance {
			installation: self.ctx.installation_id,
			kind: self.kind.clone(),
			id: locked.id,
			generation: locked.generation,
		}
	}

	pub(super) async fn authorize(
		&self,
		tx: &mut Tx<'_, Write>,
		locked: &Locked<M::State>,
		policy: &impl MachinePolicy<M>,
		action: AuthorizedAction<'_, M>,
	) -> Result<Authorization<M::Outcome>, TaskError<M::Error>> {
		tx.managed_savepoint(
			c::MACHINE_RUN_LABEL,
			async |tx| self.evaluate_permission(tx, locked, policy, action).await,
			|permission| match permission {
				Authorization::Current | Authorization::Durable(_) => SavepointDisposition::Keep,
				Authorization::Deferred | Authorization::Denied(_) => SavepointDisposition::Revert,
			},
		)
		.await
	}

	async fn evaluate_permission(
		&self,
		tx: &mut Tx<'_, Write>,
		locked: &Locked<M::State>,
		policy: &impl MachinePolicy<M>,
		action: AuthorizedAction<'_, M>,
	) -> Result<Authorization<M::Outcome>, TaskError<M::Error>> {
		let retry = match &action {
			AuthorizedAction::External {
				request,
				action: ExternalAction::Retry(history),
				..
			} => Some((*request, *history)),
			_ => None,
		};
		let instance = self.address(locked);
		let check = Arc::new(());
		let decision = policy
			.authorize(
				LockingReadTx(tx),
				AuthorizationRequest {
					check: check.clone(),
					instance: &instance,
					snapshot: &locked.snapshot,
					action,
				},
			)
			.await?;
		if let Authorization::Durable(grant) = &decision
			&& !Arc::ptr_eq(&grant.check, &check)
		{
			return Err(ParanoidError::invalid_state(
				"durable grant belongs to another policy check",
			)
			.into());
		}
		if matches!(decision, Authorization::Current | Authorization::Durable(_))
			&& let Some((request, history)) = retry
			&& policy.recovery(&instance, request, history) != Recovery::Idempotent
		{
			return Ok(Authorization::Deferred);
		}
		Ok(decision)
	}
}
