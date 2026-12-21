//! Canonical contract constants shared across Paranoid modules, tests, and sibling crates.

pub(crate) mod constants;

use primitives_rs::serialization::versioned_state::encode_state_document;

/// A deployment's choice of writer key. Independent of schema and behavior.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WriterKeyContract {
	pub generation: std::num::NonZeroU64,
	pub tag: Vec<u8>,
}

/// Machine kind writer and policy.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MachineContract {
	pub behavior: u32,
	pub state: i32,
	pub state_schema: String,
	pub signal: Option<MachinePayloadContract>,
	pub effect: Option<MachinePayloadContract>,
	pub limits: MachineLimits,
	pub writer_key: Option<WriterKeyContract>,
	pub terminal_micros: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) enum MachineLimits {
	Workflow {
		inbox_capacity: std::num::NonZeroU32,
		receipt_capacity: std::num::NonZeroU32,
		receipt_micros: i64,
	},
	Operation(OperationLimits),
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MachinePayloadContract {
	pub schema: String,
	pub version: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OperationLimits {
	pub capacity: std::num::NonZeroU32,
	pub max_checkpoint_bytes: std::num::NonZeroU32,
}

/// Durable state of a standalone transactional operation. Keep the original
/// input only until the operation reaches a terminal outcome.
#[derive(Clone, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum OperationState<I, T, R> {
	/// The operation can still run.
	Pending {
		/// Original command, including its application scope and any durable grant.
		input: I,
		/// The first expired database clock reading.
		deadline_unix_micros: i64,
	},
	/// The result and all requested effects committed together.
	Succeeded(T),
	/// The program permanently refused the operation.
	Rejected(R),
	/// Current policy denied the operation.
	Denied(R),
	/// The deadline passed before the worker accepted a result.
	Expired,
	/// An authorized cancellation committed first.
	Cancelled,
}

/// A valid V1 envelope lets pre.14 report the exact unsupported version.
pub(crate) static V1_CONTROL_FENCE: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
	encode_state_document(
		constants::V1_SCHEMA_INSTALLATION_CONTROL,
		constants::V1_CONTROL_FENCE_VERSION,
		&serde_json::Map::new(),
	)
	.expect("the control fence has a fixed JSON state")
});

/// Mutation kind writer target and policy.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MutationContract {
	pub behavior: u32,
	pub schemas: [String; 2],
	pub command: i32,
	pub outcome: i32,
	pub writer_key: WriterKeyContract,
	pub submission_micros: i64,
	pub recovery_micros: i64,
	pub window_capacity: u32,
	pub action_capacity: u32,
	pub command_bytes: u32,
	pub outcome_bytes: u32,
}

/// Reader capabilities for one mutation kind. Signed versions include the format.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MutationReaderContract {
	pub schemas: [String; 2],
	pub commands: Vec<i32>,
	pub outcomes: Vec<i32>,
	pub key_tags: Vec<Vec<u8>>,
}
