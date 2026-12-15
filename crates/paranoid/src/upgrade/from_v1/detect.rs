//! Detection, inspection, control-barrier pinning, and liveness checks for five-table v1
//! (`0.0.1-pre.0` through `0.0.1-pre.14`) installations.

use std::collections::BTreeSet;

use primitives_rs::id::time_sortable::{SORTABLE_ID_LEN, SortableId};
use primitives_rs::serialization::json::deserialize_required_option;
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::contract::constants as c;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::bytea::Bytea;
use crate::db::{AccessMode, DatabaseError, Tx, owned_portable_query};
use crate::installation::layout::V1LegacyLayout;
use crate::installation::mode::RuntimeMode;
pub(crate) use crate::installation::mode::{
	RetiredV10Source, V1AppScopeDescriptor, V1AppScopeKind, V1CachePayloadPolicy,
	V1PayloadRepresentation,
};
use crate::installation::{QueueDeadLetterPolicy, QueueRecoveryPolicy};
use crate::upgrade::from_v1::V1BridgeError;
use crate::upgrade::from_v1::codec::{
	decode_doc, decode_participant_expires_at, parse_i64_decimal, parse_u64_decimal,
};

/// Errors encountered while inspecting a v1 installation control record.
#[derive(Debug, thiserror::Error)]
pub(crate) enum V1DetectError {
	/// A database query failed.
	#[error("v1 detection database work failed")]
	Database(#[from] DatabaseError),
	/// The v1 installation still holds live unmigrated data in `0.0.0-pre.10` tables
	/// (`coexisting` or `source_writers_retired`).
	#[error("v1 installation still holds unmigrated data in 0.0.0-pre.10 tables")]
	ActiveV10SourceData,
	/// The `paranoid_control` row is missing or malformed.
	#[error("v1 installation control record is invalid: {0}")]
	InvalidControl(String),
}

pub(crate) fn namespace_for_kind(
	scopes: &[V1AppScopeDescriptor],
	kind: V1AppScopeKind,
) -> Option<&[u8]> {
	scopes
		.iter()
		.find(|scope| scope.kind == kind)
		.map(|scope| scope.namespace.as_slice())
}

pub(crate) use crate::installation::mode::V1ControlSnapshot;

/// Detailed parse outcome of a `paranoid_control` row body.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum V1ControlParseOutcome {
	Active(V1ControlSnapshot),
	FencedForV2,
}

/// Operations without a V1 representation may start after Paranoid fences V1 writers.
pub(crate) fn require_v2_storage(tx: &Tx<'_, impl AccessMode>) -> Result<(), V1BridgeError> {
	if tx.storage_mode() == RuntimeMode::V1Coexisting {
		return Err(V1BridgeError::precondition_failed(
			"this operation requires V2 storage cutover",
		));
	}
	Ok(())
}

/// Reads and parses the full `paranoid_control` snapshot in `tx`.
pub(crate) async fn read_v1_control_snapshot(
	tx: &mut Tx<'_, impl AccessMode>,
	v1: &V1LegacyLayout,
) -> Result<V1ControlParseOutcome, V1DetectError> {
	let sql = audited_sql!(
		"SELECT body, {read_committed} FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND key OPERATOR(pg_catalog.=) $2",
		table = &v1.control,
		read_committed = &crate::db::audited_sql::PgReadCommittedSql,
	);
	let (body, read_committed): (Option<Bytea>, bool) = tx
		.fetch_optional_as(
			c::DB_INSTALLATION_OPEN_LABEL,
			owned_portable_query(sql)
				.bind_validated(c::V1_NAMESPACE_INSTALLATION)
				.bind_validated(c::V1_CONTROL_RECORD_KEY),
		)
		.await
		.map_err(V1DetectError::Database)?
		.ok_or_else(|| {
			V1DetectError::InvalidControl(
				"paranoid_control table exists but has no installation control row".to_owned(),
			)
		})?;
	if !read_committed {
		return Err(V1DetectError::InvalidControl(
			c::INSTALLATION_ISOLATION_ERROR.to_owned(),
		));
	}
	let Some(Bytea(body)) = body else {
		return Err(V1DetectError::InvalidControl(
			"paranoid_control installation control row has NULL body".to_owned(),
		));
	};
	parse_v1_control_body(&body, v1.control.schema().as_str())
}

