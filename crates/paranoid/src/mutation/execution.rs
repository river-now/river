//! Writers hold a shared key lock through commit. The fence closes admission
//! without waiting for them. An exclusive lock in a different transaction
//! then proves they all drained.
//! Always use a new statement after a wait to see prior commits.
use super::codec::{Binding, EncodedPayload, Identity};
use super::*;
use crate::db::audited_sql::{PgClockMicrosSql, PgStatementMicrosSql};
use crate::db::pool::SavepointDisposition;
use primitives_rs::id::time_sortable::SortableId;

struct ActiveWindowWriter {
	installation_id: SortableId,
	window_id: i64,
}

enum Window {
	Open,
	CommitPhaseChange,
	Draining,
	Recovering,
	Expired,
}
enum Request<'a, T> {
	Execute(&'a T),
	Recover(Recovery),
}

#[derive(Clone, Copy)]
enum Recovery {
	Lookup,
	Close,
	WaitForDrain,
}

enum Progress<T> {
	Reserved { limits: (i64, i64) },
	CommitPhaseChange,
	WaitForDrain,
	Complete(MutationResult<T>),
}

enum SlotAccounting {
	Counted,
	Full,
}

enum Issuance {
	Issued(SubmissionWindow),
	RetryWithAllocationLock,
	AtCapacity,
}

enum Stored {
	Expired,
	Missing,
	Closed,
	Recorded(Receipt),
}
pub(super) struct Receipt {
	pub decision: i16,
	pub command_version: i32,
	pub command: Vec<u8>,
	pub outcome_version: i32,
	pub outcome: Vec<u8>,
	pub key_tag: Vec<u8>,
}

impl<M: Mutation, C> PgMutation<M, C> {
	/// Issue a reusable, caller-bound token. An authorized private read may
	/// include it. No per-action storage is allocated by this call.
	pub async fn issue_window(
		&self,
		caller: &M::Caller,
	) -> Result<SubmissionWindow, TaskError<M::Error>> {
		let operation = &self.inner;
		let _work = operation.work()?;
		let label = c::MUTATION_ISSUE_LABEL;
		let scope = operation.scope(caller)?;
		// If the reusable window filled during authorization, release any
		// application locks before acquiring the allocation lock and checking
		// access again. The second transaction can always allocate or refuse.
		for admission in [Admission::Execution, Admission::ReserveCapacity] {
			let result = operation
				.ctx
				.write(&operation.ctx.app_pool, label, async |tx| {
					operation
						.window_for_issue(tx, admission, caller, &scope)
						.await
				})
				.await?;
			match result {
				Issuance::Issued(window) => return Ok(window),
				Issuance::RetryWithAllocationLock => continue,
				Issuance::AtCapacity => break,
			}
		}
		// At capacity, commit any fences before reporting the refusal. A
		// subsequent clock correction must not admit work on a retired window.
		Err(ParanoidError::precondition_failed("mutation window capacity exhausted").into())
	}
}

