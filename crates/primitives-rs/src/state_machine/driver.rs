use super::{
	AttemptDecision, AttemptId, AttemptWindow, BehaviorVersion, ChildId, DispatchHistory,
	EffectAttempt, Event, ExternalAction, Machine, OperationId, Recovery, Step, Terminal, Wait,
	Wake,
};
use std::collections::VecDeque;
use std::num::NonZeroU64;

/// A simulated decision after any waits inside an attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SimulatedAttempt<Outcome> {
	/// Source clock at the final acceptance check.
	pub decided_unix_micros: i64,
	/// Provisional result before the deadline check.
	pub decision: AttemptDecision<Outcome, Outcome>,
}

/// Observable result of one scheduling decision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use]
pub enum Progress<Effect> {
	/// One event committed, including an explicit reconciliation.
	Transitioned,
	/// Simulate a dispatch by settling it, reporting uncertainty or advancing
	/// the clock past the lease. No external I/O takes place in this driver.
	Dispatch {
		/// Request selected by the machine.
		effect: Effect,
		/// Correlation information for settlement.
		attempt: EffectAttempt,
	},
	/// Check the original request after an ambiguous result.
	Reconcile {
		/// Saved request.
		effect: Effect,
		/// Identity of this check. Supply it to the driver to settle the operation.
		attempt: EffectAttempt,
		/// Attempts that might have delivered the operation before this lookup.
		possible_deliveries: DispatchHistory,
	},
	/// The attempt rolled back and the checkpoint did not change.
	Blocked(AttemptWindow),
	/// A dispatch or reconciliation check is still outstanding.
	InFlight(EffectAttempt),
	/// No eligible input or deadline.
	Waiting(Wait),
	/// There is no more work.
	Terminal(Terminal),
}

/// Rejection leaves the current checkpoint and queued input intact.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DriverError<Error> {
	/// The machine rejected an event or the simulated atomic work failed.
	Rejected(Error),
	/// No such attempt is active with a valid lease.
	StaleAttempt,
	/// The replacement would reinterpret a checkpoint under different rules.
	UnsupportedBehavior(BehaviorVersion),
	/// The simulated lease deadline or next identity cannot be represented.
	Exhausted,
}

#[derive(Clone)]
enum Input<Signal> {
	Signal(Signal),
	ChildCompleted {
		child_id: ChildId,
		terminal: Terminal,
	},
}

enum DispatchStatus {
	Active { expires_unix_micros: i64 },
	Uncertain,
}

enum Execution<Effect> {
	Ready,
	Outstanding {
		attempt: EffectAttempt,
		effect: Effect,
		recovery: Recovery,
		history: DispatchHistory,
		status: DispatchStatus,
	},
}

/// Deterministic single-instance test runner. It models already-admitted input,
/// transitions, lease expiry and recovery. The storage layer owns admission,
/// persistence, deduplication and authorization. The simulated identifiers are
/// local to a test run and must never reach a real provider.
pub struct Driver<M: Machine> {
	machine: M,
	state: M::State,
	now_unix_micros: i64,
	lease_micros: NonZeroU64,
	inbox: VecDeque<(i64, Input<M::Signal>)>,
	execution: Execution<M::Effect>,
	dispatch_count: u128,
}

impl<M: Machine> Driver<M> {
	/// Start a new simulation at the supplied clock value.
	pub fn new(
		machine: M,
		state: M::State,
		now_unix_micros: i64,
		lease_micros: NonZeroU64,
	) -> Self {
		Self {
			machine,
			state,
			now_unix_micros,
			lease_micros,
			inbox: VecDeque::new(),
			execution: Execution::Ready,
			dispatch_count: 0,
		}
	}

	/// Inspect the committed state, including while an effect is outstanding.
	pub fn state(&self) -> &M::State {
		&self.state
	}

	/// Number of accepted inputs awaiting delivery. A terminal decision
	/// abandons all remaining input.
	pub fn pending_count(&self) -> usize {
		self.inbox.len()
	}

	/// Simulate a worker replacement, retaining all inputs and attempts.
	/// The replacement must preserve the current action, wait or terminal
	/// decision. A retry uses the request saved at dispatch.
	pub fn replace_worker(&mut self, machine: M) -> Result<(), DriverError<M::Error>>
	where
		M::Atomic: PartialEq,
		M::Effect: PartialEq,
		M::Waitable: PartialEq,
	{
		let pinned = self.machine.behavior_version();
		if machine.behavior_version() != pinned {
			return Err(DriverError::UnsupportedBehavior(pinned));
		}
		let replacement = machine.step(&self.state);
		let compatible = match &self.execution {
			Execution::Outstanding {
				effect, recovery, ..
			} => {
				matches!(replacement, Step::External {effect: next,recovery: policy} if effect == &next && *recovery == policy)
			}
			Execution::Ready => self.machine.step(&self.state) == replacement,
		};
		if !compatible {
			return Err(DriverError::UnsupportedBehavior(pinned));
		}
		self.machine = machine;
		Ok(())
	}

