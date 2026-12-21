//! Unified error types across Paranoid storage, coordination, queue, upgrade, and runtime APIs.

use std::borrow::Cow;
use std::error::Error as StdError;
use std::fmt;
use std::time::Duration;

use primitives_rs::crypto::encryption::{DecryptError, EncryptError};
use primitives_rs::serialization::versioned_state::StateSchemaError;

use crate::contract::constants as c;
use crate::db::{
	BoundedTransactionFailure, DatabaseError, PgSqlState, RetryClassification, TransactionFailure,
};
use crate::invalid_input::InvalidInputError;
use crate::records::{RecordExpiredCleanupCommitted, RecordIdentity};

/// Whether a managed Fleet run confirmed release of its claim, lease, slot, or probe.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClaimRelease {
	/// The run confirmed release of its claim.
	Released,
	/// The claim had already expired, been lost, or been reset when release ran.
	NotHeld,
	/// Release failed, its commit outcome was unknown, or cleanup is still in progress.
	Unconfirmed,
}

/// Release of a claim after its task failed. Preserve the release error
/// independently of the application's error, including an ambiguous commit.
#[derive(Debug)]
pub enum TaskClaimRelease {
	/// PostgreSQL confirmed release.
	Released,
	/// PostgreSQL confirmed this run no longer held the claim.
	NotHeld,
	/// Cleanup failed or its result could not be confirmed.
	Failed(ParanoidError),
}

impl TaskClaimRelease {
	pub(crate) fn status(&self) -> ClaimRelease {
		match self {
			Self::Released => ClaimRelease::Released,
			Self::NotHeld => ClaimRelease::NotHeld,
			Self::Failed(_) => ClaimRelease::Unconfirmed,
		}
	}
}

/// High-level failure category of a [`ParanoidError`] or [`TaskError`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ParanoidErrorKind {
	/// A database statement, connection, or transaction control step failed.
	Database,
	/// The operation's own `COMMIT` failed or timed out, so the change may or may not have
	/// persisted.
	CommitOutcomeUnknown,
	/// The runtime is shutting down or stopped.
	RuntimeStopped,
	/// The stored representation or installation protocol is incompatible with this binary.
	UnsupportedFormatVersion,
	/// A configuration, key, cursor, duration, or request argument was invalid.
	InvalidInput,
	/// A required live record or installation was absent or expired.
	NotFound,
	/// A concurrent mutation or contention retry limit conflicted with this operation.
	Conflict,
	/// Another active queue job already holds the requested deduplication key.
	DedupeKeyHeld,
	/// The held claim or ownership token no longer owns the resource or job.
	ClaimLost,
	/// Persisted installation, semaphore, throttler, or rate-limiter settings do not match
	/// this handle or binary.
	ConfigMismatch,
	/// Arithmetic, expiration timestamp, retry count, or progress total overflowed its range.
	Overflow,
	/// Encoding or decoding a versioned payload or topic event failed.
	Codec,
	/// Authenticated encryption failed before persistence.
	Encryption,
	/// Authenticated decryption or integrity verification failed.
	Decryption,
	/// A wait, computation, shutdown drain, or database operation timed out.
	Timeout,
	/// The caller's callback or task closure returned an error.
	Callback,
	/// The whole queue is paused.
	QueuePaused,
	/// The targeted queue task is paused.
	TaskPaused,
	/// Older runtime instances are still live and must drain before an online upgrade can advance.
	WaitingForOldInstances,
	/// An online upgrade precondition failed (such as an unretired legacy import or conflicting
	/// upgrade).
	PreconditionFailed,
	/// Persisted storage metadata or state could not be interpreted or is invalid for this
	/// operation.
	InvalidState,
	/// A local internal failure occurred (such as randomness/ID generation, missing Tokio runtime,
	/// or task join failure).
	Internal,
}

pub(crate) enum ParanoidCause {
	Database(DatabaseError),
	RollbackFailed {
		operation_error: Box<ParanoidError>,
		rollback_error: DatabaseError,
	},
	RuntimeStopped,
	UnsupportedFormatVersion {
		message: Cow<'static, str>,
		from_fence: bool,
	},
	InvalidInput(InvalidInputError),
	NotFound {
		message: Cow<'static, str>,
	},
	Conflict {
		message: Cow<'static, str>,
	},
	DedupeKeyHeld {
		from_constraint: bool,
	},
	ClaimLost {
		message: Cow<'static, str>,
	},
	ConfigMismatch {
		message: Cow<'static, str>,
	},
	Overflow {
		message: Cow<'static, str>,
		committed_prefix: Option<RecordExpiredCleanupCommitted>,
	},
	Codec {
		error: Box<dyn StdError + Send + Sync + 'static>,
		record: Option<RecordIdentity>,
		input_index: Option<usize>,
		undecodable_sequence: Option<i64>,
	},
	Encryption(EncryptError),
	Decryption(DecryptError),
	Timeout {
		message: Cow<'static, str>,
	},
	OperationTimedOut {
		operation: &'static str,
		timeout: Duration,
	},
	CommitTimedOut {
		operation: &'static str,
		timeout: Duration,
	},
	QueuePaused,
	TaskPaused,
	WaitingForOldInstances {
		message: Cow<'static, str>,
	},
	PreconditionFailed {
		message: Cow<'static, str>,
	},
	InvalidState {
		message: Cow<'static, str>,
		record: Option<RecordIdentity>,
	},
	Internal {
		message: Cow<'static, str>,
		source: Option<Box<dyn StdError + Send + Sync + 'static>>,
	},
	CleanupBatch {
		committed_prefix: RecordExpiredCleanupCommitted,
		source: Box<ParanoidError>,
	},
	Multiple {
		message: Cow<'static, str>,
		errors: Vec<ParanoidError>,
	},
}