/// Returns whether any unexpired `0.0.1-pre.14` runtime participant row exists in `paranoid_core`.
///
/// In `0.0.1-pre.14`, participant rows keep outer `expires_at = NULL` and embed their expiration
/// timestamp inside `body` at `state.registration.expires_at`. Decoding each valued row directly
/// fails closed if an unrecognized participant format is encountered.
pub(crate) async fn has_live_v1_participants(
	tx: &mut Tx<'_, impl AccessMode>,
	v1: &V1LegacyLayout,
) -> Result<bool, V1BridgeError> {
	let sql = audited_sql!(
		"SELECT body, {clock} \
		 FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND body IS NOT NULL",
		table = &v1.core,
		clock = &PgStatementMicrosSql,
	);
	let rows: Vec<(Bytea, i64)> = tx
		.fetch_all_as(
			c::DB_UPGRADE_INSPECT_LABEL,
			owned_portable_query(sql).bind_validated(c::V1_NAMESPACE_PARTICIPANTS),
		)
		.await?;
	for (Bytea(body), observed_at) in rows {
		let expires_at = decode_participant_expires_at(&body).map_err(V1BridgeError::Decode)?;
		if observed_at < expires_at {
			return Ok(true);
		}
	}
	Ok(false)
}

// ---------------------------------------------------------------------------
// Strict `0.0.1-pre.14` control JSON parser
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlStateWire {
	installation_id: [u8; SORTABLE_ID_LEN],
	generation: String,
	component_policies: Vec<ComponentPolicyWire>,
	scope_policies: ScopePolicySetWire,
	backend_registration: Box<RawValue>,
	#[serde(deserialize_with = "deserialize_required_option")]
	pending_upgrade: Option<PendingUpgradeWire>,
}

