//! Ordered durable pub/sub topics and per-subscription cursors backed directly by
//! `paranoid_counters` (`COUNTER_DOMAIN_TOPIC_HEAD`, `COUNTER_DOMAIN_TOPIC_CURSOR`) and
//! `paranoid_topic_events`.
//!
//! - [`PgTopic::publish`] allocates the next monotonic sequence and inserts the event in **1 CTE**.
//! - [`PgTopic::cleanup_expired`] reclaims expired events in bounded batches using the partial
//!   expiry index `(topic_key, expires_at, sequence)`.
//! - [`PgTopicSubscription`] supports read-only reads, atomic read-and-advance delivery under a
//!   `FOR UPDATE` cursor lock, monotonic cursor advance, and explicit cursor seeks.

use std::error::Error as StdError;
use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;

use crate::InvalidInputError;
use crate::contract::constants as c;
use crate::db::audited_sql::{PgClockMicrosSql, PgStatementMicrosSql};
use crate::db::bytea::Bytea;
use crate::db::{
	Database, DatabaseError, Read, TransactionFailure, Tx, Write, owned_portable_query,
};
use crate::error::ParanoidError;
use crate::fleet::{SubscriptionKey, TopicKey};
use crate::installation::context::RuntimeContext;
use crate::installation::expiry::{ExpiryScope, expire_scoped};
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::PgLayout;
use crate::kv::{StateSchema, Ttl};
use crate::records::state_schema::{WriterVersion, validate_schema};

/// Configuration for [`PgTopic`].
pub struct PgTopicConfig<T, C> {
	/// The Topic's key.
	pub key: TopicKey,
	/// Versioned payload schema used to encode and decode topic events directly as `BYTEA`.
	pub schema: Arc<StateSchema<T, C>>,
	/// Positive schema version written for newly published events (must fit in `i32`).
	pub writer_version: u32,
	/// How long a published event stays readable.
	pub event_ttl: Ttl,
}

/// One ordered durable Topic backed by `paranoid_counters` and `paranoid_topic_events`.
pub struct PgTopic<T, C> {
	ctx: Arc<RuntimeContext>,
	key: TopicKey,
	local_key: Option<TopicKey>,
	schema: Arc<StateSchema<T, C>>,
	writer_version: WriterVersion,
	event_ttl: Ttl,
}

impl<T, C> Clone for PgTopic<T, C> {
	fn clone(&self) -> Self {
		Self {
			ctx: Arc::clone(&self.ctx),
			key: self.key.clone(),
			local_key: self.local_key.clone(),
			schema: Arc::clone(&self.schema),
			writer_version: self.writer_version,
			event_ttl: self.event_ttl,
		}
	}
}

impl<T, C> fmt::Debug for PgTopic<T, C> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgTopic")
			.field("key", &self.key)
			.field("writer_version", &self.writer_version)
			.finish_non_exhaustive()
	}
}

/// A published event's sequence and publication time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct PgTopicPublication {
	/// The event's positive monotonic sequence in the Topic.
	pub sequence: i64,
	/// When the event was published, in Unix microseconds by the database clock.
	pub published_at_unix_micros: i64,
}

/// The bounds of one subscription read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PgTopicReadOptions {
	/// The maximum number of stored events that the read examines. It must be positive.
	pub limit: NonZeroU32,
}

/// One event delivered by a subscription read.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct PgTopicEvent<T> {
	/// The event's positive monotonic sequence in the Topic.
	pub sequence: i64,
	/// When the event was published, in Unix microseconds by the database clock.
	pub published_at_unix_micros: i64,
	/// The decoded event value.
	pub value: T,
}

/// Result of one subscription read.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct PgTopicReadResult<T> {
	/// The delivered live events in ascending sequence order. Expired events are skipped.
	pub events: Vec<PgTopicEvent<T>>,
	/// The cursor from which this page started.
	pub after_sequence: i64,
	/// The last sequence that this page covers, including gaps and expired events.
	pub examined_through: i64,
	/// The largest sequence that a publisher committed in the read snapshot, or zero.
	pub high_water_mark: i64,
	/// Inclusive ranges with no deliverable events between the cursor and the end of this page.
	pub missing: Vec<std::ops::RangeInclusive<i64>>,
	/// Whether this page covers the entire remaining snapshot.
	pub reached_newest: bool,
	progress: PageProgress,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PageProgress {
	installation: primitives_rs::id::time_sortable::SortableId,
	topic: TopicKey,
	subscription: SubscriptionKey,
	after: i64,
	through: i64,
}

