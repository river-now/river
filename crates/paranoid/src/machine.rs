//! Explicit checkpoints, transactional inboxes and crash recovery.
//!
//! Open each stable machine kind with [`Paranoid::open_machine`]. Start a
//! [managed worker](PgMachine::start_worker) with explicit permission and
//! action implementations. For single-step execution, pass the same policy
//! and actions to [`PgMachine::run_next_after`]. Reuse a [`MachinePoll`] per
//! worker so rejected actions cannot block other instances. A durable wait
//! consumes no connection or resident task between attempts.
//!
//! Keep behavior versions distinct from representation versions. Include
//! every live behavior, including dormant instances, and decoders for every
//! retained representation. During a rollout the new binary must also be
//! able to encode the active versions. New instances switch behavior and
//! writes switch formats when all live writers agree on a contract that
//! retains the active key or adopts the latest [key choice](crate::WriterKeys).
//! Existing instances stay on their original behavior and retention policy.
//! Change workflow semantics with a new behavior version. Resolve current
//! permission independently for every attempt using [`MachinePolicy`].
//! Inspect [version usage](crate::runtime::DetachedObserver::inspect_machine_versions)
//! before removing a behavior or decoder. Use [`PgMachine::maintain_payloads`]
//! to migrate dormant data or rotate encryption keys.
//!
//! Use typed signals for cancellation. A signal never interrupts an already
//! dispatched effect or pretends that it failed. The machine must reconcile
//! an uncertain effect before an inbox wait can accept cancellation. A
//! terminal decision intentionally abandons any remaining input. Children
//! already started run independently to completion.
//!
//! Only expose application-authorized projections of [`MachineSnapshot`].
//! Use [`PgCoherence::machines`] or [`PgCoherence::operations`] to track these reads.

mod actions;
mod admission;
mod children;
pub(crate) mod cleanup;
mod codec;
mod effects;
mod inbox;
mod instance;
use instance::Target;
pub use instance::{
	ApplyCommands, MachineInstance, PgMachineInstance, ReadCheckpoints, SendSignals,
};
mod inspection;
mod maintenance;
mod managed;
pub use managed::{
	MachineDelivery, MachinePhase, MachineWorkerConfig, MachineWorkerFailure, MachineWorkerHandle,
	MachineWorkerIssue, MachineWorkerSummary,
};
pub(crate) mod operation;
pub use crate::contract::OperationState;
pub use operation::{
	Operation, OperationCancellation, OperationRequest, OperationStart, OperationStatus,
	PgOperation, PgOperationConfig,
};
mod storage;
mod waitable;
mod wakeups;
mod worker;

pub use actions::{
	AtomicActions, Authorization, AuthorizationRequest, AuthorizedAction, DurableGrant,
	ExternalActions, ExternalCheck, GrantValidity, MachineActions, MachinePolicy, ProviderGate,
	ProviderHealth, WaitableActions,
};
pub use waitable::WaitableStep;

pub use children::AtomicStep;
pub use effects::{ExternalClaim, ExternalResult, GatedEffect};
pub(crate) use inspection::inspect_machine_versions;
pub use inspection::{MachineVersionUsage, MachineWriterVersions};
pub use maintenance::{MachineMaintenanceBatch, MachineMaintenanceCursor};
pub(crate) use storage::machine_table;
pub use worker::{MachinePoll, MachineRun};

use crate::coherence::PgCoherence;
use crate::contract::{
	MachineContract, MachineLimits, MachinePayloadContract, OperationLimits, constants as c,
};
use crate::db::bytea::Bytea;
use crate::db::{Database, Read, Write, owned_portable_query};
pub use crate::installation::codec::{StateCodec, StateCodecVersion};
use crate::installation::context::RuntimeContext;
use crate::installation::lifecycle::RuntimeWorkGuard;
use crate::installation::writer::ReaderRegistration;
use crate::kv::{RecordNamespace, Ttl};
use crate::{Paranoid, ParanoidError};
use primitives_rs::coherence::ReadCollector;
use primitives_rs::crypto::keysets::Keyset;
use primitives_rs::id::time_sortable::SortableId;
use primitives_rs::state_machine::{BehaviorVersion, Machine};
pub use primitives_rs::state_machine::{DispatchHistory, ExternalAction};
use std::error::Error;
use std::num::NonZeroU32;
use std::sync::Arc;
use storage::Storage;

