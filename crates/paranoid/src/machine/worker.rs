use super::children::Link;
use super::codec::{Binding, Payload};
use super::effects::{Dispatch, GateCompletion};
use super::managed::{MachinePhase, StepControl};
use super::*;
use crate::TaskError;
use crate::db::Tx;
use crate::db::audited_sql::{PgClockMicrosSql, PgStatementMicrosSql};
use crate::fleet::ClaimDuration;
use primitives_rs::state_machine::{AttemptId, AttemptWindow, Event, Step, Terminal, Wait};

/// Result of one worker iteration.
#[must_use]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MachineRun {
	/// No eligible unlocked instance remains in this pass.
	Idle,
	/// One checkpoint was committed.
	Advanced(SortableId),
	/// Committed a blocked wait and retained its checkpoint.
	Blocked(SortableId),
	/// Current policy withheld this invocation. No provider call began.
	/// Previously uncertain invocations still require resolution.
	Deferred(SortableId),
	/// The provider may have acted. A later worker will reconcile the
	/// operation or retry an explicitly idempotent request.
	OutcomeUnknown(SortableId),
}

/// Continue a worker pass after a failed transition without discarding its
/// input. A subsequent idle result resets the cursor for another pass.
#[derive(Default)]
pub struct MachinePoll {
	last: Option<Candidate>,
	wake: WakeProgress,
	gate_report_panicked: bool,
}

#[derive(Default)]
enum WakeProgress {
	#[default]
	Idle,
	Advanced,
	Failed(crate::ParanoidErrorKind),
}

struct Candidate {
	instance: MachineInstance,
	cutoff_micros: i64,
	due_at_micros: i64,
}

impl MachinePoll {
	/// Most recently selected instance, even when decoding or execution failed.
	pub fn selected(&self) -> Option<SortableId> {
		self.selected_instance().map(|instance| instance.id)
	}

	/// Exact address of the last selected instance. Diagnostic only.
	pub fn selected_instance(&self) -> Option<&MachineInstance> {
		self.last.as_ref().map(|last| &last.instance)
	}

	/// Failed wakeup acceleration is independent of the due scan.
	pub fn wake_failure(&self) -> Option<crate::ParanoidErrorKind> {
		match self.wake {
			WakeProgress::Failed(error) => Some(error),
			_ => None,
		}
	}

	pub(super) fn advanced_waiters(&self) -> bool {
		matches!(self.wake, WakeProgress::Advanced)
	}

	pub(super) fn record_wake(
		&mut self,
		control: &StepControl,
		result: Result<bool, ParanoidError>,
	) {
		self.wake = match result {
			Ok(true) => WakeProgress::Advanced,
			Ok(false) => WakeProgress::Idle,
			Err(error) => {
				control.wake_failed(error.kind());
				WakeProgress::Failed(error.kind())
			}
		};
	}

	/// Whether the gate observer panicked during the last step. The step
	/// still returns its own outcome, including any ambiguous commit.
	pub fn gate_report_panicked(&self) -> bool {
		self.gate_report_panicked
	}

	pub(super) fn report_gate(
		&mut self,
		control: &StepControl,
		report_fn: Arc<dyn Fn(GatedEffect) + Send + Sync>,
		report: GatedEffect,
	) {
		self.gate_report_panicked =
			std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || report_fn(report)))
				.is_err();
		if self.gate_report_panicked {
			control.gate_report_failed();
		}
	}
}

enum Schedule {
	Ready,
	Waiting(Wait),
	Attempt(AttemptWindow),
	Done(Terminal),
}

impl Schedule {
	fn for_step<A, E, W>(step: Step<A, E, W>) -> Self {
		match step {
			Step::Atomic(_) | Step::External { .. } => Self::Ready,
			Step::Wait(wait) => Self::Waiting(wait),
			Step::Waitable { window, .. } => Self::Attempt(window),
			Step::Terminal(terminal) => Self::Done(terminal),
		}
	}

	fn ready(&self) -> bool {
		matches!(self, Self::Ready | Self::Attempt(_))
	}

