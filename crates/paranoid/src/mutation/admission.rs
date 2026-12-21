use super::*;
use crate::installation::writer::WriterContract;
use primitives_rs::crypto::encryption::MAX_PLAINTEXT_LEN;

impl WriterContract for MutationContract {
	fn writer_key(&self) -> Option<&crate::contract::WriterKeyContract> {
		Some(&self.writer_key)
	}
}

impl MutationContract {
	// A new writer can migrate the representation, but each issued window
	// retains its byte budget for execution and subsequent rewrites.
	pub(super) fn with_window_limits(
		mut self,
		(command, outcome): (i64, i64),
	) -> Result<Self, ParanoidError> {
		self.command_bytes = command.try_into().map_err(|_| invalid_row())?;
		self.outcome_bytes = outcome.try_into().map_err(|_| invalid_row())?;
		Ok(self)
	}
	pub(super) fn decode(bytes: &[u8]) -> Result<Self, ParanoidError> {
		serde_json::from_slice(bytes)
			.map_err(|_| ParanoidError::unsupported_version("unknown mutation contract"))
	}
	fn check_identity(&self, other: &Self) -> Result<(), ParanoidError> {
		if self.schemas != other.schemas
			|| (self.behavior == other.behavior
				&& (self.submission_micros != other.submission_micros
					|| self.recovery_micros != other.recovery_micros
					|| self.window_capacity != other.window_capacity
					|| self.action_capacity != other.action_capacity
					|| self.command_bytes != other.command_bytes
					|| self.outcome_bytes != other.outcome_bytes))
		{
			return Err(ParanoidError::config_mismatch(
				"incompatible mutation schemas or policy for this behavior",
			));
		}
		for (left, right) in [(self.command, other.command), (self.outcome, other.outcome)] {
			if left.unsigned_abs() == right.unsigned_abs() && left != right {
				return Err(ParanoidError::unsupported_version(
					"mutation representation formats disagree",
				));
			}
		}
		Ok(())
	}
}

impl<M: MutationPolicy, C, Role> Registered<M, C, Role> {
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
	fn check_retained(&self, versions: &maintenance::StoredVersions) -> Result<(), ParanoidError> {
		for &version in &versions.commands {
			crate::installation::codec::require_reader(&self.command, version)?;
		}
		for &version in &versions.outcomes {
			crate::installation::codec::require_reader(&self.outcome, version)?;
		}
		for Bytea(tag) in versions.token_keys.iter().chain(&versions.receipt_keys) {
			self.protection(tag)?;
		}
		Ok(())
	}
}

