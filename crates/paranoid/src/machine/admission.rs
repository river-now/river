//! A process advertises exactly one target per kind until it unregisters.
//! Registration fences writers while it checks retained representations.
//! Promotion may overlap writes because all remaining participants support
//! both formats. A later registration always waits for those writes too.
use super::*;
use crate::db::Tx;
use crate::installation::writer::{Admission, WriterContract};

impl WriterContract for MachineContract {
	fn writer_key(&self) -> Option<&crate::contract::WriterKeyContract> {
		self.writer_key.as_ref()
	}
}

impl MachineContract {
	pub(super) fn operation(&self) -> Option<OperationLimits> {
		match self.limits {
			MachineLimits::Workflow { .. } => None,
			MachineLimits::Operation(limits) => Some(limits),
		}
	}

	pub(super) fn decode(bytes: &[u8]) -> Result<Self, ParanoidError> {
		serde_json::from_slice(bytes)
			.map_err(|_| ParanoidError::unsupported_version("unknown machine contract"))
	}

	fn representations(&self) -> impl Iterator<Item = i32> {
		std::iter::once(self.state).chain(
			self.signal
				.iter()
				.chain(self.effect.iter())
				.map(|slot| slot.version),
		)
	}

	fn check_identity(&self, other: &Self) -> Result<(), ParanoidError> {
		if self.state_schema != other.state_schema
			|| self.signal.as_ref().map(|slot| &slot.schema)
				!= other.signal.as_ref().map(|slot| &slot.schema)
			|| self.effect.as_ref().map(|slot| &slot.schema)
				!= other.effect.as_ref().map(|slot| &slot.schema)
			|| self.operation().is_some() != other.operation().is_some()
		{
			return Err(ParanoidError::config_mismatch(
				"machine schemas or channels differ",
			));
		}
		if self.behavior == other.behavior
			&& (self.limits != other.limits || self.terminal_micros != other.terminal_micros)
		{
			return Err(ParanoidError::config_mismatch(
				"change machine retention and capacity with a new behavior",
			));
		}
		if self
			.representations()
			.zip(other.representations())
			.any(|(left, right)| left.unsigned_abs() == right.unsigned_abs() && left != right)
		{
			return Err(ParanoidError::unsupported_version(
				"machine representation formats disagree for the same version",
			));
		}
		Ok(())
	}
}

impl<M: Machine, C> PgMachine<M, C> {
	pub(super) async fn prepare(
		ctx: Arc<RuntimeContext>,
		kind: RecordNamespace,
		config: Definition<M, C>,
		limits: MachineLimits,
		terminal_retention: Ttl,
		encryption: MachineEncryption,
	) -> Result<Self, ParanoidError> {
		let behavior = config.machine.behavior_version();
		let mut previous = std::collections::BTreeSet::new();
		for version in config
			.previous_behaviors
			.iter()
			.map(Machine::behavior_version)
		{
			if version >= behavior || !previous.insert(version) {
				return Err(ParanoidError::invalid_input(
					"previous_behaviors",
					"expected distinct earlier behavior versions",
				));
			}
		}
		if kind.as_bytes().len() > super::codec::MAX_IDENTIFIER_BYTES {
			return Err(ParanoidError::invalid_input(
				"kind",
				"machine kind exceeds the key size bound",
			));
		}
		let (writer_key, keys) = match encryption {
			MachineEncryption::Plain => (None, Vec::new()),
			MachineEncryption::Encrypted(keys) => {
				use crate::installation::writer::ScopedKey;
				let (target, keys) = keys.derive(&ctx, kind.as_bytes(), c::MACHINE_KEY_PURPOSE)?;
				let keys = keys
					.into_iter()
					.map(|ScopedKey { tag, root }| {
						let data = root
							.derive_child_keyset(c::MACHINE_PAYLOAD_PURPOSE)
							.map_err(|error| {
								ParanoidError::internal_with_source(
									"machine key derivation failed",
									error,
								)
							})?;
						Ok(Protection { tag, data })
					})
					.collect::<Result<Vec<_>, ParanoidError>>()?;
				(Some(target), keys)
			}
		};
		let target = MachineContract {
			behavior: behavior.0.get(),
			state: config.state.writer()?,
			state_schema: config.state.schema.identifier().into(),
			signal: config.signal.contract()?,
			effect: config.effect.contract()?,
			limits,
			writer_key,
			terminal_micros: finite_retention(terminal_retention)?,
		};
		Ok(Self {
			registration: ReaderRegistration::Joining,
			kind,
			storage: Arc::new(Storage::install(&ctx).await?),
			config: Arc::new(config),
			keys: keys.into(),
			ctx,
			reads: None,
			target: Arc::new(target),
		})
	}

