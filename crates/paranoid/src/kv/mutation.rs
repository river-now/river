use super::{AtomicMutation, AtomicMutationResult};
use std::any::Any;
use std::fmt;

use futures_core::future::BoxFuture;

use crate::contract::constants::ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT;
use crate::db::{
	BeforeCommitHook, DatabaseError, PgQualifiedTableName, Tx, Write, owned_portable_query,
};

use crate::invalid_input::InvalidInputError;

use super::{
	AtomicLiveMutationCurrent, AtomicMutationCurrent, Duration, MIN_TTL, StateTimestampMicros, Ttl,
};

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
struct PendingV2AbsentLock {
	table: PgQualifiedTableName,
	domain: i16,
	namespace: Vec<u8>,
	key: Vec<u8>,
}

#[derive(Clone, Default)]
struct V2PendingAbsentLocks {
	entries: std::collections::BTreeMap<PendingV2AbsentLock, &'static str>,
}

impl BeforeCommitHook for V2PendingAbsentLocks {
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
			let admitted = tx.try_admitted_storage().is_some();
			let max_format_version = crate::contract::constants::MAX_SUPPORTED_FORMAT_VERSION;
			let mut existing_tables = std::collections::BTreeMap::<String, bool>::new();
			for (entry, label) in self.entries {
				if !admitted {
					let table_key = entry.table.quoted().to_string();
					let exists = match existing_tables.get(&table_key).copied() {
						Some(exists) => exists,
						None => {
							let exists =
								crate::installation::layout::relation_exists(tx, &entry.table)
									.await?;
							existing_tables.insert(table_key, exists);
							exists
						}
					};
					if !exists {
						continue;
					}
				}
				let sql = audited_sql!(
					"DELETE FROM {table} \
					 WHERE domain OPERATOR(pg_catalog.=) $1 \
					   AND namespace OPERATOR(pg_catalog.=) $2 \
					   AND key OPERATOR(pg_catalog.=) $3 \
					   AND expires_at OPERATOR(pg_catalog.=) $4 \
					   AND format_version OPERATOR(pg_catalog.>=) 1 \
					   AND format_version OPERATOR(pg_catalog.<=) {max_format_version}",
					table = &entry.table,
					max_format_version = &max_format_version,
				);
				tx.exec(
					label,
					owned_portable_query(sql)
						.bind_validated(entry.domain)
						.bind_validated(entry.namespace.as_slice())
						.bind_validated(entry.key.as_slice())
						.bind_validated(ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT),
				)
				.await?;
			}
			Ok(())
		})
	}
}

/// Records an uncommitted V2 absent-key lock placeholder row (`expires_at = i64::MIN`) so
/// [`Tx::commit`] deletes it if it still exists. A savepoint rollback can restore
/// the placeholder after a write, so keep the entry until commit.
pub(crate) fn record_v2_absent_lock(
	tx: &mut Tx<'_, Write>,
	table: PgQualifiedTableName,
	domain: i16,
	namespace: &[u8],
	key: &[u8],
	label: &'static str,
) {
	let locks = tx.before_commit_hook_mut::<V2PendingAbsentLocks>();
	locks
		.entries
		.entry(PendingV2AbsentLock {
			table,
			domain,
			namespace: namespace.to_vec(),
			key: key.to_vec(),
		})
		.or_insert(label);
}

#[derive(Debug, thiserror::Error)]
#[error("TTL expiration exceeds the signed timestamp domain")]
pub(crate) struct ExpirationOverflowError;

impl<'a> AtomicMutationCurrent<'a> {
	pub(crate) const fn new(
		live_value: Option<&'a [u8]>,
		observed_at: StateTimestampMicros,
	) -> Self {
		Self {
			live_value,
			observed_at,
		}
	}

	/// Returns the live value observed while the key lock is held.
	pub fn live_value(&self) -> Option<&'a [u8]> {
		self.live_value
	}

	/// Reports whether a live value exists while the key lock is held.
	pub fn has_live_value(&self) -> bool {
		self.live_value.is_some()
	}

	/// Returns the database timestamp observed after the key lock was acquired.
	pub fn observed_at(&self) -> StateTimestampMicros {
		self.observed_at
	}
}

impl<'a> AtomicLiveMutationCurrent<'a> {
	pub(crate) const fn new(live_value: &'a [u8], observed_at: StateTimestampMicros) -> Self {
		Self {
			live_value,
			observed_at,
		}
	}

	/// Returns the live value observed while the key lock is held.
	pub fn live_value(&self) -> &'a [u8] {
		self.live_value
	}

	/// Returns the database timestamp observed after the key lock was acquired.
	pub fn observed_at(&self) -> StateTimestampMicros {
		self.observed_at
	}
}

impl Ttl {
	pub(crate) fn expiration_at(
		self,
		observed_at: crate::records::StateTimestampMicros,
	) -> Result<Option<crate::records::StateTimestampMicros>, ExpirationOverflowError> {
		self.positive_micros()
			.map(|duration| {
				observed_at
					.as_i64()
					.checked_add(duration)
					.map(crate::records::StateTimestampMicros::new)
					.ok_or(ExpirationOverflowError)
			})
			.transpose()
	}
	/// TTL value for non-expiring rows.
	pub const NO_EXPIRATION: Self = Self { micros: None };

	/// Accepts durations from [`MIN_TTL`] through [`super::MAX_TTL`] and rounds
	/// positive fractions of a microsecond up to the next microsecond.
	pub fn expires_after(duration: Duration) -> Result<Self, InvalidInputError> {
		if !(MIN_TTL..=super::MAX_TTL).contains(&duration) {
			return Err(InvalidInputError::new(
				"ttl",
				format!("TTL must be between {MIN_TTL:?} and {:?}", super::MAX_TTL),
			));
		}
		let micros = primitives_rs::time::duration_to_ceil_micros_i64(duration)
			.expect("a TTL in the supported range fits in signed microseconds");
		Ok(Self {
			micros: std::num::NonZeroI64::new(micros),
		})
	}

	/// Returns this TTL as positive microseconds, or `None` when it does not expire.
	pub fn positive_micros(self) -> Option<i64> {
		self.micros.map(std::num::NonZeroI64::get)
	}
}

impl fmt::Debug for AtomicMutationCurrent<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("AtomicMutationCurrent")
			.field("byte_len", &self.live_value.map(<[u8]>::len))
			.field("observed_at", &self.observed_at)
			.finish()
	}
}

impl fmt::Debug for AtomicLiveMutationCurrent<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("AtomicLiveMutationCurrent")
			.field("byte_len", &self.live_value.len())
			.field("observed_at", &self.observed_at)
			.finish()
	}
}

impl fmt::Debug for AtomicMutation {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::KeepExisting => f.write_str("KeepExisting"),
			Self::Delete => f.write_str("Delete"),
			Self::SetBytes { value, ttl } => f
				.debug_struct("SetBytes")
				.field("byte_len", &value.len())
				.field("ttl", ttl)
				.finish(),
			Self::SetBytesPreservingExpiration { value } => f
				.debug_struct("SetBytesPreservingExpiration")
				.field("byte_len", &value.len())
				.finish(),
		}
	}
}

impl fmt::Debug for AtomicMutationResult {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("AtomicMutationResult")
			.field(
				"previous_byte_len",
				&self.previous_live_value.as_ref().map(Vec::len),
			)
			.field("outcome", &self.outcome)
			.finish()
	}
}
