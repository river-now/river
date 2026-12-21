//! Open one source with [`Paranoid::coherence`] and share its [`Coherence`]
//! with the task runtime. Register each native collection once per runtime.
//! PostgreSQL retains each registration across deployments and records changes
//! from all writers, including maintenance tasks and older V2 binaries.
//! [`PgCoherence::machines`] and [`PgCoherence::operations`] enable the same
//! tracking for machine snapshots and standalone operation status.
//!
//! For application SQL, declare each dependency with [`PgCoherence::sql_dependency`].
//! Read through [`PgCoherence::read_sql`]. Call [`PgCoherence::touch`]
//! in the same transaction as each change. When a definition changes, give it
//! a new version. Writers must invalidate every version that readers still use.

mod keys;
mod native;
mod reader;
mod registration;
mod snapshot;
mod storage;
mod writes;

pub use crate::machine::operation::CoherentOperations;
pub use native::{CoherentCounters, CoherentMachines, CoherentRecords};
pub use reader::{TrackedDocumentLookup, TrackedRead};
pub(crate) use registration::{Registration, RegistrationCheck, RetryBoundary};
pub use writes::{SqlDependency, SqlDependencyKey, SqlWriterCoverage};

use crate::db::{Pool, Write};
use crate::installation::context::RuntimeContext;
use crate::{Paranoid, ParanoidError};
use futures_core::future::BoxFuture;
use primitives_rs::coherence::{CheckpointRead, Coherence, DependencyKey, RefreshCoherence};
use primitives_rs::id::time_sortable::SortableId;
use snapshot::Checkpoint;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use storage::Storage;
use tokio::sync::{Notify, OnceCell, watch};
use tokio::time::Instant;

/// Use this handle to track reads and publish committed changes for one installation.
#[derive(Clone)]
pub struct PgCoherence {
	ctx: Arc<RuntimeContext>,
}

#[derive(Default)]
pub(crate) struct Coordinator {
	driver: OnceCell<Driver>,
	started: Notify,
}

struct Driver {
	instance_id: SortableId,
	collections: Mutex<BTreeMap<i16, BTreeSet<Vec<u8>>>>,
	sql_definitions: Mutex<BTreeMap<DependencyKey, SqlWriterCoverage>>,
	storage: Storage,
	checkpoint: Mutex<Arc<Checkpoint>>,
	source: Coherence,
}

impl Driver {
	fn require_collector(
		&self,
		reads: &primitives_rs::coherence::ReadCollector,
	) -> Result<(), ParanoidError> {
		if !self.source.owns(reads) {
			reads.unprovable();
			return Err(ParanoidError::config_mismatch(
				"the collector belongs to another source",
			));
		}
		Ok(())
	}
}

impl Paranoid {
	/// Start tracking this installation's committed changes. All handles from
	/// this runtime share a background poller and a bounded history. The
	/// installation must use native V2 storage before tracking can start.
	pub async fn coherence(&self) -> Result<PgCoherence, ParanoidError> {
		let ctx = self.context();
		let _work = ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		ctx.coherence
			.driver
			.get_or_try_init(|| async {
				let storage = Storage::install(ctx).await?;
				let start = Instant::now();
				let checkpoint = storage
					.observe(ctx, &ctx.background_pool, &[])
					.await?
					.checkpoint;
				let source = Coherence::with_refresh(Arc::new(Provider(Arc::downgrade(ctx))));
				source.advance_with_checkpoint(
					start,
					&[],
					checkpoint.encode(),
					checkpoint.source_micros,
				);
				Ok::<_, ParanoidError>(Driver {
					instance_id: ctx.instance_id,
					collections: Default::default(),
					sql_definitions: Default::default(),
					storage,
					checkpoint: Mutex::new(Arc::new(checkpoint)),
					source,
				})
			})
			.await?;
		ctx.coherence.started.notify_one();
		Ok(PgCoherence {
			ctx: Arc::clone(ctx),
		})
	}
}

impl PgCoherence {
	/// Reuse the sole source for this runtime, if the application installed it.
	pub(crate) fn active(ctx: &Arc<RuntimeContext>) -> Option<Self> {
		ctx.coherence.driver.get()?;
		Some(Self {
			ctx: Arc::clone(ctx),
		})
	}

	pub(crate) fn context(&self) -> &Arc<RuntimeContext> {
		&self.ctx
	}

