//! Physical table and index layout of a Paranoid PostgreSQL installation.
//!
//! An application names only the PostgreSQL schema. Paranoid exclusively owns every table,
//! column, constraint, and index inside that schema.

use crate::ParanoidError;
use crate::contract::constants as c;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::{
	AccessMode, AuditedSql, DatabaseError, PgIdentifier, PgQualifiedTableName, PgSchemaName,
	PortableQuery, SqlTemplate, Tx, Write, owned_portable_query, sql_template,
};

/// All 11 dedicated typed PostgreSQL tables and built-in indexes owned by a V2 installation.
#[derive(Clone, Debug)]
pub(crate) struct PgLayout {
	schema: PgSchemaName,
	pub(crate) installation: PgQualifiedTableName,
	pub(crate) instances: PgQualifiedTableName,
	pub(crate) kv: PgQualifiedTableName,
	pub(crate) counters: PgQualifiedTableName,
	pub(crate) leases: PgQualifiedTableName,
	pub(crate) gates: PgQualifiedTableName,
	pub(crate) gate_permits: PgQualifiedTableName,
	pub(crate) rate_limit_groups: PgQualifiedTableName,
	pub(crate) rate_limit_buckets: PgQualifiedTableName,
	pub(crate) topic_events: PgQualifiedTableName,
	pub(crate) queue_jobs: PgQualifiedTableName,
	pub(crate) instances_expires_at_index: PgIdentifier,
	pub(crate) kv_cache_epoch_index: PgIdentifier,
	pub(crate) kv_global_expiry_index: PgIdentifier,
	pub(crate) kv_expires_at_index: PgIdentifier,
	pub(crate) rate_limit_buckets_global_expiry_index: PgIdentifier,
	pub(crate) rate_limit_buckets_expires_at_index: PgIdentifier,
	pub(crate) topic_events_global_expiry_index: PgIdentifier,
	pub(crate) topic_events_expires_at_index: PgIdentifier,
	pub(crate) queue_jobs_active_dedupe_index: PgIdentifier,
	pub(crate) queue_jobs_pending_due_index: PgIdentifier,
	pub(crate) queue_jobs_pending_task_due_index: PgIdentifier,
	pub(crate) queue_jobs_running_heartbeat_index: PgIdentifier,
	pub(crate) queue_jobs_finished_at_index: PgIdentifier,
	pub(crate) queue_jobs_status_id_index: PgIdentifier,
	pub(crate) queue_jobs_task_status_id_index: PgIdentifier,
}

/// V1 stores data in four tables. Its control table persists to reject V1 restarts.
#[derive(Clone, Debug)]
pub(crate) struct V1LegacyLayout {
	pub(crate) control: PgQualifiedTableName,
	pub(crate) core: PgQualifiedTableName,
	pub(crate) queue: PgQualifiedTableName,
	pub(crate) fleet: PgQualifiedTableName,
	pub(crate) app: PgQualifiedTableName,
}

impl V1LegacyLayout {
	/// Derives the five `0.0.1-pre.14` table names inside `schema`.
	pub(crate) fn new(schema: &PgSchemaName) -> Self {
		let table = |name: &str| PgQualifiedTableName::new(schema.clone(), ident(name));
		Self {
			control: table(c::V1_TABLE_PARANOID_CONTROL),
			core: table(c::V1_TABLE_PARANOID_CORE),
			queue: table(c::V1_TABLE_PARANOID_QUEUE),
			fleet: table(c::V1_TABLE_PARANOID_FLEET),
			app: table(c::V1_TABLE_PARANOID_APP),
		}
	}

	pub(crate) fn data_tables(&self) -> [&PgQualifiedTableName; 4] {
		[&self.app, &self.fleet, &self.queue, &self.core]
	}

