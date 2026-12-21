//! Single-flight coalescing cache backed directly by `paranoid_counters`
//! (`COUNTER_DOMAIN_CACHE_EPOCH`), `paranoid_kv` (`KV_DOMAIN_CACHE_ENTRY`), and `paranoid_leases`.
//!
//! - [`PgCoalescingCache::fetch`] reads entry + invalidation epoch in **1 LEFT JOIN SELECT**.
//! - [`PgCoalescingCache::invalidate_all`] bumps the cache's epoch in `paranoid_counters` in **1 UPSERT**.
//! - [`PgCoalescingCache::fetch_or_compute`] coordinates concurrent misses through
//!   [`TaskSupervisor`], performing a single-CTE fresh-check + lease acquisition and a
//!   single-CTE atomic value publish + lease verification/release.

pub(crate) mod cleanup;
mod local;
pub(crate) use local::LocalFills;

use std::error::Error as StdError;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use primitives_rs::time::sleep_for;

use tokio::time::Instant;

use crate::contract::constants as c;
use crate::db::audited_sql::{PgClockMicrosSql, PgStatementMicrosSql};
use crate::db::bytea::Bytea;
use crate::db::{
	Database, DatabaseError, Read, TransactionFailure, Tx, Write, owned_portable_query,
};
use crate::error::{ClaimRelease, ParanoidError};
use crate::fleet::CoalescingCacheKey;
use crate::fleet::lease::{
	FencingToken, HolderId, LeaseKey, PgLease, PgLeaseAcquireWaitOptions, PgLeaseClaim,
	PgLeaseHolder, PgLeaseRunOptions, Token, hash_lease_token,
};
use crate::fleet::namespace_keys::{cache_lease_key, cache_record_key, validated_cache_key_parts};
use crate::fleet::supervisor::{
	AcquireAttempt, BackendAcquireResult, ClaimBackend, ClaimContext, ClaimFinalizeSettlement,
	ClaimRegistration, ClaimRenewalPolicy, OwnedClaim, TaskSupervisor, WaitingAcquireOutcome,
};
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::PgLayout;
use crate::installation::mode::RuntimeMode;
use crate::invalid_input::InvalidInputError;
use crate::kv::entries::KvDomain;
use crate::kv::{StateRepresentationFormat, StateSchema, Ttl};
use crate::records::state_schema::{WriterVersion, validate_schema};
use crate::upgrade::from_v1::cache::{
	V1CacheAcquireOutcome, V1CacheReaderCapabilities, delete_cache_entry_in_v1,
	delete_v1_cache_entry_for_migrating, fetch_cache_in_v1, invalidate_all_cache_in_v1,
	lazy_migrate_cache_entry, publish_cache_and_release_in_v1, read_v1_cache_entry_for_migrating,
	read_v1_cache_epoch_for_migrating, try_acquire_cache_in_v1,
};

/// Configuration for [`PgCoalescingCache`].
pub struct PgCoalescingCacheConfig<T, C> {
	/// The cache's key, shared by all entries of this cache.
	pub key: CoalescingCacheKey,
	/// Versioned payload schema used to encode and decode cached values directly as `BYTEA`.
	pub schema: Arc<StateSchema<T, C>>,
	/// Positive schema version written for newly computed values (must fit in `i32`).
	pub writer_version: u32,
	/// Validated timing and lease options for fetches and computations.
	pub options: PgCoalescingCacheOptions,
}

/// The longest time that one computation of a value can run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PgCoalescingCacheComputeTimeout {
	/// A computation runs until it returns.
	NoLimit,
	/// A computation that runs longer than this positive duration fails.
	/// The duration must fit in signed microseconds and the local monotonic
	/// clock must support the deadline.
	After(Duration),
}

/// Validated options of a coalescing cache.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PgCoalescingCacheOptions {
	value_ttl: Ttl,
	lease_wait_timeout: Duration,
	compute_timeout: PgCoalescingCacheComputeTimeout,
	compute_lease_options: PgLeaseRunOptions,
	acquire_wait_options: PgLeaseAcquireWaitOptions,
}

impl PgCoalescingCacheOptions {
	/// Validates the cache options without database work.
	pub fn new(
		value_ttl: Ttl,
		lease_wait_timeout: Duration,
		compute_timeout: PgCoalescingCacheComputeTimeout,
		compute_lease_options: PgLeaseRunOptions,
		acquire_wait_options: PgLeaseAcquireWaitOptions,
	) -> Result<Self, InvalidInputError> {
		if lease_wait_timeout.is_zero()
			|| primitives_rs::time::duration_to_ceil_micros_i64(lease_wait_timeout).is_err()
		{
			return Err(InvalidInputError::new(
				"lease_wait_timeout",
				"lease_wait_timeout must be positive and fit in signed microseconds",
			));
		}
		if let PgCoalescingCacheComputeTimeout::After(timeout) = compute_timeout {
			if timeout.is_zero()
				|| primitives_rs::time::duration_to_ceil_micros_i64(timeout).is_err()
			{
				return Err(InvalidInputError::new(
					"compute_timeout",
					"compute_timeout must be positive and fit in signed microseconds",
				));
			}
			crate::invalid_input::local_deadline("compute_timeout", timeout)?;
		}
		Ok(Self {
			value_ttl,
			lease_wait_timeout,
			compute_timeout,
			compute_lease_options,
			acquire_wait_options,
		})
	}

	/// Returns how long a stored value stays fresh.
	pub const fn value_ttl(self) -> Ttl {
		self.value_ttl
	}

	/// Returns the time that a fetch waits for another holder's computation before timing out.
	pub const fn lease_wait_timeout(self) -> Duration {
		self.lease_wait_timeout
	}

	/// Returns the maximum duration allowed for one computation.
	pub const fn compute_timeout(self) -> PgCoalescingCacheComputeTimeout {
		self.compute_timeout
	}

	/// Returns the lease options for one computation.
	pub const fn compute_lease_options(self) -> PgLeaseRunOptions {
		self.compute_lease_options
	}

	/// Returns the retry-delay options while waiting for another holder's computation.
	pub const fn acquire_wait_options(self) -> PgLeaseAcquireWaitOptions {
		self.acquire_wait_options
	}
}

/// A cache handle with this mode can fetch existing entries without a writer or lease settings.
#[derive(Clone, Copy, Debug)]
pub struct CacheReader;

/// A cache handle with this mode can compute, publish and invalidate entries.
#[derive(Clone)]
pub struct CacheWriter {
	fills: Arc<LocalFills>,
	writer_version: WriterVersion,
	options: PgCoalescingCacheOptions,
}

impl fmt::Debug for CacheWriter {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("CacheWriter")
			.field("writer_version", &self.writer_version)
			.field("options", &self.options)
			.finish_non_exhaustive()
	}
}

/// One distributed coalescing cache backed by `paranoid_counters`, `paranoid_kv`, and
/// `paranoid_leases`.
pub struct PgCoalescingCache<T, C, Mode = CacheWriter> {
	ctx: Arc<RuntimeContext>,
	key: CoalescingCacheKey,
	local_key: Option<CoalescingCacheKey>,
	schema: Arc<StateSchema<T, C>>,
	mode: Mode,
}

impl<T, C, Mode: Clone> Clone for PgCoalescingCache<T, C, Mode> {
	fn clone(&self) -> Self {
		Self {
			ctx: Arc::clone(&self.ctx),
			key: self.key.clone(),
			local_key: self.local_key.clone(),
			schema: Arc::clone(&self.schema),
			mode: self.mode.clone(),
		}
	}
}

impl<T, C, Mode: fmt::Debug> fmt::Debug for PgCoalescingCache<T, C, Mode> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgCoalescingCache")
			.field("key", &self.key)
			.field("mode", &self.mode)
			.finish_non_exhaustive()
	}
}

