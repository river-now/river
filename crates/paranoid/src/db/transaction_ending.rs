//! Metadata describing a transaction's requested ending and commit-attempt state.

use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};

use super::{DatabaseError, TransactionPhase};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RequestedTransactionEnding {
	Commit,
	Rollback,
}

impl RequestedTransactionEnding {
	pub(super) fn phase(self) -> TransactionPhase {
		match self {
			Self::Commit => TransactionPhase::Commit,
			Self::Rollback => TransactionPhase::Rollback,
		}
	}
}

/// Records whether Paranoid asked the driver to send `COMMIT`.
#[derive(Clone)]
pub(super) struct CommitAttemptMarker(Arc<AtomicBool>);

impl CommitAttemptMarker {
	pub(super) fn new() -> Self {
		Self(Arc::new(AtomicBool::new(false)))
	}

	pub(super) fn mark_attempted(&self) {
		self.0.store(true, Ordering::Release);
	}

	pub(super) fn was_attempted(&self) -> bool {
		self.0.load(Ordering::Acquire)
	}
}

pub(super) enum PendingTransactionEnding {
	Commit {
		attempted: CommitAttemptMarker,
		operation_label: &'static str,
	},
	RejectedCommit {
		primary: DatabaseError,
	},
	Rollback {
		operation_label: &'static str,
	},
}

impl PendingTransactionEnding {
	/// A rollback in place of a requested commit, which `primary` prevented.
	pub(super) fn rejected_commit(
		operation_label: &'static str,
		primary: crate::db::DriverError,
	) -> Self {
		Self::RejectedCommit {
			primary: DatabaseError::for_transaction(
				operation_label,
				TransactionPhase::Commit,
				None,
				primary,
			)
			.with_commit_attempted(false),
		}
	}

	/// A rollback in place of a requested commit, which an already-classified database error prevented.
	pub(super) fn rejected_commit_database_error(primary: DatabaseError) -> Self {
		Self::RejectedCommit {
			primary: primary.into_commit_phase(false),
		}
	}

	pub(super) fn shared(&self) -> Self {
		match self {
			Self::Commit {
				attempted,
				operation_label,
			} => Self::Commit {
				attempted: attempted.clone(),
				operation_label,
			},
			Self::RejectedCommit { primary } => Self::RejectedCommit {
				primary: primary.shared(),
			},
			Self::Rollback { operation_label } => Self::Rollback { operation_label },
		}
	}

	pub(super) fn requested(&self) -> RequestedTransactionEnding {
		match self {
			Self::Commit { .. } | Self::RejectedCommit { .. } => RequestedTransactionEnding::Commit,
			Self::Rollback { .. } => RequestedTransactionEnding::Rollback,
		}
	}

	pub(super) fn operation_label(&self) -> &'static str {
		match self {
			Self::Commit {
				operation_label, ..
			}
			| Self::Rollback { operation_label } => operation_label,
			Self::RejectedCommit { primary } => primary.operation_label(),
		}
	}

	/// Whether Paranoid asked the driver to send the `COMMIT` of this ending.
	pub(super) fn commit_attempted(&self) -> bool {
		match self {
			Self::Commit { attempted, .. } => attempted.was_attempted(),
			Self::RejectedCommit { .. } | Self::Rollback { .. } => false,
		}
	}

	/// The failure that replaced a requested commit with a rollback.
	pub(super) fn primary(&self) -> Option<&DatabaseError> {
		match self {
			Self::RejectedCommit { primary } => Some(primary),
			Self::Commit { .. } | Self::Rollback { .. } => None,
		}
	}

	pub(super) fn abandoned_error(&self, driver_error: crate::db::DriverError) -> DatabaseError {
		match self {
			Self::RejectedCommit { primary, .. } => {
				primary
					.shared()
					.with_rollback_error(DatabaseError::for_transaction(
						crate::contract::constants::DB_TX_ROLLBACK_LABEL,
						TransactionPhase::Rollback,
						None,
						driver_error,
					))
			}
			Self::Commit {
				attempted,
				operation_label,
			} => {
				let attempted = attempted.was_attempted();
				DatabaseError::for_transaction(
					operation_label,
					TransactionPhase::Commit,
					None,
					driver_error,
				)
				.with_commit_attempted(attempted)
			}
			Self::Rollback { operation_label } => DatabaseError::for_transaction(
				operation_label,
				TransactionPhase::Rollback,
				None,
				driver_error,
			),
		}
	}
}