	/// Without a control record, pre.14 can bootstrap an independent installation.
	pub(crate) async fn create_fence(&self, tx: &mut Tx<'_, Write>) -> Result<(), DatabaseError> {
		let sql = audited_sql!(
			"CREATE TABLE {table} AS SELECT $1::pg_catalog.bytea AS namespace, \
			 $2::pg_catalog.bytea AS key, $3::pg_catalog.bytea AS body, \
			 NULL::pg_catalog.int8 AS expires_at, {clock} AS updated_at, \
			 pg_catalog.jsonb_build_object() AS index_fields",
			table = &self.control,
			clock = &PgStatementMicrosSql,
		);
		tx.exec(
			c::DB_INSTALLATION_CREATE_TABLE_LABEL,
			owned_portable_query(sql)
				.bind_validated(c::V1_NAMESPACE_INSTALLATION)
				.bind_validated(c::V1_CONTROL_RECORD_KEY)
				.bind_validated(crate::contract::V1_CONTROL_FENCE.as_slice()),
		)
		.await?;
		Ok(())
	}
}

const SCHEMA_EXISTS_TEMPLATE: SqlTemplate = sql_template!(c::PG_SCHEMA_EXISTS_SQL);
const MISSING_INSTALLATION_TABLE_TEMPLATE: SqlTemplate =
	sql_template!(c::PG_MISSING_INSTALLATION_TABLE_SQL);
const RELATION_EXISTS_TEMPLATE: SqlTemplate = sql_template!(c::PG_RELATION_EXISTS_SQL);

impl PgLayout {
	/// Derives all 11 V2 tables and built-in index identifiers inside `schema`.
	pub(crate) fn new(schema: &PgSchemaName) -> Self {
		let table = |name: &str| PgQualifiedTableName::new(schema.clone(), ident(name));
		Self {
			schema: schema.clone(),
			installation: table(c::TABLE_PARANOID_INSTALLATION),
			instances: table(c::TABLE_PARANOID_INSTANCES),
			kv: table(c::TABLE_PARANOID_KV),
			counters: table(c::TABLE_PARANOID_COUNTERS),
			leases: table(c::TABLE_PARANOID_LEASES),
			gates: table(c::TABLE_PARANOID_GATES),
			gate_permits: table(c::TABLE_PARANOID_GATE_PERMITS),
			rate_limit_groups: table(c::TABLE_PARANOID_RATE_LIMIT_GROUPS),
			rate_limit_buckets: table(c::TABLE_PARANOID_RATE_LIMIT_BUCKETS),
			topic_events: table(c::TABLE_PARANOID_TOPIC_EVENTS),
			queue_jobs: table(c::TABLE_PARANOID_QUEUE_JOBS),
			instances_expires_at_index: ident(c::INDEX_PARANOID_INSTANCES_EXPIRES_AT),
			kv_cache_epoch_index: ident(c::INDEX_PARANOID_KV_CACHE_EPOCH),
			kv_global_expiry_index: ident(c::INDEX_PARANOID_KV_GLOBAL_EXPIRY),
			kv_expires_at_index: ident(c::INDEX_PARANOID_KV_EXPIRES_AT),
			rate_limit_buckets_global_expiry_index: ident(
				c::INDEX_PARANOID_RATE_LIMIT_BUCKETS_GLOBAL_EXPIRY,
			),
			rate_limit_buckets_expires_at_index: ident(
				c::INDEX_PARANOID_RATE_LIMIT_BUCKETS_EXPIRES_AT,
			),
			topic_events_global_expiry_index: ident(c::INDEX_PARANOID_TOPIC_EVENTS_GLOBAL_EXPIRY),
			topic_events_expires_at_index: ident(c::INDEX_PARANOID_TOPIC_EVENTS_EXPIRES_AT),
			queue_jobs_active_dedupe_index: ident(c::INDEX_PARANOID_QUEUE_JOBS_ACTIVE_DEDUPE),
			queue_jobs_pending_due_index: ident(c::INDEX_PARANOID_QUEUE_JOBS_PENDING_DUE),
			queue_jobs_pending_task_due_index: ident(c::INDEX_PARANOID_QUEUE_JOBS_PENDING_TASK_DUE),
			queue_jobs_running_heartbeat_index: ident(
				c::INDEX_PARANOID_QUEUE_JOBS_RUNNING_HEARTBEAT,
			),
			queue_jobs_finished_at_index: ident(c::INDEX_PARANOID_QUEUE_JOBS_FINISHED_AT),
			queue_jobs_status_id_index: ident(c::INDEX_PARANOID_QUEUE_JOBS_STATUS_ID),
			queue_jobs_task_status_id_index: ident(c::INDEX_PARANOID_QUEUE_JOBS_TASK_STATUS_ID),
		}
	}

