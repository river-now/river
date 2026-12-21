use super::*;
use crate::db::{AuditedSql, PgIdentifier, PgQualifiedTableName, Tx, run_transaction_write};
use crate::installation::bootstrap_lock::acquire_transaction_lock;
use crate::installation::layout::{PgLayout, relation_exists};
use crate::installation::mode::RuntimeMode;

pub(super) struct Storage {
	pub protocol: PgQualifiedTableName,
	pub kinds: PgQualifiedTableName,
	pub readers: PgQualifiedTableName,
	pub machines: PgQualifiedTableName,
	pub inbox: PgQualifiedTableName,
	pub attempts: PgQualifiedTableName,
	pub wakeups: PgQualifiedTableName,
	pub wake_cursor: super::wakeups::SharedCursor,
}

fn identifier(name: &str) -> PgIdentifier {
	PgIdentifier::new(name).expect("static machine identifier")
}

pub(crate) fn machine_table(layout: &PgLayout) -> PgQualifiedTableName {
	PgQualifiedTableName::new(
		layout.schema().clone(),
		identifier(c::TABLE_PARANOID_MACHINES),
	)
}

impl Storage {
	pub(super) fn new(layout: &PgLayout) -> Self {
		let table = |name| PgQualifiedTableName::new(layout.schema().clone(), identifier(name));
		Self {
			protocol: table(c::TABLE_MACHINE_PROTOCOL),
			kinds: table(c::TABLE_MACHINE_KINDS),
			readers: table(c::TABLE_MACHINE_READERS),
			machines: machine_table(layout),
			inbox: table(c::TABLE_MACHINE_INBOX),
			attempts: table(c::TABLE_MACHINE_ATTEMPTS),
			wakeups: table(c::TABLE_MACHINE_WAKEUPS),
			wake_cursor: Default::default(),
		}
	}

	pub(super) async fn install(ctx: &RuntimeContext) -> Result<Self, ParanoidError> {
		let storage = Self::new(&ctx.layout);
		let label = c::MACHINE_OPEN_LABEL;
		run_transaction_write(&ctx.background_pool, label, async |tx| {
			acquire_transaction_lock(tx).await?;
			ctx.admit(tx).await?;
			if tx.storage_mode() != RuntimeMode::V2Native {
				return Err(ParanoidError::precondition_failed(
					"state machines require native V2 storage after backfill",
				));
			}
			if relation_exists(tx, &storage.protocol).await? {
				return storage.check_protocol(tx).await;
			}
			for sql in storage.ddl().into_iter().chain(storage.wakeup_ddl()) {
				tx.exec(label, sql).await?;
			}
			Ok(())
		})
		.await?;
		Ok(storage)
	}

	pub(super) fn check(version: i16) -> Result<(), ParanoidError> {
		if version != c::MACHINE_PROTOCOL {
			return Err(ParanoidError::unsupported_version(
				"unsupported machine storage protocol",
			));
		}
		Ok(())
	}

	pub(super) async fn check_protocol(&self, tx: &mut Tx<'_, Write>) -> Result<(), ParanoidError> {
		Self::check(
			tx.fetch_one_scalar(
				c::MACHINE_ADMIT_LABEL,
				audited_sql!(
					"SELECT version FROM {protocol} FOR SHARE",
					protocol = &self.protocol
				),
			)
			.await?,
		)
	}

