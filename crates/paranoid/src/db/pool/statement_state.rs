use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A failed statement requires the commit probe even after application savepoint cleanup.
#[derive(Debug)]
pub(super) struct StatementFailureTracker(AtomicBool);

impl StatementFailureTracker {
	pub(super) fn new() -> Self {
		Self(AtomicBool::new(false))
	}

	pub(super) fn note_failure(&self) {
		self.0.store(true, Ordering::Relaxed);
	}

	pub(super) fn has_observed_failure(&self) -> bool {
		self.0.load(Ordering::Relaxed)
	}
}

/// Interruption is irreversible because no later borrow can read the abandoned answer.
#[derive(Debug)]
pub(super) struct StatementInterruption(AtomicBool);

impl StatementInterruption {
	pub(super) fn new() -> Self {
		Self(AtomicBool::new(false))
	}

	pub(super) fn mark_interrupted(&self) {
		self.0.store(true, Ordering::Release);
	}

	pub(super) fn was_interrupted(&self) -> bool {
		self.0.load(Ordering::Acquire)
	}
}

/// A timeout holder can poison a transaction without retaining its mutable query borrow.
#[derive(Clone)]
pub(crate) struct StatementInterruptionMarker {
	interrupted: Arc<StatementInterruption>,
}

impl fmt::Debug for StatementInterruptionMarker {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("StatementInterruptionMarker")
			.finish_non_exhaustive()
	}
}

impl StatementInterruptionMarker {
	pub(super) fn new(interrupted: Arc<StatementInterruption>) -> Self {
		Self { interrupted }
	}

	pub(crate) fn mark_interrupted(&self) {
		self.interrupted.mark_interrupted();
	}

	pub(crate) fn arm(self) -> StatementInterruptionGuard {
		StatementInterruptionGuard {
			state: StatementInterruptionGuardState::Armed(self),
		}
	}
}

/// Marks an interrupted borrowed-transaction operation before its query borrow is released.
pub(crate) struct StatementInterruptionGuard {
	state: StatementInterruptionGuardState,
}

enum StatementInterruptionGuardState {
	Armed(StatementInterruptionMarker),
	Completed(StatementInterruptionMarker),
	Interrupted,
}

impl StatementInterruptionGuard {
	pub(crate) fn complete(&mut self) {
		match std::mem::replace(
			&mut self.state,
			StatementInterruptionGuardState::Interrupted,
		) {
			StatementInterruptionGuardState::Armed(marker)
			| StatementInterruptionGuardState::Completed(marker) => {
				self.state = StatementInterruptionGuardState::Completed(marker);
			}
			StatementInterruptionGuardState::Interrupted => {}
		}
	}

	pub(crate) fn mark_interrupted(&mut self) {
		match std::mem::replace(
			&mut self.state,
			StatementInterruptionGuardState::Interrupted,
		) {
			StatementInterruptionGuardState::Armed(marker)
			| StatementInterruptionGuardState::Completed(marker) => {
				marker.mark_interrupted();
			}
			StatementInterruptionGuardState::Interrupted => {}
		}
	}
}

impl Drop for StatementInterruptionGuard {
	fn drop(&mut self) {
		if let StatementInterruptionGuardState::Armed(marker) = &self.state {
			marker.mark_interrupted();
		}
	}
}

#[derive(Debug, thiserror::Error)]
#[error(
	"transaction connection was discarded after an interrupted statement; server rollback is unconfirmed"
)]
pub(super) struct InterruptedStatementDiscardError;
