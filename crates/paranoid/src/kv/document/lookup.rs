//! Heterogeneous reads pair each key with its own codec.

use super::{DocumentRead, Entries, PgDocument, RecordKey, StoredEntry};
use crate::db::{Database, Read};
use crate::kv::{InvalidInputError, ParanoidError, StateTimestampMicros};
use std::sync::Arc;

type Rows = std::iter::Enumerate<std::vec::IntoIter<Option<StoredEntry>>>;
type Decode<'a, T> = Box<dyn FnOnce(&mut Rows) -> Result<T, ParanoidError> + Send + 'a>;

/// A typed read or a pair of reads from one collection. Combine lookups
/// before calling [`Self::read`] to observe one statement snapshot.
pub struct DocumentLookup<'a, T> {
	entries: &'a Entries,
	keys: Vec<RecordKey>,
	decode: Decode<'a, T>,
}

impl<T, C, Mode> PgDocument<T, C, Mode>
where
	C: std::error::Error + Send + Sync + 'static,
	Mode: Sync,
{
	/// Pairs this key with the handle's codec for a heterogeneous observation.
	pub fn lookup<'a>(&'a self, key: &'a RecordKey) -> DocumentLookup<'a, Option<DocumentRead<T>>> {
		DocumentLookup {
			entries: &self.entries,
			keys: vec![key.clone()],
			decode: Box::new(move |rows| {
				let (index, entry) = rows.next().expect("one entry per requested key");
				entry
					.map(|entry| self.decode_stored(key, Some(index), entry))
					.transpose()
			}),
		}
	}
}

impl<'a, T: 'a> DocumentLookup<'a, T> {
	/// Combines lookups from the same runtime and collection. The combined
	/// request must have unique keys and fit in one batch.
	pub fn and<U: 'a>(
		self,
		other: DocumentLookup<'a, U>,
	) -> Result<DocumentLookup<'a, (T, U)>, InvalidInputError> {
		if !Arc::ptr_eq(&self.entries.ctx, &other.entries.ctx)
			|| self.entries.record_context() != other.entries.record_context()
			|| match (&self.entries.reads, &other.entries.reads) {
				(None, None) => false,
				(Some(left), Some(right)) => !left.shares_collection(right),
				_ => true,
			} {
			return Err(InvalidInputError::new(
				"lookup",
				"lookups belong to different runtimes, collections or read collectors",
			));
		}
		let mut keys = self.keys;
		keys.extend(other.keys);
		crate::records::check_many_record_keys(&keys, crate::kv::MAX_MANY_RECORD_ENTRIES)?;
		Ok(DocumentLookup {
			entries: self.entries,
			keys,
			decode: Box::new(move |rows| Ok(((self.decode)(rows)?, (other.decode)(rows)?))),
		})
	}

	/// Reads every key in one statement. An authentication or decoding failure
	/// anywhere discards the entire result. Missing or expired values are absent.
	pub async fn read(
		self,
		database: impl Database<Read>,
	) -> Result<(T, StateTimestampMicros), ParanoidError> {
		let pending = self.entries.pending_read();
		let _work = self.entries.ctx.lifecycle.enter_database_work(&database)?;
		let (rows, observed_at) = self.entries.get_many(database, &self.keys).await?;
		let values = (self.decode)(&mut rows.into_iter().enumerate())?;
		pending.finish(Ok((values, observed_at)))
	}
}
