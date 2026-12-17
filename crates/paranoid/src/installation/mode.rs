//! Runtime storage mode and upgrade metadata for rolling upgrades from V1.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use crate::installation::lifecycle::RuntimeLifecycle;
use crate::installation::recovery::{QueueDeadLetterPolicy, V1QueueRecovery};
use primitives_rs::encoding::binary_to_text::{ByteEncoding, DecodeOptions};
use primitives_rs::id::time_sortable::SortableId;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::contract::constants as c;
use crate::db::{AccessMode, DatabaseError, PgIdentifier, PgQualifiedTableName, PgSchemaName, Tx};
use crate::installation::layout::V1LegacyLayout;

/// Minimum Paranoid storage format era that a running process must remain compatible with.
///
/// Paranoid runs all internal storage upgrades automatically in the background once every live
/// process in the installation declares a compatibility epoch at or above the next storage format.
/// Keep this value pinned to the prior storage format during the first rollout of a
/// format-changing Paranoid release to preserve rollback to binaries from that prior era, and
/// raise it to the newer variant in a later deployment when you are ready to close that rollback
/// window.
///
/// Normal crate releases and purely additive tables (such as rate limiters) do not change the
/// storage format era.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum PgStorageCompatibility {
	/// Stay compatible with five-table v1 installations (`0.0.1-pre.0` through `0.0.1-pre.14`,
	/// including `imported_v10` installations at `source_data_retired`). While any live instance
	/// declares `V1`, Paranoid preserves the supported V1 data and leaves V1 writers active.
	/// The bridge supports core raw storage, queues, counters, leases, component registrations,
	/// and at most one cache namespace and one throttler namespace.
	V1,
	/// Target the V2 dedicated-table storage format. Once every live v1 instance has drained and
	/// every live V2 instance declares `V2`, Paranoid automatically cuts over, backfills remaining
	/// legacy rows in bounded background batches, validates constraints, and drops legacy data tables.
	V2,
}

impl PgStorageCompatibility {
	/// Returns the numeric storage-epoch identifier recorded in `paranoid_instances`.
	pub(crate) const fn storage_epoch(self) -> i32 {
		match self {
			Self::V1 => c::PARANOID_STORAGE_EPOCH_V1,
			Self::V2 => c::PARANOID_STORAGE_EPOCH_V2,
		}
	}
}

/// The V2 upgrade records the verified layout. It never stores arbitrary
/// names for the tables that the migration will read or drop.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RetiredV10Source {
	pub(crate) fleet_root: String,
}

impl RetiredV10Source {
	fn table(schema: &PgSchemaName, name: &'static str) -> PgQualifiedTableName {
		PgQualifiedTableName::new(
			schema.clone(),
			PgIdentifier::new(name).expect("valid pre.10 name"),
		)
	}

	pub(crate) fn ledger(&self, schema: &PgSchemaName) -> PgQualifiedTableName {
		Self::table(schema, c::V10_BOOTSTRAP_SCHEMA_LEDGER_TABLE)
	}

