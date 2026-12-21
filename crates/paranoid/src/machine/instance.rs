//! Access to one authorized machine incarnation.

use super::*;
use crate::{InvalidInputError, kv::RecordKey};
use std::marker::PhantomData;

/// Persist this address alongside the application-owned scope in the same
/// transaction as the start. It remains provisional until commit. No part of
/// the address authenticates a caller or establishes ownership.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MachineInstance {
	/// Installation that accepted the start.
	pub installation: SortableId,
	/// Registered machine kind, shared across scopes.
	pub kind: RecordNamespace,
	/// Application-selected instance ID, which may eventually be reused.
	pub id: SortableId,
	/// Unique to this start, stable through every checkpoint of this instance.
	pub generation: SortableId,
}

#[derive(Clone, Copy)]
pub(super) struct Target {
	pub(super) id: SortableId,
	pub(super) generation: Option<SortableId>,
}

impl Target {
	pub(super) fn current(id: SortableId) -> Self {
		Self {
			id,
			generation: None,
		}
	}
}

/// Read checkpoints without sending signals.
pub struct ReadCheckpoints;
/// Enqueue signals without reading checkpoints.
pub struct SendSignals;
/// Apply conditional commands and read their accepted checkpoints.
pub struct ApplyCommands;

/// Access to one exact incarnation for one operation. A recycled ID appears
/// missing. A handle retains its grant until dropped. For revocable grants,
/// check current ownership and membership with the operation in one
/// transaction and keep this handle inside that authorization boundary.
pub struct PgMachineInstance<M: Machine, C, Access> {
	machine: PgMachine<M, C>,
	instance: MachineInstance,
	access: PhantomData<Access>,
}

impl<M: Machine, C, Access> Clone for PgMachineInstance<M, C, Access> {
	fn clone(&self) -> Self {
		Self {
			machine: self.machine.clone(),
			instance: self.instance.clone(),
			access: PhantomData,
		}
	}
}

impl<M: Machine, C, Access> PgMachineInstance<M, C, Access> {
	/// The full address this operation is bound to. An address alone is
	/// never an authorization to read or operate on the instance.
	pub fn instance(&self) -> &MachineInstance {
		&self.instance
	}

	fn target(&self) -> Target {
		Target {
			id: self.instance.id,
			generation: Some(self.instance.generation),
		}
	}
}

impl<M: Machine, C> PgMachine<M, C> {
	fn bind_instance<Access>(
		&self,
		instance: &MachineInstance,
	) -> Result<PgMachineInstance<M, C, Access>, InvalidInputError> {
		if instance.installation != self.ctx.installation_id || instance.kind != self.kind {
			return Err(InvalidInputError::new(
				"instance",
				"instance belongs to another installation or machine kind",
			));
		}
		Ok(PgMachineInstance {
			machine: self.clone(),
			instance: instance.clone(),
			access: PhantomData,
		})
	}

	/// Issue a reader only after authorizing disclosure of this exact instance.
	pub fn instance_reader(
		&self,
		instance: &MachineInstance,
	) -> Result<PgMachineInstance<M, C, ReadCheckpoints>, InvalidInputError> {
		self.bind_instance(instance)
	}

	/// Issue a sender only after authorizing signals to this exact instance.
	pub fn instance_signals(
		&self,
		instance: &MachineInstance,
	) -> Result<PgMachineInstance<M, C, SendSignals>, InvalidInputError> {
		self.bind_instance(instance)
	}

	/// Authorize both conditional changes and disclosure of accepted checkpoints
	/// before issuing this handle.
	pub fn instance_commands(
		&self,
		instance: &MachineInstance,
	) -> Result<PgMachineInstance<M, C, ApplyCommands>, InvalidInputError> {
		self.bind_instance(instance)
	}
}

impl<M: Machine, C: Error + Send + Sync + 'static> PgMachineInstance<M, C, ReadCheckpoints> {
	/// Read a checkpoint only if the bound incarnation is still retained.
	pub async fn snapshot(
		&self,
		database: impl Database<Read>,
	) -> Result<Option<MachineSnapshot<M::State>>, ParanoidError> {
		self.machine.snapshot_target(database, self.target()).await
	}
}

impl<M: Machine, C: Error + Send + Sync + 'static> PgMachineInstance<M, C, SendSignals> {
	/// Deliver to the bound incarnation, regardless of checkpoint revision.
	pub async fn signal(
		&self,
		database: impl Database<Write>,
		key: &RecordKey,
		signal: &M::Signal,
	) -> Result<SignalDelivery, ParanoidError>
	where
		M::Signal: Eq,
	{
		self.machine
			.signal_target(database, self.target(), key, signal)
			.await
	}
}

impl<M: Machine, C: Error + Send + Sync + 'static> PgMachineInstance<M, C, ApplyCommands> {
	/// Require this incarnation and the expected checkpoint revision.
	pub async fn signal_if_current(
		&self,
		database: impl Database<Write>,
		revision: MachineRevision,
		key: &RecordKey,
		signal: &M::Signal,
	) -> Result<CommandDelivery<M::State>, crate::TaskError<M::Error>>
	where
		M::Signal: Eq,
		M::State: PartialEq,
	{
		self.machine
			.command_target(database, self.target(), revision, key, signal)
			.await
	}
}
