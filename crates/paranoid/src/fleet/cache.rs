//! Single-flight coalescing cache backed directly by `paranoid_counters`
//! (`COUNTER_DOMAIN_CACHE_EPOCH`), `paranoid_kv` (`KV_DOMAIN_CACHE_ENTRY`), and `paranoid_leases`.
//!
//! - [`PgCoalescingCache::fetch`] reads entry + invalidation epoch in **1 LEFT JOIN SELECT**.
//! - [`PgCoalescingCache::invalidate_all`] bumps the cache's epoch in `paranoid_counters` in **1 UPSERT**.
//! - [`PgCoalescingCache::fetch_or_compute`] coordinates concurrent misses through
//!   [`TaskSupervisor`], performing a single-CTE fresh-check + lease acquisition and a
//!   single-CTE atomic value publish + lease verification/release.

pub(crate) mod cleanup;

use std::error::Error as StdError;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use primitives_rs::time::sleep_for;
use sqlx::Row;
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
	AcquireAttempt, ClaimBackend, ClaimContext, ClaimFinalizeSettlement, ClaimRenewalPolicy,
	OwnedClaim, TaskSupervisor, WaitingAcquireOutcome,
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
#[derive(Clone, Copy, Debug)]
pub struct CacheWriter {
	writer_version: WriterVersion,
	options: PgCoalescingCacheOptions,
}

/// One distributed coalescing cache backed by `paranoid_counters`, `paranoid_kv`, and
/// `paranoid_leases`.
pub struct PgCoalescingCache<T, C, Mode = CacheWriter> {
	ctx: Arc<RuntimeContext>,
	key: CoalescingCacheKey,
	schema: Arc<StateSchema<T, C>>,
	mode: Mode,
}

impl<T, C, Mode: Copy> Clone for PgCoalescingCache<T, C, Mode> {
	fn clone(&self) -> Self {
		Self {
			ctx: Arc::clone(&self.ctx),
			key: self.key.clone(),
			schema: Arc::clone(&self.schema),
			mode: self.mode,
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
			schema,
			mode: CacheReader,
		})
	}
}