impl<T, C> PgCoalescingCache<T, C, CacheReader> {
	pub(crate) fn new_reader(
		ctx: Arc<RuntimeContext>,
		key: CoalescingCacheKey,
		schema: Arc<StateSchema<T, C>>,
	) -> Result<Self, InvalidInputError> {
		validate_schema(&schema)?;
		Ok(Self {
			ctx,
			key,
			local_key: None,
			schema,
			mode: CacheReader,
		})
	}
}

impl<T, C, Mode> PgCoalescingCache<T, C, Mode> {
	pub(crate) fn bind_scope(mut self, name: String) -> Result<Self, InvalidInputError> {
		let physical = CoalescingCacheKey(name);
		cache_lease_key(&physical, &[])?;
		self.local_key = Some(std::mem::replace(&mut self.key, physical));
		Ok(self)
	}

	/// Returns the cache's key.
	pub fn key(&self) -> &CoalescingCacheKey {
		self.local_key.as_ref().unwrap_or(&self.key)
	}

	/// Reads one entry's value when it is stored and fresh (1 LEFT JOIN SELECT). Grants nothing.
	pub async fn fetch<S, I>(
		&self,
		database: impl Database<Read>,
		key_parts: I,
	) -> Result<Option<T>, ParanoidError>
	where
		C: StdError + Send + Sync + 'static,
		S: AsRef<str>,
		I: IntoIterator<Item = S>,
	{
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		let validated_parts = validated_cache_key_parts(key_parts)?;
		let entry_key = cache_lease_key(&self.key, &validated_parts)?;
		let cache_key = &self.key;
		let ctx = &self.ctx;
		let reader_capabilities =
			V1CacheReaderCapabilities::from_schema(self.schema.capabilities());
		let raw = if let Some(pool) = ctx.native_pool(&database) {
			read_native_cache_entry(ctx, pool, cache_key, &entry_key).await?
		} else {
			ctx.read(database, c::CACHE_FETCH_LABEL, async |tx| {
				if cache_key.scoped_name().is_some() {
					tx.storage_mode().require_v2_storage()?;
				} else if let Some(v1_entry) = fetch_cache_in_v1(
					tx,
					ctx,
					cache_key.as_str(),
					&validated_parts,
					&reader_capabilities,
				)
				.await?
				{
					return Ok(v1_entry.map(|entry| RawCachedEntry {
						schema_version: entry.schema_version,
						payload: entry.payload,
					}));
				}
				// Backfill moves each row from legacy to native storage in one transaction.
				// Read the source first so that a move between statements cannot hide the row.
				let (legacy_epoch, legacy_entry) = if cache_key.scoped_name().is_none()
					&& tx.storage_mode() == RuntimeMode::V2Migrating
				{
					let epoch =
						read_v1_cache_epoch_for_migrating(tx, &ctx.v1_layout, cache_key.as_str())
							.await?
							.unwrap_or(0);
					let entry = read_v1_cache_entry_for_migrating(
						tx,
						ctx,
						cache_key.as_str(),
						&validated_parts,
					)
					.await?;
					(epoch, entry)
				} else {
					(0, None)
				};
				let (native_entry, native_epoch) =
					fetch_fresh_entry_v2_with_epoch(tx, &ctx.layout, cache_key, &entry_key).await?;
				let epoch = native_epoch.max(legacy_epoch);
				if let Some((entry_epoch, entry)) = native_entry {
					return Ok((entry_epoch >= epoch).then_some(entry));
				}
				Ok(legacy_entry
					.filter(|entry| {
						entry.epoch >= epoch
							&& entry.expires_at.is_none_or(|end| end > entry.observed_at)
					})
					.map(|entry| RawCachedEntry {
						schema_version: entry.schema_version,
						payload: entry.payload,
					}))
			})
			.await?
		};

		match raw {
			Some(entry) => self
				.schema
				.decode(entry.schema_version, &entry.payload)
				.map(Some)
				.map_err(|e| ParanoidError::codec(e, None, None, None)),
			None => Ok(None),
		}
	}
}

impl<T, C> PgCoalescingCache<T, C> {
	pub(crate) fn new(
		ctx: Arc<RuntimeContext>,
		fills: Arc<LocalFills>,
		config: PgCoalescingCacheConfig<T, C>,
	) -> Result<Self, InvalidInputError> {
		let writer_version = WriterVersion::new(&config.schema, config.writer_version)?;
		Ok(Self {
			ctx,
			key: config.key,
			local_key: None,
			schema: config.schema,
			mode: CacheWriter {
				fills,
				writer_version,
				options: config.options,
			},
		})
	}

	/// Removes a stored value and returns whether the row existed. A computation
	/// that is already running can refill it. Use [`Self::invalidate`] when the
	/// underlying data changes.
	pub async fn evict<S, I>(
		&self,
		database: impl Database<Write>,
		key_parts: I,
	) -> Result<bool, ParanoidError>
	where
		S: AsRef<str>,
		I: IntoIterator<Item = S>,
	{
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		let validated_parts = validated_cache_key_parts(key_parts)?;
		let entry_key = cache_lease_key(&self.key, &validated_parts)?;
		let cache_key = &self.key;
		let ctx = &self.ctx;
		ctx.write_single(
			database,
			c::CACHE_EVICT_LABEL,
			async |tx| {
				if cache_key.scoped_name().is_some() {
					tx.storage_mode().require_v2_storage()?;
					return Ok(None);
				}
				if let Some(deleted) =
					delete_cache_entry_in_v1(tx, ctx, cache_key.as_str(), &validated_parts).await?
				{
					return Ok(Some(deleted));
				}
				if delete_v1_cache_entry_for_migrating(
					tx,
					ctx,
					cache_key.as_str(),
					&validated_parts,
				)
				.await?
				{
					return Ok(Some(true));
				}
				Ok(None)
			},
			|| eviction_query(&ctx.layout, cache_key, &entry_key),
			async |_, (existing, deleted)| {
				if let Some(found) = existing {
					check_row_format_version(found)?;
				}
				Ok(deleted)
			},
		)
		.await
	}

	/// Removes one value and prevents pending computations from publishing it.
	/// Pass the transaction that updates the source data to invalidate atomically.
	/// A running computation retains its lease and can return its own result.
	/// The next fill waits for release or expiry. V1 writers cannot honor this
	/// operation, so it requires V2 cutover.
	pub async fn invalidate<S, I>(
		&self,
		database: impl Database<Write>,
		key_parts: I,
	) -> Result<(), ParanoidError>
	where
		S: AsRef<str>,
		I: IntoIterator<Item = S>,
	{
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		let parts = validated_cache_key_parts(key_parts)?;
		let lease = cache_lease_key(&self.key, &parts)?;
		let ctx = &self.ctx;
		ctx.write_with_savepoint(database, c::CACHE_INVALIDATE_LABEL, async |tx| {
			match tx.storage_mode() {
				RuntimeMode::V1Coexisting => {
					return Err(ParanoidError::precondition_failed(
						"Single-entry invalidation requires V2 cutover because V1 writers cannot enforce it.",
					));
				}
				RuntimeMode::V2Migrating if self.key.scoped_name().is_none() => {
					lazy_migrate_cache_entry(tx, ctx, self.key.as_str(), &parts).await?;
					crate::upgrade::from_v1::fleet::lazy_migrate_lease(
						tx,
						ctx,
						crate::upgrade::from_v1::fleet::LeaseIdentity {
							domain: c::LEASE_DOMAIN_LEASE,
							key: lease.as_str(),
						},
					)
					.await?;
				}
				RuntimeMode::V2Native | RuntimeMode::V2Migrating => {}
			}
			invalidate_entry_v2(tx, &ctx.layout, &self.key, &lease).await
		})
		.await
	}

