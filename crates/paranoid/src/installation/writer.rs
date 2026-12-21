//! Shared rolling writer registration. The kind row serializes joining
//! processes, admission and writer cutover. Registration must check every
//! retained representation before publishing the process target.
mod keys;
pub(crate) use keys::{ScopedKey, key_ids};
pub use keys::{WriterKeyVersion, WriterKeys};

use crate::ParanoidError;
use crate::contract::WriterKeyContract;
use crate::contract::constants::REGISTRATION_CLEANUP_BATCH;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::bytea::Bytea;
use crate::db::{PgQualifiedTableName, Tx, Write, owned_portable_query};
use crate::installation::context::RuntimeContext;

/// Maintenance rewrites data under the active policy. Only execution
/// or registration may promote the next writer.
#[derive(Clone, Copy)]
pub(crate) enum Admission {
	Execution,
	/// Serialize the capacity check with writer promotion before reading
	/// membership, so the count and limit always use the same contract.
	ReserveCapacity,
	Maintenance,
}

/// Keep the key used for admission tied to the exact contract being promoted.
pub(crate) struct WriterTarget<'a> {
	bytes: Vec<u8>,
	key: Option<&'a WriterKeyContract>,
}

impl WriterTarget<'_> {
	pub fn differs_from(&self, active: &[u8]) -> bool {
		self.bytes != active
	}
}

pub(crate) trait WriterContract: serde::Serialize {
	fn writer_key(&self) -> Option<&WriterKeyContract>;

	fn writer_target(&self) -> WriterTarget<'_> {
		WriterTarget {
			bytes: serde_json::to_vec(self).expect("writer contracts contain only scalar data"),
			key: self.writer_key(),
		}
	}
}

// The same process can rejoin with the same target and different readers.
// A new registration must never restore an earlier handle's membership.
#[derive(Clone, Copy)]
pub(crate) enum ReaderRegistration {
	Joining,
	Registered(i64),
}

impl ReaderRegistration {
	pub fn id(self) -> Result<i64, ParanoidError> {
		match self {
			Self::Registered(id) => Ok(id),
			Self::Joining => Err(ParanoidError::precondition_failed(
				"registration has not finished",
			)),
		}
	}
}

