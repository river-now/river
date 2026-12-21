//! Lossless maintenance of one machine kind. The scan visits the same primary
//! keys as the workers, including the complete inbox of a dormant instance.
use super::codec::{Binding, Payload};
use super::*;
use crate::db::Tx;
use crate::kv::MAX_PAGE_LIMIT;
use primitives_rs::state_machine::OperationId;
use std::collections::BTreeMap;
use std::sync::Weak;

const LABEL: &str = c::MACHINE_MAINTAIN_LABEL;

/// Opaque position bound to this open machine and its clones. No payload,
/// decryption key or authority is retained.
#[derive(Clone)]
pub struct MachineMaintenanceCursor {
	handle: Weak<MachineContract>,
	through: SortableId,
	position: Position,
	skipped: u64,
}

impl std::fmt::Debug for MachineMaintenanceCursor {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter
			.debug_struct("MachineMaintenanceCursor")
			.finish_non_exhaustive()
	}
}

/// Result of one bounded step of [`PgMachine::maintain_payloads`].
#[derive(Debug)]
#[must_use]
pub struct MachineMaintenanceBatch {
	/// Candidates visited, including inbox entries without application data.
	pub examined: u32,
	/// Rows re-encrypted or converted to the active representation.
	pub rewritten: u32,
	/// Candidates skipped because a row was locked or disappeared.
	pub skipped: u32,
	/// Cumulative skips in this pass, including this batch.
	pub skipped_in_pass: u64,
	/// Resume from this committed position. `None` means the end
	/// of the scan. A pass with skips must be repeated to establish coverage.
	pub continuation: Option<MachineMaintenanceCursor>,
}

// An empty byte string sorts strictly before every 16-byte machine ID.
#[derive(Clone)]
enum Position {
	Checkpoint(Vec<u8>),
	Request(Vec<u8>),
	Inbox {
		id: Vec<u8>,
		child: bool,
		key: Vec<u8>,
	},
}

impl Position {
	fn id(&self) -> &[u8] {
		match self {
			Self::Checkpoint(id) | Self::Request(id) | Self::Inbox { id, .. } => id,
		}
	}

	fn next_table(&self) -> Option<Self> {
		match self {
			Self::Checkpoint(_) => Some(Self::Request(Vec::new())),
			Self::Request(_) => Some(Self::Inbox {
				id: Vec::new(),
				child: false,
				key: Vec::new(),
			}),
			Self::Inbox { .. } => None,
		}
	}
}

struct Owner {
	id: SortableId,
	behavior: BehaviorVersion,
	generation: SortableId,
	revision: MachineRevision,
	max_checkpoint_bytes: Option<NonZeroU32>,
}

enum Change {
	Skipped,
	Unchanged,
	Rewritten,
}

impl<M: Machine, C> PgMachine<M, C> {
	// Bound the candidate scan before checking locks. Child completions
	// count against the budget to avoid scanning arbitrarily many of them
	// in search of a signal.
	async fn payload_page(
		&self,
		tx: &mut Tx<'_, Write>,
		cursor: &MachineMaintenanceCursor,
		limit: NonZeroU32,
	) -> Result<Vec<Position>, ParanoidError> {
		let kind = self.kind.as_bytes();
		let through = cursor.through.as_bytes().as_slice();
		let limit = i64::from(limit.get());
		let (table, position_fn) = match &cursor.position {
			Position::Checkpoint(_) => (
				&self.storage.machines,
				Position::Checkpoint as fn(Vec<u8>) -> Position,
			),
			Position::Request(_) => (
				&self.storage.attempts,
				Position::Request as fn(Vec<u8>) -> Position,
			),
			Position::Inbox { id, child, key } => {
				let sql = audited_sql!(
					"SELECT id,child,key FROM {inbox} WHERE kind OPERATOR(pg_catalog.=) $1 \
					 AND (id,child,key) OPERATOR(pg_catalog.>) ($2,$3,$4) AND id OPERATOR(pg_catalog.<=) $5 \
					 ORDER BY id,child,key LIMIT $6",
					inbox = &self.storage.inbox,
				);
				let rows = tx
					.fetch_all_as::<(Bytea, bool, Bytea)>(
						LABEL,
						owned_portable_query(sql)
							.bind_validated(kind)
							.bind_validated(id.as_slice())
							.bind_validated(*child)
							.bind_validated(key.as_slice())
							.bind_validated(through)
							.bind_validated(limit),
					)
					.await?;
				return Ok(rows
					.into_iter()
					.map(|(Bytea(id), child, Bytea(key))| Position::Inbox { id, child, key })
					.collect());
			}
		};
		let sql = audited_sql!(
			"SELECT id FROM {table} WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.>) $2 \
			 AND id OPERATOR(pg_catalog.<=) $3 ORDER BY id LIMIT $4",
			table = table,
		);
		let rows = tx
			.fetch_all_as::<(Bytea,)>(
				LABEL,
				owned_portable_query(sql)
					.bind_validated(kind)
					.bind_validated(cursor.position.id())
					.bind_validated(through)
					.bind_validated(limit),
			)
			.await?;
		Ok(rows
			.into_iter()
			.map(|(Bytea(id),)| position_fn(id))
			.collect())
	}

