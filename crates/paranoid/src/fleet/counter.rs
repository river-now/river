//! Distributed signed 64-bit counter backed directly by `paranoid_counters`.

use std::fmt;
use std::sync::Arc;

use crate::contract::constants as c;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::{AccessMode, Database, Read, Tx, Write, owned_portable_query};
use crate::error::ParanoidError;
use crate::fleet::CounterKey;
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::{PgLayout, V1LegacyLayout};
use crate::installation::mode::SharedRuntimeMode;
use crate::upgrade::from_v1::fleet::{
	fetch_counter_in_v1, increment_capped_in_v1, lazy_migrate_counter,
	read_v1_counter_if_migrating, set_counter_in_v1, subtract_i64_min_in_v1,
};

/// A conditional addition for [`PgCounter::increment_capped`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CappedIncrement {
	/// The signed amount to add.
	pub delta: i64,
	/// The largest permitted result, inclusive.
	pub cap: i64,
}

/// One distributed signed 64-bit counter backed by `paranoid_counters`.
#[derive(Clone)]
pub struct PgCounter {
	ctx: Arc<RuntimeContext>,
	key: CounterKey,
}

impl PgCounter {
	pub(crate) fn new(ctx: Arc<RuntimeContext>, key: CounterKey) -> Self {
		Self { ctx, key }
	}

	/// Returns the counter's key.
	pub fn key(&self) -> &CounterKey {
		&self.key
	}

	/// Reads the counter's value. An absent counter has value `0`.
	pub async fn fetch_value(&self, database: impl Database<Read>) -> Result<i64, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		fetch_counter_value_detached(
			database,
			&self.ctx.layout,
			&self.ctx.v1_layout,
			&self.ctx.mode,
			&self.key,
		)
		.await
	}

	/// Replaces the counter's value.
	pub async fn set_value(
		&self,
		database: impl Database<Write>,
		value: i64,
	) -> Result<(), ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let key = &self.key;
		let ctx = &self.ctx;
		ctx.write(database, c::COUNTER_SET_VALUE_LABEL, async |tx| {
			if set_counter_in_v1(tx, ctx, key.as_str(), value)
				.await?
				.is_some()
			{
				return Ok(());
			}
			lazy_migrate_counter(tx, ctx, key.as_str()).await?;
			set_counter_v2(tx, &ctx.layout, key, value).await
		})
		.await
	}

	/// Adds `delta` to the counter and returns the new value.
	///
	/// Fails with [`ParanoidErrorKind::Overflow`](crate::ParanoidErrorKind::Overflow) without
	/// modifying the counter if the result would leave the signed 64-bit integer range.
	pub async fn add(
		&self,
		database: impl Database<Write>,
		delta: i64,
	) -> Result<i64, ParanoidError> {
		self.add_with_label(database, delta, c::COUNTER_INCREMENT_LABEL)
			.await
	}

	/// Decrements the counter by `delta` and returns the new value.
	///
	/// Fails with [`ParanoidErrorKind::Overflow`](crate::ParanoidErrorKind::Overflow) without
	/// modifying the counter if the result would leave the signed 64-bit integer range.
	pub async fn decrement(
		&self,
		database: impl Database<Write>,
		delta: i64,
	) -> Result<i64, ParanoidError> {
		if let Some(negated) = delta.checked_neg() {
			return self
				.add_with_label(database, negated, c::COUNTER_DECREMENT_LABEL)
				.await;
		}
		// Subtracting i64::MIN adds 2^63, which fits in i64 only when the current value is negative.
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let key = &self.key;
		let ctx = &self.ctx;
		ctx.write(database, c::COUNTER_DECREMENT_LABEL, async |tx| {
			if let Some(stored) = subtract_i64_min_in_v1(tx, ctx, key.as_str()).await? {
				return Ok(stored);
			}
			lazy_migrate_counter(tx, ctx, key.as_str()).await?;
			subtract_i64_min_v2(tx, &ctx.layout, key).await
		})
		.await
	}

	/// Increments the counter by `delta` only when the resulting value is at most `cap`.
	///
	/// Returns `Ok(Some(new_value))` when the update applied, or `Ok(None)` when the current
	/// value plus `delta` would exceed `cap`, including any sum greater than `i64::MAX`.
	/// The stored value stays unchanged when the update is rejected. Fails with
	/// [`ParanoidErrorKind::Overflow`](crate::ParanoidErrorKind::Overflow) if a negative `delta`
	/// would underflow `i64::MIN`.
	pub async fn increment_capped(
		&self,
		database: impl Database<Write>,
		increment: CappedIncrement,
	) -> Result<Option<i64>, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		let label = c::COUNTER_INCREMENT_CAPPED_LABEL;
		self.ctx
			.write(database, label, async |tx| {
				self.increment_tx(tx, increment, label).await
			})
			.await
	}

	async fn add_with_label(
		&self,
		database: impl Database<Write>,
		delta: i64,
		label: &'static str,
	) -> Result<i64, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		self.ctx
			.write(database, label, async |tx| {
				self.increment_tx(
					tx,
					CappedIncrement {
						delta,
						cap: i64::MAX,
					},
					label,
				)
				.await?
				.ok_or_else(counter_overflow)
			})
			.await
	}
	async fn increment_tx(
		&self,
		tx: &mut Tx<'_, Write>,
		increment: CappedIncrement,
		label: &'static str,
	) -> Result<Option<i64>, ParanoidError> {
		if let Some(result) =
			increment_capped_in_v1(tx, &self.ctx, self.key.as_str(), increment, label).await?
		{
			return Ok(result);
		}
		lazy_migrate_counter(tx, &self.ctx, self.key.as_str()).await?;
		increment_capped_v2(tx, &self.ctx.layout, &self.key, increment, label).await
	}
}