impl<M: MutationPolicy, C, Role> Registered<M, C, Role> {
	async fn authorize(
		&self,
		tx: &mut Tx<'_, Write>,
		caller: &M::Caller,
		access: MutationAccess<'_, M::Command>,
	) -> Result<(), TaskError<M::Error>> {
		self.policy
			.authorize(caller, access, LockingReadTx(tx))
			.await
			.map_err(TaskError::callback)
	}
}
impl<M: Mutation, C> Registered<M, C> {
	async fn window_for_issue(
		&self,
		tx: &mut Tx<'_, Write>,
		admission: Admission,
		caller: &M::Caller,
		scope: &[u8],
	) -> Result<Issuance, TaskError<M::Error>> {
		let label = c::MUTATION_ISSUE_LABEL;
		let mut active = self.admit(tx, label, admission).await?;
		let kind = self.kind.as_bytes();
		let current = |active: &MutationContract| {
			let sql = audited_sql!(
				"SELECT id FROM {windows} WHERE used OPERATOR(pg_catalog.<) capacity AND kind OPERATOR(pg_catalog.=) $1 AND behavior OPERATOR(pg_catalog.=) $2 \
			 AND token_key OPERATOR(pg_catalog.=) $3 AND phase OPERATOR(pg_catalog.=) {open} AND deadline OPERATOR(pg_catalog.>) {clock} \
			 ORDER BY id DESC LIMIT 1",
				windows = &self.storage.windows,
				open = &c::MUTATION_OPEN,
				clock = &PgClockMicrosSql
			);
			owned_portable_query(sql)
				.bind_validated(kind)
				.bind_validated(i64::from(active.behavior))
				.bind_validated(active.writer_key.tag.as_slice())
		};
		let mut allocating = matches!(admission, Admission::ReserveCapacity);
		if !allocating
			&& tx
				.fetch_optional_scalar::<i64>(label, current(&active))
				.await?
				.is_none()
		{
			// A promotion may commit while we wait for the allocation lock.
			// Read membership and the active contract under that same lock.
			active = self.admit(tx, label, Admission::ReserveCapacity).await?;
			allocating = true;
		}
		// An admitted writer may hold the rows authorization needs and
		// still need to finish its accounting. Lock no counters before this.
		self.ctx.lifecycle.admit_callback(tx);
		self.authorize(tx, caller, MutationAccess::IssueWindow)
			.await?;
		// A fresh statement sees a concurrent allocation and any deadline
		// crossed while authorization waited on application locks.
		if let Some(id) = tx
			.fetch_optional_scalar::<i64>(label, current(&active))
			.await?
		{
			return Ok(Issuance::Issued(self.issue(scope, &active, id)?));
		}
		if !allocating {
			return Ok(Issuance::RetryWithAllocationLock);
		}
		self.fence_due_windows(tx, label).await?;
		let sql = audited_sql!(
			"INSERT INTO {windows}(kind,behavior,token_key,phase,deadline,recovery_micros,capacity,command_bytes,outcome_bytes) \
			 SELECT $1,$2,$3,{open},{clock} OPERATOR(pg_catalog.+) $4,$5,$6,$8,$9 \
			 WHERE (SELECT pg_catalog.count(*) FROM {windows} WHERE kind OPERATOR(pg_catalog.=) $1) OPERATOR(pg_catalog.<) $7 RETURNING id",
			windows = &self.storage.windows,
			open = &c::MUTATION_OPEN,
			clock = &PgClockMicrosSql
		);
		let window = tx
			.fetch_optional_scalar::<i64>(
				label,
				owned_portable_query(sql)
					.bind_validated(kind)
					.bind_validated(i64::from(active.behavior))
					.bind_validated(active.writer_key.tag.as_slice())
					.bind_validated(active.submission_micros)
					.bind_validated(active.recovery_micros)
					.bind_validated(i64::from(active.action_capacity))
					.bind_validated(i64::from(active.window_capacity))
					.bind_validated(i64::from(active.command_bytes))
					.bind_validated(i64::from(active.outcome_bytes)),
			)
			.await?;
		match window {
			Some(id) => Ok(Issuance::Issued(self.issue(scope, &active, id)?)),
			None => Ok(Issuance::AtCapacity),
		}
	}