	fn deadline_micros(&self) -> Option<i64> {
		match self {
			Self::Attempt(window) => Some(window.deadline_unix_micros()),
			Self::Waiting(
				Wait::Deadline { unix_micros } | Wait::InboxOrDeadline { unix_micros },
			) => Some(*unix_micros),
			_ => None,
		}
	}

	fn accepts_inbox(&self) -> bool {
		matches!(
			self,
			Self::Waiting(Wait::Inbox | Wait::InboxOrDeadline { .. })
				| Self::Attempt(AttemptWindow::InboxUntil { .. })
		)
	}
}

pub(super) struct Locked<S> {
	pub id: SortableId,
	pub generation: SortableId,
	pub snapshot: MachineSnapshot<S>,
	pub max_checkpoint_bytes: Option<NonZeroU32>,
	pub wait_generation: Option<SortableId>,
	pub outstanding_attempt_id: Option<AttemptId>,
}

/// All capabilities for the selected step are valid only within the
/// transaction holding this checkpoint.
pub(super) struct SelectedStep<'a, S> {
	pub active: &'a MachineContract,
	pub locked: &'a Locked<S>,
	pub control: &'a StepControl,
	pub cutoff_micros: i64,
	pub duration: ClaimDuration,
}

pub(super) enum Execution<E> {
	Complete(MachineRun),
	Dispatch(Dispatch<E>),
}

