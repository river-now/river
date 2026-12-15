//! Reclaim old cache epochs without touching leases or advancing counters.

use std::num::NonZeroU32;

use crate::contract::constants as c;
use crate::db::bytea::Bytea;
use crate::db::{Tx, Write, owned_portable_query};
use crate::error::ParanoidError;
use crate::installation::format_fence::check_row_format_version;
use crate::installation::layout::PgLayout;

#[derive(Clone)]
pub(crate) enum CachePosition {
	First,
	After(String),
	Within {
		cache: String,
		cutoff: i64,
		epoch: i64,
		key: Vec<u8>,
	},
}

pub(crate) struct CacheWindow {
	pub(crate) examined: u32,
	pub(crate) deleted: u32,
	pub(crate) next: Option<CachePosition>,
}

pub(crate) async fn reclaim_invalidated(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	position: &CachePosition,
	limit: NonZeroU32,
) -> Result<CacheWindow, ParanoidError> {
	// Cache names are nonempty and stored epochs are nonnegative. A cursor
	// can outlive a rolled-back invalidation, so the stored counter must
	// authorize every deletion even when the cursor supplies an upper bound.
	let (cache, cutoff, epoch, key) = match position {
		CachePosition::First => ("", None, -1, &[][..]),
		CachePosition::After(cache) => (cache.as_str(), None, -1, &[][..]),
		CachePosition::Within {
			cache,
			cutoff,
			epoch,
			key,
		} => (cache.as_str(), Some(*cutoff), *epoch, key.as_slice()),
	};
	// Select one counter before probing its invalidated range. A publisher
	// can replace a candidate before we lock it. Recheck its epoch under
	// the lock and skip rows that another transaction still holds.
	let sql = audited_sql!(
		"WITH scope AS MATERIALIZED ( \
			SELECT key AS name, pg_catalog.convert_to(key, 'UTF8') AS namespace, format_version, \
				CASE WHEN key OPERATOR(pg_catalog.=) $1 THEN LEAST(value,$2) ELSE value END AS cutoff, \
				CASE WHEN key OPERATOR(pg_catalog.=) $1 THEN $3::pg_catalog.int8 ELSE -1 END AS lower_epoch \
			FROM {counters} WHERE domain OPERATOR(pg_catalog.=) {epochs} \
				AND key OPERATOR(pg_catalog.>=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
				AND ($2::pg_catalog.int8 IS NOT NULL OR key OPERATOR(pg_catalog.>) $1) \
			ORDER BY key LIMIT 1 \
		 ), candidates AS MATERIALIZED ( \
			SELECT namespace,epoch,key FROM {kv} WHERE domain OPERATOR(pg_catalog.=) {entries} \
				AND namespace OPERATOR(pg_catalog.=) (SELECT namespace FROM scope) \
				AND epoch OPERATOR(pg_catalog.<) (SELECT cutoff FROM scope) \
				AND (epoch,key) OPERATOR(pg_catalog.>) ((SELECT lower_epoch FROM scope),$4) \
			ORDER BY epoch,key LIMIT $5 \
		 ), locked AS MATERIALIZED ( \
			SELECT p.namespace,p.key,l.format_version FROM candidates p CROSS JOIN LATERAL ( \
				SELECT r.format_version FROM {kv} r \
				WHERE r.domain OPERATOR(pg_catalog.=) {entries} \
					AND r.namespace OPERATOR(pg_catalog.=) p.namespace \
					AND r.key OPERATOR(pg_catalog.=) p.key \
					AND r.epoch OPERATOR(pg_catalog.=) p.epoch \
				FOR UPDATE OF r SKIP LOCKED \
			) l \
		 ), unsupported AS MATERIALIZED ( \
			SELECT format_version FROM (SELECT format_version FROM scope UNION ALL SELECT format_version FROM locked) versions \
			WHERE format_version OPERATOR(pg_catalog.<) 1 OR format_version OPERATOR(pg_catalog.>) {max_format_version} LIMIT 1 \
		 ), deleted AS ( \
			DELETE FROM {kv} r USING locked p \
			WHERE r.domain OPERATOR(pg_catalog.=) {entries} \
				AND r.namespace OPERATOR(pg_catalog.=) p.namespace \
				AND r.key OPERATOR(pg_catalog.=) p.key \
				AND NOT EXISTS (SELECT 1 FROM unsupported) RETURNING 1 \
		 ) SELECT name,cutoff, \
			(SELECT pg_catalog.count(*)::pg_catalog.int4 FROM candidates), \
			(SELECT pg_catalog.count(*)::pg_catalog.int4 FROM deleted), \
			(SELECT format_version FROM unsupported),last_row.epoch,last_row.key \
		FROM scope LEFT JOIN (SELECT epoch,key FROM candidates ORDER BY epoch DESC,key DESC LIMIT 1) last_row ON TRUE",
		counters = &layout.counters,
		epochs = &c::COUNTER_DOMAIN_CACHE_EPOCH,
		kv = &layout.kv,
		entries = &c::KV_DOMAIN_CACHE_ENTRY,
		max_format_version = &c::MAX_SUPPORTED_FORMAT_VERSION,
	);
	type Row = (
		String,
		i64,
		i32,
		i32,
		Option<i16>,
		Option<i64>,
		Option<Bytea>,
	);
	let result: Option<Row> = tx
		.fetch_optional_as(
			c::CLEANUP_LABEL,
			owned_portable_query(sql)
				.bind_validated(cache)
				.bind_validated(cutoff)
				.bind_validated(epoch)
				.bind_validated(key)
				.bind_validated(i64::from(limit.get())),
		)
		.await?;
	let Some((cache, cutoff, examined, deleted, unsupported, epoch, key)) = result else {
		return Ok(CacheWindow {
			examined: 0,
			deleted: 0,
			next: None,
		});
	};
	if let Some(version) = unsupported {
		check_row_format_version(version)?;
	}
	let next = if examined as u32 == limit.get() {
		CachePosition::Within {
			cache,
			cutoff,
			epoch: epoch.expect("full cache window"),
			key: key.expect("full cache window").0,
		}
	} else {
		CachePosition::After(cache)
	};
	Ok(CacheWindow {
		examined: examined as u32,
		deleted: deleted as u32,
		next: Some(next),
	})
}