pub(crate) struct WriterRegistry<'a> {
	pub registration: ReaderRegistration,
	pub ctx: &'a RuntimeContext,
	pub kind: &'a [u8],
	pub protocol: &'a PgQualifiedTableName,
	pub kinds: &'a PgQualifiedTableName,
	pub readers: &'a PgQualifiedTableName,
	pub label: &'static str,
}
impl WriterRegistry<'_> {
	/// Commit a full cleanup batch before starting another transaction.
	/// Recheck storage and reacquire the kind lock each time. Only the final
	/// transaction may validate and publish the new registration.
	pub async fn run_registration(
		&self,
		prepare_fn: impl AsyncFn(&mut Tx<'_, Write>) -> Result<(), ParanoidError>,
		register_fn: impl AsyncFn(&mut Tx<'_, Write>) -> Result<i64, ParanoidError>,
	) -> Result<ReaderRegistration, ParanoidError> {
		use std::ops::ControlFlow;
		loop {
			let progress = self
				.ctx
				.write(&self.ctx.background_pool, self.label, async |tx| {
					prepare_fn(tx).await?;
					self.lock_existing(tx).await?;
					if self.retire_expired(tx).await? == i64::from(REGISTRATION_CLEANUP_BATCH) {
						return Ok::<_, ParanoidError>(ControlFlow::Continue(()));
					}
					Ok(ControlFlow::Break(register_fn(tx).await?))
				})
				.await?;
			if let ControlFlow::Break(id) = progress {
				return Ok(ReaderRegistration::Registered(id));
			}
		}
	}

	pub async fn ensure_kind(
		&self,
		tx: &mut Tx<'_, Write>,
		target: &WriterTarget<'_>,
	) -> Result<(), ParanoidError> {
		let label = self.label;
		let kind = self.kind;
		let sql = audited_sql!(
			"INSERT INTO {kinds} (kind,contract,key_target) VALUES ($1,$2,$3) ON CONFLICT DO NOTHING",
			kinds = self.kinds
		);
		let proposal = WriterKeyContract::encode_target(target.key);
		tx.exec(
			label,
			owned_portable_query(sql)
				.bind_validated(kind)
				.bind_validated(target.bytes.as_slice())
				.bind_validated(proposal.as_slice()),
		)
		.await?;
		Ok(())
	}

	/// A process may rejoin with the active key while another generation
	/// awaits promotion. Only a new proposal can advance the stored target.
	pub async fn register_key(
		&self,
		tx: &mut Tx<'_, Write>,
		stored_target: &[u8],
		active: &impl WriterContract,
		target: &WriterTarget<'_>,
	) -> Result<(), ParanoidError> {
		let prior = WriterKeyContract::decode_target(stored_target)?;
		let key = target.key;
		if key == active.writer_key() || key == prior.as_ref() {
			return Ok(());
		}
		match (&prior, key) {
			(Some(prior), Some(next)) if prior.generation < next.generation => {}
			(Some(_), Some(_)) => {
				return Err(ParanoidError::unsupported_version(
					"writer key choice conflicts with a registered generation",
				));
			}
			_ => {
				return Err(ParanoidError::config_mismatch(
					"writer encryption mode differs",
				));
			}
		}
		let proposal = WriterKeyContract::encode_target(key);
		let kind = self.kind;
		let label = self.label;
		let sql = audited_sql!(
			"UPDATE {kinds} SET key_target=$2 WHERE kind OPERATOR(pg_catalog.=) $1",
			kinds = self.kinds,
		);
		tx.exec(
			label,
			owned_portable_query(sql)
				.bind_validated(kind)
				.bind_validated(proposal.as_slice()),
		)
		.await?;
		Ok(())
	}

	/// Drain writes that began before promotion. A subsequent snapshot
	/// includes all of their retained data.
	async fn lock_existing(&self, tx: &mut Tx<'_, Write>) -> Result<(), ParanoidError> {
		let kind = self.kind;
		let label = self.label;
		let sql = audited_sql!(
			"SELECT 1 FROM {kinds} WHERE kind OPERATOR(pg_catalog.=) $1 FOR UPDATE",
			kinds = self.kinds
		);
		tx.fetch_optional_scalar::<i32>(label, owned_portable_query(sql).bind_validated(kind))
			.await?
			.ok_or_else(|| {
				ParanoidError::precondition_failed("operation kind has no registered writer")
			})?;
		Ok(())
	}

	// A heartbeat can renew the process lease. Remove the membership itself
	// before relying on its absence, even if the lease has already expired.
	// Count the selected page. Concurrent cleanup can delete a row between
	// selection and removal without making the selected page any shorter.
	async fn retire_expired(&self, tx: &mut Tx<'_, Write>) -> Result<i64, ParanoidError> {
		let sql = audited_sql!(
			"WITH expired AS MATERIALIZED (SELECT r.ctid FROM {readers} r WHERE r.kind OPERATOR(pg_catalog.=) $1 AND NOT EXISTS (\
					 SELECT 1 FROM {instances} i WHERE i.instance_id OPERATOR(pg_catalog.=) r.instance_id \
					 AND i.expires_at OPERATOR(pg_catalog.>) {clock}) ORDER BY r.instance_id LIMIT {batch}), \
			 retired AS (DELETE FROM {readers} r USING expired e WHERE r.ctid OPERATOR(pg_catalog.=) e.ctid) \
			 SELECT pg_catalog.count(*) FROM expired",
			readers = self.readers,
			instances = &self.ctx.layout.instances,
			clock = &PgStatementMicrosSql,
			batch = &REGISTRATION_CLEANUP_BATCH,
		);
		Ok(tx
			.fetch_one_scalar::<i64>(
				self.label,
				owned_portable_query(sql).bind_validated(self.kind),
			)
			.await?)
	}

	pub async fn register(
		&self,
		tx: &mut Tx<'_, Write>,
		target: &WriterTarget<'_>,
	) -> Result<i64, ParanoidError> {
		let label = self.label;
		let kind = self.kind;
		let sql = audited_sql!(
			"INSERT INTO {readers} AS registered(kind,instance_id,target) VALUES ($1,$2,$3) \
				 ON CONFLICT(kind,instance_id) DO UPDATE SET target=EXCLUDED.target \
				 WHERE registered.target IS NULL OR registered.target OPERATOR(pg_catalog.=) EXCLUDED.target \
				 RETURNING registration_id",
			readers = self.readers,
		);
		tx.fetch_optional_scalar::<i64>(
			label,
			owned_portable_query(sql)
				.bind_validated(kind)
				.bind_validated(self.ctx.instance_id.as_bytes().as_slice())
				.bind_validated(target.bytes.as_slice()),
		)
		.await?
		.ok_or_else(|| {
			ParanoidError::config_mismatch(
				"one runtime cannot register conflicting targets for the same kind",
			)
		})
	}

	// A registration or a second promotion cannot race this check. An
	// expired process that resumes after cutover must validate the new writer.
	pub async fn promote(
		&self,
		registration_id: i64,
		tx: &mut Tx<'_, Write>,
		active: &impl WriterContract,
		target: &WriterTarget<'_>,
	) -> Result<bool, ParanoidError> {
		// The kind lock protects this exact active contract. Retaining its
		// key leaves a pending rotation untouched. A change of generation
		// or key must match the highest registered choice.
		let retains_active_key = active.writer_key() == target.key;
		// Every remaining target must agree, even when its lease expires
		// after cleanup. In-flight writes may commit until the next
		// registration acquires the exclusive kind lock.
		let proposal = WriterKeyContract::encode_target(target.key);
		let sql = audited_sql!(
			"UPDATE {kinds} SET contract=$2 WHERE kind OPERATOR(pg_catalog.=) $1 AND ($6 OR key_target OPERATOR(pg_catalog.=) $4) AND EXISTS (\
			 SELECT 1 FROM {readers} own JOIN {instances} live ON live.instance_id OPERATOR(pg_catalog.=) own.instance_id \
			 WHERE own.kind OPERATOR(pg_catalog.=) $1 AND own.target OPERATOR(pg_catalog.=) $2 AND own.instance_id OPERATOR(pg_catalog.=) $3 \
			 AND own.registration_id OPERATOR(pg_catalog.=) $5 AND live.expires_at OPERATOR(pg_catalog.>) {clock}) AND NOT EXISTS (\
			 SELECT 1 FROM {readers} r WHERE r.kind OPERATOR(pg_catalog.=) $1 AND r.target OPERATOR(pg_catalog.<>) $2)",
			kinds = self.kinds,
			readers = self.readers,
			instances = &self.ctx.layout.instances,
			clock = &PgStatementMicrosSql,
		);
		Ok(tx
			.exec(
				self.label,
				owned_portable_query(sql)
					.bind_validated(self.kind)
					.bind_validated(target.bytes.as_slice())
					.bind_validated(self.ctx.instance_id.as_bytes().as_slice())
					.bind_validated(proposal.as_slice())
					.bind_validated(registration_id)
					.bind_validated(retains_active_key),
			)
			.await?
			.rows_affected()
			== 1)
	}

	pub async fn lock_admission(
		&self,
		tx: &mut Tx<'_, Write>,
		check_protocol_fn: impl FnOnce(i16) -> Result<(), ParanoidError>,
		admission: Admission,
	) -> Result<Vec<u8>, ParanoidError> {
		let kind = self.kind;
		let label = self.label;
		// Acquire the registration fence before reading membership. A
		// registrar we waited for may have revoked a paused process while
		// its installation heartbeat resumed in another transaction.
		let sql = match admission {
			Admission::ReserveCapacity => audited_sql!(
				"SELECT p.version,k.contract FROM {protocol} p CROSS JOIN {kinds} k \
				 WHERE k.kind OPERATOR(pg_catalog.=) $1 FOR SHARE OF p FOR NO KEY UPDATE OF k",
				protocol = self.protocol,
				kinds = self.kinds,
			),
			Admission::Execution | Admission::Maintenance => audited_sql!(
				"SELECT p.version,k.contract FROM {protocol} p CROSS JOIN {kinds} k \
			 WHERE k.kind OPERATOR(pg_catalog.=) $1 FOR SHARE OF p FOR KEY SHARE OF k",
				protocol = self.protocol,
				kinds = self.kinds,
			),
		};
		let (protocol, Bytea(bytes)) = tx
			.fetch_one_as::<(i16, Bytea)>(label, owned_portable_query(sql).bind_validated(kind))
			.await?;
		check_protocol_fn(protocol)?;
		Ok(bytes)
	}

	pub async fn admit<T: WriterContract>(
		&self,
		tx: &mut Tx<'_, Write>,
		target: &T,
		check_protocol_fn: impl FnOnce(i16) -> Result<(), ParanoidError>,
		admission: Admission,
		validate_fn: impl Fn(&[u8]) -> Result<T, ParanoidError>,
	) -> Result<T, ParanoidError> {
		let kind = self.kind;
		let label = self.label;
		let registration_id = self.registration.id()?;
		let bytes = self
			.lock_admission(tx, check_protocol_fn, admission)
			.await?;
		let target = target.writer_target();
		if !matches!(admission, Admission::Maintenance) && target.differs_from(&bytes) {
			let active = validate_fn(&bytes)?;
			let sql = audited_sql!(
				"SELECT 1 FROM {kinds} WHERE kind OPERATOR(pg_catalog.=) $1 AND contract OPERATOR(pg_catalog.=) $2 FOR NO KEY UPDATE SKIP LOCKED",
				kinds = self.kinds,
			);
			if tx
				.fetch_optional_as::<(i32,)>(
					label,
					owned_portable_query(sql)
						.bind_validated(kind)
						.bind_validated(bytes.as_slice()),
				)
				.await?
				.is_some()
			{
				self.retire_expired(tx).await?;
				self.promote(registration_id, tx, &active, &target).await?;
			}
		}
		let bytes = self.active_contract(tx).await?;
		validate_fn(&bytes)
	}

	// Each role is immutable once added to a registration. Retirement
	// removes the entire row, and the database assigns a fresh ID on insert.
	pub async fn active_contract(&self, tx: &mut Tx<'_, Write>) -> Result<Vec<u8>, ParanoidError> {
		let kind = self.kind;
		let label = self.label;
		let sql = audited_sql!(
			"SELECT k.contract FROM {kinds} k JOIN {readers} r ON r.kind OPERATOR(pg_catalog.=) k.kind \
			 JOIN {instances} i ON i.instance_id OPERATOR(pg_catalog.=) r.instance_id \
			 WHERE k.kind OPERATOR(pg_catalog.=) $1 AND r.instance_id OPERATOR(pg_catalog.=) $2 \
			 AND r.registration_id OPERATOR(pg_catalog.=) $3 AND i.expires_at OPERATOR(pg_catalog.>) {clock}",
			kinds = self.kinds,
			readers = self.readers,
			instances = &self.ctx.layout.instances,
			clock = &PgStatementMicrosSql,
		);
		let (Bytea(bytes),) = tx
			.fetch_optional_as::<(Bytea,)>(
				label,
				owned_portable_query(sql)
					.bind_validated(kind)
					.bind_validated(self.ctx.instance_id.as_bytes().as_slice())
					.bind_validated(self.registration.id()?),
			)
			.await?
			.ok_or_else(|| {
				ParanoidError::precondition_failed("registration expired, reopen the kind")
			})?;
		Ok(bytes)
	}
}

pub(crate) type ReaderPosition = Option<(Vec<u8>, Vec<u8>)>;
pub(crate) async fn reclaim_readers(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	readers: &PgQualifiedTableName,
	label: &'static str,
	max: i64,
	after: &ReaderPosition,
) -> Result<(i64, i64, ReaderPosition), ParanoidError> {
	let sql = audited_sql!(
		"WITH page AS MATERIALIZED (SELECT ctid,kind,instance_id FROM {readers} \
				 WHERE (kind,instance_id) OPERATOR(pg_catalog.>) ($1,$2) ORDER BY kind,instance_id LIMIT $3), \
				 locked AS MATERIALIZED (SELECT r.ctid FROM {readers} r JOIN page p ON r.ctid OPERATOR(pg_catalog.=) p.ctid \
				 WHERE NOT EXISTS (SELECT 1 FROM {instances} i WHERE i.instance_id OPERATOR(pg_catalog.=) p.instance_id) FOR UPDATE OF r SKIP LOCKED), \
				 retired AS (DELETE FROM {readers} r USING locked l WHERE r.ctid OPERATOR(pg_catalog.=) l.ctid RETURNING 1) \
				 SELECT (SELECT pg_catalog.count(*) FROM page),(SELECT pg_catalog.count(*) FROM retired),kind,instance_id \
				 FROM page ORDER BY kind DESC,instance_id DESC LIMIT 1",
		readers = readers,
		instances = &ctx.layout.instances,
	);
	let (kind, id) = after
		.as_ref()
		.map(|(kind, id)| (kind.as_slice(), id.as_slice()))
		.unwrap_or_default();
	let row = tx
		.fetch_optional_as::<(i64, i64, Bytea, Bytea)>(
			label,
			owned_portable_query(sql)
				.bind_validated(kind)
				.bind_validated(id)
				.bind_validated(max),
		)
		.await?;
	Ok(match row {
		Some((examined, deleted, Bytea(kind), Bytea(id))) if examined == max => {
			(examined, deleted, Some((kind, id)))
		}
		Some((examined, deleted, ..)) => (examined, deleted, None),
		None => (0, 0, None),
	})
}
