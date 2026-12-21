use super::*;
use crate::db::{BorrowedTx, Tx};
use crate::kv::RecordKey;
use primitives_rs::state_machine::Terminal;

/// A database-only action. The borrowed transaction cannot be committed
/// independently of its checkpoint. Keep external calls out of this scope.
pub struct AtomicStep<'step, 'tx> {
	pub(super) tx: &'step mut Tx<'tx, Write>,
	pub(super) ctx: &'step Arc<RuntimeContext>,
	pub(super) instance: &'step MachineInstance,
	pub(super) revision: MachineRevision,
	pub(super) behavior: BehaviorVersion,
}

#[derive(Clone, Copy)]
pub(super) struct Parent<'a> {
	pub kind: &'a [u8],
	pub id: SortableId,
	pub generation: SortableId,
}

impl<'a> From<&'a MachineInstance> for Parent<'a> {
	fn from(instance: &'a MachineInstance) -> Self {
		Self {
			kind: instance.kind.as_bytes(),
			id: instance.id,
			generation: instance.generation,
		}
	}
}

pub(super) struct Link<'a> {
	pub parent: Parent<'a>,
	pub retain_result: bool,
}

impl<'tx> AtomicStep<'_, 'tx> {
	/// Pass this borrow to each application SQL or Paranoid operation that
	/// must commit with the checkpoint. Only the worker can end the transaction.
	pub fn tx(&mut self) -> BorrowedTx<'_, 'tx> {
		BorrowedTx(self.tx)
	}

	/// Exact address of the checkpoint requesting this action.
	pub fn instance(&self) -> &MachineInstance {
		self.instance
	}

	/// The ID within this machine kind.
	pub fn id(&self) -> SortableId {
		self.instance.id
	}

	/// Original behavior version, including after a deployment.
	pub fn behavior_version(&self) -> BehaviorVersion {
		self.behavior
	}

	/// Start a child and reserve its completion notification. Use a distinct
	/// key per child of this kind in the action. Retrying after rollback
	/// derives the same ID but creates a new generation. Persist the entire
	/// returned address in this transaction for any delayed operation.
	///
	/// Authorize cancellation separately. Use [`PgMachine::instance_signals`]
	/// or [`PgMachine::instance_commands`] with the committed address so a
	/// delayed cancellation cannot reach a new use of the ID.
	pub async fn spawn<M: Machine<State: PartialEq>, C: Error + Send + Sync + 'static>(
		&mut self,
		child: &PgMachine<M, C>,
		key: &RecordKey,
		state: &M::State,
	) -> Result<MachineInstance, ParanoidError> {
		self.start_child(child, key, state, false).await
	}

	/// Like [`Self::spawn`], also retain the terminal checkpoint until
	/// [`Self::take_result`] or the parent's termination. Each reservation
	/// occupies a result slot independently of the completion notification.
	pub async fn spawn_for_result<
		M: Machine<State: PartialEq>,
		C: Error + Send + Sync + 'static,
	>(
		&mut self,
		child: &PgMachine<M, C>,
		key: &RecordKey,
		state: &M::State,
	) -> Result<MachineInstance, ParanoidError> {
		self.start_child(child, key, state, true).await
	}

	async fn start_child<M: Machine<State: PartialEq>, C: Error + Send + Sync + 'static>(
		&mut self,
		child: &PgMachine<M, C>,
		key: &RecordKey,
		state: &M::State,
		retain_result: bool,
	) -> Result<MachineInstance, ParanoidError> {
		self.check_runtime(child)?;
		let label = c::MACHINE_CHILD_LABEL;
		let parent = Parent::from(self.instance);
		let kind = child.kind.as_bytes();
		let mut digest = blake3::Hasher::new_derive_key(c::MACHINE_CHILD_ID);
		for part in [
			self.ctx.installation_id.as_bytes().as_slice(),
			parent.kind,
			parent.id.as_bytes(),
			parent.generation.as_bytes(),
			self.revision.0.as_bytes(),
			kind,
			key.as_bytes(),
		] {
			digest.update(&(part.len() as u64).to_be_bytes());
			digest.update(part);
		}
		let id = stored_id(&digest.finalize().as_bytes()[..16])?;
		child
			.ctx
			.write_with_savepoint(&mut *self.tx, label, async |tx| {
				let active = child.admit(tx).await?;
				let sql = audited_sql!(
					"UPDATE {machines} SET reservations=reservations OPERATOR(pg_catalog.+) 1, \
				 retained_children=retained_children OPERATOR(pg_catalog.+) $3 \
				 WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 \
				 AND reservations OPERATOR(pg_catalog.+) (SELECT pg_catalog.count(*) FROM {inbox} \
				 WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 AND child AND consumed_until IS NULL) \
				 OPERATOR(pg_catalog.<) capacity AND retained_children OPERATOR(pg_catalog.+) $3 OPERATOR(pg_catalog.<=) capacity",
					machines = &child.storage.machines,
					inbox = &child.storage.inbox,
				);
				let reserved = tx
					.exec(
						label,
						owned_portable_query(sql)
							.bind_validated(parent.kind)
							.bind_validated(parent.id.as_bytes().as_slice())
							.bind_validated(i64::from(retain_result)),
					)
					.await?;
				if reserved.rows_affected() != 1 {
					return Err(ParanoidError::precondition_failed(
						"no free child completion or result slot",
					));
				}
				let link = Link { parent, retain_result };
				match child.insert(tx, &active, id, state, Some(link)).await? {
					MachineStart::Started(instance) => Ok(instance),
					MachineStart::AlreadyExists => {
						Err(ParanoidError::precondition_failed("child identity already exists"))
					}
				}
			})
			.await
	}

	/// Retrieve and acknowledge a reserved terminal checkpoint. Commit the
	/// result into the parent's state or database in this same transaction.
	/// A rollback restores both the result and its reservation.
	/// The ID from the completion event is sufficient here because the
	/// reservation pins the child to this exact parent until acknowledgment.
	/// Use the full child address for independent reads and signals.
	pub async fn take_result<M: Machine, C: Error + Send + Sync + 'static>(
		&mut self,
		child: &PgMachine<M, C>,
		id: SortableId,
	) -> Result<MachineSnapshot<M::State>, ParanoidError> {
		self.check_runtime(child)?;
		let label = c::MACHINE_CHILD_LABEL;
		let parent = Parent::from(self.instance);
		child
			.ctx
			.write_with_savepoint(&mut *self.tx, label, async |tx| {
				child.admit(tx).await?;
				let sql = audited_sql!(
					"UPDATE {machines} SET retain_result=FALSE WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 \
				 AND parent_kind OPERATOR(pg_catalog.=) $3 AND parent_id OPERATOR(pg_catalog.=) $4 AND parent_generation OPERATOR(pg_catalog.=) $5 \
				 AND retain_result AND retention_due_at IS NOT NULL RETURNING revision,behavior,state_version,checkpoint",
					machines = &child.storage.machines,
				);
				let (revision, behavior, version, Bytea(bytes)) = tx
					.fetch_optional_as::<(Bytea, i64, i32, Bytea)>(
						label,
						owned_portable_query(sql)
							.bind_validated(child.kind.as_bytes())
							.bind_validated(id.as_bytes().as_slice())
							.bind_validated(parent.kind)
							.bind_validated(parent.id.as_bytes().as_slice())
							.bind_validated(parent.generation.as_bytes().as_slice()),
					)
					.await?
					.ok_or_else(|| ParanoidError::precondition_failed("no reserved terminal result for this child"))?;
				let snapshot = child.decode_snapshot(id, MachineRevision::from_stored(revision)?, behavior, version, &bytes)?;
				let sql = audited_sql!(
					"UPDATE {machines} SET retained_children=retained_children OPERATOR(pg_catalog.-) 1 \
			 WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2",
					machines = &child.storage.machines
				);
				tx.exec(
					label,
					owned_portable_query(sql)
						.bind_validated(parent.kind)
						.bind_validated(parent.id.as_bytes().as_slice()),
				)
				.await?;
				child.track(tx);
				Ok(snapshot)
			})
			.await
	}

	fn check_runtime<M: Machine, C>(&self, child: &PgMachine<M, C>) -> Result<(), ParanoidError> {
		if !Arc::ptr_eq(self.ctx, &child.ctx) {
			return Err(ParanoidError::config_mismatch(
				"parent and child must share a runtime",
			));
		}
		Ok(())
	}
}

