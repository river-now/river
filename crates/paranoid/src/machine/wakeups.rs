//! Optional acceleration of the authoritative due scan. Never update a
//! waiter from a writer, or hold a page of locks during an application step.

use super::worker::Locked;
use super::*;
use crate::coherence::Registration;
use crate::db::Tx;
use crate::db::audited_sql::PgStatementMicrosSql;
use primitives_rs::coherence::{Coherence, DependencyKey, Invalidation, MAX_DEPENDENCIES};
use std::collections::{BTreeMap, BTreeSet, VecDeque, btree_map::Entry};
use tokio::sync::broadcast::{
	Receiver,
	error::{RecvError, TryRecvError},
};

// A dependency can exceed PostgreSQL's index tuple limit. A collision here
// causes an extra validation only. Actual validation uses the entire key.
type Digest = [u8; blake3::OUT_LEN];

fn digest(key: &DependencyKey) -> Digest {
	*blake3::hash(key.as_bytes()).as_bytes()
}

struct Cursor {
	receiver: Receiver<Invalidation>,
	queue: VecDeque<Digest>,
	pages: BTreeMap<Digest, Page>,
	registrations: Arc<()>,
	retention: Retention,
}

enum Retention {
	/// A registration transaction overlaps the scan's snapshot.
	Keep,
	/// No concurrent registration has been observed since the scan began.
	RetireIfEmpty,
}

#[derive(Clone, Copy)]
enum Page {
	First,
	After { id: SortableId, repeat: bool },
}

impl Cursor {
	fn new(source: &Coherence) -> Self {
		Self {
			receiver: source.subscribe(),
			pages: BTreeMap::new(),
			queue: VecDeque::new(),
			registrations: Arc::new(()),
			retention: Retention::Keep,
		}
	}

	fn next(&mut self) -> Option<(Digest, Page)> {
		// Bound even a receiver that is continuously being refilled. Lost
		// events and overflow leave every registration's finite check intact.
		const BATCHES_PER_POLL: usize = 4;
		for _ in 0..BATCHES_PER_POLL {
			let keys = match self.receiver.try_recv() {
				Ok(Invalidation::Keys(keys)) => keys,
				Ok(Invalidation::Reset) | Err(TryRecvError::Lagged(_)) => continue,
				Err(TryRecvError::Empty | TryRecvError::Closed) => break,
			};
			for key in keys.iter().map(digest) {
				let full = self.pages.len() >= MAX_DEPENDENCIES;
				match self.pages.entry(key) {
					Entry::Vacant(slot) if !full => {
						slot.insert(Page::First);
						self.queue.push_back(key);
					}
					Entry::Occupied(mut slot) => {
						// A repeated signal must cover the already visited prefix
						// without resetting progress on a busy key's tail.
						if let Page::After { repeat, .. } = slot.get_mut() {
							*repeat = true;
						}
					}
					_ => {}
				}
			}
		}
		let &key = self.queue.front()?;
		Some((key, self.pages[&key]))
	}

	fn advance(&mut self, last: Option<SortableId>) {
		let key = self.queue.pop_front().expect("page selected");
		let page = self.pages.get_mut(&key).expect("page queued");
		let repeat = matches!(page, Page::After { repeat: true, .. });
		match last {
			Some(id) => *page = Page::After { id, repeat },
			None if repeat => *page = Page::First,
			None => {
				self.pages.remove(&key);
				return;
			}
		}
		self.queue.push_back(key);
	}
}

#[derive(Default)]
pub(super) struct SharedCursor {
	cursor: std::sync::Mutex<Option<Cursor>>,
	scan: tokio::sync::Mutex<()>,
	listener: tokio::sync::Mutex<()>,
	subscribed: tokio::sync::Notify,
}

impl SharedCursor {
	/// Keep the receiver alive until the registration transaction ends.
	/// Never wait for the database scan while holding a connection.
	fn subscribe(&self, source: &Coherence) -> Arc<()> {
		let mut guard = self.cursor.lock().expect("wake cursor");
		let cursor = guard.get_or_insert_with(|| {
			let cursor = Cursor::new(source);
			self.subscribed.notify_one();
			cursor
		});
		if cursor.receiver.is_closed() {
			// A scan can still own the front page while it awaits PostgreSQL.
			// Keep the page and its registration guards across the handoff.
			cursor.receiver = source.subscribe();
			self.subscribed.notify_one();
		}
		cursor.retention = Retention::Keep;
		cursor.registrations.clone()
	}

