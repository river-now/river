//! Live Paranoid process runtime, installation inspection, detached read-only observation, and
//! handle factory for all KV, Fleet, Queue, and upgrade-inspection primitives.
//!
//! [`Paranoid::start`] opens an existing installation (V2 or five-table v1) or creates a fresh
//! V2 installation in one PostgreSQL schema, registers this process in `paranoid_instances`
//! (a 4-column table storing `instance_id`, `protocol_version`, `target_storage_epoch`, and
//! `expires_at` with a 60-second TTL), and spawns one unified background supervisor task
//! that renews instance registrations and runs automatic storage upgrades. Each transaction
//! verifies the installation before its first operation and again after application SQL.
//!
//! Applications choose explicitly via [`BackgroundPool`] whether background heartbeats,
//! lease/slot renewals, and upgrades share [`ParanoidConfig::pool`]
//! ([`BackgroundPool::Shared`]) or run on an isolated write pool
//! ([`BackgroundPool::Dedicated`]).

use std::fmt;
use std::sync::{Arc, Mutex};

use primitives_rs::id::time_sortable::SortableId;
use tokio::sync::watch;

use crate::contract::constants as c;
use crate::db::{Database, PgSchemaName, Pool, Read, Write};
use crate::fleet::{
	CacheReader, CoalescingCacheKey, ConcurrencyLimit, CounterKey, CronKey, HolderPrefix, LeaseKey,
	MutexKey, OnceKey, PgCoalescingCache, PgCoalescingCacheConfig, PgCounter, PgCron, PgCronConfig,
	PgLease, PgLeaseRunOptions, PgMutex, PgOnce, PgRateLimiter, PgRateLimiterConfig, PgSemaphore,
	PgThrottler, PgTopic, PgTopicConfig, PgTopicSubscription, SemaphoreKey, SubscriptionKey,
	ThrottlerKey, ThrottlerSettings, TopicKey,
};
use crate::installation::context::RuntimeContext;
use crate::installation::layout::{PgLayout, V1LegacyLayout};
use crate::installation::lifecycle::RuntimeLifecycle;
pub use crate::installation::lifecycle::{
	PgRuntimeShutdown, PgRuntimeShutdownOutcome, PgRuntimeShutdownWaitOptions,
};
pub use crate::installation::mode::PgStorageCompatibility;
use crate::installation::mode::{OpenedStorage, SharedRuntimeMode};
use crate::installation::{
	PgInstallationState, QueueRecoveryPolicy, RecordedInstallationIdentity,
	inspect_installation_state,
};
use crate::kv::{DocumentScope, Namespace, PgDocument, PgRaw, StateSchema};
use crate::queue::PgQueue;
use crate::upgrade::PgUpgradeStatus;
use crate::upgrade::admission::{open_for_start, open_or_create_and_admit_runtime};
pub use crate::{ParanoidError, ParanoidErrorKind};

mod maintenance;
pub use maintenance::{CleanupBatch, CleanupCursor};
mod observer;
mod supervisor;

pub use observer::DetachedObserver;

use supervisor::spawn_supervisor_task;

/// Explicit pool selection for Paranoid's background tasks (instance heartbeats, lease and slot
/// renewals, and automatic storage upgrades).
#[derive(Clone, Debug)]
pub enum BackgroundPool {
	/// Share the primary application write pool in [`ParanoidConfig::pool`].
	Shared,
	/// Use a dedicated write pool with connection capacity separate from [`ParanoidConfig::pool`].
	Dedicated(Pool<Write>),
}

pub use crate::installation::InstallationPolicy;

/// Configuration for [`Paranoid::start`].
pub struct ParanoidConfig {
	/// Primary write pool used by application operations and, when `background_pool` is
	/// [`BackgroundPool::Shared`], by Paranoid's background tasks.
	pub pool: Pool<Write>,
	/// Explicit pool choice for background heartbeats, lease/slot renewals, and upgrades.
	pub background_pool: BackgroundPool,
	/// PostgreSQL schema exclusively owned by this Paranoid installation.
	pub schema: PgSchemaName,
	/// Diagnostic prefix attached to generated holder labels for leases, mutexes, semaphores,
	/// and throttlers (such as hostname or pod name). Holder labels grant no authority.
	pub holder_prefix: HolderPrefix,
	/// Startup must enforce this policy before registering the runtime.
	pub installation: InstallationPolicy,
	/// Minimum Paranoid storage format era that this process must remain compatible with.
	///
	/// Keep this set to the prior storage format era during the first rollout of a
	/// format-changing Paranoid release if you want to keep rollback to prior-era binaries open,
	/// and raise it in a later deployment to authorize Paranoid to promote the installation
	/// automatically in the background once every live instance agrees.
	pub storage_compatibility: PgStorageCompatibility,
}