impl<M: Mutation, C> Registered<M, C> {
	pub(super) async fn prepare(
		ctx: Arc<RuntimeContext>,
		config: PgMutationConfig<M, C>,
	) -> Result<Self, ParanoidError> {
		let behavior = config.operation.behavior_version();
		let mut prior = std::collections::BTreeSet::new();
		for version in config
			.previous_behaviors
			.iter()
			.map(Mutation::behavior_version)
		{
			if version >= behavior || !prior.insert(version) {
				return Err(ParanoidError::invalid_input(
					"previous_behaviors",
					"expected distinct earlier behavior versions",
				));
			}
		}
		if config.kind.as_bytes().len() > 1024 {
			return Err(ParanoidError::invalid_input(
				"kind",
				"mutation kind exceeds the index bound",
			));
		}
		if config.max_command_bytes.max(config.max_outcome_bytes).get() as usize > MAX_PLAINTEXT_LEN
		{
			return Err(ParanoidError::invalid_input(
				"payload",
				"mutation payload limit exceeds the envelope bound",
			));
		}
		let finite_micros = |ttl: Ttl| {
			ttl.positive_micros().ok_or_else(|| {
				ParanoidError::invalid_input("retention", "mutation periods must be finite")
			})
		};
		let submission_micros = finite_micros(config.submission_period)?;
		let recovery_micros = finite_micros(config.recovery_period)?;
		let combined_micros = submission_micros.cast_unsigned() + recovery_micros.cast_unsigned();
		if std::time::Duration::from_micros(combined_micros) > c::MAX_DATABASE_DELAY {
			return Err(ParanoidError::invalid_input(
				"retention",
				"the combined submission and recovery periods exceed the database clock range",
			));
		}
		let (writer_key, keys) =
			config
				.keys
				.derive(&ctx, config.kind.as_bytes(), c::MUTATION_KEY_PURPOSE)?;
		let keys = codec::protections(keys)?;
		let target = MutationContract {
			behavior: behavior.0.get(),
			schemas: [
				config.command.schema.identifier().into(),
				config.outcome.schema.identifier().into(),
			],
			command: config.command.writer()?,
			outcome: config.outcome.writer()?,
			writer_key,
			submission_micros,
			recovery_micros,
			window_capacity: config.window_capacity.get(),
			action_capacity: config.action_capacity.get(),
			command_bytes: config.max_command_bytes.get(),
			outcome_bytes: config.max_outcome_bytes.get(),
		};
		let storage = Storage::install(&ctx).await?;
		let operation = Registered {
			registration: ReaderRegistration::Joining,
			ctx,
			storage,
			kind: config.kind,
			policy: config.operation,
			command: config.command.schema.clone(),
			outcome: config.outcome.schema.clone(),
			role: Writer {
				target,
				previous_behaviors: config.previous_behaviors,
				command: config.command,
				outcome: config.outcome,
			},
			keys,
		};
		Ok(operation)
	}
	fn check_target(&self, active: &MutationContract) -> Result<(), ParanoidError> {
		self.role.target.check_identity(active)?;
		if self.role.target.behavior < active.behavior
			|| self.role.target.command.unsigned_abs() < active.command.unsigned_abs()
			|| self.role.target.outcome.unsigned_abs() < active.outcome.unsigned_abs()
		{
			return Err(ParanoidError::unsupported_version(
				"cannot downgrade an active mutation writer",
			));
		}
		Ok(())
	}
	fn check_writer(&self, active: &MutationContract) -> Result<(), ParanoidError> {
		self.check_target(active)?;
		self.definition(behavior_version(i64::from(active.behavior))?)?;
		self.protection(&active.writer_key.tag)?;
		self.role.command.require_writer(active.command)?;
		self.role.outcome.require_writer(active.outcome)
	}
	pub(super) async fn register(&self) -> Result<ReaderRegistration, ParanoidError> {
		let label = c::MUTATION_OPEN_LABEL;
		let registry = self.registry(label);
		let target = self.role.target.writer_target();
		registry
			.run_registration(
				async |tx| {
					self.storage.check_protocol(tx, label).await?;
					registry.ensure_kind(tx, &target).await
				},
				async |tx| {
					// An idle installation may have no process running cleanup.
					// Persist elapsed deadlines before retiring an old behavior.
					self.fence_due_windows(tx, label).await?;
					let versions = self
						.storage
						.versions(
							tx,
							&self.ctx.layout,
							&self.kind,
							maintenance::VersionCheck::Register,
						)
						.await?
						.ok_or_else(invalid_row)?;
					let active = MutationContract::decode(&versions.active.0)?;
					self.check_target(&active)?;
					registry
						.register_key(
							tx,
							&versions.key_target.as_ref().ok_or_else(invalid_row)?.0,
							&active,
							&target,
						)
						.await?;
					self.protection(&active.writer_key.tag)?;
					self.check_retained(&versions)?;
					// Readers check pending targets under this same lock. Later
					// promotion requires a target that passed both checks.
					for Bytea(bytes) in versions.recovery_readers {
						let reader = MutationReaderContract::decode(&bytes)?;
						reader.check(&self.role.target)?;
					}
					for Bytea(target) in versions.targets {
						self.role
							.target
							.check_identity(&MutationContract::decode(&target)?)?;
					}
					for behavior in versions.behaviors {
						self.definition(behavior_version(behavior)?)?;
					}
					let registration_id = registry.register(tx, &target).await?;
					if target.differs_from(&versions.active.0)
						&& !registry
							.promote(registration_id, tx, &active, &target)
							.await?
					{
						self.check_writer(&active)?;
					}
					Ok(registration_id)
				},
			)
			.await
	}
	pub(super) async fn admit(
		&self,
		tx: &mut Tx<'_, Write>,
		label: &'static str,
		admission: Admission,
	) -> Result<MutationContract, ParanoidError> {
		self.registry(label)
			.admit(tx, &self.role.target, Storage::check, admission, |bytes| {
				let active = MutationContract::decode(bytes)?;
				self.check_writer(&active)?;
				Ok(active)
			})
			.await
	}
}

