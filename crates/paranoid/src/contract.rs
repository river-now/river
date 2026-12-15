//! Canonical contract constants shared across Paranoid modules, tests, and sibling crates.

pub(crate) mod constants;

use primitives_rs::serialization::versioned_state::encode_state_document;

/// A valid V1 envelope lets pre.14 report the exact unsupported version.
pub(crate) static V1_CONTROL_FENCE: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
	encode_state_document(
		constants::V1_SCHEMA_INSTALLATION_CONTROL,
		constants::V1_CONTROL_FENCE_VERSION,
		&serde_json::Map::new(),
	)
	.expect("the control fence has a fixed JSON state")
});