/// One live Paranoid process runtime and factory for all KV, Fleet, Queue, detached-observer, and
/// upgrade-inspection handles.
///
/// Every handle created from `Paranoid` is a cheap, owned, `Clone` handle backed by shared runtime
/// state, so applications can store handles in structs and move them across tasks without
/// borrowing `&Paranoid`. Calling [`Paranoid::initiate_shutdown`] (or dropping `Paranoid`) stops
/// new operations, drains active work, stops the background supervisor task, and removes this
/// instance from `paranoid_instances`.
pub struct Paranoid {
	ctx: Arc<RuntimeContext>,
}

impl Paranoid {
	/// Inspects what is recorded in `schema` without modifying the database, starting a runtime,
	/// or spawning background tasks.
	pub async fn inspect(
		database: impl Database<Read>,
		schema: &PgSchemaName,
	) -> Result<PgInstallationState, ParanoidError> {
		inspect_installation_state(database, schema).await
	}

	/// Opens an existing installation (V2 or five-table v1) or creates a fresh V2 installation in
	/// `config.schema`, registers this process in `paranoid_instances`, and starts the unified
	/// background supervisor task.
	pub async fn start(config: ParanoidConfig) -> Result<Self, ParanoidError> {
		Self::start_inner(config, true).await
	}

	/// Internal integration-test hook: starts a runtime without activating the background upgrade
	/// loop inside the supervisor so tests can deterministically exercise `V2Migrating`
	/// lazy-migration paths before background backfill runs. Not part of the public API.
	#[doc(hidden)]
	pub async fn __test_start_without_upgrade_driver(
		config: ParanoidConfig,
	) -> Result<Self, ParanoidError> {
		Self::start_inner(config, false).await
	}

	pub(crate) fn context(&self) -> &Arc<RuntimeContext> {
		&self.ctx
	}

	async fn start_inner(
		config: ParanoidConfig,
		allow_upgrade_driver: bool,
	) -> Result<Self, ParanoidError> {
		let ParanoidConfig {
			pool,
			background_pool,
			schema,
			holder_prefix,
			installation,
			storage_compatibility,
		} = config;

		let (background_pool, has_dedicated_pool) = match background_pool {
			BackgroundPool::Shared => (pool.clone(), false),
			BackgroundPool::Dedicated(background_pool) => {
				if pool.shares_connection_capacity(&background_pool) {
					return Err(ParanoidError::invalid_input(
						"background_pool",
						"dedicated background_pool must not share connection capacity with pool",
					));
				}
				(background_pool, true)
			}
		};

		let executor = tokio::runtime::Handle::try_current().map_err(|_| {
			ParanoidError::internal("Paranoid::start must be called inside a Tokio runtime")
		})?;

		let instance_id = SortableId::generate().map_err(|error| {
			ParanoidError::internal(format!("generating runtime instance ID failed: {error}"))
		})?;

		let layout = PgLayout::new(&schema);
		let v1_layout = V1LegacyLayout::new(&schema);

		let identity = if has_dedicated_pool {
			let primary = crate::db::run_transaction_write(
				&pool,
				c::DB_INSTALLATION_OPEN_LABEL,
				async |tx| {
					open_for_start(
						tx,
						&layout,
						&v1_layout,
						installation,
						RecordedInstallationIdentity::DiscoverRecorded,
					)
					.await
				},
			)
			.await?;
			RecordedInstallationIdentity::Require(primary.installation_id)
		} else {
			RecordedInstallationIdentity::DiscoverRecorded
		};
		let installation = open_or_create_and_admit_runtime(
			&background_pool,
			&layout,
			&v1_layout,
			installation,
			identity,
			instance_id,
			storage_compatibility.storage_epoch(),
			c::PARANOID_PROTOCOL_VERSION,
		)
		.await?;

		let initial_mode = installation.storage.mode();

		let (shutdown_tx, shutdown_rx) = watch::channel(false);
		let lifecycle = RuntimeLifecycle::new(
			executor,
			background_pool.clone(),
			installation.layout.clone(),
			instance_id,
			shutdown_tx,
		);

		let mode = SharedRuntimeMode::new(
			installation.installation_id,
			initial_mode,
			Some(lifecycle.clone()),
		);
		let ctx = Arc::new(RuntimeContext {
			installation_id: installation.installation_id,
			instance_id,
			layout: installation.layout,
			v1_layout: installation.v1_layout,
			mode,
			storage_compatibility,
			last_upgrade_block_reason: Mutex::new(None),
			app_pool: pool,
			background_pool,
			holder_prefix: holder_prefix.as_str().to_owned(),
			queue_recovery: installation.queue_recovery,
			lifecycle,
		});

		let run_upgrade_driver = allow_upgrade_driver
			&& match installation.storage {
				OpenedStorage::V1Coexisting(_) => {
					storage_compatibility >= PgStorageCompatibility::V2
				}
				OpenedStorage::V2Migrating(_) | OpenedStorage::Draining => true,
				OpenedStorage::Idle { .. } => false,
			};
		let supervisor = spawn_supervisor_task(Arc::clone(&ctx), shutdown_rx, run_upgrade_driver);
		ctx.lifecycle.set_supervisor_task(supervisor);

		Ok(Self { ctx })
	}