/// Unified error returned by Paranoid installation, runtime, observer, upgrade, KV, Fleet, and
/// Queue operations.
///
/// Formatting omits keys, values, plaintext, ciphertext, keysets, database URLs, and bound SQL
/// parameter values.
pub struct ParanoidError {
	cause: Box<ParanoidCause>,
}

impl ParanoidError {
	pub(crate) fn new(cause: ParanoidCause) -> Self {
		Self {
			cause: Box::new(cause),
		}
	}

	pub(crate) fn database(error: DatabaseError) -> Self {
		Self::new(ParanoidCause::Database(error))
	}

	pub(crate) fn runtime_stopped() -> Self {
		Self::new(ParanoidCause::RuntimeStopped)
	}

	pub(crate) fn unsupported_row_format_version(found: i16, max_supported: i16) -> Self {
		Self::new(ParanoidCause::UnsupportedFormatVersion {
			message: Cow::Owned(format!(
				"row format_version {found} is unsupported by this binary (supported range 1..={max_supported})"
			)),
			from_fence: false,
		})
	}

	pub(crate) fn unsupported_version(message: impl Into<Cow<'static, str>>) -> Self {
		Self::new(ParanoidCause::UnsupportedFormatVersion {
			message: message.into(),
			from_fence: false,
		})
	}

	pub(crate) fn fenced_by_newer_format_version() -> Self {
		Self::new(ParanoidCause::UnsupportedFormatVersion {
			message: Cow::Borrowed(
				"write rejected by a newer format_version fence; upgrade this binary",
			),
			from_fence: true,
		})
	}

	pub(crate) fn invalid_input(
		field: &'static str,
		message: impl Into<Cow<'static, str>>,
	) -> Self {
		Self::new(ParanoidCause::InvalidInput(InvalidInputError::new(
			field, message,
		)))
	}

	pub(crate) fn not_found(message: impl Into<Cow<'static, str>>) -> Self {
		Self::new(ParanoidCause::NotFound {
			message: message.into(),
		})
	}

	pub(crate) fn conflict(message: impl Into<Cow<'static, str>>) -> Self {
		Self::new(ParanoidCause::Conflict {
			message: message.into(),
		})
	}

	pub(crate) fn dedupe_key_held(from_constraint: bool) -> Self {
		Self::new(ParanoidCause::DedupeKeyHeld { from_constraint })
	}

	pub(crate) fn claim_lost(message: impl Into<Cow<'static, str>>) -> Self {
		Self::new(ParanoidCause::ClaimLost {
			message: message.into(),
		})
	}

	pub(crate) fn config_mismatch(message: impl Into<Cow<'static, str>>) -> Self {
		Self::new(ParanoidCause::ConfigMismatch {
			message: message.into(),
		})
	}

	pub(crate) fn overflow(message: impl Into<Cow<'static, str>>) -> Self {
		Self::new(ParanoidCause::Overflow {
			message: message.into(),
			committed_prefix: None,
		})
	}

	pub(crate) fn cleanup_progress_overflow(
		committed_prefix: RecordExpiredCleanupCommitted,
	) -> Self {
		Self::new(ParanoidCause::Overflow {
			message: Cow::Borrowed("cleanup progress counter overflowed u64"),
			committed_prefix: Some(committed_prefix),
		})
	}

	pub(crate) fn cleanup_batch(
		committed_prefix: RecordExpiredCleanupCommitted,
		source: ParanoidError,
	) -> Self {
		Self::new(ParanoidCause::CleanupBatch {
			committed_prefix,
			source: Box::new(source),
		})
	}

	pub(crate) fn codec<C>(
		error: StateSchemaError<C>,
		record: Option<RecordIdentity>,
		input_index: Option<usize>,
		undecodable_sequence: Option<i64>,
	) -> Self
	where
		C: StdError + Send + Sync + 'static,
	{
		Self::new(ParanoidCause::Codec {
			error: Box::new(error),
			record,
			input_index,
			undecodable_sequence,
		})
	}

	pub(crate) fn encryption(error: EncryptError) -> Self {
		Self::new(ParanoidCause::Encryption(error))
	}

	pub(crate) fn decryption(error: DecryptError) -> Self {
		Self::new(ParanoidCause::Decryption(error))
	}

	pub(crate) fn timeout(message: impl Into<Cow<'static, str>>) -> Self {
		Self::new(ParanoidCause::Timeout {
			message: message.into(),
		})
	}

	pub(crate) fn operation_timed_out(operation: &'static str, timeout: Duration) -> Self {
		Self::new(ParanoidCause::OperationTimedOut { operation, timeout })
	}

