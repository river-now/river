//! A standalone operation uses the same checkpoint, due queue, permission
//! check, payload maintenance and worker as a waitable workflow step.

use super::worker::Locked;
use super::*;
use crate::coherence::{CoherentMachines, TrackedRead};
use crate::db::{LockingReadTx, Pool, TransactionFailure};
use crate::installation::writer::Admission;
use crate::{Attempt, AttemptDecision, TaskError};
use primitives_rs::state_machine::{AttemptWindow, Event, Step, Terminal};
use std::convert::Infallible;

// Each checkpoint write binds the payload once. Reserve 64 KiB for the
// statement, identifiers, fixed-size fields, protocol framing and storage
// tag. Reading a checkpoint can also return a full wake registration.
const PLAIN_CHECKPOINT_LIMIT: usize =
	c::MAX_WIRE_REQUEST_BYTES - 64 * 1024 - c::MACHINE_REGISTRATION_MAX_BYTES;

impl MachineEncryption {
	/// Largest permitted byte limit for an encoded operation checkpoint
	/// before Paranoid adds the storage tag or encrypts the payload.
	pub fn max_operation_checkpoint_bytes(&self) -> NonZeroU32 {
		let bytes = match self {
			Self::Plain => PLAIN_CHECKPOINT_LIMIT,
			Self::Encrypted(_) => primitives_rs::crypto::encryption::MAX_PLAINTEXT_LEN,
		};
		let limit = u32::try_from(bytes).expect("operation checkpoint capacity fits in u32");
		NonZeroU32::new(limit).expect("operation checkpoint capacity is positive")
	}
}

/// One replayable operation. Each attempt runs inside a fresh transaction.
/// The latest registered definition on this worker supplies the permission
/// check. The pinned definition supplies the transaction itself.
pub trait Operation: Send + Sync + 'static {
	/// Immutable input. Include any business preconditions and a stable owner.
	type Input: Clone + Eq + Send + Sync;
	/// A committed result.
	type Success: PartialEq + Send + Sync;
	/// Permanent business refusal or denial of permission.
	type Refusal: PartialEq + Send + Sync;
	/// Execution failure. Failures leave the checkpoint pending.
	type Error: Send;

	/// Change when the meaning of an accepted operation changes.
	fn behavior_version(&self) -> BehaviorVersion;

	/// Check current permission under transaction locks or validate a grant
	/// in the input. Perform no application writes here.
	fn authorize(
		&self,
		tx: LockingReadTx<'_, '_>,
		request: OperationRequest<'_, Self>,
	) -> impl Future<Output = Result<Authorization<Self::Refusal>, TaskError<Self::Error>>> + Send
	where
		Self: Sized;

	/// Borrow this transaction for every effect. Any result other than
	/// success discards all provisional effects, including nested attempts.
	fn attempt(
		&self,
		attempt: &mut Attempt<'_, '_>,
		input: Self::Input,
	) -> impl Future<Output = crate::AttemptResult<Self::Success, Self::Refusal, Self::Error>> + Send;
}

/// Input and authority for the exact instance under lock.
pub struct OperationRequest<'a, O: Operation> {
	/// Original input.
	pub input: &'a O::Input,
	/// Exact address of this operation.
	pub instance: &'a MachineInstance,
	/// Pinned definition of the operation.
	pub behavior_version: BehaviorVersion,
	/// Exclusive cutoff for this operation.
	pub deadline_unix_micros: i64,
	request: AuthorizationRequest<'a, Program<O>>,
}

impl<O: Operation> OperationRequest<'_, O> {
	/// Select a grant from the stored input. Check its scope, validity and
	/// limits for this operation. Return `None` if permission is absent.
	pub fn durable_grant<G: ?Sized>(
		&self,
		select_fn: fn(&O::Input) -> Option<&G>,
		permits_fn: impl FnOnce(&G, &Self) -> Option<GrantValidity>,
	) -> Option<DurableGrant> {
		self.request.durable_grant(
			|state| match state {
				OperationState::Pending { input, .. } => Some(input),
				_ => None,
			},
			|input, _| permits_fn(select_fn(input)?, self),
		)
	}
}

/// Stored operation state with the application's types.
pub type OperationStatus<O> =
	OperationState<<O as Operation>::Input, <O as Operation>::Success, <O as Operation>::Refusal>;