impl<T, C> PgTopic<T, C> {
	pub(crate) fn new(
		ctx: Arc<RuntimeContext>,
		config: PgTopicConfig<T, C>,
	) -> Result<Self, InvalidInputError> {
		let writer_version = WriterVersion::new(&config.schema, config.writer_version)?;
		Ok(Self {
			ctx,
			key: config.key,
			local_key: None,
			schema: config.schema,
			writer_version,
			event_ttl: config.event_ttl,
		})
	}

	pub(crate) fn bind_scope(mut self, name: String) -> Self {
		self.local_key = Some(std::mem::replace(&mut self.key, TopicKey::scoped(name)));
		self
	}

	/// Returns the logical topic key without its scope.
	pub fn key(&self) -> &TopicKey {
		self.local_key.as_ref().unwrap_or(&self.key)
	}

	/// Publishes `value` as the Topic's next event in 1 CTE statement, in its own transaction or
	/// in the caller's transaction.
	pub async fn publish(
		&self,
		database: impl Database<Write>,
		value: &T,
	) -> Result<PgTopicPublication, ParanoidError>
	where
		C: StdError + Send + Sync + 'static,
	{
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;

		let payload = self
			.schema
			.encode(self.writer_version.version(), value)
			.map_err(|e| ParanoidError::codec(e, None, None, None))?;
		let ttl_micros = self.event_ttl.positive_micros();
		let ctx = &self.ctx;
		let key = &self.key;

		ctx.write_single(
			database,
			c::TOPIC_PUBLISH_LABEL,
			async |tx| {
				tx.storage_mode().require_v2_storage()?;
				Ok(None)
			},
			|| {
				publish_event_query(
					&ctx.layout,
					key,
					self.writer_version.stored(),
					&payload,
					ttl_micros,
				)
			},
			async |tx, row| validate_publication(tx, &ctx.layout, key, row).await,
		)
		.await
	}

	/// Examines up to the requested number of expired rows and skips locked
	/// rows. A zero count can mean that all examined rows were locked.
	pub async fn cleanup_expired(
		&self,
		database: impl Database<Write>,
		limit: NonZeroU32,
	) -> Result<u64, ParanoidError> {
		let ctx = &self.ctx;
		let _work = ctx.lifecycle.enter_database_work(&database)?;
		let label = c::TOPIC_CLEANUP_EXPIRED_LABEL;
		Ok(u64::from(
			expire_scoped(
				database,
				ctx,
				ExpiryScope::Events(self.key.as_str()),
				limit,
				label,
			)
			.await?
			.deleted,
		))
	}

	/// Builds an owned subscription handle for this Topic without database work.
	pub fn subscription(
		&self,
		key: SubscriptionKey,
	) -> Result<PgTopicSubscription<T, C>, InvalidInputError> {
		PgTopicSubscription::new(
			Arc::clone(&self.ctx),
			self.key.clone(),
			key,
			Arc::clone(&self.schema),
		)
	}
}

/// One owned subscription handle for a [`PgTopic`].
pub struct PgTopicSubscription<T, C> {
	ctx: Arc<RuntimeContext>,
	topic_key: TopicKey,
	schema: Arc<StateSchema<T, C>>,
	key: SubscriptionKey,
}

impl<T, C> Clone for PgTopicSubscription<T, C> {
	fn clone(&self) -> Self {
		Self {
			ctx: Arc::clone(&self.ctx),
			topic_key: self.topic_key.clone(),
			schema: Arc::clone(&self.schema),
			key: self.key.clone(),
		}
	}
}

impl<T, C> fmt::Debug for PgTopicSubscription<T, C> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgTopicSubscription")
			.field("topic_key", &self.topic_key)
			.field("subscription_key", &self.key)
			.finish()
	}
}

impl<T, C> PgTopicSubscription<T, C> {
	pub(crate) fn new(
		ctx: Arc<RuntimeContext>,
		topic_key: TopicKey,
		key: SubscriptionKey,
		schema: Arc<StateSchema<T, C>>,
	) -> Result<Self, InvalidInputError> {
		validate_schema(&schema)?;
		if topic_cursor_counter_key(topic_key.as_str(), key.as_str()).len() > crate::kv::MAX_KEY_LEN
		{
			return Err(InvalidInputError::new(
				"subscription",
				"encoded subscription cursor exceeds the key length limit",
			));
		}
		Ok(Self {
			ctx,
			topic_key,
			key,
			schema,
		})
	}
	/// Returns the subscription's key.
	pub fn key(&self) -> &SubscriptionKey {
		&self.key
	}