	pub(crate) fn commit_timed_out(operation: &'static str, timeout: Duration) -> Self {
		Self::new(ParanoidCause::CommitTimedOut { operation, timeout })
	}

	pub(crate) fn queue_paused() -> Self {
		Self::new(ParanoidCause::QueuePaused)
	}

	pub(crate) fn task_paused() -> Self {
		Self::new(ParanoidCause::TaskPaused)
	}

	pub(crate) fn waiting_for_old_instances(message: impl Into<Cow<'static, str>>) -> Self {
		Self::new(ParanoidCause::WaitingForOldInstances {
			message: message.into(),
		})
	}

	pub(crate) fn precondition_failed(message: impl Into<Cow<'static, str>>) -> Self {
		Self::new(ParanoidCause::PreconditionFailed {
			message: message.into(),
		})
	}

	pub(crate) fn invalid_state(message: impl Into<Cow<'static, str>>) -> Self {
		Self::new(ParanoidCause::InvalidState {
			message: message.into(),
			record: None,
		})
	}

	pub(crate) fn corrupt_record(
		record: Option<RecordIdentity>,
		message: impl Into<Cow<'static, str>>,
	) -> Self {
		Self::new(ParanoidCause::InvalidState {
			message: message.into(),
			record,
		})
	}

	pub(crate) fn internal(message: impl Into<Cow<'static, str>>) -> Self {
		Self::new(ParanoidCause::Internal {
			message: message.into(),
			source: None,
		})
	}

	pub(crate) fn internal_with_source(
		message: impl Into<Cow<'static, str>>,
		source: impl StdError + Send + Sync + 'static,
	) -> Self {
		Self::new(ParanoidCause::Internal {
			message: message.into(),
			source: Some(Box::new(source)),
		})
	}

	pub(crate) fn multiple(message: impl Into<Cow<'static, str>>, errors: Vec<Self>) -> Self {
		assert!(
			errors.len() >= 2,
			"a composite error requires multiple failures"
		);
		Self::new(ParanoidCause::Multiple {
			message: message.into(),
			errors,
		})
	}

	fn primary_cause(&self) -> &ParanoidCause {
		match self.cause.as_ref() {
			ParanoidCause::RollbackFailed {
				operation_error, ..
			} => operation_error.primary_cause(),
			ParanoidCause::CleanupBatch { source, .. } => source.primary_cause(),
			ParanoidCause::Multiple { errors, .. } => errors
				.first()
				.expect("multiple failures include a primary error")
				.primary_cause(),
			cause => cause,
		}
	}

	/// Returns the primary failure category.
	///
	/// When [`commit_outcome_is_unknown`](Self::commit_outcome_is_unknown) is `true`, this always
	/// returns [`ParanoidErrorKind::CommitOutcomeUnknown`].
	pub fn kind(&self) -> ParanoidErrorKind {
		if self.commit_outcome_is_unknown() {
			return ParanoidErrorKind::CommitOutcomeUnknown;
		}
		self.raw_kind()
	}

	fn raw_kind(&self) -> ParanoidErrorKind {
		match self.cause.as_ref() {
			ParanoidCause::Database(_) => ParanoidErrorKind::Database,
			ParanoidCause::RollbackFailed {
				operation_error, ..
			} => operation_error.raw_kind(),
			ParanoidCause::RuntimeStopped => ParanoidErrorKind::RuntimeStopped,
			ParanoidCause::UnsupportedFormatVersion { .. } => {
				ParanoidErrorKind::UnsupportedFormatVersion
			}
			ParanoidCause::InvalidInput(_) => ParanoidErrorKind::InvalidInput,
			ParanoidCause::NotFound { .. } => ParanoidErrorKind::NotFound,
			ParanoidCause::Conflict { .. } => ParanoidErrorKind::Conflict,
			ParanoidCause::DedupeKeyHeld { .. } => ParanoidErrorKind::DedupeKeyHeld,
			ParanoidCause::ClaimLost { .. } => ParanoidErrorKind::ClaimLost,
			ParanoidCause::ConfigMismatch { .. } => ParanoidErrorKind::ConfigMismatch,
			ParanoidCause::Overflow { .. } => ParanoidErrorKind::Overflow,
			ParanoidCause::Codec { .. } => ParanoidErrorKind::Codec,
			ParanoidCause::Encryption(_) => ParanoidErrorKind::Encryption,
			ParanoidCause::Decryption(_) => ParanoidErrorKind::Decryption,
			ParanoidCause::Timeout { .. }
			| ParanoidCause::OperationTimedOut { .. }
			| ParanoidCause::CommitTimedOut { .. } => ParanoidErrorKind::Timeout,
			ParanoidCause::QueuePaused => ParanoidErrorKind::QueuePaused,
			ParanoidCause::TaskPaused => ParanoidErrorKind::TaskPaused,
			ParanoidCause::WaitingForOldInstances { .. } => {
				ParanoidErrorKind::WaitingForOldInstances
			}
			ParanoidCause::PreconditionFailed { .. } => ParanoidErrorKind::PreconditionFailed,
			ParanoidCause::InvalidState { .. } => ParanoidErrorKind::InvalidState,
			ParanoidCause::Internal { .. } => ParanoidErrorKind::Internal,
			ParanoidCause::CleanupBatch { source, .. } => source.raw_kind(),
			ParanoidCause::Multiple { errors, .. } => errors[0].raw_kind(),
		}
	}

