//! V1 keeps the last request in the control record even after it releases
//! ownership of policy changes. Only the installed policies govern V2.
use std::collections::BTreeSet;

use primitives_rs::id::time_sortable::{SORTABLE_ID_LEN, SortableId};
use primitives_rs::serialization::json::deserialize_required_option;
use serde::Deserialize;

use super::{
	ComponentPolicyWire, PayloadPolicyWire, ScopeOwnerWire, ScopePolicyEntryWire,
	ScopePolicySetWire, V1DetectError, extract_queue_component_info, parse_u64_decimal,
};
use crate::contract::constants as c;
use crate::installation::mode::{RetiredV10Source, V1PayloadEnvelope, V1UpgradeStatus};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PendingUpgradeWire {
	metadata: Work,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum WorkKind {
	InstallationUpgradeWork,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum TargetKind {
	CompletePolicyTarget,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum SourceGoal {
	Unchanged,
	WritersRetired,
	DataRetired,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum TargetScopes {
	Unchanged {},
	Replace { scopes: ScopePolicySetWire },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
	#[expect(dead_code, reason = "serde validates the V1 target kind")]
	kind: TargetKind,
	version: u32,
	request_id: [u8; SORTABLE_ID_LEN],
	installation_id: [u8; SORTABLE_ID_LEN],
	base_generation: String,
	policies: Vec<ComponentPolicyWire>,
	scopes: TargetScopes,
	source_goal: SourceGoal,
}

// V1 cannot make progress on a document without an installed document
// scope. The bridge rejects such installations.
#[derive(Deserialize)]
enum UnsupportedDocumentCheckpoint {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Work {
	#[expect(dead_code, reason = "serde validates the V1 work kind")]
	kind: WorkKind,
	version: u32,
	target: Target,
	owned_generation: String,
	status: V1UpgradeStatus,
	document_conversion_checkpoints: Vec<UnsupportedDocumentCheckpoint>,
	document_verification_checkpoints: Vec<UnsupportedDocumentCheckpoint>,
	payload_checkpoints: Vec<PayloadCheckpoint>,
	source_checkpoints: Vec<SourceCheckpoint>,
	#[serde(default, deserialize_with = "present_queue_checkpoint")]
	queue_job_checkpoint: Option<QueueCheckpoint>,
}

fn present_queue_checkpoint<'de, D: serde::Deserializer<'de>>(
	input: D,
) -> Result<Option<QueueCheckpoint>, D::Error> {
	QueueCheckpoint::deserialize(input).map(Some)
}

// Decode the checkpoint wire formats even for cancelled work. V2 never
// resumes those cursors or applies the cancelled target.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[serde(bound(deserialize = "K: Deserialize<'de>"))]
#[allow(dead_code, reason = "V1 checkpoint cursors are validated only")]
enum ScanProgress<K> {
	Scanning {
		#[serde(deserialize_with = "deserialize_required_option")]
		after_key: Option<K>,
	},
	Scanned {
		#[serde(deserialize_with = "deserialize_required_option")]
		last_key: Option<K>,
	},
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code, reason = "V1 queue checkpoint fields are validated only")]
struct QueueCheckpoint {
	invariant: ComponentPolicyWire,
	progress: ScanProgress<Vec<u8>>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum PayloadProcedure {
	PrimitivePayloadSelectedWriterConversionV1 {},
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PayloadInvariant {
	version: u32,
	policy: ScopePolicyEntryWire,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code, reason = "V1 payload checkpoint fields are validated only")]
struct PayloadCheckpoint {
	invariant: PayloadInvariant,
	procedure: PayloadProcedure,
	progress: ScanProgress<Vec<u8>>,
}

#[derive(Deserialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum SourceProcedure {
	RawBytesRelocationV1 {},
	FleetStateRelocationV1 {},
	LeaseAggregateRelocationV1 {},
	QueueJobRelocationV1 {},
	QueueDeadLetterRelocationV1 {},
	QueuePauseRelocationV1 {},
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[allow(dead_code, reason = "V1 source cursor fields are validated only")]
enum SourceCursor {
	RawBytes {
		key: String,
	},
	FleetState {
		key: String,
	},
	LeaseAggregate {
		key: String,
	},
	QueueJob {
		id: [u8; SORTABLE_ID_LEN],
	},
	QueueDeadLetter {
		id: [u8; SORTABLE_ID_LEN],
	},
	QueuePause {
		key: String,
		#[serde(deserialize_with = "deserialize_required_option")]
		task: Option<String>,
	},
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceInvariant {
	component_policies: Vec<ComponentPolicyWire>,
	scope_policies: ScopePolicySetWire,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceCheckpoint {
	invariant: SourceInvariant,
	procedure: SourceProcedure,
	progress: ScanProgress<SourceCursor>,
}

impl SourceCheckpoint {
	fn matches_procedure(&self) -> bool {
		let cursor = match &self.progress {
			ScanProgress::Scanning { after_key } => after_key,
			ScanProgress::Scanned { last_key } => last_key,
		};
		let Some(cursor) = cursor else { return true };
		let procedure = match cursor {
			SourceCursor::RawBytes { .. } => SourceProcedure::RawBytesRelocationV1 {},
			SourceCursor::FleetState { .. } => SourceProcedure::FleetStateRelocationV1 {},
			SourceCursor::LeaseAggregate { .. } => SourceProcedure::LeaseAggregateRelocationV1 {},
			SourceCursor::QueueJob { .. } => SourceProcedure::QueueJobRelocationV1 {},
			SourceCursor::QueueDeadLetter { .. } => SourceProcedure::QueueDeadLetterRelocationV1 {},
			SourceCursor::QueuePause { .. } => SourceProcedure::QueuePauseRelocationV1 {},
		};
		self.procedure == procedure
	}
}

impl PayloadCheckpoint {
	fn matches_target(&self, target: &TargetScopes) -> bool {
		let TargetScopes::Replace { scopes } = target else {
			return false;
		};
		let policy = &self.invariant.policy;
		let Some(replacement) = scopes.scopes.iter().find(|entry| {
			entry.scope.storage == policy.scope.storage
				&& entry.scope.namespace == policy.scope.namespace
		}) else {
			return false;
		};
		let ScopeOwnerWire::Primitive {
			intrinsic,
			payload: PayloadPolicyWire::Schema { schema },
		} = &policy.owner
		else {
			return false;
		};
		let ScopeOwnerWire::Primitive {
			intrinsic: next,
			payload: PayloadPolicyWire::Schema { schema: proposed },
		} = &replacement.owner
		else {
			return false;
		};
		intrinsic.component == c::V1_COMPONENT_CACHE_ENTRY
			&& next.component == intrinsic.component
			&& proposed.identifier == schema.identifier
			&& proposed.writer == schema.writer
			&& proposed
				.required_readers
				.iter()
				.all(|reader| schema.required_readers.contains(reader))
	}
}

impl QueueCheckpoint {
	fn matches_target(&self, target: &Target) -> Result<bool, V1DetectError> {
		let (recovery, writer) =
			extract_queue_component_info(std::slice::from_ref(&self.invariant))?;
		let (next_recovery, next_writer) = extract_queue_component_info(&target.policies)?;
		let [schema] = self.invariant.schemas.as_slice() else {
			return Ok(false);
		};
		let Some(proposed) = target
			.policies
			.iter()
			.find(|policy| policy.component == c::V1_COMPONENT_QUEUE_JOB)
		else {
			return Ok(false);
		};
		let [next_schema] = proposed.schemas.as_slice() else {
			return Ok(false);
		};
		let readers: BTreeSet<_> = schema
			.required_readers
			.iter()
			.map(|reader| reader.version)
			.collect();
		Ok(recovery == next_recovery
			&& writer == 2
			&& next_writer == 2
			&& schema.writer.envelope == V1PayloadEnvelope::NativeJson
			&& next_schema.writer == schema.writer
			&& next_schema.required_readers == [schema.writer]
			&& schema
				.required_readers
				.iter()
				.all(|reader| reader.envelope == V1PayloadEnvelope::NativeJson)
			&& schema.required_readers.len() == 2
			&& readers == BTreeSet::from([1, 2]))
	}
}

impl PendingUpgradeWire {
	pub(super) fn status(
		&self,
		installation_id: SortableId,
		generation: u64,
		retired_v10: Option<&RetiredV10Source>,
	) -> Result<V1UpgradeStatus, V1DetectError> {
		let work = &self.metadata;
		let target = &work.target;
		let invalid = |reason: &str| {
			V1DetectError::InvalidControl(format!("invalid v1 upgrade record: {reason}"))
		};
		if target.version != 1
			|| !matches!(
				(work.version, &work.queue_job_checkpoint),
				(1, None) | (2, Some(_))
			) {
			return Err(invalid(
				"unsupported target, work version or queue checkpoint",
			));
		}
		if target.installation_id != *installation_id.as_bytes()
			|| SortableId::from_bytes(&target.request_id).is_err()
		{
			return Err(invalid("installation or request identity mismatch"));
		}
		let base =
			parse_u64_decimal(&target.base_generation).map_err(V1DetectError::InvalidControl)?;
		let owned =
			parse_u64_decimal(&work.owned_generation).map_err(V1DetectError::InvalidControl)?;
		if base == 0
			|| base > owned
			|| owned != generation
			|| (work.status == V1UpgradeStatus::Queued && base != owned)
		{
			return Err(invalid("inconsistent generation"));
		}
		if retired_v10.is_none() && !matches!(target.source_goal, SourceGoal::Unchanged) {
			return Err(invalid("native installation has a v10 retirement goal"));
		}
		let mut components = BTreeSet::new();
		if target.policies.is_empty()
			|| target
				.policies
				.iter()
				.any(|policy| policy.component.is_empty() || !components.insert(&policy.component))
		{
			return Err(invalid("empty target or duplicate component"));
		}
		if let TargetScopes::Replace { scopes } = &target.scopes
			&& (scopes.version != 1 || scopes.scopes.is_empty())
		{
			return Err(invalid("invalid target scopes"));
		}
		if let Some(queue) = &work.queue_job_checkpoint
			&& !queue.matches_target(target)?
		{
			return Err(invalid("inconsistent queue checkpoint"));
		}
		let mut payload_scopes = BTreeSet::new();
		for checkpoint in &work.payload_checkpoints {
			let scope = &checkpoint.invariant.policy.scope;
			if checkpoint.invariant.version != 1
				|| scope.storage != c::APP_STORAGE_IDENTITY
				|| scope.namespace.is_empty()
				|| !payload_scopes.insert(&scope.namespace)
				|| !checkpoint.matches_target(&target.scopes)
			{
				return Err(invalid("invalid payload checkpoint scope"));
			}
		}
		let mut procedures = BTreeSet::new();
		for checkpoint in &work.source_checkpoints {
			let policies = &checkpoint.invariant;
			if !procedures.insert(&checkpoint.procedure)
				|| !checkpoint.matches_procedure()
				|| policies.scope_policies.version != 1
				|| (policies.component_policies.is_empty()
					&& policies.scope_policies.scopes.is_empty())
			{
				return Err(invalid("inconsistent v10 source checkpoint"));
			}
		}
		let has_progress = work.queue_job_checkpoint.is_some()
			|| !work.document_conversion_checkpoints.is_empty()
			|| !work.document_verification_checkpoints.is_empty()
			|| !work.payload_checkpoints.is_empty()
			|| !work.source_checkpoints.is_empty();
		if (has_progress
			&& matches!(
				work.status,
				V1UpgradeStatus::Queued | V1UpgradeStatus::Completed
			))
			|| (!work.source_checkpoints.is_empty()
				&& !matches!(target.source_goal, SourceGoal::DataRetired))
		{
			return Err(invalid("unexpected conversion progress"));
		}
		Ok(work.status)
	}
}
