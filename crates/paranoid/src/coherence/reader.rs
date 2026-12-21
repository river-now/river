//! A bound read delegates to the same implementation as an ordinary read.
//! The caller cannot recover the underlying handle or switch databases.

use crate::db::{Database, Read};
use crate::fleet::PgCounter;
use crate::kv::{
	DecryptedRawValue, DocumentCodec, DocumentLookup, DocumentRead, Documents, EncodedDocument,
	EncryptedBytes, EncryptedDocuments, InvalidInputError, KeyLifetime, ObservedRawValue,
	ParanoidError, PgDocument, PgEncodedDocuments, PgRecords, RawBytes, RecordHeaderObservation,
	RecordKey, RecordKeyEntry, RecordKeySelection, RecordLiveCount, RecordManyReadRequest,
	RecordManyReadResult, RecordObservation, RecordPageOutcome, RecordPageRequest, RecordSnapshot,
	RecordValuePageEntry, StateTimestampMicros,
};
use crate::machine::{
	MachineInstance, MachineSnapshot, Operation, OperationStatus, PgMachine, PgMachineInstance,
	PgOperation, ReadCheckpoints,
};
use primitives_rs::id::time_sortable::SortableId;
use primitives_rs::secret_bytes::SecretBytes;
use primitives_rs::state_machine::Machine;
use std::error::Error;

/// A read-only operation bound to its source, database and collector.
/// Create a new operation for each read. A pool binding can also be cloned.
#[derive(Clone)]
pub struct TrackedRead<Handle, D> {
	handle: Handle,
	database: D,
}

/// A document lookup that preserves its database and collector through composition.
pub type TrackedDocumentLookup<'a, T, D> = TrackedRead<DocumentLookup<'a, T>, D>;

impl<Handle, D> TrackedRead<Handle, D> {
	pub(super) fn new(handle: Handle, database: D) -> Self {
		Self { handle, database }
	}

	pub(crate) fn map_handle<T>(self, mapper: impl FnOnce(Handle) -> T) -> TrackedRead<T, D> {
		TrackedRead::new(mapper(self.handle), self.database)
	}
}

impl<D: Database<Read>> TrackedRead<PgCounter, D> {
	/// Read the value or zero for an absent counter.
	pub async fn fetch_value(self) -> Result<i64, ParanoidError> {
		self.handle.fetch_value(self.database).await
	}
}

impl<O: Operation, C: Error + Send + Sync + 'static, D: Database<Read>>
	TrackedRead<PgOperation<O, C>, D>
{
	/// Observe the authorized incarnation's status or absence. A later use of
	/// the same ID can invalidate this read but cannot return the new status.
	pub async fn status(
		self,
		instance: &MachineInstance,
	) -> Result<Option<MachineSnapshot<OperationStatus<O>>>, ParanoidError> {
		self.handle.status(self.database, instance).await
	}
}

impl<M: Machine, C: Error + Send + Sync + 'static, D: Database<Read>>
	TrackedRead<PgMachine<M, C>, D>
{
	/// Restrict the tracked read to the instance the application authorized.
	pub fn instance_reader(
		self,
		instance: &MachineInstance,
	) -> Result<TrackedRead<PgMachineInstance<M, C, ReadCheckpoints>, D>, InvalidInputError> {
		Ok(TrackedRead::new(
			self.handle.instance_reader(instance)?,
			self.database,
		))
	}

	/// Read the machine checkpoint or observe its absence.
	pub async fn snapshot(
		self,
		id: SortableId,
	) -> Result<Option<MachineSnapshot<M::State>>, ParanoidError> {
		self.handle.snapshot(self.database, id).await
	}
}

impl<M: Machine, C: Error + Send + Sync + 'static, D: Database<Read>>
	TrackedRead<PgMachineInstance<M, C, ReadCheckpoints>, D>
{
	/// Read the authorized incarnation or observe its absence.
	pub async fn snapshot(self) -> Result<Option<MachineSnapshot<M::State>>, ParanoidError> {
		self.handle.snapshot(self.database).await
	}
}

impl<Kind, D: Database<Read>> TrackedRead<PgRecords<Kind>, D> {
	/// See [`PgRecords::exists`].
	pub async fn exists(self, key: &RecordKey) -> Result<bool, ParanoidError> {
		self.handle.exists(self.database, key).await
	}

