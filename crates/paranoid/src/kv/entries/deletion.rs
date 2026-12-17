//! One logical cursor for selection deletion across storage generations.

use super::Entries;
use crate::contract::constants as c;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::bytea::Bytea;
use crate::db::{AuditedSqlBuilder, Tx, Write, owned_portable_query};
use crate::error::ParanoidError;
use crate::installation::format_fence::check_row_format_version;
use crate::installation::mode::RuntimeMode;
use crate::kv::raw::model::types::{DeleteBound, DeleteCursor};
use crate::kv::scan::{append_prefix_bounds, exclude_native_locks};
use crate::kv::{
	RecordDeleteBatchRequest, RecordDeleteBatchResult, RecordDeleteContention, RecordDeleteKind,
	RecordKey, StateTimestampMicros,
};

type StepRow = (i64, Option<Bytea>, Option<i64>, Option<i16>, bool, bool);

impl Entries {
	pub(super) async fn delete_step(
		&self,
		tx: &mut Tx<'_, Write>,
		request: &RecordDeleteBatchRequest,
	) -> Result<RecordDeleteBatchResult, ParanoidError> {
		let context = self.record_context();
		if request
			.cursor
			.as_ref()
			.is_some_and(|cursor| cursor.context != context)
		{
			return Err(ParanoidError::invalid_input(
				"cursor",
				"deletion cursor belongs to a different installation or record scope",
			));
		}
		let v1 = self.uses_v1(tx)?;
		let migrating = self.has_legacy_scope() && tx.storage_mode() == RuntimeMode::V2Migrating;
		let legacy = v1 || migrating;
		let after = request.cursor.as_ref().map(|cursor| &cursor.position);
		let (table, namespace) = if legacy {
			self.v1_target()
		} else {
			(&self.ctx.layout.kv, self.namespace_bytes())
		};
		let expired = request.kind() == RecordDeleteKind::Expired;
		let indexed_expiry = expired && request.selection().prefix().is_none();
		let order = if indexed_expiry {
			"expires_at USING OPERATOR(pg_catalog.<), key USING OPERATOR(pg_catalog.<)"
		} else {
			"key USING OPERATOR(pg_catalog.<)"
		};
		let mut sql = AuditedSqlBuilder::new();
		sql.push_text("WITH observation AS MATERIALIZED (SELECT ");
		if let Some(cursor) = &request.cursor
			&& expired
		{
			sql.push_text("LEAST(");
			sql.push_argument(&cursor.cutoff);
			sql.push_text(", ");
			sql.push_argument(&PgStatementMicrosSql);
			sql.push_text(")");
		} else {
			sql.push_argument(&PgStatementMicrosSql);
		}
		sql.push_text(" AS now_micros), probe AS MATERIALIZED (SELECT r.key, r.expires_at FROM ");
		if migrating {
			// Both arms use the same statement snapshot. A key moves atomically
			// from V1 to V2 and occupies one position in this ordered stream.
			sql.push_text("(SELECT l.key, l.expires_at FROM ");
			sql.push_argument(table);
			sql.push_text(" l WHERE l.namespace OPERATOR(pg_catalog.=) $1 AND l.body IS NOT NULL UNION ALL SELECT r.key, r.expires_at FROM ");
			sql.push_argument(&self.ctx.layout.kv);
			sql.push_text(" r WHERE r.domain OPERATOR(pg_catalog.=) ");
			sql.push_argument(&self.domain().as_i16());
			sql.push_text(" AND r.namespace OPERATOR(pg_catalog.=) ");
			sql.push_argument(self.namespace_bytes());
			exclude_native_locks(&mut sql);
			sql.push_text(") r WHERE TRUE");
		} else {
			sql.push_argument(table);
			sql.push_text(" r WHERE r.namespace OPERATOR(pg_catalog.=) $1");
			if legacy {
				sql.push_text(" AND r.body IS NOT NULL");
			} else if !indexed_expiry {
				exclude_native_locks(&mut sql);
			}
		}
		let mut param = 2;
		if !legacy {
			sql.push_text(" AND r.domain OPERATOR(pg_catalog.=) $2");
			param += 1;
		}
		let bounds = append_prefix_bounds(&mut sql, request.selection(), &mut param);
		if indexed_expiry {
			sql.push_text(" AND r.expires_at IS NOT NULL");
			if !legacy {
				// Keep this lower bound directly usable by the expiry index.
				sql.push_text(" AND r.expires_at OPERATOR(pg_catalog.>) ");
				sql.push_argument(&c::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT);
			}
			sql.push_text(
				" AND r.expires_at OPERATOR(pg_catalog.<=) (SELECT now_micros FROM observation)",
			);
		}
		match after {
			None => {}
			Some(DeleteBound::Key(_)) => {
				sql.push_text(" AND r.key OPERATOR(pg_catalog.>) ");
				sql.push_parameter(param);
				param += 1;
			}
			Some(DeleteBound::Expiry(..)) => {
				sql.push_text(" AND (r.expires_at,r.key) OPERATOR(pg_catalog.>) (");
				sql.push_parameter(param);
				sql.push_text(",");
				sql.push_parameter(param + 1);
				sql.push_text(")");
				param += 2;
			}
		}
		sql.push_text(" ORDER BY ");
		sql.push_text(order);
		sql.push_text(" LIMIT (");
		sql.push_parameter(param);
		sql.push_text("::pg_catalog.int8 OPERATOR(pg_catalog.+) 1)), candidates AS MATERIALIZED (SELECT * FROM probe ORDER BY ");
		sql.push_text(order);
		sql.push_text(" LIMIT ");
		sql.push_parameter(param);
		sql.push_text(
			"), locked AS MATERIALIZED (SELECT l.* FROM candidates p CROSS JOIN LATERAL (SELECT r.key, ",
		);
		sql.push_text(if legacy {
			"1::pg_catalog.int2"
		} else {
			"r.format_version"
		});
		sql.push_text(" AS format_version FROM ");
		sql.push_argument(table);
		sql.push_text(
			" r WHERE r.namespace OPERATOR(pg_catalog.=) $1 AND r.key OPERATOR(pg_catalog.=) p.key",
		);
		if legacy {
			sql.push_text(" AND r.body IS NOT NULL");
		} else {
			sql.push_text(" AND r.domain OPERATOR(pg_catalog.=) $2");
			exclude_native_locks(&mut sql);
		}
		if expired {
			sql.push_text(
				" AND r.expires_at OPERATOR(pg_catalog.<=) (SELECT now_micros FROM observation)",
			);
		}
		sql.push_text(" FOR UPDATE OF r");
		if request.contention() == RecordDeleteContention::SkipLocked {
			sql.push_text(" SKIP LOCKED");
		}
		sql.push_text(") l), deleted AS (DELETE FROM ");
		sql.push_argument(table);
		sql.push_text(" r USING locked l WHERE r.namespace OPERATOR(pg_catalog.=) $1 AND r.key OPERATOR(pg_catalog.=) l.key");
		if !legacy {
			sql.push_text(" AND r.domain OPERATOR(pg_catalog.=) $2");
		}
		sql.push_text(" AND NOT EXISTS (SELECT 1 FROM locked WHERE format_version OPERATOR(pg_catalog.<) 1 OR format_version OPERATOR(pg_catalog.>) ");
		sql.push_argument(&c::MAX_SUPPORTED_FORMAT_VERSION);
		sql.push_text(") RETURNING r.key) SELECT observation.now_micros,p.key,p.expires_at,l.format_version,d.key IS NOT NULL, EXISTS(SELECT 1 FROM probe OFFSET ");
		sql.push_parameter(param);
		sql.push_text(") FROM observation LEFT JOIN candidates p ON TRUE LEFT JOIN locked l ON l.key OPERATOR(pg_catalog.=) p.key LEFT JOIN deleted d ON d.key OPERATOR(pg_catalog.=) p.key ORDER BY ");
		if indexed_expiry {
			sql.push_text("p.expires_at USING OPERATOR(pg_catalog.<), ");
		}
		sql.push_text("p.key USING OPERATOR(pg_catalog.<)");
		let mut query = owned_portable_query(sql.finish()).bind_validated(namespace);
		if !legacy {
			query = query.bind_validated(self.domain().as_i16());
		}
		if let Some((lower, upper)) = bounds {
			query = query.bind_validated(lower);
			if let Some(upper) = upper {
				query = query.bind_validated(upper);
			}
		}
		if let Some(bound) = after {
			let key = match bound {
				DeleteBound::Key(key) => key,
				DeleteBound::Expiry(expiry, key) => {
					query = query.bind_validated(*expiry);
					key
				}
			};
			query = query.bind_validated(key.as_bytes());
		}
		let rows: Vec<StepRow> = tx
			.fetch_all_as(
				self.labels.delete_many,
				query.bind_validated(i64::from(request.limit().get())),
			)
			.await?;
		let (time, last, expiry, _, _, more) = rows
			.last()
			.ok_or_else(|| ParanoidError::invalid_state("deletion returned no observation"))?;
		let observed_at = StateTimestampMicros::new(*time);
		let examined = if last.is_some() { rows.len() } else { 0 };
		let position = if *more {
			let key = RecordKey::new(last.as_ref().expect("nonempty page").0.clone());
			let bound = if indexed_expiry {
				DeleteBound::Expiry(expiry.expect("expiry scan"), key)
			} else {
				DeleteBound::Key(key)
			};
			Some(bound)
		} else {
			None
		};
		let next = position.map(|position| {
			let mut next = request.clone();
			next.cursor = Some(DeleteCursor {
				context,
				position,
				cutoff: *time,
			});
			next
		});
		let mut deleted = Vec::new();
		let mut remaining = Vec::new();
		for (_, key, _, format_version, removed, _) in rows {
			if let Some(format_version) = format_version {
				check_row_format_version(format_version)?;
			}
			if removed {
				deleted.push(RecordKey::new(key.expect("deleted key").0));
			} else if migrating && let Some(key) = key {
				remaining.push(key.0);
			}
		}
		if !remaining.is_empty() {
			// A concurrent move can finish during the V1 lock wait. A fresh
			// snapshot sees its V2 destination. Restrict it to the original keys.
			self.delete_moved(tx, request, remaining, observed_at, &mut deleted)
				.await?;
		}
		if indexed_expiry || migrating {
			deleted.sort_unstable_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
		}
		Ok(RecordDeleteBatchResult {
			observed_at,
			deleted,
			examined,
			next,
		})
	}