	/// Returns the underlying database error when a database statement, connection, or transaction
	/// control step failed.
	pub fn database_error(&self) -> Option<&DatabaseError> {
		match self.cause.as_ref() {
			ParanoidCause::Database(error) => Some(error),
			ParanoidCause::RollbackFailed {
				operation_error,
				rollback_error,
			} => operation_error.database_error().or(Some(rollback_error)),
			ParanoidCause::CleanupBatch { source, .. } => source.database_error(),
			ParanoidCause::Multiple { errors, .. } => errors.iter().find_map(Self::database_error),
			_ => None,
		}
	}

	/// Returns whether a transaction's `COMMIT` failed or timed out with an unknown outcome.
	pub fn commit_outcome_is_unknown(&self) -> bool {
		match self.cause.as_ref() {
			ParanoidCause::Database(error) => error.commit_outcome_is_unknown(),
			ParanoidCause::RollbackFailed {
				operation_error,
				rollback_error,
			} => {
				operation_error.commit_outcome_is_unknown()
					|| rollback_error.commit_outcome_is_unknown()
			}
			ParanoidCause::CommitTimedOut { .. } => true,
			ParanoidCause::CleanupBatch { source, .. } => source.commit_outcome_is_unknown(),
			ParanoidCause::Multiple { errors, .. } => {
				errors.iter().any(Self::commit_outcome_is_unknown)
			}
			_ => false,
		}
	}

	/// Whether every failure is a transient database failure with a known commit outcome.
	/// A transient rollback failure cannot turn a permanent failure into a transient one.
	/// Repeat an operation only if its effects are safe to repeat.
	pub fn is_transient(&self) -> bool {
		match self.cause.as_ref() {
			ParanoidCause::Database(db) => db.is_transient(),
			ParanoidCause::RollbackFailed {
				operation_error,
				rollback_error,
			} => operation_error.is_transient() && rollback_error.is_transient(),
			ParanoidCause::CleanupBatch { source, .. } => source.is_transient(),
			ParanoidCause::Multiple { errors, .. } => errors.iter().all(Self::is_transient),
			_ => false,
		}
	}

	/// A secondary rollback failure after the operation or its commit failed.
	pub fn rollback_error(&self) -> Option<&DatabaseError> {
		match self.cause.as_ref() {
			ParanoidCause::Database(db) => db.rollback_error(),
			ParanoidCause::RollbackFailed { rollback_error, .. } => Some(rollback_error),
			ParanoidCause::CleanupBatch { source, .. } => source.rollback_error(),
			ParanoidCause::Multiple { errors, .. } => errors.iter().find_map(Self::rollback_error),
			_ => None,
		}
	}

