//! Registration and read-only observation use the same snapshot of a kind.
use super::*;
use crate::WriterKeyVersion;
use crate::contract::WriterKeyContract;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::{AccessMode, PgIdentifier, Tx};
use crate::installation::layout::{PgLayout, relation_exists};
use crate::installation::mode::RuntimeMode;
use crate::installation::writer::key_ids;

/// Versions selected together when a deployment becomes the active writer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MachineWriterVersions {
	/// Behavior assigned to new instances. Existing instances retain theirs.
	pub behavior: BehaviorVersion,
	/// Checkpoint writer.
	pub state: StateCodecVersion,
	/// Inbox writer.
	pub signal: Option<StateCodecVersion>,
	/// External request writer.
	pub effect: Option<StateCodecVersion>,
	/// Active or proposed key for encrypted payloads.
	pub writer_key: Option<WriterKeyVersion>,
}

/// A single database snapshot of one kind's version requirements.
/// Versions can still change after inspection. Registration rechecks compatibility
/// under the writer lock before admitting a new deployment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MachineVersionUsage {
	/// The active contract persists even when no workers are registered.
	pub active: MachineWriterVersions,
	/// Highest accepted key choice, even if its proposer stopped before activation.
	pub key_target: Option<WriterKeyVersion>,
	/// Distinct targets of deployments with unexpired registrations.
	pub live_targets: Vec<MachineWriterVersions>,
	/// All retained behaviors, including dormant and terminal instances.
	pub retained_behaviors: Vec<BehaviorVersion>,
	/// Distinct checkpoint representations still stored.
	pub retained_state_versions: Vec<StateCodecVersion>,
	/// Includes consumed signals retained for deduplication.
	pub retained_signal_versions: Vec<StateCodecVersion>,
	/// Includes outstanding and uncertain external requests.
	pub retained_effect_versions: Vec<StateCodecVersion>,
	/// Keys protecting checkpoints, signal receipts and outstanding requests.
	pub retained_key_ids: Vec<[u8; 32]>,
}

impl MachineWriterVersions {
	fn from_contract(Bytea(bytes): Bytea) -> Result<Self, ParanoidError> {
		let contract = MachineContract::decode(&bytes)?;
		Ok(Self {
			behavior: behavior_version(i64::from(contract.behavior))?,
			state: StateCodecVersion::from_stored(contract.state)?,
			signal: contract
				.signal
				.map(|slot| StateCodecVersion::from_stored(slot.version))
				.transpose()?,
			effect: contract
				.effect
				.map(|slot| StateCodecVersion::from_stored(slot.version))
				.transpose()?,
			writer_key: contract.writer_key.as_ref().map(WriterKeyContract::version),
		})
	}
}

pub(crate) async fn inspect_machine_versions(
	tx: &mut Tx<'_, Read>,
	layout: &PgLayout,
	kind: &RecordNamespace,
) -> Result<Option<MachineVersionUsage>, ParanoidError> {
	let storage = Storage::new(layout);
	if tx.storage_mode() != RuntimeMode::V2Native || !relation_exists(tx, &storage.protocol).await?
	{
		return Ok(None);
	}
	// A fresh installation of another protocol need not have our tables.
	// Check before PostgreSQL resolves their names, then check again in the
	// usage snapshot in case the protocol changed between statements.
	let protocol = tx
		.fetch_one_scalar::<Vec<i16>>(
			c::MACHINE_INSPECT_VERSIONS_LABEL,
			audited_sql!(
				"SELECT ARRAY(SELECT version FROM {protocol})",
				protocol = &storage.protocol,
			),
		)
		.await?;
	check_protocol(&protocol)?;
	let Some(versions) = storage
		.versions(tx, layout, kind, VersionCheck::Inspection)
		.await?
	else {
		return Ok(None);
	};
	Ok(Some(MachineVersionUsage {
		active: MachineWriterVersions::from_contract(versions.active)?,
		key_target: WriterKeyContract::decode_target(
			&versions.key_target.ok_or_else(invalid_row)?.0,
		)?
		.as_ref()
		.map(WriterKeyContract::version),
		live_targets: versions
			.targets
			.into_iter()
			.map(MachineWriterVersions::from_contract)
			.collect::<Result<_, _>>()?,
		retained_behaviors: versions
			.behaviors
			.into_iter()
			.map(behavior_version)
			.collect::<Result<_, _>>()?,
		retained_state_versions: StateCodecVersion::retained(versions.states)?,
		retained_signal_versions: StateCodecVersion::retained(versions.signals)?,
		retained_effect_versions: StateCodecVersion::retained(versions.effects)?,
		retained_key_ids: key_ids(versions.keys),
	}))
}

