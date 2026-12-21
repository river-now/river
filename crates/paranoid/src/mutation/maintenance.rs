//! Inspect one kind without exposing private inputs. Version probes seek to
//! the next distinct value in indexed order, independently of receipt count.
use super::codec::{Binding, Identity};
use super::execution::Receipt;
use super::*;
use crate::WriterKeyVersion;
use crate::contract::WriterKeyContract;
use crate::db::AccessMode;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::installation::layout::{PgLayout, relation_exists};
use crate::installation::mode::RuntimeMode;
use crate::installation::writer::key_ids;
use primitives_rs::id::time_sortable::SortableId;

/// Versions promoted together when all live registrations agree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MutationWriterVersions {
	/// Behavior of newly issued tokens.
	pub behavior: BehaviorVersion,
	/// Writer for request bindings.
	pub command: StateCodecVersion,
	/// Writer for terminal outcomes.
	pub outcome: StateCodecVersion,
	/// Diagnostic key identity, scoped to one installation and kind.
	pub writer_key: WriterKeyVersion,
}
impl MutationWriterVersions {
	fn from_stored(Bytea(bytes): Bytea) -> Result<Self, ParanoidError> {
		let contract = MutationContract::decode(&bytes)?;
		Ok(Self {
			behavior: behavior_version(i64::from(contract.behavior))?,
			command: StateCodecVersion::from_stored(contract.command)?,
			outcome: StateCodecVersion::from_stored(contract.outcome)?,
			writer_key: contract.writer_key.version(),
		})
	}
}

/// One snapshot. Registration rechecks compatibility under the writer fence.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct MutationVersionUsage {
	/// Active contract for new windows and storage writes.
	pub active: MutationWriterVersions,
	/// Highest accepted key choice, even if its proposer stopped before activation.
	pub key_target: WriterKeyVersion,
	/// Distinct contracts requested by live participants.
	pub live_targets: Vec<MutationWriterVersions>,
	/// Behaviors still admitting new work.
	pub open_behaviors: Vec<BehaviorVersion>,
	/// Command versions required to detect conflicting reuse.
	pub retained_command_versions: Vec<StateCodecVersion>,
	/// Outcome versions necessary for recovery.
	pub retained_outcome_versions: Vec<StateCodecVersion>,
	/// Keys that can still verify client tokens.
	pub token_key_ids: Vec<[u8; 32]>,
	/// Keys protecting retained records.
	pub receipt_key_ids: Vec<[u8; 32]>,
}