	/// Returns the typed versioned-state codec error when [`kind`](Self::kind) is
	/// [`ParanoidErrorKind::Codec`] and the codec error type matches `C`.
	pub fn codec_error<C: StdError + Send + Sync + 'static>(&self) -> Option<&StateSchemaError<C>> {
		match self.primary_cause() {
			ParanoidCause::Codec { error, .. } => error.downcast_ref::<StateSchemaError<C>>(),
			_ => None,
		}
	}

	/// Returns whether this error carries an underlying versioned-state codec failure.
	pub fn has_codec_error(&self) -> bool {
		matches!(self.primary_cause(), ParanoidCause::Codec { .. })
	}

	/// Returns the encryption error when [`kind`](Self::kind) is [`ParanoidErrorKind::Encryption`].
	pub fn encryption_error(&self) -> Option<&EncryptError> {
		match self.primary_cause() {
			ParanoidCause::Encryption(error) => Some(error),
			_ => None,
		}
	}

	/// Returns the decryption error when [`kind`](Self::kind) is [`ParanoidErrorKind::Decryption`].
	pub fn decryption_error(&self) -> Option<&DecryptError> {
		match self.primary_cause() {
			ParanoidCause::Decryption(error) => Some(error),
			_ => None,
		}
	}

	/// Returns the validation error when [`kind`](Self::kind) is [`ParanoidErrorKind::InvalidInput`].
	pub fn input_error(&self) -> Option<&InvalidInputError> {
		match self.primary_cause() {
			ParanoidCause::InvalidInput(error) => Some(error),
			_ => None,
		}
	}

	/// Returns the record identity associated with this failure, when identified.
	pub fn record_identity(&self) -> Option<&RecordIdentity> {
		match self.primary_cause() {
			ParanoidCause::Codec { record, .. } | ParanoidCause::InvalidState { record, .. } => {
				record.as_ref()
			}
			_ => None,
		}
	}

	/// Returns the 0-based input position within a batch or slot request, when identified.
	pub fn input_index(&self) -> Option<usize> {
		match self.primary_cause() {
			ParanoidCause::Codec { input_index, .. } => *input_index,
			_ => None,
		}
	}

	/// Returns the sequence number of the undecodable Topic event when decoding a stored Topic
	/// event failed.
	pub fn undecodable_sequence(&self) -> Option<i64> {
		match self.primary_cause() {
			ParanoidCause::Codec {
				undecodable_sequence,
				..
			} => *undecodable_sequence,
			_ => None,
		}
	}

	/// Returns cumulative totals of batches committed before a paced expired-record cleanup run
	/// failed.
	pub fn committed_prefix(&self) -> Option<RecordExpiredCleanupCommitted> {
		match self.cause.as_ref() {
			ParanoidCause::Overflow {
				committed_prefix, ..
			} => *committed_prefix,
			ParanoidCause::CleanupBatch {
				committed_prefix, ..
			} => Some(*committed_prefix),
			_ => None,
		}
	}

	/// Returns the collected component failures when multiple failures occurred during a single
	/// operation (such as a Queue worker shutdown or a persistence-plus-requeue failure).
	pub fn related_errors(&self) -> &[ParanoidError] {
		match self.cause.as_ref() {
			ParanoidCause::Multiple { errors, .. } => errors,
			_ => &[],
		}
	}

	/// Returns the operation label when a bounded database operation timed out.
	pub fn timed_out_operation(&self) -> Option<&'static str> {
		match self.primary_cause() {
			ParanoidCause::OperationTimedOut { operation, .. }
			| ParanoidCause::CommitTimedOut { operation, .. } => Some(*operation),
			_ => None,
		}
	}

	/// Returns the configured timeout duration when a bounded database operation timed out.
	pub fn timeout_duration(&self) -> Option<Duration> {
		match self.primary_cause() {
			ParanoidCause::OperationTimedOut { timeout, .. }
			| ParanoidCause::CommitTimedOut { timeout, .. } => Some(*timeout),
			_ => None,
		}
	}

	/// Worker polling, heartbeats and maintenance can retry transient failures and timeouts.
	/// These steps can be repeated even if the last attempt committed.
	pub(crate) fn permits_worker_retry(&self) -> bool {
		match self.cause.as_ref() {
			ParanoidCause::Timeout { .. }
			| ParanoidCause::OperationTimedOut { .. }
			| ParanoidCause::CommitTimedOut { .. } => true,
			ParanoidCause::Database(db) => db.permits_worker_retry(),
			ParanoidCause::RollbackFailed {
				operation_error,
				rollback_error,
			} => operation_error.permits_worker_retry() && rollback_error.permits_worker_retry(),
			_ => false,
		}
	}

	pub(crate) fn summary_message(&self) -> Cow<'_, str> {
		match self.cause.as_ref() {
			ParanoidCause::Database(error) => Cow::Owned(error.to_string()),
			ParanoidCause::RollbackFailed { .. } => {
				Cow::Borrowed("operation failed and transaction rollback also failed")
			}
			ParanoidCause::RuntimeStopped => Cow::Borrowed("runtime has stopped"),
			ParanoidCause::OperationTimedOut { operation, timeout } => Cow::Owned(format!(
				"database operation {operation} timed out after {timeout:?}"
			)),
			ParanoidCause::CommitTimedOut { operation, timeout } => Cow::Owned(format!(
				"database operation {operation} timed out during commit after {timeout:?}"
			)),
			ParanoidCause::UnsupportedFormatVersion { message, .. }
			| ParanoidCause::NotFound { message }
			| ParanoidCause::Conflict { message }
			| ParanoidCause::ClaimLost { message }
			| ParanoidCause::ConfigMismatch { message }
			| ParanoidCause::Overflow { message, .. }
			| ParanoidCause::Timeout { message, .. }
			| ParanoidCause::WaitingForOldInstances { message }
			| ParanoidCause::PreconditionFailed { message }
			| ParanoidCause::InvalidState { message, .. }
			| ParanoidCause::Internal { message, .. }
			| ParanoidCause::Multiple { message, .. } => Cow::Borrowed(message.as_ref()),
			ParanoidCause::InvalidInput(error) => Cow::Borrowed(error.message()),
			ParanoidCause::DedupeKeyHeld { .. } => {
				Cow::Borrowed("another active job holds this dedupe key")
			}
			ParanoidCause::Codec {
				undecodable_sequence: Some(sequence),
				..
			} => Cow::Owned(format!(
				"topic event at sequence {sequence} could not be decoded"
			)),
			ParanoidCause::Codec { .. } => Cow::Borrowed("payload codec failed"),
			ParanoidCause::Encryption(_) => Cow::Borrowed("authenticated encryption failed"),
			ParanoidCause::Decryption(_) => Cow::Borrowed("authenticated decryption failed"),
			ParanoidCause::QueuePaused => Cow::Borrowed("the queue is paused"),
			ParanoidCause::TaskPaused => Cow::Borrowed("the task is paused"),
			ParanoidCause::CleanupBatch { source, .. } => source.summary_message(),
		}
	}
}

