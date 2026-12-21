//! Applications declare their SQL dependencies and report changes in the
//! writing transaction. Paranoid publishes the changes locally after commit.
use super::keys::decode_changes;
use super::snapshot::Changes;
use super::{Coordinator, PgCoherence};
use crate::ParanoidError;
use crate::contract::constants as c;
use crate::db::bytea::Bytea;
use crate::db::pool::TransactionOutcome;
use crate::db::{
	BeforeCommitHook, BorrowedWriteTx, DatabaseError, FromRow, PgQualifiedTableName, PortableQuery,
	Tx, Write, owned_portable_query,
};
use crate::installation::layout::NativeCollection;
use futures_core::future::BoxFuture;
use primitives_rs::coherence::{
	Coherence, DependencyKey, DependencyKeyError, PendingWrite, ReadCollector, WriteCollector,
};
use std::any::Any;
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

/// Declare whether every writer tracks changes for a specific namespace
/// and version. Each pair must retain its meaning across deployments.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SqlWriterCoverage {
	/// A writer might omit this dependency. Readers cannot reuse results.
	Unconfirmed,
	/// All writers, including concurrently running versions, touch this
	/// namespace for every relevant change in the transaction that made it.
	AllWriters,
}

/// Use [`Self::key`] to identify individual dependencies within this version.
#[derive(Clone)]
pub struct SqlDependency {
	coherence: PgCoherence,
	definition: DependencyKey,
	coverage: SqlWriterCoverage,
}

/// This key identifies one dependency and binds it to a runtime and version.
#[derive(Clone)]
pub struct SqlDependencyKey {
	coherence: PgCoherence,
	key: DependencyKey,
	coverage: SqlWriterCoverage,
}

impl SqlDependency {
	/// Identify a value, its absence, or membership in a collection. The
	/// version uses four bytes of the [identity limit](primitives_rs::coherence::MAX_DEPENDENCY_IDENTITY_BYTES).
	/// Keep secrets out of identities. They appear in the change history
	/// and can be stored alongside a blocked workflow's schedule.
	pub fn key(&self, identity: &[u8]) -> Result<SqlDependencyKey, DependencyKeyError> {
		if identity.len()
			> primitives_rs::coherence::MAX_DEPENDENCY_IDENTITY_BYTES - size_of::<u32>()
		{
			return Err(DependencyKeyError::IdentityTooLong);
		}
		let key = DependencyKey::new(
			self.definition.namespace().expect("application namespace"),
			&[self.definition.identity(), identity].concat(),
		)?;
		Ok(SqlDependencyKey {
			coherence: self.coherence.clone(),
			key,
			coverage: self.coverage,
		})
	}
}

impl PgCoherence {
	/// Run a bounded application query on this installation's primary in a
	/// fresh read-only transaction. Declare every value, absence and range
	/// that can affect the result. All writers must report those dependencies
	/// on commit. Unconfirmed coverage permits a read but prevents reuse.
	/// Keep query results bounded and record time dependencies on `reads`.
	pub async fn read_sql<Row: FromRow>(
		&self,
		reads: &ReadCollector,
		dependencies: &[SqlDependencyKey],
		query: PortableQuery,
	) -> Result<Vec<Row>, ParanoidError> {
		let pending = reads.pending();
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		self.record_sql_dependencies(reads, dependencies)?;
		let rows = self
			.ctx
			.read_with_evidence(
				&self.ctx.app_pool,
				c::COHERENCE_READ_SQL_LABEL,
				Some(reads),
				async |tx| Ok(query.fetch_all_as(tx).await?),
			)
			.await?;
		pending.complete();
		Ok(rows)
	}

	pub(crate) fn record_sql_dependencies(
		&self,
		reads: &ReadCollector,
		dependencies: &[SqlDependencyKey],
	) -> Result<(), ParanoidError> {
		if dependencies.is_empty() {
			return Err(ParanoidError::invalid_input(
				"dependencies",
				"a tracked query needs at least one dependency",
			));
		}
		self.driver().require_collector(reads)?;
		for dependency in dependencies {
			if !Arc::ptr_eq(&self.ctx, &dependency.coherence.ctx) {
				return Err(ParanoidError::config_mismatch(
					"a SQL dependency belongs to another runtime",
				));
			}
			match dependency.coverage {
				SqlWriterCoverage::AllWriters => reads.record(dependency.key.clone()),
				SqlWriterCoverage::Unconfirmed => reads.unprovable(),
			}
		}
		Ok(())
	}