	async fn lock_owners(
		&self,
		tx: &mut Tx<'_, Write>,
		page: &[Position],
	) -> Result<BTreeMap<SortableId, Owner>, ParanoidError> {
		let mut ids: Vec<Vec<u8>> = page.iter().map(|entry| entry.id().to_vec()).collect();
		ids.dedup();
		let sql = audited_sql!(
			"SELECT id,behavior,generation,revision,max_checkpoint_bytes FROM {machines} WHERE kind OPERATOR(pg_catalog.=) $1 \
			 AND id OPERATOR(pg_catalog.=) ANY($2::pg_catalog.bytea[]) ORDER BY id FOR UPDATE SKIP LOCKED",
			machines = &self.storage.machines,
		);
		let rows = tx
			.fetch_all_as::<(Bytea, i64, Bytea, Bytea, Option<i64>)>(
				LABEL,
				owned_portable_query(sql)
					.bind_validated(self.kind.as_bytes())
					.bind_validated(ids),
			)
			.await?;
		rows.into_iter()
			.map(
				|(Bytea(id), behavior, Bytea(generation), revision, max_checkpoint_bytes)| {
					let id = stored_id(&id)?;
					Ok((
						id,
						Owner {
							id,
							behavior: behavior_version(behavior)?,
							generation: stored_id(&generation)?,
							revision: MachineRevision::from_stored(revision)?,
							max_checkpoint_bytes: checkpoint_limit(max_checkpoint_bytes)?,
						},
					))
				},
			)
			.collect()
	}
}

