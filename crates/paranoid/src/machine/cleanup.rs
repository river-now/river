//! Visit receipts before terminal owners. Cascading deletions can exceed
//! the caller's budget even for a single machine.
use super::*;
use crate::db::Tx;
use crate::db::audited_sql::{PgClockMicrosSql, PgStatementMicrosSql};

#[derive(Clone)]
pub(crate) enum Position {
	Receipts {
		after_consumed_until_micros: i64,
		after_seq: i64,
	},
	Terminals {
		after_retention_due_at_micros: i64,
		after_kind: Vec<u8>,
		after_id: Vec<u8>,
	},
	Readers {
		after: crate::installation::writer::ReaderPosition,
	},
}

impl Position {
	pub(crate) fn first() -> Self {
		Self::Receipts {
			after_consumed_until_micros: i64::MIN,
			after_seq: 0,
		}
	}
}

pub(crate) struct Batch {
	pub examined: u32,
	pub deleted: u32,
	pub next: Option<Position>,
}

pub(crate) fn protocol(ctx: &RuntimeContext) -> crate::db::PgQualifiedTableName {
	Storage::new(&ctx.layout).protocol
}

pub(crate) async fn reclaim(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	position: &Position,
	cutoff_micros: i64,
	limit: NonZeroU32,
) -> Result<Batch, ParanoidError> {
	let storage = Storage::new(&ctx.layout);
	storage.check_protocol(tx).await?;
	let label = c::MACHINE_CLEANUP_LABEL;
	let max = i64::from(limit.get());
	let (examined, deleted, next) = match position {
		Position::Receipts {
			after_consumed_until_micros,
			after_seq,
		} => {
			let sql = audited_sql!(
				"WITH page AS MATERIALIZED (SELECT ctid,consumed_until,seq FROM {inbox} \
				 WHERE consumed_until OPERATOR(pg_catalog.<=) LEAST($1,{clock}) \
				 AND (consumed_until,seq) OPERATOR(pg_catalog.>) ($2,$3) ORDER BY consumed_until,seq LIMIT $4), \
				 locked AS MATERIALIZED (SELECT i.ctid FROM {inbox} i JOIN page p ON i.ctid OPERATOR(pg_catalog.=) p.ctid FOR UPDATE OF i SKIP LOCKED), \
				 retired AS (DELETE FROM {inbox} AS i USING locked l WHERE i.ctid OPERATOR(pg_catalog.=) l.ctid RETURNING 1) \
				 SELECT (SELECT pg_catalog.count(*) FROM page),(SELECT pg_catalog.count(*) FROM retired),consumed_until,seq \
				 FROM page ORDER BY consumed_until DESC,seq DESC LIMIT 1",
				inbox = &storage.inbox,
				clock = &PgStatementMicrosSql,
			);
			let (examined, deleted, consumed_until_micros, seq) = tx
				.fetch_optional_as::<(i64, i64, i64, i64)>(
					label,
					owned_portable_query(sql)
						.bind_validated(cutoff_micros)
						.bind_validated(*after_consumed_until_micros)
						.bind_validated(*after_seq)
						.bind_validated(max),
				)
				.await?
				.unwrap_or_default();
			let next = if examined == max {
				Position::Receipts {
					after_consumed_until_micros: consumed_until_micros,
					after_seq: seq,
				}
			} else {
				Position::Terminals {
					after_retention_due_at_micros: i64::MIN,
					after_kind: Vec::new(),
					after_id: Vec::new(),
				}
			};
			(examined, deleted, Some(next))
		}
		Position::Terminals {
			after_retention_due_at_micros,
			after_kind,
			after_id,
		} => {
			// Only a different transaction can observe the committed result
			// and use the database clock to bound the commit time from above.
			// Start retention even for a reserved child so that releasing the
			// reservation cannot restart its timer.
			// Release standalone slots with the rows that occupied them. If an
			// admission holds the kind lock, a later pass can reclaim those rows.
			let sql = audited_sql!(
				"WITH page AS MATERIALIZED (SELECT ctid,retention_due_at,terminal_writer,kind,id FROM {machines} \
				 WHERE retention_due_at OPERATOR(pg_catalog.<=) LEAST($1,{clock}) \
				 AND (retention_due_at,kind,id) OPERATOR(pg_catalog.>) ($2,$3,$4) ORDER BY retention_due_at,kind,id LIMIT $5), \
				 observed AS MATERIALIZED (SELECT m.ctid FROM {machines} m JOIN page p ON m.ctid OPERATOR(pg_catalog.=) p.ctid \
				 WHERE p.terminal_writer OPERATOR(pg_catalog.<>) pg_catalog.pg_current_xact_id() FOR UPDATE OF m SKIP LOCKED), \
				 retained AS (UPDATE {machines} m SET terminal_writer=NULL,retention_due_at={observed_at} OPERATOR(pg_catalog.+) m.terminal_micros \
				 FROM observed o WHERE m.ctid OPERATOR(pg_catalog.=) o.ctid), \
				 available AS MATERIALIZED (SELECT k.kind FROM {kinds} k WHERE k.retained_operations IS NOT NULL \
				 AND EXISTS(SELECT 1 FROM page p WHERE p.terminal_writer IS NULL AND p.kind OPERATOR(pg_catalog.=) k.kind) FOR NO KEY UPDATE OF k SKIP LOCKED), \
				 locked AS MATERIALIZED (SELECT m.ctid FROM {machines} m JOIN page p ON m.ctid OPERATOR(pg_catalog.=) p.ctid \
				 JOIN {kinds} k ON k.kind OPERATOR(pg_catalog.=) m.kind WHERE p.terminal_writer IS NULL AND (k.retained_operations IS NULL OR \
				 EXISTS(SELECT 1 FROM available a WHERE a.kind OPERATOR(pg_catalog.=) m.kind)) \
				 AND NOT EXISTS(SELECT 1 FROM {inbox} i WHERE i.kind OPERATOR(pg_catalog.=) m.kind AND i.id OPERATOR(pg_catalog.=) m.id) \
				 AND NOT EXISTS(SELECT 1 FROM {attempts} a WHERE a.kind OPERATOR(pg_catalog.=) m.kind AND a.id OPERATOR(pg_catalog.=) m.id) \
				 AND (NOT m.retain_result OR NOT EXISTS(SELECT 1 FROM {machines} owner WHERE owner.kind OPERATOR(pg_catalog.=) m.parent_kind \
				 AND owner.id OPERATOR(pg_catalog.=) m.parent_id AND owner.generation OPERATOR(pg_catalog.=) m.parent_generation \
				 AND owner.retention_due_at IS NULL)) FOR UPDATE OF m SKIP LOCKED), \
				 retired AS (DELETE FROM {machines} m USING locked l WHERE m.ctid OPERATOR(pg_catalog.=) l.ctid RETURNING m.kind), \
				 released AS (UPDATE {kinds} k SET retained_operations=k.retained_operations OPERATOR(pg_catalog.-) counts.n \
				 FROM (SELECT kind,pg_catalog.count(*) AS n FROM retired GROUP BY kind) counts \
				 WHERE k.kind OPERATOR(pg_catalog.=) counts.kind AND k.retained_operations IS NOT NULL) \
				 SELECT (SELECT pg_catalog.count(*) FROM page),(SELECT pg_catalog.count(*) FROM retired),retention_due_at,kind,id \
				 FROM page ORDER BY retention_due_at DESC,kind DESC,id DESC LIMIT 1",
				kinds = &storage.kinds,
				machines = &storage.machines,
				inbox = &storage.inbox,
				attempts = &storage.attempts,
				clock = &PgStatementMicrosSql,
				observed_at = &PgClockMicrosSql,
			);
			let row = tx
				.fetch_optional_as::<(i64, i64, i64, Bytea, Bytea)>(
					label,
					owned_portable_query(sql)
						.bind_validated(cutoff_micros)
						.bind_validated(*after_retention_due_at_micros)
						.bind_validated(after_kind.as_slice())
						.bind_validated(after_id.as_slice())
						.bind_validated(max),
				)
				.await?;
			ctx.coherence.track_writes(tx, None);
			match row {
				Some((examined, deleted, retention_due_at_micros, Bytea(kind), Bytea(id)))
					if examined == max =>
				{
					(
						examined,
						deleted,
						Some(Position::Terminals {
							after_retention_due_at_micros: retention_due_at_micros,
							after_kind: kind,
							after_id: id,
						}),
					)
				}
				Some((examined, deleted, ..)) => {
					(examined, deleted, Some(Position::Readers { after: None }))
				}
				None => (0, 0, Some(Position::Readers { after: None })),
			}
		}
		Position::Readers { after } => {
			let (examined, deleted, next) = crate::installation::writer::reclaim_readers(
				tx,
				ctx,
				&storage.readers,
				label,
				max,
				after,
			)
			.await?;
			(
				examined,
				deleted,
				next.map(|position| Position::Readers {
					after: Some(position),
				}),
			)
		}
	};
	Ok(Batch {
		examined: examined as u32,
		deleted: deleted as u32,
		next,
	})
}
