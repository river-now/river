//! PostgreSQL triggers record changes to registered collections regardless
//! of which runtime or handle performs a write.

use super::keys::{counter_key, machine_key, record_key};
use super::{PgCoherence, TrackedRead};
use crate::ParanoidError;
use crate::contract::constants as c;
use crate::db::{Database, Pool, Read, Write};
use crate::fleet::{CounterKey, PgCounter};
use crate::installation::layout::NativeCollection;
use crate::kv::entries::Entries;
use crate::kv::{PgRecords, RecordKey};
use crate::machine::PgMachine;
use primitives_rs::coherence::{DependencyKey, ReadCollector};
use primitives_rs::id::time_sortable::SortableId;
use primitives_rs::state_machine::Machine;
use std::sync::Arc;

/// Use [`Self::reading`] to bind this registered collection to each
/// computation's read collector.
#[derive(Clone)]
pub struct CoherentRecords<Kind>(PgRecords<Kind>);

/// Use [`Self::reading`] to track reads of any application counter.
#[derive(Clone)]
pub struct CoherentCounters(PgCoherence);

/// Bind snapshots of one machine kind to a computation with [`Self::reading`].
pub struct CoherentMachines<M: Machine, C>(PgMachine<M, C>);

impl<M: Machine, C> Clone for CoherentMachines<M, C> {
	fn clone(&self) -> Self {
		Self(self.0.clone())
	}
}

fn machine_collection(kind: &[u8]) -> NativeCollection<'_> {
	NativeCollection {
		domain: c::COHERENCE_MACHINE,
		namespace: kind,
	}
}

impl super::Coordinator {
	pub(crate) fn track_machine_writes(
		&self,
		tx: &mut crate::db::Tx<'_, crate::db::Write>,
		kind: &[u8],
	) {
		self.track_writes(tx, Some(machine_collection(kind)));
	}
}

impl PgCoherence {
	/// Enable snapshot tracking for this kind. The first registration installs
	/// a table-wide trigger, so writes and cleanup from all runtimes invalidate
	/// the affected IDs even when the writer has no coherence handle.
	pub async fn machines<M: Machine, C>(
		&self,
		machine: PgMachine<M, C>,
	) -> Result<CoherentMachines<M, C>, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		if !Arc::ptr_eq(&self.ctx, &machine.ctx) || machine.reads.is_some() {
			return Err(ParanoidError::config_mismatch(
				"expected an unbound machine from this runtime",
			));
		}
		self.driver()
			.register(&self.ctx, machine_collection(machine.kind.as_bytes()))
			.await?;
		Ok(CoherentMachines(machine))
	}

	pub(crate) fn machine_read(
		&self,
		reads: &ReadCollector,
		database: &impl Database<Read>,
		kind: &[u8],
		id: SortableId,
	) -> PendingRead {
		let pending = reads.pending();
		record_read(reads, database, machine_key(kind, id));
		PendingRead(Some(pending))
	}

	/// Enable automatic tracking for a raw, encrypted, or document collection.
	/// Scoped collections register once per logical collection while tracking
	/// each physical scope independently. All codecs share this opt-in.
	pub async fn records<Kind>(
		&self,
		records: PgRecords<Kind>,
	) -> Result<CoherentRecords<Kind>, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		if !Arc::ptr_eq(&self.ctx, &records.entries.ctx) || records.entries.reads.is_some() {
			return Err(ParanoidError::config_mismatch(
				"expected an unbound collection from this runtime",
			));
		}
		self.driver()
			.register(&self.ctx, records.entries.native_collection())
			.await?;
		Ok(CoherentRecords(records))
	}

	/// Track changes to every application counter in this installation,
	/// including future counters. All tenants and counter keys share one
	/// registration.
	pub async fn all_counters(&self) -> Result<CoherentCounters, ParanoidError> {
		let _work = self
			.ctx
			.lifecycle
			.enter_work()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		self.driver()
			.register(&self.ctx, NativeCollection::COUNTERS)
			.await?;
		Ok(CoherentCounters(self.clone()))
	}
}

impl<M: Machine, C> CoherentMachines<M, C> {
	/// Track the checkpoint or absence of each queried instance. Only
	/// successful standalone primary reads can establish reusable results.
	pub fn reading(
		&self,
		reads: &ReadCollector,
	) -> Result<TrackedRead<PgMachine<M, C>, &Pool<Write>>, ParanoidError> {
		self.reading_from(&self.0.ctx.app_pool, reads)
	}

	/// Bind an explicit read pool or transaction from this installation.
	/// A transaction can provide wakeup hints but cannot certify reuse.
	pub fn reading_from<D: Database<Read>>(
		&self,
		database: D,
		reads: &ReadCollector,
	) -> Result<TrackedRead<PgMachine<M, C>, D>, ParanoidError> {
		let coherence = PgCoherence {
			ctx: Arc::clone(&self.0.ctx),
		};
		coherence.driver().require_collector(reads)?;
		let mut bound = self.0.clone();
		bound.reads = Some((coherence, reads.clone()));
		Ok(TrackedRead::new(bound, database))
	}
}