	/// Returns the installation schema name.
	pub(crate) fn schema(&self) -> &PgSchemaName {
		&self.schema
	}

	/// Returns all 11 V2 table names.
	pub(crate) fn all_tables(&self) -> [&PgQualifiedTableName; 11] {
		[
			&self.installation,
			&self.instances,
			&self.kv,
			&self.counters,
			&self.leases,
			&self.gates,
			&self.gate_permits,
			&self.rate_limit_groups,
			&self.rate_limit_buckets,
			&self.topic_events,
			&self.queue_jobs,
		]
	}

	/// Creates the installation schema if it does not already exist.
	pub(crate) async fn ensure_schema(&self, tx: &mut Tx<'_, Write>) -> Result<(), DatabaseError> {
		let exists: bool = tx
			.fetch_one_scalar(
				c::DB_INSTALLATION_INSPECT_LABEL,
				owned_portable_query(SCHEMA_EXISTS_TEMPLATE).bind_validated(self.schema.as_str()),
			)
			.await?;
		if exists {
			return Ok(());
		}
		let sql = audited_sql!(
			"CREATE SCHEMA IF NOT EXISTS {schema}",
			schema = &self.schema
		);
		tx.exec(
			c::DB_INSTALLATION_CREATE_SCHEMA_LABEL,
			PortableQuery::unparameterized(sql),
		)
		.await
		.map(|_| ())
	}

	/// The bootstrap lock serializes creation. Each table and index must be
	/// new, since an unrelated relation can have the same name but provide
	/// none of the required constraints.
	pub(crate) async fn create_all_tables(
		&self,
		tx: &mut Tx<'_, Write>,
	) -> Result<(), ParanoidError> {
		self.create_additive_tables(tx).await?;
		self.create_non_additive_v2_tables(tx).await
	}

	pub(crate) async fn create_non_additive_v2_tables(
		&self,
		tx: &mut Tx<'_, Write>,
	) -> Result<(), ParanoidError> {
		execute_ddl_statements(tx, self.non_additive_v2_ddl_statements()).await
	}

	async fn create_additive_tables(&self, tx: &mut Tx<'_, Write>) -> Result<(), ParanoidError> {
		execute_ddl_statements(tx, self.instances_ddl_statements()).await?;
		execute_ddl_statements(tx, self.rate_limiter_ddl_statements()).await
	}

	/// The additive tables are installed together during V1 coexistence.
	/// Existing instances use them concurrently, so avoid acquiring SHARE
	/// locks on them by trying to create their indexes again.
	pub(crate) async fn ensure_v1_coexisting_additive_tables(
		&self,
		tx: &mut Tx<'_, Write>,
	) -> Result<(), ParanoidError> {
		if !relation_exists(tx, &self.instances).await? {
			return self.create_additive_tables(tx).await;
		}
		validate_tables(
			tx,
			[
				&self.instances,
				&self.rate_limit_groups,
				&self.rate_limit_buckets,
			],
		)
		.await
	}

	pub(crate) async fn validate_all_tables_exist(
		&self,
		tx: &mut Tx<'_, impl AccessMode>,
	) -> Result<(), ParanoidError> {
		validate_tables(tx, self.all_tables()).await
	}

	fn instances_ddl_statements(&self) -> [AuditedSql; 2] {
		[
			audited_sql!(
				"CREATE TABLE {table} (\
					instance_id pg_catalog.bytea PRIMARY KEY CHECK (pg_catalog.octet_length(instance_id) OPERATOR(pg_catalog.=) 16), \
					protocol_version pg_catalog.int4 NOT NULL CHECK (protocol_version OPERATOR(pg_catalog.>=) 1), \
					target_storage_epoch pg_catalog.int4 NOT NULL CHECK (target_storage_epoch OPERATOR(pg_catalog.>=) 1), \
					expires_at pg_catalog.int8 NOT NULL\
				)",
				table = &self.instances,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (expires_at)",
				index = &self.instances_expires_at_index,
				table = &self.instances,
			),
		]
	}