	// V1 imported custom registrations by excluding these exact pairs.
	// A component name alone has no reserved meaning.
	pub(crate) fn internal_ledger_entries(
		&self,
		schema: &PgSchemaName,
	) -> [(&'static str, String); 7] {
		let part = |label, name| format!("{label}={}", Self::table(schema, name).quoted());
		let protocol = part(c::V10_PROTOCOL_TABLE_KEY, c::V10_BOOTSTRAP_PROTOCOL_TABLE);
		[
			(c::V10_SCHEMA_COMPONENT_PROTOCOL, protocol.clone()),
			(c::V10_SCHEMA_COMPONENT_IMPORT_BINDING, protocol),
			(
				c::V10_SCHEMA_COMPONENT_SCHEMA_LEDGER,
				part(c::V10_TABLE_KEY, c::V10_BOOTSTRAP_SCHEMA_LEDGER_TABLE),
			),
			(
				c::V10_SCHEMA_COMPONENT_KV,
				part(c::V10_TABLE_KEY, c::V10_BOOTSTRAP_KV_TABLE),
			),
			(
				c::V10_SCHEMA_COMPONENT_KV,
				part(c::V10_TABLE_KEY, c::V10_BOOTSTRAP_FLEET_STATE_TABLE),
			),
			(
				c::V10_SCHEMA_COMPONENT_FLEET,
				format!(
					"{}={};{};{};{}",
					c::V10_FLEET_ROOT_KEY,
					self.fleet_root,
					part(c::V10_STATE_TABLE_KEY, c::V10_BOOTSTRAP_FLEET_STATE_TABLE),
					part(
						c::V10_COORDINATION_TABLE_KEY,
						c::V10_BOOTSTRAP_FLEET_COORDINATION_TABLE
					),
					part(
						c::V10_FENCING_COUNTER_TABLE_KEY,
						c::V10_BOOTSTRAP_FLEET_FENCING_COUNTER_TABLE
					)
				),
			),
			(
				c::V10_SCHEMA_COMPONENT_QUEUE,
				format!(
					"{};{};{}",
					part(c::V10_JOBS_TABLE_KEY, c::V10_BOOTSTRAP_QUEUE_JOBS_TABLE),
					part(
						c::V10_DEAD_LETTER_TABLE_KEY,
						c::V10_BOOTSTRAP_QUEUE_DEAD_LETTER_TABLE
					),
					part(c::V10_PAUSE_TABLE_KEY, c::V10_BOOTSTRAP_QUEUE_PAUSE_TABLE)
				),
			),
		]
	}

	pub(crate) fn drop_order(&self, schema: &PgSchemaName) -> [PgQualifiedTableName; 9] {
		[
			c::V10_BOOTSTRAP_QUEUE_PAUSE_TABLE,
			c::V10_BOOTSTRAP_QUEUE_DEAD_LETTER_TABLE,
			c::V10_BOOTSTRAP_QUEUE_JOBS_TABLE,
			c::V10_BOOTSTRAP_FLEET_FENCING_COUNTER_TABLE,
			c::V10_BOOTSTRAP_FLEET_COORDINATION_TABLE,
			c::V10_BOOTSTRAP_FLEET_STATE_TABLE,
			c::V10_BOOTSTRAP_KV_TABLE,
			c::V10_BOOTSTRAP_SCHEMA_LEDGER_TABLE,
			c::V10_BOOTSTRAP_PROTOCOL_TABLE,
		]
		.map(|name| Self::table(schema, name))
	}
}

/// Classification of one application namespace stored in legacy `paranoid_app`.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum V1AppScopeKind {
	Throttler,
	CacheEntry,
}

/// Persisted mapping of one `paranoid_app` namespace to its scope kind, stored inside
/// `paranoid_installation.upgrade_state` during cutover so backfill remains resumable after
/// `paranoid_control` is overwritten with the fence marker.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub(crate) struct V1AppScopeDescriptor {
	#[serde(rename = "namespace_hex", with = "namespace_hex")]
	pub(crate) namespace: Vec<u8>,
	#[serde(flatten)]
	pub(crate) kind: V1AppScopeKind,
}

impl V1AppScopeDescriptor {
	pub(crate) fn new(namespace: &[u8], kind: V1AppScopeKind) -> Self {
		Self {
			namespace: namespace.to_vec(),
			kind,
		}
	}
}

mod namespace_hex {
	use super::*;

	pub(super) fn serialize<S: Serializer>(
		namespace: &[u8],
		serializer: S,
	) -> Result<S::Ok, S::Error> {
		serializer.serialize_str(&ByteEncoding::HexLower.encode(namespace))
	}

	pub(super) fn deserialize<'de, D: Deserializer<'de>>(
		deserializer: D,
	) -> Result<Vec<u8>, D::Error> {
		let text = String::deserialize(deserializer)?;
		ByteEncoding::HexLower
			.decode(
				&text,
				DecodeOptions {
					max_decoded_size: text.len() / 2,
				},
			)
			.map_err(|_| serde::de::Error::custom("invalid lowercase hexadecimal byte string"))
	}
}