	pub(super) async fn fence_due_windows(
		&self,
		tx: &mut Tx<'_, Write>,
		label: &'static str,
	) -> Result<(), ParanoidError> {
		let kind = self.kind.as_bytes();
		let close_due = audited_sql!(
			"UPDATE {windows} SET phase={draining} WHERE kind OPERATOR(pg_catalog.=) $1 AND phase OPERATOR(pg_catalog.=) {open} \
			AND (deadline OPERATOR(pg_catalog.<=) {clock} OR used OPERATOR(pg_catalog.=) capacity)",
			windows = &self.storage.windows,
			draining = &c::MUTATION_DRAINING,
			open = &c::MUTATION_OPEN,
			clock = &PgStatementMicrosSql
		);
		tx.exec(label, owned_portable_query(close_due).bind_validated(kind))
			.await?;
		Ok(())
	}
}
impl<M: MutationPolicy, C, Role> Registered<M, C, Role> {
	async fn observe(
		&self,
		tx: &mut Tx<'_, Write>,
		label: &'static str,
		id: &Identity,
	) -> Result<Window, ParanoidError> {
		let sql = audited_sql!(
			"SELECT phase,deadline,used OPERATOR(pg_catalog.>=) capacity,{clock} FROM {windows} \
			WHERE id OPERATOR(pg_catalog.=) $1 AND kind OPERATOR(pg_catalog.=) $2 AND behavior OPERATOR(pg_catalog.=) $3",
			windows = &self.storage.windows,
			clock = &PgStatementMicrosSql
		);
		let Some((phase, deadline_micros, full, now_micros)) = tx
			.fetch_optional_as::<(i16, i64, bool, i64)>(
				label,
				owned_portable_query(sql)
					.bind_validated(id.window)
					.bind_validated(self.kind.as_bytes())
					.bind_validated(i64::from(id.behavior.0.get())),
			)
			.await?
		else {
			return Ok(Window::Expired);
		};
		match phase {
			c::MUTATION_OPEN if !full && now_micros < deadline_micros => Ok(Window::Open),
			c::MUTATION_RECOVERING if now_micros < deadline_micros => Ok(Window::Recovering),
			c::MUTATION_EXPIRED => Ok(Window::Expired),
			c::MUTATION_RECOVERING => {
				self.storage.expire_recovery(tx, label, id.window).await?;
				Ok(Window::CommitPhaseChange)
			}
			c::MUTATION_OPEN | c::MUTATION_DRAINING => {
				if phase == c::MUTATION_OPEN {
					// A writer can hold the accounting lock until COMMIT. A lookup
					// must not wait for it. Once acquired, publish the fence before
					// asking the application for access: the application may need
					// a row held by a writer that is itself about to finish.
					let sql = audited_sql!(
						"WITH due AS MATERIALIZED (SELECT id FROM {windows} WHERE id OPERATOR(pg_catalog.=) $1 \
						AND phase OPERATOR(pg_catalog.=) {open} FOR NO KEY UPDATE SKIP LOCKED) \
						UPDATE {windows} w SET phase={draining} FROM due d WHERE d.id OPERATOR(pg_catalog.=) w.id",
						windows = &self.storage.windows,
						open = &c::MUTATION_OPEN,
						draining = &c::MUTATION_DRAINING
					);
					let changed = tx
						.exec(label, owned_portable_query(sql).bind_validated(id.window))
						.await?;
					return Ok(if changed.rows_affected() == 1 {
						Window::CommitPhaseChange
					} else {
						Window::Draining
					});
				}
				// An ordinary lookup must not wait on an invisible reservation.
				// A closer retries once with an exclusive lock after committing
				// the fence, without upgrading competing shared locks in place.
				if !self
					.storage
					.try_drain(tx, &self.ctx, label, id.window)
					.await?
				{
					return Ok(Window::Draining);
				}
				// A slow or denied access check must neither hold the drain
				// lock nor undo a transition. Read the decision after commit.
				Ok(Window::CommitPhaseChange)
			}
			_ => Err(invalid_row()),
		}
	}
}