	/// Advances the cache epoch in constant time. Readers ignore every value
	/// from a previous epoch, even if a concurrent writer publishes it later.
	/// Installation cleanup reclaims these values in bounded batches, including
	/// values without an expiry.
	pub async fn invalidate_all(
		&self,
		database: impl Database<Write>,
	) -> Result<(), ParanoidError> {
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		let ctx = &self.ctx;
		let key = &self.key;
		ctx.write_single(
			database,
			c::CACHE_INVALIDATE_ALL_LABEL,
			async |tx| {
				if key.scoped_name().is_some() {
					tx.storage_mode().require_v2_storage()?;
					return Ok(None);
				}
				if invalidate_all_cache_in_v1(tx, ctx, key.as_str())
					.await?
					.is_some()
				{
					return Ok(Some(()));
				}
				crate::upgrade::from_v1::fleet::maybe_lazy_migrate_cache_epoch(
					tx,
					ctx,
					key.as_str(),
				)
				.await?;
				Ok(None)
			},
			|| invalidate_all_query(&ctx.layout, key),
			async |tx, row| validate_invalidate_all(tx, &ctx.layout, key, row).await,
		)
		.await
	}

	/// Returns a fresh entry or runs `compute_fn` under the entry's lease.
	/// The result distinguishes the computation's output from publication.
	/// Invalidation can prevent publication even if the computation succeeds.
	/// During V1 coexistence the selected writer must match the installed
	/// version and envelope even on hits. If the installed writer changes
	/// during computation, publication fails with `ConfigMismatch`.
	/// While V1 writers participate, a miss that needs a digest for its V1
	/// lease key fails with `PreconditionFailed` before the computation starts.
	pub fn fetch_or_compute<E, S, I, ComputeFn>(
		&self,
		key_parts: I,
		compute_fn: ComputeFn,
	) -> impl Future<Output = Result<PgCoalescingCacheFetchResult<T, E>, ParanoidError>>
	where
		C: StdError + Send + Sync + 'static,
		S: AsRef<str>,
		I: IntoIterator<Item = S>,
		ComputeFn: AsyncFnOnce(ClaimContext<PgLeaseHolder>) -> Result<T, E>,
	{
		let validated_parts = validated_cache_key_parts(key_parts);
		self.fetch_or_compute_boxed(validated_parts, Box::new(compute_fn))
	}

	fn decode_hit<E>(
		&self,
		entry: &RawCachedEntry,
	) -> Result<PgCoalescingCacheFetchResult<T, E>, ParanoidError>
	where
		C: StdError + Send + Sync + 'static,
	{
		self.schema
			.decode(entry.schema_version, &entry.payload)
			.map(PgCoalescingCacheFetchResult::Cached)
			.map_err(|e| ParanoidError::codec(e, None, None, None))
	}

	async fn fetch_or_compute_boxed<E, ComputeFn>(
		&self,
		parts: Result<Vec<String>, InvalidInputError>,
		compute_fn: Box<ComputeFn>,
	) -> Result<PgCoalescingCacheFetchResult<T, E>, ParanoidError>
	where
		C: StdError + Send + Sync + 'static,
		ComputeFn: AsyncFnOnce(ClaimContext<PgLeaseHolder>) -> Result<T, E>,
	{
		super::supervisor::require_claim_runtime()?;
		let version = self.mode.writer_version;
		let validated_parts = parts?;
		let lease_key = cache_lease_key(&self.key, &validated_parts)?;

		let wait_deadline = sleep_for(self.mode.options.lease_wait_timeout);
		tokio::pin!(wait_deadline);
		let pool = &self.ctx.app_pool;
		let owner = if let Some(pool) = self.ctx.native_pool::<crate::db::Read>(&pool) {
			let mut shutdown = self.ctx.lifecycle.subscribe_shutdown();
			let read = async || {
				let _work = self
					.ctx
					.lifecycle
					.enter_work()
					.ok_or_else(ParanoidError::runtime_stopped)?;
				read_native_cache_entry(&self.ctx, pool, &self.key, &lease_key).await
			};
			let lookup = async {
				if let Some(entry) = read().await? {
					return Ok::<_, ParanoidError>(LocalLookup::Cached(entry));
				}
				loop {
					match self.mode.fills.lead_or_wait(&lease_key).await {
						local::Turn::Lead(owner) => return Ok(LocalLookup::Owner(owner)),
						local::Turn::Observe(observation) => {
							// Every member began before this snapshot. Share only
							// committed bytes, never the leader's decoded value.
							if let Some(entry) = observation
								.get_or_try_init(|| async {
									read().await.map(|entry| entry.map(Arc::new))
								})
								.await?
							{
								return Ok(LocalLookup::Shared(Arc::clone(entry)));
							}
						}
					}
				}
			};
			let outcome = tokio::select! {
				biased;
				_ = shutdown.wait_for(|stopped| *stopped) => return Err(ParanoidError::runtime_stopped()),
				() = &mut wait_deadline => return Err(cache_wait_timeout()),
				result = lookup => result?,
			};
			match outcome {
				LocalLookup::Cached(entry) => return self.decode_hit(&entry),
				LocalLookup::Shared(entry) => return self.decode_hit(&entry),
				LocalLookup::Owner(owner) => Some(owner),
			}
		} else {
			// The V1 writer and its envelope require admission even on a hit.
			None
		};

		let writer_is_json = self
			.schema
			.capabilities()
			.representation(version.version())
			.expect("a cache writer has a validated representation")
			.format
			== StateRepresentationFormat::Json;
		let reader_capabilities =
			V1CacheReaderCapabilities::from_schema(self.schema.capabilities());
		let supervisor = TaskSupervisor::new(
			CacheClaimBackend {
				ctx: Arc::clone(&self.ctx),
				cache_key: self.key.clone(),
				key_parts: validated_parts,
				lease_key: lease_key.clone(),
				reader_capabilities,
				writer_version: version.version(),
				writer_is_json,
				value_ttl: self.mode.options.value_ttl,
				lease_options: self.mode.options.compute_lease_options,
			},
			Arc::clone(&self.ctx.lifecycle),
		);

		let guard = match supervisor
			.acquire_until_stopped(
				self.mode.options.acquire_wait_options.wait_policy(),
				wait_deadline,
			)
			.await?
		{
			WaitingAcquireOutcome::Acquired(guard) => guard,
			WaitingAcquireOutcome::Rejected(raw_entry) => return self.decode_hit(&raw_entry),
			WaitingAcquireOutcome::Stopped => return Err(cache_wait_timeout()),
		};
		if let Some(owner) = &owner {
			owner.computing(guard.loss_signal());
		}

		let task_ctx = guard.context(|claim| claim.lease.to_holder()).await?;
		let compute = || Box::pin((*compute_fn)(task_ctx));

		let task_output = match self.mode.options.compute_timeout {
			PgCoalescingCacheComputeTimeout::NoLimit => compute().await,
			PgCoalescingCacheComputeTimeout::After(limit) => {
				let deadline = match crate::invalid_input::local_deadline("compute_timeout", limit)
				{
					Ok(deadline) => deadline,
					Err(error) => {
						let _ = guard.release().await;
						return Err(error.into());
					}
				};
				match tokio::time::timeout_at(deadline, compute()).await {
					Ok(output) => output,
					Err(_) => {
						let _ = guard.release().await;
						return Err(ParanoidError::timeout(
							"cache computation exceeded compute_timeout",
						));
					}
				}
			}
		};

		let value = match task_output {
			Ok(value) => value,
			Err(app_err) => {
				let settlement = guard.release().await;
				return Ok(PgCoalescingCacheFetchResult::Computed(
					PgCoalescingCacheComputeResult {
						task: Err(app_err),
						publication: PgCoalescingCachePublication::TaskFailed,
						release: settlement.release,
					},
				));
			}
		};

		let payload = match self.schema.encode(version.version(), &value) {
			Ok(bytes) => bytes,
			Err(codec_err) => {
				let settlement = guard.release().await;
				return Ok(PgCoalescingCacheFetchResult::Computed(
					PgCoalescingCacheComputeResult {
						task: Ok(value),
						publication: PgCoalescingCachePublication::Failed(ParanoidError::codec(
							codec_err, None, None, None,
						)),
						release: settlement.release,
					},
				));
			}
		};

		let (publication, release) = match guard
			.finalize_and_release(
				CachePublishPayload {
					schema_version: version.stored(),
					payload,
				},
				true,
			)
			.await
		{
			ClaimFinalizeSettlement::Finalized {
				output: published, ..
			} => (
				match published {
					CacheWrite::Stored => PgCoalescingCachePublication::Stored,
					CacheWrite::Invalidated => PgCoalescingCachePublication::Invalidated,
				},
				ClaimRelease::Released,
			),
			ClaimFinalizeSettlement::ClaimLost { release } => {
				(PgCoalescingCachePublication::LeadershipLost, release)
			}
			ClaimFinalizeSettlement::FinalizeFailed { error, release, .. } => {
				(PgCoalescingCachePublication::Failed(error), release)
			}
		};

		Ok(PgCoalescingCacheFetchResult::Computed(
			PgCoalescingCacheComputeResult {
				task: Ok(value),
				publication,
				release,
			},
		))
	}
}