/// Storage, rollout and admission for a standalone operation kind.
pub struct PgOperationConfig<O: Operation, C> {
	/// A stable kind distinct from all other operations and workflows.
	pub kind: RecordNamespace,
	/// Target behavior and current access policy.
	pub operation: O,
	/// Earlier behaviors still required by pending and retained work.
	pub previous_behaviors: Vec<O>,
	/// Versioned encoding of pending input and terminal results.
	pub state: StateCodec<OperationStatus<O>, C>,
	/// Maximum pending and retained instances combined. Admission never
	/// evicts a retained result.
	pub capacity: NonZeroU32,
	/// Maximum encoded bytes before encryption for each new operation. Every
	/// representation of its input and possible results must fit, including
	/// during maintenance. Changing this limit leaves earlier limits intact.
	/// The limit must fit [`MachineEncryption::max_operation_checkpoint_bytes`].
	/// An oversized result rolls back the entire attempt.
	pub max_checkpoint_bytes: NonZeroU32,
	/// Minimum time that the final decision remains available after commit.
	/// The first cleanup step that observes the committed result starts this
	/// interval. The operation occupies a slot until cleanup removes it.
	pub terminal_retention: Ttl,
	/// Protect private inputs, grants and outcomes with encryption.
	pub encryption: MachineEncryption,
}

/// A standalone application operation with no signal queue or external effects.
pub struct PgOperation<O: Operation, C> {
	machine: PgMachine<Program<O>, C>,
}

impl<O: Operation, C> Clone for PgOperation<O, C> {
	fn clone(&self) -> Self {
		Self {
			machine: self.machine.clone(),
		}
	}
}

/// Bind status reads for one operation kind to a computation's collector.
pub struct CoherentOperations<O: Operation, C>(CoherentMachines<Program<O>, C>);

impl<O: Operation, C> Clone for CoherentOperations<O, C> {
	fn clone(&self) -> Self {
		Self(self.0.clone())
	}
}

impl PgCoherence {
	/// Enable status tracking through the operation's machine. Writes and
	/// terminal cleanup invalidate reads regardless of the writer's runtime.
	pub async fn operations<O: Operation, C>(
		&self,
		operation: PgOperation<O, C>,
	) -> Result<CoherentOperations<O, C>, ParanoidError> {
		self.machines(operation.machine)
			.await
			.map(CoherentOperations)
	}
}

impl<O: Operation, C> CoherentOperations<O, C> {
	/// Track the status or absence of an authorized operation on the primary.
	pub fn reading(
		&self,
		reads: &ReadCollector,
	) -> Result<TrackedRead<PgOperation<O, C>, &Pool<Write>>, ParanoidError> {
		Ok(self
			.0
			.reading(reads)?
			.map_handle(|machine| PgOperation { machine }))
	}

	/// Bind an explicit read pool or transaction from this installation.
	/// A transaction can provide wakeup hints but cannot certify reuse.
	pub fn reading_from<D: Database<Read>>(
		&self,
		database: D,
		reads: &ReadCollector,
	) -> Result<TrackedRead<PgOperation<O, C>, D>, ParanoidError> {
		Ok(self
			.0
			.reading_from(database, reads)?
			.map_handle(|machine| PgOperation { machine }))
	}
}

struct Program<O>(O);
struct Command<I>(I);
enum Completion<T, R> {
	Success(T),
	Refusal(R),
	Cancel,
}
enum Failure<E> {
	Application(E),
	InvalidEvent,
}

impl<O: Operation> Machine for Program<O> {
	type State = OperationStatus<O>;
	type Signal = Infallible;
	type Atomic = Infallible;
	type Waitable = Command<O::Input>;
	type Effect = Infallible;
	type Outcome = Completion<O::Success, O::Refusal>;
	type Error = Failure<O::Error>;
	fn behavior_version(&self) -> BehaviorVersion {
		self.0.behavior_version()
	}
	fn step(&self, state: &Self::State) -> Step<Self::Atomic, Self::Effect, Self::Waitable> {
		use OperationState::*;
		match state {
			Pending {
				input,
				deadline_unix_micros,
			} => Step::Waitable {
				intent: Command(input.clone()),
				window: AttemptWindow::Until {
					unix_micros: *deadline_unix_micros,
				},
			},
			Succeeded(_) => Step::Terminal(Terminal::Completed),
			Rejected(_) | Denied(_) | Expired => Step::Terminal(Terminal::Failed),
			Cancelled => Step::Terminal(Terminal::Cancelled),
		}
	}
	fn transition(
		&self,
		state: &Self::State,
		event: Event<Self::Signal, Self::Outcome>,
	) -> Result<Self::State, Self::Error> {
		use OperationState::*;
		if !matches!(state, Pending { .. }) {
			return Err(Failure::InvalidEvent);
		}
		Ok(match event {
			Event::Atomic(Completion::Success(value)) => Succeeded(value),
			Event::Rejected(Completion::Refusal(reason)) => Rejected(reason),
			Event::Denied(Completion::Refusal(reason)) => Denied(reason),
			Event::Atomic(Completion::Cancel) => Cancelled,
			Event::Deadline => Expired,
			_ => return Err(Failure::InvalidEvent),
		})
	}
}