	/// Reads the subscription's current cursor in 1 SELECT. An absent cursor reads as `0`.
	pub async fn fetch_cursor(&self, database: impl Database<Read>) -> Result<i64, ParanoidError> {
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		let ctx = &self.ctx;
		let topic_key = &self.topic_key;
		let sub_key = &self.key;
		if let Some(pool) = ctx.native_pool(&database) {
			let row = ctx
				.mode
				.read_optional_native_point(
					&ctx.layout,
					pool,
					c::TOPIC_CURSOR_LABEL,
					None,
					cursor_query(&ctx.layout, topic_key, sub_key),
				)
				.await?;
			return Ok(decode_cursor(row)?.unwrap_or(0));
		}
		ctx.read(database, c::TOPIC_CURSOR_LABEL, async |tx| {
			tx.storage_mode().require_v2_storage()?;
			Ok(
				fetch_cursor_v2_optional(tx, &ctx.layout, topic_key, sub_key)
					.await?
					.unwrap_or(0),
			)
		})
		.await
	}

	/// Explicitly sets the subscription's cursor to `sequence` (which may move backwards or
	/// forwards). Fails with
	/// [`ParanoidErrorKind::InvalidInput`](crate::ParanoidErrorKind::InvalidInput) if
	/// `sequence < 0`.
	pub async fn set_cursor(
		&self,
		database: impl Database<Write>,
		sequence: i64,
	) -> Result<(), ParanoidError> {
		self.change_cursor(database, sequence, CursorChange::Set)
			.await
			.map(|_| ())
	}

	/// Monotonically advances the subscription's cursor to at least `sequence` and returns the
	/// resulting cursor value. Fails with
	/// [`ParanoidErrorKind::InvalidInput`](crate::ParanoidErrorKind::InvalidInput) if
	/// `sequence < 0`.
	pub async fn advance_cursor(
		&self,
		database: impl Database<Write>,
		sequence: i64,
	) -> Result<i64, ParanoidError> {
		self.change_cursor(database, sequence, CursorChange::Advance)
			.await
	}
	async fn change_cursor(
		&self,
		database: impl Database<Write>,
		sequence: i64,
		change: CursorChange,
	) -> Result<i64, ParanoidError> {
		validate_cursor_sequence(sequence)?;
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		let ctx = &self.ctx;
		let topic_key = &self.topic_key;
		let sub_key = &self.key;
		ctx.write_single(
			database,
			c::TOPIC_CURSOR_LABEL,
			async |tx| {
				tx.storage_mode().require_v2_storage()?;
				Ok(None)
			},
			|| upsert_cursor_query(&ctx.layout, topic_key, sub_key, sequence, change),
			async |_, (existing, stored): (Option<i16>, Option<i64>)| {
				if let Some(found) = existing {
					check_row_format_version(found)?;
				}
				stored.ok_or_else(ParanoidError::fenced_by_newer_format_version)
			},
		)
		.await
	}

	/// Reads a bounded page after the stored cursor without changing it.
	/// An empty page can cover expired events. Continue with [`Self::read_after_page`].
	pub async fn read_new_events(
		&self,
		database: impl Database<Read>,
		options: PgTopicReadOptions,
	) -> Result<PgTopicReadResult<T>, ParanoidError>
	where
		C: StdError + Send + Sync + 'static,
	{
		self.read_page(database, options, None).await
	}