pub(super) enum VersionCheck {
	Register,
	Inspect,
}
pub(super) struct StoredVersions {
	pub active: Bytea,
	pub key_target: Option<Bytea>,
	pub targets: Vec<Bytea>,
	pub recovery_readers: Vec<Bytea>,
	pub behaviors: Vec<i64>,
	pub commands: Vec<i32>,
	pub outcomes: Vec<i32>,
	pub token_keys: Vec<Bytea>,
	pub receipt_keys: Vec<Bytea>,
}
impl Storage {
	pub(super) async fn versions(
		&self,
		tx: &mut Tx<'_, impl AccessMode>,
		layout: &PgLayout,
		kind: &RecordNamespace,
		check: VersionCheck,
	) -> Result<Option<StoredVersions>, ParanoidError> {
		let (label, all) = match check {
			VersionCheck::Register => (c::MUTATION_OPEN_LABEL, true),
			VersionCheck::Inspect => (c::MUTATION_INSPECT_LABEL, false),
		};
		let sql = audited_sql!(
			"WITH RECURSIVE commands(v) AS (\
			(SELECT command_version FROM {receipts} WHERE kind OPERATOR(pg_catalog.=) $1 AND command_version IS NOT NULL ORDER BY command_version LIMIT 1) \
			UNION ALL SELECT later.v FROM commands earlier CROSS JOIN LATERAL (SELECT command_version FROM {receipts} WHERE kind OPERATOR(pg_catalog.=) $1 \
			AND command_version OPERATOR(pg_catalog.>) earlier.v ORDER BY command_version LIMIT 1) later(v)), outcomes(v) AS (\
			(SELECT outcome_version FROM {receipts} WHERE kind OPERATOR(pg_catalog.=) $1 AND outcome_version IS NOT NULL ORDER BY outcome_version LIMIT 1) \
			UNION ALL SELECT later.v FROM outcomes earlier CROSS JOIN LATERAL (SELECT outcome_version FROM {receipts} WHERE kind OPERATOR(pg_catalog.=) $1 \
			AND outcome_version OPERATOR(pg_catalog.>) earlier.v ORDER BY outcome_version LIMIT 1) later(v)), keys(v) AS (\
			(SELECT key_tag FROM {receipts} WHERE kind OPERATOR(pg_catalog.=) $1 AND key_tag IS NOT NULL ORDER BY key_tag LIMIT 1) \
			UNION ALL SELECT later.v FROM keys earlier CROSS JOIN LATERAL (SELECT key_tag FROM {receipts} WHERE kind OPERATOR(pg_catalog.=) $1 \
			AND key_tag OPERATOR(pg_catalog.>) earlier.v ORDER BY key_tag LIMIT 1) later(v)) \
			SELECT ARRAY(SELECT version FROM {protocol}), (SELECT contract FROM {kinds} WHERE kind OPERATOR(pg_catalog.=) $1), \
			  (SELECT key_target FROM {kinds} WHERE kind OPERATOR(pg_catalog.=) $1), \
			ARRAY(SELECT DISTINCT r.target FROM {readers} r LEFT JOIN {instances} i ON i.instance_id OPERATOR(pg_catalog.=) r.instance_id \
			WHERE r.kind OPERATOR(pg_catalog.=) $1 AND r.target IS NOT NULL AND ($2 OR i.expires_at OPERATOR(pg_catalog.>) {clock}) ORDER BY r.target), \
			ARRAY(SELECT DISTINCT recovery FROM {readers} WHERE $2 AND kind OPERATOR(pg_catalog.=) $1 AND recovery IS NOT NULL), \
			ARRAY(SELECT DISTINCT behavior FROM {windows} WHERE kind OPERATOR(pg_catalog.=) $1 AND phase OPERATOR(pg_catalog.=) {open} ORDER BY behavior), \
			ARRAY(SELECT v FROM commands),ARRAY(SELECT v FROM outcomes), \
			ARRAY(SELECT DISTINCT token_key FROM {windows} WHERE kind OPERATOR(pg_catalog.=) $1 AND phase OPERATOR(pg_catalog.<>) {expired} ORDER BY token_key), \
			ARRAY(SELECT v FROM keys)",
			receipts = &self.receipts,
			protocol = &self.protocol,
			kinds = &self.kinds,
			readers = &self.readers,
			instances = &layout.instances,
			clock = &PgStatementMicrosSql,
			windows = &self.windows,
			open = &c::MUTATION_OPEN,
			expired = &c::MUTATION_EXPIRED
		);
		let (
			protocol,
			active,
			key_target,
			targets,
			recovery_readers,
			behaviors,
			commands,
			outcomes,
			token_keys,
			receipt_keys,
		) = tx
			.fetch_one_as::<(
				Vec<i16>,
				Option<Bytea>,
				Option<Bytea>,
				Vec<Bytea>,
				Vec<Bytea>,
				Vec<i64>,
				Vec<i32>,
				Vec<i32>,
				Vec<Bytea>,
				Vec<Bytea>,
			)>(
				label,
				owned_portable_query(sql)
					.bind_validated(kind.as_bytes())
					.bind_validated(all),
			)
			.await?;
		check_protocol(&protocol)?;
		Ok(active.map(|active| StoredVersions {
			active,
			key_target,
			targets,
			recovery_readers,
			behaviors,
			commands,
			outcomes,
			token_keys,
			receipt_keys,
		}))
	}
}
fn check_protocol(versions: &[i16]) -> Result<(), ParanoidError> {
	let [version] = versions else {
		return Err(ParanoidError::unsupported_version(
			"invalid mutation storage protocol",
		));
	};
	Storage::check(*version)
}
pub(crate) async fn inspect_mutation_versions(
	tx: &mut Tx<'_, Read>,
	layout: &PgLayout,
	kind: &RecordNamespace,
) -> Result<Option<MutationVersionUsage>, ParanoidError> {
	let storage = Storage::new(layout);
	if tx.storage_mode() != RuntimeMode::V2Native || !relation_exists(tx, &storage.protocol).await?
	{
		return Ok(None);
	}
	let protocol = tx
		.fetch_one_scalar::<Vec<i16>>(
			c::MUTATION_INSPECT_LABEL,
			audited_sql!(
				"SELECT ARRAY(SELECT version FROM {protocol})",
				protocol = &storage.protocol
			),
		)
		.await?;
	check_protocol(&protocol)?;
	let Some(versions) = storage
		.versions(tx, layout, kind, VersionCheck::Inspect)
		.await?
	else {
		return Ok(None);
	};
	Ok(Some(MutationVersionUsage {
		active: MutationWriterVersions::from_stored(versions.active)?,
		key_target: WriterKeyContract::decode_target(
			&versions.key_target.ok_or_else(invalid_row)?.0,
		)?
		.ok_or_else(invalid_row)?
		.version(),
		live_targets: versions
			.targets
			.into_iter()
			.map(MutationWriterVersions::from_stored)
			.collect::<Result<_, _>>()?,
		open_behaviors: versions
			.behaviors
			.into_iter()
			.map(behavior_version)
			.collect::<Result<_, _>>()?,
		retained_command_versions: StateCodecVersion::retained(versions.commands)?,
		retained_outcome_versions: StateCodecVersion::retained(versions.outcomes)?,
		token_key_ids: key_ids(versions.token_keys),
		receipt_key_ids: key_ids(versions.receipt_keys),
	}))
}