/// Protection of all private payloads of a kind. The choice is permanent.
/// Scheduling metadata, including signal keys, parent links and observed
/// dependency identities, is visible in both modes. Use nonsecret identifiers.
pub enum MachineEncryption {
	/// Store plaintext state, signals and effect requests.
	Plain,
	/// Authenticate and encrypt state, signals and requests with ENVL v3.
	/// Supply a versioned writer choice and all required read keys.
	Encrypted(crate::WriterKeys),
}

/// Storage for one kind of message. Use a versioned codec for each
/// inhabited type and [`MachinePayload::absent`] for an impossible message.
pub struct MachinePayload<T, C>(Option<StateCodec<T, C>>);

impl<T, C> From<StateCodec<T, C>> for MachinePayload<T, C> {
	fn from(codec: StateCodec<T, C>) -> Self {
		Self(Some(codec))
	}
}

impl<C> MachinePayload<std::convert::Infallible, C> {
	/// This machine can never produce or consume messages of this type.
	pub fn absent() -> Self {
		Self(None)
	}
}

impl<T, C> MachinePayload<T, C> {
	/// Recover the codec when building a different writer configuration.
	pub fn into_codec(self) -> Option<StateCodec<T, C>> {
		self.0
	}

	fn codec(&self) -> Result<&StateCodec<T, C>, ParanoidError> {
		self.0.as_ref().ok_or_else(invalid_row)
	}

	fn contract(&self) -> Result<Option<MachinePayloadContract>, ParanoidError> {
		self.0
			.as_ref()
			.map(|codec| {
				Ok(MachinePayloadContract {
					version: codec.writer()?,
					schema: codec.schema.identifier().into(),
				})
			})
			.transpose()
	}
}

/// One machine kind. Identical behavior versions must have identical
/// semantics, including recovery and external request interpretation.
pub struct PgMachineConfig<M: Machine, C> {
	/// Application-wide identity of up to 1024 bytes. Put tenant identities
	/// in the state.
	pub kind: RecordNamespace,
	/// Behavior targeted by this deployment.
	pub machine: M,
	/// Earlier versions still required during rollout and recovery.
	pub previous_behaviors: Vec<M>,
	/// Checkpoint codec.
	pub state: StateCodec<M::State, C>,
	/// Signal codec. Equality must compare every meaningful field.
	pub signal: MachinePayload<M::Signal, C>,
	/// Exact external request codec. Conversion must preserve the request.
	pub effect: MachinePayload<M::Effect, C>,
	/// Maximum pending signals. Child completions and reservations share a separate allowance of this size.
	/// Also caps the number of outstanding child result handles.
	pub inbox_capacity: NonZeroU32,
	/// Maximum total pending and consumed signal records per instance.
	/// Must be at least the inbox capacity.
	pub deduplication_capacity: NonZeroU32,
	/// The database measures this retry interval from signal consumption.
	/// A slow commit can consume the entire interval. A terminal decision
	/// caps each receipt's remaining interval at `terminal_retention` from
	/// the terminal write. Pending signals remain until consumption or
	/// abandonment by a terminal decision.
	pub deduplication_retention: Ttl,
	/// Minimum time that a terminal snapshot remains available after commit.
	/// The first cleanup step that observes the committed result starts this
	/// interval. A parent reservation can retain the snapshot longer.
	pub terminal_retention: Ttl,
	/// Protection for the whole kind, including retained signals.
	pub encryption: MachineEncryption,
}

struct Definition<M: Machine, C> {
	machine: M,
	previous_behaviors: Vec<M>,
	state: StateCodec<M::State, C>,
	signal: MachinePayload<M::Signal, C>,
	effect: MachinePayload<M::Effect, C>,
}