	fn rate_limiter_ddl_statements(&self) -> [AuditedSql; 4] {
		[
			audited_sql!(
				"CREATE TABLE {table} (\
					group_name pg_catalog.text COLLATE pg_catalog.\"C\" NOT NULL, \
					generation pg_catalog.int8 NOT NULL CHECK (generation OPERATOR(pg_catalog.>) 0), \
					format_version pg_catalog.int2 NOT NULL CHECK (format_version OPERATOR(pg_catalog.>=) 1), \
					capacity pg_catalog.int4 NOT NULL CHECK (capacity OPERATOR(pg_catalog.>) 0), \
					tokens_per_interval pg_catalog.int4 NOT NULL CHECK (tokens_per_interval OPERATOR(pg_catalog.>) 0), \
					interval_nanos pg_catalog.bytea NOT NULL CHECK (pg_catalog.octet_length(interval_nanos) OPERATOR(pg_catalog.=) 16), \
					updated_at pg_catalog.int8 NOT NULL, \
					PRIMARY KEY (group_name, generation)\
				)",
				table = &self.rate_limit_groups,
			),
			audited_sql!(
				"CREATE TABLE {table} (\
					group_name pg_catalog.text COLLATE pg_catalog.\"C\" NOT NULL, \
					bucket_key pg_catalog.bytea NOT NULL, \
					format_version pg_catalog.int2 NOT NULL CHECK (format_version OPERATOR(pg_catalog.>=) 1), \
					generation pg_catalog.int8 NOT NULL CHECK (generation OPERATOR(pg_catalog.>) 0), \
					credit_units pg_catalog.bytea NOT NULL CHECK (pg_catalog.octet_length(credit_units) OPERATOR(pg_catalog.=) 16), \
					refilled_at pg_catalog.int8 NOT NULL, \
					expires_at pg_catalog.int8 NOT NULL, \
					PRIMARY KEY (group_name, bucket_key)\
				)",
				table = &self.rate_limit_buckets,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (group_name, expires_at)",
				index = &self.rate_limit_buckets_expires_at_index,
				table = &self.rate_limit_buckets,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (expires_at, group_name, bucket_key)",
				index = &self.rate_limit_buckets_global_expiry_index,
				table = &self.rate_limit_buckets,
			),
		]
	}

