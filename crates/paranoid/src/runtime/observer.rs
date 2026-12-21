//! Detached read-only observation of an existing Paranoid installation.
//!
//! [`DetachedObserver`] performs `SELECT`-only reads using any [`Database<Read>`] (`&Pool<Read>`,
//! `&Pool<Write>`, `&mut Tx<Read>`, or `&mut Tx<Write>`) without starting a
//! [`Paranoid`](super::Paranoid) runtime, registering in `paranoid_instances`, or spawning
//! background tasks. An observer survives runtime shutdown and live V1-to-V2 online upgrades.

use std::fmt;
use std::sync::Arc;

use primitives_rs::id::time_sortable::SortableId;

use crate::ParanoidError;
use crate::db::{Database, PgSchemaName, Read};
use crate::fleet::{CounterKey, LeaseKey, PgLeaseHolder};
use crate::installation::context::RuntimeContext;
use crate::installation::layout::{PgLayout, V1LegacyLayout};
use crate::installation::mode::SharedRuntimeMode;
use crate::installation::{PgInstallationState, RecordedInstallationIdentity};
use crate::kv::RecordNamespace;
use crate::machine::MachineVersionUsage;
use crate::mutation::MutationVersionUsage;
use crate::queue::PgQueueReader;
use crate::upgrade::admission::try_load_existing_installation;
use crate::upgrade::{PgUpgradeStatus, inspect_upgrade_detached};

/// Detached read-only observer for installation state, online upgrades, machine versions,
/// Queue jobs and dead letters, and Fleet snapshots without a running [`Paranoid`](super::Paranoid) runtime.
///
/// Every read operation accepts any [`Database<Read>`] (`&Pool<Read>`, `&Pool<Write>`,
/// `&mut Tx<Read>`, or `&mut Tx<Write>`), executes `SELECT`-only statements, and survives runtime
/// shutdown and live V1-to-V2 upgrades.
#[derive(Clone)]
pub struct DetachedObserver {
	installation_id: SortableId,
	layout: PgLayout,
	v1_layout: V1LegacyLayout,
	mode: SharedRuntimeMode,
}

impl DetachedObserver {
	/// Opens and validates an existing installation using a read-only transaction.
	///
	/// Missing installations fail with [`ParanoidErrorKind::NotFound`](crate::ParanoidErrorKind::NotFound).
	/// Opening never creates tables or registers a runtime instance.
	pub async fn open(
		database: impl Database<Read>,
		schema: PgSchemaName,
		identity: RecordedInstallationIdentity,
	) -> Result<Self, ParanoidError> {
		let layout = PgLayout::new(&schema);
		let v1_layout = V1LegacyLayout::new(&schema);
		let opened =
			try_load_existing_installation(database, &layout, &v1_layout, identity).await?;
		let Some(installation) = opened else {
			return Err(ParanoidError::not_found(
				"the schema has no recorded Paranoid installation",
			));
		};
		Ok(Self {
			installation_id: installation.installation_id,
			layout: installation.layout,
			v1_layout: installation.v1_layout,
			mode: SharedRuntimeMode::new(
				installation.installation_id,
				installation.storage.mode(),
				None,
			),
		})
	}

	/// Builds a detached observer from a live runtime's shared storage state.
	///
	/// The observer tracks storage transitions independently and survives runtime shutdown.
	pub(crate) fn from_context(ctx: &Arc<RuntimeContext>) -> Self {
		Self {
			installation_id: ctx.installation_id,
			layout: ctx.layout.clone(),
			v1_layout: ctx.v1_layout.clone(),
			mode: ctx.mode.detached(),
		}
	}

	/// Returns the verified installation ID.
	pub fn installation_id(&self) -> SortableId {
		self.installation_id
	}

	/// Returns the PostgreSQL schema observed by this handle.
	pub fn schema(&self) -> &PgSchemaName {
		self.layout.schema()
	}

	/// Inspects what is recorded in the installation schema without modifying the database.
	pub async fn inspect_state(
		&self,
		database: impl Database<Read>,
	) -> Result<PgInstallationState, ParanoidError> {
		self.mode
			.read(
				database,
				crate::contract::constants::DB_INSTALLATION_INSPECT_LABEL,
				&self.layout,
				&self.v1_layout,
				async |tx| {
					Ok(match tx.storage_mode() {
						crate::installation::mode::RuntimeMode::V1Coexisting => {
							PgInstallationState::LegacyV1
						}
						_ => PgInstallationState::Current,
					})
				},
			)
			.await
	}

	/// Inspects the installation's online upgrade status without modifying the database.
	pub async fn inspect_upgrade(
		&self,
		database: impl Database<Read>,
	) -> Result<PgUpgradeStatus, ParanoidError> {
		inspect_upgrade_detached(database, &self.layout, &self.v1_layout, &self.mode, None).await
	}

	/// Inspect one machine kind without registering a worker or reading application payloads.
	/// Returns `None` if machine storage or this kind has never been installed.
	/// An unsupported machine protocol fails with
	/// [`UnsupportedFormatVersion`](crate::ParanoidErrorKind::UnsupportedFormatVersion).
	pub async fn inspect_machine_versions(
		&self,
		database: impl Database<Read>,
		kind: &RecordNamespace,
	) -> Result<Option<MachineVersionUsage>, ParanoidError> {
		self.mode
			.read(
				database,
				crate::contract::constants::MACHINE_INSPECT_VERSIONS_LABEL,
				&self.layout,
				&self.v1_layout,
				async |tx| crate::machine::inspect_machine_versions(tx, &self.layout, kind).await,
			)
			.await
	}

	/// Inspect active mutation writers, required readers and key retention.
	pub async fn inspect_mutation_versions(
		&self,
		database: impl Database<Read>,
		kind: &RecordNamespace,
	) -> Result<Option<MutationVersionUsage>, ParanoidError> {
		self.mode
			.read(
				database,
				crate::contract::constants::MUTATION_INSPECT_LABEL,
				&self.layout,
				&self.v1_layout,
				async |tx| crate::mutation::inspect_mutation_versions(tx, &self.layout, kind).await,
			)
			.await
	}

	/// Returns a detached read-only Queue handle for job, dead-letter, and pause inspection.
	pub fn queue(&self) -> PgQueueReader {
		PgQueueReader::from_observer(
			self.layout.clone(),
			self.v1_layout.clone(),
			self.mode.clone(),
		)
	}

	/// Fetches a counter's current value. An absent counter has value `0`.
	pub async fn fetch_counter_value(
		&self,
		database: impl Database<Read>,
		key: &CounterKey,
	) -> Result<i64, ParanoidError> {
		crate::fleet::counter::fetch_counter_value_detached(
			database,
			&self.layout,
			&self.v1_layout,
			&self.mode,
			key,
			None,
		)
		.await
	}

	/// Fetches a lease's live holder at the database clock reading.
	///
	/// The returned holder snapshot grants no mutation authority.
	pub async fn fetch_live_lease_holder(
		&self,
		database: impl Database<Read>,
		key: &LeaseKey,
	) -> Result<Option<PgLeaseHolder>, ParanoidError> {
		crate::fleet::lease::fetch_live_lease_holder_detached(
			database,
			&self.layout,
			&self.v1_layout,
			&self.mode,
			key,
		)
		.await
	}
}

impl fmt::Debug for DetachedObserver {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("DetachedObserver")
			.field("installation_id", &self.installation_id)
			.field("schema", &self.layout.schema().as_str())
			.finish()
	}
}