type Outcome<O> = Completion<<O as Operation>::Success, <O as Operation>::Refusal>;
type ExecutionError<O> = TaskError<Failure<<O as Operation>::Error>>;
fn invalid_transition<E>(rollback: Option<crate::db::DatabaseError>) -> TaskError<E> {
	let error = invalid_row().into();
	match rollback {
		Some(cleanup) => TaskError::from_rollback_failure(error, cleanup),
		None => error,
	}
}
fn unwrap_error<E>(failure: TaskError<Failure<E>>) -> TaskError<E> {
	match failure {
		TaskError::Task {
			error: Failure::Application(error),
			release,
			rollback_error,
		} => TaskError::Task {
			error,
			release,
			rollback_error,
		},
		TaskError::Task {
			error: Failure::InvalidEvent,
			rollback_error,
			..
		} => invalid_transition(rollback_error),
		TaskError::ClaimLost => TaskError::ClaimLost,
		TaskError::Paranoid(error) => TaskError::Paranoid(error),
	}
}

impl<O: Operation, C: Send + Sync + 'static> MachinePolicy<Program<O>> for PgOperation<O, C> {
	async fn authorize(
		&self,
		tx: LockingReadTx<'_, '_>,
		request: AuthorizationRequest<'_, Program<O>>,
	) -> Result<Authorization<Outcome<O>>, ExecutionError<O>> {
		let OperationState::Pending {
			input,
			deadline_unix_micros,
		} = &request.snapshot.state
		else {
			return Err(invalid_row().into());
		};
		let request = OperationRequest {
			input,
			instance: request.instance,
			behavior_version: request.snapshot.behavior_version,
			deadline_unix_micros: *deadline_unix_micros,
			request,
		};
		let authority = self
			.machine
			.config
			.machine
			.0
			.authorize(tx, request)
			.await
			.map_err(|err| err.map_task(Failure::Application))?;
		Ok(match authority {
			Authorization::Current => Authorization::Current,
			Authorization::Durable(grant) => Authorization::Durable(grant),
			Authorization::Denied(reason) => Authorization::Denied(Completion::Refusal(reason)),
			Authorization::Deferred => Authorization::Deferred,
		})
	}
}

impl<O: Operation, C: Send + Sync + 'static> WaitableActions<Program<O>> for PgOperation<O, C> {
	async fn waitable(
		&self,
		step: &mut WaitableStep<'_, '_>,
		Command(input): Command<O::Input>,
	) -> Result<AttemptDecision<Outcome<O>, Outcome<O>>, ExecutionError<O>> {
		let behavior = self.machine.behavior(step.behavior_version())?;
		let outcome = behavior
			.0
			.attempt(step.attempt(), input)
			.await
			.map_err(|err| err.map_task(Failure::Application))?;
		Ok(match outcome {
			AttemptDecision::Succeeded(value) => {
				AttemptDecision::Succeeded(Completion::Success(value))
			}
			AttemptDecision::Rejected(reason) => {
				AttemptDecision::Rejected(Completion::Refusal(reason))
			}
			AttemptDecision::Blocked => AttemptDecision::Blocked,
		})
	}
}

/// The caller's transaction owns the acceptance decision.
#[derive(Clone, Debug, Eq, PartialEq)]
#[must_use]
pub enum OperationStart {
	/// Save this address with the owner before committing.
	Accepted(MachineInstance),
	/// No input comparison or authorization of the existing instance occurred.
	AlreadyExists,
	/// All slots are retained. No new work was accepted.
	Full,
	/// The deadline had passed under the admission lock.
	Expired,
}

/// Result after serializing a cancellation with the operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use]
pub enum OperationCancellation {
	/// The caller prevented any further attempts.
	Cancelled,
	/// The deadline occurred first.
	Expired,
	/// The operation had already finished.
	Terminal,
	/// No retained instance matches this address.
	Missing,
}

