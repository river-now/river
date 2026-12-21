//! Describe a process by its current state and the next action it permits.
//!
//! A machine is pure. A runner executes the requested action, supplies one
//! corresponding event and replaces the state only on a successful transition.
//! Persist state, pending input and an outstanding effect attempt, if any.
//! No prior transition needs to run again. Use [`Driver`] to exercise the same
//! decisions with explicit time and supplied outcomes.
//!
//! A durable runner pins [`BehaviorVersion`] for the instance. State and signal
//! encodings evolve independently, e.g. with separate `StateSchema` declarations
//! under the `versioned-state` feature. A successful decode never authorizes
//! different behavior. Retain the old behavior as long as an instance can
//! need it, including to recover an outstanding request.

use std::num::NonZeroU32;

mod driver;
pub use driver::{Driver, DriverError, Progress, SimulatedAttempt};

/// Identifies the meaning of every state, signal, action and recovery decision
/// for one kind of machine. Change this version when those semantics change.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct BehaviorVersion(pub NonZeroU32);

/// A logical effect. Use this identity for provider-side idempotency across
/// every attempt of this operation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct OperationId(pub [u8; 16]);

/// Identifies one attempt to send or look up an operation. An attempt can
/// end before the provider receives a request.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct AttemptId(pub [u8; 16]);

/// Identifies one child in a completion delivered to its parent.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ChildId(pub [u8; 16]);

/// Correlation information only. Neither identifier grants authority to act.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct EffectAttempt {
	/// Stable across retries.
	pub operation_id: OperationId,
	/// Fresh for each invocation.
	pub attempt_id: AttemptId,
}

/// How the runner handles a dispatch that might have succeeded.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Recovery {
	/// Retain the original request and look up the operation. Repeating the
	/// operation is forbidden, including after an inconclusive lookup.
	Reconcile,
	/// The provider guarantees at most one effect for this [`OperationId`],
	/// including overlapping and late invocations after a worker loses authority.
	/// A retry still requires permission to dispatch the exact saved request.
	Idempotent,
}

/// The first and latest attempts that could have delivered one operation.
/// These bounds do not prove that either attempt sent the request or that
/// any intervening attempt ran. A lookup never extends the bounds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DispatchHistory {
	/// The provider must identify the same operation across retries.
	pub operation_id: OperationId,
	/// First attempt that might have reached the provider.
	pub first_attempt_id: AttemptId,
	/// Latest attempt that might have reached the provider.
	pub latest_attempt_id: AttemptId,
}

/// The proposed attempt conflicts with the saved delivery history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttemptConflict {
	/// The attempt belongs to a different logical operation.
	OperationMismatch,
	/// This identifier already identifies a possible delivery.
	ReusedAttemptId,
}

impl std::fmt::Display for AttemptConflict {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter.write_str(match self {
			Self::OperationMismatch => "attempt does not belong to the recorded operation",
			Self::ReusedAttemptId => "attempt ID already appears in the delivery history",
		})
	}
}

impl std::error::Error for AttemptConflict {}

/// The operation a permission check must authorize. Reconciliation is a
/// lookup, never permission to dispatch or repeat the effect.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExternalAction {
	/// No previous dispatch can have taken place.
	Dispatch,
	/// Invoke the same provider operation again.
	Retry(DispatchHistory),
	/// Inspect the state of an uncertain operation without performing it.
	Reconcile(DispatchHistory),
}

impl ExternalAction {
	/// Choose a retry only if both the original and current provider
	/// guarantees cover every possible delivery of this request.
	pub fn for_request(
		original: Recovery,
		history: Option<DispatchHistory>,
		current_fn: impl FnOnce(DispatchHistory) -> Recovery,
	) -> Self {
		match history {
			None => Self::Dispatch,
			Some(evidence)
				if original == Recovery::Idempotent
					&& current_fn(evidence) == Recovery::Idempotent =>
			{
				Self::Retry(evidence)
			}
			Some(evidence) => Self::Reconcile(evidence),
		}
	}