	fn validated_progress<'a>(
		&self,
		page: &'a PgTopicReadResult<T>,
	) -> Result<&'a PageProgress, ParanoidError> {
		let progress = &page.progress;
		if progress.topic != self.topic_key
			|| progress.subscription != self.key
			|| progress.installation != self.ctx.installation_id
		{
			return Err(ParanoidError::invalid_input(
				"page",
				"page belongs to a different subscription",
			));
		}
		Ok(progress)
	}

	/// Continue after a page from this exact installation, topic, scope
	/// and subscription. Uses the original progress even if public page
	/// fields were edited. The durable cursor stays unchanged.
	pub async fn read_after_page(
		&self,
		database: impl Database<Read>,
		page: &PgTopicReadResult<T>,
		options: PgTopicReadOptions,
	) -> Result<PgTopicReadResult<T>, ParanoidError>
	where
		C: StdError + Send + Sync + 'static,
	{
		let progress = self.validated_progress(page)?;
		self.read_page(database, options, Some(progress.through))
			.await
	}

	/// Seek within this subscription without moving its durable cursor.
	/// A numeric sequence has no origin. Check the source and authorization
	/// of external offsets before seeking. Use [`Self::read_after_page`] for pagination.
	pub async fn read_after_sequence(
		&self,
		database: impl Database<Read>,
		sequence: i64,
		options: PgTopicReadOptions,
	) -> Result<PgTopicReadResult<T>, ParanoidError>
	where
		C: StdError + Send + Sync + 'static,
	{
		validate_cursor_sequence(sequence)?;
		self.read_page(database, options, Some(sequence)).await
	}

	async fn read_page(
		&self,
		database: impl Database<Read>,
		options: PgTopicReadOptions,
		after: Option<i64>,
	) -> Result<PgTopicReadResult<T>, ParanoidError>
	where
		C: StdError + Send + Sync + 'static,
	{
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		let ctx = &self.ctx;
		let topic_key = &self.topic_key;
		let sub_key = &self.key;
		let limit_i64 = i64::from(options.limit.get());
		let raw = ctx
			.read(database, c::TOPIC_READ_EVENTS_LABEL, async |tx| {
				tx.storage_mode().require_v2_storage()?;
				read_events_v2(tx, &ctx.layout, topic_key, sub_key, after, limit_i64).await
			})
			.await?;

		decode_raw_events(&self.schema, raw, ctx.installation_id, topic_key, sub_key)
	}

	/// Advances the cursor only if it still equals the page's starting sequence.
	/// Use the same write transaction for this call and any application writes.
	/// Roll back the transaction on a conflict. Explicit seeks can restore a prior sequence.
	pub async fn acknowledge(
		&self,
		database: impl Database<Write>,
		page: &PgTopicReadResult<T>,
	) -> Result<(), ParanoidError> {
		let ctx = &self.ctx;
		let _work = ctx.lifecycle.enter_database_work(&database)?;
		let topic_key = &self.topic_key;
		let sub_key = &self.key;
		let progress = self.validated_progress(page)?;
		ctx.write(database, c::TOPIC_CURSOR_LABEL, async |tx| {
			tx.storage_mode().require_v2_storage()?;
			let (cursor, now) = lock_or_init_cursor_v2(tx, &ctx.layout, topic_key, sub_key).await?;
			if cursor != progress.after {
				return Err(ParanoidError::conflict(
					"subscription cursor changed after the read",
				));
			}
			if progress.through > cursor {
				update_locked_cursor_v2(tx, &ctx.layout, topic_key, sub_key, progress.through, now)
					.await?;
			}
			Ok(())
		})
		.await
	}

	/// Reads up to `options.limit` events after the subscription's cursor under a `FOR UPDATE`
	/// cursor lock and advances the cursor past all examined events (including expired events) in
	/// the same transaction.
	///
	/// If any live event fails decoding, returns
	/// [`ParanoidErrorKind::Codec`](crate::ParanoidErrorKind::Codec) with
	/// [`ParanoidError::undecodable_sequence`] set and leaves the cursor unchanged.
	pub async fn read_new_events_and_advance_cursor(
		&self,
		database: impl Database<Write>,
		options: PgTopicReadOptions,
	) -> Result<PgTopicReadResult<T>, ParanoidError>
	where
		C: StdError + Send + Sync + 'static,
	{
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		let ctx = &self.ctx;
		let topic_key = &self.topic_key;
		let sub_key = &self.key;
		let schema = &self.schema;
		let limit = options.limit;
		let limit_i64 = i64::from(limit.get());

		ctx.write(database, c::TOPIC_READ_EVENTS_LABEL, async |tx| {
			tx.storage_mode().require_v2_storage()?;

			let (cursor_seq, now_micros) =
				lock_or_init_cursor_v2(tx, &ctx.layout, topic_key, sub_key).await?;

			let raw = read_events_v2(
				tx.as_read_tx_mut(),
				&ctx.layout,
				topic_key,
				sub_key,
				Some(cursor_seq),
				limit_i64,
			)
			.await?;
			let decoded = decode_raw_events(schema, raw, ctx.installation_id, topic_key, sub_key)?;
			let new_seq = decoded.examined_through;
			if new_seq > cursor_seq {
				update_locked_cursor_v2(tx, &ctx.layout, topic_key, sub_key, new_seq, now_micros)
					.await?;
			}

			Ok(decoded)
		})
		.await
	}
}

struct RawEventRow {
	sequence: i64,
	schema_version: u32,
	payload: Vec<u8>,
	published_at: i64,
}

struct RawEventBatch {
	live_rows: Vec<RawEventRow>,
	after: i64,
	through: i64,
	head: i64,
}