/// Legacy storage metadata that the cutover transaction records before backfill begins.
#[derive(Clone, Debug)]
pub(crate) struct V1BridgeRuntimeState {
	pub(crate) cutover_micros: i64,
	pub(crate) queue_recovery: V1QueueRecovery,
	pub(crate) app_scopes: Vec<V1AppScopeDescriptor>,
	pub(crate) retired_v10: Option<RetiredV10Source>,
}

/// Failure decoding `paranoid_installation.upgrade_state`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum RecordedUpgradeDecodeError {
	/// The phase is missing or unrecognized.
	Unsupported(String),
	/// A recognized phase has missing or malformed metadata.
	Decode(String),
}

impl std::fmt::Display for RecordedUpgradeDecodeError {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Unsupported(message) | Self::Decode(message) => formatter.write_str(message),
		}
	}
}

impl From<RecordedUpgradeDecodeError> for crate::error::ParanoidError {
	fn from(error: RecordedUpgradeDecodeError) -> Self {
		match error {
			RecordedUpgradeDecodeError::Unsupported(message) => {
				crate::error::ParanoidError::unsupported_version(message)
			}
			RecordedUpgradeDecodeError::Decode(message) => {
				crate::error::ParanoidError::invalid_state(message)
			}
		}
	}
}

/// Decoded contents of `paranoid_installation.upgrade_state`.
pub(crate) enum RecordedUpgrade {
	Idle,
	FromV1Migrating(V1BridgeRuntimeState),
	FromV1Draining(Option<RetiredV10Source>),
}

#[derive(Clone, Copy)]
pub(crate) struct InstallationVersions {
	pub(crate) schema_version: i32,
	pub(crate) min_protocol_version: i32,
}

impl RecordedUpgrade {
	pub(super) fn for_installation(
		versions: InstallationVersions,
		state: Option<&serde_json::Value>,
	) -> Result<Self, crate::ParanoidError> {
		let InstallationVersions {
			schema_version,
			min_protocol_version,
		} = versions;
		super::check_schema_version(schema_version)?;
		// Protocols 1 and 2 describe participant states during V1 migration.
		// A lower minimum cannot establish that the layout is readable.
		if min_protocol_version != c::PARANOID_PROTOCOL_VERSION {
			return Err(crate::ParanoidError::unsupported_version(format!(
				"unsupported native installation protocol {min_protocol_version}"
			)));
		}
		Ok(Self::decode(state)?)
	}

	pub(crate) fn decode(
		state: Option<&serde_json::Value>,
	) -> Result<Self, RecordedUpgradeDecodeError> {
		let Some(json) = state else {
			return Ok(Self::Idle);
		};
		match json
			.get(c::UPGRADE_STATE_FIELD_PHASE)
			.and_then(serde_json::Value::as_str)
		{
			Some(c::UPGRADE_PHASE_FROM_V1_MIGRATING) => {
				Ok(Self::FromV1Migrating(V1BridgeRuntimeState {
					cutover_micros: json[c::UPGRADE_STATE_FIELD_CUTOVER_MICROS]
						.as_i64()
						.ok_or_else(|| {
							RecordedUpgradeDecodeError::Decode(
								"missing or invalid V1 cutover timestamp".to_owned(),
							)
						})?,
					app_scopes: parse_app_scopes_from_upgrade_state(json)?,
					queue_recovery: {
						let (stale_micros, terminal_code): (i64, i16) = serde_json::from_value(
							json[c::UPGRADE_STATE_FIELD_QUEUE_RECOVERY].clone(),
						)
						.map_err(|error| {
							RecordedUpgradeDecodeError::Decode(format!(
								"invalid V1 queue recovery metadata: {error}"
							))
						})?;
						let terminal =
							QueueDeadLetterPolicy::from_code(terminal_code).ok_or_else(|| {
								RecordedUpgradeDecodeError::Decode(
									"invalid V1 terminal policy".into(),
								)
							})?;
						V1QueueRecovery::from_positive_micros(stale_micros, terminal).map_err(
							|error| RecordedUpgradeDecodeError::Decode(error.to_string()),
						)?
					},
					retired_v10: parse_retired_v10_from_upgrade_state(json)?,
				}))
			}
			Some(c::UPGRADE_PHASE_FROM_V1_DRAINING) => Ok(Self::FromV1Draining(
				parse_retired_v10_from_upgrade_state(json)?,
			)),
			Some(other) => Err(RecordedUpgradeDecodeError::Unsupported(format!(
				"unsupported upgrade_state phase {other:?}"
			))),
			None => Err(RecordedUpgradeDecodeError::Unsupported(
				"paranoid_installation.upgrade_state is missing string field phase".to_owned(),
			)),
		}
	}
}

