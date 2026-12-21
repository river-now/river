//! One provisional operation, independent of who owns its transaction or retries it.

use crate::coherence::{
	CoherentCounters, CoherentMachines, CoherentOperations, CoherentRecords, PgCoherence,
	SqlDependencyKey, TrackedRead,
};
use crate::contract::constants as c;
use crate::db::pool::SavepointDisposition;
use crate::db::{BorrowedTx, BorrowedWriteTx, FromRow, PortableQuery, Tx, Write};
use crate::fleet::{CounterKey, PgCounter};
use crate::kv::PgRecords;
use crate::machine::{Operation, PgMachine, PgOperation};
use crate::{AttemptDecision, ParanoidError, TaskError, WakeHints};
use primitives_rs::coherence::ReadCollector;
use primitives_rs::state_machine::Machine;
use std::fmt;

/// A provisional decision or an execution error before the enclosing
/// transaction commits. A block and a refusal are both successful executions.
pub type AttemptResult<T, R, E> = Result<AttemptDecision<T, R>, TaskError<E>>;

/// The owner's result after releasing the attempt's rollback scope.
/// A successful attempt still depends on the outer transaction committing.
#[must_use]
pub enum AttemptOutcome<T, R> {
	/// The operation's effects remain in the transaction.
	Succeeded(T),
	/// The operation permanently declined and its effects were discarded.
	Rejected(R),
	/// No alternative succeeded. All effects of this attempt were discarded.
	Blocked {
		/// Bounded observations from every visited branch. Missing observations
		/// or a missing portable checkpoint require a timed retry.
		hints: Option<WakeHints>,
	},
}

impl<T: fmt::Debug, R: fmt::Debug> fmt::Debug for AttemptOutcome<T, R> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Succeeded(value) => formatter.debug_tuple("Succeeded").field(value).finish(),
			Self::Rejected(reason) => formatter.debug_tuple("Rejected").field(reason).finish(),
			Self::Blocked { hints } => formatter
				.debug_struct("Blocked")
				.field(
					"observations",
					&hints.as_ref().map(|hints| hints.keys().len()),
				)
				.finish(),
		}
	}
}

/// Run one database operation on a borrowed transaction. Requires no
/// coherence source. Use [`PgCoherence::attempt`] to collect retry hints.
///
/// Keep external effects outside this callback. Only [`AttemptDecision::Succeeded`]
/// preserves provisional writes. Return [`TaskError::callback`] for an application
/// execution error. Dropping the future during work prevents a partial commit.
/// The owner chooses whether to retry, record a final decision or commit.
///
/// Use conditional writes, locks or equivalent validation for every precondition
/// that must hold through commit. A block or rejection describes this attempt
/// alone. Rollback can release locks before the owner's transaction ends.
pub async fn attempt<T, R, E>(
	mut tx: impl BorrowedWriteTx<'_>,
	work_fn: impl AsyncFnOnce(Attempt<'_, '_>) -> AttemptResult<T, R, E>,
) -> Result<AttemptOutcome<T, R>, TaskError<E>> {
	run(tx.reborrow().0, None, work_fn).await
}

impl PgCoherence {
	/// Like [`crate::attempt()`], with a shared hints-only collector created
	/// before the first read. The transaction must belong to this installation.
	/// No read performed here can certify a committed or reusable result.
	pub async fn attempt<T, R, E>(
		&self,
		mut tx: impl BorrowedWriteTx<'_>,
		work_fn: impl AsyncFnOnce(Attempt<'_, '_>) -> AttemptResult<T, R, E>,
	) -> Result<AttemptOutcome<T, R>, TaskError<E>> {
		run(tx.reborrow().0, Some(self), work_fn).await
	}
}

/// A single borrow for ordinary application SQL, typed Paranoid operations
/// and rollback-safe alternatives. Pass `&mut Attempt<'_, '_>` to each domain
/// function so they all contribute to the same attempt.
///
/// A durable wait can persist dependency identities and deadlines as visible
/// scheduling metadata. Keep secrets out of record keys, counter keys, machine
/// identities and SQL dependency keys. Up to 256 distinct keys totaling 64 KiB
/// can prompt an early check. Overflow discards the keys and forces a timed
/// attempt, still bounded by any known source-clock expiry.
pub struct Attempt<'step, 'tx> {
	pub(crate) tx: &'step mut Tx<'tx, Write>,
	observations: &'step mut Observations,
	retry: RetryOwner,
}

