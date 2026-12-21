//! Physical table and index layout of a Paranoid PostgreSQL installation.
//!
//! An application names only the PostgreSQL schema. Paranoid exclusively owns every table,
//! column, constraint, and index inside that schema.

use crate::ParanoidError;
use crate::contract::constants as c;
use crate::db::audited_sql::{PgClockMicrosSql, PgRegclassSql, PgStatementMicrosSql};
use crate::db::{
	AccessMode, AuditedSql, DatabaseError, PgIdentifier, PgQualifiedTableName, PgSchemaName,
	PortableQuery, SqlTemplate, Tx, Write, owned_portable_query, sql_template,
};

/// The storage domain and namespace that identify a native collection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct NativeCollection<'a> {
	pub(crate) domain: i16,
	pub(crate) namespace: &'a [u8],
}

impl NativeCollection<'static> {
	pub(crate) const COUNTERS: Self = Self {
		domain: c::COHERENCE_COUNTER,
		namespace: &[],
	};
}

/// Tables, sequences, functions, and indexes owned by a V2 installation.
#[derive(Clone, Debug)]
pub(crate) struct PgLayout {
	schema: PgSchemaName,
	pub(crate) installation: PgQualifiedTableName,
	pub(crate) instances: PgQualifiedTableName,
	pub(crate) kv: PgQualifiedTableName,
	pub(crate) counters: PgQualifiedTableName,
	pub(crate) leases: PgQualifiedTableName,
	pub(crate) grant_lease: PgIdentifier,
	pub(crate) gate_settlements: PgQualifiedTableName,
	pub(crate) gate_permits: PgQualifiedTableName,
	pub(crate) gate_policies: PgQualifiedTableName,
	pub(crate) gate_activity: PgQualifiedTableName,
	pub(crate) topic_events: PgQualifiedTableName,
	pub(crate) queue_claims: PgQualifiedTableName,
	pub(crate) queue_history: PgQualifiedTableName,
	pub(crate) queue_jobs: PgQualifiedTableName,
	pub(crate) instances_expires_at_index: PgIdentifier,
	pub(crate) kv_cache_epoch_index: PgIdentifier,
	pub(crate) kv_global_expiry_index: PgIdentifier,
	pub(crate) kv_expires_at_index: PgIdentifier,
	pub(crate) gate_activity_global_expiry_index: PgIdentifier,
	pub(crate) gate_activity_expires_at_index: PgIdentifier,
	pub(crate) topic_events_global_expiry_index: PgIdentifier,
	pub(crate) topic_events_expires_at_index: PgIdentifier,
	pub(crate) queue_jobs_active_dedupe_index: PgIdentifier,
	pub(crate) queue_jobs_pending_task_due_index: PgIdentifier,
	pub(crate) queue_claims_recovery_index: PgIdentifier,
	pub(crate) queue_history_finished_at_index: PgIdentifier,
	pub(crate) queue_history_status_id_index: PgIdentifier,
	pub(crate) queue_history_task_status_id_index: PgIdentifier,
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
const RELATION_PAIR_EXISTS_TEMPLATE: SqlTemplate = sql_template!(c::PG_RELATION_PAIR_EXISTS_SQL);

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
			grant_lease: ident(c::FUNCTION_GRANT_LEASE),
			gate_settlements: table(c::TABLE_PARANOID_GATE_SETTLEMENTS),
			gate_permits: table(c::TABLE_PARANOID_GATE_PERMITS),
			gate_policies: table(c::TABLE_PARANOID_GATE_POLICIES),
			gate_activity: table(c::TABLE_PARANOID_GATE_ACTIVITY),
			topic_events: table(c::TABLE_PARANOID_TOPIC_EVENTS),
			queue_claims: table(c::TABLE_PARANOID_QUEUE_CLAIMS),
			queue_history: table(c::TABLE_PARANOID_QUEUE_HISTORY),
			queue_jobs: table(c::TABLE_PARANOID_QUEUE_JOBS),
			instances_expires_at_index: ident(c::INDEX_PARANOID_INSTANCES_EXPIRES_AT),
			kv_cache_epoch_index: ident(c::INDEX_PARANOID_KV_CACHE_EPOCH),
			kv_global_expiry_index: ident(c::INDEX_PARANOID_KV_GLOBAL_EXPIRY),
			kv_expires_at_index: ident(c::INDEX_PARANOID_KV_EXPIRES_AT),
			gate_activity_global_expiry_index: ident(c::INDEX_PARANOID_GATE_ACTIVITY_GLOBAL_EXPIRY),
			gate_activity_expires_at_index: ident(c::INDEX_PARANOID_GATE_ACTIVITY_EXPIRES_AT),
			topic_events_global_expiry_index: ident(c::INDEX_PARANOID_TOPIC_EVENTS_GLOBAL_EXPIRY),
			topic_events_expires_at_index: ident(c::INDEX_PARANOID_TOPIC_EVENTS_EXPIRES_AT),
			queue_jobs_active_dedupe_index: ident(c::INDEX_PARANOID_QUEUE_JOBS_ACTIVE_DEDUPE),
			queue_jobs_pending_task_due_index: ident(c::INDEX_PARANOID_QUEUE_JOBS_PENDING_TASK_DUE),
			queue_claims_recovery_index: ident(c::INDEX_PARANOID_QUEUE_CLAIMS_RECOVERY),
			queue_history_finished_at_index: ident(c::INDEX_PARANOID_QUEUE_HISTORY_FINISHED_AT),
			queue_history_status_id_index: ident(c::INDEX_PARANOID_QUEUE_HISTORY_STATUS_ID),
			queue_history_task_status_id_index: ident(
				c::INDEX_PARANOID_QUEUE_HISTORY_TASK_STATUS_ID,
			),
			queue_jobs_status_id_index: ident(c::INDEX_PARANOID_QUEUE_JOBS_STATUS_ID),
			queue_jobs_task_status_id_index: ident(c::INDEX_PARANOID_QUEUE_JOBS_TASK_STATUS_ID),
		}
	}

	/// Returns the installation schema name.
	pub(crate) fn schema(&self) -> &PgSchemaName {
		&self.schema
	}

	/// Returns all V2 table names.
	pub(crate) fn all_tables(&self) -> [&PgQualifiedTableName; 13] {
		[
			&self.installation,
			&self.instances,
			&self.kv,
			&self.counters,
			&self.leases,
			&self.gate_settlements,
			&self.gate_permits,
			&self.gate_policies,
			&self.gate_activity,
			&self.topic_events,
			&self.queue_jobs,
			&self.queue_history,
			&self.queue_claims,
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

	/// The bootstrap lock serializes creation. Require a new table or index
	/// for every name because an unrelated relation with that name may lack
	/// the required constraints.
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
		execute_ddl_statements(tx, self.gate_ddl_statements()).await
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
				&self.gate_settlements,
				&self.gate_policies,
				&self.gate_activity,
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

	fn gate_ddl_statements(&self) -> [AuditedSql; 11] {
		[
			audited_sql!(
				"CREATE TABLE {table} (\
					group_name pg_catalog.text COLLATE pg_catalog.\"C\" NOT NULL, \
					kind pg_catalog.int2 NOT NULL, \
					generation pg_catalog.int8 NOT NULL CHECK (generation OPERATOR(pg_catalog.>) 0), \
					format_version pg_catalog.int2 NOT NULL CHECK (format_version OPERATOR(pg_catalog.>=) 1), \
					capacity pg_catalog.int4 CHECK (capacity OPERATOR(pg_catalog.>) 0), \
					tokens_per_interval pg_catalog.int4 CHECK (tokens_per_interval OPERATOR(pg_catalog.>) 0), \
					interval_nanos pg_catalog.bytea CHECK (pg_catalog.octet_length(interval_nanos) OPERATOR(pg_catalog.=) 16), \
					concurrency_capacity pg_catalog.int4 CHECK (concurrency_capacity OPERATOR(pg_catalog.>) 0), \
					concurrency_max_hold_micros pg_catalog.int8 CHECK (concurrency_max_hold_micros OPERATOR(pg_catalog.>) 0), \
					circuit_failure_threshold pg_catalog.int4 CHECK (circuit_failure_threshold OPERATOR(pg_catalog.>) 0), \
					circuit_open_duration_micros pg_catalog.int8 CHECK (circuit_open_duration_micros OPERATOR(pg_catalog.>) 0), \
					circuit_probe_max_hold_micros pg_catalog.int8 CHECK (circuit_probe_max_hold_micros OPERATOR(pg_catalog.>) 0), \
					circuit_probe_heartbeat_nanos pg_catalog.bytea CHECK (pg_catalog.octet_length(circuit_probe_heartbeat_nanos) OPERATOR(pg_catalog.=) 16), \
					circuit_probe_failure_limit pg_catalog.int8 CHECK (circuit_probe_failure_limit OPERATOR(pg_catalog.>) 0 AND circuit_probe_failure_limit OPERATOR(pg_catalog.<=) 4294967295), \
					activated_at pg_catalog.int8 NOT NULL, superseded_at pg_catalog.int8, \
					PRIMARY KEY (group_name, generation)\
				)",
				table = &self.gate_policies,
			),
			audited_sql!(
				"CREATE UNIQUE INDEX {index} ON {table} (group_name) WHERE superseded_at IS NULL",
				index = &ident(c::INDEX_GATE_POLICY_ACTIVE),
				table = &self.gate_policies,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (group_name, generation) WHERE superseded_at IS NOT NULL",
				index = &ident(c::INDEX_GATE_POLICY_RETIRED),
				table = &self.gate_policies,
			),
			audited_sql!(
				"CREATE TABLE {table} (\
					group_name pg_catalog.text COLLATE pg_catalog.\"C\" NOT NULL, \
					bucket_key pg_catalog.bytea NOT NULL, \
					kind pg_catalog.int2 NOT NULL, \
					format_version pg_catalog.int2 NOT NULL CHECK (format_version OPERATOR(pg_catalog.>=) 1), \
					generation pg_catalog.int8 NOT NULL CHECK (generation OPERATOR(pg_catalog.>=) 0), \
					credit_units pg_catalog.bytea CHECK (pg_catalog.octet_length(credit_units) OPERATOR(pg_catalog.=) 16), \
					refilled_at pg_catalog.int8, expires_at pg_catalog.int8, \
					imported_capacity pg_catalog.int4, imported_refill pg_catalog.int4, imported_interval_nanos pg_catalog.bytea, imported_slots pg_catalog.int4, \
					circuit_epoch pg_catalog.bytea CHECK (pg_catalog.octet_length(circuit_epoch) OPERATOR(pg_catalog.=) 32), \
					circuit_state pg_catalog.int2 NOT NULL DEFAULT 0 CHECK (circuit_state OPERATOR(pg_catalog.>=) 0 AND circuit_state OPERATOR(pg_catalog.<=) 2), \
					consecutive_failures pg_catalog.int4 NOT NULL DEFAULT 0 CHECK (consecutive_failures OPERATOR(pg_catalog.>=) 0), \
					opened_at pg_catalog.int8, \
					probe_holder_id pg_catalog.text COLLATE pg_catalog.\"C\", \
					probe_token_hash pg_catalog.bytea CHECK (pg_catalog.octet_length(probe_token_hash) OPERATOR(pg_catalog.=) 32), \
					probe_expires_at pg_catalog.int8\
				)",
				table = &self.gate_activity,
			),
			// The two resource identities must be disjoint. Overlapping unique
			// indexes let concurrent INSERTs hit the non-arbiter constraint.
			audited_sql!(
				"CREATE UNIQUE INDEX {index} ON {table} (group_name, bucket_key) WHERE kind OPERATOR(pg_catalog.=) {limiter}",
				index = &ident(c::INDEX_GATE_ACCOUNT),
				table = &self.gate_activity,
				limiter = &c::GATE_KIND_RATE_LIMITER,
			),
			audited_sql!(
				"CREATE UNIQUE INDEX {index} ON {table} (kind, bucket_key) WHERE kind OPERATOR(pg_catalog.<>) {limiter}",
				index = &ident(c::INDEX_GATE_RESOURCE),
				table = &self.gate_activity,
				limiter = &c::GATE_KIND_RATE_LIMITER,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (group_name, generation, bucket_key)",
				index = &ident(c::INDEX_GATE_ACTIVITY_GENERATION),
				table = &self.gate_activity,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (group_name, generation, expires_at) WHERE expires_at IS NOT NULL AND circuit_state OPERATOR(pg_catalog.=) {closed} AND consecutive_failures OPERATOR(pg_catalog.=) 0",
				closed = &c::THROTTLER_CIRCUIT_CLOSED,
				index = &self.gate_activity_expires_at_index,
				table = &self.gate_activity,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (expires_at, group_name, bucket_key) WHERE expires_at IS NOT NULL AND circuit_state OPERATOR(pg_catalog.=) {closed} AND consecutive_failures OPERATOR(pg_catalog.=) 0",
				closed = &c::THROTTLER_CIRCUIT_CLOSED,
				index = &self.gate_activity_global_expiry_index,
				table = &self.gate_activity,
			),
			audited_sql!(
				"CREATE TABLE {table} (\
					bucket_key pg_catalog.bytea NOT NULL, \
					token_hash pg_catalog.bytea NOT NULL CHECK (pg_catalog.octet_length(token_hash) OPERATOR(pg_catalog.=) 32), \
					format_version pg_catalog.int2 NOT NULL CHECK (format_version OPERATOR(pg_catalog.>=) 1), \
					instance_id pg_catalog.bytea NOT NULL CHECK (pg_catalog.octet_length(instance_id) OPERATOR(pg_catalog.=) 16), \
					PRIMARY KEY (bucket_key, token_hash)\
				)",
				table = &self.gate_settlements,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (instance_id, token_hash)",
				index = &ident(c::INDEX_GATE_SETTLEMENT_OWNER),
				table = &self.gate_settlements,
			),
		]
	}

	// A proposed insert can wait for an earlier grant and its deletion.
	// Reserve the unique key first. The second statement runs with the lock
	// and a fresh snapshot, so a cache fill that committed during the wait
	// suppresses the grant. Only the update consumes a sequence value.
	// The function outlives any one binary. Each caller supplies both its
	// write version and the upper bound of the formats it can read.
	fn grant_lease_ddl(&self) -> AuditedSql {
		audited_sql!(
			"CREATE FUNCTION {schema} . {grant_lease}( \
				requested_domain pg_catalog.int2, requested_key pg_catalog.text, \
				new_holder pg_catalog.text, new_hash pg_catalog.bytea, duration_micros pg_catalog.int8, \
				cache_namespace pg_catalog.bytea, record_key pg_catalog.bytea, observed_epoch pg_catalog.int8, \
				write_format pg_catalog.int2, max_format pg_catalog.int2 \
			 ) RETURNS TABLE (grant_token pg_catalog.int8, grant_expires_at pg_catalog.int8) \
			 LANGUAGE SQL VOLATILE SECURITY INVOKER BEGIN ATOMIC \
				INSERT INTO {leases} (domain, key, format_version, updated_at) \
                VALUES (requested_domain, requested_key, write_format, {clock}) \
                ON CONFLICT (domain, key) DO UPDATE SET updated_at = EXCLUDED.updated_at WHERE FALSE; \
                WITH grant_time AS MATERIALIZED (SELECT {clock} AS now_micros), \
                 eligible AS MATERIALIZED (SELECT grant_time.now_micros FROM grant_time, {leases} l \
                    WHERE l.domain OPERATOR(pg_catalog.=) requested_domain \
                    AND l.key OPERATOR(pg_catalog.=) requested_key COLLATE pg_catalog.\"C\" \
                    AND l.format_version OPERATOR(pg_catalog.>=) 1 AND l.format_version OPERATOR(pg_catalog.<=) max_format \
                    AND l.completed_at IS NULL \
                    AND (l.expires_at IS NULL OR l.expires_at OPERATOR(pg_catalog.<=) grant_time.now_micros) \
                    AND (cache_namespace IS NULL OR NOT EXISTS ( \
                        SELECT 1 FROM {kv} entry WHERE entry.domain OPERATOR(pg_catalog.=) {cache_domain} \
                        AND entry.namespace OPERATOR(pg_catalog.=) cache_namespace AND entry.key OPERATOR(pg_catalog.=) record_key \
                        AND (entry.format_version OPERATOR(pg_catalog.>) max_format OR (entry.epoch OPERATOR(pg_catalog.>=) observed_epoch \
                            AND (entry.expires_at IS NULL OR entry.expires_at OPERATOR(pg_catalog.>) grant_time.now_micros))) \
                    ))), \
                 discarded AS (DELETE FROM {leases} l WHERE l.domain OPERATOR(pg_catalog.=) requested_domain \
                    AND l.key OPERATOR(pg_catalog.=) requested_key COLLATE pg_catalog.\"C\" \
                    AND l.format_version OPERATOR(pg_catalog.=) write_format \
                    AND l.last_fencing_token IS NULL AND NOT EXISTS (SELECT 1 FROM eligible)) \
                UPDATE {leases} AS l SET last_fencing_token = pg_catalog.nextval({sequence}), format_version = write_format, \
                    holder_id = new_holder, token_hash = new_hash, cache_invalidated = FALSE, \
                    expires_at = eligible.now_micros OPERATOR(pg_catalog.+) duration_micros, \
                    updated_at = eligible.now_micros \
                FROM eligible WHERE l.domain OPERATOR(pg_catalog.=) requested_domain \
                AND l.key OPERATOR(pg_catalog.=) requested_key COLLATE pg_catalog.\"C\" \
                RETURNING l.last_fencing_token, l.expires_at; \
             END",
			schema = &self.schema,
			grant_lease = &self.grant_lease,
			sequence = &PgRegclassSql(&PgQualifiedTableName::new(
				self.schema.clone(),
				ident(c::SEQUENCE_LEASE_FENCING)
			)),
			leases = &self.leases,
			kv = &self.kv,
			clock = &PgClockMicrosSql,
			cache_domain = &c::KV_DOMAIN_CACHE_ENTRY,
		)
	}

	fn non_additive_v2_ddl_statements(&self) -> Vec<AuditedSql> {
		vec![
			audited_sql!(
				"CREATE TABLE {table} (\
					id pg_catalog.int2 PRIMARY KEY CHECK (id OPERATOR(pg_catalog.=) 1), \
					installation_id pg_catalog.bytea NOT NULL CHECK (pg_catalog.octet_length(installation_id) OPERATOR(pg_catalog.=) 16), \
					schema_version pg_catalog.int4 NOT NULL CHECK (schema_version OPERATOR(pg_catalog.>=) 2), \
					min_protocol_version pg_catalog.int4 NOT NULL CHECK (min_protocol_version OPERATOR(pg_catalog.>=) 1), \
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
					last_fencing_token pg_catalog.int8 CHECK (last_fencing_token OPERATOR(pg_catalog.<>) 0), \
                    holder_id pg_catalog.text COLLATE pg_catalog.\"C\", \
					token_hash pg_catalog.bytea CHECK (token_hash IS NULL OR pg_catalog.octet_length(token_hash) OPERATOR(pg_catalog.=) 32), \
					expires_at pg_catalog.int8, \
					cache_invalidated pg_catalog.bool NOT NULL DEFAULT FALSE, \
					completed_at pg_catalog.int8, \
					completion_holder_id pg_catalog.text COLLATE pg_catalog.\"C\", \
					completion_fencing_token pg_catalog.int8 CHECK (completion_fencing_token IS NULL OR completion_fencing_token OPERATOR(pg_catalog.<) 0), \
					updated_at pg_catalog.int8 NOT NULL, \
					CHECK (last_fencing_token IS NOT NULL OR (holder_id IS NULL AND token_hash IS NULL AND expires_at IS NULL AND completed_at IS NULL)), \
                    PRIMARY KEY (domain, key)\
				)",
				table = &self.leases,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (expires_at, domain, key) WHERE expires_at IS NOT NULL",
				index = &ident(c::INDEX_PARANOID_LEASES_EXPIRY),
				table = &self.leases,
			),
			// Positive tokens belong to imported V1 claims. New grants consume
			// the negative half in unsigned order. The sequence must outlive
			// individual leases, rollbacks and physical table replacements.
			audited_sql!(
				"CREATE SEQUENCE {schema} . {sequence} AS pg_catalog.int8 MINVALUE -9223372036854775808 MAXVALUE -1 START WITH -9223372036854775808 CACHE 1 NO CYCLE",
				schema = &self.schema,
				sequence = &ident(c::SEQUENCE_LEASE_FENCING),
			),
			self.grant_lease_ddl(),
			audited_sql!(
				"CREATE TABLE {table} (\
					gate_kind pg_catalog.int2 NOT NULL CHECK (gate_kind OPERATOR(pg_catalog.=) 0 OR gate_kind OPERATOR(pg_catalog.=) 1), \
					gate_key pg_catalog.bytea NOT NULL, \
					slot_index pg_catalog.int4 NOT NULL CHECK (slot_index OPERATOR(pg_catalog.>=) 0), \
					format_version pg_catalog.int2 NOT NULL CHECK (format_version OPERATOR(pg_catalog.>=) 1), \
					holder_id pg_catalog.text COLLATE pg_catalog.\"C\" NOT NULL, \
					token_hash pg_catalog.bytea NOT NULL CHECK (pg_catalog.octet_length(token_hash) OPERATOR(pg_catalog.=) 32), \
					expires_at pg_catalog.int8 NOT NULL, \
					updated_at pg_catalog.int8 NOT NULL, \
					PRIMARY KEY (gate_kind, gate_key, slot_index)\
				)",
				table = &self.gate_permits,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (expires_at, gate_kind, gate_key, slot_index)",
				index = &ident(c::INDEX_PARANOID_GATE_PERMITS_EXPIRY),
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
                    status pg_catalog.int2 NOT NULL, \
                    schema_identifier pg_catalog.text COLLATE pg_catalog.\"C\" NOT NULL, \
                    schema_version pg_catalog.int4 NOT NULL CHECK (schema_version OPERATOR(pg_catalog.>) 0), \
                    payload_format pg_catalog.int2 NOT NULL CHECK (payload_format OPERATOR(pg_catalog.=) {json} OR payload_format OPERATOR(pg_catalog.=) {bytes}), \
                    priority pg_catalog.int2 NOT NULL CHECK (priority OPERATOR(pg_catalog.>=) {high} AND priority OPERATOR(pg_catalog.<=) {low}), \
                    dead_letter_policy pg_catalog.int2 NOT NULL CHECK (dead_letter_policy OPERATOR(pg_catalog.=) {keep} OR dead_letter_policy OPERATOR(pg_catalog.=) {move_to_history}), \
                    payload pg_catalog.bytea NOT NULL, \
                    dedupe_key pg_catalog.text COLLATE pg_catalog.\"C\", \
                    run_at_or_after pg_catalog.int8 NOT NULL, \
                    retry_count pg_catalog.int4 NOT NULL CHECK (retry_count OPERATOR(pg_catalog.>=) 0), \
                    max_retries pg_catalog.int4 NOT NULL CHECK (max_retries OPERATOR(pg_catalog.>=) 0), \
                    timeout_kind pg_catalog.int2 NOT NULL, timeout_micros pg_catalog.int8, \
                    last_error pg_catalog.text COLLATE pg_catalog.\"C\", \
                    created_at pg_catalog.int8 NOT NULL, updated_at pg_catalog.int8 NOT NULL, \
                    CHECK ((timeout_kind OPERATOR(pg_catalog.=) 0 AND timeout_micros IS NULL) \
                        OR (timeout_kind OPERATOR(pg_catalog.=) 1 AND timeout_micros IS NOT NULL AND timeout_micros OPERATOR(pg_catalog.>) 0))\
                )",
				table = &self.queue_jobs,
				json = &c::STATE_FORMAT_JSON,
				bytes = &c::STATE_FORMAT_BYTES,
				high = &c::QUEUE_PRIORITY_HIGH,
				low = &c::QUEUE_PRIORITY_LOW,
				keep = &c::QUEUE_DEAD_LETTER_POLICY_KEEP_FAILED,
				move_to_history = &c::QUEUE_DEAD_LETTER_POLICY_MOVE_TO_DEAD_LETTERS,
			),
			audited_sql!(
				"CREATE TABLE {history} (LIKE {jobs} INCLUDING CONSTRAINTS, PRIMARY KEY (id), \
                    finished_at pg_catalog.int8 NOT NULL, \
                    original_job_id pg_catalog.bytea CHECK (original_job_id IS NULL OR pg_catalog.octet_length(original_job_id) OPERATOR(pg_catalog.=) 16), \
                    dead_letter_reason pg_catalog.int2 CHECK (dead_letter_reason IS NULL OR (dead_letter_reason OPERATOR(pg_catalog.>=) 1 AND dead_letter_reason OPERATOR(pg_catalog.<=) 4)), \
                    CHECK ((status OPERATOR(pg_catalog.=) 4 AND original_job_id IS NOT NULL AND dead_letter_reason IS NOT NULL) \
                        OR ((status OPERATOR(pg_catalog.=) 2 OR status OPERATOR(pg_catalog.=) 3) AND original_job_id IS NULL AND dead_letter_reason IS NULL))\
                )",
				history = &self.queue_history,
				jobs = &self.queue_jobs,
			),
			audited_sql!(
				"ALTER TABLE {jobs} ADD CHECK (status OPERATOR(pg_catalog.=) 0 OR status OPERATOR(pg_catalog.=) 1)",
				jobs = &self.queue_jobs,
			),
			// Keep renewals independent of the payload and all task, dedupe and listing
			// indexes. Saturate unreachable deadlines rather than overflowing int8.
			audited_sql!(
				"CREATE TABLE {claims} (\
                    id pg_catalog.bytea PRIMARY KEY REFERENCES {jobs}(id) ON DELETE CASCADE, \
                    format_version pg_catalog.int2 NOT NULL CHECK (format_version OPERATOR(pg_catalog.>=) 1), \
                    worker_owner_id pg_catalog.text COLLATE pg_catalog.\"C\" NOT NULL, \
                    claim_token_hash pg_catalog.bytea CHECK (claim_token_hash IS NULL OR pg_catalog.octet_length(claim_token_hash) OPERATOR(pg_catalog.=) 32), \
                    claimed_at pg_catalog.int8 NOT NULL, execution_started_at pg_catalog.int8, \
                    execution_heartbeat_at pg_catalog.int8 NOT NULL, \
                    stale_threshold_micros pg_catalog.int8 NOT NULL CHECK (stale_threshold_micros OPERATOR(pg_catalog.>) 0), \
                    recover_after pg_catalog.int8 GENERATED ALWAYS AS (CASE \
                        WHEN execution_heartbeat_at OPERATOR(pg_catalog.>) ({maximum} OPERATOR(pg_catalog.-) stale_threshold_micros) THEN {maximum} \
                        ELSE execution_heartbeat_at OPERATOR(pg_catalog.+) stale_threshold_micros END) STORED\
                )",
				claims = &self.queue_claims,
				jobs = &self.queue_jobs,
				maximum = &i64::MAX,
			),
			audited_sql!(
				"CREATE UNIQUE INDEX {index} ON {table} (task_name COLLATE pg_catalog.\"C\", dedupe_key COLLATE pg_catalog.\"C\") WHERE dedupe_key IS NOT NULL",
				index = &self.queue_jobs_active_dedupe_index,
				table = &self.queue_jobs,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (task_name COLLATE pg_catalog.\"C\", schema_identifier COLLATE pg_catalog.\"C\", schema_version, payload_format, priority, run_at_or_after, id) WHERE status OPERATOR(pg_catalog.=) 0",
				index = &self.queue_jobs_pending_task_due_index,
				table = &self.queue_jobs,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (recover_after, id)",
				index = &self.queue_claims_recovery_index,
				table = &self.queue_claims,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (status, finished_at, id)",
				index = &self.queue_history_finished_at_index,
				table = &self.queue_history,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (status, id)",
				index = &self.queue_history_status_id_index,
				table = &self.queue_history,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {table} (task_name COLLATE pg_catalog.\"C\", status, id)",
				index = &self.queue_history_task_status_id_index,
				table = &self.queue_history,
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

/// Report each relation's presence in argument order from one snapshot.
pub(crate) async fn check_relation_pair(
	tx: &mut Tx<'_, impl AccessMode>,
	[first, second]: [&PgQualifiedTableName; 2],
) -> Result<(bool, bool), DatabaseError> {
	tx.fetch_one_as(
		c::DB_INSTALLATION_VALIDATE_TABLE_LABEL,
		owned_portable_query(RELATION_PAIR_EXISTS_TEMPLATE)
			.bind_validated(first.quoted().to_string())
			.bind_validated(second.quoted().to_string()),
	)
	.await
}

fn ident(name: &str) -> PgIdentifier {
	PgIdentifier::new(name).expect("derived Paranoid identifier is valid")
}