enum LocalLookup<'a> {
	Cached(RawCachedEntry),
	Shared(Arc<RawCachedEntry>),
	Owner(local::FillOwner<'a>),
}

fn cache_wait_timeout() -> ParanoidError {
	ParanoidError::timeout("timed out waiting for another holder's cache computation")
}

/// The result of a fetch that can compute on a miss.
#[derive(Debug)]
pub enum PgCoalescingCacheFetchResult<T, E> {
	/// The entry held a fresh stored value.
	Cached(T),
	/// This fetch computed the value.
	Computed(PgCoalescingCacheComputeResult<T, E>),
}

/// What a fetch reports about a computation that it ran.
#[derive(Debug)]
#[non_exhaustive]
pub struct PgCoalescingCacheComputeResult<T, E> {
	/// The computation's own output.
	pub task: Result<T, E>,
	/// Whether the fetch stored the computed value.
	pub publication: PgCoalescingCachePublication,
	/// Whether the fetch confirmed that the entry's lease was released.
	pub release: ClaimRelease,
}

/// Whether a fetch stored its computed value.
#[derive(Debug)]
pub enum PgCoalescingCachePublication {
	/// The fetch stored the value atomically with lease release. Concurrent
	/// invalidation can make that value stale before the caller receives it.
	Stored,
	/// Paranoid observed invalidation before publication and discarded the
	/// cache write. The caller still receives the computation's result.
	Invalidated,
	/// The computation returned `Err`, so the fetch stored nothing.
	TaskFailed,
	/// The fetch no longer held the entry's lease, so it stored nothing.
	LeadershipLost,
	/// Encoding or storing the value failed. When `commit_outcome_is_unknown` is true, the value
	/// may have been stored.
	Failed(ParanoidError),
}

struct RawCachedEntry {
	schema_version: u32,
	payload: Vec<u8>,
}

pub(crate) enum CacheWrite {
	Stored,
	Invalidated,
}

struct CachePublishPayload {
	schema_version: i32,
	payload: Vec<u8>,
}

struct CacheLeaseClaim {
	lease: PgLeaseClaim,
	epoch_at_acquire: i64,
}

impl OwnedClaim for CacheLeaseClaim {
	fn usable_until(&self) -> Option<Instant> {
		Some(self.lease.usable_until())
	}
}

struct CacheClaimBackend {
	ctx: Arc<RuntimeContext>,
	cache_key: CoalescingCacheKey,
	key_parts: Vec<String>,
	lease_key: LeaseKey,
	reader_capabilities: V1CacheReaderCapabilities,
	writer_version: u32,
	writer_is_json: bool,
	value_ttl: Ttl,
	lease_options: PgLeaseRunOptions,
}

impl CacheClaimBackend {
	async fn migrate_fill(&self, tx: &mut Tx<'_, Write>) -> Result<(), ParanoidError> {
		if tx.storage_mode() == RuntimeMode::V2Migrating {
			crate::upgrade::from_v1::fleet::lazy_migrate_cache_epoch(
				tx,
				&self.ctx,
				self.cache_key.as_str(),
			)
			.await?;
			lazy_migrate_cache_entry(tx, &self.ctx, self.cache_key.as_str(), &self.key_parts)
				.await?;
			crate::upgrade::from_v1::fleet::lazy_migrate_lease(
				tx,
				&self.ctx,
				crate::upgrade::from_v1::fleet::LeaseIdentity {
					domain: c::LEASE_DOMAIN_LEASE,
					key: self.lease_key.as_str(),
				},
			)
			.await?;
		}
		Ok(())
	}
}

impl ClaimBackend for CacheClaimBackend {
	type Claim = CacheLeaseClaim;
	type BusyDetail = ();
	type RejectReason = RawCachedEntry;
	type FinalizeInput = CachePublishPayload;
	type FinalizeOutput = CacheWrite;

	fn renewal_policy(&self, _claim: &Self::Claim) -> ClaimRenewalPolicy {
		self.lease_options.renewal_policy()
	}

	async fn try_acquire(
		&self,
		registration: ClaimRegistration<Self>,
	) -> BackendAcquireResult<Self> {
		let holder_id =
			crate::fleet::HolderPrefix::generate_holder_id_for_prefix(&self.ctx.holder_prefix)?;
		let lease_token = Token::generate()?;
		let duration = self.lease_options.claim_duration();
		let usable_until = duration.deadline()?;
		let ctx = &self.ctx;
		let cache_key = &self.cache_key;
		let key_parts = &self.key_parts;
		let lease_key = &self.lease_key;

		ctx.write_single_then(
			&ctx.app_pool,
			c::CACHE_FETCH_LABEL,
			async |tx| {
				if cache_key.scoped_name().is_some() {
					tx.storage_mode().require_v2_storage()?;
					return Ok(None);
				}
				if let Some(v1_outcome) = try_acquire_cache_in_v1(
					tx,
					ctx,
					cache_key.as_str(),
					key_parts,
					lease_key.as_str(),
					holder_id.as_str(),
					lease_token.as_bytes(),
					duration.positive_micros(),
					&self.reader_capabilities,
					self.writer_version,
					self.writer_is_json,
				)
				.await?
				{
					return Ok(Some(match v1_outcome {
						V1CacheAcquireOutcome::Fresh(entry) => {
							CacheAcquireSqlOutcome::Fresh(RawCachedEntry {
								schema_version: entry.schema_version,
								payload: entry.payload,
							})
						}
						V1CacheAcquireOutcome::Acquired {
							fencing_token,
							expires_at,
							epoch_at_acquire,
						} => CacheAcquireSqlOutcome::Acquired {
							fencing_token: FencingToken::from_i64(fencing_token)?,
							expires_at,
							epoch_at_acquire,
						},
						V1CacheAcquireOutcome::Busy => CacheAcquireSqlOutcome::Busy,
					}));
				}
				self.migrate_fill(tx).await?;
				Ok(None)
			},
			|| cache_grant_query(self, &holder_id, lease_token.as_bytes()),
			async |tx, row| validate_cache_grant(tx, &ctx.layout, cache_key, lease_key, row).await,
			|tx, outcome| {
				registration.register(
					tx,
					match outcome {
						CacheAcquireSqlOutcome::Fresh(entry) => AcquireAttempt::Rejected(entry),
						CacheAcquireSqlOutcome::Acquired {
							fencing_token,
							expires_at,
							epoch_at_acquire,
						} => AcquireAttempt::Acquired(CacheLeaseClaim {
							lease: PgLeaseClaim::from_parts(
								self.lease_key.clone(),
								holder_id.clone(),
								fencing_token,
								lease_token.clone(),
								expires_at,
								usable_until,
							),
							epoch_at_acquire,
						}),
						CacheAcquireSqlOutcome::Busy => AcquireAttempt::Busy {
							retry_after_hint: None,
							detail: (),
						},
					},
				)
			},
		)
		.await
	}