impl TransactionFailure for ParanoidError {
	fn from_database_error(error: DatabaseError) -> Self {
		if error.commit_outcome_is_unknown() || error.rollback_error().is_some() {
			return Self::database(error);
		}
		if error.sql_state() == Some(&PgSqlState::CheckViolation)
			&& error
				.constraint()
				.is_some_and(|name| name.starts_with(c::FORMAT_FENCE_CONSTRAINT_PREFIX))
		{
			return Self::fenced_by_newer_format_version();
		}
		if error.sql_state() == Some(&PgSqlState::UniqueViolation)
			&& error.constraint() == Some(c::INDEX_PARANOID_QUEUE_JOBS_ACTIVE_DEDUPE)
		{
			return Self::dedupe_key_held(true);
		}
		Self::database(error)
	}

	fn from_rollback_failure(operation_error: Self, rollback_error: DatabaseError) -> Self {
		Self::new(ParanoidCause::RollbackFailed {
			operation_error: Box::new(operation_error),
			rollback_error,
		})
	}

	fn involves_database_failure(&self) -> bool {
		match self.cause.as_ref() {
			ParanoidCause::Database(_) | ParanoidCause::RollbackFailed { .. } => true,
			ParanoidCause::UnsupportedFormatVersion { from_fence, .. } => *from_fence,
			ParanoidCause::DedupeKeyHeld { from_constraint } => *from_constraint,
			ParanoidCause::CleanupBatch { source, .. } => source.involves_database_failure(),
			ParanoidCause::Multiple { errors, .. } => {
				errors.iter().any(Self::involves_database_failure)
			}
			_ => false,
		}
	}
}

impl BoundedTransactionFailure for ParanoidError {
	fn from_operation_timeout(operation_label: &'static str, timeout: Duration) -> Self {
		Self::operation_timed_out(operation_label, timeout)
	}

	fn from_commit_timeout(operation_label: &'static str, timeout: Duration) -> Self {
		Self::commit_timed_out(operation_label, timeout)
	}

	fn is_query_canceled(&self) -> bool {
		self.database_error()
			.is_some_and(|error| error.retry() == RetryClassification::QueryCanceled)
	}
}

impl From<DatabaseError> for ParanoidError {
	fn from(error: DatabaseError) -> Self {
		Self::from_database_error(error)
	}
}

impl From<InvalidInputError> for ParanoidError {
	fn from(error: InvalidInputError) -> Self {
		Self::new(ParanoidCause::InvalidInput(error))
	}
}

impl From<EncryptError> for ParanoidError {
	fn from(error: EncryptError) -> Self {
		Self::encryption(error)
	}
}

impl From<DecryptError> for ParanoidError {
	fn from(error: DecryptError) -> Self {
		Self::decryption(error)
	}
}

impl fmt::Display for ParanoidError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str(&self.summary_message())
	}
}

impl fmt::Debug for ParanoidError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		let mut debug = formatter.debug_struct("ParanoidError");
		debug.field("kind", &self.kind());
		debug.field("message", &self.summary_message());
		if let Some(sequence) = self.undecodable_sequence() {
			debug.field("undecodable_sequence", &sequence);
		}
		if let Some(index) = self.input_index() {
			debug.field("input_index", &index);
		}
		let related = self.related_errors();
		if !related.is_empty() {
			debug.field("related_errors", &related);
		}
		debug.finish_non_exhaustive()
	}
}

