use super::*;
use crate::db::{AuditedSql, PgIdentifier, PgQualifiedTableName, run_transaction_write};
use crate::installation::bootstrap_lock::acquire_transaction_lock;
use crate::installation::layout::{PgLayout, relation_exists};
use crate::installation::mode::RuntimeMode;

pub(super) struct Storage {
	pub protocol: PgQualifiedTableName,
	pub kinds: PgQualifiedTableName,
	pub readers: PgQualifiedTableName,
	pub windows: PgQualifiedTableName,
	pub receipts: PgQualifiedTableName,
}

fn identifier(name: &str) -> PgIdentifier {
	PgIdentifier::new(name).expect("static mutation identifier")
}
impl Storage {
	pub(super) fn new(layout: &PgLayout) -> Self {
		let table = |name| PgQualifiedTableName::new(layout.schema().clone(), identifier(name));
		Self {
			protocol: table(c::TABLE_MUTATION_PROTOCOL),
			kinds: table(c::TABLE_MUTATION_KINDS),
			readers: table(c::TABLE_MUTATION_READERS),
			windows: table(c::TABLE_MUTATION_WINDOWS),
			receipts: table(c::TABLE_MUTATION_RECEIPTS),
		}
	}
	pub(super) async fn install(ctx: &RuntimeContext) -> Result<Self, ParanoidError> {
		let storage = Self::new(&ctx.layout);
		let label = c::MUTATION_OPEN_LABEL;
		run_transaction_write(&ctx.background_pool, label, async |tx| {
			acquire_transaction_lock(tx).await?;
			ctx.admit(tx).await?;
			if tx.storage_mode() != RuntimeMode::V2Native {
				return Err(ParanoidError::precondition_failed(
					"mutation receipts require native V2 storage after backfill",
				));
			}
			if relation_exists(tx, &storage.protocol).await? {
				return storage.check_protocol(tx, label).await;
			}
			for sql in storage.ddl() {
				tx.exec(label, sql).await?;
			}
			Ok(())
		})
		.await?;
		Ok(storage)
	}
	pub(super) fn check(version: i16) -> Result<(), ParanoidError> {
		if version != c::MUTATION_PROTOCOL {
			return Err(ParanoidError::unsupported_version(
				"unsupported mutation storage protocol",
			));
		}
		Ok(())
	}
	pub(super) async fn check_protocol(
		&self,
		tx: &mut Tx<'_, Write>,
		label: &'static str,
	) -> Result<(), ParanoidError> {
		Self::check(
			tx.fetch_one_scalar(
				label,
				audited_sql!(
					"SELECT version FROM {protocol} FOR SHARE",
					protocol = &self.protocol
				),
			)
			.await?,
		)
	}
	fn ddl(&self) -> Vec<AuditedSql> {
		vec![
			audited_sql!(
				"CREATE TABLE {protocol} (version pg_catalog.int2 PRIMARY KEY)",
				protocol = &self.protocol
			),
			audited_sql!(
				"INSERT INTO {protocol} VALUES ({version})",
				protocol = &self.protocol,
				version = &c::MUTATION_PROTOCOL
			),
			audited_sql!(
				"CREATE TABLE {kinds} (kind pg_catalog.bytea PRIMARY KEY,contract pg_catalog.bytea NOT NULL, key_target pg_catalog.bytea NOT NULL)",
				kinds = &self.kinds
			),
			audited_sql!(
				"CREATE TABLE {readers} (kind pg_catalog.bytea NOT NULL,instance_id pg_catalog.bytea NOT NULL, \
				registration_id pg_catalog.int8 GENERATED ALWAYS AS IDENTITY, \
				target pg_catalog.bytea,recovery pg_catalog.bytea,PRIMARY KEY(kind,instance_id), \
				CHECK (target IS NOT NULL OR recovery IS NOT NULL))",
				readers = &self.readers
			),
			audited_sql!(
				"CREATE TABLE {windows} (id pg_catalog.int8 GENERATED ALWAYS AS IDENTITY PRIMARY KEY, \
				kind pg_catalog.bytea NOT NULL,behavior pg_catalog.int8 NOT NULL,token_key pg_catalog.bytea NOT NULL, \
				phase pg_catalog.int2 NOT NULL,deadline pg_catalog.int8 NOT NULL,recovery_micros pg_catalog.int8 NOT NULL, \
				command_bytes pg_catalog.int8 NOT NULL,outcome_bytes pg_catalog.int8 NOT NULL, \
				capacity pg_catalog.int8 NOT NULL,used pg_catalog.int8 NOT NULL DEFAULT 0, \
				CHECK (phase OPERATOR(pg_catalog.=) ANY(ARRAY[{open},{draining},{recovering},{expired}]::pg_catalog.int2[])), \
				CHECK (used OPERATOR(pg_catalog.>=) 0 AND used OPERATOR(pg_catalog.<=) capacity))",
				windows = &self.windows,
				open = &c::MUTATION_OPEN,
				draining = &c::MUTATION_DRAINING,
				recovering = &c::MUTATION_RECOVERING,
				expired = &c::MUTATION_EXPIRED
			),
			audited_sql!(
				"CREATE INDEX {index} ON {windows}(kind,id)",
				index = &identifier(c::INDEX_MUTATION_WINDOWS),
				windows = &self.windows
			),
			audited_sql!(
				"CREATE INDEX {index} ON {windows}(phase,deadline,id)",
				index = &identifier(c::INDEX_MUTATION_DEADLINES),
				windows = &self.windows
			),
			audited_sql!(
				"CREATE TABLE {receipts} (kind pg_catalog.bytea NOT NULL,window_id pg_catalog.int8 NOT NULL, \
				identity pg_catalog.bytea NOT NULL,decision pg_catalog.int2 NOT NULL, \
				command_version pg_catalog.int4,command pg_catalog.bytea,outcome_version pg_catalog.int4,outcome pg_catalog.bytea, \
				key_tag pg_catalog.bytea,PRIMARY KEY(window_id,identity), \
				CHECK ((decision OPERATOR(pg_catalog.=) {closed} AND command_version IS NULL AND outcome_version IS NULL \
				AND command IS NULL AND outcome IS NULL AND key_tag IS NULL) OR \
				(decision OPERATOR(pg_catalog.=) ANY(ARRAY[{applied},{refused}]::pg_catalog.int2[]) \
				AND command_version IS NOT NULL AND outcome_version IS NOT NULL \
				AND command IS NOT NULL AND outcome IS NOT NULL AND key_tag IS NOT NULL)))",
				receipts = &self.receipts,
				closed = &c::MUTATION_CLOSED,
				applied = &c::MUTATION_APPLIED,
				refused = &c::MUTATION_REFUSED
			),
			audited_sql!(
				"CREATE INDEX {index} ON {receipts}(kind,command_version)",
				index = &identifier(c::INDEX_MUTATION_COMMANDS),
				receipts = &self.receipts
			),
			audited_sql!(
				"CREATE INDEX {index} ON {receipts}(kind,outcome_version)",
				index = &identifier(c::INDEX_MUTATION_OUTCOMES),
				receipts = &self.receipts
			),
			audited_sql!(
				"CREATE INDEX {index} ON {receipts}(kind,key_tag)",
				index = &identifier(c::INDEX_MUTATION_KEYS),
				receipts = &self.receipts
			),
			audited_sql!(
				"CREATE INDEX {index} ON {receipts}(kind,window_id,identity)",
				index = &identifier(c::INDEX_MUTATION_MAINTENANCE),
				receipts = &self.receipts
			),
		]
	}
}