/// Builds a JSON object for `paranoid_installation.upgrade_state`.
pub(crate) fn upgrade_state_json<const N: usize>(
	entries: [(&'static str, serde_json::Value); N],
) -> serde_json::Value {
	let mut object = serde_json::Map::with_capacity(N);
	for (key, value) in entries {
		object.insert(key.to_owned(), value);
	}
	serde_json::Value::Object(object)
}

/// Extracts and validates the persisted `app_scopes` descriptor array from
/// `paranoid_installation.upgrade_state`.
pub(crate) fn parse_app_scopes_from_upgrade_state(
	upgrade_state: &serde_json::Value,
) -> Result<Vec<V1AppScopeDescriptor>, RecordedUpgradeDecodeError> {
	let raw_scopes = upgrade_state
		.get(c::UPGRADE_STATE_FIELD_APP_SCOPES)
		.ok_or_else(|| {
			RecordedUpgradeDecodeError::Decode(
				"paranoid_installation.upgrade_state for from_v1_migrating is missing app_scopes"
					.to_owned(),
			)
		})?;
	let scopes: Vec<V1AppScopeDescriptor> =
		serde_json::from_value(raw_scopes.clone()).map_err(|error| {
			RecordedUpgradeDecodeError::Decode(format!(
				"invalid app_scopes recorded in paranoid_installation.upgrade_state: {error}"
			))
		})?;
	let mut namespaces = BTreeSet::new();
	if scopes
		.iter()
		.any(|scope| !namespaces.insert(&scope.namespace))
	{
		return Err(RecordedUpgradeDecodeError::Decode(
			"duplicate app_scopes namespace recorded in upgrade_state".to_owned(),
		));
	}
	let mut kinds = BTreeSet::new();
	if scopes.iter().any(|scope| !kinds.insert(scope.kind)) {
		return Err(RecordedUpgradeDecodeError::Decode(
			"multiple V1 namespaces for the same scope kind".to_owned(),
		));
	}
	Ok(scopes)
}

/// Extracts optional retired `0.0.0-pre.10` (`source_data_retired`) table metadata from
/// `paranoid_installation.upgrade_state`.
pub(crate) fn parse_retired_v10_from_upgrade_state(
	upgrade_state: &serde_json::Value,
) -> Result<Option<RetiredV10Source>, RecordedUpgradeDecodeError> {
	let raw = upgrade_state
		.get(c::UPGRADE_STATE_FIELD_RETIRED_V10)
		.ok_or_else(|| {
			RecordedUpgradeDecodeError::Decode(
				"missing retired_v10 in paranoid_installation.upgrade_state".to_owned(),
			)
		})?;
	serde_json::from_value(raw.clone()).map_err(|error| {
		RecordedUpgradeDecodeError::Decode(format!(
			"invalid retired_v10 metadata recorded in paranoid_installation.upgrade_state: {error}"
		))
	})
}

/// V1 policy changes and retirement take an ACCESS EXCLUSIVE lock on the
/// control table. Acquire the shared lock before reading the policy and hold
/// it through commit so that the policy authorizes every write in this transaction.
pub(crate) async fn pin_v1_control(
	tx: &mut Tx<'_, impl AccessMode>,
	v1: &V1LegacyLayout,
) -> Result<(), DatabaseError> {
	let lock = audited_sql!(
		"LOCK TABLE {table} IN ACCESS SHARE MODE",
		table = &v1.control
	);
	tx.exec(c::DB_INSTALLATION_OPEN_LABEL, lock).await?;
	Ok(())
}

/// Active storage operating mode of a runtime or observer.
///
/// Transitions are strictly monotonic: `V1Coexisting -> V2Migrating -> V2Native`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum RuntimeMode {
	/// Steady-state V2 dedicated typed tables with zero legacy-table references.
	V2Native = 0,
	/// Coexisting with live `0.0.1-pre.14` instances on the five legacy v1 tables.
	V1Coexisting = 1,
	/// Cutover complete (`paranoid_control` fenced); moving remaining legacy rows into V2 tables
	/// while serving live V2 operations with linearizable fallback/lazy migration.
	V2Migrating = 2,
}

/// Wire payload envelope recorded by a `0.0.1-pre.14` schema payload policy.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum V1PayloadEnvelope {
	SourceBytes,
	NativeJson,
}