	/// Set the source clock, including a simulated correction. Once observed,
	/// expiry permanently revokes the old attempt.
	pub fn set_clock(&mut self, now_unix_micros: i64) {
		self.now_unix_micros = now_unix_micros;
		if let Execution::Outstanding { status, .. } = &mut self.execution
			&& let DispatchStatus::Active {
				expires_unix_micros,
			} = status
			&& *expires_unix_micros <= now_unix_micros
		{
			*status = DispatchStatus::Uncertain;
		}
	}

	/// Queue an accepted signal unless the machine is already terminal.
	pub fn signal(&mut self, signal: M::Signal) -> Result<(), Terminal> {
		self.enqueue(Input::Signal(signal))
	}

	/// Queue a child completion in the same FIFO, rejecting terminal parents.
	pub fn child_completed(
		&mut self,
		child_id: ChildId,
		terminal: Terminal,
	) -> Result<(), Terminal> {
		self.enqueue(Input::ChildCompleted { child_id, terminal })
	}

	fn enqueue(&mut self, input: Input<M::Signal>) -> Result<(), Terminal> {
		if matches!(self.execution, Execution::Ready)
			&& let Step::Terminal(terminal) = self.machine.step(&self.state)
		{
			return Err(terminal);
		}
		self.inbox.push_back((self.now_unix_micros, input));
		Ok(())
	}

	/// Record the logical operation's outcome under the active attempt.
	/// This attempt can be a lookup. Only provider evidence in the outcome
	/// can identify which attempt caused a particular effect.
	pub fn settle(
		&mut self,
		attempt: EffectAttempt,
		outcome: M::Outcome,
	) -> Result<(), DriverError<M::Error>> {
		self.active_status(attempt)?;
		let Execution::Outstanding { history, .. } = &self.execution else {
			return Err(DriverError::StaleAttempt);
		};
		self.apply(Event::Settled {
			possible_deliveries: *history,
			outcome,
		})
	}

	/// Report an ambiguous response. The next step follows the recovery
	/// decision recorded at dispatch, exactly as on lease loss.
	pub fn outcome_unknown(&mut self, attempt: EffectAttempt) -> Result<(), DriverError<M::Error>> {
		*self.active_status(attempt)? = DispatchStatus::Uncertain;
		Ok(())
	}

	fn active_status(
		&mut self,
		attempt: EffectAttempt,
	) -> Result<&mut DispatchStatus, DriverError<M::Error>> {
		match &mut self.execution {
			Execution::Outstanding {
				attempt: active,
				status,
				..
			} if *active == attempt && matches!(status, DispatchStatus::Active { .. }) => Ok(status),
			_ => Err(DriverError::StaleAttempt),
		}
	}

	fn apply(&mut self, event: Event<M::Signal, M::Outcome>) -> Result<(), DriverError<M::Error>> {
		self.state = self
			.machine
			.transition(&self.state, event)
			.map_err(DriverError::Rejected)?;
		self.execution = Execution::Ready;
		if matches!(self.machine.step(&self.state), Step::Terminal(_)) {
			self.inbox.clear();
		}
		Ok(())
	}

	/// Make one scheduling decision. Supply a pure stand-in for atomic work.
	/// A failed atomic action or transition commits nothing. Queued signals
	/// must be clonable so a rejected event can remain at the head.
	/// The driver saves a copy of each request for recovery. Without a current
	/// provider guarantee, the driver reconciles every uncertain request.
	pub fn step(
		&mut self,
		atomic_fn: impl FnOnce(M::Atomic) -> Result<M::Outcome, M::Error>,
	) -> Result<Progress<M::Effect>, DriverError<M::Error>>
	where
		M: Machine<Waitable = std::convert::Infallible>,
		M::Signal: Clone,
		M::Effect: Clone,
	{
		self.step_with_attempt(atomic_fn, |never| match never {})
	}

	fn preempt(&mut self, wait: Wait) -> Result<bool, DriverError<M::Error>>
	where
		M::Signal: Clone,
	{
		let entry = self.inbox.front();
		match wait.wake(entry.map(|(arrival, _)| *arrival), self.now_unix_micros) {
			None => return Ok(false),
			Some(Wake::Deadline) => self.apply(Event::Deadline)?,
			Some(Wake::Inbox) => {
				let (_, input) = entry.expect("inbox wake requires an entry");
				self.apply(match input.clone() {
					Input::Signal(signal) => Event::Signal(signal),
					Input::ChildCompleted { child_id, terminal } => {
						Event::ChildCompleted { child_id, terminal }
					}
				})?;
				self.inbox.pop_front();
			}
		}
		Ok(true)
	}