	fn driver(&self) -> &Driver {
		self.ctx.coherence.driver.get().expect("initialized source")
	}

	/// Share this source with tasks and navigation validators.
	pub fn source(&self) -> Coherence {
		self.driver().source.clone()
	}

	/// Refresh this source from a new database snapshot. A gap in the
	/// history invalidates earlier proofs. If the next read must reflect a
	/// mutation on another instance, call this method after that instance
	/// confirms the commit.
	pub async fn refresh(&self) -> Result<(), ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		self.driver().refresh(&self.ctx, &self.ctx.app_pool).await
	}
}

impl Driver {
	async fn refresh(&self, ctx: &RuntimeContext, pool: &Pool<Write>) -> Result<(), ParanoidError> {
		// Release the lock before waiting for a connection so that background
		// polling can continue. If both attempts detect a concurrent update,
		// the second update already used a snapshot from after this call began.
		for _ in 0..2 {
			let previous = self.checkpoint.lock().expect("checkpoint").clone();
			let start = Instant::now();
			let mut observation = self
				.storage
				.observe(ctx, pool, &[&previous.snapshot])
				.await?;
			let mut current = self.checkpoint.lock().expect("checkpoint");
			if !Arc::ptr_eq(&previous, &current) {
				continue;
			}
			let next = observation.checkpoint;
			let changes = observation.changes.pop().expect("one starting snapshot");
			let keys: Vec<_> = match changes.filter(|_| previous.fresh_at(next.source_micros)) {
				Some(changes) => changes.into_iter().collect(),
				None => {
					self.source.reset();
					Vec::new()
				}
			};
			self.source
				.advance_with_checkpoint(start, &keys, next.encode(), next.source_micros);
			*current = Arc::new(next);
			break;
		}
		Ok(())
	}
}

struct Provider(Weak<RuntimeContext>);

impl RefreshCoherence for Provider {
	fn supports(&self, key: &DependencyKey) -> bool {
		let Some(ctx) = self.0.upgrade() else {
			return false;
		};
		let Some(driver) = ctx.coherence.driver.get() else {
			return false;
		};
		if !ctx.lifecycle.is_running() {
			return false;
		}
		let Some(namespace) = key.namespace() else {
			return keys::native_scope(key.identity())
				.is_some_and(|scope| driver.registered(Some(scope)));
		};
		let Some(version) = key.identity().get(..size_of::<u32>()) else {
			return false;
		};
		let Ok(definition) = DependencyKey::new(namespace, version) else {
			return false;
		};
		driver
			.sql_definitions
			.lock()
			.expect("SQL dependency registry")
			.get(&definition)
			== Some(&SqlWriterCoverage::AllWriters)
	}

	fn refresh(&self) -> BoxFuture<'_, bool> {
		Box::pin(async move {
			let Some(ctx) = self.0.upgrade() else {
				return false;
			};
			PgCoherence { ctx }.refresh().await.is_ok()
		})
	}

	fn validate_checkpoints<'a>(
		&'a self,
		reads: &'a [CheckpointRead<'a>],
	) -> BoxFuture<'a, Vec<bool>> {
		Box::pin(async move {
			let Some(ctx) = self.0.upgrade() else {
				return vec![false; reads.len()];
			};
			let Some(_work) = ctx.lifecycle.enter_work() else {
				return vec![false; reads.len()];
			};
			let handle = PgCoherence { ctx };
			handle.driver().storage.validate(&handle.ctx, reads).await
		})
	}
}

pub(crate) async fn supervise(ctx: &RuntimeContext, mut closing: watch::Receiver<bool>) {
	let poll = async {
		ctx.coherence.started.notified().await;
		let driver = ctx.coherence.driver.get().expect("activated source");
		let mut next_prune = Instant::now();
		while ctx.lifecycle.is_running() {
			if driver.refresh(ctx, &ctx.background_pool).await.is_err() {
				driver.source.reset();
			}
			if Instant::now() >= next_prune && !matches!(driver.storage.prune(ctx).await, Ok(true))
			{
				next_prune = Instant::now() + Duration::from_secs(10);
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
	};
	tokio::select! {
		_ = closing.wait_for(|closing| *closing) => {}
		() = poll => {}
	}
	if let Some(driver) = ctx.coherence.driver.get() {
		driver.source.reset();
	}
}
