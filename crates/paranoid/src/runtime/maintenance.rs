//! Resumable cleanup of expired data and invalidated cache entries.

use primitives_rs::id::time_sortable::SortableId;
use std::fmt;
use std::num::NonZeroU32;

use super::Paranoid;
use crate::contract::constants as c;
use crate::db::{Database, Write};
use crate::error::ParanoidError;
use crate::fleet::cache::cleanup::{CachePosition, reclaim_invalidated};
use crate::fleet::gates::cleanup::{GatePosition, reclaim};
use crate::installation::expiry::{ExpiryStep, expire_step, validate_limit};
use crate::installation::layout::check_relation_pair;
use crate::installation::mode::RuntimeMode;
use crate::machine::cleanup as machines;
use crate::mutation::cleanup as mutations;

/// A position in a cleanup pass for one installation.
#[derive(Clone)]
pub struct CleanupCursor {
	installation: SortableId,
	position: Position,
}

#[derive(Clone)]
enum Position {
	Expiry {
		cutoff_micros: i64,
		step: ExpiryStep,
	},
	Machines {
		cutoff_micros: i64,
		step: machines::Position,
		mutations: bool,
	},
	Mutations {
		cutoff_micros: i64,
		step: mutations::Position,
	},
	Gates(GatePosition),
	Invalidated(CachePosition),
}

impl fmt::Debug for CleanupCursor {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("CleanupCursor").finish_non_exhaustive()
	}
}

/// Results for one step. A pass can advance without deleting anything.
#[derive(Debug)]
#[must_use]
pub struct CleanupBatch {
	/// Number of candidates before Paranoid checks locks.
	pub examined: u32,
	/// Number of rows that this step deleted.
	pub deleted: u32,
	/// Pass this cursor to the next call until it returns no continuation.
	pub continuation: Option<CleanupCursor>,
}