	fn validate_target(&self, active: &MachineContract) -> Result<(), ParanoidError> {
		let target = &self.target;
		if target.writer_key.is_some() != active.writer_key.is_some() {
			return Err(ParanoidError::config_mismatch("machine encryption differs"));
		}
		if let Some(key) = &active.writer_key {
			self.protection(&key.tag)?;
		}
		target.check_identity(active)?;
		if active.behavior > target.behavior
			|| active
				.representations()
				.zip(target.representations())
				.any(|(prior, next)| prior.unsigned_abs() > next.unsigned_abs())
		{
			return Err(ParanoidError::unsupported_version(
				"cannot downgrade an active machine writer",
			));
		}
		Ok(())
	}

	pub(super) fn validate_contract(&self, active: &MachineContract) -> Result<(), ParanoidError> {
		self.validate_target(active)?;
		self.behavior(behavior_version(i64::from(active.behavior))?)?;
		self.config.state.require_writer(active.state)?;
		if let Some(slot) = &active.signal {
			self.config.signal.codec()?.require_writer(slot.version)?;
		}
		if let Some(slot) = &active.effect {
			self.config.effect.codec()?.require_writer(slot.version)?;
		}
		Ok(())
	}

	fn registry(&self, label: &'static str) -> crate::installation::writer::WriterRegistry<'_> {
		crate::installation::writer::WriterRegistry {
			registration: self.registration,
			ctx: &self.ctx,
			kind: self.kind.as_bytes(),
			protocol: &self.storage.protocol,
			kinds: &self.storage.kinds,
			readers: &self.storage.readers,
			label,
		}
	}
	pub(super) async fn register(&self) -> Result<ReaderRegistration, ParanoidError> {
		let label = c::MACHINE_OPEN_LABEL;
		let storage = &self.storage;
		let registration = self.registry(label);
		let target = self.target.writer_target();
		registration
			.run_registration(
				async |tx| {
					storage.check_protocol(tx).await?;
					registration.ensure_kind(tx, &target).await
				},
				async |tx| {
					// Take the snapshot after acquiring the lock so it includes
					// every writer and registration we had to wait for.
					let versions = storage
						.versions(
							tx,
							&self.ctx.layout,
							&self.kind,
							inspection::VersionCheck::Registration,
						)
						.await?
						.ok_or_else(invalid_row)?;
					let Bytea(bytes) = versions.active;
					let prior = MachineContract::decode(&bytes)?;
					self.validate_target(&prior)?;
					registration
						.register_key(
							tx,
							&versions.key_target.as_ref().ok_or_else(invalid_row)?.0,
							&prior,
							&target,
						)
						.await?;
					// Pending behaviors and representations have stable meanings
					// even before any instance is written with the new versions.
					for Bytea(target) in versions.targets {
						self.target
							.check_identity(&MachineContract::decode(&target)?)?;
					}
					for Bytea(tag) in versions.keys {
						self.protection(&tag)?;
					}
					for behavior in versions.behaviors {
						self.behavior(behavior_version(behavior)?)?;
					}
					for state in versions.states {
						self.config.state.require_reader(state)?;
					}
					for signal in versions.signals {
						self.config.signal.codec()?.require_reader(signal)?;
					}
					for effect in versions.effects {
						self.config.effect.codec()?.require_reader(effect)?;
					}
					let registration_id = registration.register(tx, &target).await?;
					if target.differs_from(&bytes)
						&& !self
							.registry(c::MACHINE_ADMIT_LABEL)
							.promote(registration_id, tx, &prior, &target)
							.await?
					{
						self.validate_contract(&prior)?;
					}
					Ok(registration_id)
				},
			)
			.await
	}

	pub(super) async fn admit(
		&self,
		tx: &mut Tx<'_, Write>,
	) -> Result<MachineContract, ParanoidError> {
		self.admit_for(tx, Admission::Execution).await
	}

	pub(super) async fn admit_maintenance(
		&self,
		tx: &mut Tx<'_, Write>,
	) -> Result<(), ParanoidError> {
		let active = self.admit_for(tx, Admission::Maintenance).await?;
		if active.representations().ne(self.target.representations())
			|| active.writer_key != self.target.writer_key
		{
			return Err(ParanoidError::precondition_failed(
				"machine payload maintenance requires the target codecs and writer key to be active",
			));
		}
		Ok(())
	}

	pub(super) async fn admit_for(
		&self,
		tx: &mut Tx<'_, Write>,
		admission: Admission,
	) -> Result<MachineContract, ParanoidError> {
		self.registry(c::MACHINE_ADMIT_LABEL)
			.admit(
				tx,
				self.target.as_ref(),
				Storage::check,
				admission,
				|bytes| {
					let active = MachineContract::decode(bytes)?;
					self.validate_contract(&active)?;
					Ok(active)
				},
			)
			.await
	}
}
