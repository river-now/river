//! A fresh grant must have an owner before the transaction can commit.

use tokio::sync::oneshot;

use super::lifecycle::{RuntimeWorkGuard, return_after_claim_transaction};
use crate::db::{Tx, Write};

/// Release only the undelivered grant, by its private capability. A second
/// attempt after a delayed commit must leave any replacement owner alone.
pub(crate) trait ReleaseOnAbandonment: Send + Sync + 'static {
	fn release_if_undelivered(&self) -> impl Future<Output = ()> + Send;
}

pub(crate) struct PendingGrant<G: ReleaseOnAbandonment> {
	pending: Option<(G, RuntimeWorkGuard, oneshot::Receiver<()>)>,
}

impl<G: ReleaseOnAbandonment> PendingGrant<G> {
	pub(crate) fn arm(tx: &mut Tx<'_, Write>, work: RuntimeWorkGuard, grant: G) -> Self {
		let (until_end, ended) = oneshot::channel();
		tx.retain_resource(until_end);
		Self {
			pending: Some((grant, work, ended)),
		}
	}

	/// Hand off the grant synchronously or discard it on a confirmed rollback.
	pub(crate) fn disarm(mut self) -> (G, RuntimeWorkGuard) {
		let (grant, work, _) = self.pending.take().expect("grant is still pending");
		(grant, work)
	}
}

impl<G: ReleaseOnAbandonment> Drop for PendingGrant<G> {
	fn drop(&mut self) {
		if let Some((grant, work, ended)) = self.pending.take() {
			work.spawn(async move {
				return_after_claim_transaction(ended, || grant.release_if_undelivered()).await;
			});
		}
	}
}
