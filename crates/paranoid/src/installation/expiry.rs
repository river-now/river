//! Expiration scans for individual scopes and installation-wide passes.

use sqlx::Row;
use std::num::NonZeroU32;

use crate::contract::constants as c;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::bytea::Bytea;
use crate::db::{AuditedSqlBuilder, Tx, Write, owned_portable_query};
use crate::error::ParanoidError;
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::check_row_format_version;

/// Maximum number of candidates in one deletion or cleanup step.
pub const MAX_DELETE_BATCH_SIZE: u32 = 10_000;

#[derive(Clone)]
pub(crate) enum ExpiryStep {
	Legacy(Option<(i64, Vec<u8>)>),
	Records(Option<(i64, i16, Vec<u8>, Vec<u8>)>),
	Events(Option<(i64, String, i64)>),
	Buckets(Option<(i64, String, Vec<u8>)>),
}

pub(crate) enum ExpiryScope<'a> {
	Legacy,
	Records(i16, &'a [u8]),
	Events(&'a str),
	Buckets(&'a str),
}

pub(crate) fn validate_limit(limit: NonZeroU32) -> Result<(), ParanoidError> {
	if limit.get() > MAX_DELETE_BATCH_SIZE {
		return Err(ParanoidError::invalid_input(
			"limit",
			format!("cleanup candidate limit exceeds {MAX_DELETE_BATCH_SIZE}"),
		));
	}
	Ok(())
}

pub(crate) async fn expire_scoped(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	scope: ExpiryScope<'_>,
	limit: NonZeroU32,
	label: &'static str,
) -> Result<Window, ParanoidError> {
	validate_limit(limit)?;
	let source = match scope {
		ExpiryScope::Legacy => ExpirySource::Legacy,
		ExpiryScope::Records(domain, namespace) => ExpirySource::Records(Some((domain, namespace))),
		ExpiryScope::Events(key) => ExpirySource::Events(Some(key)),
		ExpiryScope::Buckets(group) => ExpirySource::Buckets(Some(group)),
	};
	expire(tx, ctx, source, limit, label, None, None).await
}

pub(crate) async fn expire_step(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	step: &ExpiryStep,
	limit: NonZeroU32,
	cutoff: Option<i64>,
) -> Result<Window, ParanoidError> {
	let source = match step {
		ExpiryStep::Legacy(_) => ExpirySource::Legacy,
		ExpiryStep::Records(_) => ExpirySource::Records(None),
		ExpiryStep::Events(_) => ExpirySource::Events(None),
		ExpiryStep::Buckets(_) => ExpirySource::Buckets(None),
	};

	expire(tx, ctx, source, limit, c::CLEANUP_LABEL, Some(step), cutoff).await
}

enum ExpirySource<'a> {
	Legacy,
	Records(Option<(i16, &'a [u8])>),
	Events(Option<&'a str>),
	Buckets(Option<&'a str>),
}

pub(crate) struct Window {
	pub(crate) cutoff: i64,
	pub(crate) examined: u32,
	pub(crate) deleted: u32,
	pub(crate) last: Option<ExpiryStep>,
}

async fn expire(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	source: ExpirySource<'_>,
	limit: NonZeroU32,
	label: &'static str,
	after: Option<&ExpiryStep>,
	cutoff: Option<i64>,
) -> Result<Window, ParanoidError> {
	let (table, columns, identity) = match source {
		ExpirySource::Legacy => (
			&ctx.v1_layout.core,
			"expires_at, namespace, key",
			"r.namespace OPERATOR(pg_catalog.=) p.namespace AND r.key OPERATOR(pg_catalog.=) p.key",
		),
		ExpirySource::Records(_) => (
			&ctx.layout.kv,
			"expires_at, domain, namespace, key",
			"r.domain OPERATOR(pg_catalog.=) p.domain AND r.namespace OPERATOR(pg_catalog.=) p.namespace AND r.key OPERATOR(pg_catalog.=) p.key",
		),
		ExpirySource::Events(_) => (
			&ctx.layout.topic_events,
			"expires_at, topic_key, sequence",
			"r.topic_key OPERATOR(pg_catalog.=) p.topic_key AND r.sequence OPERATOR(pg_catalog.=) p.sequence",
		),
		ExpirySource::Buckets(_) => (
			&ctx.layout.rate_limit_buckets,
			"expires_at, group_name, bucket_key",
			"r.group_name OPERATOR(pg_catalog.=) p.group_name AND r.bucket_key OPERATOR(pg_catalog.=) p.bucket_key",
		),
	};
	let mut sql = AuditedSqlBuilder::new();
	sql.push_text("WITH observation AS MATERIALIZED (SELECT ");
	if let Some(upper) = cutoff {
		sql.push_text("LEAST(");
		sql.push_argument(&upper);
		sql.push_text(",");
		sql.push_argument(&PgStatementMicrosSql);
		sql.push_text(")");
	} else {
		sql.push_argument(&PgStatementMicrosSql);
	}
	sql.push_text(" AS now_micros), candidates AS MATERIALIZED (SELECT ");
	sql.push_text(columns);
	sql.push_text(" FROM ");
	sql.push_argument(table);
	sql.push_text(
		" WHERE expires_at IS NOT NULL AND expires_at OPERATOR(pg_catalog.<=) (SELECT now_micros FROM observation)",
	);
	let limit_param = match source {
		ExpirySource::Legacy => {
			sql.push_text(" AND body IS NOT NULL AND namespace OPERATOR(pg_catalog.=) $1");
			2
		}
		ExpirySource::Records(scope) => {
			sql.push_text(" AND expires_at OPERATOR(pg_catalog.>) ");
			sql.push_argument(&c::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT);
			if scope.is_some() {
				sql.push_text(
					" AND domain OPERATOR(pg_catalog.=) $1 AND namespace OPERATOR(pg_catalog.=) $2",
				);
				3
			} else {
				sql.push_text(" AND domain OPERATOR(pg_catalog.=) ANY(ARRAY[");
				for (index, domain) in [
					c::KV_DOMAIN_CORE_RAW,
					c::KV_DOMAIN_NAMED_RAW,
					c::KV_DOMAIN_DOCUMENT,
					c::KV_DOMAIN_CACHE_ENTRY,
				]
				.iter()
				.enumerate()
				{
					if index > 0 {
						sql.push_text(",");
					}
					sql.push_argument(domain);
				}
				sql.push_text("])");
				1
			}
		}
		ExpirySource::Events(Some(_)) => {
			sql.push_text(" AND topic_key OPERATOR(pg_catalog.=) $1");
			2
		}
		ExpirySource::Buckets(Some(_)) => {
			sql.push_text(" AND group_name OPERATOR(pg_catalog.=) $1");
			2
		}
		_ => 1,
	};
	sql.push_text(match after {
		Some(ExpiryStep::Legacy(Some(_))) => " AND (expires_at,key) OPERATOR(pg_catalog.>) ($3,$4)",
		Some(ExpiryStep::Records(Some(_))) => {
			" AND (expires_at,domain,namespace,key) OPERATOR(pg_catalog.>) ($2,$3,$4,$5)"
		}
		Some(ExpiryStep::Events(Some(_))) => {
			" AND (expires_at,topic_key,sequence) OPERATOR(pg_catalog.>) ($2,$3,$4)"
		}
		Some(ExpiryStep::Buckets(Some(_))) => {
			" AND (expires_at,group_name,bucket_key) OPERATOR(pg_catalog.>) ($2,$3,$4)"
		}
		_ => "",
	});
	sql.push_text(" ORDER BY ");
	sql.push_text(if matches!(source, ExpirySource::Buckets(Some(_))) {
		"expires_at"
	} else {
		columns
	});
	sql.push_text(" LIMIT ");
	sql.push_parameter(limit_param);
	// Bound the window before SKIP LOCKED. Recheck the expiry on the locked
	// row because a concurrent refresh can commit after the statement starts.
	sql.push_text(
		"), locked AS MATERIALIZED (SELECT l.* FROM candidates p CROSS JOIN LATERAL (SELECT ",
	);
	sql.push_text(if matches!(source, ExpirySource::Legacy) {
		"1::pg_catalog.int2"
	} else {
		"r.format_version"
	});
	sql.push_text(" AS format_version, ");
	sql.push_text(columns);
	sql.push_text(" FROM ");
	sql.push_argument(table);
	sql.push_text(" r WHERE ");
	sql.push_text(identity);
	sql.push_text(" AND r.expires_at OPERATOR(pg_catalog.=) p.expires_at");
	if matches!(source, ExpirySource::Buckets(_)) {
		sql.push_text(
			" AND r.refilled_at OPERATOR(pg_catalog.<=) (SELECT now_micros FROM observation)",
		);
	}
	sql.push_text(" FOR UPDATE OF r SKIP LOCKED) l), deleted AS (DELETE FROM ");
	sql.push_argument(table);
	sql.push_text(" r USING locked p WHERE ");
	sql.push_text(identity);
	sql.push_text(" AND NOT EXISTS (SELECT 1 FROM locked WHERE format_version OPERATOR(pg_catalog.<) 1 OR format_version OPERATOR(pg_catalog.>) ");
	sql.push_argument(&c::MAX_SUPPORTED_FORMAT_VERSION);
	sql.push_text(
		") RETURNING 1) SELECT observation.now_micros, \
		(SELECT pg_catalog.count(*)::pg_catalog.int4 FROM candidates), \
		(SELECT pg_catalog.count(*)::pg_catalog.int4 FROM deleted), \
		(SELECT pg_catalog.min(format_version) FROM locked), \
		(SELECT pg_catalog.max(format_version) FROM locked)",
	);
	if after.is_some() {
		sql.push_text(", p.* FROM observation LEFT JOIN (SELECT * FROM candidates ORDER BY ");
		sql.push_text(match source {
			ExpirySource::Legacy => "expires_at DESC,key DESC",
			ExpirySource::Records(_) => "expires_at DESC,domain DESC,namespace DESC,key DESC",
			ExpirySource::Events(_) => "expires_at DESC,topic_key DESC,sequence DESC",
			ExpirySource::Buckets(_) => "expires_at DESC,group_name DESC,bucket_key DESC",
		});
		sql.push_text(" LIMIT 1) p ON TRUE");
	} else {
		sql.push_text(" FROM observation");
	}
	let mut query = owned_portable_query(sql.finish());
	query = match source {
		ExpirySource::Legacy => query.bind_validated(c::V1_NAMESPACE_RAW_KV),
		ExpirySource::Records(Some((domain, namespace))) => {
			query.bind_validated(domain).bind_validated(namespace)
		}
		ExpirySource::Events(Some(name)) | ExpirySource::Buckets(Some(name)) => {
			query.bind_validated(name)
		}
		_ => query,
	}
	.bind_validated(i64::from(limit.get()));
	query = match after {
		Some(ExpiryStep::Legacy(Some((time, key)))) => {
			query.bind_validated(*time).bind_validated(key.as_slice())
		}
		Some(ExpiryStep::Records(Some((time, domain, namespace, key)))) => query
			.bind_validated(*time)
			.bind_validated(*domain)
			.bind_validated(namespace.as_slice())
			.bind_validated(key.as_slice()),
		Some(ExpiryStep::Events(Some((time, name, seq)))) => query
			.bind_validated(*time)
			.bind_validated(name.as_str())
			.bind_validated(*seq),
		Some(ExpiryStep::Buckets(Some((time, name, key)))) => query
			.bind_validated(*time)
			.bind_validated(name.as_str())
			.bind_validated(key.as_slice()),
		_ => query,
	};
	let (window, min, max) = tx
		.fetch_one_mapped(label, query, |row| {
			let examined = row.try_get::<i32, _>(1)? as u32;
			let last = if after.is_some() && examined == limit.get() {
				let time = row.try_get(5)?;
				Some(match source {
					ExpirySource::Legacy => {
						ExpiryStep::Legacy(Some((time, row.try_get::<Bytea, _>(7)?.0)))
					}
					ExpirySource::Records(_) => ExpiryStep::Records(Some((
						time,
						row.try_get(6)?,
						row.try_get::<Bytea, _>(7)?.0,
						row.try_get::<Bytea, _>(8)?.0,
					))),
					ExpirySource::Events(_) => {
						ExpiryStep::Events(Some((time, row.try_get(6)?, row.try_get(7)?)))
					}
					ExpirySource::Buckets(_) => ExpiryStep::Buckets(Some((
						time,
						row.try_get(6)?,
						row.try_get::<Bytea, _>(7)?.0,
					))),
				})
			} else {
				None
			};
			Ok((
				Window {
					cutoff: row.try_get(0)?,
					examined,
					deleted: row.try_get::<i32, _>(2)? as u32,
					last,
				},
				row.try_get::<Option<i16>, _>(3)?,
				row.try_get::<Option<i16>, _>(4)?,
			))
		})
		.await?;
	for format_version in [min, max].into_iter().flatten() {
		check_row_format_version(format_version)?;
	}
	Ok(window)
}