impl<M: Machine<State: PartialEq>, C: Error + Send + Sync + 'static> PgMachine<M, C> {
	pub(super) async fn insert(
		&self,
		tx: &mut Tx<'_, Write>,
		active: &MachineContract,
		id: SortableId,
		state: &M::State,
		link: Option<Link<'_>>,
	) -> Result<MachineStart, ParanoidError> {
		let behavior = behavior_version(i64::from(active.behavior))?;
		let revision = MachineRevision(new_id()?);
		let binding = Binding {
			id,
			behavior,
			payload: Payload::Checkpoint(revision),
		};
		let (inbox_capacity, receipt_capacity, receipt_micros, max_checkpoint_bytes) =
			match active.limits {
				MachineLimits::Workflow {
					inbox_capacity,
					receipt_capacity,
					receipt_micros,
				} => (
					inbox_capacity.get(),
					receipt_capacity.get(),
					receipt_micros,
					None,
				),
				MachineLimits::Operation(limits) => (0, 0, 0, Some(limits.max_checkpoint_bytes)),
			};
		let (bytes, stored) = self.encode(
			&self.config.state,
			binding,
			active,
			state,
			max_checkpoint_bytes,
		)?;
		let schedule = Schedule::for_step(self.behavior(behavior)?.step(&stored));
		let sql = audited_sql!(
			"INSERT INTO {machines} (kind,id,generation,revision,behavior,checkpoint,state_version,ready,deadline,due_at,accepts_inbox,retention_due_at,terminal_writer,\
			 capacity,receipt_capacity,terminal_micros,receipt_micros,parent_kind,parent_id,parent_generation,retain_result,max_checkpoint_bytes) \
			 VALUES ($1,$2,$3,$3,$4,$5,$6,$7,$8,CASE WHEN $7 THEN {clock} ELSE $8 END,$9,\
			 CASE WHEN $10 THEN {clock} END,CASE WHEN $10 THEN pg_catalog.pg_current_xact_id() END,\
			 $11,$12,$13,$14,$15,$16,$17,$18,$19) ON CONFLICT DO NOTHING",
			machines = &self.storage.machines,
			clock = &PgClockMicrosSql,
		);
		let parent = link.as_ref().map(|link| &link.parent);
		let result = tx
			.exec(
				c::MACHINE_START_LABEL,
				owned_portable_query(sql)
					.bind_validated(self.kind.as_bytes())
					.bind_validated(id.as_bytes().as_slice())
					.bind_validated(revision.0.as_bytes().as_slice())
					.bind_validated(i64::from(active.behavior))
					.bind_validated(bytes.as_slice())
					.bind_validated(active.state)
					.bind_validated(schedule.ready())
					.bind_validated(schedule.deadline_micros())
					.bind_validated(schedule.accepts_inbox())
					.bind_validated(matches!(schedule, Schedule::Done(_)))
					.bind_validated(i64::from(inbox_capacity))
					.bind_validated(i64::from(receipt_capacity))
					.bind_validated(active.terminal_micros)
					.bind_validated(receipt_micros)
					.bind_validated(parent.map(|parent| parent.kind))
					.bind_validated(parent.map(|parent| parent.id.as_bytes().as_slice()))
					.bind_validated(parent.map(|parent| parent.generation.as_bytes().as_slice()))
					.bind_validated(link.as_ref().is_some_and(|link| link.retain_result))
					.bind_validated(max_checkpoint_bytes.map(|limit| i64::from(limit.get()))),
			)
			.await?;
		if result.rows_affected() == 0 {
			return Ok(MachineStart::AlreadyExists);
		}
		if let Schedule::Done(terminal) = schedule
			&& parent.is_some()
		{
			self.notify_parent(tx, id, terminal).await?;
		}
		self.track(tx);
		Ok(MachineStart::Started(MachineInstance {
			installation: self.ctx.installation_id,
			kind: self.kind.clone(),
			id,
			generation: revision.0,
		}))
	}

	pub(super) async fn transition(
		&self,
		tx: &mut Tx<'_, Write>,
		active: &MachineContract,
		locked: &Locked<M::State>,
		event: Event<M::Signal, M::Outcome>,
	) -> Result<MachineSnapshot<M::State>, TaskError<M::Error>> {
		let behavior = locked.snapshot.behavior_version;
		let definition = self.behavior(behavior)?;
		let next = definition
			.transition(&locked.snapshot.state, event)
			.map_err(TaskError::callback)?;
		let revision = MachineRevision(new_id()?);
		let binding = Binding {
			id: locked.id,
			behavior,
			payload: Payload::Checkpoint(revision),
		};
		let (bytes, stored) = self.encode(
			&self.config.state,
			binding,
			active,
			&next,
			locked.max_checkpoint_bytes,
		)?;
		let schedule = Schedule::for_step(definition.step(&stored));
		if locked.wait_generation.is_some() {
			self.clear_wakeups(tx, locked).await?;
		}
		let sql = audited_sql!(
			"WITH head AS MATERIALIZED (SELECT arrived_at FROM {inbox} WHERE $6 AND kind OPERATOR(pg_catalog.=) $1 \
			 AND id OPERATOR(pg_catalog.=) $2 AND consumed_until IS NULL ORDER BY seq LIMIT 1) \
			 UPDATE {machines} SET revision=$3,checkpoint=$4,state_version=$5,accepts_inbox=$6,attempt_id=NULL,deadline=$8, \
			 wait_generation=NULL,wait_registration=NULL,wait_recheck=NULL, \
			 ready=$7 OR EXISTS (SELECT 1 FROM head WHERE $8::pg_catalog.int8 IS NULL OR arrived_at OPERATOR(pg_catalog.<) $8), \
			 due_at=CASE WHEN $7 THEN {clock} ELSE LEAST($8,(SELECT arrived_at FROM head)) END, \
			 retention_due_at=CASE WHEN $9 THEN {clock} END, \
			 terminal_writer=CASE WHEN $9 THEN pg_catalog.pg_current_xact_id() END \
			 WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 AND revision OPERATOR(pg_catalog.=) $10",
			machines = &self.storage.machines,
			inbox = &self.storage.inbox,
			clock = &PgClockMicrosSql,
		);
		let result = tx
			.exec(
				c::MACHINE_RUN_LABEL,
				owned_portable_query(sql)
					.bind_validated(self.kind.as_bytes())
					.bind_validated(locked.id.as_bytes().as_slice())
					.bind_validated(revision.0.as_bytes().as_slice())
					.bind_validated(bytes.as_slice())
					.bind_validated(active.state)
					.bind_validated(schedule.accepts_inbox())
					.bind_validated(schedule.ready())
					.bind_validated(schedule.deadline_micros())
					.bind_validated(matches!(schedule, Schedule::Done(_)))
					.bind_validated(locked.snapshot.revision.0.as_bytes().as_slice()),
			)
			.await?;
		if result.rows_affected() != 1 {
			return Err(invalid_row().into());
		}
		if let Schedule::Done(terminal) = schedule {
			let sql = audited_sql!(
				"UPDATE {inbox} AS i SET consumed_until=LEAST(i.consumed_until,m.retention_due_at OPERATOR(pg_catalog.+) m.terminal_micros) FROM {machines} AS m \
			 WHERE i.kind OPERATOR(pg_catalog.=) $1 AND i.id OPERATOR(pg_catalog.=) $2 AND m.kind OPERATOR(pg_catalog.=) i.kind AND m.id OPERATOR(pg_catalog.=) i.id",
				inbox = &self.storage.inbox,
				machines = &self.storage.machines
			);
			tx.exec(
				c::MACHINE_RUN_LABEL,
				owned_portable_query(sql)
					.bind_validated(self.kind.as_bytes())
					.bind_validated(locked.id.as_bytes().as_slice()),
			)
			.await?;
			self.notify_parent(tx, locked.id, terminal).await?;
		}
		self.track(tx);
		Ok(MachineSnapshot {
			state: stored,
			behavior_version: behavior,
			revision,
		})
	}
}

