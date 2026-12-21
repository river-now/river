use super::worker::{Locked, SelectedStep};
use super::*;
use crate::attempt;
use crate::coherence::{Registration, RegistrationCheck, RetryBoundary};
use crate::db::Tx;
use crate::db::audited_sql::PgClockMicrosSql;
use crate::{Attempt, AttemptDecision, AttemptOutcome, TaskError, WakeHints};
use primitives_rs::state_machine::{AttemptWindow, Event};

/// The attempt and its workflow share a single rollback scope. A block or
/// refusal also discards child starts, reservations and result consumption.
pub struct WaitableStep<'step, 'tx> {
	attempt: Attempt<'step, 'tx>,
	owner: WaitableOwner,
}

#[derive(Clone)]
struct WaitableOwner {
	ctx: Arc<RuntimeContext>,
	instance: MachineInstance,
	revision: MachineRevision,
	behavior: BehaviorVersion,
}

impl<'step, 'tx> WaitableStep<'step, 'tx> {
	/// Exact address of the checkpoint requesting this attempt.
	pub fn instance(&self) -> &MachineInstance {
		&self.owner.instance
	}

	/// The definition that accepted this exact instance.
	pub fn behavior_version(&self) -> BehaviorVersion {
		self.owner.behavior
	}

	/// Borrow the same attempt that a transaction or a standalone operation uses.
	pub fn attempt(&mut self) -> &mut Attempt<'step, 'tx> {
		&mut self.attempt
	}

	/// Like [`Attempt::or_else`], with the same checkpoint's child operations
	/// available inside each alternative. Before trying the next branch,
	/// discard all child starts and restore any acknowledged results.
	pub async fn or_else<T, R, E>(
		&mut self,
		first_fn: impl AsyncFnOnce(WaitableStep<'_, '_>) -> Result<AttemptDecision<T, R>, TaskError<E>>,
		second_fn: impl AsyncFnOnce(WaitableStep<'_, '_>) -> Result<AttemptDecision<T, R>, TaskError<E>>,
	) -> Result<AttemptDecision<T, R>, TaskError<E>> {
		let owner = &self.owner;
		self.attempt
			.or_else(
				async |attempt| {
					first_fn(WaitableStep {
						attempt,
						owner: owner.clone(),
					})
					.await
				},
				async |attempt| {
					second_fn(WaitableStep {
						attempt,
						owner: owner.clone(),
					})
					.await
				},
			)
			.await
	}

	/// Access this checkpoint's child operations and ordinary transaction.
	/// Addresses from [`AtomicStep::spawn`] and [`AtomicStep::spawn_for_result`]
	/// are provisional until this branch, attempt and transaction commit.
	/// Untracked work requires a timed recheck if the attempt later blocks.
	pub fn atomic(&mut self) -> AtomicStep<'_, 'tx> {
		self.attempt.require_recheck();
		AtomicStep {
			tx: self.attempt.tx,
			ctx: &self.owner.ctx,
			behavior: self.owner.behavior,
			revision: self.owner.revision,
			instance: &self.owner.instance,
		}
	}
}

enum RegistrationDecision {
	Scheduled,
	Attempt(Option<RetryBoundary>),
}

struct RetrySchedule {
	/// The next worker can validate the registration at this time.
	due_at_micros: i64,
	/// At or after this time the worker must retry even if no input changed.
	recheck_at_micros: i64,
}

struct AttemptSchedule {
	deadline_micros: i64,
	grant_expiry_micros: Option<i64>,
	boundary: Option<RetryBoundary>,
}

impl AttemptSchedule {
	fn recheck_at_micros(
		&self,
		now_micros: i64,
		portable: bool,
		observed_expiry_micros: Option<i64>,
	) -> i64 {
		let interval_micros = if portable {
			FULL_RETRY_MICROS
		} else {
			TIMED_RETRY_MICROS
		};
		// Explicit deadlines were live at attempt start. Records use the
		// clock of their own read, which may have stepped back since then.
		// Either deadline can already be due by the time the worker blocks.
		self.deadline_micros
			.min(now_micros.saturating_add(interval_micros))
			.min(self.grant_expiry_micros.unwrap_or(i64::MAX))
			.min(observed_expiry_micros.unwrap_or(i64::MAX))
	}
}