impl MutationReaderContract {
	pub(super) fn new<Command, Outcome, C>(
		command: &StateSchema<Command, C>,
		outcome: &StateSchema<Outcome, C>,
		keys: &[codec::Protection],
	) -> Result<Self, ParanoidError> {
		use crate::installation::codec::reader_versions;
		let mut key_tags = keys.iter().map(|key| key.tag.clone()).collect::<Vec<_>>();
		key_tags.sort_unstable();
		Ok(Self {
			schemas: [command.identifier().into(), outcome.identifier().into()],
			commands: reader_versions(command)?,
			outcomes: reader_versions(outcome)?,
			key_tags,
		})
	}
	fn encode(&self) -> Vec<u8> {
		serde_json::to_vec(self)
			.expect("mutation reader capabilities contain only serializable fields")
	}
	fn decode(bytes: &[u8]) -> Result<Self, ParanoidError> {
		serde_json::from_slice(bytes)
			.map_err(|_| ParanoidError::unsupported_version("unknown mutation reader contract"))
	}
	fn check(&self, writer: &MutationContract) -> Result<(), ParanoidError> {
		if self.schemas != writer.schemas
			|| !self.commands.contains(&writer.command)
			|| !self.outcomes.contains(&writer.outcome)
			|| !self.key_tags.contains(&writer.writer_key.tag)
		{
			return Err(ParanoidError::unsupported_version(
				"mutation recovery cannot read an admitted writer",
			));
		}
		Ok(())
	}
}

impl<P: MutationPolicy, C> Registered<P, C, MutationReaderContract> {
	pub(super) async fn register_recovery(&self) -> Result<ReaderRegistration, ParanoidError> {
		use crate::installation::{layout::relation_exists, mode::RuntimeMode};
		let label = c::MUTATION_OPEN_LABEL;
		let registry = self.registry(label);
		registry
			.run_registration(
				async |tx| {
					if tx.storage_mode() != RuntimeMode::V2Native
						|| !relation_exists(tx, &self.storage.protocol).await?
					{
						return Err(ParanoidError::precondition_failed(
							"mutation storage is unavailable for recovery",
						));
					}
					self.storage.check_protocol(tx, label).await
				},
				async |tx| {
					let versions = self
						.storage
						.versions(
							tx,
							&self.ctx.layout,
							&self.kind,
							maintenance::VersionCheck::Register,
						)
						.await?
						.ok_or_else(invalid_row)?;
					self.check_retained(&versions)?;
					for Bytea(bytes) in std::iter::once(versions.active).chain(versions.targets) {
						self.role.check(&MutationContract::decode(&bytes)?)?;
					}
					self.store_reader(tx).await
				},
			)
			.await
	}

	async fn store_reader(&self, tx: &mut Tx<'_, Write>) -> Result<i64, ParanoidError> {
		let sql = audited_sql!(
			"INSERT INTO {readers} AS registered(kind,instance_id,recovery) VALUES ($1,$2,$3) \
			 ON CONFLICT(kind,instance_id) DO UPDATE SET recovery=EXCLUDED.recovery \
			 WHERE registered.recovery IS NULL OR registered.recovery OPERATOR(pg_catalog.=) EXCLUDED.recovery \
			 RETURNING registration_id",
			readers = &self.storage.readers
		);
		let capabilities = self.role.encode();
		tx.fetch_optional_scalar::<i64>(
			c::MUTATION_OPEN_LABEL,
			owned_portable_query(sql)
				.bind_validated(self.kind.as_bytes())
				.bind_validated(self.ctx.instance_id.as_bytes().as_slice())
				.bind_validated(capabilities.as_slice()),
		)
		.await?
		.ok_or_else(|| {
			ParanoidError::config_mismatch(
				"one runtime cannot register conflicting recovery capabilities for a kind",
			)
		})
	}
}

impl<P: MutationPolicy, C, Role> Registered<P, C, Role> {
	pub(super) async fn admit_recovery(
		&self,
		tx: &mut Tx<'_, Write>,
		label: &'static str,
	) -> Result<(), ParanoidError> {
		let registry = self.registry(label);
		registry
			.lock_admission(tx, Storage::check, Admission::Maintenance)
			.await?;
		let bytes = registry.active_contract(tx).await?;
		let active = MutationContract::decode(&bytes)?;
		if active.schemas != [self.command.identifier(), self.outcome.identifier()] {
			return Err(ParanoidError::unsupported_version(
				"incompatible mutation schemas",
			));
		}
		crate::installation::codec::require_reader(&self.command, active.command)?;
		crate::installation::codec::require_reader(&self.outcome, active.outcome)?;
		self.protection(&active.writer_key.tag)?;
		Ok(())
	}
}