struct Protection {
	tag: Vec<u8>,
	data: Keyset,
}

/// A handle bound to one installation, kind and set of admitted versions.
pub struct PgMachine<M: Machine, C> {
	registration: ReaderRegistration,
	pub(crate) ctx: Arc<RuntimeContext>,
	pub(crate) kind: RecordNamespace,
	pub(crate) reads: Option<(PgCoherence, ReadCollector)>,
	storage: Arc<Storage>,
	config: Arc<Definition<M, C>>,
	keys: Arc<[Protection]>,
	target: Arc<MachineContract>,
}

impl<M: Machine, C> Clone for PgMachine<M, C> {
	fn clone(&self) -> Self {
		Self {
			registration: self.registration,
			ctx: self.ctx.clone(),
			kind: self.kind.clone(),
			reads: self.reads.clone(),
			storage: self.storage.clone(),
			config: self.config.clone(),
			keys: self.keys.clone(),
			target: self.target.clone(),
		}
	}
}

/// Identifies one checkpoint of one incarnation, even if the machine
/// ID is reused after retention. This is a precondition, never authority.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct MachineRevision(pub SortableId);

impl MachineRevision {
	fn from_stored(Bytea(bytes): Bytea) -> Result<Self, ParanoidError> {
		stored_id(&bytes).map(Self)
	}
}

/// Authoritative application state. This value can contain secrets.
#[derive(Eq, PartialEq)]
pub struct MachineSnapshot<S> {
	/// The checkpoint visible in this transaction.
	pub state: S,
	/// Changes with every successful application transition.
	pub revision: MachineRevision,
	/// Behavior that will interpret this checkpoint.
	pub behavior_version: BehaviorVersion,
}

impl<S> std::fmt::Debug for MachineSnapshot<S> {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter
			.debug_struct("MachineSnapshot")
			.field("revision", &self.revision)
			.field("behavior_version", &self.behavior_version)
			.finish_non_exhaustive()
	}
}

/// Outcome of a conditional start.
#[must_use]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MachineStart {
	/// Inserted this instance. The address is provisional until commit.
	Started(MachineInstance),
	/// This ID is still present, possibly terminal. No input was compared.
	AlreadyExists,
}

/// Result of enqueueing an unconditional signal.
#[must_use]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignalDelivery {
	/// The transaction accepted the signal.
	Accepted,
	/// The exact request was already accepted.
	Duplicate,
	/// A different request has reserved this key.
	Conflict,
	/// No live or retained instance matches the requested ID and any bound generation.
	Missing,
	/// This instance no longer accepts new input.
	Terminal,
	/// Pending or retained capacity is exhausted. No delivery occurred.
	Full,
}

/// Result of applying a command to an observed checkpoint. In a caller-owned
/// transaction, acceptance and the resulting checkpoint are provisional until commit.
#[must_use]
#[derive(Debug, Eq, PartialEq)]
pub enum CommandDelivery<S> {
	/// The transaction applied the command and wrote this exact checkpoint.
	Accepted(MachineSnapshot<S>),
	/// The same key, precondition and signal were accepted earlier. The
	/// original checkpoint may already have changed.
	Duplicate,
	/// A different request has reserved this key.
	Conflict,
	/// No live or retained instance matches the requested ID and any bound generation.
	Missing,
	/// The checkpoint changed before delivery.
	Stale,
	/// This instance no longer accepts new input.
	Terminal,
	/// A previous input or deadline takes precedence, or the state is not waiting.
	NotReady,
	/// Retained capacity is exhausted. No delivery occurred.
	Full,
}