impl fmt::Debug for PgCounter {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("PgCounter")
			.field("key", &self.key)
			.finish()
	}
}

/// Fetches a counter's value without a live runtime handle (used by `DetachedObserver`).
pub(crate) async fn fetch_counter_value_detached(
	database: impl Database<Read>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
	mode: &SharedRuntimeMode,
	key: &CounterKey,
) -> Result<i64, ParanoidError> {
	mode.read(
		database,
		c::COUNTER_FETCH_VALUE_LABEL,
		layout,
		v1_layout,
		async |tx| {
			if let Some(value) = fetch_counter_in_v1(tx, v1_layout, key.as_str()).await? {
				return Ok(value);
			}
			if let Some(value) = read_v1_counter_if_migrating(tx, v1_layout, key.as_str()).await? {
				return Ok(value);
			}
			Ok(
				read_counter_v2(tx, layout, key, c::COUNTER_FETCH_VALUE_LABEL)
					.await?
					.unwrap_or(0),
			)
		},
	)
	.await
}

async fn set_counter_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &CounterKey,
	value: i64,
) -> Result<(), ParanoidError> {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let domain = c::COUNTER_DOMAIN_COUNTER;
	let sql = audited_sql!(
		"WITH db_clock AS MATERIALIZED (SELECT {clock} AS now_micros), \
		 existing AS MATERIALIZED ( \
			SELECT format_version FROM {table} \
			WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ), \
		 upserted AS ( \
			INSERT INTO {table} AS tbl (domain, key, format_version, value, updated_at) \
			SELECT {domain}, $1::pg_catalog.text COLLATE pg_catalog.\"C\", {format_version}, $2, db_clock.now_micros \
			FROM db_clock \
			WHERE NOT EXISTS ( \
				SELECT 1 FROM existing \
				WHERE format_version OPERATOR(pg_catalog.<) 1 \
				   OR format_version OPERATOR(pg_catalog.>) {max_format_version} \
			) \
			ON CONFLICT (domain, key) DO UPDATE SET \
				format_version = EXCLUDED.format_version, \
				value = EXCLUDED.value, \
				updated_at = EXCLUDED.updated_at \
			WHERE tbl.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND tbl.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			RETURNING 1 AS did_write \
		 ) \
		 SELECT \
			(SELECT format_version FROM existing) AS existing_format_version, \
			EXISTS (SELECT 1 FROM upserted) AS wrote",
		table = &layout.counters,
		domain = &domain,
		clock = &PgStatementMicrosSql,
		format_version = &format_version,
		max_format_version = &max_format_version,
	);
	let (existing_format_version, wrote) = tx
		.fetch_one_as::<(Option<i16>, bool)>(
			c::COUNTER_SET_VALUE_LABEL,
			owned_portable_query(sql)
				.bind_validated(key.as_str())
				.bind_validated(value),
		)
		.await?;
	if let Some(found) = existing_format_version {
		check_row_format_version(found)?;
	}
	if wrote {
		return Ok(());
	}
	// Concurrent insert of a row with an unsupported format_version raced between `existing` and `INSERT`.
	let _ = read_counter_v2(tx, layout, key, c::COUNTER_SET_VALUE_LABEL).await?;
	Err(ParanoidError::fenced_by_newer_format_version())
}