#[derive(Clone, Copy)]
enum RetryOwner {
	Caller,
	Worker { started_at_micros: i64 },
}

enum Observations {
	Timed(Option<i64>),
	Tracked {
		source: PgCoherence,
		reads: ReadCollector,
	},
}

impl Observations {
	fn hints(&self) -> Option<WakeHints> {
		match self {
			Self::Timed(expiry) => expiry.map(WakeHints::at_source_micros),
			Self::Tracked { reads, .. } => reads.wake_hints(),
		}
	}
}

impl<'tx> Attempt<'_, 'tx> {
	pub(crate) fn for_waitable(self, started_at_micros: i64) -> Self {
		Self {
			retry: RetryOwner::Worker { started_at_micros },
			..self
		}
	}

	/// Lend the transaction to any SQL or Paranoid operation. The operation
	/// can observe undeclared state, so a later block requires a timed retry.
	/// Use [`Self::observe_sql`] for SQL with complete dependency declarations.
	pub fn tx(&mut self) -> BorrowedTx<'_, 'tx> {
		self.require_recheck();
		BorrowedTx(self.tx)
	}

	/// A condition outside tracked sources can change. Retain available
	/// wakeup keys but require an actual retry on a finite schedule.
	pub fn require_recheck(&mut self) {
		if let Observations::Tracked { reads, .. } = self.observations {
			reads.local_only();
		}
	}

	/// Require another attempt by this exclusive database-clock deadline
	/// (Unix microseconds). Standalone attempts report the earliest expiry.
	/// A durable worker requires a timed retry for deadlines already elapsed
	/// at the start of work. The earliest deadline still live at that point
	/// bounds the retry, even if it passes while the attempt runs.
	pub fn expire_at_source_micros(&mut self, unix_micros: i64) {
		if let RetryOwner::Worker { started_at_micros } = self.retry
			&& unix_micros <= started_at_micros
		{
			// Filter each explicit deadline before merging alternatives. A
			// stale input must neither trigger a loop nor hide a live expiry.
			self.require_recheck();
			return;
		}
		match self.observations {
			Observations::Timed(expiry) => {
				*expiry = Some(expiry.map_or(unix_micros, |earlier| earlier.min(unix_micros)));
			}
			Observations::Tracked { reads, .. } => reads.expire_at_source_micros(unix_micros),
		}
	}

	fn tracked(
		&mut self,
	) -> Result<(BorrowedTx<'_, 'tx>, &PgCoherence, &ReadCollector), ParanoidError> {
		let Observations::Tracked { source, reads } = self.observations else {
			return Err(ParanoidError::precondition_failed(
				"tracked observations require a coherence source",
			));
		};
		Ok((BorrowedTx(self.tx), source, reads))
	}

	/// Track a value, its absence, or a range in a registered collection.
	pub fn records<Kind: Clone>(
		&mut self,
		records: &CoherentRecords<Kind>,
	) -> Result<TrackedRead<PgRecords<Kind>, BorrowedTx<'_, 'tx>>, ParanoidError> {
		let (tx, _, reads) = self.tracked()?;
		records.reading_from(tx, reads)
	}

	/// Track the value or absence of a counter.
	pub fn counter(
		&mut self,
		counters: &CoherentCounters,
		key: CounterKey,
	) -> Result<TrackedRead<PgCounter, BorrowedTx<'_, 'tx>>, ParanoidError> {
		let (tx, _, reads) = self.tracked()?;
		counters.reading_from(tx, key, reads)
	}

	/// Track machine snapshots in this transaction.
	pub fn machines<M: Machine, C>(
		&mut self,
		machines: &CoherentMachines<M, C>,
	) -> Result<TrackedRead<PgMachine<M, C>, BorrowedTx<'_, 'tx>>, ParanoidError> {
		let (tx, _, reads) = self.tracked()?;
		machines.reading_from(tx, reads)
	}

	/// Track the status or absence of an authorized standalone operation.
	pub fn operations<O: Operation, C>(
		&mut self,
		operations: &CoherentOperations<O, C>,
	) -> Result<TrackedRead<PgOperation<O, C>, BorrowedTx<'_, 'tx>>, ParanoidError> {
		let (tx, _, reads) = self.tracked()?;
		operations.reading_from(tx, reads)
	}

	/// Read a bounded SQL result with the same dependencies as
	/// [`PgCoherence::read_sql`], including all absences and ranges.
	pub async fn read_sql<Row: FromRow>(
		&mut self,
		dependencies: &[SqlDependencyKey],
		query: PortableQuery,
	) -> Result<Vec<Row>, ParanoidError> {
		self.observe_sql(dependencies, async |tx| Ok(query.fetch_all_as(tx).await?))
			.await
	}

	/// Bind a declared set of SQL observations to this operation, including
	/// predicates of conditional updates. Declare every value, absence and
	/// range that can affect the result. As with ordinary SQL, call
	/// [`PgCoherence::touch`] on every affected dependency when writing.
	pub async fn observe_sql<T>(
		&mut self,
		dependencies: &[SqlDependencyKey],
		work_fn: impl AsyncFnOnce(BorrowedTx<'_, '_>) -> Result<T, ParanoidError>,
	) -> Result<T, ParanoidError> {
		let (tx, source, reads) = self.tracked()?;
		let pending = reads.pending();
		source.record_sql_dependencies(reads, dependencies)?;
		let result = work_fn(tx).await?;
		pending.complete();
		Ok(result)
	}

	/// Try the second operation only if the first blocks. Rejection or an
	/// execution error returns immediately. Each alternative has its own
	/// rollback scope. An unsuccessful branch releases any locks acquired
	/// there, so preserve or recheck required conditions outside that branch.
	/// Propagate the returned decision to the owner.
	pub async fn or_else<T, R, E>(
		&mut self,
		first_fn: impl AsyncFnOnce(Attempt<'_, '_>) -> AttemptResult<T, R, E>,
		second_fn: impl AsyncFnOnce(Attempt<'_, '_>) -> AttemptResult<T, R, E>,
	) -> AttemptResult<T, R, E> {
		match self.branch(first_fn).await? {
			AttemptDecision::Blocked => self.branch(second_fn).await,
			decision => Ok(decision),
		}
	}

	async fn branch<T, R, E>(
		&mut self,
		work_fn: impl AsyncFnOnce(Attempt<'_, '_>) -> AttemptResult<T, R, E>,
	) -> AttemptResult<T, R, E> {
		let observations = &mut *self.observations;
		let retry = self.retry;
		self.tx
			.managed_savepoint(
				c::ATTEMPT_LABEL,
				async |tx| {
					work_fn(Attempt {
						tx,
						observations,
						retry,
					})
					.await
				},
				|decision| match decision {
					AttemptDecision::Succeeded(_) => SavepointDisposition::Keep,
					_ => SavepointDisposition::Revert,
				},
			)
			.await
	}
}