	/// The scan guard serializes page selection through advancement. A
	/// concurrent registration can still invalidate the empty-table check.
	fn select_page(&self) -> Option<(Digest, Page)> {
		let mut guard = self.cursor.lock().expect("wake cursor");
		let cursor = guard.as_mut()?;
		let selection = cursor.next()?;
		cursor.retention = if Arc::strong_count(&cursor.registrations) == 1 {
			Retention::RetireIfEmpty
		} else {
			Retention::Keep
		};
		Some(selection)
	}

	fn finish_page(&self, last: Option<SortableId>, active: bool) {
		let mut guard = self.cursor.lock().expect("wake cursor");
		let cursor = guard.as_mut().expect("page selected");
		if !active && matches!(cursor.retention, Retention::RetireIfEmpty) {
			*guard = None;
		} else {
			cursor.advance(last);
		}
	}

	/// Hand the listener to the next idle lane as soon as this one wakes or
	/// stops. Only a queued page justifies an early trip to the database.
	pub(super) async fn wait_for_wakeup(&self) {
		enum Wait {
			Subscription,
			Buffered,
			Event(Receiver<Invalidation>),
		}
		let _listener = self.listener.lock().await;
		loop {
			let wait = {
				let _scan = self.scan.lock().await;
				let mut guard = self.cursor.lock().expect("wake cursor");
				match guard.as_mut() {
					None => Wait::Subscription,
					Some(cursor) => {
						// Subscribe before inspecting the queue to cover a concurrent
						// send. The shared receiver survives cancellation of this lane.
						let receiver = cursor.receiver.resubscribe();
						if cursor.next().is_some() {
							return;
						}
						if cursor.receiver.is_empty() {
							Wait::Event(receiver)
						} else {
							Wait::Buffered
						}
					}
				}
			};
			match wait {
				Wait::Subscription => self.subscribed.notified().await,
				// A stream of resets must leave time for normal polling and stop.
				Wait::Buffered => tokio::task::yield_now().await,
				Wait::Event(mut receiver) => {
					if matches!(receiver.recv().await, Err(RecvError::Closed)) {
						self.subscribed.notified().await;
					}
				}
			}
		}
	}
}

impl<M: Machine, C> PgMachine<M, C> {
	/// Open the shared receiver only on encountering a real registration.
	pub(super) fn subscribe_wakeups(&self, tx: &mut Tx<'_, Write>, source: &PgCoherence) {
		tx.retain_resource(self.storage.wake_cursor.subscribe(&source.source()));
	}

	/// Caller holds the row lock through both the schedule and index updates.
	pub(super) async fn replace_wakeups(
		&self,
		tx: &mut Tx<'_, Write>,
		locked: &Locked<M::State>,
		wait_generation: SortableId,
		registration: Option<&Registration>,
	) -> Result<(), ParanoidError> {
		let Some(registration) = registration else {
			return if locked.wait_generation.is_some() {
				self.clear_wakeups(tx, locked).await
			} else {
				Ok(())
			};
		};
		if let Some(source) = PgCoherence::active(&self.ctx) {
			self.subscribe_wakeups(tx, &source);
		}
		let digests = registration
			.keys()
			.iter()
			.map(digest)
			.collect::<BTreeSet<_>>()
			.into_iter()
			.map(Vec::from)
			.collect::<Vec<_>>();
		let query = audited_sql!(
			"WITH removed AS (DELETE FROM {wakeups} WHERE kind OPERATOR(pg_catalog.=) $1 \
			 AND id OPERATOR(pg_catalog.=) $2 AND NOT (dependency OPERATOR(pg_catalog.=) ANY($6::pg_catalog.bytea[]))) \
			 INSERT INTO {wakeups} (kind,id,generation,revision,wait_generation,dependency) \
			 SELECT $1,$2,$3,$4,$5,dependency FROM pg_catalog.unnest($6::pg_catalog.bytea[]) AS keys(dependency) \
			 ON CONFLICT (kind,id,dependency) DO UPDATE SET generation=EXCLUDED.generation, \
			 revision=EXCLUDED.revision,wait_generation=EXCLUDED.wait_generation",
			wakeups = &self.storage.wakeups
		);
		tx.exec(
			c::MACHINE_WAKE_LABEL,
			owned_portable_query(query)
				.bind_validated(self.kind.as_bytes())
				.bind_validated(locked.id.as_bytes().as_slice())
				.bind_validated(locked.generation.as_bytes().as_slice())
				.bind_validated(locked.snapshot.revision.0.as_bytes().as_slice())
				.bind_validated(wait_generation.as_bytes().as_slice())
				.bind_validated(digests),
		)
		.await?;
		Ok(())
	}