async fn subtract_i64_min_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &CounterKey,
) -> Result<i64, ParanoidError> {
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let domain = c::COUNTER_DOMAIN_COUNTER;
	let i64_max = i64::MAX;
	let sql = audited_sql!(
		"WITH db_clock AS MATERIALIZED (SELECT {clock} AS now_micros), \
		 existing AS MATERIALIZED ( \
			SELECT format_version, value FROM {table} \
			WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ), \
		 updated AS ( \
			UPDATE {table} \
			SET \
				format_version = {format_version}, \
				value = (value OPERATOR(pg_catalog.+) {i64_max}) OPERATOR(pg_catalog.+) 1::pg_catalog.int8, \
				updated_at = (SELECT now_micros FROM db_clock) \
			WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
			  AND format_version OPERATOR(pg_catalog.>=) 1 \
			  AND format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND value OPERATOR(pg_catalog.<) 0::pg_catalog.int8 \
			RETURNING value \
		 ) \
		 SELECT \
			(SELECT format_version FROM existing) AS existing_format_version, \
			(SELECT value FROM existing) AS existing_value, \
			updated.value AS new_value \
		 FROM (SELECT 1) AS _one \
		 LEFT JOIN updated ON TRUE",
		table = &layout.counters,
		domain = &domain,
		clock = &PgStatementMicrosSql,
		format_version = &format_version,
		max_format_version = &max_format_version,
		i64_max = &i64_max,
	);
	let (existing_format_version, existing_value, new_value) = tx
		.fetch_one_as::<(Option<i16>, Option<i64>, Option<i64>)>(
			c::COUNTER_DECREMENT_LABEL,
			owned_portable_query(sql).bind_validated(key.as_str()),
		)
		.await?;
	if let Some(found) = existing_format_version {
		check_row_format_version(found)?;
	}
	if let Some(value) = new_value {
		return Ok(value);
	}
	if existing_value.unwrap_or(0) >= 0 {
		return Err(counter_overflow());
	}
	let _ = read_counter_v2(tx, layout, key, c::COUNTER_DECREMENT_LABEL).await?;
	Err(counter_overflow())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CappedAddBounds {
	can_insert_from_zero: bool,
	min_existing_no_overflow: i64,
	max_existing_under_cap: Option<i64>,
}

fn compute_capped_add_bounds(CappedIncrement { delta, cap }: CappedIncrement) -> CappedAddBounds {
	// Intersect [i64::MIN - delta, cap - delta] with the stored i64 range.
	// An upper bound below i64::MIN makes the entire interval empty.
	let upper = i128::from(cap) - i128::from(delta);
	CappedAddBounds {
		can_insert_from_zero: delta <= cap,
		min_existing_no_overflow: i64::MIN.saturating_sub(delta),
		max_existing_under_cap: i64::try_from(upper.min(i128::from(i64::MAX))).ok(),
	}
}