fn check_protocol(protocol: &[i16]) -> Result<(), ParanoidError> {
	let [version] = protocol else {
		return Err(ParanoidError::unsupported_version(
			"invalid machine storage protocol",
		));
	};
	Storage::check(*version)
}

pub(super) struct StoredVersions {
	pub active: Bytea,
	pub key_target: Option<Bytea>,
	pub targets: Vec<Bytea>,
	pub behaviors: Vec<i64>,
	pub states: Vec<i32>,
	pub signals: Vec<i32>,
	pub effects: Vec<i32>,
	pub keys: Vec<Bytea>,
}

pub(super) enum VersionCheck {
	Inspection,
	Registration,
}

impl Storage {
	// Each recursive step seeks to the next distinct value in a (kind, version)
	// index. One statement prevents a promotion or cleanup from splitting the
	// observation across different snapshots under READ COMMITTED.
	pub(super) async fn versions(
		&self,
		tx: &mut Tx<'_, impl AccessMode>,
		layout: &PgLayout,
		kind: &RecordNamespace,
		check: VersionCheck,
	) -> Result<Option<StoredVersions>, ParanoidError> {
		// Registration already retired expired memberships under the kind
		// lock. Include every remaining target, even if a process's heartbeat
		// lapses between that retirement and this statement.
		let (label, all_registered) = match check {
			VersionCheck::Inspection => (c::MACHINE_INSPECT_VERSIONS_LABEL, false),
			VersionCheck::Registration => (c::MACHINE_OPEN_LABEL, true),
		};
		let column = |name| PgIdentifier::new(name).expect("static version column");
		let sql = audited_sql!(
			"WITH RECURSIVE behaviors(v) AS (\
			 (SELECT {behavior} FROM {machines} WHERE kind OPERATOR(pg_catalog.=) $1 ORDER BY {behavior} LIMIT 1) \
			 UNION ALL SELECT later.v FROM behaviors earlier CROSS JOIN LATERAL (\
			  SELECT {behavior} FROM {machines} WHERE kind OPERATOR(pg_catalog.=) $1 AND {behavior} OPERATOR(pg_catalog.>) earlier.v \
			  ORDER BY {behavior} LIMIT 1) later(v)), \
			 states(v) AS (\
			 (SELECT {state} FROM {machines} WHERE kind OPERATOR(pg_catalog.=) $1 ORDER BY {state} LIMIT 1) \
			 UNION ALL SELECT later.v FROM states earlier CROSS JOIN LATERAL (\
			  SELECT {state} FROM {machines} WHERE kind OPERATOR(pg_catalog.=) $1 AND {state} OPERATOR(pg_catalog.>) earlier.v \
			  ORDER BY {state} LIMIT 1) later(v)), \
			 signals(v) AS (\
			 (SELECT {signal} FROM {inbox} WHERE kind OPERATOR(pg_catalog.=) $1 AND {signal} IS NOT NULL ORDER BY {signal} LIMIT 1) \
			 UNION ALL SELECT later.v FROM signals earlier CROSS JOIN LATERAL (\
			  SELECT {signal} FROM {inbox} WHERE kind OPERATOR(pg_catalog.=) $1 AND {signal} OPERATOR(pg_catalog.>) earlier.v \
			  ORDER BY {signal} LIMIT 1) later(v)), \
			 effects(v) AS (\
			 (SELECT {effect} FROM {attempts} WHERE kind OPERATOR(pg_catalog.=) $1 ORDER BY {effect} LIMIT 1) \
			 UNION ALL SELECT later.v FROM effects earlier CROSS JOIN LATERAL (\
			  SELECT {effect} FROM {attempts} WHERE kind OPERATOR(pg_catalog.=) $1 AND {effect} OPERATOR(pg_catalog.>) earlier.v \
			  ORDER BY {effect} LIMIT 1) later(v)), \
			 state_keys(v) AS (\
			 (SELECT key_tag FROM {machines} WHERE kind OPERATOR(pg_catalog.=) $1 AND key_tag IS NOT NULL ORDER BY key_tag LIMIT 1) \
			 UNION ALL SELECT later.v FROM state_keys earlier CROSS JOIN LATERAL (\
			  SELECT key_tag FROM {machines} WHERE kind OPERATOR(pg_catalog.=) $1 AND key_tag OPERATOR(pg_catalog.>) earlier.v \
			  ORDER BY key_tag LIMIT 1) later(v)), \
			 signal_keys(v) AS (\
			 (SELECT key_tag FROM {inbox} WHERE kind OPERATOR(pg_catalog.=) $1 AND key_tag IS NOT NULL ORDER BY key_tag LIMIT 1) \
			 UNION ALL SELECT later.v FROM signal_keys earlier CROSS JOIN LATERAL (\
			  SELECT key_tag FROM {inbox} WHERE kind OPERATOR(pg_catalog.=) $1 AND key_tag OPERATOR(pg_catalog.>) earlier.v \
			  ORDER BY key_tag LIMIT 1) later(v)), \
			 effect_keys(v) AS (\
			 (SELECT key_tag FROM {attempts} WHERE kind OPERATOR(pg_catalog.=) $1 AND key_tag IS NOT NULL ORDER BY key_tag LIMIT 1) \
			 UNION ALL SELECT later.v FROM effect_keys earlier CROSS JOIN LATERAL (\
			  SELECT key_tag FROM {attempts} WHERE kind OPERATOR(pg_catalog.=) $1 AND key_tag OPERATOR(pg_catalog.>) earlier.v \
			  ORDER BY key_tag LIMIT 1) later(v)) \
			 SELECT ARRAY(SELECT version FROM {protocol}), \
			  (SELECT contract FROM {kinds} WHERE kind OPERATOR(pg_catalog.=) $1), \
			  (SELECT key_target FROM {kinds} WHERE kind OPERATOR(pg_catalog.=) $1), \
			  ARRAY(SELECT DISTINCT r.target FROM {readers} r LEFT JOIN {instances} i \
			    ON i.instance_id OPERATOR(pg_catalog.=) r.instance_id \
			    WHERE r.kind OPERATOR(pg_catalog.=) $1 AND ($2 OR i.expires_at OPERATOR(pg_catalog.>) {clock}) ORDER BY r.target), \
			  ARRAY(SELECT v FROM behaviors ORDER BY v), ARRAY(SELECT v FROM states), \
			  ARRAY(SELECT v FROM signals), ARRAY(SELECT v FROM effects), \
			  ARRAY(SELECT v FROM state_keys UNION SELECT v FROM signal_keys UNION SELECT v FROM effect_keys ORDER BY v)",
			behavior = &column(c::MACHINE_BEHAVIOR_COLUMN),
			state = &column(c::MACHINE_STATE_COLUMN),
			signal = &column(c::MACHINE_SIGNAL_COLUMN),
			effect = &column(c::MACHINE_EFFECT_COLUMN),
			protocol = &self.protocol,
			kinds = &self.kinds,
			readers = &self.readers,
			instances = &layout.instances,
			machines = &self.machines,
			inbox = &self.inbox,
			attempts = &self.attempts,
			clock = &PgStatementMicrosSql,
		);
		let (protocol, active, key_target, targets, behaviors, states, signals, effects, keys) = tx
			.fetch_one_as::<(
				Vec<i16>,
				Option<Bytea>,
				Option<Bytea>,
				Vec<Bytea>,
				Vec<i64>,
				Vec<i32>,
				Vec<i32>,
				Vec<i32>,
				Vec<Bytea>,
			)>(
				label,
				owned_portable_query(sql)
					.bind_validated(kind.as_bytes())
					.bind_validated(all_registered),
			)
			.await?;
		check_protocol(&protocol)?;
		Ok(active.map(|active| StoredVersions {
			active,
			key_target,
			targets,
			behaviors,
			states,
			signals,
			effects,
			keys,
		}))
	}
}