impl Paranoid {
	/// Removes expired records, mutation windows and receipts, machine checkpoints, signal receipts and topic events, fully replenished rate
	/// buckets, expired leases and permits, abandoned circuit outcomes, obsolete gate versions,
	/// and cache entries that whole-cache invalidation made stale,
	/// including entries without an expiry. During V1 coexistence, only
	/// core raw records, gate versions, settlements and rate buckets participate. V1 cache entries
	/// become eligible after migration. Paranoid preserves completed Once records, live claims,
	/// active gate configurations, open circuits and failure streaks, stream positions and queue history.
	///
	/// When cleanup first observes a committed terminal machine or operation,
	/// it starts the retention interval. A later pass can remove the result
	/// after that interval expires and all reservations end.
	///
	/// Start with no cursor. Each call examines at most the requested number
	/// of candidates. A version conversion may update activity before retiring a policy. The limit cannot exceed [`crate::kv::MAX_DELETE_BATCH_SIZE`].
	/// Use a pool to release locks after each step.
	/// Each step takes a fresh snapshot and skips locked rows. Expiry checks
	/// use the initial database time as an upper bound. Invalidation checks
	/// visit one cache per step and use the epoch that Paranoid first observed
	/// for that cache as an upper bound. Start another pass to revisit skipped
	/// rows and concurrent changes.
	pub async fn cleanup(
		&self,
		database: impl Database<Write>,
		limit: NonZeroU32,
		after: Option<&CleanupCursor>,
	) -> Result<CleanupBatch, ParanoidError> {
		let ctx = &self.ctx;
		let _work = ctx.lifecycle.enter_database_work(&database)?;
		if after.is_some_and(|cursor| cursor.installation != ctx.installation_id) {
			return Err(ParanoidError::invalid_input(
				"after",
				"cleanup cursor belongs to another installation",
			));
		}
		validate_limit(limit)?;
		let label = c::CLEANUP_LABEL;
		ctx.write(database, label, async |tx| {
			let mode = tx.storage_mode();
			let continuation = |position| CleanupCursor {
				installation: ctx.installation_id,
				position,
			};
			let (step, cutoff_micros) = match after.map(|cursor| &cursor.position) {
				Some(Position::Machines {
					cutoff_micros,
					step,
					mutations,
				}) => {
					let batch = machines::reclaim(tx, ctx, step, *cutoff_micros, limit).await?;
					return Ok(CleanupBatch {
						examined: batch.examined,
						deleted: batch.deleted,
						continuation: Some(continuation(match batch.next {
							Some(step) => Position::Machines {
								cutoff_micros: *cutoff_micros,
								step,
								mutations: *mutations,
							},
							None if *mutations => Position::Mutations {
								cutoff_micros: *cutoff_micros,
								step: mutations::Position::first(),
							},
							None => Position::Gates(GatePosition::Settlements(None)),
						})),
					});
				}
				Some(Position::Mutations {
					cutoff_micros,
					step,
				}) => {
					let batch = mutations::reclaim(tx, ctx, step, *cutoff_micros, limit).await?;
					return Ok(CleanupBatch {
						examined: batch.examined,
						deleted: batch.deleted,
						continuation: Some(continuation(match batch.next {
							Some(step) => Position::Mutations {
								cutoff_micros: *cutoff_micros,
								step,
							},
							None => Position::Gates(GatePosition::Settlements(None)),
						})),
					});
				}
				Some(Position::Gates(position)) => {
					let batch = reclaim(tx, &ctx.layout, position, limit).await?;
					return Ok(CleanupBatch {
						examined: batch.examined,
						deleted: batch.deleted,
						continuation: match batch.next {
							Some(position) => Some(continuation(Position::Gates(position))),
							None if mode == RuntimeMode::V1Coexisting => None,
							None => Some(continuation(Position::Invalidated(CachePosition::First))),
						},
					});
				}
				Some(Position::Invalidated(position)) => {
					let batch = reclaim_invalidated(tx, &ctx.layout, position, limit).await?;
					return Ok(CleanupBatch {
						examined: batch.examined,
						deleted: batch.deleted,
						continuation: batch
							.next
							.map(|next| continuation(Position::Invalidated(next))),
					});
				}
				Some(Position::Expiry {
					step,
					cutoff_micros,
				}) => (step, Some(*cutoff_micros)),
				None => (&ExpiryStep::Legacy(None), None),
			};
			let step = match step {
				ExpiryStep::Legacy(_) if mode == RuntimeMode::V2Native => {
					&ExpiryStep::Records(None)
				}
				_ => step,
			};
			let window = expire_step(tx, ctx, step, limit, cutoff_micros).await?;
			let next = window.last.or_else(|| match step {
				ExpiryStep::Legacy(_) if mode == RuntimeMode::V1Coexisting => {
					Some(ExpiryStep::Buckets(None))
				}
				ExpiryStep::Legacy(_) => Some(ExpiryStep::Records(None)),
				ExpiryStep::Records(_) => Some(ExpiryStep::Events(None)),
				ExpiryStep::Events(_) => Some(ExpiryStep::Buckets(None)),
				ExpiryStep::Buckets(_) if mode == RuntimeMode::V1Coexisting => None,
				ExpiryStep::Buckets(_) => Some(ExpiryStep::Leases(None)),
				ExpiryStep::Leases(_) => Some(ExpiryStep::Permits(None)),
				ExpiryStep::Permits(_) => None,
			});
			Ok(CleanupBatch {
				examined: window.examined,
				deleted: window.deleted,
				continuation: match next {
					Some(step) => Some(continuation(Position::Expiry {
						step,
						cutoff_micros: window.cutoff_micros,
					})),
					None if mode == RuntimeMode::V2Native => {
						let (machines, mutations) = check_relation_pair(
							tx,
							[&machines::protocol(ctx), &mutations::protocol(ctx)],
						)
						.await?;
						Some(continuation(if machines {
							Position::Machines {
								cutoff_micros: window.cutoff_micros,
								step: machines::Position::first(),
								mutations,
							}
						} else if mutations {
							Position::Mutations {
								cutoff_micros: window.cutoff_micros,
								step: mutations::Position::first(),
							}
						} else {
							Position::Gates(GatePosition::Settlements(None))
						}))
					}
					None => Some(continuation(Position::Gates(GatePosition::Settlements(
						None,
					)))),
				},
			})
		})
		.await
	}
}