impl Paranoid {
	/// Join a standalone operation kind. Operations use the same admission,
	/// maintenance and expiry protocol as [workflows](Self::open_machine).
	/// If Paranoid retires a registration after the process lease expires,
	/// reopen the operation. Earlier handles remain invalid.
	pub async fn open_operation<O: Operation, C>(
		&self,
		config: PgOperationConfig<O, C>,
	) -> Result<PgOperation<O, C>, ParanoidError> {
		let maximum = config.encryption.max_operation_checkpoint_bytes();
		if config.max_checkpoint_bytes > maximum {
			return Err(ParanoidError::invalid_input(
				"max_checkpoint_bytes",
				format!(
					"operation checkpoint limit exceeds the storage maximum of {maximum} bytes"
				),
			));
		}
		let limits = OperationLimits {
			capacity: config.capacity,
			max_checkpoint_bytes: config.max_checkpoint_bytes,
		};
		let machine = self
			.open_machine_definition(
				config.kind,
				Definition {
					machine: Program(config.operation),
					previous_behaviors: config
						.previous_behaviors
						.into_iter()
						.map(Program)
						.collect(),
					state: config.state,
					signal: MachinePayload::absent(),
					effect: MachinePayload::absent(),
				},
				MachineLimits::Operation(limits),
				config.terminal_retention,
				config.encryption,
			)
			.await?;
		Ok(PgOperation { machine })
	}
}

