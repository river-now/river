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
	PgGateGroup, PgGatePolicy, PgLease, PgLeaseRunOptions, PgMutex, PgOnce, PgRateLimiter, PgTopic,
	PgTopicConfig, PgTopicSubscription, RateLimit, SubscriptionKey, ThrottlerSettings, TopicKey,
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
	PgInstallationState, RecordedInstallationIdentity, inspect_installation_state,
};
use crate::kv::{
	PgDocuments, PgEncryptedDocuments, PgEncryptedRaw, PgRaw, RecordNamespace, StateSchema,
};
use crate::queue::PgQueue;
use crate::upgrade::PgUpgradeStatus;
use crate::upgrade::admission::{
	RuntimeRegistration, open_for_start, open_or_create_and_admit_runtime,
};
pub use crate::{ParanoidError, ParanoidErrorKind};

mod maintenance;
pub use maintenance::{CleanupBatch, CleanupCursor};
mod observer;
mod scope;
pub use scope::{ScopedStorage, StorageScope};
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
	cache_fills: Arc<crate::fleet::cache::LocalFills>,
	settlements: Arc<crate::fleet::gates::settlements::LocalSettlements>,
	ctx: Arc<RuntimeContext>,
}

pub(super) mod upgrade_verification {
	use super::{Paranoid, ParanoidConfig, ParanoidError};

	/// Keeps the supervisor active without advancing storage upgrades in the background.
	pub async fn start_runtime_without_upgrade_driver(
		config: ParanoidConfig,
	) -> Result<Paranoid, ParanoidError> {
		Paranoid::start_inner(config, false).await
	}

	/// Stops at the V2 migrating phase so that tests can exercise lazy migration before backfill.
	pub async fn cut_over_v1_to_v2_without_backfill(
		runtime: &Paranoid,
	) -> Result<(), ParanoidError> {
		crate::upgrade::from_v1::cutover::perform_atomic_cutover(runtime.context()).await
	}
}

impl Paranoid {
	pub(crate) fn cache_waiter_count(&self) -> usize {
		self.cache_fills.waiter_count()
	}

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
	///
	/// Keep the Tokio runtime that starts Paranoid running until shutdown finishes. It runs
	/// queue workers, managed claim renewal and cleanup, even for operations started from
	/// another runtime. Each database pool also needs its own opening runtime to stay active.
	pub async fn start(config: ParanoidConfig) -> Result<Self, ParanoidError> {
		Self::start_inner(config, true).await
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
			RuntimeRegistration {
				instance_id,
				storage_compatibility,
				max_local_protocol: c::PARANOID_PROTOCOL_VERSION,
			},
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
			coherence: Default::default(),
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
		let settlements = Arc::default();
		let supervisor = spawn_supervisor_task(
			Arc::clone(&ctx),
			Arc::clone(&settlements),
			shutdown_rx,
			run_upgrade_driver,
		);
		ctx.lifecycle.set_supervisor_task(supervisor);

		Ok(Self {
			ctx,
			settlements,
			cache_fills: Arc::default(),
		})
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

	/// Initiates graceful shutdown idempotently and returns a handle to await completion.
	///
	/// A callback draining in a transaction owned by this runtime can keep
	/// using that transaction with this runtime. This does not admit new work
	/// on pools or application-owned transactions. Claim, deadline and shutdown
	/// grace checks still apply.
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

	/// Selects a plaintext byte collection. The [`core_raw_namespace`](crate::kv::core_raw_namespace)
	/// is also available before V1 cutover.
	pub fn raw(&self, namespace: RecordNamespace) -> PgRaw {
		PgRaw::new(Arc::clone(&self.ctx), namespace)
	}

	/// Selects an encrypted byte collection. This neither accesses nor
	/// converts the plaintext collection of the same name.
	pub fn encrypted_raw(
		&self,
		namespace: RecordNamespace,
		keyset: Arc<primitives_rs::crypto::keysets::Keyset>,
	) -> PgEncryptedRaw {
		PgEncryptedRaw::new(Arc::clone(&self.ctx), namespace, keyset)
	}

	/// Selects a plaintext collection. Use [`PgDocuments::using`] for typed reads and writes.
	pub fn documents(&self, namespace: RecordNamespace) -> PgDocuments {
		PgDocuments::new(Arc::clone(&self.ctx), namespace)
	}

	/// Selects an encrypted collection independent of plaintext documents.
	/// The codec and application own decoded values and any copies they retain.
	pub fn encrypted_documents(
		&self,
		namespace: RecordNamespace,
		keyset: Arc<primitives_rs::crypto::keysets::Keyset>,
	) -> PgEncryptedDocuments {
		PgEncryptedDocuments::new(Arc::clone(&self.ctx), namespace, keyset)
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

	/// Registers a semaphore policy. Select resource keys with the returned group.
	pub async fn open_semaphore(
		&self,
		database: impl Database<Write>,
		policy: PgGatePolicy<ConcurrencyLimit>,
	) -> Result<PgGateGroup<ConcurrencyLimit>, ParanoidError> {
		crate::fleet::gates::policy::open_group(
			Arc::clone(&self.ctx),
			Arc::clone(&self.settlements),
			database,
			policy,
		)
		.await
	}

	/// Registers a throttler policy. Select resource keys with the returned group.
	/// During V1 coexistence use unchanged settings and the original opaque key.
	pub async fn open_throttler(
		&self,
		database: impl Database<Write>,
		policy: PgGatePolicy<ThrottlerSettings>,
	) -> Result<PgGateGroup<ThrottlerSettings>, ParanoidError> {
		crate::fleet::gates::policy::open_group(
			Arc::clone(&self.ctx),
			Arc::clone(&self.settlements),
			database,
			policy,
		)
		.await
	}

	/// Opens a keyed rate-limiter group and creates or validates its persistent configuration.
	pub async fn open_rate_limiter(
		&self,
		database: impl Database<Write>,
		config: PgGatePolicy<RateLimit>,
	) -> Result<PgRateLimiter, ParanoidError> {
		PgRateLimiter::open(Arc::clone(&self.ctx), database, config).await
	}

	/// Validates cache representations and the selected encoder without database work.
	pub fn coalescing_cache<T, C>(
		&self,
		config: PgCoalescingCacheConfig<T, C>,
	) -> Result<PgCoalescingCache<T, C>, crate::InvalidInputError> {
		PgCoalescingCache::new(Arc::clone(&self.ctx), Arc::clone(&self.cache_fills), config)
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
	pub fn queue(&self, payload_size_limit: usize) -> Result<PgQueue, ParanoidError> {
		PgQueue::new(Arc::clone(&self.ctx), payload_size_limit)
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