fn decode_raw_events<T, C: StdError + Send + Sync + 'static>(
	schema: &StateSchema<T, C>,
	batch: RawEventBatch,
	installation: primitives_rs::id::time_sortable::SortableId,
	topic: &TopicKey,
	subscription: &SubscriptionKey,
) -> Result<PgTopicReadResult<T>, ParanoidError> {
	let mut missing = Vec::new();
	let mut last = batch.after;
	let mut events = Vec::with_capacity(batch.live_rows.len());
	for row in batch.live_rows {
		if row.sequence - 1 > last {
			missing.push(last + 1..=row.sequence - 1);
		}
		last = row.sequence;
		let value = schema
			.decode(row.schema_version, &row.payload)
			.map_err(|source| ParanoidError::codec(source, None, None, Some(row.sequence)))?;
		events.push(PgTopicEvent {
			sequence: row.sequence,
			published_at_unix_micros: row.published_at,
			value,
		});
	}
	if last < batch.through {
		missing.push(last + 1..=batch.through);
	}
	Ok(PgTopicReadResult {
		events,
		after_sequence: batch.after,
		examined_through: batch.through,
		high_water_mark: batch.head,
		reached_newest: batch.through >= batch.head,
		missing,
		progress: PageProgress {
			installation,
			topic: topic.clone(),
			subscription: subscription.clone(),
			after: batch.after,
			through: batch.through,
		},
	})
}

/// Encodes `(topic_key, subscription_key)` injectively into one `paranoid_counters.key` string.
pub(crate) fn topic_cursor_counter_key(topic_key: &str, subscription_key: &str) -> String {
	format!("{}:{topic_key}:{subscription_key}", topic_key.len())
}

fn publish_event_query(
	layout: &PgLayout,
	key: &TopicKey,
	schema_version: i32,
	payload: &[u8],
	ttl_micros: Option<i64>,
) -> crate::db::PortableQuery {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let domain = c::COUNTER_DOMAIN_TOPIC_HEAD;
	let max_i64 = i64::MAX;
	// The sequence allocation can wait behind an uncommitted publisher. Start
	// the event's lifetime in RETURNING, once the sequence belongs to this write.
	let sql = audited_sql!(
		"db_clock AS MATERIALIZED (SELECT {clock} AS now_micros FROM eligible), \
		 existing AS MATERIALIZED ( \
			SELECT format_version, value FROM {counters_t} \
			WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ), \
		 seq AS ( \
			INSERT INTO {counters_t} AS tbl (domain, key, format_version, value, updated_at) \
			SELECT {domain}, $1::pg_catalog.text COLLATE pg_catalog.\"C\", {format_version}, 1::pg_catalog.int8, db_clock.now_micros \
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
			RETURNING value, {published} AS published_at \
		 ), \
		 inserted AS ( \
			INSERT INTO {events_t} ( \
				topic_key, sequence, format_version, schema_version, payload, published_at, expires_at \
			) \
			SELECT \
				$1::pg_catalog.text COLLATE pg_catalog.\"C\", \
				seq.value, \
				{format_version}, \
				$2, \
				$3, \
				seq.published_at, \
				CASE WHEN $4::pg_catalog.int8 IS NULL THEN NULL::pg_catalog.int8 \
				     ELSE seq.published_at OPERATOR(pg_catalog.+) $4::pg_catalog.int8 END \
			FROM seq \
			RETURNING sequence, published_at \
		 ) \
		 SELECT \
			(SELECT format_version FROM existing), \
			inserted.sequence, \
			inserted.published_at, admission.* \
		 FROM admission \
		 LEFT JOIN inserted ON TRUE",
		counters_t = &layout.counters,
		domain = &domain,
		events_t = &layout.topic_events,
		published = &PgClockMicrosSql,
		clock = &PgStatementMicrosSql,
		format_version = &format_version,
		max_format_version = &max_format_version,
		max_i64 = &max_i64,
	);
	owned_portable_query(sql)
		.bind_validated(key.as_str())
		.bind_validated(schema_version)
		.bind_validated(payload)
		.bind_validated(ttl_micros)
}

async fn validate_publication(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &TopicKey,
	(existing_format_version, sequence, published_at): (Option<i16>, Option<i64>, Option<i64>),
) -> Result<PgTopicPublication, ParanoidError> {
	if let Some(found) = existing_format_version {
		check_row_format_version(found)?;
	}

	if let (Some(sequence), Some(published_at_unix_micros)) = (sequence, published_at) {
		return Ok(PgTopicPublication {
			sequence,
			published_at_unix_micros,
		});
	}

	verify_topic_format_version_after_race(tx, layout, key).await?;
	Err(ParanoidError::overflow("topic sequence reached i64::MAX"))
}

