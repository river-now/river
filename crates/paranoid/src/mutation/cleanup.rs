//! Retire windows before deleting evidence. The cursor never skips past a
//! partially collected window until its receipts have had a bounded pass.
use super::*;
use crate::db::PgQualifiedTableName;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::installation::writer::{ReaderPosition, reclaim_readers};

#[derive(Clone)]
pub(crate) enum Position {
	Windows {
		phase: Phase,
		after_deadline_micros: i64,
		after_window_id: i64,
	},
	Receipts {
		deadline_micros: i64,
		window_id: i64,
		after: Vec<u8>,
	},
	Readers(ReaderPosition),
}

#[derive(Clone, Copy)]
pub(crate) enum Phase {
	Open,
	Draining,
	Recovering,
	Expired,
}
impl Position {
	pub(crate) fn first() -> Self {
		Self::windows(Phase::Open)
	}
	fn windows(phase: Phase) -> Self {
		Self::Windows {
			phase,
			after_deadline_micros: i64::MIN,
			after_window_id: 0,
		}
	}
}
impl Phase {
	fn stored(self) -> i16 {
		match self {
			Self::Open => c::MUTATION_OPEN,
			Self::Draining => c::MUTATION_DRAINING,
			Self::Recovering => c::MUTATION_RECOVERING,
			Self::Expired => c::MUTATION_EXPIRED,
		}
	}
	fn next(self) -> Position {
		match self {
			Self::Open => Position::windows(Self::Draining),
			Self::Draining => Position::windows(Self::Recovering),
			Self::Recovering => Position::windows(Self::Expired),
			Self::Expired => Position::Readers(None),
		}
	}
}

pub(crate) struct Batch {
	pub examined: u32,
	pub deleted: u32,
	pub next: Option<Position>,
}
pub(crate) fn protocol(ctx: &RuntimeContext) -> PgQualifiedTableName {
	Storage::new(&ctx.layout).protocol
}