	/// Simulate either kind of transactional action. The final clock sample
	/// determines whether the driver can accept the provisional decision.
	/// Uncertain requests require reconciliation.
	pub fn step_with_attempt(
		&mut self,
		atomic_fn: impl FnOnce(M::Atomic) -> Result<M::Outcome, M::Error>,
		waitable_fn: impl FnOnce(M::Waitable) -> Result<SimulatedAttempt<M::Outcome>, M::Error>,
	) -> Result<Progress<M::Effect>, DriverError<M::Error>>
	where
		M::Signal: Clone,
		M::Effect: Clone,
	{
		self.step_with_recovery(atomic_fn, waitable_fn, |_, _| Recovery::Reconcile)
	}

	/// Simulate the current provider guarantee for an uncertain request.
	/// Even a current guarantee cannot relax the original recovery policy.
	pub fn step_with_recovery(
		&mut self,
		atomic_fn: impl FnOnce(M::Atomic) -> Result<M::Outcome, M::Error>,
		waitable_fn: impl FnOnce(M::Waitable) -> Result<SimulatedAttempt<M::Outcome>, M::Error>,
		recovery_fn: impl FnOnce(&M::Effect, DispatchHistory) -> Recovery,
	) -> Result<Progress<M::Effect>, DriverError<M::Error>>
	where
		M::Signal: Clone,
		M::Effect: Clone,
	{
		let (step, history) = match &self.execution {
			Execution::Ready => (self.machine.step(&self.state), None),
			Execution::Outstanding {
				attempt,
				status: DispatchStatus::Active { .. },
				..
			} => return Ok(Progress::InFlight(*attempt)),
			Execution::Outstanding {
				effect,
				recovery,
				history,
				..
			} => (
				Step::External {
					effect: effect.clone(),
					recovery: *recovery,
				},
				Some(*history),
			),
		};
		match step {
			Step::Atomic(action) => {
				let outcome = atomic_fn(action).map_err(DriverError::Rejected)?;
				self.apply(Event::Atomic(outcome))?;
			}
			Step::External { effect, recovery } => {
				let expires_unix_micros = self
					.now_unix_micros
					.checked_add_unsigned(self.lease_micros.get())
					.ok_or(DriverError::Exhausted)?;
				self.dispatch_count = self
					.dispatch_count
					.checked_add(1)
					.ok_or(DriverError::Exhausted)?;
				let identity = self.dispatch_count.to_be_bytes();
				let attempt = EffectAttempt {
					operation_id: history.map_or(OperationId(identity), |saved| saved.operation_id),
					attempt_id: AttemptId(identity),
				};
				let action = ExternalAction::for_request(recovery, history, |evidence| {
					recovery_fn(&effect, evidence)
				});
				self.execution = Execution::Outstanding {
					attempt,
					recovery,
					effect: effect.clone(),
					history: action
						.possible_deliveries(attempt)
						.expect("the driver derives the attempt from the same history"),
					status: DispatchStatus::Active {
						expires_unix_micros,
					},
				};
				return Ok(match action {
					ExternalAction::Reconcile(history) => Progress::Reconcile {
						effect,
						attempt,
						possible_deliveries: history,
					},
					ExternalAction::Dispatch | ExternalAction::Retry(_) => {
						Progress::Dispatch { effect, attempt }
					}
				});
			}
			Step::Wait(wait) => {
				if !self.preempt(wait)? {
					return Ok(Progress::Waiting(wait));
				}
			}
			Step::Waitable { intent, window } => {
				if self.preempt(window.preemption())? {
					return Ok(Progress::Transitioned);
				}
				let result = waitable_fn(intent).map_err(DriverError::Rejected)?;
				self.set_clock(result.decided_unix_micros);
				self.apply(if self.now_unix_micros >= window.deadline_unix_micros() {
					Event::Deadline
				} else {
					match result.decision {
						AttemptDecision::Succeeded(outcome) => Event::Atomic(outcome),
						AttemptDecision::Rejected(outcome) => Event::Rejected(outcome),
						AttemptDecision::Blocked => return Ok(Progress::Blocked(window)),
					}
				})?;
			}
			Step::Terminal(terminal) => return Ok(Progress::Terminal(terminal)),
		}
		Ok(Progress::Transitioned)
	}
}
