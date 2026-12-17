//! Runtime registration renewals and online upgrades make progress independently.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use crate::contract::constants as c;
use crate::fleet::gates::settlements::LocalSettlements;
use crate::installation::context::RuntimeContext;
use crate::installation::instances::{
	INSTANCE_HEARTBEAT_INTERVAL, TRANSITION_HEARTBEAT_INTERVAL, protocol_version_for_mode,
};
use crate::installation::mode::RuntimeMode;
use crate::upgrade::admission::refresh_or_readmit_instance;
use crate::upgrade::{BackgroundStepOutcome, run_background_upgrade_step};
use crate::{ParanoidError, ParanoidErrorKind};

const WAITING_POLL_INTERVAL: Duration = Duration::from_millis(250);
const ERROR_BACKOFF_INTERVAL: Duration = Duration::from_secs(2);

/// Spawns the single background supervisor task for `ctx`.
///
/// The task exits cleanly as soon as `shutdown_rx` signals shutdown or the lifecycle leaves
/// `Running` (for example, when protocol-fence re-admission initiates self-shutdown).
pub(crate) fn spawn_supervisor_task(
	ctx: Arc<RuntimeContext>,
	registry: Arc<LocalSettlements>,
	shutdown_rx: watch::Receiver<bool>,
	run_upgrade_driver: bool,
) -> tokio::task::JoinHandle<()> {
	ctx.lifecycle.executor().clone().spawn(async move {
		let coherence = crate::coherence::supervise(&ctx, shutdown_rx.clone());
		let heartbeat = run_heartbeats(&ctx, shutdown_rx.clone());
		let settlements = repair_settlements(&ctx, &registry, shutdown_rx.clone());
		let upgrades = async {
			if run_upgrade_driver {
				run_upgrades(&ctx, shutdown_rx).await;
			}
		};
		tokio::join!(heartbeat, upgrades, settlements, coherence);
	})
}

async fn repair_settlements(
	ctx: &RuntimeContext,
	registry: &LocalSettlements,
	mut shutdown: watch::Receiver<bool>,
) {
	let repair = async {
		// A grant may commit after its abandoned connection disappears.
		// Scan promptly on notification, then one bounded window per tick
		// for late commits that the first pass could not yet observe.
		registry.wait_for_orphans().await;
		let mut cursor = Vec::new();
		let mut immediate = true;
		while ctx.lifecycle.is_running() {
			match registry.reclaim(ctx, &cursor).await {
				Err(_) => {
					tokio::time::sleep(ERROR_BACKOFF_INTERVAL).await;
					continue;
				}
				Ok(Some(next)) => {
					cursor = next;
					if immediate {
						continue;
					}
				}
				Ok(None) => cursor.clear(),
			}
			tokio::select! {
				() = registry.wait_for_orphans() => {
					cursor.clear();
					immediate = true;
				}
				() = tokio::time::sleep(INSTANCE_HEARTBEAT_INTERVAL) => immediate = false,
			}
		}
	};
	tokio::select! {
		_ = shutdown.wait_for(|closing| *closing) => {}
		() = repair => {}
	}
}

async fn run_heartbeats(ctx: &RuntimeContext, mut shutdown: watch::Receiver<bool>) {
	let mut protocol = protocol_version_for_mode(ctx.mode.load());
	while ctx.lifecycle.is_running() && !*shutdown.borrow() {
		tokio::select! {
			biased;
			_ = shutdown.changed() => return,
			() = tokio::time::sleep(heartbeat_interval(ctx, protocol)) => {
				match run_heartbeat_tick(ctx).await {
					Ok(persisted) => protocol = protocol.max(persisted),
					Err(error) if matches!(error.kind(), ParanoidErrorKind::ConfigMismatch
						| ParanoidErrorKind::UnsupportedFormatVersion) => {
						drop(ctx.lifecycle.initiate_shutdown());
						return;
					}
					Err(_) => {}
				}
			}
		}
	}
}

async fn run_upgrades(ctx: &Arc<RuntimeContext>, mut shutdown: watch::Receiver<bool>) {
	while ctx.lifecycle.is_running() && !*shutdown.borrow() {
		let Some(next) = run_upgrade_tick(ctx).await else {
			return;
		};
		tokio::select! {
			biased;
			_ = shutdown.changed() => return,
			() = tokio::time::sleep_until(next) => {}
		}
	}
}

fn heartbeat_interval(ctx: &RuntimeContext, advertised_protocol: i32) -> Duration {
	if advertised_protocol < c::PARANOID_PROTOCOL_VERSION
		|| ctx.mode.load() != RuntimeMode::V2Native
	{
		TRANSITION_HEARTBEAT_INTERVAL
	} else {
		INSTANCE_HEARTBEAT_INTERVAL
	}
}

async fn run_heartbeat_tick(ctx: &RuntimeContext) -> Result<i32, ParanoidError> {
	if ctx.mode.load() != RuntimeMode::V2Native {
		ctx.read(
			&ctx.background_pool,
			c::DB_INSTANCES_HEARTBEAT_LABEL,
			async |_| Ok(()),
		)
		.await?;
	}
	refresh_or_readmit_instance(ctx, c::DB_INSTANCES_HEARTBEAT_LABEL).await
}

async fn run_upgrade_tick(ctx: &Arc<RuntimeContext>) -> Option<Instant> {
	match run_background_upgrade_step(ctx).await {
		Ok(BackgroundStepOutcome::Idle) => None,
		Ok(BackgroundStepOutcome::Waiting) => {
			ctx.set_upgrade_block_reason(None);
			Some(Instant::now() + WAITING_POLL_INTERVAL)
		}
		Err(error) if error.kind() == ParanoidErrorKind::RuntimeStopped => None,
		Err(error) => {
			if matches!(
				error.kind(),
				ParanoidErrorKind::PreconditionFailed
					| ParanoidErrorKind::InvalidState
					| ParanoidErrorKind::ConfigMismatch
					| ParanoidErrorKind::UnsupportedFormatVersion
					| ParanoidErrorKind::Overflow
			) || error
				.database_error()
				.and_then(|db| db.sql_state())
				.is_some_and(|state| state.as_str() == c::SQLSTATE_UNIQUE_VIOLATION)
			{
				ctx.set_upgrade_block_reason(Some(error.to_string()));
			}
			Some(Instant::now() + ERROR_BACKOFF_INTERVAL)
		}
	}
}