	fn wakeup_ddl(&self) -> [AuditedSql; 2] {
		[
			audited_sql!(
				"CREATE TABLE {wakeups} (kind pg_catalog.bytea NOT NULL, id pg_catalog.bytea NOT NULL, \
				 generation pg_catalog.bytea NOT NULL, revision pg_catalog.bytea NOT NULL, \
				 wait_generation pg_catalog.bytea NOT NULL, dependency pg_catalog.bytea NOT NULL, \
				 PRIMARY KEY (kind,id,dependency), \
				 FOREIGN KEY (kind,id) REFERENCES {machines} (kind,id) ON DELETE CASCADE)",
				wakeups = &self.wakeups,
				machines = &self.machines
			),
			audited_sql!(
				"CREATE INDEX {index} ON {wakeups} (kind,dependency,id)",
				index = &identifier(c::INDEX_MACHINE_WAKEUPS),
				wakeups = &self.wakeups
			),
		]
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
				version = &c::MACHINE_PROTOCOL
			),
			audited_sql!(
				"CREATE TABLE {kinds} (kind pg_catalog.bytea PRIMARY KEY, contract pg_catalog.bytea NOT NULL, key_target pg_catalog.bytea NOT NULL, \
				 retained_operations pg_catalog.int8 CHECK (retained_operations OPERATOR(pg_catalog.>=) 0))",
				kinds = &self.kinds
			),
			audited_sql!(
				"CREATE TABLE {readers} (kind pg_catalog.bytea NOT NULL, instance_id pg_catalog.bytea NOT NULL, \
				 registration_id pg_catalog.int8 GENERATED ALWAYS AS IDENTITY, \
				 target pg_catalog.bytea NOT NULL, \
				 PRIMARY KEY (kind, instance_id))",
				readers = &self.readers,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {readers} (instance_id)",
				index = &identifier(c::INDEX_MACHINE_READERS),
				readers = &self.readers
			),
			audited_sql!(
				"CREATE TABLE {machines} (kind pg_catalog.bytea NOT NULL, id pg_catalog.bytea NOT NULL, \
				 generation pg_catalog.bytea NOT NULL, revision pg_catalog.bytea NOT NULL, behavior pg_catalog.int8 NOT NULL, \
				 checkpoint pg_catalog.bytea NOT NULL, state_version pg_catalog.int4 NOT NULL, \
				 max_checkpoint_bytes pg_catalog.int8 CHECK (max_checkpoint_bytes OPERATOR(pg_catalog.>) 0), \
				 key_tag pg_catalog.bytea GENERATED ALWAYS AS (CASE WHEN pg_catalog.get_byte(checkpoint,0) OPERATOR(pg_catalog.<>) {plain} \
				 THEN pg_catalog.substr(checkpoint,2,{tag_bytes}) END) STORED, \
				 due_at pg_catalog.int8, ready pg_catalog.bool NOT NULL, attempt_id pg_catalog.bytea, \
				 wait_generation pg_catalog.bytea, wait_registration pg_catalog.bytea, wait_recheck pg_catalog.int8, \
				 deadline pg_catalog.int8, accepts_inbox pg_catalog.bool NOT NULL, \
				 retention_due_at pg_catalog.int8, terminal_writer pg_catalog.xid8, \
				 CHECK (terminal_writer IS NULL OR retention_due_at IS NOT NULL), \
				 capacity pg_catalog.int8 NOT NULL, receipt_capacity pg_catalog.int8 NOT NULL, \
				 terminal_micros pg_catalog.int8 NOT NULL, receipt_micros pg_catalog.int8 NOT NULL, \
				 reservations pg_catalog.int8 NOT NULL DEFAULT 0, retained_children pg_catalog.int8 NOT NULL DEFAULT 0, \
				 parent_kind pg_catalog.bytea, parent_id pg_catalog.bytea, parent_generation pg_catalog.bytea, \
				 retain_result pg_catalog.bool NOT NULL, PRIMARY KEY (kind,id), \
				 CHECK (pg_catalog.octet_length(id) OPERATOR(pg_catalog.=) 16 AND \
				 pg_catalog.octet_length(generation) OPERATOR(pg_catalog.=) 16), \
				 CHECK ((wait_generation IS NULL AND wait_registration IS NULL AND wait_recheck IS NULL) OR \
				 (wait_generation IS NOT NULL AND pg_catalog.octet_length(wait_generation) OPERATOR(pg_catalog.=) 16 \
				 AND due_at IS NOT NULL AND deadline IS NOT NULL AND wait_recheck IS NOT NULL AND retention_due_at IS NULL \
				 AND attempt_id IS NULL AND due_at OPERATOR(pg_catalog.<=) wait_recheck AND wait_recheck OPERATOR(pg_catalog.<=) deadline \
				 AND pg_catalog.octet_length(wait_registration) OPERATOR(pg_catalog.<=) {registration_bytes})), \
				 CHECK (NOT ready OR due_at IS NOT NULL), \
				 CHECK (attempt_id IS NULL OR (due_at IS NOT NULL AND NOT accepts_inbox AND retention_due_at IS NULL)), \
				 CHECK (reservations OPERATOR(pg_catalog.>=) 0 AND retained_children OPERATOR(pg_catalog.>=) 0))",
				machines = &self.machines,
				registration_bytes = &(c::MACHINE_REGISTRATION_MAX_BYTES as i32),
				plain = &i32::from(c::MACHINE_PLAIN),
				tag_bytes = &(primitives_rs::crypto::mac::TAG_LEN as i32),
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (kind,key_tag)",
				index = &identifier(c::INDEX_MACHINE_STATE_KEY),
				table = &self.machines
			),
			audited_sql!(
				"CREATE INDEX {index} ON {machines} (kind,due_at,id) WHERE due_at IS NOT NULL",
				index = &identifier(c::INDEX_MACHINE_DUE),
				machines = &self.machines
			),
			audited_sql!(
				"CREATE INDEX {index} ON {machines} (kind,due_at,id) WHERE ready",
				index = &identifier(c::INDEX_MACHINE_READY),
				machines = &self.machines
			),
			audited_sql!(
				"CREATE INDEX {index} ON {machines} (retention_due_at,kind,id) WHERE retention_due_at IS NOT NULL",
				index = &identifier(c::INDEX_MACHINE_TERMINAL),
				machines = &self.machines
			),
			audited_sql!(
				"CREATE TABLE {inbox} (kind pg_catalog.bytea NOT NULL, id pg_catalog.bytea NOT NULL, \
				 child pg_catalog.bool NOT NULL, key pg_catalog.bytea NOT NULL, \
				 seq pg_catalog.int8 GENERATED ALWAYS AS IDENTITY, arrived_at pg_catalog.int8 NOT NULL, \
				 payload pg_catalog.bytea, signal_version pg_catalog.int4, expected_revision pg_catalog.bytea, \
				 key_tag pg_catalog.bytea GENERATED ALWAYS AS (CASE WHEN pg_catalog.get_byte(payload,0) OPERATOR(pg_catalog.<>) {plain} \
				 THEN pg_catalog.substr(payload,2,{tag_bytes}) END) STORED, \
				 terminal pg_catalog.int2, consumed_until pg_catalog.int8, PRIMARY KEY(kind,id,child,key))",
				inbox = &self.inbox,
				plain = &i32::from(c::MACHINE_PLAIN),
				tag_bytes = &(primitives_rs::crypto::mac::TAG_LEN as i32),
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (kind,key_tag)",
				index = &identifier(c::INDEX_MACHINE_SIGNAL_KEY),
				table = &self.inbox
			),
			audited_sql!(
				"CREATE INDEX {index} ON {inbox} (kind,id,seq) WHERE consumed_until IS NULL",
				index = &identifier(c::INDEX_MACHINE_INBOX),
				inbox = &self.inbox
			),
			audited_sql!(
				"CREATE INDEX {index} ON {inbox} (consumed_until,seq) WHERE consumed_until IS NOT NULL",
				index = &identifier(c::INDEX_MACHINE_RECEIPTS),
				inbox = &self.inbox
			),
			audited_sql!(
				"CREATE TABLE {attempts} (kind pg_catalog.bytea NOT NULL, id pg_catalog.bytea NOT NULL, \
				 operation_id pg_catalog.bytea NOT NULL, \
				 verifier pg_catalog.bytea, idempotent pg_catalog.bool NOT NULL, \
				 first_dispatch pg_catalog.bytea, last_dispatch pg_catalog.bytea, \
				 CHECK ((first_dispatch IS NULL) OPERATOR(pg_catalog.=) (last_dispatch IS NULL)), \
				 request pg_catalog.bytea NOT NULL, effect_version pg_catalog.int4 NOT NULL, \
				 key_tag pg_catalog.bytea GENERATED ALWAYS AS (CASE WHEN pg_catalog.get_byte(request,0) OPERATOR(pg_catalog.<>) {plain} \
				 THEN pg_catalog.substr(request,2,{tag_bytes}) END) STORED, \
				 fence pg_catalog.int8 GENERATED ALWAYS AS IDENTITY (MINVALUE -9223372036854775808 MAXVALUE -1 START WITH -9223372036854775808), \
				 PRIMARY KEY(kind,id))",
				attempts = &self.attempts,
				plain = &i32::from(c::MACHINE_PLAIN),
				tag_bytes = &(primitives_rs::crypto::mac::TAG_LEN as i32),
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (kind,key_tag)",
				index = &identifier(c::INDEX_MACHINE_EFFECT_KEY),
				table = &self.attempts
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (kind, behavior)",
				index = &identifier(c::INDEX_MACHINE_BEHAVIOR),
				table = &self.machines
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (kind, state_version)",
				index = &identifier(c::INDEX_MACHINE_STATE),
				table = &self.machines
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (kind, signal_version)",
				index = &identifier(c::INDEX_MACHINE_SIGNAL),
				table = &self.inbox
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (kind, effect_version)",
				index = &identifier(c::INDEX_MACHINE_EFFECT),
				table = &self.attempts
			),
		]
	}
}