	pub(super) async fn clear_wakeups(
		&self,
		tx: &mut Tx<'_, Write>,
		locked: &Locked<M::State>,
	) -> Result<(), ParanoidError> {
		let query = audited_sql!(
			"DELETE FROM {wakeups} WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2",
			wakeups = &self.storage.wakeups
		);
		tx.exec(
			c::MACHINE_WAKE_LABEL,
			owned_portable_query(query)
				.bind_validated(self.kind.as_bytes())
				.bind_validated(locked.id.as_bytes().as_slice()),
		)
		.await?;
		Ok(())
	}

	pub(super) async fn wake_page(&self) -> Result<bool, ParanoidError> {
		let cursor = &self.storage.wake_cursor;
		let Ok(_scan) = cursor.scan.try_lock() else {
			return Ok(false);
		};
		let Some((dependency, page)) = cursor.select_page() else {
			return Ok(false);
		};
		let label = c::MACHINE_WAKE_LABEL;
		let (last, active, advanced) = self.ctx.write(&self.ctx.app_pool, label, async |tx| {
			self.admit(tx).await?;
			let after = match &page {
				Page::First => &[][..],
				Page::After { id, .. } => id.as_bytes().as_slice(),
			};
			// Bound the index scan *before* checking locks or readiness.
			// A locked or replaced waiter remains covered by its own due scan.
			let query = audited_sql!(
				"WITH page AS MATERIALIZED (SELECT id,generation,revision,wait_generation FROM {wakeups} \
				 WHERE kind OPERATOR(pg_catalog.=) $1 AND dependency OPERATOR(pg_catalog.=) $2 \
				 AND id OPERATOR(pg_catalog.>) $3 ORDER BY id LIMIT {limit}), \
				 eligible AS MATERIALIZED (SELECT m.id FROM page p JOIN {machines} m \
				 ON m.kind OPERATOR(pg_catalog.=) $1 AND m.id OPERATOR(pg_catalog.=) p.id \
				 AND m.generation OPERATOR(pg_catalog.=) p.generation AND m.revision OPERATOR(pg_catalog.=) p.revision \
				 AND m.wait_generation OPERATOR(pg_catalog.=) p.wait_generation WHERE m.due_at OPERATOR(pg_catalog.>) {now} \
				 FOR UPDATE OF m SKIP LOCKED), \
				 advanced AS (UPDATE {machines} m SET due_at={now} FROM eligible e \
				 WHERE m.kind OPERATOR(pg_catalog.=) $1 AND m.id OPERATOR(pg_catalog.=) e.id RETURNING 1) \
				 SELECT (SELECT id FROM page ORDER BY id OFFSET {offset} LIMIT 1), \
				 EXISTS (SELECT 1 FROM {wakeups} WHERE kind OPERATOR(pg_catalog.=) $1), EXISTS (SELECT 1 FROM advanced)",
				wakeups = &self.storage.wakeups,
				machines = &self.storage.machines,
				now = &PgStatementMicrosSql,
				limit = &c::MACHINE_WAKE_PAGE_SIZE,
				offset = &(c::MACHINE_WAKE_PAGE_SIZE - 1),
			);
			let (last, active, advanced): (Option<Bytea>, bool, bool) = tx.fetch_one_as(label, owned_portable_query(query)
				.bind_validated(self.kind.as_bytes())
				.bind_validated(dependency.as_slice())
				.bind_validated(after)).await?;
			Ok::<_,ParanoidError>((last.map(|Bytea(bytes)| stored_id(&bytes)).transpose()?,active,advanced))
		}).await?;
		cursor.finish_page(last, active);
		Ok(advanced)
	}
}