/// Bounded maintenance position scoped to one installation and target.
#[derive(Clone)]
pub struct MutationMaintenanceCursor {
	installation: SortableId,
	kind: RecordNamespace,
	target: MutationContract,
	through: i64,
	window: i64,
	key: Vec<u8>,
}
/// Results of a single committed maintenance batch.
#[must_use]
pub struct MutationMaintenanceBatch {
	/// Rows visited, including explicit closures.
	pub examined: u32,
	/// Stored command and outcome pairs migrated or re-encrypted.
	pub rewritten: u32,
	/// Supply to the same handle until no continuation remains.
	pub continuation: Option<MutationMaintenanceCursor>,
}
impl<M: Mutation, C: Error + Send + Sync + 'static> PgMutation<M, C> {
	/// Verify and migrate a bounded page without changing deadlines, IDs or
	/// outcomes. The process must already be writing its target versions.
	/// A field with an unchanged codec version retains its exact plaintext.
	/// Maintenance cannot replace tokens already in the hands of clients.
	/// Keep their keys through recovery and register without retired keys to
	/// drain writes and check retained data. See [key retirement](crate::WriterKeys).
	pub async fn maintain_payloads(
		&self,
		limit: NonZeroU32,
		after: Option<&MutationMaintenanceCursor>,
	) -> Result<MutationMaintenanceBatch, ParanoidError> {
		crate::installation::expiry::validate_limit(limit)?;
		let operation = &self.inner;
		let _work = operation.work()?;
		let kind = &operation.kind;
		if after.is_some_and(|position| {
			position.installation != operation.ctx.installation_id
				|| position.kind != *kind
				|| position.target != operation.role.target
		}) {
			return Err(ParanoidError::invalid_input(
				"after",
				"cursor belongs to another mutation writer",
			));
		}
		let label = c::MUTATION_MAINTAIN_LABEL;
		operation
			.ctx
			.write(&operation.ctx.background_pool, label, async |tx| {
				operation.maintain_page(tx, limit, after).await
			})
			.await
	}
}
impl<M: Mutation, C: Error + Send + Sync + 'static> Registered<M, C> {
	async fn maintain_page(
		&self,
		tx: &mut Tx<'_, Write>,
		limit: NonZeroU32,
		after: Option<&MutationMaintenanceCursor>,
	) -> Result<MutationMaintenanceBatch, ParanoidError> {
		let label = c::MUTATION_MAINTAIN_LABEL;
		let kind = &self.kind;

		let active = self.admit(tx, label, Admission::Maintenance).await?;
		if active != self.role.target {
			return Err(ParanoidError::precondition_failed(
				"mutation maintenance requires the active writer",
			));
		}
		let storage = &self.storage;
		let mut cursor = match after {
			Some(cursor) => cursor.clone(),
			None => {
				let through = tx
					.fetch_one_scalar::<i64>(
						label,
						owned_portable_query(audited_sql!(
							"SELECT COALESCE(pg_catalog.max(id),0) FROM {windows} WHERE kind OPERATOR(pg_catalog.=) $1",
							windows = &storage.windows
						))
						.bind_validated(kind.as_bytes()),
					)
					.await?;
				MutationMaintenanceCursor {
					installation: self.ctx.installation_id,
					kind: kind.clone(),
					target: active.clone(),
					through,
					window: 0,
					key: Vec::new(),
				}
			}
		};
		let sql = audited_sql!(
			"SELECT window_id,identity FROM {receipts} WHERE kind OPERATOR(pg_catalog.=) $1 \
				AND (window_id,identity) OPERATOR(pg_catalog.>) ($2,$3) AND window_id OPERATOR(pg_catalog.<=) $4 ORDER BY window_id,identity LIMIT $5",
			receipts = &storage.receipts
		);
		let page = tx
			.fetch_all_as::<(i64, Bytea)>(
				label,
				owned_portable_query(sql)
					.bind_validated(kind.as_bytes())
					.bind_validated(cursor.window)
					.bind_validated(cursor.key.as_slice())
					.bind_validated(cursor.through)
					.bind_validated(i64::from(limit.get())),
			)
			.await?;
		let examined = page.len() as u32;
		let mut rewritten = 0;
		for (window, Bytea(key)) in page {
			cursor.window = window;
			cursor.key = key;
			let sql = audited_sql!(
				"SELECT w.behavior,r.decision,r.command_version,r.command,r.outcome_version,r.outcome,r.key_tag,w.command_bytes,w.outcome_bytes \
					FROM {receipts} r JOIN {windows} w ON w.id OPERATOR(pg_catalog.=) r.window_id \
					WHERE r.window_id OPERATOR(pg_catalog.=) $1 AND r.identity OPERATOR(pg_catalog.=) $2 \
					AND r.decision OPERATOR(pg_catalog.<>) {closed} FOR UPDATE OF r",
				receipts = &storage.receipts,
				windows = &storage.windows,
				closed = &c::MUTATION_CLOSED
			);
			let Some((
				behavior,
				decision,
				command_version,
				Bytea(command),
				outcome_version,
				Bytea(outcome),
				Bytea(key_tag),
				command_bytes,
				outcome_bytes,
			)) = tx
				.fetch_optional_as::<(i64, i16, i32, Bytea, i32, Bytea, Bytea, i64, i64)>(
					label,
					owned_portable_query(sql)
						.bind_validated(window)
						.bind_validated(cursor.key.as_slice()),
				)
				.await?
			else {
				continue;
			};
			let id = Identity {
				window,
				behavior: behavior_version(behavior)?,
				key: cursor.key.clone(),
			};
			if !matches!(decision, c::MUTATION_APPLIED | c::MUTATION_REFUSED) {
				return Err(invalid_row());
			}
			let reader = self.protection(&key_tag)?;
			let writer = self.protection(&active.writer_key.tag)?;
			let limits = active
				.clone()
				.with_window_limits((command_bytes, outcome_bytes))?;
			let command = reader.refresh(
				writer,
				&self.role.command,
				Binding {
					id: &id,
					decision,
					role: c::MUTATION_COMMAND,
				},
				(command_version, command),
				(active.command, limits.command_bytes),
			)?;
			let outcome = reader.refresh(
				writer,
				&self.role.outcome,
				Binding {
					id: &id,
					decision,
					role: c::MUTATION_OUTCOME,
				},
				(outcome_version, outcome),
				(active.outcome, limits.outcome_bytes),
			)?;
			if command_version != active.command
				|| outcome_version != active.outcome
				|| key_tag != active.writer_key.tag
			{
				self.store_receipt(
					tx,
					&id,
					Receipt {
						decision,
						command_version: active.command,
						command,
						outcome_version: active.outcome,
						outcome,
						key_tag: active.writer_key.tag.clone(),
					},
					label,
				)
				.await?;
				rewritten += 1;
			}
		}
		Ok(MutationMaintenanceBatch {
			examined,
			rewritten,
			continuation: (examined == limit.get()).then_some(cursor),
		})
	}
}