impl StdError for ParanoidError {
	fn source(&self) -> Option<&(dyn StdError + 'static)> {
		match self.cause.as_ref() {
			ParanoidCause::Database(error) => Some(error),
			ParanoidCause::RollbackFailed {
				operation_error,
				rollback_error,
			} => {
				if operation_error.database_error().is_some() {
					Some(operation_error.as_ref())
				} else {
					Some(rollback_error)
				}
			}
			ParanoidCause::InvalidInput(error) => Some(error),
			ParanoidCause::Codec { error, .. } => Some(error.as_ref()),
			ParanoidCause::Encryption(error) => Some(error),
			ParanoidCause::Decryption(error) => Some(error),
			ParanoidCause::Internal { source, .. } => source
				.as_deref()
				.map(|err| err as &(dyn StdError + 'static)),
			ParanoidCause::CleanupBatch { source, .. } => Some(source.as_ref()),
			ParanoidCause::Multiple { errors, .. } => {
				errors.first().map(|err| err as &(dyn StdError + 'static))
			}
			ParanoidCause::RuntimeStopped
			| ParanoidCause::UnsupportedFormatVersion { .. }
			| ParanoidCause::NotFound { .. }
			| ParanoidCause::Conflict { .. }
			| ParanoidCause::DedupeKeyHeld { .. }
			| ParanoidCause::ClaimLost { .. }
			| ParanoidCause::ConfigMismatch { .. }
			| ParanoidCause::Overflow { .. }
			| ParanoidCause::Timeout { .. }
			| ParanoidCause::OperationTimedOut { .. }
			| ParanoidCause::CommitTimedOut { .. }
			| ParanoidCause::QueuePaused
			| ParanoidCause::TaskPaused
			| ParanoidCause::WaitingForOldInstances { .. }
			| ParanoidCause::PreconditionFailed { .. }
			| ParanoidCause::InvalidState { .. } => None,
		}
	}
}

/// Failure returned by a Paranoid operation that executes a caller-supplied task or mutation
/// callback returning error `E`.
///
/// Formatting omits keys, values, plaintext, ciphertext, and callback error details; when
/// `E: std::error::Error`, [`std::error::Error::source`] exposes the underlying error once.
pub enum TaskError<E> {
	/// The caller's task or mutation callback returned `error`.
	Task {
		/// The error returned by the caller's closure.
		error: E,
		/// Release result when the failure ended a claimed task or machine
		/// reservation. Absent when the run did not attempt to release a claim.
		release: Option<TaskClaimRelease>,
		/// Secondary rollback failure when the callback failed inside a pool-owned transaction
		/// and rolling back that transaction also failed.
		rollback_error: Option<DatabaseError>,
	},
	/// The held claim or leadership was lost before the operation finished.
	ClaimLost,
	/// A Paranoid storage, runtime, codec, encryption, validation, or database error occurred.
	Paranoid(ParanoidError),
}

impl<E> TaskError<E> {
	/// Transform the application error while preserving every storage and
	/// claim outcome, including any failure to roll back the callback.
	pub fn map_task<F>(self, transform: impl FnOnce(E) -> F) -> TaskError<F> {
		match self {
			Self::Task {
				error,
				release,
				rollback_error,
			} => TaskError::Task {
				error: transform(error),
				release,
				rollback_error,
			},
			Self::ClaimLost => TaskError::ClaimLost,
			Self::Paranoid(error) => TaskError::Paranoid(error),
		}
	}

	/// Constructs a callback failure without a claim release status or rollback error.
	pub fn callback(error: E) -> Self {
		Self::Task {
			error,
			release: None,
			rollback_error: None,
		}
	}

	/// Constructs a task failure ending a claimed run with `release`.
	pub(crate) fn task_with_release(error: E, release: TaskClaimRelease) -> Self {
		Self::Task {
			error,
			release: Some(release),
			rollback_error: None,
		}
	}

	/// Returns the failure category.
	pub fn kind(&self) -> ParanoidErrorKind {
		if self.commit_outcome_is_unknown() {
			return ParanoidErrorKind::CommitOutcomeUnknown;
		}
		match self {
			Self::Task { .. } => ParanoidErrorKind::Callback,
			Self::ClaimLost => ParanoidErrorKind::ClaimLost,
			Self::Paranoid(error) => error.kind(),
		}
	}

	/// Returns a reference to the caller's task or callback error, if this failure came from it.
	pub fn task_error(&self) -> Option<&E> {
		match self {
			Self::Task { error, .. } => Some(error),
			Self::ClaimLost | Self::Paranoid(_) => None,
		}
	}

	/// Consumes `self` and returns the caller's task or callback error, if this failure came from
	/// it.
	pub fn into_task_error(self) -> Option<E> {
		match self {
			Self::Task { error, .. } => Some(error),
			Self::ClaimLost | Self::Paranoid(_) => None,
		}
	}

	/// Returns the claim release confirmation when this error terminated a claimed task run.
	pub fn release(&self) -> Option<ClaimRelease> {
		match self {
			Self::Task { release, .. } => release.as_ref().map(TaskClaimRelease::status),
			Self::ClaimLost | Self::Paranoid(_) => None,
		}
	}

	/// A failure releasing a claim after the application callback failed.
	pub fn release_error(&self) -> Option<&ParanoidError> {
		match self {
			Self::Task {
				release: Some(TaskClaimRelease::Failed(error)),
				..
			} => Some(error),
			_ => None,
		}
	}

	/// Returns the inner [`ParanoidError`] when the failure did not originate from the caller's
	/// closure.
	pub fn paranoid_error(&self) -> Option<&ParanoidError> {
		match self {
			Self::Paranoid(error) => Some(error),
			Self::Task { .. } | Self::ClaimLost => None,
		}
	}

	/// Returns the underlying database error when a database statement, connection, or rollback
	/// failed.
	pub fn database_error(&self) -> Option<&DatabaseError> {
		match self {
			Self::Task { rollback_error, .. } => rollback_error
				.as_ref()
				.or_else(|| self.release_error().and_then(ParanoidError::database_error)),
			Self::ClaimLost => None,
			Self::Paranoid(error) => error.database_error(),
		}
	}

	/// Returns whether a transaction's `COMMIT` failed or timed out with an unknown outcome.
	pub fn commit_outcome_is_unknown(&self) -> bool {
		match self {
			Self::Task { rollback_error, .. } => {
				rollback_error
					.as_ref()
					.is_some_and(DatabaseError::commit_outcome_is_unknown)
					|| self
						.release_error()
						.is_some_and(ParanoidError::commit_outcome_is_unknown)
			}
			Self::ClaimLost => false,
			Self::Paranoid(error) => error.commit_outcome_is_unknown(),
		}
	}

	/// Whether every failure is a transient database failure with a known commit outcome.
	/// The caller's own callback failures are never classified as transient by Paranoid.
	pub fn is_transient(&self) -> bool {
		self.paranoid_error()
			.is_some_and(ParanoidError::is_transient)
	}

	/// A secondary rollback failure after a callback, operation or commit failed.
	pub fn rollback_error(&self) -> Option<&DatabaseError> {
		match self {
			Self::Task { rollback_error, .. } => rollback_error
				.as_ref()
				.or_else(|| self.release_error().and_then(ParanoidError::rollback_error)),
			Self::ClaimLost => None,
			Self::Paranoid(error) => error.rollback_error(),
		}
	}

	/// Returns the typed versioned-state codec error when [`kind`](Self::kind) is
	/// [`ParanoidErrorKind::Codec`] and the codec error type matches `C`.
	pub fn codec_error<C: StdError + Send + Sync + 'static>(&self) -> Option<&StateSchemaError<C>> {
		self.paranoid_error().and_then(ParanoidError::codec_error)
	}

	/// Returns whether this error carries an underlying versioned-state codec failure.
	pub fn has_codec_error(&self) -> bool {
		self.paranoid_error()
			.is_some_and(ParanoidError::has_codec_error)
	}

	/// Returns the encryption error when [`kind`](Self::kind) is [`ParanoidErrorKind::Encryption`].
	pub fn encryption_error(&self) -> Option<&EncryptError> {
		self.paranoid_error()
			.and_then(ParanoidError::encryption_error)
	}

	/// Returns the decryption error when [`kind`](Self::kind) is [`ParanoidErrorKind::Decryption`].
	pub fn decryption_error(&self) -> Option<&DecryptError> {
		self.paranoid_error()
			.and_then(ParanoidError::decryption_error)
	}

	/// Returns the record identity associated with this failure, when identified.
	pub fn record_identity(&self) -> Option<&RecordIdentity> {
		self.paranoid_error()
			.and_then(ParanoidError::record_identity)
	}

	/// Returns the 0-based input position within a batch or slot request, when identified.
	pub fn input_index(&self) -> Option<usize> {
		self.paranoid_error().and_then(ParanoidError::input_index)
	}
}

impl<E> TransactionFailure for TaskError<E> {
	fn from_database_error(error: DatabaseError) -> Self {
		Self::Paranoid(ParanoidError::from_database_error(error))
	}

	fn from_rollback_failure(operation_error: Self, rollback_error: DatabaseError) -> Self {
		match operation_error {
			Self::Task {
				error,
				release,
				rollback_error: existing,
			} => Self::Task {
				error,
				release,
				rollback_error: existing.or(Some(rollback_error)),
			},
			Self::ClaimLost => Self::Paranoid(ParanoidError::from_rollback_failure(
				ParanoidError::claim_lost("claim authority was lost"),
				rollback_error,
			)),
			Self::Paranoid(inner) => {
				Self::Paranoid(ParanoidError::from_rollback_failure(inner, rollback_error))
			}
		}
	}

	fn involves_database_failure(&self) -> bool {
		match self {
			Self::Task { rollback_error, .. } => {
				rollback_error.is_some()
					|| self
						.release_error()
						.is_some_and(ParanoidError::involves_database_failure)
			}
			Self::ClaimLost => false,
			Self::Paranoid(error) => error.involves_database_failure(),
		}
	}
}

impl<E> BoundedTransactionFailure for TaskError<E> {
	fn from_operation_timeout(operation_label: &'static str, timeout: Duration) -> Self {
		Self::Paranoid(ParanoidError::from_operation_timeout(
			operation_label,
			timeout,
		))
	}

	fn from_commit_timeout(operation_label: &'static str, timeout: Duration) -> Self {
		Self::Paranoid(ParanoidError::from_commit_timeout(operation_label, timeout))
	}

	fn is_query_canceled(&self) -> bool {
		self.paranoid_error()
			.is_some_and(ParanoidError::is_query_canceled)
	}
}

impl<E> From<ParanoidError> for TaskError<E> {
	fn from(error: ParanoidError) -> Self {
		Self::Paranoid(error)
	}
}

impl<E> From<DatabaseError> for TaskError<E> {
	fn from(error: DatabaseError) -> Self {
		Self::Paranoid(ParanoidError::from(error))
	}
}

impl<E> From<InvalidInputError> for TaskError<E> {
	fn from(error: InvalidInputError) -> Self {
		Self::Paranoid(ParanoidError::from(error))
	}
}

impl<E> From<EncryptError> for TaskError<E> {
	fn from(error: EncryptError) -> Self {
		Self::Paranoid(ParanoidError::from(error))
	}
}

impl<E> From<DecryptError> for TaskError<E> {
	fn from(error: DecryptError) -> Self {
		Self::Paranoid(ParanoidError::from(error))
	}
}

impl<E> fmt::Display for TaskError<E> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Task { .. } => formatter.write_str("task failed"),
			Self::ClaimLost => formatter.write_str("claim authority was lost"),
			Self::Paranoid(error) => fmt::Display::fmt(error, formatter),
		}
	}
}

impl<E> fmt::Debug for TaskError<E> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		let mut debug = formatter.debug_struct("TaskError");
		debug.field("kind", &self.kind());
		if let Some(release) = self.release() {
			debug.field("release", &release);
		}
		if let Self::Paranoid(error) = self {
			debug.field("paranoid", error);
		}
		debug.finish_non_exhaustive()
	}
}

impl<E: StdError + 'static> StdError for TaskError<E> {
	fn source(&self) -> Option<&(dyn StdError + 'static)> {
		match self {
			Self::Task { error, .. } => Some(error),
			Self::ClaimLost => None,
			Self::Paranoid(error) => Some(error),
		}
	}
}