pub(crate) async fn run<T, R, E>(
	tx: &mut Tx<'_, Write>,
	source: Option<&PgCoherence>,
	work_fn: impl AsyncFnOnce(Attempt<'_, '_>) -> AttemptResult<T, R, E>,
) -> Result<AttemptOutcome<T, R>, TaskError<E>> {
	tx.check_ready_for_operation(c::ATTEMPT_LABEL)?;
	let _work = source
		.map(|source| source.context().lifecycle.enter_database_work::<Write>(&tx))
		.transpose()?;
	let mut observations = source.map_or(Observations::Timed(None), |source| {
		let reads = source.source().collect();
		reads.hints_only();
		Observations::Tracked {
			source: source.clone(),
			reads,
		}
	});
	tx.managed_savepoint(
		c::ATTEMPT_LABEL,
		async |tx| {
			if let Some(source) = source {
				source.context().admit(tx).await?;
			}
			let decision = work_fn(Attempt {
				tx,
				observations: &mut observations,
				retry: RetryOwner::Caller,
			})
			.await?;
			Ok(match decision {
				AttemptDecision::Succeeded(value) => AttemptOutcome::Succeeded(value),
				AttemptDecision::Rejected(reason) => AttemptOutcome::Rejected(reason),
				AttemptDecision::Blocked => AttemptOutcome::Blocked {
					hints: observations.hints(),
				},
			})
		},
		|result| match result {
			AttemptOutcome::Succeeded(_) => SavepointDisposition::Keep,
			_ => SavepointDisposition::Revert,
		},
	)
	.await
}