	async fn delete_moved(
		&self,
		tx: &mut Tx<'_, Write>,
		request: &RecordDeleteBatchRequest,
		keys: Vec<Vec<u8>>,
		observed_at: StateTimestampMicros,
		deleted: &mut Vec<RecordKey>,
	) -> Result<(), ParanoidError> {
		let table = &self.ctx.layout.kv;
		let mut sql = AuditedSqlBuilder::new();
		sql.push_text("WITH locked AS MATERIALIZED (SELECT r.key, r.format_version FROM ");
		sql.push_argument(table);
		sql.push_text(
			" r WHERE r.domain OPERATOR(pg_catalog.=) $1 AND r.namespace OPERATOR(pg_catalog.=) $2 \
			 AND r.key OPERATOR(pg_catalog.=) ANY($3::pg_catalog.bytea[])",
		);
		exclude_native_locks(&mut sql);
		if request.kind() == RecordDeleteKind::Expired {
			sql.push_text(" AND r.expires_at OPERATOR(pg_catalog.<=) ");
			sql.push_argument(&observed_at.as_i64());
		}
		sql.push_text(" ORDER BY r.key USING OPERATOR(pg_catalog.<) FOR UPDATE OF r");
		if request.contention() == RecordDeleteContention::SkipLocked {
			sql.push_text(" SKIP LOCKED");
		}
		sql.push_text("), deleted AS (DELETE FROM ");
		sql.push_argument(table);
		sql.push_text(" r USING locked l WHERE r.domain OPERATOR(pg_catalog.=) $1 AND r.namespace OPERATOR(pg_catalog.=) $2 \
			AND r.key OPERATOR(pg_catalog.=) l.key AND NOT EXISTS (SELECT 1 FROM locked WHERE format_version OPERATOR(pg_catalog.<) 1 OR format_version OPERATOR(pg_catalog.>) ");
		sql.push_argument(&c::MAX_SUPPORTED_FORMAT_VERSION);
		sql.push_text(") RETURNING r.key) SELECT l.format_version,d.key FROM locked l LEFT JOIN deleted d ON d.key OPERATOR(pg_catalog.=) l.key");
		let rows: Vec<(i16, Option<Bytea>)> = tx
			.fetch_all_as(
				self.labels.delete_many,
				owned_portable_query(sql.finish())
					.bind_validated(self.domain().as_i16())
					.bind_validated(self.namespace_bytes())
					.bind_validated(keys),
			)
			.await?;
		for (format_version, key) in rows {
			check_row_format_version(format_version)?;
			if let Some(key) = key {
				deleted.push(RecordKey::new(key.0));
			}
		}
		Ok(())
	}
}