	async fn try_renew(
		&self,
		claim: &mut Self::Claim,
	) -> Result<Option<Self::Claim>, ParanoidError> {
		let renewed = PgLease::new(Arc::clone(&self.ctx), self.lease_key.clone())
			.renew_managed(&mut claim.lease, self.lease_options.claim_duration())
			.await?;
		Ok(renewed.map(|lease| CacheLeaseClaim {
			lease,
			epoch_at_acquire: claim.epoch_at_acquire,
		}))
	}

	async fn release(&self, claim: &Self::Claim) -> Result<bool, ParanoidError> {
		PgLease::new(Arc::clone(&self.ctx), self.lease_key.clone())
			.release(&self.ctx.background_pool, &claim.lease)
			.await
	}

	async fn finalize_and_release(
		&self,
		claim: &Self::Claim,
		input: Self::FinalizeInput,
	) -> Result<Option<Self::FinalizeOutput>, ParanoidError> {
		let ctx = &self.ctx;
		let cache_key = &self.cache_key;
		let key_parts = &self.key_parts;
		let lease_key = &self.lease_key;
		let schema_identifier = self.reader_capabilities.identifier;
		let writer_is_json = self.writer_is_json;
		let ttl_micros = self.value_ttl.positive_micros();
		ctx.write_single(
			&ctx.background_pool,
			c::CACHE_PUBLISH_LABEL,
			async |tx| {
				if cache_key.scoped_name().is_some() {
					tx.storage_mode().require_v2_storage()?;
					return Ok(None);
				}
				if tx.storage_mode() == RuntimeMode::V1Coexisting {
					return Ok(Some(
						publish_cache_and_release_in_v1(
							tx,
							ctx,
							cache_key.as_str(),
							key_parts,
							lease_key.as_str(),
							claim.lease.token_bytes(),
							claim.epoch_at_acquire,
							schema_identifier,
							input.schema_version,
							writer_is_json,
							&input.payload,
							ttl_micros,
						)
						.await?,
					));
				}
				self.migrate_fill(tx).await?;
				Ok(None)
			},
			|| publish_query(self, claim, &input),
			async |tx, row| validate_publication(tx, &ctx.layout, cache_key, lease_key, row).await,
		)
		.await
	}
}

enum CacheAcquireSqlOutcome {
	Fresh(RawCachedEntry),
	Acquired {
		fencing_token: FencingToken,
		expires_at: i64,
		epoch_at_acquire: i64,
	},
	Busy,
}

async fn fetch_fresh_entry_v2_with_epoch(
	tx: &mut Tx<'_, Read>,
	layout: &PgLayout,
	cache_key: &CoalescingCacheKey,
	lease_key: &LeaseKey,
) -> Result<(Option<(i64, RawCachedEntry)>, i64), ParanoidError> {
	let query = cache_read_query(layout, cache_key, lease_key);
	decode_cached_entry(tx.fetch_one_as(c::CACHE_FETCH_LABEL, query).await?)
}

fn cache_read_query(
	layout: &PgLayout,
	cache_key: &CoalescingCacheKey,
	lease_key: &LeaseKey,
) -> crate::db::PortableQuery {
	let epoch_domain = c::COUNTER_DOMAIN_CACHE_EPOCH;
	let kv_domain = KvDomain::CacheEntry.as_i16();
	let sql = audited_sql!(
		"WITH db_clock AS MATERIALIZED (SELECT {clock} AS now_micros) \
		 SELECT \
			ep.format_version, \
			ep.value, \
			en.format_version, \
			en.epoch, \
			en.schema_version, \
			en.body, \
			en.expires_at, \
			db_clock.now_micros \
		 FROM db_clock \
		 LEFT JOIN {counters_t} AS ep \
			ON ep.domain OPERATOR(pg_catalog.=) {epoch_domain} \
		   AND ep.key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 LEFT JOIN {kv_t} AS en \
			ON en.domain OPERATOR(pg_catalog.=) {kv_domain} \
		   AND en.namespace OPERATOR(pg_catalog.=) $2 \
		   AND en.key OPERATOR(pg_catalog.=) $3",
		counters_t = &layout.counters,
		epoch_domain = &epoch_domain,
		kv_t = &layout.kv,
		kv_domain = &kv_domain,
		clock = &PgStatementMicrosSql,
	);
	owned_portable_query(sql)
		.bind_validated(cache_key.as_str())
		.bind_validated(cache_key.as_str().as_bytes())
		.bind_validated(cache_record_key(lease_key))
}

async fn read_native_cache_entry(
	ctx: &RuntimeContext,
	pool: &crate::db::pool::PoolInner,
	cache_key: &CoalescingCacheKey,
	lease_key: &LeaseKey,
) -> Result<Option<RawCachedEntry>, ParanoidError> {
	let query = cache_read_query(&ctx.layout, cache_key, lease_key);
	let template = query.statement_template().to_owned();
	let row = ctx
		.mode
		.read_native_point(&ctx.layout, pool, c::CACHE_FETCH_LABEL, None, query)
		.await?;
	let (entry, epoch) = decode_cached_entry(
		crate::db::FromRow::from_row(&row)
			.map_err(|error| decode_error(c::CACHE_FETCH_LABEL, &template, error))?,
	)?;
	Ok(entry.and_then(|(stored_epoch, value)| (stored_epoch >= epoch).then_some(value)))
}

type CacheReadRow = (
	Option<i16>,
	Option<i64>,
	Option<i16>,
	Option<i64>,
	Option<i32>,
	Option<Bytea>,
	Option<i64>,
	i64,
);

fn decode_cached_entry(
	(
		epoch_format,
		current_epoch,
		entry_format,
		entry_epoch,
		schema_version,
		body,
		expires_at,
		now_micros,
	): CacheReadRow,
) -> Result<(Option<(i64, RawCachedEntry)>, i64), ParanoidError> {
	if let Some(found) = epoch_format {
		check_row_format_version(found)?;
	}
	let current_epoch = current_epoch.unwrap_or(0);
	let Some(found) = entry_format else {
		return Ok((None, current_epoch));
	};
	check_row_format_version(found)?;
	let entry_epoch = entry_epoch
		.ok_or_else(|| ParanoidError::invalid_state("stored cache entry is missing epoch"))?;
	let schema_version_i32 = schema_version.ok_or_else(|| {
		ParanoidError::invalid_state("stored cache entry is missing schema_version")
	})?;
	let Bytea(payload) = body
		.ok_or_else(|| ParanoidError::invalid_state("stored cache entry is missing its payload"))?;
	if expires_at.is_some_and(|expires_at_value| expires_at_value <= now_micros) {
		return Ok((None, current_epoch));
	}
	let schema_version = u32::try_from(schema_version_i32)
		.ok()
		.filter(|value| *value > 0)
		.ok_or_else(|| {
			ParanoidError::invalid_state(format!(
				"stored cache schema_version {schema_version_i32} is not positive"
			))
		})?;
	Ok((
		Some((
			entry_epoch,
			RawCachedEntry {
				schema_version,
				payload,
			},
		)),
		current_epoch,
	))
}