impl Storage {
	async fn expire_recovery(
		&self,
		tx: &mut Tx<'_, Write>,
		label: &'static str,
		window: i64,
	) -> Result<(), ParanoidError> {
		let sql = audited_sql!(
			"UPDATE {windows} SET phase={expired} WHERE id OPERATOR(pg_catalog.=) $1 AND phase OPERATOR(pg_catalog.=) {recovering}",
			windows = &self.windows,
			expired = &c::MUTATION_EXPIRED,
			recovering = &c::MUTATION_RECOVERING
		);
		tx.exec(label, owned_portable_query(sql).bind_validated(window))
			.await?;
		Ok(())
	}
	pub(super) async fn try_drain(
		&self,
		tx: &mut Tx<'_, Write>,
		ctx: &RuntimeContext,
		label: &'static str,
		window: i64,
	) -> Result<bool, ParanoidError> {
		// A callback can run cleanup on its own transaction. PostgreSQL
		// grants that transaction an exclusive lock over its own key lock,
		// even inside a savepoint. Recovery must start after it commits.
		if tx.retained::<ActiveWindowWriter>().any(|writer| {
			writer.installation_id == ctx.installation_id && writer.window_id == window
		}) {
			return Ok(false);
		}
		// Filling the window can end admission early. Preserve the entire
		// recovery period beyond both the submission deadline and the drain.
		let sql = audited_sql!(
			"WITH drained AS MATERIALIZED (SELECT id FROM {windows} WHERE id OPERATOR(pg_catalog.=) $1 \
			AND phase OPERATOR(pg_catalog.=) {draining} FOR UPDATE SKIP LOCKED) \
			UPDATE {windows} w SET phase={recovering},deadline=GREATEST({clock}, w.deadline) OPERATOR(pg_catalog.+) recovery_micros \
			FROM drained d WHERE d.id OPERATOR(pg_catalog.=) w.id",
			windows = &self.windows,
			draining = &c::MUTATION_DRAINING,
			recovering = &c::MUTATION_RECOVERING,
			clock = &PgClockMicrosSql
		);
		Ok(tx
			.exec(label, owned_portable_query(sql).bind_validated(window))
			.await?
			.rows_affected()
			== 1)
	}
}

impl<M: Mutation, C: Error + Send + Sync + 'static> PgMutation<M, C> {
	/// Execute or recover this exact action. A different command under a
	/// committed ID conflicts. A callback may run again after rollback.
	pub async fn execute(
		&self,
		caller: &M::Caller,
		id: &MutationId,
		command: &M::Command,
	) -> Result<MutationResult<M::Outcome>, TaskError<M::Error>> {
		let operation = &self.inner;
		let _work = operation.work()?;
		let id = operation.validate(caller, id)?;
		let label = c::MUTATION_EXECUTE_LABEL;
		loop {
			let progress = operation
				.ctx
				.write(&operation.ctx.app_pool, label, async |tx| {
					let active = operation.admit(tx, label, Admission::Execution).await?;
					let progress = operation
						.resolve(tx, label, caller, &id, &Request::Execute(command))
						.await?;
					if let Progress::Reserved { limits } = progress {
						let active = active.with_window_limits(limits)?;
						tx.retain_resource(ActiveWindowWriter {
							installation_id: operation.ctx.installation_id,
							window_id: id.window,
						});
						let outcome = operation.apply(tx, caller, &id, command, &active).await?;
						if matches!(
							operation.finish(tx, label, id.window).await?,
							SlotAccounting::Full
						) {
							// The callback already ran. Roll back its changes and receipt.
							return Err(capacity().into());
						}
						return Ok::<_, TaskError<M::Error>>(Progress::Complete(
							MutationResult::Recorded(outcome),
						));
					}
					Ok(progress)
				})
				.await?;
			match progress {
				Progress::CommitPhaseChange => continue,
				Progress::WaitForDrain => unreachable!("only a closer waits for a drain"),
				Progress::Complete(result) => return Ok(result),
				Progress::Reserved { .. } => {
					unreachable!("a reservation ends within its transaction")
				}
			}
		}
	}

	/// Recover without dispatching work. Absence while a writer may still
	/// commit is unresolved, even when the original caller was cancelled.
	pub async fn lookup(
		&self,
		caller: &M::Caller,
		id: &MutationId,
	) -> Result<MutationResult<M::Outcome>, TaskError<M::Error>> {
		self.inner.recover(caller, id, Recovery::Lookup).await
	}

	/// Serialize with the original request. Return its committed result or
	/// irrevocably prevent execution. A lost closure reply requires recovery
	/// under this same ID.
	pub async fn close_if_unused(
		&self,
		caller: &M::Caller,
		id: &MutationId,
	) -> Result<MutationResult<M::Outcome>, TaskError<M::Error>> {
		self.inner.recover(caller, id, Recovery::Close).await
	}
}

