//! Unified snapshot scan and bounded batch-deletion helpers shared across Raw KV and Documents.

use sqlx::Row;
use sqlx::postgres::PgRow;

use super::entries::Entries;
use crate::contract::constants as c;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::bytea::Bytea;
use crate::db::{
	AccessMode, AuditedSqlBuilder, PgQualifiedTableName, PortableQuery, Tx, owned_portable_query,
};
use crate::installation::mode::RuntimeMode;
use crate::kv::{RecordKeySelection, RecordPageRequest, RecordPageVisibility};
use crate::upgrade::from_v1::V1BridgeError;

enum Tables<'a> {
	Native(&'a PgQualifiedTableName),
	Legacy(&'a PgQualifiedTableName),
	Migrating {
		native: &'a PgQualifiedTableName,
		legacy: &'a PgQualifiedTableName,
		legacy_namespace: &'a [u8],
	},
}

pub(super) struct ScanSource<'a> {
	tables: Tables<'a>,
	pub(super) domain: i16,
	pub(super) namespace: Vec<u8>,
}

pub(super) type CountRow = (i64, Option<i16>, Option<i16>, i64);
pub(super) enum PageProjection {
	Keys,
	Values,
}

pub(super) struct PageRow {
	pub key: Option<Bytea>,
	pub format_version: Option<i16>,
	pub body: Option<Bytea>,
	pub expires_at: Option<i64>,
	pub updated_at: Option<i64>,
	pub observed_at: i64,
	pub visible: bool,
	pub excess_record_size: Option<i32>,
}

impl sqlx::FromRow<'_, PgRow> for PageRow {
	fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
		Ok(Self {
			key: row.try_get(0)?,
			format_version: row.try_get(1)?,
			body: row.try_get(2)?,
			expires_at: row.try_get(3)?,
			updated_at: row.try_get(4)?,
			observed_at: row.try_get(5)?,
			visible: row.try_get(6)?,
			excess_record_size: row.try_get(7)?,
		})
	}
}

impl<'a> ScanSource<'a> {
	pub(super) async fn for_entries(
		entries: &'a Entries,
		tx: &mut Tx<'_, impl AccessMode>,
	) -> Result<Self, V1BridgeError> {
		let ctx = &entries.ctx;
		let domain = entries.domain().as_i16();
		let (legacy, legacy_namespace) = entries.v1_target();
		if entries.uses_v1(tx)? {
			return Ok(Self {
				tables: Tables::Legacy(legacy),
				domain,
				namespace: legacy_namespace.to_vec(),
			});
		}
		let native = &ctx.layout.kv;
		let tables = if tx.storage_mode() == RuntimeMode::V2Migrating && entries.has_legacy_scope()
		{
			Tables::Migrating {
				native,
				legacy,
				legacy_namespace,
			}
		} else {
			Tables::Native(native)
		};
		Ok(Self {
			tables,
			domain,
			namespace: entries.namespace_bytes().to_vec(),
		})
	}

	pub(super) fn write_table(&self) -> &PgQualifiedTableName {
		match self.tables {
			Tables::Legacy(t) | Tables::Native(t) | Tables::Migrating { native: t, .. } => t,
		}
	}

	pub(super) fn legacy_bind(&self) -> Option<&[u8]> {
		match self.tables {
			Tables::Migrating {
				legacy_namespace, ..
			} => Some(legacy_namespace),
			_ => None,
		}
	}

	pub(super) fn next_param(&self) -> usize {
		if self.legacy_bind().is_some() { 4 } else { 3 }
	}

	pub(super) fn legacy_only(&self) -> bool {
		matches!(self.tables, Tables::Legacy(_))
	}