impl Paranoid {
	/// Install and join a machine kind on native V2 storage. This refuses
	/// incompatible deployments before they can start, signal or claim work.
	/// Repeated opens share a live registration. If Paranoid retires it
	/// after the process lease expires, reopen the machine. Earlier
	/// handles remain invalid.
	pub async fn open_machine<M: Machine, C>(
		&self,
		config: PgMachineConfig<M, C>,
	) -> Result<PgMachine<M, C>, ParanoidError> {
		if config.deduplication_capacity < config.inbox_capacity {
			return Err(ParanoidError::invalid_input(
				"deduplication_capacity",
				"must cover every inbox slot",
			));
		}
		self.open_machine_definition(
			config.kind,
			Definition {
				machine: config.machine,
				previous_behaviors: config.previous_behaviors,
				state: config.state,
				signal: config.signal,
				effect: config.effect,
			},
			MachineLimits::Workflow {
				inbox_capacity: config.inbox_capacity,
				receipt_capacity: config.deduplication_capacity,
				receipt_micros: finite_retention(config.deduplication_retention)?,
			},
			config.terminal_retention,
			config.encryption,
		)
		.await
	}

	async fn open_machine_definition<M: Machine, C>(
		&self,
		kind: RecordNamespace,
		config: Definition<M, C>,
		limits: MachineLimits,
		terminal_retention: Ttl,
		encryption: MachineEncryption,
	) -> Result<PgMachine<M, C>, ParanoidError> {
		let ctx = Arc::clone(self.context());
		let _work = ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let mut machine =
			PgMachine::prepare(ctx, kind, config, limits, terminal_retention, encryption).await?;
		machine.registration = machine.register().await?;
		Ok(machine)
	}
}

impl<M: Machine, C> PgMachine<M, C> {
	fn work(&self) -> Result<RuntimeWorkGuard, ParanoidError> {
		self.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)
	}

	fn behavior(&self, version: BehaviorVersion) -> Result<&M, ParanoidError> {
		std::iter::once(&self.config.machine)
			.chain(&self.config.previous_behaviors)
			.find(|definition| definition.behavior_version() == version)
			.ok_or_else(|| ParanoidError::unsupported_version("machine behavior is not registered"))
	}

	fn track(&self, tx: &mut crate::db::Tx<'_, Write>) {
		self.ctx
			.coherence
			.track_machine_writes(tx, self.kind.as_bytes());
	}
}