	/// Define a versioned family of dependencies once per runtime. Writers
	/// can report changes during rollout. Declare [`SqlWriterCoverage::AllWriters`]
	/// only after every relevant writer, including older versions, participates.
	/// A runtime must use the same coverage for each namespace and version pair.
	/// If coverage can lapse, stop accepting the affected version before the
	/// gap. Resume with a new version so that readers cannot validate evidence
	/// from before the gap. During a change in meaning, every writer must
	/// report changes for every version that readers can still validate.
	pub fn sql_dependency(
		&self,
		namespace: &str,
		version: NonZeroU32,
		coverage: SqlWriterCoverage,
	) -> Result<SqlDependency, crate::InvalidInputError> {
		let definition = DependencyKey::new(namespace, &version.get().to_be_bytes())
			.map_err(|error| crate::InvalidInputError::new("namespace", error.to_string()))?;
		let mut definitions = self
			.driver()
			.sql_definitions
			.lock()
			.expect("SQL dependency registry");
		if *definitions.entry(definition.clone()).or_insert(coverage) != coverage {
			return Err(crate::InvalidInputError::new(
				"coverage",
				"contradictory writer coverage for this dependency version",
			));
		}
		Ok(SqlDependency {
			coherence: self.clone(),
			definition,
			coverage,
		})
	}

	/// Record changes to all affected application dependencies in the same
	/// transaction as the data changes. Pass at least one key from this
	/// runtime. A rollback discards the corresponding invalidations, even
	/// when the caller rolls back to a savepoint.
	pub async fn touch(
		&self,
		tx: impl BorrowedWriteTx<'_>,
		keys: &[SqlDependencyKey],
	) -> Result<(), ParanoidError> {
		let _work = self.ctx.lifecycle.enter_database_work::<Write>(&tx)?;
		if keys.is_empty()
			|| keys
				.iter()
				.any(|key| !Arc::ptr_eq(&key.coherence.ctx, &self.ctx))
		{
			return Err(ParanoidError::invalid_input(
				"keys",
				"expected application dependencies",
			));
		}
		let payloads: Vec<_> = keys
			.iter()
			.map(|key| [&c::COHERENCE_SQL.to_be_bytes()[..], key.key.as_bytes()].concat())
			.collect();
		self.ctx.write(tx, c::COHERENCE_TOUCH_LABEL, async |tx| {
			self.driver().pending(tx);
			let insert = audited_sql!(
				"INSERT INTO {events} (payload) SELECT DISTINCT payload FROM pg_catalog.unnest($1::pg_catalog.bytea[]) AS batch(payload)",
				events = &self.driver().storage.events,
			);
			tx.exec(c::COHERENCE_TOUCH_LABEL, owned_portable_query(insert).bind_validated(payloads)).await?;
			Ok(())
		}).await
	}

	/// Collect this transaction's changes to tracked dependencies. Attach the
	/// same collector to every transaction that contributes to a mutation.
	/// Only confirmed commits can authorize selective revalidation. PostgreSQL
	/// records the changes even when the application omits the collector.
	pub async fn capture_writes(
		&self,
		tx: impl BorrowedWriteTx<'_>,
		writes: &WriteCollector,
	) -> Result<(), ParanoidError> {
		let _work = self.ctx.lifecycle.enter_database_work::<Write>(&tx)?;
		self.ctx
			.write(tx, c::COHERENCE_WRITES_LABEL, async |tx| {
				let source = self.driver().pending(tx);
				if !source
					.captures
					.iter()
					.any(|capture| capture.writes.shares_collection(writes))
				{
					source.captures.push(Arc::new(Capture {
						writes: writes.clone(),
						pending: Mutex::new(Some(writes.pending())),
					}));
				}
				Ok(())
			})
			.await
	}
}

struct Capture {
	writes: WriteCollector,
	pending: Mutex<Option<PendingWrite>>,
}

impl Drop for Capture {
	fn drop(&mut self) {
		if let Some(pending) = self
			.pending
			.get_mut()
			.expect("exclusive write capture")
			.take()
		{
			pending.rolled_back();
		}
	}
}

#[derive(Clone)]
struct PendingSource {
	events: PgQualifiedTableName,
	subscribers: BTreeMap<super::SortableId, Coherence>,
	captures: Vec<Arc<Capture>>,
}

#[derive(Clone, Default)]
struct PendingChanges(Vec<PendingSource>);