fn cache_grant_query(
	backend: &CacheClaimBackend,
	holder_id: &HolderId,
	lease_token: &[u8; 32],
) -> crate::db::PortableQuery {
	let layout = &backend.ctx.layout;
	let cache_key = &backend.cache_key;
	let lease_key = &backend.lease_key;
	let duration_micros = backend.lease_options.claim_duration().positive_micros();

	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let epoch_domain = c::COUNTER_DOMAIN_CACHE_EPOCH;
	let kv_domain = KvDomain::CacheEntry.as_i16();
	let lease_domain = c::LEASE_DOMAIN_LEASE;
	let token_hash = hash_lease_token(lease_token);
	let sql = audited_sql!(
		"db_clock AS MATERIALIZED (SELECT {clock} AS now_micros), \
		 ep AS MATERIALIZED ( \
			SELECT format_version, value \
			FROM {counters_t} \
			WHERE domain OPERATOR(pg_catalog.=) {epoch_domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ), \
		 en AS MATERIALIZED ( \
			SELECT format_version, epoch, schema_version, body, expires_at \
			FROM {kv_t} \
			WHERE domain OPERATOR(pg_catalog.=) {kv_domain} \
			  AND namespace OPERATOR(pg_catalog.=) $2 \
			  AND key OPERATOR(pg_catalog.=) $3 \
		 ), \
		 existing_lease AS MATERIALIZED ( \
			SELECT format_version, last_fencing_token, expires_at \
			FROM {leases_t} \
			WHERE domain OPERATOR(pg_catalog.=) {lease_domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $4::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ), \
		 fresh_check AS MATERIALIZED ( \
			SELECT \
				COALESCE((SELECT value FROM ep), 0::pg_catalog.int8) AS current_epoch, \
				( \
					EXISTS (SELECT 1 FROM en) \
					AND (SELECT epoch FROM en) OPERATOR(pg_catalog.>=) COALESCE((SELECT value FROM ep), 0::pg_catalog.int8) \
					AND ((SELECT expires_at FROM en) IS NULL OR (SELECT expires_at FROM en) OPERATOR(pg_catalog.>) (SELECT now_micros FROM db_clock)) \
				) AS is_fresh, \
				( \
					EXISTS (SELECT 1 FROM ep WHERE format_version OPERATOR(pg_catalog.<) 1 OR format_version OPERATOR(pg_catalog.>) {max_format_version}) \
					OR EXISTS (SELECT 1 FROM en WHERE format_version OPERATOR(pg_catalog.<) 1 OR format_version OPERATOR(pg_catalog.>) {max_format_version}) \
					OR EXISTS (SELECT 1 FROM existing_lease WHERE format_version OPERATOR(pg_catalog.<) 1 OR format_version OPERATOR(pg_catalog.>) {max_format_version}) \
				) AS has_bad_format_version \
		 ), \
		 grantable AS MATERIALIZED ( \
			SELECT $4::pg_catalog.text AS requested_key, fresh_check.current_epoch FROM eligible, db_clock, fresh_check \
			WHERE NOT fresh_check.is_fresh \
			  AND NOT fresh_check.has_bad_format_version \
			  AND NOT EXISTS ( \
				SELECT 1 FROM existing_lease \
				WHERE expires_at IS NOT NULL AND expires_at OPERATOR(pg_catalog.>) db_clock.now_micros \
			  ) \
		 ), \
		 acquired AS MATERIALIZED ( \
			SELECT granted.grant_token AS last_fencing_token, granted.grant_expires_at AS expires_at \
			FROM grantable e CROSS JOIN LATERAL {schema} . {grant_lease}( \
				{lease_domain}, e.requested_key, $5::pg_catalog.text, $6::pg_catalog.bytea, $7::pg_catalog.int8, \
				$2::pg_catalog.bytea, $3::pg_catalog.bytea, e.current_epoch, \
				{write_format}, {max_format_version} \
			) granted \
		 ) \
		 SELECT \
			(SELECT format_version FROM ep), \
			(SELECT format_version FROM en), \
			(SELECT format_version FROM existing_lease), \
			fresh_check.current_epoch, \
			fresh_check.is_fresh, \
			en.schema_version, \
			en.body, \
			acquired.last_fencing_token, \
			acquired.expires_at, \
			EXISTS ( \
				SELECT 1 FROM existing_lease \
				WHERE expires_at IS NOT NULL AND expires_at OPERATOR(pg_catalog.>) (SELECT now_micros FROM db_clock) \
			), admission.* \
		 FROM admission CROSS JOIN fresh_check \
		 LEFT JOIN en ON TRUE \
		 LEFT JOIN acquired ON TRUE",
		counters_t = &layout.counters,
		epoch_domain = &epoch_domain,
		kv_t = &layout.kv,
		kv_domain = &kv_domain,
		leases_t = &layout.leases,
		lease_domain = &lease_domain,
		clock = &PgStatementMicrosSql,
		schema = layout.schema(),
		grant_lease = &layout.grant_lease,
		write_format = &write_format_version(),
		max_format_version = &max_format_version,
	);
	owned_portable_query(&sql)
		.bind_validated(cache_key.as_str())
		.bind_validated(cache_key.as_str().as_bytes())
		.bind_validated(cache_record_key(lease_key))
		.bind_validated(lease_key.as_str())
		.bind_validated(holder_id.as_str())
		.bind_validated(token_hash.as_slice())
		.bind_validated(duration_micros)
}

type CacheGrantRow = (
	Option<i16>,
	Option<i16>,
	Option<i16>,
	i64,
	bool,
	Option<i32>,
	Option<Bytea>,
	Option<i64>,
	Option<i64>,
	bool,
);

struct CacheGrantRecheck {
	cached: CacheReadRow,
	lease_format: Option<i16>,
}

impl crate::db::FromRow for CacheGrantRecheck {
	fn from_row(row: &crate::db::PgRow) -> Result<Self, crate::db::DriverError> {
		Ok(Self {
			cached: crate::db::FromRow::from_row(row)?,
			lease_format: row.try_get(8)?,
		})
	}
}

async fn validate_cache_grant(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	cache_key: &CoalescingCacheKey,
	lease_key: &LeaseKey,
	(
		epoch_format,
		entry_format,
		lease_format,
		current_epoch,
		is_fresh,
		version,
		body,
		fencing,
		expires,
		held,
	): CacheGrantRow,
) -> Result<CacheAcquireSqlOutcome, ParanoidError> {
	for found in [epoch_format, entry_format, lease_format]
		.into_iter()
		.flatten()
	{
		check_row_format_version(found)?;
	}
	if is_fresh {
		let schema_version = version
			.filter(|version| *version > 0)
			.ok_or_else(|| {
				ParanoidError::invalid_state(
					"stored cache entry requires a positive schema version",
				)
			})?
			.cast_unsigned();
		let Bytea(payload) = body.ok_or_else(|| {
			ParanoidError::invalid_state("stored cache entry is missing its payload")
		})?;
		return Ok(CacheAcquireSqlOutcome::Fresh(RawCachedEntry {
			schema_version,
			payload,
		}));
	}
	match (fencing, expires) {
		(Some(token), Some(expires_at)) => Ok(CacheAcquireSqlOutcome::Acquired {
			fencing_token: FencingToken::from_native(token)?,
			expires_at,
			epoch_at_acquire: current_epoch,
		}),
		(None, None) => {
			if !held {
				// A winner may have published while the grant waited on its lock.
				// Recheck the lease and value in one new statement snapshot.
				let lease =
					super::lease::lease_format_query(layout, c::LEASE_DOMAIN_LEASE, lease_key);
				let recheck = cache_read_query(layout, cache_key, lease_key)
					.compose(lease, |cached, lease| {
						format!("SELECT cached.*, ({lease}) FROM ({cached}) cached")
					});
				let CacheGrantRecheck {
					cached,
					lease_format,
				} = tx.fetch_point_as(c::CACHE_FETCH_LABEL, recheck).await?;
				if let Some(found) = lease_format {
					check_row_format_version(found)?;
				}
				let (cached, epoch) = decode_cached_entry(cached)?;
				if let Some((stored, entry)) = cached
					&& stored >= epoch
				{
					return Ok(CacheAcquireSqlOutcome::Fresh(entry));
				}
			}
			Ok(CacheAcquireSqlOutcome::Busy)
		}
		_ => Err(super::lease::incomplete_grant()),
	}
}