impl<M: Machine<State: PartialEq, Signal: Eq, Effect: PartialEq>, C: Error + Send + Sync + 'static>
	PgMachine<M, C>
{
	/// Refresh up to `limit` retained entries of this kind, at most [`MAX_PAGE_LIMIT`].
	/// Checkpoints, requested effects, queued signals and retained receipts move
	/// to the active codecs and key. The handle's requested codecs and key
	/// must already be active. Maintenance never promotes a writer.
	/// A key change alone preserves the exact plaintext.
	/// Codec changes use the stored value and require a lossless round trip.
	/// Equality must cover all meaningful fields, including provider input.
	/// No decision, revision, attempt identity, deadline or retention time changes.
	///
	/// Start with `None`. Each call owns a transaction on the application pool.
	/// Use small batches to release locks promptly for workers and lease renewals.
	/// Follow each continuation with the same handle or a clone.
	/// A lost cursor, rollback or failed batch can always be retried from the start.
	///
	/// Each step uses a fresh snapshot bounded by the initial highest instance ID.
	/// A scan reports skipped candidates and may miss concurrent changes.
	/// Repeat after skips. Even a complete scan can miss a late old-key commit.
	/// Register without the old key to drain writes and recheck retained data
	/// under the registration fence. See [key retirement](crate::WriterKeys).
	pub async fn maintain_payloads(
		&self,
		limit: NonZeroU32,
		after: Option<&MachineMaintenanceCursor>,
	) -> Result<MachineMaintenanceBatch, ParanoidError> {
		let _work = self.work()?;
		if limit.get() > MAX_PAGE_LIMIT {
			return Err(ParanoidError::invalid_input(
				"limit",
				format!("payload page limit exceeds {MAX_PAGE_LIMIT}"),
			));
		}
		let handle = Arc::downgrade(&self.target);
		if after.is_some_and(|cursor| !cursor.handle.ptr_eq(&handle)) {
			return Err(ParanoidError::invalid_input(
				"after",
				"payload cursor belongs to another machine handle",
			));
		}
		self.ctx
			.write(&self.ctx.app_pool, LABEL, async |tx| {
				self.admit_maintenance(tx).await?;
				let mut batch = MachineMaintenanceBatch {
					examined: 0,
					rewritten: 0,
					skipped: 0,
					skipped_in_pass: 0,
					continuation: None,
				};
				let cursor = match after {
					Some(cursor) => cursor.clone(),
					None => {
						let sql = audited_sql!(
							"SELECT id FROM {machines} WHERE kind OPERATOR(pg_catalog.=) $1 ORDER BY id DESC LIMIT 1",
							machines = &self.storage.machines,
						);
						let Some(Bytea(last)) = tx
							.fetch_optional_scalar::<Bytea>(
								LABEL,
								owned_portable_query(sql).bind_validated(self.kind.as_bytes()),
							)
							.await?
						else {
							return Ok(batch);
						};
						MachineMaintenanceCursor {
							handle,
							through: stored_id(&last)?,
							position: Position::Checkpoint(Vec::new()),
							skipped: 0,
						}
					}
				};
				let mut page = self.payload_page(tx, &cursor, limit).await?;
				if !page.is_empty() {
					let owners = self.lock_owners(tx, &page).await?;
					for entry in &page {
						batch.examined += 1;
						if matches!(entry, Position::Inbox { child: true, .. }) {
							continue;
						}
						let Some(owner) = owners.get(&stored_id(entry.id())?) else {
							batch.skipped += 1;
							continue;
						};
						match self.refresh_entry(tx, owner, entry).await? {
							Change::Rewritten => batch.rewritten += 1,
							Change::Skipped => batch.skipped += 1,
							Change::Unchanged => {}
						}
					}
				}
				batch.skipped_in_pass = cursor
					.skipped
					.checked_add(u64::from(batch.skipped))
					.ok_or_else(|| {
						ParanoidError::overflow("machine maintenance skip count overflowed u64")
					})?;
				let next = if batch.examined == limit.get() {
					page.pop()
				} else {
					cursor.position.next_table()
				};
				batch.continuation = next.map(|position| MachineMaintenanceCursor {
					position,
					skipped: batch.skipped_in_pass,
					..cursor
				});
				Ok(batch)
			})
			.await
	}

	// Read afresh under the owner's lock. Only one potentially large payload
	// is in memory at a time. Receipt cleanup also takes its own inbox lock.
	async fn refresh_entry(
		&self,
		tx: &mut Tx<'_, Write>,
		owner: &Owner,
		entry: &Position,
	) -> Result<Change, ParanoidError> {
		let kind = self.kind.as_bytes();
		let id = owner.id.as_bytes().as_slice();
		let binding = |payload| Binding {
			id: owner.id,
			behavior: owner.behavior,
			payload,
		};
		let (replacement, update) = match entry {
			Position::Checkpoint(_) => {
				let sql = audited_sql!(
					"SELECT state_version,checkpoint FROM {machines} WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2",
					machines = &self.storage.machines,
				);
				let (version, Bytea(bytes)) = tx
					.fetch_one_as::<(i32, Bytea)>(
						LABEL,
						owned_portable_query(sql)
							.bind_validated(kind)
							.bind_validated(id),
					)
					.await?;
				let payload = binding(Payload::Checkpoint(owner.revision));
				(
					self.refresh_payload(
						&self.config.state,
						payload,
						version,
						&bytes,
						owner.max_checkpoint_bytes,
					)?,
					audited_sql!(
						"UPDATE {machines} SET state_version=$3,checkpoint=$4 WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2",
						machines = &self.storage.machines,
					),
				)
			}
			Position::Request(_) => {
				let sql = audited_sql!(
					"SELECT operation_id,effect_version,request FROM {attempts} WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2",
					attempts = &self.storage.attempts,
				);
				let Some((Bytea(operation), version, Bytea(bytes))) = tx
					.fetch_optional_as::<(Bytea, i32, Bytea)>(
						LABEL,
						owned_portable_query(sql)
							.bind_validated(kind)
							.bind_validated(id),
					)
					.await?
				else {
					return Ok(Change::Skipped);
				};
				let payload = binding(Payload::Request(OperationId(
					stored_id(&operation)?.into_bytes(),
				)));
				(
					self.refresh_payload(
						self.config.effect.codec()?,
						payload,
						version,
						&bytes,
						owner.max_checkpoint_bytes,
					)?,
					audited_sql!(
						"UPDATE {attempts} SET effect_version=$3,request=$4 WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2",
						attempts = &self.storage.attempts,
					),
				)
			}
			Position::Inbox { key, .. } => {
				let sql = audited_sql!(
					"SELECT expected_revision,signal_version,payload FROM {inbox} WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 \
					 AND NOT child AND key OPERATOR(pg_catalog.=) $3 FOR UPDATE SKIP LOCKED",
					inbox = &self.storage.inbox,
				);
				let Some((expected, version, Bytea(bytes))) = tx
					.fetch_optional_as::<(Option<Bytea>, i32, Bytea)>(
						LABEL,
						owned_portable_query(sql)
							.bind_validated(kind)
							.bind_validated(id)
							.bind_validated(key.as_slice()),
					)
					.await?
				else {
					return Ok(Change::Skipped);
				};
				let payload = binding(Payload::Signal {
					generation: owner.generation,
					key,
					expected: expected.map(MachineRevision::from_stored).transpose()?,
				});
				(
					self.refresh_payload(
						self.config.signal.codec()?,
						payload,
						version,
						&bytes,
						owner.max_checkpoint_bytes,
					)?,
					audited_sql!(
						"UPDATE {inbox} SET signal_version=$3,payload=$4 WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 \
					 AND NOT child AND key OPERATOR(pg_catalog.=) $5",
						inbox = &self.storage.inbox,
					),
				)
			}
		};
		let Some((version, bytes)) = replacement else {
			return Ok(Change::Unchanged);
		};
		let mut query = owned_portable_query(update)
			.bind_validated(kind)
			.bind_validated(id)
			.bind_validated(version)
			.bind_validated(bytes.as_slice());
		if let Position::Inbox { key, .. } = entry {
			query = query.bind_validated(key.as_slice());
		}
		if tx.exec(LABEL, query).await?.rows_affected() != 1 {
			return Err(invalid_row());
		}
		Ok(Change::Rewritten)
	}
}
