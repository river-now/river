//! Unified snapshot scan and bounded batch-deletion helpers shared across Raw KV and Documents.

use crate::db::PgRow;

use super::entries::Entries;
use crate::contract::constants as c;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::bytea::Bytea;
use crate::db::{
	AccessMode, AuditedSqlBuilder, PgQualifiedTableName, PortableQuery, Tx, owned_portable_query,
};
use crate::error::ParanoidError;
use crate::installation::mode::RuntimeMode;
use crate::kv::{RecordKeySelection, RecordPageRequest, RecordPageVisibility};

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

pub(super) struct CountRow {
	pub live_count: i64,
	pub min_format_version: Option<i16>,
	pub max_format_version: Option<i16>,
	pub observed_at_micros: i64,
	pub has_expired_records: bool,
	pub first_live_expiry_micros: Option<i64>,
}

impl crate::db::FromRow for CountRow {
	fn from_row(row: &PgRow) -> Result<Self, crate::db::DriverError> {
		Ok(Self {
			live_count: row.try_get(0)?,
			min_format_version: row.try_get(1)?,
			max_format_version: row.try_get(2)?,
			observed_at_micros: row.try_get(3)?,
			has_expired_records: row.try_get(4)?,
			first_live_expiry_micros: row.try_get(5)?,
		})
	}
}

#[derive(Clone, Copy)]
pub(super) enum ScanProjection {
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
	pub schema_version: Option<i32>,
}

impl crate::db::FromRow for PageRow {
	fn from_row(row: &PgRow) -> Result<Self, crate::db::DriverError> {
		Ok(Self {
			key: row.try_get(0)?,
			format_version: row.try_get(1)?,
			body: row.try_get(2)?,
			expires_at: row.try_get(3)?,
			updated_at: row.try_get(4)?,
			observed_at: row.try_get(5)?,
			visible: row.try_get(6)?,
			excess_record_size: row.try_get(7)?,
			schema_version: row.try_get(8)?,
		})
	}
}