impl Coordinator {
	pub(crate) fn track_writes(
		&self,
		tx: &mut Tx<'_, Write>,
		collection: Option<NativeCollection<'_>>,
	) {
		if let Some(driver) = self.driver.get()
			&& driver.registered(collection)
		{
			driver.pending(tx);
		}
	}
}

impl super::Driver {
	pub(super) fn registered(&self, collection: Option<NativeCollection<'_>>) -> bool {
		let registered = self.collections.lock().expect("local collection registry");
		match collection {
			Some(collection) => collection.registration_name().is_some_and(|name| {
				registered
					.get(&collection.domain)
					.is_some_and(|names| names.contains(name))
			}),
			None => registered
				.keys()
				.any(|domain| *domain != c::COHERENCE_COUNTER),
		}
	}

	pub(super) async fn register(
		&self,
		ctx: &crate::installation::context::RuntimeContext,
		collection: NativeCollection<'_>,
	) -> Result<(), ParanoidError> {
		if !self.registered(Some(collection)) {
			let domain = collection.domain;
			let namespace = collection.registration_name().ok_or_else(|| {
				ParanoidError::invalid_input("namespace", "invalid scoped collection identity")
			})?;
			self.storage.register(ctx, domain, namespace).await?;
			self.collections
				.lock()
				.expect("local collection registry")
				.entry(domain)
				.or_default()
				.insert(namespace.to_vec());
		}
		Ok(())
	}

	fn pending<'a>(&self, tx: &'a mut Tx<'_, Write>) -> &'a mut PendingSource {
		let sources = &mut tx.before_commit_hook_mut::<PendingChanges>().0;
		let index = sources
			.iter()
			.position(|source| source.events == self.storage.events)
			.unwrap_or_else(|| {
				sources.push(PendingSource {
					events: self.storage.events.clone(),
					subscribers: BTreeMap::new(),
					captures: Vec::new(),
				});
				sources.len() - 1
			});
		// A borrowed transaction can include multiple runtimes on the same
		// schema. Read its changes once, then notify every participant.
		let changes = &mut sources[index];
		changes
			.subscribers
			.entry(self.instance_id)
			.or_insert_with(|| self.source.clone());
		changes
	}
}

impl BeforeCommitHook for PendingChanges {
	fn phase(&self) -> crate::db::pool::BeforeCommitPhase {
		crate::db::pool::BeforeCommitPhase::ObserveWrites
	}

	fn as_any_mut(&mut self) -> &mut dyn Any {
		self
	}

	fn clone_box(&self) -> Box<dyn BeforeCommitHook> {
		Box::new(self.clone())
	}

	fn run<'a, 'tx>(
		self: Box<Self>,
		tx: &'a mut Tx<'tx, Write>,
	) -> BoxFuture<'a, Result<(), DatabaseError>> {
		Box::pin(async move {
			for pending in self.0 {
				let limit =
					i32::try_from(c::COHERENCE_EVENT_LIMIT + 1).expect("bounded event limit");
				let query = audited_sql!(
					"SELECT payload FROM {events} WHERE writer OPERATOR(pg_catalog.=) \
					 pg_catalog.pg_current_xact_id_if_assigned() LIMIT {limit}",
					events = &pending.events,
					limit = &limit,
				);
				let events: Vec<(Bytea,)> =
					tx.fetch_all_as(c::COHERENCE_WRITES_LABEL, query).await?;
				let mut changes = Changes::new();
				let complete = events.len() <= c::COHERENCE_EVENT_LIMIT
					&& events
						.iter()
						.all(|(event,)| decode_changes(&mut changes, &event.0).is_some());
				let captures: Vec<_> = pending
					.captures
					.iter()
					.filter_map(|capture| {
						capture
							.pending
							.lock()
							.expect("exclusive write capture")
							.take()
					})
					.collect();
				tx.on_transaction_outcome(move |outcome| match outcome {
					TransactionOutcome::NotCommitted => {
						for capture in captures {
							capture.rolled_back();
						}
					}
					TransactionOutcome::Committed if complete => {
						let keys: Vec<_> = changes.into_iter().collect();
						for source in pending.subscribers.values() {
							source.invalidate(&keys);
						}
						for capture in captures {
							capture.committed(&keys);
						}
					}
					TransactionOutcome::Committed | TransactionOutcome::Unknown => {
						// Dropping unresolved captures also invalidates selective
						// evidence for each enclosing application operation.
						for source in pending.subscribers.values() {
							source.reset();
						}
					}
				});
			}
			Ok(())
		})
	}
}