async fn verify_topic_format_version_after_race(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &TopicKey,
) -> Result<(), ParanoidError> {
	let domain = c::COUNTER_DOMAIN_TOPIC_HEAD;
	let sql = audited_sql!(
		"SELECT format_version FROM {table} \
		 WHERE domain OPERATOR(pg_catalog.=) {domain} \
		   AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\"",
		table = &layout.counters,
		domain = &domain,
	);
	if let Some(format_version) = tx
		.fetch_optional_scalar(
			c::TOPIC_PUBLISH_LABEL,
			owned_portable_query(sql).bind_validated(key.as_str()),
		)
		.await?
	{
		check_row_format_version(format_version)?;
	}
	Ok(())
}

async fn fetch_cursor_v2_optional(
	tx: &mut Tx<'_, Read>,
	layout: &PgLayout,
	topic_key: &TopicKey,
	sub_key: &SubscriptionKey,
) -> Result<Option<i64>, ParanoidError> {
	decode_cursor(
		tx.fetch_optional_as(
			c::TOPIC_CURSOR_LABEL,
			cursor_query(layout, topic_key, sub_key),
		)
		.await?,
	)
}

fn cursor_query(
	layout: &PgLayout,
	topic_key: &TopicKey,
	sub_key: &SubscriptionKey,
) -> crate::db::PortableQuery {
	let domain = c::COUNTER_DOMAIN_TOPIC_CURSOR;
	let cursor_key = topic_cursor_counter_key(topic_key.as_str(), sub_key.as_str());
	let sql = audited_sql!(
		"SELECT format_version, value \
		 FROM {table} \
		 WHERE domain OPERATOR(pg_catalog.=) {domain} \
		   AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\"",
		table = &layout.counters,
		domain = &domain,
	);
	owned_portable_query(sql).bind_validated(cursor_key.as_str())
}

fn decode_cursor(row: Option<(i16, i64)>) -> Result<Option<i64>, ParanoidError> {
	let Some((format_version, seq)) = row else {
		return Ok(None);
	};
	check_row_format_version(format_version)?;
	if seq < 0 {
		return Err(ParanoidError::invalid_state(format!(
			"stored topic cursor {seq} is negative"
		)));
	}
	Ok(Some(seq))
}

#[derive(Clone, Copy)]
enum CursorChange {
	Set,
	Advance,
}

fn upsert_cursor_query(
	layout: &PgLayout,
	topic_key: &TopicKey,
	sub_key: &SubscriptionKey,
	sequence: i64,
	change: CursorChange,
) -> crate::db::PortableQuery {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let domain = c::COUNTER_DOMAIN_TOPIC_CURSOR;
	let cursor_key = topic_cursor_counter_key(topic_key.as_str(), sub_key.as_str());
	let sql = audited_sql!(
		"db_clock AS MATERIALIZED (SELECT {clock} AS now_micros FROM eligible), \
			 existing AS MATERIALIZED ( \
				SELECT format_version FROM {table} \
				WHERE domain OPERATOR(pg_catalog.=) {domain} \
				  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			 ), \
			 upserted AS ( \
				INSERT INTO {table} AS tbl (domain, key, format_version, value, updated_at) \
				SELECT \
					{domain}, \
					$1::pg_catalog.text COLLATE pg_catalog.\"C\", \
					{format_version}, \
					$2, \
					db_clock.now_micros \
				FROM db_clock \
				WHERE NOT EXISTS ( \
					SELECT 1 FROM existing \
					WHERE format_version OPERATOR(pg_catalog.<) 1 \
					   OR format_version OPERATOR(pg_catalog.>) {max_format_version} \
				) \
				ON CONFLICT (domain, key) DO UPDATE SET \
					format_version = EXCLUDED.format_version, \
					value = CASE WHEN $3 THEN GREATEST(tbl.value, EXCLUDED.value) ELSE EXCLUDED.value END, \
					updated_at = EXCLUDED.updated_at \
				WHERE tbl.format_version OPERATOR(pg_catalog.>=) 1 \
				  AND tbl.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
				RETURNING value \
			 ) \
			 SELECT (SELECT format_version FROM existing), upserted.value, admission.* \
			 FROM admission \
			 LEFT JOIN upserted ON TRUE",
		table = &layout.counters,
		domain = &domain,
		clock = &PgStatementMicrosSql,
		format_version = &format_version,
		max_format_version = &max_format_version,
	);
	owned_portable_query(sql)
		.bind_validated(cursor_key.as_str())
		.bind_validated(sequence)
		.bind_validated(matches!(change, CursorChange::Advance))
}