	/// Returns the persistent installation ID.
	pub fn installation_id(&self) -> SortableId {
		self.ctx.installation_id
	}

	/// Returns this runtime process's unique instance ID.
	pub fn instance_id(&self) -> SortableId {
		self.ctx.instance_id
	}

	/// Returns the PostgreSQL schema owned by this installation.
	pub fn schema(&self) -> &PgSchemaName {
		self.ctx.layout.schema()
	}

	/// Returns the installation's recorded Queue recovery policy.
	pub fn queue_recovery(&self) -> QueueRecoveryPolicy {
		self.ctx.queue_recovery
	}

	/// Initiates graceful shutdown idempotently and returns a handle to await completion.
	pub fn initiate_shutdown(&self) -> PgRuntimeShutdown {
		self.ctx.lifecycle.initiate_shutdown()
	}

	/// Returns whether this runtime has completed shutdown.
	pub fn is_stopped(&self) -> bool {
		self.ctx.lifecycle.is_stopped()
	}

	/// Builds a [`DetachedObserver`] for this installation without database work.
	///
	/// The returned observer performs `SELECT`-only reads using any [`Database<Read>`] and
	/// survives runtime shutdown and live V1-to-V2 upgrades.
	pub fn detached_observer(&self) -> DetachedObserver {
		DetachedObserver::from_context(&self.ctx)
	}

	// -----------------------------------------------------------------------
	// KV and Document handles
	// -----------------------------------------------------------------------

	/// Builds a handle for a Raw KV namespace ([`Namespace::Core`] or [`Namespace::Named`])
	/// without database work.
	pub fn raw(&self, namespace: Namespace) -> PgRaw {
		PgRaw::new(Arc::clone(&self.ctx), namespace)
	}

	/// Builds a typed [`PgDocument`] handle for `scope` without database work.
	pub fn document<T, C, Mode: Copy>(
		&self,
		scope: &DocumentScope<T, C, Mode>,
	) -> PgDocument<T, C, Mode>
	where
		T: 'static,
		C: 'static,
	{
		PgDocument::new(Arc::clone(&self.ctx), scope.clone())
	}

	// -----------------------------------------------------------------------
	// Fleet handles
	// -----------------------------------------------------------------------

	/// Builds a handle for one counter without database work.
	pub fn counter(&self, key: CounterKey) -> PgCounter {
		PgCounter::new(Arc::clone(&self.ctx), key)
	}

	/// Builds a handle for an application lease without database work.
	/// While V1 writers coexist, operations reject keys that V1 reserves for
	/// framework leases. V2 stores application leases in a separate domain.
	pub fn lease(&self, key: LeaseKey) -> PgLease {
		PgLease::new_with_domain(Arc::clone(&self.ctx), key, c::LEASE_DOMAIN_APPLICATION)
	}