mod recorded_upgrade;
use recorded_upgrade::PendingUpgradeWire;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ComponentPolicyWire {
	component: String,
	#[allow(dead_code, reason = "v1 wire field for strict decoding")]
	semantic_contract: String,
	schemas: Vec<SchemaPolicyWire>,
	settings: ComponentSettingsWire,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum ComponentSettingsWire {
	Parameterless {},
	Document {
		#[allow(dead_code, reason = "v1 wire field for strict decoding")]
		representation_policy: SchemaPolicyWire,
		document: Box<RawValue>,
	},
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SchemaPolicyWire {
	identifier: String,
	writer: V1PayloadRepresentation,
	required_readers: Vec<V1PayloadRepresentation>,
}

impl SchemaPolicyWire {
	fn into_cache_policy(self) -> Result<V1CachePayloadPolicy, V1DetectError> {
		let mut versions = BTreeSet::new();
		if self.identifier.is_empty()
			|| !self.required_readers.contains(&self.writer)
			|| self
				.required_readers
				.iter()
				.any(|reader| reader.version == 0 || !versions.insert(reader.version))
		{
			return Err(V1DetectError::InvalidControl(
				"V1 cache policy requires a schema identifier, unique positive reader versions and a readable writer".to_owned(),
			));
		}
		Ok(V1CachePayloadPolicy::Schema {
			identifier: self.identifier,
			writer: self.writer,
			required_readers: self.required_readers,
		})
	}
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum PayloadPolicyWire {
	None {},
	Opaque {},
	Schema { schema: SchemaPolicyWire },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScopePolicySetWire {
	version: u32,
	scopes: Vec<ScopePolicyEntryWire>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScopePolicyEntryWire {
	scope: ScopeIdentityWire,
	owner: ScopeOwnerWire,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScopeIdentityWire {
	storage: Vec<u8>,
	namespace: Vec<u8>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum ScopeOwnerWire {
	Primitive {
		intrinsic: ComponentPolicyWire,
		payload: PayloadPolicyWire,
	},
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum BackendOriginWire {
	NativeFresh,
	ImportedV10(ImportedV10OriginWire),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportedV10OriginWire {
	#[allow(dead_code, reason = "v1 wire field for strict decoding")]
	source_binding_fingerprint: String,
	source_descriptor: V10SourceDescriptorWire,
	source_phase: V10ImportedPhaseWire,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum V10ImportedPhaseWire {
	Coexisting,
	SourceWritersRetired,
	SourceDataRetired,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
enum V10SourceRoleWire {
	Protocol,
	ProtocolLedger,
	RawKvLedger,
	RawKv,
	FleetLedger,
	FleetState,
	FleetClaims,
	FleetFencing,
	QueueLedger,
	QueueJobs,
	QueueDeadLetters,
	QueuePauses,
}

impl V10SourceRoleWire {
	const COUNT: usize = Self::QueuePauses as usize + 1;

	const fn table(self) -> &'static str {
		match self {
			Self::Protocol => c::V10_BOOTSTRAP_PROTOCOL_TABLE,
			Self::ProtocolLedger | Self::RawKvLedger | Self::FleetLedger | Self::QueueLedger => {
				c::V10_BOOTSTRAP_SCHEMA_LEDGER_TABLE
			}
			Self::RawKv => c::V10_BOOTSTRAP_KV_TABLE,
			Self::FleetState => c::V10_BOOTSTRAP_FLEET_STATE_TABLE,
			Self::FleetClaims => c::V10_BOOTSTRAP_FLEET_COORDINATION_TABLE,
			Self::FleetFencing => c::V10_BOOTSTRAP_FLEET_FENCING_COUNTER_TABLE,
			Self::QueueJobs => c::V10_BOOTSTRAP_QUEUE_JOBS_TABLE,
			Self::QueueDeadLetters => c::V10_BOOTSTRAP_QUEUE_DEAD_LETTER_TABLE,
			Self::QueuePauses => c::V10_BOOTSTRAP_QUEUE_PAUSE_TABLE,
		}
	}
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct V10SourceRoleEntryWire {
	role: V10SourceRoleWire,
	schema: String,
	table: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct V10SourceDescriptorWire {
	descriptor_version: u32,
	key_algorithm_version: u32,
	roles: Vec<V10SourceRoleEntryWire>,
	fleet_root: String,
	#[allow(dead_code, reason = "v1 wire field for strict decoding")]
	requires_raw_kv_updated_at_index: bool,
	#[allow(dead_code, reason = "v1 wire field for strict decoding")]
	requires_fleet_state_updated_at_index: bool,
	#[allow(dead_code, reason = "v1 wire field for strict decoding")]
	layout: serde::de::IgnoredAny,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BackendRegistrationStateWire {
	layout_version: u32,
	origin: BackendOriginWire,
	#[allow(dead_code, reason = "v1 wire field for strict decoding")]
	binding_fingerprint: String,
	#[allow(dead_code, reason = "v1 wire field for strict decoding")]
	fleet_scalar: serde::de::IgnoredAny,
	#[allow(dead_code, reason = "v1 wire field for strict decoding")]
	document_indexes: serde::de::IgnoredAny,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueueRecoverySettingsWire {
	stale_threshold_micros: String,
	dead_letters: QueueDeadLetterPolicyWire,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum QueueDeadLetterPolicyWire {
	KeepFailed,
	MoveToDeadLetters,
}

fn parse_control_doc<T: for<'de> Deserialize<'de>>(
	bytes: &[u8],
	expected_schema: &str,
	what: &str,
) -> Result<T, V1DetectError> {
	decode_doc(bytes, expected_schema, 1, what).map_err(V1DetectError::InvalidControl)
}

/// Parses a `paranoid_control` record body into either `FencedForV2` or an active v1 control
/// snapshot. Rejects unretired v10 imports with [`V1DetectError::ActiveV10SourceData`].
pub(crate) fn parse_v1_control_body(
	body: &[u8],
	schema: &str,
) -> Result<V1ControlParseOutcome, V1DetectError> {
	if body == crate::contract::V1_CONTROL_FENCE.as_slice() {
		return Ok(V1ControlParseOutcome::FencedForV2);
	}
	let wire: ControlStateWire =
		parse_control_doc(body, c::V1_SCHEMA_INSTALLATION_CONTROL, "v1 control")?;
	let generation = parse_u64_decimal(&wire.generation).map_err(V1DetectError::InvalidControl)?;
	if generation == 0 {
		return Err(V1DetectError::InvalidControl(
			"v1 control generation must be positive".to_owned(),
		));
	}
	let installation_id = SortableId::from_bytes(&wire.installation_id).map_err(|error| {
		V1DetectError::InvalidControl(format!("invalid v1 installation_id: {error}"))
	})?;

	let backend: BackendRegistrationStateWire = parse_control_doc(
		wire.backend_registration.get().as_bytes(),
		c::V1_SCHEMA_BACKEND_REGISTRATION,
		"v1 backend_registration",
	)?;
	if backend.layout_version != 1 {
		return Err(V1DetectError::InvalidControl(format!(
			"unsupported v1 backend layout_version {}",
			backend.layout_version
		)));
	}
	let retired_v10 = parse_retired_v10_origin(schema, backend.origin)?;

	let (queue_recovery, queue_job_writer_version) =
		extract_queue_component_info(&wire.component_policies)?;

	if wire.scope_policies.version != 1 {
		return Err(V1DetectError::InvalidControl(format!(
			"unsupported v1 scope_policies version {}",
			wire.scope_policies.version
		)));
	}
	let mut app_scopes = Vec::with_capacity(wire.scope_policies.scopes.len());
	let mut cache_payload_policy = None;
	let mut seen_namespaces = BTreeSet::new();
	let mut seen_kinds = BTreeSet::new();
	for entry in wire.scope_policies.scopes {
		if entry.scope.storage != c::APP_STORAGE_IDENTITY {
			return Err(V1DetectError::InvalidControl(
				"v1 scope_policies entry references an unexpected storage identity".to_owned(),
			));
		}
		if entry.scope.namespace.is_empty() {
			return Err(V1DetectError::InvalidControl(
				"v1 scope_policies entry has an empty namespace".to_owned(),
			));
		}
		if !seen_namespaces.insert(entry.scope.namespace.clone()) {
			return Err(V1DetectError::InvalidControl(
				"v1 scope_policies contains duplicate application namespaces".to_owned(),
			));
		}
		let kind = match entry.owner {
			ScopeOwnerWire::Primitive { intrinsic, payload } => {
				match intrinsic.component.as_str() {
					c::V1_COMPONENT_THROTTLER => {
						if !matches!(payload, PayloadPolicyWire::None {}) {
							return Err(V1DetectError::InvalidControl(
								"v1 throttler scope cannot declare a payload policy".to_owned(),
							));
						}
						V1AppScopeKind::Throttler
					}
					c::V1_COMPONENT_CACHE_ENTRY => {
						let parsed_policy = match payload {
							PayloadPolicyWire::None {} => {
								return Err(V1DetectError::InvalidControl(
								"v1 cache scope must declare an opaque or schema payload policy"
									.to_owned(),
							));
							}
							PayloadPolicyWire::Opaque {} => V1CachePayloadPolicy::Opaque,
							PayloadPolicyWire::Schema { schema } => schema.into_cache_policy()?,
						};
						cache_payload_policy = Some(parsed_policy);
						V1AppScopeKind::CacheEntry
					}
					other => {
						return Err(V1DetectError::InvalidControl(format!(
							"unsupported v1 primitive scope component {other:?}"
						)));
					}
				}
			}
		};
		if !seen_kinds.insert(kind) {
			return Err(V1DetectError::InvalidControl(format!(
				"unsupported V1 installation with multiple {kind:?} scopes"
			)));
		}
		app_scopes.push(V1AppScopeDescriptor::new(&entry.scope.namespace, kind));
	}

	Ok(V1ControlParseOutcome::Active(V1ControlSnapshot {
		installation_id,
		queue_recovery,
		queue_job_writer_version,
		app_scopes,
		cache_payload_policy,
		recorded_upgrade: wire
			.pending_upgrade
			.map(|work| work.status(installation_id, generation, retired_v10.as_ref()))
			.transpose()?,
		retired_v10,
	}))
}

fn parse_retired_v10_origin(
	schema: &str,
	origin: BackendOriginWire,
) -> Result<Option<RetiredV10Source>, V1DetectError> {
	let BackendOriginWire::ImportedV10(imported) = origin else {
		return Ok(None);
	};
	match imported.source_phase {
		V10ImportedPhaseWire::Coexisting | V10ImportedPhaseWire::SourceWritersRetired => {
			Err(V1DetectError::ActiveV10SourceData)
		}
		V10ImportedPhaseWire::SourceDataRetired => {
			let desc = imported.source_descriptor;
			if desc.descriptor_version != 1 {
				return Err(V1DetectError::InvalidControl(format!(
					"unsupported v10 source descriptor_version {}",
					desc.descriptor_version
				)));
			}
			if desc.key_algorithm_version != 1 {
				return Err(V1DetectError::InvalidControl(format!(
					"unsupported v10 source key_algorithm_version {}",
					desc.key_algorithm_version
				)));
			}
			let mut seen = BTreeSet::new();
			if desc.roles.len() != V10SourceRoleWire::COUNT
				|| desc.roles.iter().any(|entry| {
					entry.schema != schema
						|| entry.table != entry.role.table()
						|| !seen.insert(entry.role)
				}) {
				return Err(V1DetectError::InvalidControl(
					"retired pre.10 storage must match every bootstrap role in the Paranoid installation schema".to_owned(),
				));
			}
			if crate::fleet::LeaseKey::from_parts([desc.fleet_root.as_str()]).is_err() {
				return Err(V1DetectError::InvalidControl(
					"invalid imported fleet root".to_owned(),
				));
			}
			Ok(Some(RetiredV10Source {
				fleet_root: desc.fleet_root,
			}))
		}
	}
}

fn extract_queue_component_info(
	policies: &[ComponentPolicyWire],
) -> Result<(QueueRecoveryPolicy, u32), V1DetectError> {
	let queue_policy = policies
		.iter()
		.find(|policy| policy.component == c::V1_COMPONENT_QUEUE_JOB)
		.ok_or_else(|| {
			V1DetectError::InvalidControl(
				"v1 control component_policies is missing paranoid.queue.job".to_owned(),
			)
		})?;
	let writer_version = queue_policy
		.schemas
		.iter()
		.find(|schema| schema.identifier == c::V1_COMPONENT_QUEUE_JOB)
		.map(|schema| schema.writer.version)
		.ok_or_else(|| {
			V1DetectError::InvalidControl(
				"v1 paranoid.queue.job component policy is missing its job schema".to_owned(),
			)
		})?;
	if writer_version != 1 && writer_version != 2 {
		return Err(V1DetectError::InvalidControl(format!(
			"unsupported v1 queue job writer version {writer_version}"
		)));
	}
	let ComponentSettingsWire::Document { document, .. } = &queue_policy.settings else {
		return Err(V1DetectError::InvalidControl(
			"v1 paranoid.queue.job component policy has no recovery settings document".to_owned(),
		));
	};
	let settings: QueueRecoverySettingsWire = parse_control_doc(
		document.get().as_bytes(),
		c::V1_SCHEMA_QUEUE_RECOVERY_SETTINGS,
		"v1 queue recovery settings",
	)?;
	let stale_micros = parse_i64_decimal(&settings.stale_threshold_micros)
		.map_err(V1DetectError::InvalidControl)?;
	let dead_letters = match settings.dead_letters {
		QueueDeadLetterPolicyWire::KeepFailed => QueueDeadLetterPolicy::KeepFailed,
		QueueDeadLetterPolicyWire::MoveToDeadLetters => QueueDeadLetterPolicy::MoveToDeadLetters,
	};
	let queue_recovery = QueueRecoveryPolicy::from_positive_micros(stale_micros, dead_letters)
		.map_err(|error| {
			V1DetectError::InvalidControl(format!("invalid v1 queue recovery policy: {error}"))
		})?;
	Ok((queue_recovery, writer_version))
}