fn publish_query(
	backend: &CacheClaimBackend,
	claim: &CacheLeaseClaim,
	input: &CachePublishPayload,
) -> crate::db::PortableQuery {
	let layout = &backend.ctx.layout;
	let cache_key = &backend.cache_key;
	let lease_key = &backend.lease_key;
	let ttl_micros = backend.value_ttl.positive_micros();
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let kv_domain = KvDomain::CacheEntry.as_i16();
	let lease_domain = c::LEASE_DOMAIN_LEASE;
	let token_hash = hash_lease_token(claim.lease.token_bytes());
	let sql = audited_sql!(
		"epoch AS MATERIALIZED ( \
			SELECT format_version, value FROM {counters_t} \
			WHERE domain OPERATOR(pg_catalog.=) {epoch_domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $9::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ), existing_lease AS MATERIALIZED ( \
			SELECT format_version FROM {leases_t} \
			WHERE domain OPERATOR(pg_catalog.=) {lease_domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text COLLATE pg_catalog.\"C\" \
			AND EXISTS (SELECT 1 FROM eligible) FOR UPDATE \
		 ), \
		 existing_entry AS MATERIALIZED ( \
			SELECT format_version FROM {kv_t} \
			WHERE domain OPERATOR(pg_catalog.=) {kv_domain} \
			  AND namespace OPERATOR(pg_catalog.=) $1 \
			  AND key OPERATOR(pg_catalog.=) $2 \
			AND EXISTS (SELECT 1 FROM existing_lease) FOR UPDATE \
		 ), \
		 db_clock AS MATERIALIZED (SELECT {clock} AS now_micros FROM existing_lease LEFT JOIN existing_entry ON TRUE), \
		 released_lease AS ( \
			DELETE FROM {leases_t} \
			WHERE domain OPERATOR(pg_catalog.=) {lease_domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text COLLATE pg_catalog.\"C\" \
			  AND format_version OPERATOR(pg_catalog.>=) 1 \
			  AND format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND token_hash OPERATOR(pg_catalog.=) $4 \
			  AND expires_at OPERATOR(pg_catalog.>) (SELECT now_micros FROM db_clock) \
			  AND NOT EXISTS ( \
				SELECT 1 FROM existing_entry \
				WHERE format_version OPERATOR(pg_catalog.<) 1 \
				   OR format_version OPERATOR(pg_catalog.>) {max_format_version} \
			  ) \
			  AND NOT EXISTS ( \
				SELECT 1 FROM epoch WHERE format_version OPERATOR(pg_catalog.<) 1 \
				   OR format_version OPERATOR(pg_catalog.>) {max_format_version} \
			  ) \
			RETURNING cache_invalidated \
		 ), \
		 publishable AS MATERIALIZED ( \
			SELECT 1 FROM released_lease WHERE NOT cache_invalidated \
			  AND NOT EXISTS (SELECT 1 FROM epoch WHERE value OPERATOR(pg_catalog.>) $5) \
		 ), \
		 published AS ( \
			INSERT INTO {kv_t} AS tbl ( \
				domain, namespace, key, format_version, schema_version, epoch, body, expires_at, updated_at \
			) \
			SELECT \
				{kv_domain}, \
				$1, \
				$2, \
				{format_version}, \
				$6, \
				$5, \
				$7, \
				CASE WHEN $8::pg_catalog.int8 IS NULL THEN NULL::pg_catalog.int8 \
				     ELSE db_clock.now_micros OPERATOR(pg_catalog.+) $8::pg_catalog.int8 END, \
				db_clock.now_micros \
			FROM db_clock \
			WHERE EXISTS (SELECT 1 FROM publishable) \
			ON CONFLICT (domain, namespace, key) DO UPDATE SET \
				format_version = EXCLUDED.format_version, \
				schema_version = EXCLUDED.schema_version, \
				epoch = EXCLUDED.epoch, \
				body = EXCLUDED.body, \
				expires_at = EXCLUDED.expires_at, \
				updated_at = EXCLUDED.updated_at \
			WHERE tbl.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND tbl.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND (tbl.epoch IS NULL OR tbl.epoch OPERATOR(pg_catalog.<=) EXCLUDED.epoch) \
			RETURNING 1 \
		 ) \
		 SELECT \
			(SELECT format_version FROM existing_entry), \
			(SELECT format_version FROM existing_lease), \
			EXISTS (SELECT 1 FROM released_lease) AS released, \
			EXISTS (SELECT 1 FROM published) AS published, \
			(SELECT format_version FROM epoch), \
			EXISTS (SELECT 1 FROM publishable), admission.* FROM admission",
		counters_t = &layout.counters,
		epoch_domain = &c::COUNTER_DOMAIN_CACHE_EPOCH,
		kv_t = &layout.kv,
		kv_domain = &kv_domain,
		leases_t = &layout.leases,
		lease_domain = &lease_domain,
		clock = &PgClockMicrosSql,
		format_version = &format_version,
		max_format_version = &max_format_version,
	);
	owned_portable_query(&sql)
		.bind_validated(cache_key.as_str().as_bytes())
		.bind_validated(cache_record_key(lease_key))
		.bind_validated(lease_key.as_str())
		.bind_validated(token_hash.as_slice())
		.bind_validated(claim.epoch_at_acquire)
		.bind_validated(input.schema_version)
		.bind_validated(input.payload.as_slice())
		.bind_validated(ttl_micros)
		.bind_validated(cache_key.as_str())
}

type PublicationRow = (Option<i16>, Option<i16>, bool, bool, Option<i16>, bool);

async fn validate_publication(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	cache_key: &CoalescingCacheKey,
	lease_key: &LeaseKey,
	(entry_format, lease_format, released, published, epoch_format, eligible): PublicationRow,
) -> Result<Option<CacheWrite>, ParanoidError> {
	for found in [entry_format, lease_format, epoch_format]
		.into_iter()
		.flatten()
	{
		check_row_format_version(found)?;
	}
	if !released {
		return Ok(None);
	}
	let kv_domain = KvDomain::CacheEntry.as_i16();
	if eligible && !published {
		let verify_sql = audited_sql!(
			"SELECT format_version FROM {table} \
			 WHERE domain OPERATOR(pg_catalog.=) {kv_domain} \
			   AND namespace OPERATOR(pg_catalog.=) $1 \
			   AND key OPERATOR(pg_catalog.=) $2",
			table = &layout.kv,
			kv_domain = &kv_domain,
		);
		if let Some(check_row) = tx
			.fetch_optional(
				c::CACHE_PUBLISH_LABEL,
				owned_portable_query(&verify_sql)
					.bind_validated(cache_key.as_str().as_bytes())
					.bind_validated(cache_record_key(lease_key)),
			)
			.await
			.map_err(ParanoidError::from_database_error)?
		{
			let found: i16 = check_row
				.try_get(0)
				.map_err(|e| decode_error(c::CACHE_PUBLISH_LABEL, verify_sql.as_str(), e))?;
			check_row_format_version(found)?;
		}
	}
	Ok(Some(if published {
		CacheWrite::Stored
	} else {
		CacheWrite::Invalidated
	}))
}

