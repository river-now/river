//! Recover a particular database write even if its reply is lost.
//!
//! Open a stable kind with [`Paranoid::open_mutation`]. An authorized private
//! read can return an opaque [`SubmissionWindow`] without caching it. The caller
//! pairs that window with a fresh random action key. Reconstruct the ID on the
//! server with [`MutationId::from_parts`]. Alternatively, [`SubmissionWindow::prepare`]
//! creates a complete ID in Rust. Preserve the original pair or complete ID
//! before dispatch if recovery must survive a restart. Never renew or replace
//! an uncertain ID.
//!
//! A caller can always choose another ID. Enforce business uniqueness in
//! the transaction independently of receipt retention, for example with a
//! unique constraint on the invoice in a payment ledger.
//!
//! [`PgMutation::execute`] commits a receipt and the application's SQL in the
//! same transaction. An interrupted call may already have committed. Use
//! [`PgMutation::lookup`] to recover its outcome without executing anything.
//! [`PgMutation::close_if_unused`] can also prevent a late original request
//! from starting. A recovery service can use [`Paranoid::open_mutation_recovery`]
//! without registering an execution callback.
//!
//! To accept durable work, start a [machine](crate::machine) in the borrowed
//! transaction and record its exact instance as the outcome. That receipt
//! proves acceptance even after the machine finishes or is cancelled.
//! Check status separately. Only settlement or reconciliation can establish
//! what an external provider did.
//!
//! Every recorded outcome is a private domain decision for the application.
//! Before disclosing either a new or a recovered decision, project it under
//! current policy. Permission to execute need not permit disclosure of every
//! field. Authorize the original resource even when a retry names another one.
//!
//! The database shares windows across callers of a kind. A window stops
//! admitting actions when it fills or reaches its deadline. Recovery lasts
//! for at least the configured period after both the original deadline and
//! the last admitted transaction. Include [`Paranoid::cleanup`]
//! in regular maintenance to retire idle windows and reclaim expired evidence.

mod admission;
pub(crate) mod cleanup;
mod codec;
mod execution;
mod maintenance;
pub use maintenance::MutationWriterVersions;
pub(crate) use maintenance::inspect_mutation_versions;
mod storage;

use crate::contract::{MutationContract, MutationReaderContract, constants as c};
use crate::db::bytea::Bytea;
use crate::db::{BorrowedTx, LockingReadTx, Read, Tx, Write, owned_portable_query};
pub use crate::installation::codec::{StateCodec, StateCodecVersion};
use crate::installation::context::RuntimeContext;
use crate::installation::lifecycle::RuntimeWorkGuard;
use crate::installation::writer::{Admission, ReaderRegistration, ScopedKey};
use crate::kv::{RecordKey, RecordNamespace, Ttl};
use crate::records::state_schema::StateSchema;
use crate::{Paranoid, ParanoidError, TaskError};
pub use codec::{MutationId, SubmissionWindow};
pub use maintenance::{MutationMaintenanceBatch, MutationMaintenanceCursor, MutationVersionUsage};
use primitives_rs::crypto::Key32;
pub use primitives_rs::state_machine::BehaviorVersion;
use std::error::Error;
use std::num::NonZeroU32;
use std::sync::Arc;
use storage::Storage;

/// Decide permission under current policy, even for an earlier behavior.
pub enum MutationAccess<'a, Command> {
	/// Supply a reusable token. This grants no right to execute or read.
	IssueWindow,
	/// Start new work under the supplied behavior.
	Execute {
		/// Behavior selected when the window was issued.
		behavior: BehaviorVersion,
		/// Complete request including resource identity and preconditions.
		command: &'a Command,
	},
	/// Access an earlier decision, including when checking for a conflict.
	ReadOutcome {
		/// Original behavior.
		behavior: BehaviorVersion,
		/// Original authenticated request. Authorize this resource independently
		/// of any request supplied with the retry.
		command: &'a Command,
	},
	/// Read the status of an action with no accessible domain outcome.
	ReadStatus,
	/// Prevent an unused ID from executing.
	CloseIfUnused,
}