async fn read_events_v2(
	tx: &mut Tx<'_, Read>,
	layout: &PgLayout,
	topic_key: &TopicKey,
	sub_key: &SubscriptionKey,
	after: Option<i64>,
	limit: i64,
) -> Result<RawEventBatch, ParanoidError> {
	let domain = c::COUNTER_DOMAIN_TOPIC_CURSOR;
	let cursor_key = topic_cursor_counter_key(topic_key.as_str(), sub_key.as_str());
	let sql = audited_sql!(
		"WITH db_clock AS MATERIALIZED (SELECT {clock} AS now_micros), \
		 subscription_cursor AS MATERIALIZED ( \
			SELECT format_version, value \
			FROM {counters_t} \
			WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $2::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ), \
		 head AS MATERIALIZED ( \
			SELECT format_version, value FROM {counters_t} \
			WHERE domain OPERATOR(pg_catalog.=) {head_domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ), \
		 ev AS ( \
			SELECT sequence, format_version, schema_version, payload, published_at, expires_at \
			FROM {events_t} \
			WHERE topic_key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			  AND sequence OPERATOR(pg_catalog.>) COALESCE($4::pg_catalog.int8, (SELECT value FROM subscription_cursor), 0::pg_catalog.int8) \
			ORDER BY sequence ASC \
			LIMIT $3 \
		 ) \
		 SELECT \
			(SELECT format_version FROM subscription_cursor), \
			db_clock.now_micros, \
			ev.sequence, \
			ev.format_version, \
			ev.schema_version, \
			ev.payload, \
			ev.published_at, \
			ev.expires_at, \
			COALESCE($4::pg_catalog.int8, (SELECT value FROM subscription_cursor), 0::pg_catalog.int8), \
			(SELECT format_version FROM head), \
			COALESCE((SELECT value FROM head), 0::pg_catalog.int8) \
		 FROM db_clock \
		 LEFT JOIN ev ON TRUE \
		 ORDER BY ev.sequence ASC",
		counters_t = &layout.counters,
		domain = &domain,
		head_domain = &c::COUNTER_DOMAIN_TOPIC_HEAD,
		events_t = &layout.topic_events,
		clock = &PgStatementMicrosSql,
	);
	let rows = tx
		.fetch_all(
			c::TOPIC_READ_EVENTS_LABEL,
			owned_portable_query(&sql)
				.bind_validated(topic_key.as_str())
				.bind_validated(cursor_key.as_str())
				.bind_validated(limit)
				.bind_validated(after),
		)
		.await
		.map_err(ParanoidError::from_database_error)?;

	let mut live_rows = Vec::new();
	let mut examined_count = 0_usize;
	let mut max_examined_sequence = None;
	let snapshot = rows
		.first()
		.ok_or_else(|| ParanoidError::invalid_state("missing topic snapshot"))?;
	let decode = |e| decode_error(c::TOPIC_READ_EVENTS_LABEL, sql.as_str(), e);
	for col in [0, 9] {
		if let Some(format_version) = snapshot.try_get::<Option<i16>, _>(col).map_err(decode)? {
			check_row_format_version(format_version)?;
		}
	}
	let after: i64 = snapshot.try_get(8).map_err(decode)?;
	let head: i64 = snapshot.try_get(10).map_err(decode)?;
	validate_cursor_sequence(after)?;
	validate_cursor_sequence(head)?;
	for row in rows {
		let now_micros: i64 = row
			.try_get(1)
			.map_err(|e| decode_error(c::TOPIC_READ_EVENTS_LABEL, sql.as_str(), e))?;
		let Some(sequence) = row
			.try_get::<Option<i64>, _>(2)
			.map_err(|e| decode_error(c::TOPIC_READ_EVENTS_LABEL, sql.as_str(), e))?
		else {
			continue;
		};
		let event_format_version: i16 = row
			.try_get(3)
			.map_err(|e| decode_error(c::TOPIC_READ_EVENTS_LABEL, sql.as_str(), e))?;
		check_row_format_version(event_format_version)?;

		if sequence <= max_examined_sequence.unwrap_or(after) || sequence > head {
			return Err(ParanoidError::invalid_state(
				"topic sequence outside snapshot bounds",
			));
		}
		examined_count += 1;
		max_examined_sequence = Some(sequence);

		let expires_at: Option<i64> = row
			.try_get(7)
			.map_err(|e| decode_error(c::TOPIC_READ_EVENTS_LABEL, sql.as_str(), e))?;
		if expires_at.is_some_and(|expires_at_value| expires_at_value <= now_micros) {
			continue;
		}
		let schema_version_i32: i32 = row
			.try_get(4)
			.map_err(|e| decode_error(c::TOPIC_READ_EVENTS_LABEL, sql.as_str(), e))?;
		let schema_version = u32::try_from(schema_version_i32).map_err(|_| {
			ParanoidError::invalid_state(format!(
				"stored topic event schema_version {schema_version_i32} is not positive"
			))
		})?;
		let Bytea(payload) = row
			.try_get::<Bytea, _>(5)
			.map_err(|e| decode_error(c::TOPIC_READ_EVENTS_LABEL, sql.as_str(), e))?;
		let published_at: i64 = row
			.try_get(6)
			.map_err(|e| decode_error(c::TOPIC_READ_EVENTS_LABEL, sql.as_str(), e))?;
		live_rows.push(RawEventRow {
			sequence,
			schema_version,
			payload,
			published_at,
		});
	}

	Ok(RawEventBatch {
		live_rows,
		after,
		head,
		through: if (examined_count as i64) < limit {
			head.max(after)
		} else {
			max_examined_sequence.unwrap_or(after)
		},
	})
}