impl<M: Machine, C> PgMachine<M, C> {
	pub(super) async fn notify_parent(
		&self,
		tx: &mut Tx<'_, Write>,
		id: SortableId,
		terminal: Terminal,
	) -> Result<(), ParanoidError> {
		// Ignore a completed or reclaimed parent. Its old generation can
		// never attach a late completion to a new use of the same ID.
		let sql = audited_sql!(
			"SELECT m.kind,m.id FROM {machines} child JOIN {machines} m \
			 ON m.kind OPERATOR(pg_catalog.=) child.parent_kind AND m.id OPERATOR(pg_catalog.=) child.parent_id \
			 AND m.generation OPERATOR(pg_catalog.=) child.parent_generation WHERE child.kind OPERATOR(pg_catalog.=) $1 \
			 AND child.id OPERATOR(pg_catalog.=) $2 AND m.retention_due_at IS NULL FOR UPDATE OF m",
			machines = &self.storage.machines,
		);
		let Some((Bytea(kind), Bytea(parent))) = tx
			.fetch_optional_as::<(Bytea, Bytea)>(
				c::MACHINE_CHILD_LABEL,
				owned_portable_query(sql)
					.bind_validated(self.kind.as_bytes())
					.bind_validated(id.as_bytes().as_slice()),
			)
			.await?
		else {
			return Ok(());
		};
		let code = match terminal {
			Terminal::Completed => c::MACHINE_COMPLETED,
			Terminal::Failed => c::MACHINE_FAILED,
			Terminal::Cancelled => c::MACHINE_CANCELLED,
		};
		let input = inbox::Input::Child { id, terminal: code };
		self.storage
			.enqueue(tx, &kind, stored_id(&parent)?, input)
			.await?;
		self.ctx.coherence.track_writes(tx, None);
		Ok(())
	}
}

pub(super) fn terminal(code: i16) -> Result<Terminal, ParanoidError> {
	match code {
		c::MACHINE_COMPLETED => Ok(Terminal::Completed),
		c::MACHINE_FAILED => Ok(Terminal::Failed),
		c::MACHINE_CANCELLED => Ok(Terminal::Cancelled),
		_ => Err(invalid_row()),
	}
}