	fn non_additive_v2_ddl_statements(&self) -> Vec<AuditedSql> {
		vec![
			audited_sql!(
				"CREATE TABLE {table} (\
					id pg_catalog.int2 PRIMARY KEY CHECK (id OPERATOR(pg_catalog.=) 1), \
					installation_id pg_catalog.bytea NOT NULL CHECK (pg_catalog.octet_length(installation_id) OPERATOR(pg_catalog.=) 16), \
					schema_version pg_catalog.int4 NOT NULL CHECK (schema_version OPERATOR(pg_catalog.>=) 2), \
					min_protocol_version pg_catalog.int4 NOT NULL CHECK (min_protocol_version OPERATOR(pg_catalog.>=) 1), \
					queue_stale_threshold_micros pg_catalog.int8 NOT NULL CHECK (queue_stale_threshold_micros OPERATOR(pg_catalog.>) 0), \
					queue_dead_letter_policy pg_catalog.int2 NOT NULL CHECK (queue_dead_letter_policy OPERATOR(pg_catalog.=) 1 OR queue_dead_letter_policy OPERATOR(pg_catalog.=) 2), \
					upgrade_state pg_catalog.jsonb, \
					created_at pg_catalog.int8 NOT NULL, \
					updated_at pg_catalog.int8 NOT NULL\
				)",
				table = &self.installation,
			),
			// Keep the noncycling identity sequence across future layout upgrades.
			// Rollbacks and deletes must never make a revision available again.
			// Upserts reuse the revision that PostgreSQL assigned to the proposed insert.
			audited_sql!(
				"CREATE TABLE {table} (\
					domain pg_catalog.int2 NOT NULL CHECK (domain OPERATOR(pg_catalog.>=) 0), \
					namespace pg_catalog.bytea NOT NULL, \
					key pg_catalog.bytea NOT NULL, \
					format_version pg_catalog.int2 NOT NULL CHECK (format_version OPERATOR(pg_catalog.>=) 1), \
					revision pg_catalog.int8 GENERATED BY DEFAULT AS IDENTITY, \
					schema_version pg_catalog.int4 CHECK (schema_version IS NULL OR schema_version OPERATOR(pg_catalog.>) 0), \
					epoch pg_catalog.int8 CHECK (epoch IS NULL OR epoch OPERATOR(pg_catalog.>=) 0), \
					body pg_catalog.bytea NOT NULL, \
					expires_at pg_catalog.int8, \
					updated_at pg_catalog.int8 NOT NULL, \
					PRIMARY KEY (domain, namespace, key)\
				)",
				table = &self.kv,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (domain, namespace, expires_at, key) WHERE expires_at IS NOT NULL AND domain OPERATOR(pg_catalog.<>) {cache}",
				cache = &c::KV_DOMAIN_CACHE_ENTRY,
				index = &self.kv_expires_at_index,
				table = &self.kv,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (expires_at, domain, namespace, key) WHERE expires_at IS NOT NULL",
				index = &self.kv_global_expiry_index,
				table = &self.kv,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (namespace, epoch, key) WHERE domain OPERATOR(pg_catalog.=) {domain}",
				index = &self.kv_cache_epoch_index,
				table = &self.kv,
				domain = &c::KV_DOMAIN_CACHE_ENTRY,
			),
			audited_sql!(
				"CREATE TABLE {table} (\
					domain pg_catalog.int2 NOT NULL CHECK (domain OPERATOR(pg_catalog.>=) 0), \
					key pg_catalog.text COLLATE pg_catalog.\"C\" NOT NULL, \
					format_version pg_catalog.int2 NOT NULL CHECK (format_version OPERATOR(pg_catalog.>=) 1), \
					value pg_catalog.int8 NOT NULL, \
					updated_at pg_catalog.int8 NOT NULL, \
					CHECK (domain OPERATOR(pg_catalog.<>) {pauses} OR \
						(value OPERATOR(pg_catalog.>=) {enqueue} AND value OPERATOR(pg_catalog.<=) {both})), \
					PRIMARY KEY (domain, key)\
				)",
				table = &self.counters,
				pauses = &c::COUNTER_DOMAIN_QUEUE_PAUSE,
				enqueue = &c::QUEUE_PAUSE_ENQUEUE,
				both = &c::QUEUE_PAUSE_BOTH,
			),
			audited_sql!(
				"CREATE TABLE {table} (\
					domain pg_catalog.int2 NOT NULL CHECK (domain OPERATOR(pg_catalog.>=) 0), \
					key pg_catalog.text COLLATE pg_catalog.\"C\" NOT NULL, \
					format_version pg_catalog.int2 NOT NULL CHECK (format_version OPERATOR(pg_catalog.>=) 1), \
					last_fencing_token pg_catalog.int8 NOT NULL DEFAULT 0 CHECK (last_fencing_token OPERATOR(pg_catalog.>=) 0), \
					holder_id pg_catalog.text COLLATE pg_catalog.\"C\", \
					token_hash pg_catalog.bytea CHECK (token_hash IS NULL OR pg_catalog.octet_length(token_hash) OPERATOR(pg_catalog.=) 32), \
					expires_at pg_catalog.int8, \
					cache_invalidated pg_catalog.bool NOT NULL DEFAULT FALSE, \
					completed_at pg_catalog.int8, \
					completion_holder_id pg_catalog.text COLLATE pg_catalog.\"C\", \
					completion_fencing_token pg_catalog.int8 CHECK (completion_fencing_token IS NULL OR completion_fencing_token OPERATOR(pg_catalog.>) 0), \
					updated_at pg_catalog.int8 NOT NULL, \
					PRIMARY KEY (domain, key)\
				)",
				table = &self.leases,
			),
			audited_sql!(
				"CREATE TABLE {table} (\
					kind pg_catalog.int2 NOT NULL CHECK (kind OPERATOR(pg_catalog.=) 0 OR kind OPERATOR(pg_catalog.=) 1), \
					key pg_catalog.text COLLATE pg_catalog.\"C\" NOT NULL, \
					format_version pg_catalog.int2 NOT NULL CHECK (format_version OPERATOR(pg_catalog.>=) 1), \
					concurrency_capacity pg_catalog.int4 CHECK (concurrency_capacity IS NULL OR concurrency_capacity OPERATOR(pg_catalog.>) 0), \
					concurrency_max_hold_micros pg_catalog.int8 CHECK (concurrency_max_hold_micros IS NULL OR concurrency_max_hold_micros OPERATOR(pg_catalog.>) 0), \
					rate_capacity pg_catalog.int4 CHECK (rate_capacity IS NULL OR rate_capacity OPERATOR(pg_catalog.>) 0), \
					rate_tokens_per_interval pg_catalog.int4 CHECK (rate_tokens_per_interval IS NULL OR rate_tokens_per_interval OPERATOR(pg_catalog.>) 0), \
					rate_interval_micros pg_catalog.int8 CHECK (rate_interval_micros IS NULL OR rate_interval_micros OPERATOR(pg_catalog.>) 0), \
					rate_credit_units pg_catalog.bytea CHECK (rate_credit_units IS NULL OR pg_catalog.octet_length(rate_credit_units) OPERATOR(pg_catalog.=) 16), \
					rate_refilled_at pg_catalog.int8, \
					circuit_failure_threshold pg_catalog.int4 CHECK (circuit_failure_threshold IS NULL OR circuit_failure_threshold OPERATOR(pg_catalog.>) 0), \
					circuit_open_duration_micros pg_catalog.int8 CHECK (circuit_open_duration_micros IS NULL OR circuit_open_duration_micros OPERATOR(pg_catalog.>) 0), \
					circuit_probe_max_hold_micros pg_catalog.int8 CHECK (circuit_probe_max_hold_micros IS NULL OR circuit_probe_max_hold_micros OPERATOR(pg_catalog.>) 0), \
					circuit_epoch pg_catalog.bytea, \
					circuit_state pg_catalog.int2 NOT NULL DEFAULT 0 CHECK (circuit_state OPERATOR(pg_catalog.>=) 0 AND circuit_state OPERATOR(pg_catalog.<=) 2), \
					consecutive_failures pg_catalog.int4 NOT NULL DEFAULT 0 CHECK (consecutive_failures OPERATOR(pg_catalog.>=) 0), \
					opened_at pg_catalog.int8, \
					probe_holder_id pg_catalog.text COLLATE pg_catalog.\"C\", \
					probe_token_hash pg_catalog.bytea CHECK (probe_token_hash IS NULL OR pg_catalog.octet_length(probe_token_hash) OPERATOR(pg_catalog.=) 32), \
					probe_expires_at pg_catalog.int8, \
					updated_at pg_catalog.int8 NOT NULL, \
					PRIMARY KEY (kind, key)\
				)",
				table = &self.gates,
			),
			audited_sql!(
				"CREATE TABLE {table} (\
					gate_kind pg_catalog.int2 NOT NULL CHECK (gate_kind OPERATOR(pg_catalog.=) 0 OR gate_kind OPERATOR(pg_catalog.=) 1), \
					gate_key pg_catalog.text COLLATE pg_catalog.\"C\" NOT NULL, \
					slot_index pg_catalog.int4 NOT NULL CHECK (slot_index OPERATOR(pg_catalog.>=) 0), \
					format_version pg_catalog.int2 NOT NULL CHECK (format_version OPERATOR(pg_catalog.>=) 1), \
					holder_id pg_catalog.text COLLATE pg_catalog.\"C\", \
					token_hash pg_catalog.bytea CHECK (token_hash IS NULL OR pg_catalog.octet_length(token_hash) OPERATOR(pg_catalog.=) 32), \
					expires_at pg_catalog.int8, \
					updated_at pg_catalog.int8 NOT NULL, \
					PRIMARY KEY (gate_kind, gate_key, slot_index)\
				)",
				table = &self.gate_permits,
			),
			audited_sql!(
				"CREATE TABLE {table} (\
					topic_key pg_catalog.text COLLATE pg_catalog.\"C\" NOT NULL, \
					sequence pg_catalog.int8 NOT NULL CHECK (sequence OPERATOR(pg_catalog.>) 0), \
					format_version pg_catalog.int2 NOT NULL CHECK (format_version OPERATOR(pg_catalog.>=) 1), \
					schema_version pg_catalog.int4 NOT NULL CHECK (schema_version OPERATOR(pg_catalog.>) 0), \
					payload pg_catalog.bytea NOT NULL, \
					published_at pg_catalog.int8 NOT NULL, \
					expires_at pg_catalog.int8, \
					PRIMARY KEY (topic_key, sequence)\
				)",
				table = &self.topic_events,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (topic_key, expires_at, sequence) WHERE expires_at IS NOT NULL",
				index = &self.topic_events_expires_at_index,
				table = &self.topic_events,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (expires_at, topic_key, sequence) WHERE expires_at IS NOT NULL",
				index = &self.topic_events_global_expiry_index,
				table = &self.topic_events,
			),
			audited_sql!(
				"CREATE TABLE {table} (\
					id pg_catalog.bytea PRIMARY KEY CHECK (pg_catalog.octet_length(id) OPERATOR(pg_catalog.=) 16), \
					format_version pg_catalog.int2 NOT NULL CHECK (format_version OPERATOR(pg_catalog.>=) 1), \
					task_name pg_catalog.text COLLATE pg_catalog.\"C\" NOT NULL, \
					status pg_catalog.int2 NOT NULL CHECK (status OPERATOR(pg_catalog.>=) 0 AND status OPERATOR(pg_catalog.<=) 4), \
					payload pg_catalog.bytea NOT NULL, \
					dedupe_key pg_catalog.text COLLATE pg_catalog.\"C\", \
					run_at_or_after pg_catalog.int8 NOT NULL, \
					retry_count pg_catalog.int4 NOT NULL CHECK (retry_count OPERATOR(pg_catalog.>=) 0), \
					max_retries pg_catalog.int4 NOT NULL CHECK (max_retries OPERATOR(pg_catalog.>=) 0), \
					timeout_kind pg_catalog.int2 NOT NULL CHECK (timeout_kind OPERATOR(pg_catalog.>=) 0 AND timeout_kind OPERATOR(pg_catalog.<=) 1), \
					timeout_micros pg_catalog.int8 CHECK (timeout_micros IS NULL OR timeout_micros OPERATOR(pg_catalog.>) 0), \
					worker_owner_id pg_catalog.text COLLATE pg_catalog.\"C\", \
					claim_token_hash pg_catalog.bytea CHECK (claim_token_hash IS NULL OR pg_catalog.octet_length(claim_token_hash) OPERATOR(pg_catalog.=) 32), \
					claimed_at pg_catalog.int8, \
					execution_started_at pg_catalog.int8, \
					execution_heartbeat_at pg_catalog.int8, \
					finished_at pg_catalog.int8, \
					last_error pg_catalog.text COLLATE pg_catalog.\"C\", \
					original_job_id pg_catalog.bytea CHECK (original_job_id IS NULL OR pg_catalog.octet_length(original_job_id) OPERATOR(pg_catalog.=) 16), \
					dead_letter_reason pg_catalog.int2 CHECK (dead_letter_reason IS NULL OR (dead_letter_reason OPERATOR(pg_catalog.>=) 1 AND dead_letter_reason OPERATOR(pg_catalog.<=) 4)), \
					created_at pg_catalog.int8 NOT NULL, \
					updated_at pg_catalog.int8 NOT NULL, \
					CHECK (\
						(timeout_kind OPERATOR(pg_catalog.=) 0 AND timeout_micros IS NULL) \
						OR (timeout_kind OPERATOR(pg_catalog.=) 1 AND timeout_micros OPERATOR(pg_catalog.>) 0)\
					), \
					CHECK (\
						(status OPERATOR(pg_catalog.=) 4 AND original_job_id IS NOT NULL AND dead_letter_reason IS NOT NULL AND finished_at IS NOT NULL) \
						OR (status OPERATOR(pg_catalog.<>) 4 AND original_job_id IS NULL AND dead_letter_reason IS NULL)\
					)\
				)",
				table = &self.queue_jobs,
			),
			audited_sql!(
				"CREATE UNIQUE INDEX {index} ON {table} (task_name COLLATE pg_catalog.\"C\", dedupe_key COLLATE pg_catalog.\"C\") WHERE dedupe_key IS NOT NULL AND (status OPERATOR(pg_catalog.=) 0 OR status OPERATOR(pg_catalog.=) 1)",
				index = &self.queue_jobs_active_dedupe_index,
				table = &self.queue_jobs,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (run_at_or_after, id) WHERE status OPERATOR(pg_catalog.=) 0",
				index = &self.queue_jobs_pending_due_index,
				table = &self.queue_jobs,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (task_name COLLATE pg_catalog.\"C\", run_at_or_after, id) WHERE status OPERATOR(pg_catalog.=) 0",
				index = &self.queue_jobs_pending_task_due_index,
				table = &self.queue_jobs,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (execution_heartbeat_at, id) WHERE status OPERATOR(pg_catalog.=) 1",
				index = &self.queue_jobs_running_heartbeat_index,
				table = &self.queue_jobs,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (status, finished_at, id) WHERE (status OPERATOR(pg_catalog.=) 2 OR status OPERATOR(pg_catalog.=) 3 OR status OPERATOR(pg_catalog.=) 4)",
				index = &self.queue_jobs_finished_at_index,
				table = &self.queue_jobs,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (status, id)",
				index = &self.queue_jobs_status_id_index,
				table = &self.queue_jobs,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (task_name COLLATE pg_catalog.\"C\", status, id)",
				index = &self.queue_jobs_task_status_id_index,
				table = &self.queue_jobs,
			),
		]
	}
}

async fn execute_ddl_statements(
	tx: &mut Tx<'_, Write>,
	statements: impl IntoIterator<Item = AuditedSql>,
) -> Result<(), ParanoidError> {
	for statement in statements {
		tx.exec(
			c::DB_INSTALLATION_CREATE_TABLE_LABEL,
			PortableQuery::unparameterized(statement),
		)
		.await
		.map_err(|error| {
			if error
				.sql_state()
				.is_some_and(|state| state.as_str() == c::SQLSTATE_DUPLICATE_TABLE)
			{
				ParanoidError::config_mismatch(format!(
					"an existing relation conflicts with the Paranoid layout: {error}"
				))
			} else {
				ParanoidError::from(error)
			}
		})?;
	}
	Ok(())
}

async fn validate_tables<const N: usize>(
	tx: &mut Tx<'_, impl AccessMode>,
	tables: [&PgQualifiedTableName; N],
) -> Result<(), ParanoidError> {
	let names = tables
		.into_iter()
		.map(|table| table.quoted().to_string())
		.collect::<Vec<_>>();
	let missing: Option<String> = tx
		.fetch_optional_scalar(
			c::DB_INSTALLATION_VALIDATE_TABLE_LABEL,
			owned_portable_query(MISSING_INSTALLATION_TABLE_TEMPLATE).bind_validated(names),
		)
		.await?;
	if let Some(name) = missing {
		return Err(ParanoidError::config_mismatch(format!(
			"expected Paranoid table {name} does not exist or is not an ordinary table"
		)));
	}
	Ok(())
}

/// Returns whether a relation exists in PostgreSQL catalogs.
pub(crate) async fn relation_exists(
	tx: &mut Tx<'_, impl AccessMode>,
	table: &PgQualifiedTableName,
) -> Result<bool, DatabaseError> {
	tx.fetch_one_scalar(
		c::DB_INSTALLATION_VALIDATE_TABLE_LABEL,
		owned_portable_query(RELATION_EXISTS_TEMPLATE).bind_validated(table.quoted().to_string()),
	)
	.await
}

fn ident(name: &str) -> PgIdentifier {
	PgIdentifier::new(name).expect("derived Paranoid identifier is valid")
}