impl<M: Machine, C: Error + Send + Sync + 'static> PgMachine<M, C> {
	/// Insert an initial checkpoint in the caller's transaction or in a
	/// pool-owned transaction. A reused ID starts a distinct generation.
	/// Save [`MachineStart::Started`]'s address with the application owner
	/// before commit. A conflict never grants ownership of the existing ID.
	pub async fn start(
		&self,
		database: impl Database<Write>,
		id: SortableId,
		state: &M::State,
	) -> Result<MachineStart, ParanoidError>
	where
		M::State: PartialEq,
	{
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		self.ctx
			.write_with_savepoint(database, c::MACHINE_START_LABEL, async |tx| {
				let active = self.admit(tx).await?;
				self.insert(tx, &active, id, state, None).await
			})
			.await
	}

	/// Read the current checkpoint, including a terminal checkpoint until
	/// cleanup physically removes it. Coherent reads track absence too.
	/// To bind a read to an authorized incarnation, use [`Self::instance_reader`].
	pub async fn snapshot(
		&self,
		database: impl Database<Read>,
		id: SortableId,
	) -> Result<Option<MachineSnapshot<M::State>>, ParanoidError> {
		self.snapshot_target(database, Target::current(id)).await
	}

	async fn snapshot_target(
		&self,
		database: impl Database<Read>,
		target: Target,
	) -> Result<Option<MachineSnapshot<M::State>>, ParanoidError> {
		let id = target.id;
		let pending = self.reads.as_ref().map(|(coherence, reads)| {
			coherence.machine_read(reads, &database, self.kind.as_bytes(), id)
		});
		let result = async {
			let _work = self.ctx.lifecycle.enter_database_work(&database)?;
			let label = c::MACHINE_SNAPSHOT_LABEL;
			let reads = self.reads.as_ref().map(|(_, reads)| reads);
			self.ctx
				.read_with_evidence(database, label, reads, async |tx| {
					let sql = audited_sql!(
						"SELECT p.version, k.contract, m.revision, m.behavior, m.state_version, m.checkpoint \
					 FROM {protocol} p CROSS JOIN {kinds} k \
					 JOIN {readers} r ON r.kind OPERATOR(pg_catalog.=) k.kind \
					 AND r.instance_id OPERATOR(pg_catalog.=) $4 AND r.registration_id OPERATOR(pg_catalog.=) $5 \
					 JOIN {instances} i ON i.instance_id OPERATOR(pg_catalog.=) r.instance_id \
					 AND i.expires_at OPERATOR(pg_catalog.>) {clock} \
					 LEFT JOIN {machines} m ON \
					 m.kind OPERATOR(pg_catalog.=) k.kind AND m.id OPERATOR(pg_catalog.=) $2 \
					 AND ($3::pg_catalog.bytea IS NULL OR m.generation OPERATOR(pg_catalog.=) $3) \
					 WHERE k.kind OPERATOR(pg_catalog.=) $1",
						protocol = &self.storage.protocol,
						kinds = &self.storage.kinds,
						readers = &self.storage.readers,
						instances = &self.ctx.layout.instances,
						clock = &crate::db::audited_sql::PgStatementMicrosSql,
						machines = &self.storage.machines,
					);
					let (version, Bytea(bytes), revision, behavior, representation, checkpoint) =
						tx.fetch_optional_as::<(
							i16,
							Bytea,
							Option<Bytea>,
							Option<i64>,
							Option<i32>,
							Option<Bytea>,
						)>(
							label,
							owned_portable_query(sql)
								.bind_validated(self.kind.as_bytes())
								.bind_validated(id.as_bytes().as_slice())
								.bind_validated(
									target
										.generation
										.as_ref()
										.map(|generation| generation.as_bytes().as_slice()),
								)
								.bind_validated(self.ctx.instance_id.as_bytes().as_slice())
								.bind_validated(self.registration.id()?),
						)
						.await?
						.ok_or_else(|| {
							ParanoidError::precondition_failed(
								"machine registration expired, reopen the kind",
							)
						})?;
					Storage::check(version)?;
					self.validate_contract(&MachineContract::decode(&bytes)?)?;
					match (revision, behavior, representation, checkpoint) {
						(None, None, None, None) => Ok(None),
						(
							Some(revision),
							Some(behavior),
							Some(representation),
							Some(Bytea(checkpoint)),
						) => self
							.decode_snapshot(
								id,
								MachineRevision::from_stored(revision)?,
								behavior,
								representation,
								&checkpoint,
							)
							.map(Some),
						_ => Err(invalid_row()),
					}
				})
				.await
		}
		.await;
		match pending {
			Some(pending) => pending.finish(result),
			None => result,
		}
	}
}

fn invalid_row() -> ParanoidError {
	ParanoidError::invalid_state("invalid durable machine checkpoint or metadata")
}

fn stored_id(bytes: &[u8]) -> Result<SortableId, ParanoidError> {
	SortableId::from_bytes(bytes).map_err(|_| invalid_row())
}

fn new_id() -> Result<SortableId, ParanoidError> {
	SortableId::generate().map_err(|error| {
		ParanoidError::internal_with_source("could not generate machine identity", error)
	})
}

fn finite_retention(ttl: Ttl) -> Result<i64, ParanoidError> {
	ttl.positive_micros().ok_or_else(|| {
		ParanoidError::invalid_input("retention", "machine retention must be finite")
	})
}

fn checkpoint_limit(number: Option<i64>) -> Result<Option<NonZeroU32>, ParanoidError> {
	number
		.map(|value| {
			u32::try_from(value)
				.ok()
				.and_then(NonZeroU32::new)
				.ok_or_else(invalid_row)
		})
		.transpose()
}

fn behavior_version(number: i64) -> Result<BehaviorVersion, ParanoidError> {
	u32::try_from(number)
		.ok()
		.and_then(NonZeroU32::new)
		.map(BehaviorVersion)
		.ok_or_else(invalid_row)
}