impl<'a> ScanSource<'a> {
	pub(super) async fn for_entries(
		entries: &'a Entries,
		tx: &mut Tx<'_, impl AccessMode>,
	) -> Result<Self, ParanoidError> {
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
				observation.now_micros, \
				pg_catalog.bool_or(r.expires_at IS NOT NULL AND r.expires_at OPERATOR(pg_catalog.<=) observation.now_micros), \
				pg_catalog.min(r.expires_at) FILTER (WHERE r.expires_at OPERATOR(pg_catalog.>) observation.now_micros) \
			 FROM observation \
			 LEFT JOIN ",
		);
		self.push_relation(&mut sql, ScanProjection::Keys);
		sql.push_text(
			" r ON r.domain OPERATOR(pg_catalog.=) $1 AND r.namespace OPERATOR(pg_catalog.=) $2",
		);
		let mut next_param = self.next_param();
		let prefix_bounds = append_prefix_bounds(&mut sql, selection, &mut next_param);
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
		projection: ScanProjection,
	) -> PortableQuery {
		let mut sql = AuditedSqlBuilder::new();
		sql.push_text("WITH observation AS MATERIALIZED (SELECT ");
		sql.push_argument(&PgStatementMicrosSql);
		sql.push_text(
			" AS now_micros), candidates AS (SELECT r.key, r.format_version, r.schema_version, ",
		);
		if matches!(projection, ScanProjection::Values) {
			sql.push_text("r.body, ");
		}
		// Expired values count against the scan limit even when hidden.
		// Absent-key locks are excluded from the relation itself.
		sql.push_text("r.expires_at, r.updated_at, ");
		match request.visibility() {
			RecordPageVisibility::Live => sql.push_text(
				"(r.expires_at IS NULL OR r.expires_at OPERATOR(pg_catalog.>) observation.now_micros)",
			),
			RecordPageVisibility::AllValued => sql.push_text("TRUE"),
		}
		sql.push_text(" AS visible FROM observation CROSS JOIN ");
		self.push_relation(&mut sql, projection);
		sql.push_text(
			" r WHERE r.domain OPERATOR(pg_catalog.=) $1 AND r.namespace OPERATOR(pg_catalog.=) $2",
		);
		let mut next_param = self.next_param();
		let prefix_bounds = append_prefix_bounds(&mut sql, request.selection(), &mut next_param);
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
		if matches!(projection, ScanProjection::Values) {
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
			ScanProjection::Keys => sql.push_text("NULL::pg_catalog.bytea"),
			ScanProjection::Values => sql.push_text(
				"CASE WHEN p.visible AND p.total OPERATOR(pg_catalog.<=) b.maximum THEN p.body END",
			),
		}
		sql.push_text(
			", p.expires_at, p.updated_at, observation.now_micros, COALESCE(p.visible, FALSE), \
			 CASE WHEN p.total OPERATOR(pg_catalog.>) b.maximum THEN p.payload_size END, p.schema_version \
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

	pub(super) fn push_relation(&self, sql: &mut AuditedSqlBuilder, projection: ScanProjection) {
		sql.push_text("(");
		match self.tables {
			Tables::Native(table) => push_native_rows(sql, table, projection),
			Tables::Legacy(table) => push_legacy_rows(sql, table, projection, 2),
			Tables::Migrating { native, legacy, .. } => {
				push_native_rows(sql, native, projection);
				sql.push_text(" UNION ALL ");
				push_legacy_rows(sql, legacy, projection, 3);
				sql.push_text(" AND NOT EXISTS (SELECT 1 FROM ");
				sql.push_argument(native);
				sql.push_text(
					" n WHERE n.domain OPERATOR(pg_catalog.=) $1 \
					 AND n.namespace OPERATOR(pg_catalog.=) $2 \
					 AND n.key OPERATOR(pg_catalog.=) l.key)",
				);
			}
		}
		sql.push_text(")");
	}
}

fn push_native_rows(
	sql: &mut AuditedSqlBuilder,
	table: &PgQualifiedTableName,
	projection: ScanProjection,
) {
	sql.push_text("SELECT r.domain, r.namespace, r.key, r.format_version, r.schema_version, ");
	if matches!(projection, ScanProjection::Values) {
		sql.push_text("r.body, ");
	}
	sql.push_text("r.expires_at, r.updated_at FROM ");
	sql.push_argument(table);
	sql.push_text(
		" r WHERE r.domain OPERATOR(pg_catalog.=) $1 AND r.namespace OPERATOR(pg_catalog.=) $2",
	);
	exclude_native_locks(sql);
}

fn push_legacy_rows(
	sql: &mut AuditedSqlBuilder,
	table: &PgQualifiedTableName,
	projection: ScanProjection,
	namespace_parameter: usize,
) {
	sql.push_text(
		"SELECT $1::pg_catalog.int2 AS domain, $2::pg_catalog.bytea AS namespace, l.key, \
		 1::pg_catalog.int2 AS format_version, NULL::pg_catalog.int4 AS schema_version, ",
	);
	if matches!(projection, ScanProjection::Values) {
		sql.push_text("l.body, ");
	}
	sql.push_text("l.expires_at, l.updated_at FROM ");
	sql.push_argument(table);
	sql.push_text(" l WHERE l.namespace OPERATOR(pg_catalog.=) ");
	sql.push_parameter(namespace_parameter);
	// V1 represents an absent-key lock with NULL. Checking nullness does
	// not fetch the stored payload, even for a large out-of-line value.
	sql.push_text(" AND l.body IS NOT NULL");
}

pub(super) fn exclude_native_locks(sql: &mut AuditedSqlBuilder) {
	sql.push_text(" AND (r.expires_at IS NULL OR r.expires_at OPERATOR(pg_catalog.<>) ");
	sql.push_argument(&c::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT);
	sql.push_text(")");
}

pub(super) fn append_prefix_bounds<'a>(
	sql: &mut AuditedSqlBuilder,
	selection: &'a RecordKeySelection,
	next_param: &mut usize,
) -> Option<(&'a [u8], Option<Vec<u8>>)> {
	let prefix = selection.prefix()?;
	sql.push_text(" AND r.key OPERATOR(pg_catalog.>=) ");
	sql.push_parameter(*next_param);
	*next_param += 1;
	let upper = prefix.exclusive_upper_bound();
	if upper.is_some() {
		sql.push_text(" AND r.key OPERATOR(pg_catalog.<) ");
		sql.push_parameter(*next_param);
		*next_param += 1;
	}
	Some((prefix.as_bytes(), upper))
}