/// One readable representation permitted by a `0.0.1-pre.14` schema payload policy.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct V1PayloadRepresentation {
	pub(crate) version: u32,
	pub(crate) envelope: V1PayloadEnvelope,
}

/// Embedded payload policy of a `0.0.1-pre.14` `paranoid.cache-entry` scope.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum V1CachePayloadPolicy {
	Opaque,
	Schema {
		identifier: String,
		writer: V1PayloadRepresentation,
		required_readers: Vec<V1PayloadRepresentation>,
	},
}

/// V1 retains a record after the upgrade has stopped changing policy.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum V1UpgradeStatus {
	Queued,
	Building,
	Completed,
	Cancelled,
}

impl V1UpgradeStatus {
	pub(crate) fn is_unfinished(self) -> bool {
		match self {
			Self::Queued | Self::Building => true,
			Self::Completed | Self::Cancelled => false,
		}
	}
}

/// Full parsed snapshot of an active v1 `paranoid_control` document.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct V1ControlSnapshot {
	pub(crate) installation_id: SortableId,
	pub(crate) queue_recovery: V1QueueRecovery,
	pub(crate) queue_job_writer_version: u32,
	pub(crate) app_scopes: Vec<V1AppScopeDescriptor>,
	pub(crate) cache_payload_policy: Option<V1CachePayloadPolicy>,
	pub(crate) recorded_upgrade: Option<V1UpgradeStatus>,
	pub(crate) retired_v10: Option<RetiredV10Source>,
}

pub(crate) enum OpenedStorage {
	V1Coexisting(Arc<V1ControlSnapshot>),
	V2Migrating(Arc<V1BridgeRuntimeState>),
	Draining,
	Idle { min_protocol_version: i32 },
}

impl OpenedStorage {
	pub(crate) fn from_v2(
		versions: InstallationVersions,
		state: Option<&serde_json::Value>,
	) -> Result<Self, crate::ParanoidError> {
		let upgrade = RecordedUpgrade::for_installation(versions, state)?;
		Ok(match upgrade {
			RecordedUpgrade::Idle => Self::Idle {
				min_protocol_version: versions.min_protocol_version,
			},
			RecordedUpgrade::FromV1Migrating(bridge) => Self::V2Migrating(Arc::new(bridge)),
			RecordedUpgrade::FromV1Draining(_) => Self::Draining,
		})
	}

	pub(crate) fn mode(&self) -> RuntimeMode {
		match self {
			Self::V1Coexisting(_) => RuntimeMode::V1Coexisting,
			Self::V2Migrating(_) => RuntimeMode::V2Migrating,
			Self::Idle { .. } | Self::Draining => RuntimeMode::V2Native,
		}
	}
}

impl RuntimeMode {
	/// Operations without a V1 representation may start after Paranoid fences V1 writers.
	pub(crate) fn require_v2_storage(self) -> Result<(), crate::error::ParanoidError> {
		if self == Self::V1Coexisting {
			return Err(crate::error::ParanoidError::precondition_failed(
				"this operation requires V2 storage cutover",
			));
		}
		Ok(())
	}

	fn from_u8(raw: u8) -> Self {
		match raw {
			0 => Self::V2Native,
			1 => Self::V1Coexisting,
			2 => Self::V2Migrating,
			_ => unreachable!("RuntimeMode stores only discriminant values 0, 1, or 2"),
		}
	}
}