impl<M: MutationPolicy, C: Error + Send + Sync + 'static> PgMutationRecovery<M, C> {
	/// Recover without dispatching work. Absence while a writer may still
	/// commit is unresolved, even when the original caller was cancelled.
	pub async fn lookup(
		&self,
		caller: &M::Caller,
		id: &MutationId,
	) -> Result<MutationResult<M::Outcome>, TaskError<M::Error>> {
		self.inner.recover(caller, id, Recovery::Lookup).await
	}

	/// Serialize with the original request. Return its committed result or
	/// irrevocably prevent execution. A lost closure reply requires recovery
	/// under this same ID.
	pub async fn close_if_unused(
		&self,
		caller: &M::Caller,
		id: &MutationId,
	) -> Result<MutationResult<M::Outcome>, TaskError<M::Error>> {
		self.inner.recover(caller, id, Recovery::Close).await
	}
}

impl<M: MutationPolicy, C: Error + Send + Sync + 'static, Role> Registered<M, C, Role> {
	async fn recover(
		&self,
		caller: &M::Caller,
		input: &MutationId,
		mut request: Recovery,
	) -> Result<MutationResult<M::Outcome>, TaskError<M::Error>> {
		let _work = self.work()?;
		let id = self.validate(caller, input)?;
		let label = match request {
			Recovery::Lookup => c::MUTATION_LOOKUP_LABEL,
			Recovery::Close | Recovery::WaitForDrain => c::MUTATION_CLOSE_LABEL,
		};
		loop {
			let progress = self
				.ctx
				.write(&self.ctx.app_pool, label, async |tx| {
					self.admit_recovery(tx, label).await?;
					self.resolve(tx, label, caller, &id, &Request::Recover(request))
						.await
				})
				.await?;
			match progress {
				Progress::Reserved { .. } => unreachable!("recovery cannot reserve an execution"),
				Progress::WaitForDrain => request = Recovery::WaitForDrain,
				// Each transition advances the same nonreusable window.
				Progress::CommitPhaseChange => continue,
				Progress::Complete(result) => return Ok(result),
			}
		}
	}
	async fn resolve(
		&self,
		tx: &mut Tx<'_, Write>,
		label: &'static str,
		caller: &M::Caller,
		id: &Identity,
		request: &Request<'_, M::Command>,
	) -> Result<Progress<M::Outcome>, TaskError<M::Error>> {
		// All access checks and the possible application step share this transaction.
		self.ctx.lifecycle.admit_callback(tx);
		// Only potential writers join the drain. Readers must not prolong a
		// drain or prevent collection by repeatedly checking an expired ID.
		let lock = match request {
			Request::Recover(Recovery::Lookup) => None,
			Request::Recover(Recovery::WaitForDrain) => Some(audited_sql!(
				"SELECT command_bytes,outcome_bytes FROM {windows} WHERE id OPERATOR(pg_catalog.=) $1 \
				AND phase OPERATOR(pg_catalog.=) ANY(ARRAY[{open},{draining}]::pg_catalog.int2[]) FOR UPDATE",
				windows = &self.storage.windows,
				open = &c::MUTATION_OPEN,
				draining = &c::MUTATION_DRAINING
			)),
			Request::Execute(_) | Request::Recover(Recovery::Close) => Some(audited_sql!(
				"SELECT command_bytes,outcome_bytes FROM {windows} WHERE id OPERATOR(pg_catalog.=) $1 \
				AND phase OPERATOR(pg_catalog.=) {open} FOR KEY SHARE",
				windows = &self.storage.windows,
				open = &c::MUTATION_OPEN
			)),
		};
		let limits = match lock {
			None => None,
			Some(lock) => {
				tx.fetch_optional_as::<(i64, i64)>(
					label,
					owned_portable_query(lock).bind_validated(id.window),
				)
				.await?
			}
		};
		let mut window = self.observe(tx, label, id).await?;
		if let Some(limits) = limits
			&& matches!(window, Window::Open)
		{
			let sql = audited_sql!(
				"INSERT INTO {receipts}(kind,window_id,identity,decision) VALUES ($1,$2,$3,{closed}) ON CONFLICT DO NOTHING",
				receipts = &self.storage.receipts,
				closed = &c::MUTATION_CLOSED
			);
			let reserved = tx
				.exec(
					label,
					owned_portable_query(sql)
						.bind_validated(self.kind.as_bytes())
						.bind_validated(id.window)
						.bind_validated(id.key.as_slice()),
				)
				.await?;
			window = self.observe(tx, label, id).await?;
			if reserved.rows_affected() == 1 {
				if matches!(window, Window::Open) {
					let access = match *request {
						Request::Execute(command) => MutationAccess::Execute {
							behavior: id.behavior,
							command,
						},
						Request::Recover(Recovery::Close | Recovery::WaitForDrain) => {
							MutationAccess::CloseIfUnused
						}
						Request::Recover(Recovery::Lookup) => {
							unreachable!("lookup cannot reserve an ID")
						}
					};
					self.authorize(tx, caller, access).await?;
					// Authorization can wait while other writers fill the window
					// or maintenance ends admission. Check both conditions again.
					window = self.observe(tx, label, id).await?;
					if matches!(window, Window::Open) {
						if matches!(request, Request::Execute(_)) {
							return Ok(Progress::Reserved { limits });
						}
						match self.finish(tx, label, id.window).await? {
							SlotAccounting::Counted => {
								return Ok(Progress::Complete(MutationResult::Closed));
							}
							SlotAccounting::Full => window = Window::Draining,
						}
					}
				}
				// Admission ended while we waited. Discard
				// our uncommitted reservation, preserving the window fence.
				let sql = audited_sql!(
					"DELETE FROM {receipts} WHERE window_id OPERATOR(pg_catalog.=) $1 AND identity OPERATOR(pg_catalog.=) $2",
					receipts = &self.storage.receipts
				);
				tx.exec(
					label,
					owned_portable_query(sql)
						.bind_validated(id.window)
						.bind_validated(id.key.as_slice()),
				)
				.await?;
				if matches!(window, Window::Draining)
					&& matches!(request, Request::Recover(Recovery::Close))
				{
					// A full window bars new admissions, but other writers may
					// still commit. Release our shared lock before waiting for
					// the drain, then read the evidence in a fresh snapshot.
					return Ok(Progress::WaitForDrain);
				}
			}
		}
		if matches!(window, Window::CommitPhaseChange) {
			return Ok(Progress::CommitPhaseChange);
		}
		if !matches!(window, Window::Expired) {
			match self.load(tx, label, id).await? {
				Stored::Closed => {
					self.authorize(tx, caller, MutationAccess::ReadStatus)
						.await?;
					return Ok(Progress::Complete(MutationResult::Closed));
				}
				Stored::Recorded(receipt) => {
					let (command, outcome) = self.decode(id, &receipt)?;
					self.authorize(
						tx,
						caller,
						MutationAccess::ReadOutcome {
							behavior: id.behavior,
							command: &command,
						},
					)
					.await?;
					if matches!(*request, Request::Execute(input) if input != &command) {
						return Ok(Progress::Complete(MutationResult::Conflict));
					}
					return Ok(Progress::Complete(MutationResult::Recorded(outcome)));
				}
				Stored::Expired => window = Window::Expired,
				Stored::Missing => {}
			}
		}
		self.authorize(tx, caller, MutationAccess::ReadStatus)
			.await?;
		Ok(match window {
			Window::CommitPhaseChange => unreachable!("phase changes commit before reading"),
			Window::Expired => Progress::Complete(MutationResult::Expired),
			Window::Recovering => Progress::Complete(MutationResult::Closed),
			Window::Open | Window::Draining
				if matches!(request, Request::Recover(Recovery::Close)) =>
			{
				Progress::WaitForDrain
			}
			Window::Open | Window::Draining => Progress::Complete(MutationResult::Unresolved),
		})
	}

	async fn finish(
		&self,
		tx: &mut Tx<'_, Write>,
		label: &'static str,
		window: i64,
	) -> Result<SlotAccounting, ParanoidError> {
		// Serialize only the final accounting statement. Unrelated callbacks
		// can run concurrently.
		// The last slot fences all subsequent admissions in the same commit.
		let sql = audited_sql!(
			"UPDATE {windows} SET used=used OPERATOR(pg_catalog.+) 1, \
			phase=CASE WHEN used OPERATOR(pg_catalog.+) 1 OPERATOR(pg_catalog.=) capacity THEN {draining} ELSE phase END \
			WHERE id OPERATOR(pg_catalog.=) $1 AND used OPERATOR(pg_catalog.<) capacity",
			windows = &self.storage.windows,
			draining = &c::MUTATION_DRAINING
		);
		match tx
			.exec(label, owned_portable_query(sql).bind_validated(window))
			.await?
			.rows_affected()
		{
			1 => Ok(SlotAccounting::Counted),
			0 => Ok(SlotAccounting::Full),
			_ => Err(invalid_row()),
		}
	}
	async fn load(
		&self,
		tx: &mut Tx<'_, Write>,
		label: &'static str,
		id: &Identity,
	) -> Result<Stored, ParanoidError> {
		// One snapshot must show both the unexpired window and its evidence.
		// An absent receipt proves closure only after a confirmed drain. If
		// cleanup has begun, the entire window is absent from this result.
		let sql = audited_sql!(
			"SELECT r.decision,r.command_version,r.command,r.outcome_version,r.outcome,r.key_tag \
			FROM {windows} w LEFT JOIN {receipts} r ON r.window_id OPERATOR(pg_catalog.=) w.id \
			AND r.identity OPERATOR(pg_catalog.=) $2 WHERE w.id OPERATOR(pg_catalog.=) $1 \
			AND w.phase OPERATOR(pg_catalog.<>) {expired}",
			windows = &self.storage.windows,
			receipts = &self.storage.receipts,
			expired = &c::MUTATION_EXPIRED
		);
		let row = tx
			.fetch_optional_as::<(
				Option<i16>,
				Option<i32>,
				Option<Bytea>,
				Option<i32>,
				Option<Bytea>,
				Option<Bytea>,
			)>(
				label,
				owned_portable_query(sql)
					.bind_validated(id.window)
					.bind_validated(id.key.as_slice()),
			)
			.await?;
		match row {
			None => Ok(Stored::Expired),
			Some((None, None, None, None, None, None)) => Ok(Stored::Missing),
			Some((Some(c::MUTATION_CLOSED), None, None, None, None, None)) => Ok(Stored::Closed),
			Some((
				Some(decision),
				Some(command_version),
				Some(Bytea(command)),
				Some(outcome_version),
				Some(Bytea(outcome)),
				Some(Bytea(key_tag)),
			)) => Ok(Stored::Recorded(Receipt {
				decision,
				command_version,
				command,
				outcome_version,
				outcome,
				key_tag,
			})),
			_ => Err(invalid_row()),
		}
	}

	pub(super) fn decode(
		&self,
		id: &Identity,
		receipt: &Receipt,
	) -> Result<(M::Command, MutationDecision<M::Outcome>), ParanoidError> {
		let key = self.protection(&receipt.key_tag)?;
		let decision = receipt.decision;
		let command = key.decode(
			&self.command,
			Binding {
				id,
				decision,
				role: c::MUTATION_COMMAND,
			},
			receipt.command_version,
			&receipt.command,
		)?;
		let outcome = key.decode(
			&self.outcome,
			Binding {
				id,
				decision,
				role: c::MUTATION_OUTCOME,
			},
			receipt.outcome_version,
			&receipt.outcome,
		)?;
		Ok((
			command,
			match decision {
				c::MUTATION_APPLIED => MutationDecision::Applied(outcome),
				c::MUTATION_REFUSED => MutationDecision::Refused(outcome),
				_ => return Err(invalid_row()),
			},
		))
	}
}
impl<M: Mutation, C: Error + Send + Sync + 'static> Registered<M, C> {
	async fn apply(
		&self,
		tx: &mut Tx<'_, Write>,
		caller: &M::Caller,
		id: &Identity,
		command: &M::Command,
		active: &MutationContract,
	) -> Result<MutationDecision<M::Outcome>, TaskError<M::Error>> {
		let label = c::MUTATION_EXECUTE_LABEL;
		let definition = self.definition(id.behavior)?;
		let encoded_command = EncodedPayload::encode(
			&self.role.command,
			active.command,
			command,
			active.command_bytes,
		)?;
		let result = tx
			.managed_savepoint(
				label,
				async |tx| {
					definition
						.apply(
							caller,
							command,
							&mut MutationStep {
								tx,
								key: id.signal_key(),
							},
						)
						.await
						.map_err(TaskError::callback)
				},
				|decision| match decision {
					MutationDecision::Applied(_) => SavepointDisposition::Keep,
					MutationDecision::Refused(_) => SavepointDisposition::Revert,
				},
			)
			.await?;
		let (decision, outcome) = match &result {
			MutationDecision::Applied(outcome) => (c::MUTATION_APPLIED, outcome),
			MutationDecision::Refused(outcome) => (c::MUTATION_REFUSED, outcome),
		};
		let key = self.protection(&active.writer_key.tag)?;
		let command = encoded_command.seal(
			key,
			Binding {
				id,
				decision,
				role: c::MUTATION_COMMAND,
			},
		)?;
		let outcome = EncodedPayload::encode(
			&self.role.outcome,
			active.outcome,
			outcome,
			active.outcome_bytes,
		)?
		.seal(
			key,
			Binding {
				id,
				decision,
				role: c::MUTATION_OUTCOME,
			},
		)?;
		self.store_receipt(
			tx,
			id,
			Receipt {
				decision,
				command_version: active.command,
				command,
				outcome_version: active.outcome,
				outcome,
				key_tag: key.tag.clone(),
			},
			label,
		)
		.await?;
		Ok(result)
	}

	pub(super) async fn store_receipt(
		&self,
		tx: &mut Tx<'_, Write>,
		id: &Identity,
		receipt: Receipt,
		label: &'static str,
	) -> Result<(), ParanoidError> {
		let sql = audited_sql!(
			"UPDATE {receipts} SET decision=$3,command_version=$4,command=$5,outcome_version=$6,outcome=$7,key_tag=$8 \
			WHERE window_id OPERATOR(pg_catalog.=) $1 AND identity OPERATOR(pg_catalog.=) $2",
			receipts = &self.storage.receipts
		);
		let updated = tx
			.exec(
				label,
				owned_portable_query(sql)
					.bind_validated(id.window)
					.bind_validated(id.key.as_slice())
					.bind_validated(receipt.decision)
					.bind_validated(receipt.command_version)
					.bind_validated(receipt.command.as_slice())
					.bind_validated(receipt.outcome_version)
					.bind_validated(receipt.outcome.as_slice())
					.bind_validated(receipt.key_tag.as_slice()),
			)
			.await?;
		if updated.rows_affected() != 1 {
			return Err(invalid_row());
		}
		Ok(())
	}
}

fn capacity() -> ParanoidError {
	ParanoidError::precondition_failed("mutation window action capacity exhausted")
}