	/// Evidence before the current action.
	#[must_use]
	pub fn history(self) -> Option<DispatchHistory> {
		match self {
			Self::Dispatch => None,
			Self::Reconcile(history) | Self::Retry(history) => Some(history),
		}
	}

	/// Evidence after admitting this action. A lookup cannot deliver the request.
	/// A retry or lookup must use the saved operation ID and a fresh attempt ID.
	/// This check can detect reuse of either retained ID. The runner must also
	/// ensure freshness across earlier lookups and intervening deliveries.
	pub fn possible_deliveries(
		self,
		attempt: EffectAttempt,
	) -> Result<DispatchHistory, AttemptConflict> {
		if let Some(history) = self.history() {
			if history.operation_id != attempt.operation_id {
				return Err(AttemptConflict::OperationMismatch);
			}
			if [history.first_attempt_id, history.latest_attempt_id].contains(&attempt.attempt_id) {
				return Err(AttemptConflict::ReusedAttemptId);
			}
		}
		Ok(match self {
			Self::Dispatch => DispatchHistory {
				operation_id: attempt.operation_id,
				first_attempt_id: attempt.attempt_id,
				latest_attempt_id: attempt.attempt_id,
			},
			Self::Retry(history) => DispatchHistory {
				latest_attempt_id: attempt.attempt_id,
				..history
			},
			Self::Reconcile(history) => history,
		})
	}
}

/// The machine no longer accepts work. Application results live in its state.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Terminal {
	/// Finished successfully.
	Completed,
	/// Finished with a domain failure.
	Failed,
	/// Cancelled by an explicit transition.
	Cancelled,
}

/// A passive wait. Deadlines are absolute microseconds since the Unix epoch.
/// The inbox orders signals and child completions together.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Wait {
	/// Take the oldest inbox entry.
	Inbox,
	/// Leave the inbox untouched until a later state requests it.
	Deadline {
		/// Earliest time to deliver the deadline.
		unix_micros: i64,
	},
	/// Take the oldest entry if it arrived strictly before the deadline.
	InboxOrDeadline {
		/// Time at which the deadline wins, including an exact tie.
		unix_micros: i64,
	},
}

/// One event eligible for delivery to a waiting state.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Wake {
	/// Deliver the first entry and consume it on commit.
	Inbox,
	/// Deliver a deadline without consuming input.
	Deadline,
}

impl Wait {
	/// Choose from the visible inbox head's arrival time and the runner's
	/// current clock. A delayed worker still delivers a pre-deadline entry
	/// first. An entry at or beyond the cutoff remains pending for a future
	/// state even if the clock has since moved backwards.
	#[must_use]
	pub fn wake(self, arrival_unix_micros: Option<i64>, now_unix_micros: i64) -> Option<Wake> {
		match self {
			Self::Inbox => arrival_unix_micros.map(|_| Wake::Inbox),
			Self::InboxOrDeadline { unix_micros }
				if arrival_unix_micros.is_some_and(|arrival| arrival < unix_micros) =>
			{
				Some(Wake::Inbox)
			}
			Self::Deadline { unix_micros } | Self::InboxOrDeadline { unix_micros } => {
				(now_unix_micros >= unix_micros).then_some(Wake::Deadline)
			}
		}
	}
}

/// A provisional outcome. Only success allows a runner to keep database effects.
/// A block permits trying another alternative. A rejection ends the attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use]
pub enum AttemptDecision<T, R> {
	/// Keep the effects with the owner's commit.
	Succeeded(T),
	/// Roll back the attempt and report a permanent domain refusal.
	Rejected(R),
	/// Roll back the attempt without advancing domain state.
	Blocked,
}

/// The absolute cutoff for a replayable atomic operation and the input that
/// can preempt a retry. A deadline wins an exact tie with the inbox head.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttemptWindow {
	/// Keep all queued input for later states.
	Until {
		/// Exclusive cutoff in Unix microseconds.
		unix_micros: i64,
	},
	/// Before each attempt, deliver the oldest entry if it arrived before the cutoff.
	InboxUntil {
		/// Exclusive cutoff in Unix microseconds.
		unix_micros: i64,
	},
}