struct ModeInner {
	installation_id: SortableId,
	state: AtomicU8,
	lifecycle: Option<Arc<RuntimeLifecycle>>,
}

/// The supervisor tracks rollout progress. Transactions use the storage phase
/// that PostgreSQL admitted and locked for them.
#[derive(Clone)]
pub(crate) struct SharedRuntimeMode(Arc<ModeInner>);

impl SharedRuntimeMode {
	pub(crate) fn new(
		installation_id: SortableId,
		initial: RuntimeMode,
		lifecycle: Option<Arc<RuntimeLifecycle>>,
	) -> Self {
		Self(Arc::new(ModeInner {
			installation_id,
			state: AtomicU8::new(initial as u8),
			lifecycle,
		}))
	}

	pub(crate) fn detached(&self) -> Self {
		Self::new(self.installation_id(), self.load(), None)
	}

	pub(crate) fn installation_id(&self) -> SortableId {
		self.0.installation_id
	}

	pub(crate) fn load(&self) -> RuntimeMode {
		RuntimeMode::from_u8(self.0.state.load(Ordering::Acquire))
	}

	pub(crate) fn transition_to_v2_migrating(&self) {
		let _ = self.0.state.compare_exchange(
			RuntimeMode::V1Coexisting as u8,
			RuntimeMode::V2Migrating as u8,
			Ordering::AcqRel,
			Ordering::Acquire,
		);
	}

	pub(crate) fn transition_to_v2_native(&self) {
		self.0
			.state
			.store(RuntimeMode::V2Native as u8, Ordering::Release);
	}
}

struct StorageAdmission {
	owner: SharedRuntimeMode,
	storage: OpenedStorage,
}

impl<M: AccessMode> Tx<'_, M> {
	pub(crate) fn has_admission(&self, owner: &SharedRuntimeMode) -> bool {
		self.admission::<StorageAdmission>()
			.is_some_and(|a| Arc::ptr_eq(&a.owner.0, &owner.0))
	}

	pub(crate) fn admit_storage(
		&mut self,
		owner: &SharedRuntimeMode,
		storage: OpenedStorage,
	) -> Result<(), crate::ParanoidError> {
		// A savepoint rollback can release the database lock. It cannot end
		// this transaction's participation in runtime shutdown.
		if let Some(lifecycle) = &owner.0.lifecycle
			&& !self
				.retained::<super::lifecycle::RuntimeWorkGuard>()
				.any(|guard| guard.belongs_to(lifecycle))
		{
			self.retain_resource(
				lifecycle
					.enter_cleanup()
					.ok_or_else(crate::ParanoidError::runtime_stopped)?,
			);
		}
		self.remember_admission(StorageAdmission {
			owner: owner.clone(),
			storage,
		});
		Ok(())
	}

	pub(crate) fn try_admitted_storage(&self) -> Option<&OpenedStorage> {
		self.admission::<StorageAdmission>()
			.map(|admission| &admission.storage)
	}

	pub(crate) fn admitted_storage(&self) -> &OpenedStorage {
		self.try_admitted_storage()
			.expect("storage operations require transaction admission")
	}

	pub(crate) fn storage_mode(&self) -> RuntimeMode {
		self.admitted_storage().mode()
	}

	pub(crate) fn v1_queue_recovery(&self) -> V1QueueRecovery {
		match self.admitted_storage() {
			OpenedStorage::V1Coexisting(snapshot) => snapshot.queue_recovery,
			OpenedStorage::V2Migrating(bridge) => bridge.queue_recovery,
			_ => unreachable!("only legacy queue records use installation-wide recovery"),
		}
	}

	pub(crate) fn v1_control(&self) -> Option<Arc<V1ControlSnapshot>> {
		match self.admitted_storage() {
			OpenedStorage::V1Coexisting(snapshot) => Some(Arc::clone(snapshot)),
			_ => None,
		}
	}

	pub(crate) fn migrating_bridge(&self) -> Arc<V1BridgeRuntimeState> {
		match self.admitted_storage() {
			OpenedStorage::V2Migrating(bridge) => Arc::clone(bridge),
			_ => unreachable!("only migrating transactions require the V1 bridge"),
		}
	}
}