/// The application defines exactly which request fields affect the write.
/// Include target identity, preconditions, units and all relevant options in
/// the command. Compare equivalent wire representations as the same command.
pub trait MutationPolicy: Send + Sync {
	/// Trusted per-request state, including authenticated identities.
	type Caller: Sync;
	/// Equality must distinguish all different operations.
	type Command: Eq + Send + Sync;
	/// Domain decision, projected separately into authorized public output.
	type Outcome: PartialEq + Send + Sync;
	/// Application failures including authorization denial.
	type Error: Send;

	/// Identify the caller across sessions and policy changes. Derive 1 to 256
	/// opaque bytes from trusted state. Use an unambiguous encoding for compound
	/// identities. Never reassign a scope, even after account deletion.
	///
	/// The database stores this key with each receipt. Keep the encoding stable
	/// across all versions that can issue or recover the same actions. Check
	/// current permissions separately in [`Self::authorize`].
	fn caller_scope(&self, caller: &Self::Caller) -> RecordKey;
	/// Check current access on every operation, including duplicate execution.
	/// Return an application error to deny access. This method always runs on
	/// the current definition and must have no side effects. A single request
	/// can require more than one check. In particular, if a submission window
	/// closes during authorization, issuance checks access again in a fresh
	/// transaction before allocating a replacement.
	/// Use Paranoid locking reads or read-only application SQL to lock mutable
	/// policy or approval rows when revocation must serialize with a decision.
	/// These locks survive rollback of a refused callback.
	fn authorize(
		&self,
		caller: &Self::Caller,
		access: MutationAccess<'_, Self::Command>,
		tx: LockingReadTx<'_, '_>,
	) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// Execution requires the current access policy and an implementation of the write.
/// A server that only recovers decisions implements [`MutationPolicy`] alone.
pub trait Mutation: MutationPolicy {
	/// Change this version when behavior or retention policy changes.
	fn behavior_version(&self) -> BehaviorVersion;
	/// Run under the original behavior, after authorization and reservation.
	/// This can run again after rollback. Limit effects to the lent transaction.
	/// Derive targets and preconditions from the complete command and stable
	/// caller scope. A new session or a changed selection must not retarget it.
	/// Paranoid owns savepoint control for the whole callback. Application
	/// SQL that controls savepoints fails before executing any statement.
	/// Returning an error aborts the action and its receipt.
	fn apply(
		&self,
		caller: &Self::Caller,
		command: &Self::Command,
		step: &mut MutationStep<'_, '_>,
	) -> impl Future<Output = Result<MutationDecision<Self::Outcome>, Self::Error>> + Send;
}

/// A database-only operation. Only Paranoid can commit or roll back the
/// transaction. External operations need their own settlement mechanism.
pub struct MutationStep<'step, 'tx> {
	tx: &'step mut Tx<'tx, Write>,
	key: RecordKey,
}
impl<'tx> MutationStep<'_, 'tx> {
	/// Join a SQL, coherence or Paranoid operation to this atomic write.
	pub fn tx(&mut self) -> BorrowedTx<'_, 'tx> {
		BorrowedTx(self.tx)
	}
	/// Bounded signal key derived from the validated, caller-bound ID.
	/// Keep the original expected revision in the command and derive the
	/// outcome from the accepted checkpoint before returning.
	pub fn signal_key(&self) -> &RecordKey {
		&self.key
	}
}

/// The application's terminal domain decision.
#[derive(Debug, Eq, PartialEq)]
#[must_use]
pub enum MutationDecision<Outcome> {
	/// Commit the callback's writes with this outcome.
	Applied(Outcome),
	/// Roll back the callback's writes and commit just this refusal. Rollback
	/// also releases locks acquired inside the callback. Take any locks that
	/// must protect the decision through commit in [`MutationPolicy::authorize`].
	Refused(Outcome),
}