impl<O: Operation, C: Error + Send + Sync + 'static> PgOperation<O, C> {
	/// Accept an authorized command. A submission receipt may commit this
	/// acceptance and its exact instance in the same transaction. It cannot
	/// predict the eventual result.
	pub async fn start(
		&self,
		database: impl Database<Write>,
		id: SortableId,
		input: O::Input,
		deadline_unix_micros: i64,
	) -> Result<OperationStart, ParanoidError> {
		let machine = &self.machine;
		let _work = machine.ctx.lifecycle.enter_database_work(&database)?;
		let label = c::MACHINE_START_LABEL;
		machine
			.ctx
			.write_with_savepoint(database, label, async |tx| {
				let active = machine.admit_for(tx,Admission::ReserveCapacity).await?;
				let limits = active.operation().ok_or_else(invalid_row)?;
				let kind = machine.kind.as_bytes();
				let query = audited_sql!(
					"SELECT COALESCE(retained_operations,0), EXISTS (SELECT 1 FROM {machines} WHERE kind OPERATOR(pg_catalog.=) $1 \
					 AND id OPERATOR(pg_catalog.=) $2), {clock} FROM {kinds} WHERE kind OPERATOR(pg_catalog.=) $1",
					machines = &machine.storage.machines,
					kinds = &machine.storage.kinds,
					clock = &crate::db::audited_sql::PgClockMicrosSql,
				);
				let (retained, exists, now_micros) = tx
					.fetch_one_as::<(i64,bool, i64)>(
						label,
						owned_portable_query(query)
							.bind_validated(kind)
							.bind_validated(id.as_bytes().as_slice()),
					)
					.await?;
				if exists {
					return Ok(OperationStart::AlreadyExists);
				}
				if now_micros >= deadline_unix_micros {
					return Ok(OperationStart::Expired);
				}
				if retained >= i64::from(limits.capacity.get()) {
					return Ok(OperationStart::Full);
				}
				let state = OperationState::Pending {
					input,
					deadline_unix_micros,
				};
				let MachineStart::Started(instance) =
					machine.insert(tx, &active, id, &state, None).await?
				else {
					return Err(invalid_row());
				};
				let update = audited_sql!(
					"UPDATE {kinds} SET retained_operations=$2 WHERE kind OPERATOR(pg_catalog.=) $1",
					kinds = &machine.storage.kinds,
				);
				let changed = tx
					.exec(
						label,
						owned_portable_query(update)
							.bind_validated(kind)
							.bind_validated(retained + 1),
					)
					.await?;
				if changed.rows_affected() != 1 {
					return Err(invalid_row());
				}
				Ok(OperationStart::Accepted(instance))
			})
			.await
	}

	/// Read only an authorized instance. Project any private fields before
	/// returning the status to an application client. Register the operation
	/// with [`PgCoherence::operations`] to track this read.
	pub async fn status(
		&self,
		database: impl Database<Read>,
		instance: &MachineInstance,
	) -> Result<Option<MachineSnapshot<OperationStatus<O>>>, ParanoidError> {
		self.machine
			.instance_reader(instance)?
			.snapshot(database)
			.await
	}

	/// Authorize cancellation under the execution lock. Return an error to
	/// refuse access. The callback may take read locks in the same transaction.
	/// A late request cannot undo a committed decision or supersede expiry.
	pub async fn cancel<E>(
		&self,
		database: impl Database<Write>,
		instance: &MachineInstance,
		authorize_fn: impl AsyncFnOnce(
			LockingReadTx<'_, '_>,
			&MachineSnapshot<OperationStatus<O>>,
		) -> Result<(), TaskError<E>>,
	) -> Result<OperationCancellation, TaskError<E>> {
		let machine = &self.machine;
		machine
			.instance_reader(instance)
			.map_err(ParanoidError::from)?;
		let _work = machine.ctx.lifecycle.enter_database_work(&database)?;
		let label = c::MACHINE_RUN_LABEL;
		let owns_transaction = database.standalone_pool().is_some();
		machine
			.ctx
			.write_with_savepoint(database, label, async |tx| {
				let active = machine.admit(tx).await?;
				let sql = audited_sql!(
					"SELECT revision,behavior,state_version,checkpoint,wait_generation,max_checkpoint_bytes FROM {machines} \
				 WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 \
				 AND generation OPERATOR(pg_catalog.=) $3 FOR UPDATE",
					machines = &machine.storage.machines,
				);
				let row = tx
					.fetch_optional_as::<(Bytea, i64, i32, Bytea, Option<Bytea>, Option<i64>)>(
						label,
						owned_portable_query(sql)
							.bind_validated(machine.kind.as_bytes())
							.bind_validated(instance.id.as_bytes().as_slice())
							.bind_validated(instance.generation.as_bytes().as_slice()),
					)
					.await?;
				let Some((revision, behavior, version, Bytea(bytes), registration, max_checkpoint_bytes)) = row
				else {
					return Ok(OperationCancellation::Missing);
				};
				let snapshot =
					machine.decode_snapshot(instance.id, MachineRevision::from_stored(revision)?, behavior, version, &bytes)?;
				let locked = Locked {
					id: instance.id,
					generation: instance.generation,
					snapshot,
					outstanding_attempt_id: None,
					max_checkpoint_bytes: checkpoint_limit(max_checkpoint_bytes)?,
					wait_generation: registration.map(|Bytea(raw)| stored_id(&raw)).transpose()?,
				};
				let now_micros = waitable::clock_micros(tx).await?;
				if owns_transaction {
					machine.ctx.lifecycle.admit_callback(tx);
				}
				authorize_fn(LockingReadTx(tx), &locked.snapshot).await?;
				let OperationState::Pending {
					deadline_unix_micros,
					..
				} = &locked.snapshot.state
				else {
					return Ok(OperationCancellation::Terminal);
				};
				let (event, decision) =
					if now_micros.max(waitable::clock_micros(tx).await?) >= *deadline_unix_micros {
						(Event::Deadline, OperationCancellation::Expired)
					} else {
						(
							Event::Atomic(Completion::Cancel),
							OperationCancellation::Cancelled,
						)
					};
				machine
					.transition(tx, &active, &locked, event)
					.await
					.map_err(|err| match err {
						TaskError::Paranoid(error) => TaskError::Paranoid(error),
						TaskError::ClaimLost => TaskError::ClaimLost,
						TaskError::Task { rollback_error, .. } => invalid_transition(rollback_error),
					})?;
				Ok(decision)
			})
			.await
	}

	/// Run one step and advance the pass cursor even on an application error.
	pub async fn run_next_after(
		&self,
		poll: &mut MachinePoll,
	) -> Result<MachineRun, TaskError<O::Error>> {
		self.machine
			.run_next_after(poll, self, self)
			.await
			.map_err(unwrap_error)
	}

	/// Run a managed worker. The external claim duration has no effect here.
	pub fn start_worker(
		&self,
		config: MachineWorkerConfig,
	) -> Result<MachineWorkerHandle, ParanoidError> {
		self.machine
			.start_worker(config, self.clone(), self.clone())
	}

	/// Reencode or reencrypt a bounded page, including pending operations.
	pub async fn maintain_payloads(
		&self,
		limit: NonZeroU32,
		after: Option<&MachineMaintenanceCursor>,
	) -> Result<MachineMaintenanceBatch, ParanoidError> {
		self.machine.maintain_payloads(limit, after).await
	}
}