	/// See [`PgRecords::get_header`].
	pub async fn get_header(
		self,
		key: &RecordKey,
	) -> Result<RecordHeaderObservation, ParanoidError> {
		self.handle.get_header(self.database, key).await
	}

	/// See [`PgRecords::lifetime`].
	pub async fn lifetime(self, key: &RecordKey) -> Result<Option<KeyLifetime>, ParanoidError> {
		self.handle.lifetime(self.database, key).await
	}

	/// See [`PgRecords::count_live`].
	pub async fn count_live(
		self,
		selection: &RecordKeySelection,
	) -> Result<RecordLiveCount, ParanoidError> {
		self.handle.count_live(self.database, selection).await
	}

	/// See [`PgRecords::read_key_page`].
	pub async fn read_key_page(
		self,
		request: &RecordPageRequest,
	) -> Result<RecordPageOutcome<RecordKeyEntry>, ParanoidError> {
		self.handle.read_key_page(self.database, request).await
	}
}

impl<D: Database<Read>> TrackedRead<PgRecords<RawBytes>, D> {
	/// See [`crate::kv::PgRaw::get_with_revision`].
	pub async fn get_with_revision(
		self,
		key: &RecordKey,
	) -> Result<Option<RecordSnapshot<ObservedRawValue>>, ParanoidError> {
		self.handle.get_with_revision(self.database, key).await
	}

	/// See [`crate::kv::PgRaw::get_bytes`].
	pub async fn get_bytes(self, key: &RecordKey) -> Result<Option<Vec<u8>>, ParanoidError> {
		self.handle.get_bytes(self.database, key).await
	}

	/// See [`crate::kv::PgRaw::get_bytes_observation`].
	pub async fn get_bytes_observation(
		self,
		key: &RecordKey,
	) -> Result<RecordObservation<ObservedRawValue>, ParanoidError> {
		self.handle.get_bytes_observation(self.database, key).await
	}

	/// See [`crate::kv::PgRaw::get_many`].
	pub async fn get_many(
		self,
		request: &RecordManyReadRequest,
	) -> Result<RecordManyReadResult<ObservedRawValue>, ParanoidError> {
		self.handle.get_many(self.database, request).await
	}

	/// See [`crate::kv::PgRaw::read_page`].
	pub async fn read_page(
		self,
		request: &RecordPageRequest,
	) -> Result<RecordPageOutcome<RecordValuePageEntry<ObservedRawValue>>, ParanoidError> {
		self.handle.read_page(self.database, request).await
	}
}

impl<D: Database<Read>> TrackedRead<PgRecords<EncryptedBytes>, D> {
	/// See [`crate::kv::PgEncryptedRaw::get_with_revision`].
	pub async fn get_with_revision(
		self,
		key: &RecordKey,
	) -> Result<Option<RecordSnapshot<DecryptedRawValue>>, ParanoidError> {
		self.handle.get_with_revision(self.database, key).await
	}

	/// See [`crate::kv::PgEncryptedRaw::get_bytes`].
	pub async fn get_bytes(self, key: &RecordKey) -> Result<Option<SecretBytes>, ParanoidError> {
		self.handle.get_bytes(self.database, key).await
	}

	/// See [`crate::kv::PgEncryptedRaw::get_bytes_observation`].
	pub async fn get_bytes_observation(
		self,
		key: &RecordKey,
	) -> Result<RecordObservation<DecryptedRawValue>, ParanoidError> {
		self.handle.get_bytes_observation(self.database, key).await
	}

	/// See [`crate::kv::PgEncryptedRaw::get_many`].
	pub async fn get_many(
		self,
		request: &RecordManyReadRequest,
	) -> Result<RecordManyReadResult<DecryptedRawValue>, ParanoidError> {
		self.handle.get_many(self.database, request).await
	}

	/// See [`crate::kv::PgEncryptedRaw::read_page`].
	pub async fn read_page(
		self,
		request: &RecordPageRequest,
	) -> Result<RecordPageOutcome<RecordValuePageEntry<DecryptedRawValue>>, ParanoidError> {
		self.handle.read_page(self.database, request).await
	}
}

impl<D: Database<Read>> TrackedRead<PgRecords<Documents>, D> {
	/// Decode with this codec.
	pub fn using<T, C, Mode: Copy>(
		self,
		codec: &DocumentCodec<T, C, Mode>,
	) -> TrackedRead<PgDocument<T, C, Mode>, D> {
		TrackedRead::new(self.handle.using(codec), self.database)
	}