/// Only a recorded decision or confirmed closure is conclusive. An error,
/// including a denied lookup, does not resolve any earlier attempt.
#[derive(Debug, Eq, PartialEq)]
#[must_use]
pub enum MutationResult<Outcome> {
	/// The original private decision, including when recovered after other
	/// writes. Apply current disclosure policy before returning any fields.
	Recorded(MutationDecision<Outcome>),
	/// A different command was already recorded under this ID.
	Conflict,
	/// This ID cannot execute and no business write committed.
	Closed,
	/// No visible decision yet. An in-flight write may still commit.
	Unresolved,
	/// Evidence has expired. Execution is permanently disabled for the ID.
	Expired,
}

/// One operation kind. Each behavior version fixes the submission and recovery
/// periods, window and action capacities, and command and outcome byte limits.
/// Paranoid applies the current access policy even when executing or recovering
/// an earlier behavior. Paranoid never evicts a live receipt to free capacity.
pub struct PgMutationConfig<M: Mutation, C> {
	/// Stable identity of up to 1024 bytes for this operation across deployments.
	pub kind: RecordNamespace,
	/// The desired behavior and current authorization policy.
	pub operation: M,
	/// Older behaviors still admitting work during a rollout.
	pub previous_behaviors: Vec<M>,
	/// Versioned command readers and desired writer.
	pub command: StateCodec<M::Command, C>,
	/// Versioned outcome readers and desired writer.
	pub outcome: StateCodec<M::Outcome, C>,
	/// Requested writer key and read keys. Include every outstanding token key
	/// through recovery, even after rotating all stored receipts.
	pub keys: crate::WriterKeys,
	/// Finite duration of a shared submission window. A token issued late
	/// in a window has only its remaining time.
	pub submission_period: Ttl,
	/// Minimum recovery duration after the later of the submission deadline
	/// and the last writer's commit. Both periods together must fit in
	/// [`crate::kv::MAX_TTL`].
	pub recovery_period: Ttl,
	/// Maximum retained windows per kind, including those awaiting cleanup.
	/// Issuance can open another window when the previous one fills.
	pub window_capacity: NonZeroU32,
	/// Maximum recorded outcomes and explicit closures per window.
	/// Filling the window ends admission. Once admitted writers drain, all
	/// unused IDs in the window are closed without individual receipts.
	pub action_capacity: NonZeroU32,
	/// Maximum encoded command bytes before envelope protection. Choose a
	/// limit that also accommodates migrations of this window's data.
	/// New work must encode losslessly within the limit after authorization
	/// and before [`Mutation::apply`]. Retries compare with the decoded
	/// original command without requiring another encoding.
	pub max_command_bytes: NonZeroU32,
	/// Maximum encoded outcome bytes before envelope protection, including
	/// any future migrations of this window's data.
	pub max_outcome_bytes: NonZeroU32,
}

/// A typed operation registered with one Paranoid installation.
pub struct PgMutation<M: Mutation, C> {
	inner: Arc<Registered<M, C>>,
}

/// Register an existing kind for recovery without selecting a writer.
/// The schemas need decoders for retained and admitted data. No encoder,
/// execution callback or previous behavior implementation is required.
pub struct PgMutationRecoveryConfig<P: MutationPolicy, C> {
	/// Stable operation identity.
	pub kind: RecordNamespace,
	/// Derive the original scope and apply current authorization.
	pub policy: P,
	/// Decode original requests for authorization.
	pub command: Arc<StateSchema<P::Command, C>>,
	/// Decode original decisions.
	pub outcome: Arc<StateSchema<P::Outcome, C>>,
	/// Include every outstanding token and receipt key. Order has no meaning.
	pub keys: Vec<Key32>,
}

/// An authorized recovery server can read a decision or prevent a late write.
/// This handle cannot issue tokens, execute commands or promote a writer.
pub struct PgMutationRecovery<P: MutationPolicy, C> {
	inner: Arc<Registered<P, C, MutationReaderContract>>,
}