impl<M: Machine<State: PartialEq, Effect: PartialEq>, C: Error + Send + Sync + 'static>
	PgMachine<M, C>
{
	/// Lock and execute one due step. Authorize every attempt, including after
	/// a restart. The atomic callback runs in the
	/// transaction that commits its outcome. The external callback only runs
	/// after its complete request and attempt have committed and all database
	/// connections have been returned. A background heartbeat renews its lease.
	///
	/// Handle failures in the typed state when the machine must move on.
	/// A rejected transition rolls back all database work. An external effect
	/// may have happened even if this method is dropped or returns an error.
	/// Durable recovery applies the declared policy to that same operation.
	/// A waitable step checks its deadline and grant on the database clock
	/// after preparing the checkpoint. If either expired during that work,
	/// the step rolls back with [`TaskError::ClaimLost`]. A fresh poll checks
	/// the deadline and permission again. Commit acknowledgement can arrive later.
	/// A failing first instance stays eligible. Use [`Self::run_next_after`]
	/// for a worker loop that must continue past a rejected transition or
	/// inspect wakeup and gate reporting failures. The temporary cursor in
	/// this method discards both diagnostics.
	pub async fn run_next(
		&self,
		policy: &impl MachinePolicy<M>,
		actions: &impl MachineActions<M>,
	) -> Result<MachineRun, TaskError<M::Error>> {
		self.run_next_after(&mut MachinePoll::default(), policy, actions)
			.await
	}

	/// Like [`Self::run_next`], advancing `poll` before decoding the selected
	/// checkpoint. Continue with the same cursor after an error. Start a
	/// fresh pass after [`MachineRun::Idle`] to revisit failed and locked rows.
	/// The first selection sets a time cutoff. Each call takes a fresh
	/// snapshot, so later inserts with deadlines at or before the cutoff may
	/// still appear. Ready work stamped ahead of the current database clock
	/// follows normally due work without waiting for the clock to catch up.
	pub async fn run_next_after(
		&self,
		poll: &mut MachinePoll,
		policy: &impl MachinePolicy<M>,
		actions: &impl MachineActions<M>,
	) -> Result<MachineRun, TaskError<M::Error>> {
		self.run_next_with_duration(
			poll,
			MachineWorkerConfig::default_claim_duration(),
			policy,
			actions,
		)
		.await
	}

	/// Like [`Self::run_next_after`] with an explicit external lease.
	/// The ordinary lease renews during I/O and expires 30 seconds
	/// after the final successful renewal.
	pub async fn run_next_with_duration(
		&self,
		poll: &mut MachinePoll,
		duration: ClaimDuration,
		policy: &impl MachinePolicy<M>,
		actions: &impl MachineActions<M>,
	) -> Result<MachineRun, TaskError<M::Error>> {
		let control = StepControl::single(&self.ctx);
		self.run_step(
			poll,
			duration,
			policy,
			actions,
			&control,
			std::convert::identity,
		)
		.await
	}

	pub(super) async fn run_step<R>(
		&self,
		poll: &mut MachinePoll,
		duration: ClaimDuration,
		policy: &impl MachinePolicy<M>,
		actions: &impl MachineActions<M>,
		control: &StepControl,
		report_fn: impl FnOnce(Result<MachineRun, TaskError<M::Error>>) -> R,
	) -> R {
		control.begin();
		poll.wake = WakeProgress::Idle;
		poll.gate_report_panicked = false;
		if poll.last.as_ref().is_some_and(|last| {
			last.instance.kind != self.kind
				|| last.instance.installation != self.ctx.installation_id
		}) {
			return report_fn(Err(ParanoidError::invalid_input(
				"poll",
				"cursor belongs to another machine kind or installation",
			)
			.into()));
		}
		let _work = match self.work() {
			Ok(work) => work,
			Err(error) => return report_fn(Err(error.into())),
		};
		let mut gate_completion = None;
		let result = self
			.execute_step(
				poll,
				duration,
				policy,
				actions,
				control,
				&mut gate_completion,
			)
			.await;
		poll.complete_step(control, result, gate_completion, report_fn)
			.await
	}

	async fn execute_step(
		&self,
		poll: &mut MachinePoll,
		duration: ClaimDuration,
		policy: &impl MachinePolicy<M>,
		actions: &impl MachineActions<M>,
		control: &StepControl,
		gate_completion: &mut Option<GateCompletion>,
	) -> Result<MachineRun, TaskError<M::Error>> {
		tokio::select! {
			biased;
			() = control.stop.wait_until_cancellation_requested() => {
				return Err(ParanoidError::runtime_stopped().into());
			}
			result = self.wake_page() => poll.record_wake(control, result),
		};
		let label = c::MACHINE_RUN_LABEL;
		let run = self
			.ctx
			.write(&self.ctx.app_pool, label, async |tx| {
				let active = self.admit(tx).await?;
				// For ready work, due_at orders the queue but cannot delay execution.
				// Seek that partial index only after the normal due range runs out.
				// Use the current clock here, not the pass cutoff: ordinary arrivals
				// since the pass began must not keep extending it.
				// Read attempt_id from the locked checkpoint. At READ COMMITTED a
				// lock can follow a newer row than a subquery on attempts would see.
				let sql = audited_sql!(
					"WITH due AS MATERIALIZED (SELECT id,generation,revision,behavior,state_version,checkpoint,due_at,attempt_id,wait_generation,max_checkpoint_bytes \
					 FROM {machines} WHERE kind OPERATOR(pg_catalog.=) $1 AND due_at OPERATOR(pg_catalog.<=) LEAST({clock},$4) \
					 AND (due_at,id) OPERATOR(pg_catalog.>) ($2,$3) ORDER BY due_at,id LIMIT 1 FOR UPDATE SKIP LOCKED), \
					 shifted AS (SELECT id,generation,revision,behavior,state_version,checkpoint,due_at,attempt_id,wait_generation,max_checkpoint_bytes \
					 FROM {machines} WHERE NOT EXISTS (SELECT 1 FROM due) AND kind OPERATOR(pg_catalog.=) $1 \
					 AND ready AND due_at OPERATOR(pg_catalog.>) {clock} AND (due_at,id) OPERATOR(pg_catalog.>) ($2,$3) \
					 ORDER BY due_at,id LIMIT 1 FOR UPDATE SKIP LOCKED) \
					 SELECT m.*, LEAST({clock},$4) \
					 FROM (SELECT * FROM due UNION ALL SELECT * FROM shifted) m",
					machines = &self.storage.machines,
					clock = &PgStatementMicrosSql,
				);
				let (due_at_micros, id, cutoff_micros) = match &poll.last {
					Some(last) => {
						(last.due_at_micros, last.instance.id.as_bytes().as_slice(), last.cutoff_micros)
					}
					None => (i64::MIN, &[][..], i64::MAX),
				};
				let Some((
					Bytea(id),
					Bytea(generation),
					revision,
					behavior,
					version,
					Bytea(bytes),
					due_at_micros,
					outstanding_attempt_id,
					wait_generation,
					max_checkpoint_bytes,
					cutoff_micros,
				)) = tx
					.fetch_optional_as::<(Bytea, Bytea, Bytea, i64, i32, Bytea, i64, Option<Bytea>, Option<Bytea>, Option<i64>, i64)>(
						label,
						owned_portable_query(sql)
							.bind_validated(self.kind.as_bytes())
							.bind_validated(due_at_micros)
							.bind_validated(id)
							.bind_validated(cutoff_micros),
					)
					.await?
				else {
					poll.last = None;
					return Ok::<_, TaskError<M::Error>>(Execution::Complete(MachineRun::Idle));
				};
				let id = stored_id(&id)?;
				let generation = stored_id(&generation)?;
				let instance = MachineInstance {
					installation: self.ctx.installation_id,
					kind: self.kind.clone(),
					generation,
					id,
				};
				control.selected(&instance, outstanding_attempt_id.is_some());
				poll.last = Some(Candidate { instance, due_at_micros, cutoff_micros });
				let snapshot = self.decode_snapshot(id, MachineRevision::from_stored(revision)?, behavior, version, &bytes)?;
				let locked = Locked {
					id,
					generation,
					snapshot,
					max_checkpoint_bytes: checkpoint_limit(max_checkpoint_bytes)?,
					wait_generation: wait_generation.map(|Bytea(bytes)| stored_id(&bytes)).transpose()?,
					outstanding_attempt_id: outstanding_attempt_id
						.map(|Bytea(bytes)| stored_id(&bytes).map(|attempt| AttemptId(attempt.into_bytes())))
						.transpose()?,
				};
				let behavior = locked.snapshot.behavior_version;
				let step = self.behavior(behavior)?.step(&locked.snapshot.state);
				let selected = SelectedStep {
					active: &active,
					locked: &locked,
					control,
					cutoff_micros,
					duration,
				};
				if locked.wait_generation.is_some() && !matches!(step, Step::Waitable { .. }) {
					return Err(invalid_row().into());
				}
				if locked.outstanding_attempt_id.is_some() && !matches!(step, Step::External { .. }) {
					return Err(ParanoidError::invalid_state(
						"pinned behavior no longer recognizes an outstanding machine effect",
					)
					.into());
				}
				let mut expiry_micros = None;
				let event = match step {
					Step::Atomic(intent) => {
						control.phase(MachinePhase::Permission);
						let grant = self
							.authorize(tx, &locked, policy, AuthorizedAction::Atomic(&intent))
							.await?;
						expiry_micros = grant.expiry_micros();
						super::actions::check_expiry(tx, expiry_micros).await?;
						match grant {
							Authorization::Current | Authorization::Durable(_) => {
								control.admit(MachinePhase::Atomic)?;
								self.ctx.lifecycle.admit_callback(tx);
								let mut step = AtomicStep {
									tx,
									ctx: &self.ctx,
									behavior,
									revision: locked.snapshot.revision,
									instance: &self.address(&locked),
								};
								Event::Atomic(actions.atomic(&mut step, intent).await?)
							}
							Authorization::Denied(outcome) => Event::Denied(outcome),
							Authorization::Deferred => {
								return Ok(Execution::Complete(MachineRun::Deferred(id)));
							}
						}
					}
					Step::Waitable { intent, window } => {
						return self
							.run_waitable(tx, selected, intent, window, policy, actions)
							.await
							.map(Execution::Complete);
					}
					Step::Wait(wait) => self
						.wake_if_eligible(tx, &locked, wait, cutoff_micros)
						.await?
						.ok_or_else(invalid_row)?,
					Step::External { effect, recovery } => {
						return self.dispatch(tx, selected, effect, recovery, policy).await;
					}
					Step::Terminal(_) => return Err(invalid_row().into()),
				};
				control.phase(MachinePhase::Checkpoint);
				self.transition(tx, &active, &locked, event).await?;
				tx.finalize_writes().await?;
				super::actions::check_expiry(tx, expiry_micros).await?;
				Ok(Execution::Complete(MachineRun::Advanced(id)))
			});
		let execution = tokio::select! {
			biased;
			() = control.stop_before_admission() => return Err(ParanoidError::runtime_stopped().into()),
			outcome = run => outcome?,
		};
		match execution {
			Execution::Complete(result) => Ok(result),
			Execution::Dispatch(dispatch) => {
				self.invoke(dispatch, policy, actions, control, gate_completion)
					.await
			}
		}
	}
}