pub(crate) async fn reclaim(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	position: &Position,
	cutoff_micros: i64,
	limit: NonZeroU32,
) -> Result<Batch, ParanoidError> {
	let label = c::MUTATION_CLEANUP_LABEL;
	let storage = Storage::new(&ctx.layout);
	storage.check_protocol(tx, label).await?;
	let max = i64::from(limit.get());
	match position {
		Position::Readers(after) => {
			let (examined, deleted, next) =
				reclaim_readers(tx, ctx, &storage.readers, label, max, after).await?;
			Ok(Batch {
				examined: examined as u32,
				deleted: deleted as u32,
				next: next.map(|after| Position::Readers(Some(after))),
			})
		}
		Position::Windows {
			phase,
			after_deadline_micros,
			after_window_id,
		} => {
			// Transitions and receipt collection each get their own budget.
			// A single expired window may occupy many steps.
			let count = if matches!(phase, Phase::Expired) {
				1
			} else {
				max
			};
			let sql = audited_sql!(
				"SELECT deadline,id FROM {windows} WHERE phase OPERATOR(pg_catalog.=) $1 \
				AND (deadline,id) OPERATOR(pg_catalog.>) ($2,$3) \
				AND ($4 OR deadline OPERATOR(pg_catalog.<=) LEAST($5,{clock})) ORDER BY deadline,id LIMIT $6",
				windows = &storage.windows,
				clock = &PgStatementMicrosSql
			);
			let page = tx
				.fetch_all_as::<(i64, i64)>(
					label,
					owned_portable_query(sql)
						.bind_validated(phase.stored())
						.bind_validated(*after_deadline_micros)
						.bind_validated(*after_window_id)
						.bind_validated(matches!(phase, Phase::Expired | Phase::Draining))
						.bind_validated(cutoff_micros)
						.bind_validated(count),
				)
				.await?;
			let examined = page.len() as u32;
			let mut next = phase.next();
			for (deadline_micros, window_id) in page {
				next = Position::Windows {
					phase: *phase,
					after_deadline_micros: deadline_micros,
					after_window_id: window_id,
				};
				match phase {
					Phase::Draining => {
						storage.try_drain(tx, ctx, label, window_id).await?;
					}
					Phase::Expired => {
						next = Position::Receipts {
							deadline_micros,
							window_id,
							after: Vec::new(),
						}
					}
					Phase::Open | Phase::Recovering => {
						let sql = audited_sql!(
							"WITH locked AS MATERIALIZED (SELECT id FROM {windows} \
							WHERE id OPERATOR(pg_catalog.=) $1 AND phase OPERATOR(pg_catalog.=) $2 \
							AND deadline OPERATOR(pg_catalog.<=) LEAST($3,{clock}) FOR NO KEY UPDATE SKIP LOCKED) \
							UPDATE {windows} w SET phase=$4 FROM locked l WHERE l.id OPERATOR(pg_catalog.=) w.id",
							windows = &storage.windows,
							clock = &PgStatementMicrosSql
						);
						let target = if matches!(phase, Phase::Open) {
							c::MUTATION_DRAINING
						} else {
							c::MUTATION_EXPIRED
						};
						tx.exec(
							label,
							owned_portable_query(sql)
								.bind_validated(window_id)
								.bind_validated(phase.stored())
								.bind_validated(cutoff_micros)
								.bind_validated(target),
						)
						.await?;
					}
				}
			}
			Ok(Batch {
				examined,
				deleted: 0,
				next: Some(next),
			})
		}
		Position::Receipts {
			deadline_micros,
			window_id,
			after,
		} => {
			let next = Some(Position::Windows {
				phase: Phase::Expired,
				after_deadline_micros: *deadline_micros,
				after_window_id: *window_id,
			});
			// Serialize collectors. A reader checks the window and receipt in
			// one snapshot, so it cannot confuse collection with closure.
			let lock = audited_sql!(
				"SELECT 1 FROM {windows} WHERE id OPERATOR(pg_catalog.=) $1 AND phase OPERATOR(pg_catalog.=) {expired} FOR UPDATE SKIP LOCKED",
				windows = &storage.windows,
				expired = &c::MUTATION_EXPIRED
			);
			let locked = tx
				.fetch_optional_scalar::<i32>(
					label,
					owned_portable_query(lock).bind_validated(*window_id),
				)
				.await?;
			if locked.is_none() {
				return Ok(Batch {
					examined: 1,
					deleted: 0,
					next,
				});
			}
			let sql = audited_sql!(
				"WITH page AS MATERIALIZED (SELECT ctid,identity FROM {receipts} WHERE window_id OPERATOR(pg_catalog.=) $1 \
				AND identity OPERATOR(pg_catalog.>) $2 ORDER BY identity LIMIT $3), \
				locked AS MATERIALIZED (SELECT r.ctid FROM {receipts} r JOIN page p ON r.ctid OPERATOR(pg_catalog.=) p.ctid FOR UPDATE OF r SKIP LOCKED), \
				retired AS (DELETE FROM {receipts} r USING locked l WHERE r.ctid OPERATOR(pg_catalog.=) l.ctid RETURNING 1) \
				SELECT (SELECT pg_catalog.count(*) FROM page),(SELECT pg_catalog.count(*) FROM retired),identity FROM page ORDER BY identity DESC LIMIT 1",
				receipts = &storage.receipts
			);
			let page = tx
				.fetch_optional_as::<(i64, i64, Bytea)>(
					label,
					owned_portable_query(sql)
						.bind_validated(*window_id)
						.bind_validated(after.as_slice())
						.bind_validated(max),
				)
				.await?;
			if let Some((examined, deleted, Bytea(after))) = page {
				return Ok(Batch {
					examined: examined as u32,
					deleted: deleted as u32,
					next: Some(Position::Receipts {
						deadline_micros: *deadline_micros,
						window_id: *window_id,
						after,
					}),
				});
			}
			let sql = audited_sql!(
				"DELETE FROM {windows} WHERE id OPERATOR(pg_catalog.=) $1 AND phase OPERATOR(pg_catalog.=) {expired} \
				AND NOT EXISTS(SELECT 1 FROM {receipts} WHERE window_id OPERATOR(pg_catalog.=) $1)",
				windows = &storage.windows,
				receipts = &storage.receipts,
				expired = &c::MUTATION_EXPIRED
			);
			let deleted = tx
				.exec(label, owned_portable_query(sql).bind_validated(*window_id))
				.await?
				.rows_affected();
			Ok(Batch {
				examined: 1,
				deleted: deleted as u32,
				next,
			})
		}
	}
}