impl<T, C, Mode> PgCoalescingCache<T, C, Mode> {
	/// Returns the cache's key.
	pub fn key(&self) -> &CoalescingCacheKey {
		&self.key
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
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let validated_parts = validated_cache_key_parts(key_parts)?;
		let entry_key = cache_lease_key(&self.key, &validated_parts)?;
		let cache_key = &self.key;
		let ctx = &self.ctx;
		let reader_capabilities =
			V1CacheReaderCapabilities::from_schema(self.schema.capabilities());
		let raw = ctx
			.read(database, c::CACHE_FETCH_LABEL, async |tx| {
				if let Some(v1_entry) = fetch_cache_in_v1(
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
				let (legacy_epoch, legacy_entry) = if tx.storage_mode() == RuntimeMode::V2Migrating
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
			.await?;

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
		config: PgCoalescingCacheConfig<T, C>,
	) -> Result<Self, InvalidInputError> {
		let writer_version = WriterVersion::new(&config.schema, config.writer_version)?;
		Ok(Self {
			ctx,
			key: config.key,
			schema: config.schema,
			mode: CacheWriter {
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
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let validated_parts = validated_cache_key_parts(key_parts)?;
		let entry_key = cache_lease_key(&self.key, &validated_parts)?;
		let cache_key = &self.key;
		let ctx = &self.ctx;
		ctx.write(database, c::CACHE_EVICT_LABEL, async |tx| {
			if let Some(deleted) =
				delete_cache_entry_in_v1(tx, ctx, cache_key.as_str(), &validated_parts).await?
			{
				return Ok(deleted);
			}
			if delete_v1_cache_entry_for_migrating(tx, ctx, cache_key.as_str(), &validated_parts)
				.await?
			{
				return Ok(true);
			}
			delete_entry_v2(tx, &ctx.layout, cache_key, &entry_key).await
		})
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
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let parts = validated_cache_key_parts(key_parts)?;
		let lease = cache_lease_key(&self.key, &parts)?;
		let ctx = &self.ctx;
		ctx.write(database, c::CACHE_INVALIDATE_LABEL, async |tx| {
			match tx.storage_mode() {
				RuntimeMode::V1Coexisting => {
					return Err(ParanoidError::precondition_failed(
						"Single-entry invalidation requires V2 cutover because V1 writers cannot enforce it.",
					));
				}
				RuntimeMode::V2Migrating => {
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
				RuntimeMode::V2Native => {}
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
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let ctx = &self.ctx;
		let key = &self.key;
		ctx.write(database, c::CACHE_INVALIDATE_ALL_LABEL, async |tx| {
			if invalidate_all_cache_in_v1(tx, ctx, key.as_str())
				.await?
				.is_some()
			{
				return Ok(());
			}
			crate::upgrade::from_v1::fleet::maybe_lazy_migrate_cache_epoch(tx, ctx, key.as_str())
				.await?;
			invalidate_all_v2(tx, &ctx.layout, key).await
		})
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

	async fn fetch_or_compute_boxed<E, ComputeFn>(
		&self,
		parts: Result<Vec<String>, InvalidInputError>,
		compute_fn: Box<ComputeFn>,
	) -> Result<PgCoalescingCacheFetchResult<T, E>, ParanoidError>
	where
		C: StdError + Send + Sync + 'static,
		ComputeFn: AsyncFnOnce(ClaimContext<PgLeaseHolder>) -> Result<T, E>,
	{
		let version = self.mode.writer_version;
		let validated_parts = parts?;
		let lease_key = cache_lease_key(&self.key, &validated_parts)?;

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
				lease_key,
				reader_capabilities,
				writer_version: version.version(),
				writer_is_json,
				value_ttl: self.mode.options.value_ttl,
				lease_options: self.mode.options.compute_lease_options,
			},
			Arc::clone(&self.ctx.lifecycle),
		);

		let wait_deadline = sleep_for(self.mode.options.lease_wait_timeout);
		let guard = match supervisor
			.acquire_until_stopped(
				self.mode.options.acquire_wait_options.wait_policy(),
				wait_deadline,
			)
			.await?
		{
			WaitingAcquireOutcome::Acquired(guard) => guard,
			WaitingAcquireOutcome::Rejected(raw_entry) => {
				let decoded = self
					.schema
					.decode(raw_entry.schema_version, &raw_entry.payload)
					.map_err(|e| ParanoidError::codec(e, None, None, None))?;
				return Ok(PgCoalescingCacheFetchResult::Cached(decoded));
			}
			WaitingAcquireOutcome::Stopped => {
				return Err(ParanoidError::timeout(
					"timed out waiting for another holder's cache computation",
				));
			}
		};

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

	fn acquisition(&self) -> (&crate::db::Pool<Write>, &'static str) {
		(&self.ctx.app_pool, c::CACHE_FETCH_LABEL)
	}

	async fn try_acquire(
		&self,
		tx: &mut Tx<'_, Write>,
	) -> Result<AcquireAttempt<Self::Claim, Self::BusyDetail, Self::RejectReason>, ParanoidError>
	{
		let holder_id =
			crate::fleet::HolderPrefix::generate_holder_id_for_prefix(&self.ctx.holder_prefix)?;
		let lease_token = Token::generate()?;
		let duration = self.lease_options.claim_duration();
		let usable_until = duration.deadline()?;
		let ctx = &self.ctx;
		let cache_key = &self.cache_key;
		let key_parts = &self.key_parts;
		let lease_key = &self.lease_key;

		let outcome = ctx
			.write(tx, c::CACHE_FETCH_LABEL, async |tx| {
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
					return match v1_outcome {
						V1CacheAcquireOutcome::Fresh(entry) => {
							Ok(CacheAcquireSqlOutcome::Fresh(RawCachedEntry {
								schema_version: entry.schema_version,
								payload: entry.payload,
							}))
						}
						V1CacheAcquireOutcome::Acquired {
							fencing_token,
							expires_at,
							epoch_at_acquire,
						} => Ok(CacheAcquireSqlOutcome::Acquired {
							fencing_token: FencingToken::from_i64(fencing_token)?,
							expires_at,
							epoch_at_acquire,
						}),
						V1CacheAcquireOutcome::Busy => Ok(CacheAcquireSqlOutcome::Busy),
					};
				}
				self.migrate_fill(tx).await?;
				check_cache_or_acquire_lease_v2(tx, self, &holder_id, lease_token.as_bytes()).await
			})
			.await?;

		Ok(match outcome {
			CacheAcquireSqlOutcome::Fresh(entry) => AcquireAttempt::Rejected(entry),
			CacheAcquireSqlOutcome::Acquired {
				fencing_token,
				expires_at,
				epoch_at_acquire,
			} => AcquireAttempt::Acquired(CacheLeaseClaim {
				lease: PgLeaseClaim::from_parts(
					self.lease_key.clone(),
					holder_id,
					fencing_token,
					lease_token,
					expires_at,
					usable_until,
				),
				epoch_at_acquire,
			}),
			CacheAcquireSqlOutcome::Busy => AcquireAttempt::Busy {
				retry_after_hint: None,
				detail: (),
			},
		})
	}

	async fn try_renew(&self, claim: &Self::Claim) -> Result<Option<Self::Claim>, ParanoidError> {
		let renewed = PgLease::new(Arc::clone(&self.ctx), self.lease_key.clone())
			.try_renew(
				&self.ctx.background_pool,
				&claim.lease,
				self.lease_options.claim_duration(),
			)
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
		ctx.write(&ctx.background_pool, c::CACHE_PUBLISH_LABEL, async |tx| {
			if tx.storage_mode() == RuntimeMode::V1Coexisting {
				return Ok(publish_cache_and_release_in_v1(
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
				.await?);
			}
			self.migrate_fill(tx).await?;
			publish_and_release_v2(tx, self, claim, input).await
		})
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
	let row = tx
		.fetch_one(
			c::CACHE_FETCH_LABEL,
			owned_portable_query(&sql)
				.bind_validated(cache_key.as_str())
				.bind_validated(cache_key.as_str().as_bytes())
				.bind_validated(cache_record_key(lease_key)),
		)
		.await
		.map_err(ParanoidError::from_database_error)?;

	if let Some(epoch_format_version) = row
		.try_get::<Option<i16>, _>(0)
		.map_err(|e| decode_error(c::CACHE_FETCH_LABEL, sql.as_str(), e))?
	{
		check_row_format_version(epoch_format_version)?;
	}
	let current_epoch: i64 = row
		.try_get::<Option<i64>, _>(1)
		.map_err(|e| decode_error(c::CACHE_FETCH_LABEL, sql.as_str(), e))?
		.unwrap_or(0);

	let Some(entry_format_version) = row
		.try_get::<Option<i16>, _>(2)
		.map_err(|e| decode_error(c::CACHE_FETCH_LABEL, sql.as_str(), e))?
	else {
		return Ok((None, current_epoch));
	};
	check_row_format_version(entry_format_version)?;

	let entry_epoch: i64 = row
		.try_get::<Option<i64>, _>(3)
		.map_err(|e| decode_error(c::CACHE_FETCH_LABEL, sql.as_str(), e))?
		.ok_or_else(|| ParanoidError::invalid_state("stored cache entry is missing epoch"))?;
	let schema_version_i32: i32 = row
		.try_get::<Option<i32>, _>(4)
		.map_err(|e| decode_error(c::CACHE_FETCH_LABEL, sql.as_str(), e))?
		.ok_or_else(|| {
			ParanoidError::invalid_state("stored cache entry is missing schema_version")
		})?;
	let Bytea(payload) = row
		.try_get::<Bytea, _>(5)
		.map_err(|e| decode_error(c::CACHE_FETCH_LABEL, sql.as_str(), e))?;
	let expires_at: Option<i64> = row
		.try_get(6)
		.map_err(|e| decode_error(c::CACHE_FETCH_LABEL, sql.as_str(), e))?;
	let now_micros: i64 = row
		.try_get(7)
		.map_err(|e| decode_error(c::CACHE_FETCH_LABEL, sql.as_str(), e))?;

	if expires_at.is_some_and(|expires_at_value| expires_at_value <= now_micros) {
		return Ok((None, current_epoch));
	}
	let schema_version = u32::try_from(schema_version_i32).map_err(|_| {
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

async fn check_cache_or_acquire_lease_v2(
	tx: &mut Tx<'_, Write>,
	backend: &CacheClaimBackend,
	holder_id: &HolderId,
	lease_token: &[u8; 32],
) -> Result<CacheAcquireSqlOutcome, ParanoidError> {
	let layout = &backend.ctx.layout;
	let cache_key = &backend.cache_key;
	let lease_key = &backend.lease_key;
	let duration_micros = backend.lease_options.claim_duration().positive_micros();
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let epoch_domain = c::COUNTER_DOMAIN_CACHE_EPOCH;
	let kv_domain = KvDomain::CacheEntry.as_i16();
	let lease_domain = c::LEASE_DOMAIN_LEASE;
	let token_hash = hash_lease_token(lease_token);
	let sql = audited_sql!(
		"WITH db_clock AS MATERIALIZED (SELECT {clock} AS now_micros), \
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
		 acquired AS ( \
			INSERT INTO {leases_t} AS tbl ( \
				domain, key, format_version, last_fencing_token, holder_id, token_hash, expires_at, updated_at \
			) \
			SELECT \
				{lease_domain}, \
				$4::pg_catalog.text COLLATE pg_catalog.\"C\", \
				{format_version}, \
				1::pg_catalog.int8, \
				$5::pg_catalog.text COLLATE pg_catalog.\"C\", \
				$6, \
				db_clock.now_micros OPERATOR(pg_catalog.+) $7, \
				db_clock.now_micros \
			FROM db_clock, fresh_check \
			WHERE NOT fresh_check.is_fresh \
			  AND NOT fresh_check.has_bad_format_version \
			  AND NOT EXISTS ( \
				SELECT 1 FROM existing_lease \
				WHERE expires_at IS NOT NULL AND expires_at OPERATOR(pg_catalog.>) db_clock.now_micros \
			  ) \
			ON CONFLICT (domain, key) DO UPDATE SET \
				format_version = EXCLUDED.format_version, \
				cache_invalidated = FALSE, \
				last_fencing_token = tbl.last_fencing_token OPERATOR(pg_catalog.+) 1::pg_catalog.int8, \
				holder_id = EXCLUDED.holder_id, \
				token_hash = EXCLUDED.token_hash, \
				(updated_at, expires_at) = ( \
					SELECT now_micros, now_micros OPERATOR(pg_catalog.+) $7 \
					FROM (SELECT {grant_clock} AS now_micros) AS granted \
				) \
			WHERE tbl.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND tbl.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND (tbl.expires_at IS NULL OR tbl.expires_at OPERATOR(pg_catalog.<=) {grant_clock}) \
			  AND tbl.last_fencing_token OPERATOR(pg_catalog.=) (SELECT last_fencing_token FROM existing_lease) \
			  AND tbl.expires_at IS NOT DISTINCT FROM (SELECT expires_at FROM existing_lease) \
			RETURNING last_fencing_token, expires_at \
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
			) \
		 FROM fresh_check \
		 LEFT JOIN en ON TRUE \
		 LEFT JOIN acquired ON TRUE",
		counters_t = &layout.counters,
		epoch_domain = &epoch_domain,
		kv_t = &layout.kv,
		kv_domain = &kv_domain,
		leases_t = &layout.leases,
		lease_domain = &lease_domain,
		clock = &PgStatementMicrosSql,
		grant_clock = &PgClockMicrosSql,
		format_version = &format_version,
		max_format_version = &max_format_version,
	);
	let row = tx
		.fetch_one(
			c::CACHE_FETCH_LABEL,
			owned_portable_query(&sql)
				.bind_validated(cache_key.as_str())
				.bind_validated(cache_key.as_str().as_bytes())
				.bind_validated(cache_record_key(lease_key))
				.bind_validated(lease_key.as_str())
				.bind_validated(holder_id.as_str())
				.bind_validated(token_hash.as_slice())
				.bind_validated(duration_micros),
		)
		.await
		.map_err(ParanoidError::from_database_error)?;

	for col in 0..3 {
		if let Some(found) = row
			.try_get::<Option<i16>, _>(col)
			.map_err(|e| decode_error(c::CACHE_FETCH_LABEL, sql.as_str(), e))?
		{
			check_row_format_version(found)?;
		}
	}

	let current_epoch: i64 = row
		.try_get(3)
		.map_err(|e| decode_error(c::CACHE_FETCH_LABEL, sql.as_str(), e))?;
	let is_fresh: bool = row
		.try_get(4)
		.map_err(|e| decode_error(c::CACHE_FETCH_LABEL, sql.as_str(), e))?;

	if is_fresh {
		let schema_version_i32: i32 = row
			.try_get::<Option<i32>, _>(5)
			.map_err(|e| decode_error(c::CACHE_FETCH_LABEL, sql.as_str(), e))?
			.ok_or_else(|| {
				ParanoidError::invalid_state("stored cache entry is missing schema_version")
			})?;
		let Bytea(payload) = row
			.try_get::<Bytea, _>(6)
			.map_err(|e| decode_error(c::CACHE_FETCH_LABEL, sql.as_str(), e))?;
		let schema_version = u32::try_from(schema_version_i32).map_err(|_| {
			ParanoidError::invalid_state(format!(
				"stored cache schema_version {schema_version_i32} is not positive"
			))
		})?;
		return Ok(CacheAcquireSqlOutcome::Fresh(RawCachedEntry {
			schema_version,
			payload,
		}));
	}

	let fencing_raw: Option<i64> = row
		.try_get(7)
		.map_err(|e| decode_error(c::CACHE_FETCH_LABEL, sql.as_str(), e))?;
	let expires_at: Option<i64> = row
		.try_get(8)
		.map_err(|e| decode_error(c::CACHE_FETCH_LABEL, sql.as_str(), e))?;
	let existing_lease_held: bool = row
		.try_get(9)
		.map_err(|e| decode_error(c::CACHE_FETCH_LABEL, sql.as_str(), e))?;

	match (fencing_raw, expires_at) {
		(Some(fencing_raw), Some(expires_at)) => {
			let fencing_token = FencingToken::from_i64(fencing_raw)?;
			Ok(CacheAcquireSqlOutcome::Acquired {
				fencing_token,
				expires_at,
				epoch_at_acquire: current_epoch,
			})
		}
		_ => {
			if !existing_lease_held {
				let verify_sql = audited_sql!(
					"SELECT format_version FROM {table} \
					 WHERE domain OPERATOR(pg_catalog.=) {lease_domain} \
					   AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\"",
					table = &layout.leases,
					lease_domain = &lease_domain,
				);
				if let Some(found) = tx
					.fetch_optional_scalar::<i16>(
						c::CACHE_FETCH_LABEL,
						owned_portable_query(&verify_sql).bind_validated(lease_key.as_str()),
					)
					.await?
				{
					check_row_format_version(found)?;
				}
			}
			Ok(CacheAcquireSqlOutcome::Busy)
		}
	}
}

async fn publish_and_release_v2(
	tx: &mut Tx<'_, Write>,
	backend: &CacheClaimBackend,
	claim: &CacheLeaseClaim,
	input: CachePublishPayload,
) -> Result<Option<CacheWrite>, ParanoidError> {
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
		"WITH epoch AS MATERIALIZED ( \
			SELECT format_version, value FROM {counters_t} \
			WHERE domain OPERATOR(pg_catalog.=) {epoch_domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $9::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ), existing_lease AS MATERIALIZED ( \
			SELECT format_version FROM {leases_t} \
			WHERE domain OPERATOR(pg_catalog.=) {lease_domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $3::pg_catalog.text COLLATE pg_catalog.\"C\" \
			FOR UPDATE \
		 ), \
		 db_clock AS MATERIALIZED (SELECT {clock} AS now_micros FROM existing_lease), \
		 existing_entry AS MATERIALIZED ( \
			SELECT format_version FROM {kv_t} \
			WHERE domain OPERATOR(pg_catalog.=) {kv_domain} \
			  AND namespace OPERATOR(pg_catalog.=) $1 \
			  AND key OPERATOR(pg_catalog.=) $2 \
			FOR UPDATE \
		 ), \
		 released_lease AS ( \
			UPDATE {leases_t} \
			SET \
				format_version = {format_version}, \
				holder_id = NULL, \
				token_hash = NULL, \
				expires_at = NULL, \
				updated_at = (SELECT now_micros FROM db_clock) \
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
		 eligible AS MATERIALIZED ( \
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
			WHERE EXISTS (SELECT 1 FROM eligible) \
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
			EXISTS (SELECT 1 FROM eligible)",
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
	let row = tx
		.fetch_one(
			c::CACHE_PUBLISH_LABEL,
			owned_portable_query(&sql)
				.bind_validated(cache_key.as_str().as_bytes())
				.bind_validated(cache_record_key(lease_key))
				.bind_validated(lease_key.as_str())
				.bind_validated(token_hash.as_slice())
				.bind_validated(claim.epoch_at_acquire)
				.bind_validated(input.schema_version)
				.bind_validated(input.payload.as_slice())
				.bind_validated(ttl_micros)
				.bind_validated(cache_key.as_str()),
		)
		.await
		.map_err(ParanoidError::from_database_error)?;

	let existing_entry_format_version: Option<i16> = row
		.try_get(0)
		.map_err(|e| decode_error(c::CACHE_PUBLISH_LABEL, sql.as_str(), e))?;
	if let Some(found) = existing_entry_format_version {
		check_row_format_version(found)?;
	}
	if let Some(found) = row
		.try_get::<Option<i16>, _>(1)
		.map_err(|e| decode_error(c::CACHE_PUBLISH_LABEL, sql.as_str(), e))?
	{
		check_row_format_version(found)?;
	}
	let released: bool = row
		.try_get(2)
		.map_err(|e| decode_error(c::CACHE_PUBLISH_LABEL, sql.as_str(), e))?;
	let published: bool = row
		.try_get(3)
		.map_err(|e| decode_error(c::CACHE_PUBLISH_LABEL, sql.as_str(), e))?;
	if let Some(found) = row
		.try_get::<Option<i16>, _>(4)
		.map_err(|e| decode_error(c::CACHE_PUBLISH_LABEL, sql.as_str(), e))?
	{
		check_row_format_version(found)?;
	}
	if !released {
		return Ok(None);
	}
	let eligible: bool = row
		.try_get(5)
		.map_err(|e| decode_error(c::CACHE_PUBLISH_LABEL, sql.as_str(), e))?;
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
	let inserted = tx
		.exec(
			c::CACHE_INVALIDATE_LABEL,
			owned_portable_query(&reserve).bind_validated(lease_key.as_str()),
		)
		.await?
		.rows_affected()
		== 1;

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
			DELETE FROM {leases} WHERE $4::pg_catalog.bool AND domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			  AND token_hash IS NULL AND last_fencing_token OPERATOR(pg_catalog.=) 0 \
		 ) SELECT (SELECT format_version FROM unsupported LIMIT 1)",
		leases = &layout.leases,
		kv = &layout.kv,
		domain = &domain,
		kv_domain = &c::KV_DOMAIN_CACHE_ENTRY,
		max_format_version = &max_format_version,
		clock = &PgStatementMicrosSql,
	);
	let unsupported: Option<i16> = tx
		.fetch_one_scalar(
			c::CACHE_INVALIDATE_LABEL,
			owned_portable_query(&sql)
				.bind_validated(lease_key.as_str())
				.bind_validated(cache_key.as_str().as_bytes())
				.bind_validated(cache_record_key(lease_key))
				.bind_validated(inserted),
		)
		.await?;
	if let Some(found) = unsupported {
		check_row_format_version(found)?;
	}
	Ok(())
}

async fn delete_entry_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	cache_key: &CoalescingCacheKey,
	lease_key: &LeaseKey,
) -> Result<bool, ParanoidError> {
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let kv_domain = KvDomain::CacheEntry.as_i16();
	let sql = audited_sql!(
		"WITH existing AS MATERIALIZED ( \
			SELECT format_version FROM {table} \
			WHERE domain OPERATOR(pg_catalog.=) {kv_domain} \
			  AND namespace OPERATOR(pg_catalog.=) $1 \
			  AND key OPERATOR(pg_catalog.=) $2 \
		 ), \
		 deleted AS ( \
			DELETE FROM {table} \
			WHERE domain OPERATOR(pg_catalog.=) {kv_domain} \
			  AND namespace OPERATOR(pg_catalog.=) $1 \
			  AND key OPERATOR(pg_catalog.=) $2 \
			  AND format_version OPERATOR(pg_catalog.>=) 1 \
			  AND format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			RETURNING 1 \
		 ) \
		 SELECT (SELECT format_version FROM existing), EXISTS (SELECT 1 FROM deleted)",
		table = &layout.kv,
		kv_domain = &kv_domain,
		max_format_version = &max_format_version,
	);
	let row = tx
		.fetch_one(
			c::CACHE_EVICT_LABEL,
			owned_portable_query(&sql)
				.bind_validated(cache_key.as_str().as_bytes())
				.bind_validated(cache_record_key(lease_key)),
		)
		.await
		.map_err(ParanoidError::from_database_error)?;
	if let Some(found) = row
		.try_get::<Option<i16>, _>(0)
		.map_err(|e| decode_error(c::CACHE_EVICT_LABEL, sql.as_str(), e))?
	{
		check_row_format_version(found)?;
	}
	let deleted: bool = row
		.try_get(1)
		.map_err(|e| decode_error(c::CACHE_EVICT_LABEL, sql.as_str(), e))?;
	Ok(deleted)
}

async fn invalidate_all_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &CoalescingCacheKey,
) -> Result<(), ParanoidError> {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let epoch_domain = c::COUNTER_DOMAIN_CACHE_EPOCH;
	let max_i64 = i64::MAX;
	let sql = audited_sql!(
		"WITH db_clock AS MATERIALIZED (SELECT {clock} AS now_micros), \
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
			EXISTS (SELECT 1 FROM upserted)",
		table = &layout.counters,
		epoch_domain = &epoch_domain,
		clock = &PgStatementMicrosSql,
		format_version = &format_version,
		max_format_version = &max_format_version,
		max_i64 = &max_i64,
	);
	let row = tx
		.fetch_one(
			c::CACHE_INVALIDATE_ALL_LABEL,
			owned_portable_query(&sql).bind_validated(key.as_str()),
		)
		.await
		.map_err(ParanoidError::from_database_error)?;
	if let Some(found) = row
		.try_get::<Option<i16>, _>(0)
		.map_err(|e| decode_error(c::CACHE_INVALIDATE_ALL_LABEL, sql.as_str(), e))?
	{
		check_row_format_version(found)?;
	}
	let wrote: bool = row
		.try_get(1)
		.map_err(|e| decode_error(c::CACHE_INVALIDATE_ALL_LABEL, sql.as_str(), e))?;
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

fn decode_error(label: &'static str, sql: &str, error: sqlx::Error) -> ParanoidError {
	ParanoidError::database(DatabaseError::for_statement(label, sql, error))
}