	/// Builds a handle for one distributed mutex without database work.
	pub fn mutex(&self, key: MutexKey, options: PgLeaseRunOptions) -> PgMutex {
		PgMutex::new(Arc::clone(&self.ctx), key, options)
	}

	/// Builds a handle for one distributed cron coordinator without database work.
	pub fn cron(&self, key: CronKey, config: PgCronConfig) -> PgCron {
		PgCron::new(Arc::clone(&self.ctx), key, config)
	}

	/// Builds a handle for one run-once coordinator without database work.
	pub fn once(&self, key: OnceKey, options: PgLeaseRunOptions) -> PgOnce {
		PgOnce::new(Arc::clone(&self.ctx), key, options)
	}

	/// Builds a handle for one distributed semaphore without database work.
	pub fn semaphore(&self, key: SemaphoreKey, settings: ConcurrencyLimit) -> PgSemaphore {
		PgSemaphore::new(Arc::clone(&self.ctx), key, settings)
	}

	/// Builds a handle from validated settings without database work.
	pub fn throttler(&self, key: ThrottlerKey, settings: ThrottlerSettings) -> PgThrottler {
		PgThrottler::new(Arc::clone(&self.ctx), key, settings)
	}

	/// Opens a keyed rate-limiter group and creates or validates its persistent configuration.
	pub async fn open_rate_limiter(
		&self,
		database: impl Database<Write>,
		config: PgRateLimiterConfig,
	) -> Result<PgRateLimiter, ParanoidError> {
		PgRateLimiter::open(Arc::clone(&self.ctx), database, config).await
	}

	/// Validates cache representations and the selected encoder without database work.
	pub fn coalescing_cache<T, C>(
		&self,
		config: PgCoalescingCacheConfig<T, C>,
	) -> Result<PgCoalescingCache<T, C>, crate::InvalidInputError> {
		PgCoalescingCache::new(Arc::clone(&self.ctx), config)
	}

	/// Opens a read-only cache handle. The schema may omit every encoder.
	pub fn coalescing_cache_reader<T, C>(
		&self,
		key: CoalescingCacheKey,
		schema: Arc<StateSchema<T, C>>,
	) -> Result<PgCoalescingCache<T, C, CacheReader>, crate::InvalidInputError> {
		PgCoalescingCache::new_reader(Arc::clone(&self.ctx), key, schema)
	}

	/// Validates topic representations and the selected encoder without database work.
	pub fn topic<T, C>(
		&self,
		config: PgTopicConfig<T, C>,
	) -> Result<PgTopic<T, C>, crate::InvalidInputError> {
		PgTopic::new(Arc::clone(&self.ctx), config)
	}

	/// Opens a subscription without a publisher. The schema may omit every encoder.
	/// The subscription can still acknowledge pages and control its own cursor.
	pub fn topic_subscription<T, C>(
		&self,
		topic_key: TopicKey,
		subscription_key: SubscriptionKey,
		schema: Arc<StateSchema<T, C>>,
	) -> Result<PgTopicSubscription<T, C>, crate::InvalidInputError> {
		PgTopicSubscription::new(Arc::clone(&self.ctx), topic_key, subscription_key, schema)
	}

	// -----------------------------------------------------------------------
	// Queue handle
	// -----------------------------------------------------------------------

	/// Builds a handle for the installation's Queue without database work.
	pub fn queue(&self, payload_json_size_limit: usize) -> Result<PgQueue, ParanoidError> {
		PgQueue::new(Arc::clone(&self.ctx), payload_json_size_limit)
	}

	// -----------------------------------------------------------------------
	// Online upgrade inspection
	// -----------------------------------------------------------------------

	/// Inspects the installation's online upgrade status without modifying the database.
	pub async fn inspect_upgrade(
		&self,
		database: impl Database<Read>,
	) -> Result<PgUpgradeStatus, ParanoidError> {
		crate::upgrade::inspect_upgrade(&self.ctx, database).await
	}
}

impl Drop for Paranoid {
	fn drop(&mut self) {
		self.ctx.lifecycle.initiate_shutdown();
	}
}

impl fmt::Debug for Paranoid {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("Paranoid")
			.field("installation_id", &self.ctx.installation_id)
			.field("instance_id", &self.ctx.instance_id)
			.field("schema", &self.ctx.layout.schema().as_str())
			.field("mode", &self.ctx.mode.load())
			.finish()
	}
}
