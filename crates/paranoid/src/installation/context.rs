//! Shared internal runtime context held by [`Paranoid`](crate::runtime::Paranoid) and every handle
//! it creates.

use std::sync::{Arc, Mutex};

use primitives_rs::id::time_sortable::SortableId;

use crate::db::{Pool, Write};
use crate::installation::QueueRecoveryPolicy;
use crate::installation::layout::{PgLayout, V1LegacyLayout};
use crate::installation::lifecycle::RuntimeLifecycle;
use crate::installation::mode::{PgStorageCompatibility, SharedRuntimeMode};

/// Every primitive handle shares the runtime configuration and lifecycle.
pub(crate) struct RuntimeContext {
	pub(crate) installation_id: SortableId,
	pub(crate) instance_id: SortableId,
	pub(crate) layout: PgLayout,
	pub(crate) v1_layout: V1LegacyLayout,
	pub(crate) mode: SharedRuntimeMode,
	pub(crate) storage_compatibility: PgStorageCompatibility,
	pub(crate) last_upgrade_block_reason: Mutex<Option<String>>,
	pub(crate) app_pool: Pool<Write>,
	pub(crate) background_pool: Pool<Write>,
	/// Pre-validated holder prefix text extracted from `HolderPrefix`.
	pub(crate) holder_prefix: String,
	pub(crate) queue_recovery: QueueRecoveryPolicy,
	pub(crate) lifecycle: Arc<RuntimeLifecycle>,
}

impl RuntimeContext {
	/// Records or clears the latest non-transient background upgrade block reason.
	pub(crate) fn set_upgrade_block_reason(&self, reason: Option<String>) {
		*self
			.last_upgrade_block_reason
			.lock()
			.expect("last_upgrade_block_reason mutex poisoned") = reason;
	}

	/// Returns the latest non-transient background upgrade block reason, if any.
	pub(crate) fn upgrade_block_reason(&self) -> Option<String> {
		self.last_upgrade_block_reason
			.lock()
			.expect("last_upgrade_block_reason mutex poisoned")
			.clone()
	}
}