impl<P: MutationPolicy, C> Clone for PgMutationRecovery<P, C> {
	fn clone(&self) -> Self {
		Self {
			inner: self.inner.clone(),
		}
	}
}

struct Writer<M: Mutation, C> {
	target: MutationContract,
	previous_behaviors: Vec<M>,
	command: StateCodec<M::Command, C>,
	outcome: StateCodec<M::Outcome, C>,
}

struct Registered<M: MutationPolicy, C, Role = Writer<M, C>> {
	registration: ReaderRegistration,
	ctx: Arc<RuntimeContext>,
	storage: Storage,
	kind: RecordNamespace,
	policy: M,
	command: Arc<StateSchema<M::Command, C>>,
	outcome: Arc<StateSchema<M::Outcome, C>>,
	role: Role,
	keys: Vec<codec::Protection>,
}

impl<M: Mutation, C> Clone for PgMutation<M, C> {
	fn clone(&self) -> Self {
		Self {
			inner: self.inner.clone(),
		}
	}
}

impl Paranoid {
	/// Install and register one stable operation. All live participants must
	/// support the active writer and every retained representation. Promotion
	/// requires all live writers to agree on a contract that retains the
	/// active key or adopts the latest [key choice](crate::WriterKeys).
	/// Repeated opens share a live registration. If Paranoid retires it
	/// after the process lease expires, reopen the operation. Earlier
	/// handles remain invalid.
	pub async fn open_mutation<M: Mutation, C>(
		&self,
		config: PgMutationConfig<M, C>,
	) -> Result<PgMutation<M, C>, ParanoidError> {
		let ctx = Arc::clone(self.context());
		let _work = ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let mut operation = Registered::prepare(ctx, config).await?;
		operation.registration = operation.register().await?;
		Ok(PgMutation {
			inner: Arc::new(operation),
		})
	}

	/// Register a recovery server for an existing operation. Registration
	/// checks every retained representation and each live writer proposal.
	/// Repeated opens share a live registration. If Paranoid retires it
	/// after the process lease expires, reopen the operation. Earlier
	/// handles remain invalid.
	pub async fn open_mutation_recovery<P: MutationPolicy, C>(
		&self,
		config: PgMutationRecoveryConfig<P, C>,
	) -> Result<PgMutationRecovery<P, C>, ParanoidError> {
		let ctx = Arc::clone(self.context());
		let _work = ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let keys = ScopedKey::derive(
			&ctx,
			config.kind.as_bytes(),
			config.keys,
			c::MUTATION_KEY_PURPOSE,
		)?;
		let keys = codec::protections(keys)?;
		let role = MutationReaderContract::new(&config.command, &config.outcome, &keys)?;
		let storage = Storage::new(&ctx.layout);
		let mut reader = Registered {
			registration: ReaderRegistration::Joining,
			ctx,
			storage,
			kind: config.kind,
			policy: config.policy,
			command: config.command,
			outcome: config.outcome,
			role,
			keys,
		};
		reader.registration = reader.register_recovery().await?;
		Ok(PgMutationRecovery {
			inner: Arc::new(reader),
		})
	}
}

impl<M: MutationPolicy, C, Role> Registered<M, C, Role> {
	fn work(&self) -> Result<RuntimeWorkGuard, ParanoidError> {
		self.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)
	}
}

impl<M: Mutation, C> Registered<M, C> {
	fn definition(&self, version: BehaviorVersion) -> Result<&M, ParanoidError> {
		std::iter::once(&self.policy)
			.chain(&self.role.previous_behaviors)
			.find(|definition| definition.behavior_version() == version)
			.ok_or_else(|| {
				ParanoidError::unsupported_version("mutation behavior is not registered")
			})
	}
}

fn invalid_row() -> ParanoidError {
	ParanoidError::invalid_state("invalid mutation receipt or metadata")
}

fn behavior_version(version: i64) -> Result<BehaviorVersion, ParanoidError> {
	u32::try_from(version)
		.ok()
		.and_then(NonZeroU32::new)
		.map(BehaviorVersion)
		.ok_or_else(invalid_row)
}