	pub(super) async fn count(
		&self,
		tx: &mut Tx<'_, impl AccessMode>,
		selection: &RecordKeySelection,
		label: &'static str,
	) -> Result<CountRow, crate::db::DatabaseError> {
		let mut sql = AuditedSqlBuilder::new();
		sql.push_text("WITH observation AS MATERIALIZED (SELECT ");
		sql.push_argument(&PgStatementMicrosSql);
		sql.push_text(
			" AS now_micros) \
			 SELECT \
				pg_catalog.count(*) FILTER (\
					WHERE r.format_version IS NOT NULL \
					  AND (r.expires_at IS NULL OR r.expires_at OPERATOR(pg_catalog.>) observation.now_micros)\
				)::pg_catalog.int8, \
				pg_catalog.min(r.format_version), \
				pg_catalog.max(r.format_version), \
				observation.now_micros \
			 FROM observation \
			 LEFT JOIN ",
		);
		self.push_relation(&mut sql);
		sql.push_text(
			" r ON r.domain OPERATOR(pg_catalog.=) $1 AND r.namespace OPERATOR(pg_catalog.=) $2",
		);
		let mut next_param = self.next_param();
		let prefix_bounds = append_prefix_bounds(&mut sql, "r", selection, &mut next_param);
		sql.push_text(" GROUP BY observation.now_micros");
		let finished = sql.finish();

		let mut query = owned_portable_query(finished)
			.bind_validated(self.domain)
			.bind_validated(self.namespace.as_slice());
		if let Some(namespace) = self.legacy_bind() {
			query = query.bind_validated(namespace);
		}
		if let Some((lower, upper)) = prefix_bounds {
			query = query.bind_validated(lower);
			if let Some(upper) = upper {
				query = query.bind_validated(upper);
			}
		}
		tx.fetch_one_as(label, query).await
	}

	pub(super) fn page_query(
		&self,
		request: &RecordPageRequest,
		projection: PageProjection,
	) -> PortableQuery {
		let mut sql = AuditedSqlBuilder::new();
		sql.push_text("WITH observation AS MATERIALIZED (SELECT ");
		sql.push_argument(&PgStatementMicrosSql);
		sql.push_text(" AS now_micros), candidates AS (SELECT r.key, r.format_version, ");
		if matches!(projection, PageProjection::Values) {
			sql.push_text("r.body, ");
		}
		// Visibility must not affect which keys count against the scan limit.
		sql.push_text("r.expires_at, r.updated_at, (r.expires_at IS NULL OR r.expires_at ");
		match request.visibility() {
			RecordPageVisibility::Live => {
				sql.push_text("OPERATOR(pg_catalog.>) observation.now_micros")
			}
			RecordPageVisibility::AllValued => {
				sql.push_text("OPERATOR(pg_catalog.<>) ");
				sql.push_argument(&c::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT);
			}
		}
		sql.push_text(") AS visible FROM observation CROSS JOIN ");
		self.push_relation(&mut sql);
		sql.push_text(
			" r WHERE r.domain OPERATOR(pg_catalog.=) $1 AND r.namespace OPERATOR(pg_catalog.=) $2",
		);
		let mut next_param = self.next_param();
		let prefix_bounds =
			append_prefix_bounds(&mut sql, "r", request.selection(), &mut next_param);
		if request.after_key().is_some() {
			sql.push_text(" AND r.key OPERATOR(pg_catalog.>) ");
			sql.push_parameter(next_param);
			next_param += 1;
		}
		sql.push_text(" ORDER BY r.key USING OPERATOR(pg_catalog.<) LIMIT ");
		sql.push_parameter(next_param);
		// The running total includes only visible payloads. Keep the first
		// over-budget row as a size marker without transferring its key or body.
		sql.push_text(
			"), sized AS (SELECT c.*, CASE WHEN c.visible THEN pg_catalog.octet_length(c.key)",
		);
		if matches!(projection, PageProjection::Values) {
			sql.push_text(" OPERATOR(pg_catalog.+) COALESCE(pg_catalog.octet_length(c.body), 0)");
		}
		sql.push_text(
			" ELSE 0 END AS payload_size \
			 FROM candidates c), ranked AS (SELECT s.*, pg_catalog.sum(s.payload_size) OVER (\
			 ORDER BY s.key USING OPERATOR(pg_catalog.<) ROWS UNBOUNDED PRECEDING) AS total FROM sized s), \
			 budget AS (SELECT ",
		);
		sql.push_parameter(next_param + 1);
		sql.push_text(
			"::pg_catalog.int8 AS maximum) \
			 SELECT CASE WHEN p.total OPERATOR(pg_catalog.<=) b.maximum THEN p.key END, p.format_version, ",
		);
		match projection {
			PageProjection::Keys => sql.push_text("NULL::pg_catalog.bytea"),
			PageProjection::Values => sql.push_text(
				"CASE WHEN p.visible AND p.total OPERATOR(pg_catalog.<=) b.maximum THEN p.body END",
			),
		}
		sql.push_text(
			", p.expires_at, p.updated_at, observation.now_micros, COALESCE(p.visible, FALSE), \
			 CASE WHEN p.total OPERATOR(pg_catalog.>) b.maximum THEN p.payload_size END \
			 FROM observation CROSS JOIN budget b LEFT JOIN ranked p \
			 ON p.total OPERATOR(pg_catalog.-) p.payload_size OPERATOR(pg_catalog.<=) b.maximum \
			 ORDER BY p.key USING OPERATOR(pg_catalog.<)",
		);
		let finished = sql.finish();

		let mut query = owned_portable_query(finished)
			.bind_validated(self.domain)
			.bind_validated(self.namespace.as_slice());
		if let Some(namespace) = self.legacy_bind() {
			query = query.bind_validated(namespace);
		}
		if let Some((lower, upper)) = prefix_bounds {
			query = query.bind_validated(lower);
			if let Some(upper) = upper {
				query = query.bind_validated(upper);
			}
		}
		if let Some(after) = request.after_key() {
			query = query.bind_validated(after.as_bytes());
		}
		query
			.bind_validated(i64::from(request.limit().get()))
			.bind_validated(i64::try_from(request.max_payload_size()).unwrap_or(i64::MAX))
	}