enum Refusal<O> {
	Rejected(O),
	Denied(O),
	Deferred,
	Expired,
}

pub(super) async fn clock_micros(tx: &mut Tx<'_, Write>) -> Result<i64, ParanoidError> {
	let sql = audited_sql!("SELECT {clock}", clock = &PgClockMicrosSql);
	let (now_micros,) = tx
		.fetch_one_as::<(i64,)>(c::MACHINE_RUN_LABEL, owned_portable_query(sql))
		.await?;
	Ok(now_micros)
}

// These bounds limit work between ordinary due scans, even after the source
// loses its history. Every full attempt rechecks authorization and all inputs.
const TIMED_RETRY_MICROS: i64 = 1_000_000;
const FULL_RETRY_MICROS: i64 = 5_000_000;

impl<M: Machine<State: PartialEq>, C: Error + Send + Sync + 'static> PgMachine<M, C> {
	pub(super) async fn run_waitable(
		&self,
		tx: &mut Tx<'_, Write>,
		selected: SelectedStep<'_, M::State>,
		intent: M::Waitable,
		window: AttemptWindow,
		policy: &impl MachinePolicy<M>,
		actions: &impl MachineActions<M>,
	) -> Result<MachineRun, TaskError<M::Error>> {
		let SelectedStep {
			active,
			locked,
			control,
			cutoff_micros,
			..
		} = selected;
		let deadline_micros = window.deadline_unix_micros();
		let now_micros = clock_micros(tx).await?.max(cutoff_micros);
		if let Some(event) = self
			.wake_if_eligible(tx, locked, window.preemption(), now_micros)
			.await?
		{
			control.phase(MachinePhase::Checkpoint);
			self.transition(tx, active, locked, event).await?;
			return Ok(MachineRun::Advanced(locked.id));
		}
		let source = PgCoherence::active(&self.ctx);
		let boundary =
			if let (Some(generation), Some(source)) = (locked.wait_generation, source.as_ref()) {
				match self
					.check_registration(tx, locked, generation, source, now_micros)
					.await?
				{
					RegistrationDecision::Scheduled => {
						control.phase(MachinePhase::Checkpoint);
						return Ok(MachineRun::Blocked(locked.id));
					}
					RegistrationDecision::Attempt(boundary) => boundary,
				}
			} else {
				None
			};
		let schedule = AttemptSchedule {
			deadline_micros,
			boundary,
			grant_expiry_micros: None,
		};
		// Keep current permission locks through the checkpoint write even
		// when a blocked or rejected action rolls back its own work.
		control.phase(MachinePhase::Permission);
		let permission = self
			.authorize(tx, locked, policy, AuthorizedAction::Waitable(&intent))
			.await?;
		let grant_expiry_micros = permission.expiry_micros();
		let outcome = attempt::run(tx, source.as_ref(), async |attempt| {
			let attempt_start_micros = clock_micros(attempt.tx).await?;
			if attempt_start_micros >= deadline_micros {
				return Ok(AttemptDecision::Rejected(Refusal::Expired));
			}
			match permission {
				Authorization::Current | Authorization::Durable(_) => {}
				Authorization::Denied(outcome) => {
					return Ok(AttemptDecision::Rejected(Refusal::Denied(outcome)));
				}
				Authorization::Deferred => {
					return Ok(AttemptDecision::Rejected(Refusal::Deferred));
				}
			};
			if grant_expiry_micros.is_some_and(|limit_micros| attempt_start_micros >= limit_micros)
			{
				return Ok(AttemptDecision::Rejected(Refusal::Deferred));
			}
			let mut step = WaitableStep {
				attempt: attempt.for_waitable(attempt_start_micros),
				owner: WaitableOwner {
					ctx: self.ctx.clone(),
					instance: self.address(locked),
					behavior: locked.snapshot.behavior_version,
					revision: locked.snapshot.revision,
				},
			};
			control.admit(MachinePhase::Atomic)?;
			self.ctx.lifecycle.admit_callback(step.attempt.tx);
			let result = actions.waitable(&mut step, intent).await?;
			let decided_at_micros = clock_micros(step.attempt.tx).await?;
			if decided_at_micros >= deadline_micros {
				return Ok(AttemptDecision::Rejected(Refusal::Expired));
			}
			if grant_expiry_micros.is_some_and(|limit_micros| decided_at_micros >= limit_micros) {
				return Ok(AttemptDecision::Rejected(Refusal::Deferred));
			}
			Ok(match result {
				AttemptDecision::Succeeded(value) => AttemptDecision::Succeeded(value),
				AttemptDecision::Rejected(reason) => {
					AttemptDecision::Rejected(Refusal::Rejected(reason))
				}
				AttemptDecision::Blocked => AttemptDecision::Blocked,
			})
		})
		.await?;
		control.phase(MachinePhase::Checkpoint);
		let event = match outcome {
			AttemptOutcome::Rejected(Refusal::Expired) => Event::Deadline,
			AttemptOutcome::Succeeded(value) => Event::Atomic(value),
			AttemptOutcome::Rejected(Refusal::Rejected(reason)) => Event::Rejected(reason),
			AttemptOutcome::Rejected(Refusal::Denied(reason)) => Event::Denied(reason),
			AttemptOutcome::Rejected(Refusal::Deferred) => {
				self.block(tx, locked, schedule, None).await?;
				return Ok(MachineRun::Deferred(locked.id));
			}
			AttemptOutcome::Blocked { hints } => {
				let schedule = AttemptSchedule {
					grant_expiry_micros,
					..schedule
				};
				self.block(tx, locked, schedule, hints.as_ref()).await?;
				return Ok(MachineRun::Blocked(locked.id));
			}
		};
		let requires_active_attempt = !matches!(event, Event::Deadline);
		self.transition(tx, active, locked, event).await?;
		if requires_active_attempt {
			// Terminal delivery can wait on the parent's row. If the window
			// closes during that wait, roll back even the provisional effects
			// and let a fresh transaction resolve the deadline or permission.
			tx.finalize_writes().await?;
			let now_micros = clock_micros(tx).await?;
			if now_micros >= deadline_micros
				|| grant_expiry_micros.is_some_and(|limit_micros| now_micros >= limit_micros)
			{
				return Err(TaskError::ClaimLost);
			}
		}
		Ok(MachineRun::Advanced(locked.id))
	}

	async fn block(
		&self,
		tx: &mut Tx<'_, Write>,
		locked: &Locked<M::State>,
		schedule: AttemptSchedule,
		hints: Option<&WakeHints>,
	) -> Result<(), ParanoidError> {
		let mut registration = hints.and_then(Registration::from_hints);
		if let Some(next) = &mut registration
			&& let Some(boundary) = &schedule.boundary
		{
			next.discard_stale_checkpoint(boundary);
		}
		let generation = new_id()?;
		self.replace_wakeups(tx, locked, generation, registration.as_ref())
			.await?;
		let now_micros = clock_micros(tx).await?;
		let portable = registration.as_ref().is_some_and(Registration::is_portable);
		let mut recheck_at_micros = schedule.recheck_at_micros(
			now_micros,
			portable,
			hints.and_then(WakeHints::expires_at_source_micros),
		);
		// A writer can commit before the wakeup index is visible. A known
		// change requires a fresh attempt even if no checkpoint survived.
		if hints.is_some_and(WakeHints::has_observed_change) {
			recheck_at_micros = recheck_at_micros.min(now_micros);
		}
		let due_at_micros = if portable {
			now_micros.min(recheck_at_micros)
		} else {
			recheck_at_micros
		};
		self.save_registration(
			tx,
			locked,
			generation,
			registration,
			RetrySchedule {
				due_at_micros,
				recheck_at_micros,
			},
		)
		.await
	}

	/// A checkpoint can suppress one attempt only after a later transaction
	/// validates its complete read set. It cannot extend the full retry time.
	async fn check_registration(
		&self,
		tx: &mut Tx<'_, Write>,
		locked: &Locked<M::State>,
		generation: SortableId,
		source: &PgCoherence,
		now_micros: i64,
	) -> Result<RegistrationDecision, ParanoidError> {
		let sql = audited_sql!(
			"SELECT wait_registration,wait_recheck FROM {machines} WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 \
			 AND wait_generation OPERATOR(pg_catalog.=) $3",
			machines = &self.storage.machines,
		);
		let (bytes, recheck_at_micros) = tx
			.fetch_one_as::<(Option<Bytea>, i64)>(
				c::MACHINE_RUN_LABEL,
				owned_portable_query(sql)
					.bind_validated(self.kind.as_bytes())
					.bind_validated(locked.id.as_bytes().as_slice())
					.bind_validated(generation.as_bytes().as_slice()),
			)
			.await?;
		let Some(registration) = bytes.and_then(|Bytea(raw)| Registration::decode(&raw)) else {
			return Ok(RegistrationDecision::Attempt(None));
		};
		self.subscribe_wakeups(tx, source);
		if now_micros >= recheck_at_micros || !registration.is_portable() {
			return Ok(RegistrationDecision::Attempt(None));
		}
		match registration.validate(source, tx).await? {
			RegistrationCheck::Unchanged(next) => {
				let now_micros = clock_micros(tx).await?;
				let due_at_micros = recheck_at_micros
					.min(now_micros.saturating_add(TIMED_RETRY_MICROS))
					.min(next.expires_at_micros().unwrap_or(i64::MAX));
				if due_at_micros <= now_micros {
					return Ok(RegistrationDecision::Attempt(None));
				}
				self.save_registration(
					tx,
					locked,
					generation,
					Some(next),
					RetrySchedule {
						due_at_micros,
						recheck_at_micros,
					},
				)
				.await?;
				Ok(RegistrationDecision::Scheduled)
			}
			RegistrationCheck::Changed(boundary) => {
				Ok(RegistrationDecision::Attempt(Some(boundary)))
			}
			RegistrationCheck::Unavailable => {
				// Lost evidence requires a real attempt. A failed validation
				// instead propagates its error and preserves the registration.
				let due_at_micros = clock_micros(tx)
					.await?
					.saturating_add(TIMED_RETRY_MICROS)
					.min(recheck_at_micros);
				self.clear_wakeups(tx, locked).await?;
				self.save_registration(
					tx,
					locked,
					new_id()?,
					None,
					RetrySchedule {
						due_at_micros,
						recheck_at_micros: due_at_micros,
					},
				)
				.await?;
				Ok(RegistrationDecision::Scheduled)
			}
		}
	}

	async fn save_registration(
		&self,
		tx: &mut Tx<'_, Write>,
		locked: &Locked<M::State>,
		generation: SortableId,
		registration: Option<Registration>,
		schedule: RetrySchedule,
	) -> Result<(), ParanoidError> {
		let bytes = registration.as_ref().map(Registration::encode);
		let sql = audited_sql!(
			"UPDATE {machines} SET ready=FALSE,due_at=$6,wait_generation=$7,wait_registration=$8,wait_recheck=$9 \
			 WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 AND generation OPERATOR(pg_catalog.=) $3 \
			 AND revision OPERATOR(pg_catalog.=) $4 AND ((wait_generation IS NULL AND $5::pg_catalog.bytea IS NULL) \
			 OR wait_generation OPERATOR(pg_catalog.=) $5)",
			machines = &self.storage.machines,
		);
		let result = tx
			.exec(
				c::MACHINE_RUN_LABEL,
				owned_portable_query(sql)
					.bind_validated(self.kind.as_bytes())
					.bind_validated(locked.id.as_bytes().as_slice())
					.bind_validated(locked.generation.as_bytes().as_slice())
					.bind_validated(locked.snapshot.revision.0.as_bytes().as_slice())
					.bind_validated(
						locked
							.wait_generation
							.as_ref()
							.map(|id| id.as_bytes().as_slice()),
					)
					.bind_validated(schedule.due_at_micros)
					.bind_validated(generation.as_bytes().as_slice())
					.bind_validated(bytes.as_deref())
					.bind_validated(schedule.recheck_at_micros),
			)
			.await?;
		if result.rows_affected() != 1 {
			return Err(invalid_row());
		}
		Ok(())
	}
}