async fn increment_capped_v2(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	key: &CounterKey,
	increment: CappedIncrement,
	label: &'static str,
) -> Result<Option<i64>, ParanoidError> {
	let bounds = compute_capped_add_bounds(increment);
	let format_version = write_format_version();
	let max_format_version = c::MAX_SUPPORTED_FORMAT_VERSION;
	let domain = c::COUNTER_DOMAIN_COUNTER;
	let can_update = bounds.max_existing_under_cap.is_some();
	let max_existing = bounds.max_existing_under_cap.unwrap_or(i64::MIN);
	let sql = audited_sql!(
		"WITH db_clock AS MATERIALIZED (SELECT {clock} AS now_micros), \
		 existing AS MATERIALIZED ( \
			SELECT format_version, value FROM {table} \
			WHERE domain OPERATOR(pg_catalog.=) {domain} \
			  AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 ), \
		 upserted AS ( \
			INSERT INTO {table} AS tbl (domain, key, format_version, value, updated_at) \
			SELECT {domain}, $1::pg_catalog.text COLLATE pg_catalog.\"C\", {format_version}, $2, db_clock.now_micros \
			FROM db_clock \
			WHERE (EXISTS (SELECT 1 FROM existing) OR $3) \
			  AND NOT EXISTS ( \
				SELECT 1 FROM existing \
				WHERE format_version OPERATOR(pg_catalog.<) 1 \
				   OR format_version OPERATOR(pg_catalog.>) {max_format_version} \
			  ) \
			ON CONFLICT (domain, key) DO UPDATE SET \
				format_version = EXCLUDED.format_version, \
				value = tbl.value OPERATOR(pg_catalog.+) EXCLUDED.value, \
				updated_at = EXCLUDED.updated_at \
			WHERE $4 \
			  AND tbl.format_version OPERATOR(pg_catalog.>=) 1 \
			  AND tbl.format_version OPERATOR(pg_catalog.<=) {max_format_version} \
			  AND tbl.value OPERATOR(pg_catalog.>=) $5 \
			  AND tbl.value OPERATOR(pg_catalog.<=) $6 \
			RETURNING value \
		 ) \
		 SELECT \
			(SELECT format_version FROM existing) AS existing_format_version, \
			(SELECT value FROM existing) AS existing_value, \
			upserted.value AS new_value \
		 FROM (SELECT 1) AS _one \
		 LEFT JOIN upserted ON TRUE",
		table = &layout.counters,
		domain = &domain,
		clock = &PgStatementMicrosSql,
		format_version = &format_version,
		max_format_version = &max_format_version,
	);
	let (existing_format_version, existing_value, new_value) = tx
		.fetch_one_as::<(Option<i16>, Option<i64>, Option<i64>)>(
			label,
			owned_portable_query(sql)
				.bind_validated(key.as_str())
				.bind_validated(increment.delta)
				.bind_validated(bounds.can_insert_from_zero)
				.bind_validated(can_update)
				.bind_validated(bounds.min_existing_no_overflow)
				.bind_validated(max_existing),
		)
		.await?;
	if let Some(found) = existing_format_version {
		check_row_format_version(found)?;
	}
	if let Some(value) = new_value {
		return Ok(Some(value));
	}
	let snapshot_value = existing_value.unwrap_or(0);
	if snapshot_value < bounds.min_existing_no_overflow {
		return Err(counter_overflow());
	}
	if !can_update || snapshot_value > max_existing {
		return Ok(None);
	}
	// The statement snapshot permitted the write, yet `upserted` returned 0 rows: a concurrent
	// writer inserted or updated the row (possibly to an unsupported format_version, over cap, or
	// into i64 overflow/underflow). Re-read the committed row to classify accurately.
	let current_value = read_counter_v2(tx, layout, key, label).await?;
	if current_value.is_some_and(|v| v < bounds.min_existing_no_overflow) {
		return Err(counter_overflow());
	}
	Ok(None)
}

async fn read_counter_v2(
	tx: &mut Tx<'_, impl AccessMode>,
	layout: &PgLayout,
	key: &CounterKey,
	label: &'static str,
) -> Result<Option<i64>, ParanoidError> {
	let domain = c::COUNTER_DOMAIN_COUNTER;
	let sql = audited_sql!(
		"SELECT format_version, value FROM {table} \
		 WHERE domain OPERATOR(pg_catalog.=) {domain} \
		   AND key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\"",
		table = &layout.counters,
		domain = &domain,
	);
	let Some((format_version, value)) = tx
		.fetch_optional_as::<(i16, i64)>(
			label,
			owned_portable_query(sql).bind_validated(key.as_str()),
		)
		.await?
	else {
		return Ok(None);
	};
	check_row_format_version(format_version)?;
	Ok(Some(value))
}

fn counter_overflow() -> ParanoidError {
	ParanoidError::overflow("counter arithmetic would overflow the signed 64-bit integer range")
}
