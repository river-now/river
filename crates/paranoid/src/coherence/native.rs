//! PostgreSQL triggers record changes to registered collections regardless
//! of which runtime or handle performs a write.

use super::PgCoherence;
use super::keys::{counter_key, record_key};
use crate::ParanoidError;
use crate::db::{Database, Read};
use crate::fleet::{CounterKey, PgCounter};
use crate::installation::layout::NativeCollection;
use crate::kv::entries::Entries;
use crate::kv::{PgRecords, RecordKey};
use primitives_rs::coherence::{DependencyKey, ReadCollector};
use std::sync::Arc;

/// Use [`Self::reading`] to bind this registered collection to each
/// computation's read collector.
#[derive(Clone)]
pub struct CoherentRecords<Kind>(PgRecords<Kind>);

/// Use [`Self::reading`] to track reads of any application counter.
#[derive(Clone)]
pub struct CoherentCounters(PgCoherence);

impl PgCoherence {
	/// Enable automatic tracking for a raw, encrypted, or document collection.
	/// Register a stable collection namespace once, then put tenant and record
	/// identifiers in keys. All codecs of a collection share this opt-in.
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

impl<Kind: Clone> CoherentRecords<Kind> {
	/// Attach this computation's collector before choosing a typed document
	/// codec. The collector tracks missing records and list membership too.
	/// Only successful standalone reads on the primary can establish a
	/// reusable result, even when the database role has read-only access.
	pub fn reading(&self, reads: &ReadCollector) -> PgRecords<Kind> {
		let mut bound = self.0.clone();
		let driver = bound
			.entries
			.ctx
			.coherence
			.driver
			.get()
			.expect("registered source");
		if !driver.source.owns(reads) {
			reads.unprovable();
		}
		bound.entries.reads = Some(reads.clone());
		bound
	}
}

impl CoherentCounters {
	/// Bind a counter, including a missing one, to this computation.
	/// Only successful standalone reads on the primary are reusable.
	pub fn reading(&self, key: CounterKey, reads: &ReadCollector) -> PgCounter {
		if !self.0.driver().source.owns(reads) {
			reads.unprovable();
		}
		let mut counter = PgCounter::new(Arc::clone(&self.0.ctx), key);
		counter.reads = Some(reads.clone());
		counter
	}
}

// Keep the guard through application decoding. A caller can handle a
// failed or cancelled read and return a value based on that failure.
#[must_use]
pub(crate) struct PendingRead<'a>(Option<&'a ReadCollector>);

impl Drop for PendingRead<'_> {
	fn drop(&mut self) {
		if let Some(reads) = self.0 {
			reads.unprovable();
		}
	}
}

impl PendingRead<'_> {
	pub(crate) fn finish<T>(
		mut self,
		result: Result<T, ParanoidError>,
	) -> Result<T, ParanoidError> {
		if result.is_ok() {
			self.0 = None;
		}
		result
	}
}

fn record_read(reads: &ReadCollector, database: &impl Database<Read>, key: Option<DependencyKey>) {
	if let Some(key) = key
		&& database.standalone_pool().is_some()
	{
		reads.record(key);
	} else {
		reads.unprovable();
	}
}

impl PgCounter {
	pub(crate) fn pending_read(&self) -> PendingRead<'_> {
		PendingRead(self.reads.as_ref())
	}

	pub(crate) fn record_read(&self, database: &impl Database<Read>) {
		if let Some(reads) = &self.reads {
			record_read(reads, database, counter_key(self.key().as_str().as_bytes()));
		}
	}
}

impl Entries {
	pub(crate) fn pending_read(&self) -> PendingRead<'_> {
		PendingRead(self.reads.as_ref())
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