impl AttemptWindow {
	/// The first expired Unix microsecond.
	#[must_use]
	pub const fn deadline_unix_micros(self) -> i64 {
		match self {
			Self::Until { unix_micros } | Self::InboxUntil { unix_micros } => unix_micros,
		}
	}

	/// Apply the same ordering as a passive wait. With no eligible event the
	/// runner may attempt the action, or leave a blocked attempt scheduled.
	#[must_use]
	pub const fn preemption(self) -> Wait {
		match self {
			Self::Until { unix_micros } => Wait::Deadline { unix_micros },
			Self::InboxUntil { unix_micros } => Wait::InboxOrDeadline { unix_micros },
		}
	}
}

/// The only work authorized by the current state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use]
pub enum Step<Atomic, Effect, Waitable = std::convert::Infallible> {
	/// Execute this action and apply its outcome in one transaction.
	Atomic(Atomic),
	/// Try a database operation from this checkpoint. Retain the same
	/// checkpoint on a block and start again in a fresh transaction.
	Waitable {
		/// Work to attempt. Keep all required inputs in the state.
		intent: Waitable,
		/// When the inbox or expiry takes precedence over the attempt.
		window: AttemptWindow,
	},
	/// Commit the attempt before I/O. Leave the request state unchanged
	/// until settlement or explicit reconciliation.
	External {
		/// The complete request, reproducible from this state.
		effect: Effect,
		/// The application's decision about uncertain dispatch.
		recovery: Recovery,
	},
	/// Suspend until this condition is satisfied.
	Wait(Wait),
	/// Stop executing this instance.
	Terminal(Terminal),
}

/// A fact supplied by the runner. Signals arriving during external I/O stay
/// queued until the machine enters a state that accepts inbox events.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event<Signal, Outcome> {
	/// One accepted input in inbox order.
	Signal(Signal),
	/// A child reached its terminal state.
	ChildCompleted {
		/// Child that completed.
		child_id: ChildId,
		/// How it finished.
		terminal: Terminal,
	},
	/// The requested deadline became due.
	Deadline,
	/// Outcome of the atomic action, still inside its transaction.
	Atomic(Outcome),
	/// A waitable action refused the operation. Its effects have been rolled back.
	Rejected(Outcome),
	/// Permission was permanently refused before the operation could take effect.
	Denied(Outcome),
	/// The provider confirmed the logical operation's outcome, which can
	/// include a domain failure. The runner checks settlement authority
	/// separately, including when a lookup reports this result.
	Settled {
		/// Operation identity and bounded evidence of possible delivery.
		possible_deliveries: DispatchHistory,
		/// Application result. Attribute a delivery, effect, or fee to an
		/// attempt only if the provider supplies that evidence here.
		outcome: Outcome,
	},
}

/// Deterministic decisions for one behavior version of a machine.
///
/// Neither method that inspects state may perform I/O, read a clock or depend
/// on ambient configuration. Put changing inputs in the state or event.
/// A runner may repeat a decision after rollback or interruption.
pub trait Machine {
	/// All data necessary to continue from a committed checkpoint.
	type State;
	/// Application-defined inbox payload.
	type Signal;
	/// Work performed atomically with the next transition.
	type Atomic;
	/// Replayable work that can block. Use [`std::convert::Infallible`] when absent.
	type Waitable;
	/// Work performed outside a transaction.
	type Effect;
	/// Application outcome delivered by an action or effect.
	type Outcome;
	/// A rejected transition. Ordinary domain failures belong in state.
	type Error;

	/// Stable for the lifetime of this definition.
	fn behavior_version(&self) -> BehaviorVersion;

	/// Select the next action without modifying the checkpoint.
	fn step(&self, state: &Self::State) -> Step<Self::Atomic, Self::Effect, Self::Waitable>;

	/// Apply a single eligible event. An error leaves the state and inbox
	/// unchanged and rolls back atomic work. A dispatched effect may already
	/// have occurred. To intentionally discard an input, accept it and return
	/// a state, which may be unchanged.
	fn transition(
		&self,
		state: &Self::State,
		event: Event<Self::Signal, Self::Outcome>,
	) -> Result<Self::State, Self::Error>;
}