async fn invalidate_entry_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	cache_key: &CoalescingCacheKey,
	lease_key: &LeaseKey,
) -> Result<(), ParanoidError> {
	let domain = c::LEASE_DOMAIN_LEASE;
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	// A competing first fill can be invisible to SELECT FOR UPDATE. The
	// unique key serializes insertions, and DO UPDATE locks an existing row
	// even when its predicate is false. Keep that lock until commit.
	let reserve = audited_sql!(
		"INSERT INTO {leases} (domain, key, format_version, updated_at) \
		 VALUES ({domain}, $1::pg_catalog.text, {format_version}, {clock}) \
		 ON CONFLICT (domain, key) DO UPDATE SET updated_at = EXCLUDED.updated_at WHERE FALSE",
		leases = &layout.leases,
		domain = &domain,
		format_version = &format_version,
		clock = &PgStatementMicrosSql,
	);
	tx.exec(
		c::CACHE_INVALIDATE_LABEL,
		owned_portable_query(&reserve).bind_validated(lease_key.as_str()),
	)
	.await?;

	// A publisher might have committed while we waited. READ COMMITTED gives
	// this second statement a fresh snapshot. Only the holder can renew or
	// release its lease. Invalidation disallows publication for this fill.
	let sql = audited_sql!(
		"WITH lease AS MATERIALIZED ( \
			SELECT format_version FROM {leases} WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ), entry AS MATERIALIZED ( \
			SELECT format_version FROM {kv} WHERE domain OPERATOR(pg_catalog.=) {kv_domain} \
			  AND namespace OPERATOR(pg_catalog.=) $2 AND key OPERATOR(pg_catalog.=) $3 \
		 ), unsupported AS MATERIALIZED ( \
			SELECT format_version FROM (SELECT * FROM lease UNION ALL SELECT * FROM entry) AS versions \
			WHERE format_version OPERATOR(pg_catalog.<) 1 OR format_version OPERATOR(pg_catalog.>) {max_format_version} \
		 ), marked AS ( \
			UPDATE {leases} SET cache_invalidated = TRUE, updated_at = {clock} \
			WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			  AND token_hash IS NOT NULL AND NOT cache_invalidated AND NOT EXISTS (SELECT 1 FROM unsupported) \
		 ), removed AS ( \
			DELETE FROM {kv} WHERE domain OPERATOR(pg_catalog.=) {kv_domain} \
			  AND namespace OPERATOR(pg_catalog.=) $2 AND key OPERATOR(pg_catalog.=) $3 \
			  AND NOT EXISTS (SELECT 1 FROM unsupported) \
		 ), cleaned AS ( \
			DELETE FROM {leases} WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			  AND last_fencing_token IS NULL AND format_version OPERATOR(pg_catalog.=) {format_version} \
		 ) SELECT (SELECT format_version FROM unsupported LIMIT 1)",
		leases = &layout.leases,
		kv = &layout.kv,
		domain = &domain,
		kv_domain = &c::KV_DOMAIN_CACHE_ENTRY,
		max_format_version = &max_format_version,
		format_version = &format_version,
		clock = &PgStatementMicrosSql,
	);
	let unsupported: Option<i16> = tx
		.fetch_one_scalar(
			c::CACHE_INVALIDATE_LABEL,
			owned_portable_query(&sql)
				.bind_validated(lease_key.as_str())
				.bind_validated(cache_key.as_str().as_bytes())
				.bind_validated(cache_record_key(lease_key)),
		)
		.await?;
	if let Some(found) = unsupported {
		check_row_format_version(found)?;
	}
	Ok(())
}

fn eviction_query(
	layout: &PgLayout,
	cache_key: &CoalescingCacheKey,
	lease_key: &LeaseKey,
) -> crate::db::PortableQuery {
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let kv_domain = KvDomain::CacheEntry.as_i16();
	let sql = audited_sql!(
		"existing AS MATERIALIZED ( \
			SELECT format_version FROM {table} \
			WHERE domain OPERATOR(pg_catalog.=) {kv_domain} \
			  AND namespace OPERATOR(pg_catalog.=) $1 \
			  AND key OPERATOR(pg_catalog.=) $2 \
		 ), \
		 deleted AS ( \
			DELETE FROM {table} \
			WHERE EXISTS (SELECT 1 FROM eligible) AND domain OPERATOR(pg_catalog.=) {kv_domain} \
			  AND namespace OPERATOR(pg_catalog.=) $1 \
			  AND key OPERATOR(pg_catalog.=) $2 \
			  AND format_version OPERATOR(pg_catalog.>=) 1 \
			  AND format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			RETURNING 1 \
		 ) \
		 SELECT (SELECT format_version FROM existing), EXISTS (SELECT 1 FROM deleted), admission.* FROM admission",
		table = &layout.kv,
		kv_domain = &kv_domain,
		max_format_version = &max_format_version,
	);
	owned_portable_query(&sql)
		.bind_validated(cache_key.as_str().as_bytes())
		.bind_validated(cache_record_key(lease_key))
}

fn invalidate_all_query(layout: &PgLayout, key: &CoalescingCacheKey) -> crate::db::PortableQuery {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let epoch_domain = c::COUNTER_DOMAIN_CACHE_EPOCH;
	let max_i64 = i64::MAX;
	let sql = audited_sql!(
		"db_clock AS MATERIALIZED (SELECT {clock} AS now_micros FROM eligible), \
		 existing AS MATERIALIZED ( \
			SELECT format_version, value FROM {table} \
			WHERE domain OPERATOR(pg_catalog.=) {epoch_domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ), \
		 upserted AS ( \
			INSERT INTO {table} AS tbl (domain, key, format_version, value, updated_at) \
			SELECT {epoch_domain}, $1::pg_catalog.text COLLATE pg_catalog.\"C\", {format_version}, 1::pg_catalog.int8, db_clock.now_micros \
			FROM db_clock \
			WHERE NOT EXISTS ( \
				SELECT 1 FROM existing \
				WHERE format_version OPERATOR(pg_catalog.<) 1 \
				   OR format_version OPERATOR(pg_catalog.>) {max_format_version} \
			) \
			ON CONFLICT (domain, key) DO UPDATE SET \
				format_version = EXCLUDED.format_version, \
				value = tbl.value OPERATOR(pg_catalog.+) 1::pg_catalog.int8, \
				updated_at = EXCLUDED.updated_at \
			WHERE tbl.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND tbl.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND tbl.value OPERATOR(pg_catalog.<) {max_i64} \
			RETURNING value \
		 ) \
		 SELECT \
			(SELECT format_version FROM existing), \
			EXISTS (SELECT 1 FROM upserted), admission.* FROM admission",
		table = &layout.counters,
		epoch_domain = &epoch_domain,
		clock = &PgStatementMicrosSql,
		format_version = &format_version,
		max_format_version = &max_format_version,
		max_i64 = &max_i64,
	);
	owned_portable_query(&sql).bind_validated(key.as_str())
}

async fn validate_invalidate_all(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &CoalescingCacheKey,
	(existing, wrote): (Option<i16>, bool),
) -> Result<(), ParanoidError> {
	let epoch_domain = c::COUNTER_DOMAIN_CACHE_EPOCH;
	if let Some(found) = existing {
		check_row_format_version(found)?;
	}
	if wrote {
		return Ok(());
	}
	let verify_sql = audited_sql!(
		"SELECT format_version FROM {table} \
		 WHERE domain OPERATOR(pg_catalog.=) {epoch_domain} \
		   AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\"",
		table = &layout.counters,
		epoch_domain = &epoch_domain,
	);
	if let Some(verify_row) = tx
		.fetch_optional(
			c::CACHE_INVALIDATE_ALL_LABEL,
			owned_portable_query(&verify_sql).bind_validated(key.as_str()),
		)
		.await
		.map_err(ParanoidError::from_database_error)?
	{
		let found: i16 = verify_row
			.try_get(0)
			.map_err(|e| decode_error(c::CACHE_INVALIDATE_ALL_LABEL, verify_sql.as_str(), e))?;
		check_row_format_version(found)?;
	}
	Err(ParanoidError::overflow(
		"cache epoch could not be incremented (overflow)",
	))
}

fn decode_error(label: &'static str, sql: &str, error: crate::db::DriverError) -> ParanoidError {
	ParanoidError::database(DatabaseError::for_statement(label, sql, error))
}