	pub(super) fn push_relation(&self, sql: &mut AuditedSqlBuilder) {
		match self.tables {
			Tables::Native(table) => sql.push_argument(table),
			Tables::Legacy(table) => {
				sql.push_text(
					"(SELECT $1::pg_catalog.int2 AS domain, $2::pg_catalog.bytea AS namespace, \
					 key, 1::pg_catalog.int2 AS format_version, NULL::pg_catalog.int4 AS schema_version, \
					 body, expires_at, updated_at",
				);
				sql.push_text(" FROM ");
				sql.push_argument(table);
				sql.push_text(" WHERE namespace OPERATOR(pg_catalog.=) $2 AND body IS NOT NULL)");
			}
			Tables::Migrating { native, legacy, .. } => {
				sql.push_text(
					"(SELECT domain, namespace, key, format_version, schema_version, body, expires_at, updated_at",
				);
				sql.push_text(" FROM ");
				sql.push_argument(native);
				sql.push_text(
					" WHERE domain OPERATOR(pg_catalog.=) $1 AND namespace OPERATOR(pg_catalog.=) $2 \
					 UNION ALL \
					 SELECT $1::pg_catalog.int2 AS domain, $2::pg_catalog.bytea AS namespace, l.key, \
					        1::pg_catalog.int2 AS format_version, NULL::pg_catalog.int4 AS schema_version, \
					        l.body, l.expires_at, l.updated_at",
				);
				sql.push_text(" FROM ");
				sql.push_argument(legacy);
				sql.push_text(
					" l WHERE l.namespace OPERATOR(pg_catalog.=) $3 \
					  AND l.body IS NOT NULL \
					  AND NOT EXISTS (SELECT 1 FROM ",
				);
				sql.push_argument(native);
				sql.push_text(
					" n WHERE n.domain OPERATOR(pg_catalog.=) $1 \
					    AND n.namespace OPERATOR(pg_catalog.=) $2 \
					    AND n.key OPERATOR(pg_catalog.=) l.key))",
				);
			}
		}
	}
}

pub(super) fn append_prefix_bounds<'a>(
	sql: &mut AuditedSqlBuilder,
	alias: &'static str,
	selection: &'a RecordKeySelection,
	next_param: &mut usize,
) -> Option<(&'a [u8], Option<Vec<u8>>)> {
	let prefix = selection.prefix()?;
	sql.push_text(" AND ");
	sql.push_text(alias);
	sql.push_text(".key OPERATOR(pg_catalog.>=) ");
	sql.push_parameter(*next_param);
	*next_param += 1;
	let upper = prefix.exclusive_upper_bound();
	if upper.is_some() {
		sql.push_text(" AND ");
		sql.push_text(alias);
		sql.push_text(".key OPERATOR(pg_catalog.<) ");
		sql.push_parameter(*next_param);
		*next_param += 1;
	}
	Some((prefix.as_bytes(), upper))
}