impl<Kind: Clone> CoherentRecords<Kind> {
	/// Attach this computation's collector before choosing a typed document
	/// codec. The collector tracks missing records and list membership too.
	/// Only successful standalone reads on the primary can establish a
	/// reusable result, even when the database role has read-only access.
	pub fn reading(
		&self,
		reads: &ReadCollector,
	) -> Result<TrackedRead<PgRecords<Kind>, &Pool<Write>>, ParanoidError> {
		self.reading_from(&self.0.entries.ctx.app_pool, reads)
	}

	/// Bind an explicit read pool or transaction from this installation.
	/// A transaction can provide wakeup hints but cannot certify reuse.
	pub fn reading_from<D: Database<Read>>(
		&self,
		database: D,
		reads: &ReadCollector,
	) -> Result<TrackedRead<PgRecords<Kind>, D>, ParanoidError> {
		let mut bound = self.0.clone();
		let driver = bound
			.entries
			.ctx
			.coherence
			.driver
			.get()
			.expect("registered source");
		driver.require_collector(reads)?;
		bound.entries.reads = Some(reads.clone());
		Ok(TrackedRead::new(bound, database))
	}
}

impl CoherentCounters {
	/// Bind a counter, including a missing one, to this computation.
	/// Only successful standalone reads on the primary are reusable.
	pub fn reading(
		&self,
		key: CounterKey,
		reads: &ReadCollector,
	) -> Result<TrackedRead<PgCounter, &Pool<Write>>, ParanoidError> {
		self.reading_from(&self.0.ctx.app_pool, key, reads)
	}

	/// Bind an explicit read pool or transaction from this installation.
	/// A transaction can provide wakeup hints but cannot certify reuse.
	pub fn reading_from<D: Database<Read>>(
		&self,
		database: D,
		key: CounterKey,
		reads: &ReadCollector,
	) -> Result<TrackedRead<PgCounter, D>, ParanoidError> {
		self.0.driver().require_collector(reads)?;
		let mut counter = PgCounter::new(Arc::clone(&self.0.ctx), key);
		counter.reads = Some(reads.clone());
		Ok(TrackedRead::new(counter, database))
	}
}

// Keep the guard through application decoding. A caller can handle a
// failed or cancelled read and return a value based on that failure.
#[must_use]
pub(crate) struct PendingRead(Option<primitives_rs::coherence::PendingRead>);

impl PendingRead {
	pub(crate) fn finish<T>(self, result: Result<T, ParanoidError>) -> Result<T, ParanoidError> {
		if result.is_ok()
			&& let Some(pending) = self.0
		{
			pending.complete();
		}
		result
	}
}

fn record_read(reads: &ReadCollector, database: &impl Database<Read>, key: Option<DependencyKey>) {
	if let Some(key) = key {
		if database.standalone_pool().is_none() {
			reads.hints_only();
		}
		reads.record(key);
	} else {
		reads.unprovable();
	}
}

impl PgCounter {
	pub(crate) fn pending_read(&self) -> PendingRead {
		PendingRead(self.reads.as_ref().map(ReadCollector::pending))
	}

	pub(crate) fn record_read(&self, database: &impl Database<Read>) {
		if let Some(reads) = &self.reads {
			record_read(reads, database, counter_key(self.key().as_str().as_bytes()));
		}
	}
}

impl Entries {
	pub(crate) fn pending_read(&self) -> PendingRead {
		PendingRead(self.reads.as_ref().map(ReadCollector::pending))
	}

	pub(crate) fn record_read(&self, database: &impl Database<Read>, key: Option<&RecordKey>) {
		if let Some(reads) = &self.reads {
			record_read(
				reads,
				database,
				record_key(
					self.domain().as_i16(),
					self.namespace_bytes(),
					key.map(RecordKey::as_bytes),
				),
			);
		}
	}

	pub(crate) fn record_expiry(&self, expires_at_micros: Option<i64>, observed_at_micros: i64) {
		if let Some(reads) = &self.reads
			&& let Some(expiry_micros) = expires_at_micros
		{
			// Already-expired rows can become visible if the database clock
			// goes backward. An upper bound alone cannot prove such absence.
			if expiry_micros > observed_at_micros {
				reads.expire_at_source_micros(expiry_micros);
			} else {
				reads.unprovable();
			}
		}
	}

	pub(crate) fn track_writes(&self, tx: &mut crate::db::Tx<'_, crate::db::Write>) {
		self.ctx
			.coherence
			.track_writes(tx, Some(self.native_collection()));
	}

	pub(crate) async fn write_single<R, T: crate::db::FromRow>(
		&self,
		database: impl Database<crate::db::Write>,
		label: &'static str,
		prepare_fn: impl AsyncFnOnce(
			&mut crate::db::Tx<'_, crate::db::Write>,
		) -> Result<Option<R>, ParanoidError>,
		build_query_fn: impl Fn() -> crate::db::PortableQuery,
		validate_fn: impl AsyncFnOnce(
			&mut crate::db::Tx<'_, crate::db::Write>,
			T,
		) -> Result<R, ParanoidError>,
	) -> Result<R, ParanoidError> {
		self.ctx
			.write_single_then(
				database,
				label,
				prepare_fn,
				build_query_fn,
				validate_fn,
				|tx, result| {
					self.track_writes(tx);
					result
				},
			)
			.await
	}
}