async fn lock_or_init_cursor_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	topic_key: &TopicKey,
	sub_key: &SubscriptionKey,
) -> Result<(i64, i64), ParanoidError> {
	let format_version = write_format_version();
	let domain = c::COUNTER_DOMAIN_TOPIC_CURSOR;
	let cursor_key = topic_cursor_counter_key(topic_key.as_str(), sub_key.as_str());
	loop {
		let select_sql = audited_sql!(
			"WITH locked AS MATERIALIZED ( \
				SELECT format_version, value \
				FROM {table} \
				WHERE domain OPERATOR(pg_catalog.=) {domain} \
				  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
				FOR UPDATE \
			 ) \
			 SELECT format_version, value, {clock} \
			 FROM locked",
			table = &layout.counters,
			domain = &domain,
			clock = &PgClockMicrosSql,
		);
		if let Some((stored_format_version, last_seq, now_micros)) = tx
			.fetch_optional_as::<(i16, i64, i64)>(
				c::TOPIC_CURSOR_LABEL,
				owned_portable_query(select_sql).bind_validated(cursor_key.as_str()),
			)
			.await?
		{
			check_row_format_version(stored_format_version)?;
			if last_seq < 0 {
				return Err(ParanoidError::invalid_state(format!(
					"stored topic cursor {last_seq} is negative"
				)));
			}
			return Ok((last_seq, now_micros));
		}

		// Cursor does not exist yet; initialize at 0 so concurrent first readers serialize on FOR UPDATE.
		let insert_sql = audited_sql!(
			"INSERT INTO {table} (domain, key, format_version, value, updated_at) \
			 VALUES ( \
				{domain}, \
				$1::pg_catalog.text COLLATE pg_catalog.\"C\", \
				{format_version}, \
				0::pg_catalog.int8, \
				{clock} \
			 ) \
			 ON CONFLICT (domain, key) DO NOTHING \
			 RETURNING updated_at",
			table = &layout.counters,
			domain = &domain,
			clock = &PgStatementMicrosSql,
			format_version = &format_version,
		);
		if let Some(now_micros) = tx
			.fetch_optional_scalar(
				c::TOPIC_CURSOR_LABEL,
				owned_portable_query(insert_sql).bind_validated(cursor_key.as_str()),
			)
			.await?
		{
			return Ok((0, now_micros));
		}
	}
}

async fn update_locked_cursor_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	topic_key: &TopicKey,
	sub_key: &SubscriptionKey,
	last_sequence: i64,
	now_micros: i64,
) -> Result<(), ParanoidError> {
	let format_version = write_format_version();
	let domain = c::COUNTER_DOMAIN_TOPIC_CURSOR;
	let cursor_key = topic_cursor_counter_key(topic_key.as_str(), sub_key.as_str());
	let sql = audited_sql!(
		"UPDATE {table} \
		 SET format_version = {format_version}, value = $2, updated_at = $3 \
		 WHERE domain OPERATOR(pg_catalog.=) {domain} \
		   AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\"",
		table = &layout.counters,
		domain = &domain,
		format_version = &format_version,
	);
	tx.exec(
		c::TOPIC_CURSOR_LABEL,
		owned_portable_query(sql)
			.bind_validated(cursor_key.as_str())
			.bind_validated(last_sequence)
			.bind_validated(now_micros),
	)
	.await
	.map_err(ParanoidError::from_database_error)?;
	Ok(())
}

fn validate_cursor_sequence(sequence: i64) -> Result<(), ParanoidError> {
	if sequence < 0 {
		return Err(ParanoidError::invalid_input(
			"sequence",
			format!("topic cursor sequence {sequence} must be non-negative"),
		));
	}
	Ok(())
}

fn decode_error(label: &'static str, sql: &str, error: crate::db::DriverError) -> ParanoidError {
	ParanoidError::database(DatabaseError::for_statement(label, sql, error))
}