	/// Preserve the encoded representation.
	pub fn encoded(self) -> TrackedRead<PgEncodedDocuments, D> {
		TrackedRead::new(self.handle.encoded(), self.database)
	}
}

impl<D: Database<Read>> TrackedRead<PgRecords<EncryptedDocuments>, D> {
	/// Decode with this codec.
	pub fn using<T, C, Mode: Copy>(
		self,
		codec: &DocumentCodec<T, C, Mode>,
	) -> TrackedRead<PgDocument<T, C, Mode>, D> {
		TrackedRead::new(self.handle.using(codec), self.database)
	}

	/// Preserve the encoded representation.
	pub fn encoded(self) -> TrackedRead<PgEncodedDocuments, D> {
		TrackedRead::new(self.handle.encoded(), self.database)
	}
}

impl<D: Database<Read>> TrackedRead<PgEncodedDocuments, D> {
	/// See [`PgEncodedDocuments::get`].
	pub async fn get(self, key: &RecordKey) -> Result<Option<EncodedDocument>, ParanoidError> {
		self.handle.get(self.database, key).await
	}

	/// See [`PgEncodedDocuments::read_page`].
	pub async fn read_page(
		self,
		request: &RecordPageRequest,
	) -> Result<RecordPageOutcome<RecordValuePageEntry<EncodedDocument>>, ParanoidError> {
		self.handle.read_page(self.database, request).await
	}
}

impl<T, C: Error + Send + Sync + 'static, Mode, D: Database<Read>>
	TrackedRead<PgDocument<T, C, Mode>, D>
{
	/// See [`PgDocument::get`].
	pub async fn get(self, key: &RecordKey) -> Result<Option<DocumentRead<T>>, ParanoidError> {
		self.handle.get(self.database, key).await
	}

	/// See [`PgDocument::get_observation`].
	pub async fn get_observation(
		self,
		key: &RecordKey,
	) -> Result<RecordObservation<DocumentRead<T>>, ParanoidError> {
		self.handle.get_observation(self.database, key).await
	}

	/// See [`PgDocument::get_with_revision`].
	pub async fn get_with_revision(
		self,
		key: &RecordKey,
	) -> Result<Option<RecordSnapshot<DocumentRead<T>>>, ParanoidError> {
		self.handle.get_with_revision(self.database, key).await
	}

	/// See [`PgDocument::get_many`].
	pub async fn get_many(
		self,
		request: &RecordManyReadRequest,
	) -> Result<RecordManyReadResult<DocumentRead<T>>, ParanoidError> {
		self.handle.get_many(self.database, request).await
	}

	/// See [`PgDocument::read_page`].
	pub async fn read_page(
		self,
		request: &RecordPageRequest,
	) -> Result<RecordPageOutcome<RecordValuePageEntry<DocumentRead<T>>>, ParanoidError> {
		self.handle.read_page(self.database, request).await
	}

	/// Combine typed lookups from one pool, collection and collector.
	pub fn lookup<'a>(
		&'a self,
		key: &'a RecordKey,
	) -> TrackedDocumentLookup<'a, Option<DocumentRead<T>>, D>
	where
		Mode: Sync,
		D: Copy,
	{
		TrackedRead::new(self.handle.lookup(key), self.database)
	}
}

impl<'a, T: 'a, D: Database<Read>> TrackedDocumentLookup<'a, T, D> {
	/// Read all selected documents in one statement.
	pub async fn read(self) -> Result<(T, StateTimestampMicros), ParanoidError> {
		self.handle.read(self.database).await
	}
}

impl<'a, T: 'a, M: crate::db::AccessMode> TrackedDocumentLookup<'a, T, &'a crate::db::Pool<M>> {
	/// Reject lookups that do not share a database, collection and collector.
	pub fn and<U: 'a>(
		self,
		other: TrackedDocumentLookup<'a, U, &'a crate::db::Pool<M>>,
	) -> Result<TrackedDocumentLookup<'a, (T, U), &'a crate::db::Pool<M>>, InvalidInputError> {
		if !std::ptr::eq(self.database, other.database) {
			return Err(InvalidInputError::new(
				"lookup",
				"lookups must use the same pool",
			));
		}
		Ok(TrackedRead::new(
			self.handle.and(other.handle)?,
			self.database,
		))
	}
}
