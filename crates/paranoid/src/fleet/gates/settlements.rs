//! The runtime registration proves only that a process is alive. A lost
//! settlement reply or failed release may still orphan one of its grants.
//! Track live local outcomes through commit, and scan this owner's durable
//! settlements only after a local claim leaves without confirmed release.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

use super::activity::settlement_hash;
use super::policy::invalid_activity;
use crate::ParanoidError;
use crate::contract::constants as c;
use crate::db::{Tx, Write, bytea::Bytea, owned_portable_query};
use crate::fleet::acquisition_capability::AcquisitionCapability;
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::check_row_format_version;

#[derive(Default)]
pub(crate) struct LocalSettlements {
	active: Mutex<HashSet<[u8; 32]>>,
	orphaned: Notify,
}

pub(in crate::fleet) struct Settlement {
	pub capability: AcquisitionCapability,
	registry: Arc<LocalSettlements>,
}

impl Settlement {
	// Register before the acquisition transaction can commit. A concurrent
	// scan sees the row only after this capability is in the live set.
	pub fn new(registry: Arc<LocalSettlements>, capability: AcquisitionCapability) -> Self {
		registry
			.active
			.lock()
			.expect("active settlements")
			.insert(settlement_hash(&capability));
		Self {
			registry,
			capability,
		}
	}

	pub fn confirmed(&self) {
		self.registry
			.active
			.lock()
			.expect("active settlements")
			.remove(&settlement_hash(&self.capability));
	}
}

impl Drop for Settlement {
	fn drop(&mut self) {
		if self
			.registry
			.active
			.lock()
			.expect("active settlements")
			.remove(&settlement_hash(&self.capability))
		{
			self.registry.orphaned.notify_one();
		}
	}
}

impl LocalSettlements {
	pub(crate) async fn wait_for_orphans(&self) {
		self.orphaned.notified().await;
	}

	pub(crate) async fn reclaim(
		&self,
		ctx: &RuntimeContext,
		cursor: &[u8],
	) -> Result<Option<Vec<u8>>, ParanoidError> {
		ctx.write(&ctx.background_pool, c::CLEANUP_LABEL, async |tx| {
			self.reclaim_window(tx, ctx, cursor).await
		})
		.await
	}

	async fn reclaim_window(
		&self,
		tx: &mut Tx<'_, Write>,
		ctx: &RuntimeContext,
		cursor: &[u8],
	) -> Result<Option<Vec<u8>>, ParanoidError> {
		const BATCH: i64 = 32;
		let query = audited_sql!(
			"SELECT token_hash,format_version FROM {pending} WHERE instance_id OPERATOR(pg_catalog.=) $1 \
                     AND token_hash OPERATOR(pg_catalog.>) $2 ORDER BY token_hash LIMIT {batch}",
			pending = &ctx.layout.gate_settlements,
			batch = &BATCH,
		);
		let owner = ctx.instance_id.as_bytes().as_slice();
		let rows = tx
			.fetch_all_as::<(Bytea, i16)>(
				c::CLEANUP_LABEL,
				owned_portable_query(query)
					.bind_validated(owner)
					.bind_validated(cursor),
			)
			.await?;
		let next = rows
			.last()
			.filter(|_| rows.len() == BATCH as usize)
			.map(|(token, _)| token.0.clone());
		let mut orphaned = Vec::new();
		{
			let active = self.active.lock().expect("active settlements");
			for (token, format) in rows {
				check_row_format_version(format)?;
				let hash: [u8; 32] = token
					.0
					.as_slice()
					.try_into()
					.map_err(|_| invalid_activity())?;
				if !active.contains(&hash) {
					orphaned.push(token.0)
				}
			}
		}
		if !orphaned.is_empty() {
			// Hashes are immutable, one-use verifiers. No newer grant
			// can become live under a verifier already abandoned.
			let delete = audited_sql!(
				"DELETE FROM {pending} WHERE instance_id OPERATOR(pg_catalog.=) $1 \
                         AND token_hash OPERATOR(pg_catalog.=) ANY($2::pg_catalog.bytea[]) AND format_version OPERATOR(pg_catalog.>=) 1 AND format_version OPERATOR(pg_catalog.<=) {max_format}",
				pending = &ctx.layout.gate_settlements,
				max_format = &c::MAX_SUPPORTED_FORMAT_VERSION,
			);
			tx.exec(
				c::CLEANUP_LABEL,
				owned_portable_query(delete)
					.bind_validated(owner)
					.bind_validated(orphaned),
			)
			.await?;
		}
		Ok(next)
	}
}
