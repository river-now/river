//! Shared PostgreSQL environment variables, SQLSTATE codes, table and index names, protocol
//! versions, operation labels, and SQL fragments.
//!
//! Publicly documented constants remain re-exported from their domain modules. This module holds
//! one canonical definition for strings shared across Paranoid modules, sibling crates, and
//! verification suites.

// This budget covers SQL and all parameter bytes in one pipeline.
pub(crate) const MAX_WIRE_REQUEST_BYTES: usize = (1 << 30) - 1;

/// This table tracks the coherence protocol version and event retention.
pub const TABLE_COHERENCE_STATE: &str = "paranoid_coherence_state_v1";
/// This table identifies the native collections that Paranoid tracks.
pub const TABLE_COHERENCE_COLLECTIONS: &str = "paranoid_coherence_collections_v1";
/// This table stores invalidations in the same transaction as the data changes.
pub const TABLE_COHERENCE_EVENTS: &str = "paranoid_coherence_events_v1";
pub(crate) const INDEX_COHERENCE_WRITER: &str = "paranoid_coherence_writer_v1";
pub(crate) const FUNCTION_CAPTURE_RECORD: &str = "paranoid_capture_record_v1";
pub(crate) const FUNCTION_CAPTURE_COUNTER: &str = "paranoid_capture_counter_v1";
pub(crate) const FUNCTION_PRUNE_COHERENCE: &str = "paranoid_prune_coherence_v1";
pub(crate) const FUNCTION_MAINTAIN_COHERENCE: &str = "paranoid_maintain_coherence_v1";
pub(crate) const TRIGGER_CAPTURE: &str = "paranoid_capture_v1";
pub(crate) const TRIGGER_MAINTAIN_COHERENCE: &str = "paranoid_maintain_coherence_v1";
// Version 1 compares the entire record namespace against the registration.
// A scoped registration covers a logical collection prefix, so its writes
// would silently escape capture under the earlier trigger.
pub(crate) const COHERENCE_VERSION: i16 = 2;
pub(crate) const COHERENCE_COUNTER: i16 = -1;
pub(crate) const COHERENCE_SQL: i16 = -2;
pub(crate) const MACHINE_REGISTRATION_VERSION: u8 = 1;
// Version, optional source deadline, key count and length-prefixed keys,
// followed by the source checkpoint. The two byte budgets are independent.
pub(crate) const MACHINE_REGISTRATION_MAX_BYTES: usize = 2 * size_of::<u8>()
	+ size_of::<i64>()
	+ (1 + primitives_rs::coherence::MAX_DEPENDENCIES) * size_of::<u16>()
	+ 2 * primitives_rs::coherence::MAX_EVIDENCE_BYTES;
/// Identifies rollback scopes for an attempt and its alternatives.
pub const ATTEMPT_LABEL: &str = "db.attempt";
/// A complete snapshot delta or transaction report can contain at most this many events.
pub const COHERENCE_EVENT_LIMIT: usize = 2_048;
/// A maintenance pass deletes at most this many events.
pub const COHERENCE_PRUNE_LIMIT: i32 = 1_024;
/// This label identifies operations that install the optional coherence protocol.
pub const COHERENCE_INSTALL_LABEL: &str = "coherence.install";
/// This label identifies collection registration for automatic write tracking.
pub const COHERENCE_REGISTER_LABEL: &str = "coherence.register";
/// This label identifies the lock attempt that checks for active writers during registration.
pub const COHERENCE_ACTIVATION_LABEL: &str = "coherence.activate";
/// This label identifies reads of a snapshot and its changes.
pub const COHERENCE_REFRESH_LABEL: &str = "coherence.refresh";
/// This label identifies application SQL reads with declared dependencies.
pub const COHERENCE_READ_SQL_LABEL: &str = "coherence.read_sql";
/// This label identifies writes of application-defined invalidations.
pub const COHERENCE_TOUCH_LABEL: &str = "coherence.touch";
/// This label identifies reads of the transaction's write set.
pub const COHERENCE_WRITES_LABEL: &str = "coherence.writes";
/// This label identifies operations that prune old invalidations.
pub const COHERENCE_PRUNE_LABEL: &str = "coherence.prune";

// ---------------------------------------------------------------------------
// Database deadlines
// ---------------------------------------------------------------------------

/// Last supported database time, in Unix microseconds (9999-12-31T23:59:59.999999Z).
pub(crate) const LATEST_SUPPORTED_DATABASE_TIME_MICROS: i64 = 253_402_300_799_999_999;
/// A delay up to this bound can always be added to a supported database time.
pub(crate) const MAX_DATABASE_DELAY: std::time::Duration = std::time::Duration::from_micros(
	(i64::MAX - LATEST_SUPPORTED_DATABASE_TIME_MICROS).cast_unsigned(),
);

// ---------------------------------------------------------------------------
// PostgreSQL environment variables and catalog literals
// ---------------------------------------------------------------------------

/// PostgreSQL client startup-options environment variable.
pub const PGOPTIONS_ENV_VAR: &str = "PGOPTIONS";
/// PostgreSQL client certificate path environment variable.
pub const PGSSLCERT_ENV_VAR: &str = "PGSSLCERT";
/// PostgreSQL client private-key path environment variable.
pub const PGSSLKEY_ENV_VAR: &str = "PGSSLKEY";
/// PostgreSQL client CA bundle path environment variable.
pub const PGSSLROOTCERT_ENV_VAR: &str = "PGSSLROOTCERT";
/// PostgreSQL client password environment variable.
pub const PGPASSWORD_ENV_VAR: &str = "PGPASSWORD";
/// PostgreSQL client numeric host address environment variable.
pub const PGHOSTADDR_ENV_VAR: &str = "PGHOSTADDR";
/// PostgreSQL server data directory environment variable.
pub const PGDATA_ENV_VAR: &str = "PGDATA";

/// PostgreSQL connection URL scheme (`postgres`).
pub const PG_URL_SCHEME_POSTGRES: &str = "postgres";
/// PostgreSQL connection URL scheme (`postgresql`).
pub const PG_URL_SCHEME_POSTGRESQL: &str = "postgresql";
/// PostgreSQL URL query parameter naming the host or socket directory.
pub const PG_URL_QUERY_HOST: &str = "host";
/// PostgreSQL URL query parameter naming the numeric IP address.
pub const PG_URL_QUERY_HOSTADDR: &str = "hostaddr";
/// PostgreSQL URL query parameter naming the TCP port.
pub const PG_URL_QUERY_PORT: &str = "port";
/// PostgreSQL URL query parameter naming the database.
pub const PG_URL_QUERY_DBNAME: &str = "dbname";
/// PostgreSQL URL query parameter naming the database user.
pub const PG_URL_QUERY_USER: &str = "user";
/// PostgreSQL URL query parameter naming the database password.
pub const PG_URL_QUERY_PASSWORD: &str = "password";

/// PostgreSQL built-in `boolean` type name in `pg_catalog`.
pub const PG_TYPE_BOOL: &str = "pg_catalog.bool";
/// PostgreSQL built-in `int2` type name in `pg_catalog`.
pub const PG_TYPE_INT2: &str = "pg_catalog.int2";
/// PostgreSQL built-in `int4` type name in `pg_catalog`.
pub const PG_TYPE_INT4: &str = "pg_catalog.int4";
/// PostgreSQL built-in `int8` type name in `pg_catalog`.
pub const PG_TYPE_INT8: &str = "pg_catalog.int8";
/// PostgreSQL built-in `float8` type name in `pg_catalog`.
pub const PG_TYPE_FLOAT8: &str = "pg_catalog.float8";
/// PostgreSQL built-in `timestamptz` type name in `pg_catalog`.
pub const PG_TYPE_TIMESTAMPTZ: &str = "pg_catalog.timestamptz";
/// PostgreSQL built-in `date` type name in `pg_catalog`.
pub const PG_TYPE_DATE: &str = "pg_catalog.date";
/// PostgreSQL built-in `jsonb` type name in `pg_catalog`.
pub const PG_TYPE_JSONB: &str = "pg_catalog.jsonb";
/// PostgreSQL built-in `uuid` type name in `pg_catalog`.
pub const PG_TYPE_UUID: &str = "pg_catalog.uuid";
/// PostgreSQL built-in `bytea` type name in `pg_catalog`.
pub const PG_TYPE_BYTEA: &str = "pg_catalog.bytea";
/// PostgreSQL built-in `text[]` array type name in `pg_catalog`.
pub const PG_TYPE_TEXT_ARRAY: &str = "pg_catalog.text[]";
/// PostgreSQL built-in `bytea[]` array type name in `pg_catalog`.
pub const PG_TYPE_BYTEA_ARRAY: &str = "pg_catalog.bytea[]";
/// PostgreSQL built-in `int8[]` array type name in `pg_catalog`.
pub const PG_TYPE_INT8_ARRAY: &str = "pg_catalog.int8[]";

/// PostgreSQL positive infinity text for dates and timestamps.
pub const PG_TEMPORAL_INFINITY: &str = "infinity";
/// PostgreSQL negative infinity text for dates and timestamps.
pub const PG_TEMPORAL_NEG_INFINITY: &str = "-infinity";
/// PostgreSQL era suffix for dates and timestamps before 1 AD.
pub const PG_TEMPORAL_BC_SUFFIX: &str = " BC";

// ---------------------------------------------------------------------------
// PostgreSQL SQLSTATE classes and codes
// ---------------------------------------------------------------------------

/// SQLSTATE class prefix for connection exceptions (`08`).
pub const SQLSTATE_CLASS_CONNECTION_EXCEPTION: &str = "08";
/// SQLSTATE class prefix for insufficient resources (`53`).
pub const SQLSTATE_CLASS_INSUFFICIENT_RESOURCES: &str = "53";
/// SQLSTATE class prefix for system errors (`58`).
pub const SQLSTATE_CLASS_SYSTEM_ERROR: &str = "58";

/// SQLSTATE for a division-by-zero error.
pub const SQLSTATE_DIVISION_BY_ZERO: &str = "22012";
/// SQLSTATE for a unique constraint violation.
pub const SQLSTATE_UNIQUE_VIOLATION: &str = "23505";
/// SQLSTATE for a foreign key constraint violation.
pub const SQLSTATE_FOREIGN_KEY_VIOLATION: &str = "23503";
/// SQLSTATE for a check constraint violation.
pub const SQLSTATE_CHECK_VIOLATION: &str = "23514";
/// SQLSTATE for a not-null constraint violation.
pub const SQLSTATE_NOT_NULL_VIOLATION: &str = "23502";
/// SQLSTATE for a write attempted inside a read-only SQL transaction.
pub const SQLSTATE_READ_ONLY_SQL_TRANSACTION: &str = "25006";
/// SQLSTATE for a command issued inside an already aborted SQL transaction.
pub const SQLSTATE_IN_FAILED_SQL_TRANSACTION: &str = "25P02";
/// SQLSTATE for a non-existent database catalog name.
pub const SQLSTATE_INVALID_CATALOG_NAME: &str = "3D000";
/// SQLSTATE for a non-existent schema name.
pub const SQLSTATE_INVALID_SCHEMA_NAME: &str = "3F000";
/// SQLSTATE for a serialization failure.
pub const SQLSTATE_SERIALIZATION_FAILURE: &str = "40001";
/// SQLSTATE for a detected deadlock.
pub const SQLSTATE_DEADLOCK_DETECTED: &str = "40P01";
/// SQLSTATE for insufficient privilege.
pub const SQLSTATE_INSUFFICIENT_PRIVILEGE: &str = "42501";
/// SQLSTATE for an undefined column.
pub const SQLSTATE_UNDEFINED_COLUMN: &str = "42703";
/// SQLSTATE for an incompatible object type.
pub const SQLSTATE_WRONG_OBJECT_TYPE: &str = "42809";
/// SQLSTATE for an undefined table or relation.
pub const SQLSTATE_UNDEFINED_TABLE: &str = "42P01";
/// SQLSTATE for a duplicate table or relation.
pub const SQLSTATE_DUPLICATE_TABLE: &str = "42P07";
/// SQLSTATE for a non-blocking lock request that could not acquire a lock.
pub const SQLSTATE_LOCK_NOT_AVAILABLE: &str = "55P03";
/// SQLSTATE for a canceled query or statement timeout.
pub const SQLSTATE_QUERY_CANCELED: &str = "57014";
/// SQLSTATE for an administrator-initiated shutdown.
pub const SQLSTATE_ADMIN_SHUTDOWN: &str = "57P01";
/// SQLSTATE for a server crash shutdown.
pub const SQLSTATE_CRASH_SHUTDOWN: &str = "57P02";
/// SQLSTATE for a server that is not yet accepting connections.
pub const SQLSTATE_CANNOT_CONNECT_NOW: &str = "57P03";

// ---------------------------------------------------------------------------
// Shared SQL statements and fragments (used by `src/db` and domain engines)
// ---------------------------------------------------------------------------

/// SQL statement emitted to start a read-only pool transaction.
pub const DB_BEGIN_READ_ONLY_SQL: &str = "BEGIN ISOLATION LEVEL READ COMMITTED READ ONLY";
/// SQL statement emitted to start a write-pool transaction.
pub const DB_BEGIN_WRITE_POOL_SQL: &str = "BEGIN ISOLATION LEVEL READ COMMITTED";
/// Paranoid rejects direct calls to these functions on pooled connections.
pub const PG_SESSION_FUNCTIONS: &[&str] = &[
	"set_config",
	"setseed",
	"pg_notify",
	"pg_advisory_lock",
	"pg_try_advisory_lock",
	"pg_advisory_lock_shared",
	"pg_try_advisory_lock_shared",
	"pg_advisory_unlock",
	"pg_advisory_unlock_shared",
	"pg_advisory_unlock_all",
];
pub(crate) const PG_CATALOG_SCHEMA: &str = "pg_catalog";
pub(crate) const PG_TEMP_SCHEMA: &str = "pg_temp";
pub(crate) const PG_SEED: &str = "seed";
pub(crate) const PG_TRANSACTION_READ_ONLY: &str = "transaction_read_only";
pub(crate) const PG_SYNCHRONOUS_COMMIT: &str = "synchronous_commit";
macro_rules! client_connection_check_interval {
	() => {
		"client_connection_check_interval"
	};
}
pub(crate) const PG_CLIENT_CONNECTION_CHECK_INTERVAL: &str = client_connection_check_interval!();

/// SQL prefix setting `client_connection_check_interval` locally inside a transaction.
pub const DB_SET_LOCAL_CLIENT_CONNECTION_CHECK_INTERVAL_PREFIX_SQL: &str =
	concat!("SET LOCAL ", client_connection_check_interval!(), " = ");
/// SQL probe statement run before `COMMIT` when a prior statement in the transaction failed.
pub const DB_TX_COMMIT_PROBE_SQL: &str =
	"/* Paranoid: pre-commit transaction state probe */ SELECT 1";
/// SQL statement sent to abort a PostgreSQL transaction when a fault hook rejects a statement.
pub const DB_TX_FAULT_ABORT_SQL: &str = "/* Paranoid: the fault hook of a database operation observer failed an operation of this transaction */ SELECT 1 OPERATOR(pg_catalog./) 0";

macro_rules! pg_clock_timestamp_unix_micros_sql {
	() => {
		"pg_catalog.floor(EXTRACT(EPOCH FROM pg_catalog.clock_timestamp()) OPERATOR(pg_catalog.*) 1000000)::pg_catalog.int8"
	};
}

/// SQL expression returning the current PostgreSQL statement-start instant in Unix microseconds.
///
/// `pg_catalog.statement_timestamp()` is `STABLE` within a single statement, advances on every
/// statement inside a transaction, and allows B-tree index scans on deadline and expiry predicates.
pub const PG_STATEMENT_TIMESTAMP_UNIX_MICROS_SQL: &str = "pg_catalog.floor(EXTRACT(EPOCH FROM pg_catalog.statement_timestamp()) OPERATOR(pg_catalog.*) 1000000)::pg_catalog.int8";

/// SQL expression returning the current PostgreSQL wall-clock instant in Unix microseconds.
///
/// Reserved for direct wall-clock observation and post-lock `FOR UPDATE` queries where the
/// timestamp must be evaluated after acquiring row locks.
pub const PG_CLOCK_TIMESTAMP_UNIX_MICROS_SQL: &str = pg_clock_timestamp_unix_micros_sql!();

/// SQL query returning the current PostgreSQL wall-clock instant in Unix microseconds.
pub const PG_OBSERVE_TIME_SQL: &str = concat!("SELECT ", pg_clock_timestamp_unix_micros_sql!());
/// A transaction snapshot that predates the installation lock can hide a protocol change.
pub(crate) const PG_READ_COMMITTED_SQL: &str = "(pg_catalog.current_setting('transaction_isolation') COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) 'read committed'::pg_catalog.text)";
/// This expression checks whether PostgreSQL runs on a standby before allowing read reuse.
pub const PG_IN_RECOVERY_SQL: &str = "pg_catalog.pg_is_in_recovery()";
pub(crate) const INSTALLATION_ISOLATION_ERROR: &str =
	"Paranoid storage operations require READ COMMITTED isolation";

/// SQL statement acquiring the transaction-scoped installation bootstrap advisory lock.
pub const INSTALLATION_BOOTSTRAP_LOCK_SQL: &str = "SELECT pg_catalog.pg_advisory_xact_lock($1, $2)";

pub(crate) const DB_OPERATION_SAVEPOINT: &str = "SAVEPOINT paranoid_operation";
pub(crate) const DB_OPERATION_ROLLBACK: &str = "ROLLBACK TO SAVEPOINT paranoid_operation";
pub(crate) const DB_OPERATION_RELEASE: &str = "RELEASE SAVEPOINT paranoid_operation";

/// Check both relations in one catalog snapshot.
pub const PG_RELATION_PAIR_EXISTS_SQL: &str =
	"SELECT pg_catalog.to_regclass($1) IS NOT NULL, pg_catalog.to_regclass($2) IS NOT NULL";
/// SQL query checking whether a relation exists via `pg_catalog.to_regclass`.
pub const PG_RELATION_EXISTS_SQL: &str = "SELECT pg_catalog.to_regclass($1) IS NOT NULL";

/// Returns the first required table that is missing or has the wrong relation kind.
pub const PG_MISSING_INSTALLATION_TABLE_SQL: &str = "SELECT name FROM pg_catalog.unnest($1::pg_catalog.text[]) WITH ORDINALITY AS required(name, position) \
	 WHERE NOT EXISTS (SELECT 1 FROM pg_catalog.pg_class AS relation \
	 WHERE relation.oid OPERATOR(pg_catalog.=) pg_catalog.to_regclass(required.name) \
	 AND relation.relkind OPERATOR(pg_catalog.=) 'r'::pg_catalog.\"char\") \
	 ORDER BY position LIMIT 1";

/// SQL query checking whether a schema exists in `pg_catalog.pg_namespace`.
pub const PG_SCHEMA_EXISTS_SQL: &str = "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace \
	WHERE nspname::pg_catalog.text COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\")";

/// SQL statement configuring transaction-local `statement_timeout` for bounded write transactions.
pub const DB_SET_LOCAL_STATEMENT_TIMEOUT_SQL: &str =
	"SELECT pg_catalog.set_config('statement_timeout', $1, true)";

// ---------------------------------------------------------------------------
// Installation protocol, schema versions, and advisory lock constants
// ---------------------------------------------------------------------------

/// Maximum number of source rows per default upgrade backfill batch.
pub const UPGRADE_BACKFILL_BATCH_SIZE: u32 = 500;

/// Current Paranoid schema layout version (dedicated typed PostgreSQL tables).
pub const PARANOID_SCHEMA_VERSION: i32 = 2;
/// Protocol version recorded in `paranoid_instances` while a V2 runtime coexists with v1 binaries
/// (`0.0.1-pre.0` through `0.0.1-pre.14`) before V2 cutover.
pub const PARANOID_PROTOCOL_VERSION_V1_COEXISTING: i32 = 1;
/// Protocol version recorded in `paranoid_instances` while a V2 runtime still reads legacy v1 tables
/// during an in-progress v1-to-V2 online backfill.
pub const PARANOID_PROTOCOL_VERSION_MIGRATING_FROM_V1: i32 = 2;
/// First protocol with the dedicated native layout.
pub const FIRST_NATIVE_PROTOCOL: i32 = 3;
/// Current protocol version recorded in `paranoid_instances` for steady-state V2 runtimes.
pub const PARANOID_PROTOCOL_VERSION: i32 = 4;
/// Storage compatibility epoch representing five-table v1 installations (`0.0.1-pre.0` through
/// `0.0.1-pre.14`).
pub const PARANOID_STORAGE_EPOCH_V1: i32 = 1;
/// Storage compatibility epoch representing V2 dedicated-table installations.
pub const PARANOID_STORAGE_EPOCH_V2: i32 = 2;
/// Initial per-row `format_version` written into V2 tables.
pub const CURRENT_FORMAT_VERSION: i16 = 1;
/// Highest per-row `format_version` that this release reads and mutates.
pub const MAX_SUPPORTED_FORMAT_VERSION: i16 = 1;
/// Prefix for PostgreSQL `CHECK (format_version >= V)` fence constraint names.
pub const FORMAT_FENCE_CONSTRAINT_PREFIX: &str = "paranoid_min_format_version_";

/// Advisory lock class identifier for installation bootstrap and upgrade transitions.
pub const INSTALLATION_BOOTSTRAP_LOCK_CLASS_ID: i32 = i32::from_be_bytes(*b"para");
/// Advisory lock object identifier for installation bootstrap and upgrade transitions.
pub const INSTALLATION_BOOTSTRAP_LOCK_OBJECT_ID: i32 = i32::from_be_bytes(*b"boot");

/// Dead-letter policy wire code for `QueueDeadLetterPolicy::KeepFailed`.
pub const QUEUE_DEAD_LETTER_POLICY_KEEP_FAILED: i16 = 1;
/// Dead-letter policy wire code for `QueueDeadLetterPolicy::MoveToDeadLetters`.
pub const QUEUE_DEAD_LETTER_POLICY_MOVE_TO_DEAD_LETTERS: i16 = 2;

/// Upgrade state phase string indicating `0.0.1-pre.14` rows are being moved into V2 tables.
pub const UPGRADE_PHASE_FROM_V1_MIGRATING: &str = "from_v1_migrating";
/// The four V1 data tables are empty. Retirement waits for their last readers.
pub const UPGRADE_PHASE_FROM_V1_DRAINING: &str = "from_v1_draining";
/// The source and destination protocols identify a single compiled conversion.
pub const UPGRADE_PHASE_NATIVE_COPY: &str = "native_copy";
/// Verification succeeded and the source layout can retire.
pub const UPGRADE_PHASE_NATIVE_RETIRE: &str = "native_retire";
/// The source protocol identifies the representation to convert.
pub const UPGRADE_STATE_FIELD_SOURCE_PROTOCOL: &str = "source_protocol";
/// JSON field name carrying the upgrade phase in `paranoid_installation.upgrade_state`.
pub const UPGRADE_STATE_FIELD_PHASE: &str = "phase";
/// Database clock when the legacy storage fence took effect.
pub const UPGRADE_STATE_FIELD_CUTOVER_MICROS: &str = "cutover_micros";
/// Stale threshold and terminal disposition for remaining V1 jobs.
pub const UPGRADE_STATE_FIELD_QUEUE_RECOVERY: &str = "queue_recovery";
/// JSON field name carrying legacy `paranoid_app` scope descriptors in `paranoid_installation.upgrade_state`.
pub const UPGRADE_STATE_FIELD_APP_SCOPES: &str = "app_scopes";
/// JSON field name carrying retired `0.0.0-pre.10` table metadata in `paranoid_installation.upgrade_state`.
pub const UPGRADE_STATE_FIELD_RETIRED_V10: &str = "retired_v10";
/// JSON field name carrying hex-encoded namespace bytes inside `app_scopes` descriptors.
pub const UPGRADE_STATE_FIELD_NAMESPACE_HEX: &str = "namespace_hex";

// ---------------------------------------------------------------------------
// Dedicated typed V2 PostgreSQL table and index names (11 tables)
// ---------------------------------------------------------------------------

/// Singleton installation metadata table.
pub const TABLE_PARANOID_INSTALLATION: &str = "paranoid_installation";
/// Minimal 4-column live process registration table.
pub const TABLE_PARANOID_INSTANCES: &str = "paranoid_instances";

/// Unified KV storage table (core raw, named raw, typed versioned documents, and coalescing cache entries).
pub const TABLE_PARANOID_KV: &str = "paranoid_kv";

/// Unified integer and flag table (counters, cache invalidation epochs, topic heads, topic cursors, and queue pauses).
pub const TABLE_PARANOID_COUNTERS: &str = "paranoid_counters";
/// Fleet lease table (backing `PgLease`, `PgMutex`, `PgCron`, `PgOnce`, `PgCoalescingCache`, and Queue cleanup).
pub const TABLE_PARANOID_LEASES: &str = "paranoid_leases";
/// The noncycling sequence orders new grants above all positive V1 tokens.
pub const SEQUENCE_LEASE_FENCING: &str = "paranoid_lease_fencing";
/// Acquires a coordination claim after serializing grants of its key.
pub const FUNCTION_GRANT_LEASE: &str = "paranoid_grant_lease";
/// Expired claims in installation cleanup order.
pub const INDEX_PARANOID_LEASES_EXPIRY: &str = "paranoid_leases_expiry";
/// Versioned settings shared by all keys using a policy.
pub const TABLE_PARANOID_GATE_POLICIES: &str = "paranoid_gate_policies";
/// One active version per policy.
pub const INDEX_GATE_POLICY_ACTIVE: &str = "paranoid_gate_policy_active";
/// Retired versions in cleanup order.
pub const INDEX_GATE_POLICY_RETIRED: &str = "paranoid_gate_policy_retired";
/// Activity that references an old policy.
pub const INDEX_GATE_ACTIVITY_GENERATION: &str = "paranoid_gate_activity_generation";
/// Throttlers and semaphores identify resources independently of the policy.
pub const INDEX_GATE_RESOURCE: &str = "paranoid_gate_resource";
/// A keyed limiter scopes each account to a single policy.
pub const INDEX_GATE_ACCOUNT: &str = "paranoid_gate_account";
/// Per-key activity for throttlers, semaphores, and keyed rate limiters.
pub const TABLE_PARANOID_GATE_ACTIVITY: &str = "paranoid_gate_activity";
/// In-flight closed-circuit decisions that may still affect the failure count.
pub const TABLE_PARANOID_GATE_SETTLEMENTS: &str = "paranoid_gate_settlements";
/// Order a runtime’s outstanding settlements for local reclamation.
pub const INDEX_GATE_SETTLEMENT_OWNER: &str = "paranoid_gate_settlement_owner";
/// Fleet gate concurrency permits.
pub const TABLE_PARANOID_GATE_PERMITS: &str = "paranoid_gate_permits";
/// Expired concurrency permits in installation cleanup order.
pub const INDEX_PARANOID_GATE_PERMITS_EXPIRY: &str = "paranoid_gate_permits_expiry";
/// Fleet topic event table.
pub const TABLE_PARANOID_TOPIC_EVENTS: &str = "paranoid_topic_events";

/// Unified Queue jobs table (active, completed, failed, and dead-letter jobs).
pub const TABLE_PARANOID_QUEUE_JOBS: &str = "paranoid_queue_jobs";
/// Terminal jobs and dead letters.
pub const TABLE_PARANOID_QUEUE_HISTORY: &str = "paranoid_queue_history";
/// Running claims. Heartbeat writes touch only this relation.
pub const TABLE_PARANOID_QUEUE_CLAIMS: &str = "paranoid_queue_claims";
/// Schema shared by the initial JSON representation of each task, including V1 jobs.
pub const QUEUE_JSON_SCHEMA: &str = "paranoid.queue.json";
/// Original JSON representation.
pub const QUEUE_JSON_VERSION: u32 = 1;
/// JSON payload.
pub const STATE_FORMAT_JSON: i16 = 1;
/// Binary payload.
pub const STATE_FORMAT_BYTES: i16 = 2;
/// Higher priority is sorted first.
pub const QUEUE_PRIORITY_HIGH: i16 = 0;
/// Default priority.
pub const QUEUE_PRIORITY_NORMAL: i16 = 1;
/// Lower priority is sorted last.
pub const QUEUE_PRIORITY_LOW: i16 = 2;

/// Index on `paranoid_instances(expires_at)`.
pub const INDEX_PARANOID_INSTANCES_EXPIRES_AT: &str = "paranoid_instances_expires_at";
/// Orders cache entries by publication epoch within each cache.
pub const INDEX_PARANOID_KV_CACHE_EPOCH: &str = "paranoid_kv_cache_epoch";
/// Expiration order across all scopes in the kv table.
pub const INDEX_PARANOID_KV_GLOBAL_EXPIRY: &str = "paranoid_kv_global_expiry";
/// Expiration order across all scopes in the topic_events table.
pub const INDEX_PARANOID_TOPIC_EVENTS_GLOBAL_EXPIRY: &str = "paranoid_topic_events_global_expiry";
/// Expiration order across all scopes in the gate_activity table.
pub const INDEX_PARANOID_GATE_ACTIVITY_GLOBAL_EXPIRY: &str = "paranoid_gate_activity_global_expiry";
/// Only raw and document collections support scoped expiry cleanup.
/// Partial expiry index on `paranoid_kv(domain, namespace, expires_at, key)`.
pub const INDEX_PARANOID_KV_EXPIRES_AT: &str = "paranoid_kv_expires_at";
/// Index on `paranoid_gate_activity(group_name, expires_at)`.
pub const INDEX_PARANOID_GATE_ACTIVITY_EXPIRES_AT: &str = "paranoid_gate_activity_expires_at";
/// Index on `paranoid_topic_events(topic_key, expires_at, sequence)`.
pub const INDEX_PARANOID_TOPIC_EVENTS_EXPIRES_AT: &str = "paranoid_topic_events_expires_at";
/// Active deduplication within a task.
pub const INDEX_PARANOID_QUEUE_JOBS_ACTIVE_DEDUPE: &str = "paranoid_queue_jobs_active_dedupe";
/// Seek each eligible task representation and priority by due time and ID.
pub const INDEX_PARANOID_QUEUE_JOBS_PENDING_TASK_DUE: &str = "paranoid_queue_jobs_pending_task_due";
/// Heartbeat deadlines in recovery order.
pub const INDEX_PARANOID_QUEUE_CLAIMS_RECOVERY: &str = "paranoid_queue_claims_recovery";
/// Bounded retention passes by status.
pub const INDEX_PARANOID_QUEUE_HISTORY_FINISHED_AT: &str = "paranoid_queue_history_finished_at";
/// Status-filtered history listing.
pub const INDEX_PARANOID_QUEUE_HISTORY_STATUS_ID: &str = "paranoid_queue_history_status_id";
/// Task-filtered history listing.
pub const INDEX_PARANOID_QUEUE_HISTORY_TASK_STATUS_ID: &str =
	"paranoid_queue_history_task_status_id";
/// Status-filtered active queue listing.
pub const INDEX_PARANOID_QUEUE_JOBS_STATUS_ID: &str = "paranoid_queue_jobs_status_id";
/// Index on `paranoid_queue_jobs(task_name, status, id)` for task-filtered queue listing.
pub const INDEX_PARANOID_QUEUE_JOBS_TASK_STATUS_ID: &str = "paranoid_queue_jobs_task_status_id";
/// Sentinel `expires_at` value (`i64::MIN`) used exclusively for uncommitted absent-key lock
/// placeholder rows during `PgRaw::mutate` and `PgDocument::mutate`. Placeholders are deleted
/// before `COMMIT` (or rolled back on transaction abort), so no committed row carries this value.
pub const ABSENT_LOCK_PLACEHOLDER_EXPIRES_AT: i64 = i64::MIN;

/// Logical record namespace used by the installation-wide raw collection.
pub const CORE_RAW_NAMESPACE: &[u8] = b"paranoid.core.raw";
/// Raw byte records.
pub const KV_DOMAIN_RAW: i16 = 1;
/// Authenticated encrypted byte records.
pub const KV_DOMAIN_ENCRYPTED_RAW: i16 = 5;
/// Authenticated encrypted typed documents.
pub const KV_DOMAIN_ENCRYPTED_DOCUMENT: i16 = 6;
/// Plain typed documents.
pub const KV_DOMAIN_DOCUMENT: i16 = 2;
/// `paranoid_kv.domain` discriminator for coalescing cache entries. The namespace stores the UTF-8 cache name.
pub const KV_DOMAIN_CACHE_ENTRY: i16 = 3;
/// Read-only application schema registrations preserved from published storage layouts.
pub const KV_DOMAIN_LEGACY_SCHEMA: i16 = 4;
/// Physical identities in scoped collections use independent domains.
pub(crate) const KV_DOMAIN_SCOPED_RAW: i16 = 7;
pub(crate) const KV_DOMAIN_SCOPED_DOCUMENT: i16 = 8;
pub(crate) const KV_DOMAIN_SCOPED_ENCRYPTED_RAW: i16 = 9;
pub(crate) const KV_DOMAIN_SCOPED_ENCRYPTED_DOCUMENT: i16 = 10;
pub(crate) const STORAGE_SCOPE_VERSION: u8 = 1;

/// `paranoid_counters.domain` discriminator for `PgCounter` rows.
pub const COUNTER_DOMAIN_COUNTER: i16 = 0;
/// `paranoid_counters.domain` discriminator for `PgCoalescingCache` invalidation epochs.
pub const COUNTER_DOMAIN_CACHE_EPOCH: i16 = 1;
/// `paranoid_counters.domain` discriminator for `PgTopic` commit-ordered sequence heads.
pub const COUNTER_DOMAIN_TOPIC_HEAD: i16 = 2;
/// `paranoid_counters.domain` discriminator for `PgTopic` subscription cursors.
pub const COUNTER_DOMAIN_TOPIC_CURSOR: i16 = 3;
/// `paranoid_counters.domain` discriminator for `PgQueue` pause flags (`0` = unpaused, `1` = paused).
pub const COUNTER_DOMAIN_QUEUE_PAUSE: i16 = 4;
/// This bit pauses producer enqueues.
pub const QUEUE_PAUSE_ENQUEUE: i64 = 1;
/// This bit pauses worker claims.
pub const QUEUE_PAUSE_CLAIMS: i64 = 2;
/// V1 pauses disable both operations.
pub const QUEUE_PAUSE_BOTH: i64 = QUEUE_PAUSE_ENQUEUE | QUEUE_PAUSE_CLAIMS;

/// `paranoid_leases.domain` discriminator for framework leases (`PgMutex`, `PgCron`, `PgCoalescingCache`, Queue cleanup).
pub const LEASE_DOMAIN_LEASE: i16 = 0;
/// `paranoid_leases.domain` discriminator for `PgOnce` execution leases and completions.
pub const LEASE_DOMAIN_ONCE: i16 = 1;
/// Application lease keys can contain any framework prefix.
pub const LEASE_DOMAIN_APPLICATION: i16 = 2;

/// `paranoid_gate_activity.kind` and `paranoid_gate_permits.gate_kind` discriminator for `PgSemaphore`.
pub const GATE_KIND_SEMAPHORE: i16 = 0;
/// `paranoid_gate_activity.kind` and `paranoid_gate_permits.gate_kind` discriminator for `PgThrottler`.
pub const GATE_KIND_THROTTLER: i16 = 1;
/// Per-key budgets scoped by a group.
pub const GATE_KIND_RATE_LIMITER: i16 = 2;
/// V1 supplied only a resource key. A native policy claims the activity on first use.
pub const UNBOUND_GATE_POLICY: &str = "";
/// Domain for verifying pending closed-circuit task outcomes.
pub const GATE_SETTLEMENT_TOKEN_HASH_CONTEXT: &str = "paranoid/gate-settlement-token/v2";

/// JSON wire field name carrying a projection scalar kind tag inside legacy v1 `index_fields`.
pub const PROJECTION_WIRE_KIND_KEY: &str = "kind";
/// JSON wire field name carrying a projection scalar value inside legacy v1 `index_fields`.
pub const PROJECTION_WIRE_VALUE_KEY: &str = "value";
/// Projection wire scalar kind tag for timestamp values in legacy v1 `index_fields`.
pub const PROJECTION_WIRE_KIND_TIMESTAMP: &str = "timestamp";
/// Projection wire scalar kind tag for bytewise text values in legacy v1 `index_fields`.
pub const PROJECTION_WIRE_KIND_BYTEWISE_TEXT: &str = "bytewise_text";
/// Projection wire scalar kind tag for boolean values in legacy v1 `index_fields`.
pub const PROJECTION_WIRE_KIND_BOOLEAN: &str = "boolean";
/// Projection wire scalar kind tag for raw byte values in legacy v1 `index_fields`.
pub const PROJECTION_WIRE_KIND_BYTES: &str = "bytes";

// ---------------------------------------------------------------------------
// KV, Fleet, and Queue domain constants
// ---------------------------------------------------------------------------

/// Associated data for authenticated record values.
pub const RECORD_ASSOCIATED_DATA_HEADER: &[u8] = b"paranoid.kv.record.v2\0";
/// The V1 application scope's storage identity.
pub const APP_STORAGE_IDENTITY: &[u8] = b"paranoid.app";

/// Separator used when composing persisted colon-delimited KV and Lease keys.
pub const KEY_SEPARATOR: &str = "::";
/// Separator placed between a Lease holder prefix and its generated sortable identifier.
pub const HOLDER_SEPARATOR: &str = ":";

/// Lease key prefix for mutexes.
pub const MUTEX_LEASE_KEY_PREFIX: &str = "paranoid.mutex.v1";
/// Lease key prefix for crons.
pub const CRON_LEASE_KEY_PREFIX: &str = "paranoid.cron.v1";
/// Lease key prefix for Once coordination.
pub const ONCE_LEASE_KEY_PREFIX: &str = "paranoid.once.v1";
/// Digest lease key prefix for long Once coordination keys.
pub const ONCE_DIGEST_LEASE_KEY_PREFIX: &str = "paranoid.once.v1.digest";
/// Lease key prefix for coalescing caches.
pub const CACHE_LEASE_KEY_PREFIX: &str = "paranoid.cache.v1";
pub(crate) const SCOPED_CACHE_LEASE_KEY_PREFIX: &str = "paranoid.scoped-cache.v1";
/// Digest lease key prefix for long coalescing cache keys.
pub const CACHE_DIGEST_LEASE_KEY_PREFIX: &str = "paranoid.cache.v1.digest";
/// Lease key part for Queue cleanup coordination.
pub const QUEUE_CLEANUP_LEASE_KEY: &str = "paranoid.queue-cleanup.v1";
/// BLAKE3 derive-key context for keyed rate-limiter bucket keys.
pub const RATE_LIMITER_KEY_HASH_CONTEXT: &str = "paranoid/keyed-rate-limit/v1";
/// Hedged KDF purpose for verifying 32-byte lease capability tokens at rest in `paranoid_leases`.
pub const LEASE_TOKEN_HASH_CONTEXT: &str = "paranoid/lease-token/v2";
/// Hedged KDF purpose for verifying 32-byte gate permit capability tokens at rest in `paranoid_gate_permits`.
pub const GATE_PERMIT_TOKEN_HASH_CONTEXT: &str = "paranoid/gate-permit-token/v2";
/// Hedged KDF purpose for verifying 32-byte throttler probe capability tokens at rest in `paranoid_gate_activity`.
pub const GATE_PROBE_TOKEN_HASH_CONTEXT: &str = "paranoid/gate-probe-token/v2";
/// Hedged KDF purpose for verifying 32-byte queue claim capability tokens at rest in `paranoid_queue_jobs`.
pub const QUEUE_CLAIM_TOKEN_HASH_CONTEXT: &str = "paranoid/queue-claim-token/v2";

/// Throttler circuit-breaker state code for `CircuitState::Closed`.
pub const THROTTLER_CIRCUIT_CLOSED: i16 = 0;
/// Throttler circuit-breaker state code for `CircuitState::Open`.
pub const THROTTLER_CIRCUIT_OPEN: i16 = 1;
/// Throttler circuit-breaker state code for `CircuitState::HalfOpen`.
pub const THROTTLER_CIRCUIT_HALF_OPEN: i16 = 2;

/// Queue job status code for `JobStatus::Pending`.
pub const QUEUE_JOB_STATUS_CODE_PENDING: i16 = 0;
/// Queue job status code for `JobStatus::Running`.
pub const QUEUE_JOB_STATUS_CODE_RUNNING: i16 = 1;
/// Queue job status code for `JobStatus::Completed`.
pub const QUEUE_JOB_STATUS_CODE_COMPLETED: i16 = 2;
/// Queue job status code for `JobStatus::Failed`.
pub const QUEUE_JOB_STATUS_CODE_FAILED: i16 = 3;
/// Queue job status code for dead-letter rows stored in `paranoid_queue_jobs`.
pub const QUEUE_JOB_STATUS_CODE_DEAD_LETTER: i16 = 4;

/// Row kind emitted by `claim_due_sql` for a claimed running job row.
pub const QUEUE_CLAIM_ROW_KIND_CLAIMED: i16 = 0;
/// Row kind emitted by `claim_due_sql` for an unsupported `format_version` pause row.
pub const QUEUE_CLAIM_ROW_KIND_UNSUPPORTED_PAUSE: i16 = 1;
/// Row kind emitted by `claim_due_sql` for an unsupported `format_version` locked job row.
pub const QUEUE_CLAIM_ROW_KIND_UNSUPPORTED_JOB: i16 = 2;
/// Continue after this candidate when contention left a claim batch incomplete.
pub const QUEUE_CLAIM_ROW_KIND_CONTINUE: i16 = 3;

/// Queue job timeout kind code for `JobTimeout::NoTimeout`.
pub const QUEUE_TIMEOUT_KIND_NONE: i16 = 0;
/// Queue job timeout kind code for `JobTimeout::ExpiresAfter`.
pub const QUEUE_TIMEOUT_KIND_DURATION: i16 = 1;

/// Queue dead-letter reason code for `DeadLetterReason::MaxRetriesExceeded`.
pub const QUEUE_DEAD_LETTER_REASON_CODE_MAX_RETRIES_EXCEEDED: i16 = 1;
/// Queue dead-letter reason code for `DeadLetterReason::PermanentError`.
pub const QUEUE_DEAD_LETTER_REASON_CODE_PERMANENT_ERROR: i16 = 2;
/// Queue dead-letter reason code for `DeadLetterReason::OperatorAction`.
pub const QUEUE_DEAD_LETTER_REASON_CODE_OPERATOR_ACTION: i16 = 3;
/// Queue dead-letter reason code for `DeadLetterReason::ExecutionExpired`.
pub const QUEUE_DEAD_LETTER_REASON_CODE_EXECUTION_EXPIRED: i16 = 4;

/// Scope key stored in `paranoid_counters` (`COUNTER_DOMAIN_QUEUE_PAUSE`) for a global Queue pause.
pub const QUEUE_PAUSE_GLOBAL_SCOPE_KEY: &str = "";
/// Prefix prepended to per-task scope keys stored in `paranoid_counters` (`COUNTER_DOMAIN_QUEUE_PAUSE`).
pub const QUEUE_PAUSE_TASK_SCOPE_PREFIX: &str = "task:";

/// Separator placed between a Queue worker name and its generated sortable identifier.
pub const QUEUE_WORKER_OWNER_ID_SEPARATOR: &str = ".";
/// Default error message recorded when a stale running Queue job is recovered.
pub const QUEUE_STALE_EXECUTION_ERROR_MESSAGE: &str =
	"execution expired (stale threshold exceeded)";
/// Persisted error message recorded when a claimed job already exceeds its max retries.
pub const QUEUE_MAX_RETRIES_EXCEEDED_ERROR_MESSAGE: &str = "max retries exceeded";
/// Persisted error message recorded when worker heartbeats fail for the stale threshold.
pub const QUEUE_HEARTBEAT_STALE_ERROR_MESSAGE: &str =
	"queue job heartbeats failed for the stale threshold";
/// Persisted error message recorded when a job handler exceeds its execution timeout.
pub const QUEUE_JOB_TIMED_OUT_ERROR_MESSAGE: &str = "queue job timed out";
/// Persisted error message recorded when a worker loses ownership of a running job.
pub const QUEUE_JOB_OWNERSHIP_LOST_ERROR_MESSAGE: &str = "queue job ownership lost";
/// Persisted error message recorded when a job task handler panics.
pub const QUEUE_TASK_HANDLER_PANICKED_ERROR_MESSAGE: &str = "queue task handler panicked";
/// Display prefix for worker diagnostics containing a byte that PostgreSQL text cannot store.
pub const QUEUE_NUL_DIAGNOSTIC_PREFIX: &str = "Job failure containing NUL (JSON string): ";
/// Persisted text form of `JobStatus::Pending`.
pub const QUEUE_JOB_STATUS_PENDING: &str = "pending";
/// Persisted text form of `JobStatus::Running`.
pub const QUEUE_JOB_STATUS_RUNNING: &str = "running";
/// Persisted text form of `JobStatus::Completed`.
pub const QUEUE_JOB_STATUS_COMPLETED: &str = "completed";
/// Persisted text form of `JobStatus::Failed`.
pub const QUEUE_JOB_STATUS_FAILED: &str = "failed";
/// Persisted text form of `DeadLetterReason::MaxRetriesExceeded`.
pub const QUEUE_DEAD_LETTER_REASON_MAX_RETRIES_EXCEEDED: &str = "max_retries_exceeded";
/// Persisted text form of `DeadLetterReason::PermanentError`.
pub const QUEUE_DEAD_LETTER_REASON_PERMANENT_ERROR: &str = "permanent_error";
/// Persisted text form of `DeadLetterReason::OperatorAction`.
pub const QUEUE_DEAD_LETTER_REASON_OPERATOR_ACTION: &str = "operator_action";
/// Persisted text form of `DeadLetterReason::ExecutionExpired`.
pub const QUEUE_DEAD_LETTER_REASON_EXECUTION_EXPIRED: &str = "execution_expired";

// ---------------------------------------------------------------------------
// Isolated `0.0.1-pre.14` (v1) legacy storage constants for `src/upgrade/from_v1/`
// ---------------------------------------------------------------------------

/// Legacy `0.0.1-pre.14` control table name.
pub const V1_TABLE_PARANOID_CONTROL: &str = "paranoid_control";
/// Legacy `0.0.1-pre.14` core table name.
pub const V1_TABLE_PARANOID_CORE: &str = "paranoid_core";
/// Legacy `0.0.1-pre.14` queue table name.
pub const V1_TABLE_PARANOID_QUEUE: &str = "paranoid_queue";
/// Legacy `0.0.1-pre.14` fleet table name.
pub const V1_TABLE_PARANOID_FLEET: &str = "paranoid_fleet";
/// Legacy `0.0.1-pre.14` application table name.
pub const V1_TABLE_PARANOID_APP: &str = "paranoid_app";

/// Legacy `0.0.1-pre.14` installation control namespace.
pub const V1_NAMESPACE_INSTALLATION: &[u8] = b"installation";
/// Legacy `0.0.1-pre.14` installation control key.
pub const V1_CONTROL_RECORD_KEY: &[u8] = b"control";
/// Legacy `0.0.1-pre.14` runtime participant namespace.
pub const V1_NAMESPACE_PARTICIPANTS: &[u8] = b"participants";
/// Legacy `0.0.1-pre.14` counters namespace.
pub const V1_NAMESPACE_COUNTERS: &[u8] = b"counters";
/// Legacy `0.0.1-pre.14` component schema ledger namespace.
pub const V1_NAMESPACE_COMPONENT_SCHEMAS: &[u8] = b"component_schemas";
/// Legacy `0.0.1-pre.14` leases namespace.
pub const V1_NAMESPACE_LEASES: &[u8] = b"leases";
/// Legacy `0.0.1-pre.14` core raw KV namespace.
pub const V1_NAMESPACE_RAW_KV: &[u8] = b"raw";
/// Legacy `0.0.1-pre.14` queue jobs namespace.
pub const V1_NAMESPACE_QUEUE_JOBS: &[u8] = b"jobs";
/// Legacy `0.0.1-pre.14` queue active dedupe namespace.
pub const V1_NAMESPACE_QUEUE_ACTIVE_DEDUPE: &[u8] = b"active_dedupe";
/// Legacy `0.0.1-pre.14` queue dead letters namespace.
pub const V1_NAMESPACE_QUEUE_DEAD_LETTERS: &[u8] = b"dead_letters";
/// Legacy `0.0.1-pre.14` queue dead-letter originals namespace.
pub const V1_NAMESPACE_QUEUE_DEAD_LETTER_ORIGINALS: &[u8] = b"dead_letter_originals";
/// Legacy `0.0.1-pre.14` queue pauses namespace.
pub const V1_NAMESPACE_QUEUE_PAUSES: &[u8] = b"pauses";
/// Legacy `0.0.1-pre.14` fleet cache epoch namespace.
pub const V1_NAMESPACE_FLEET_CACHE_EPOCH: &[u8] = b"cache_epoch";
/// Legacy `0.0.1-pre.14` component schema ledger key derivation domain.
pub const V1_COMPONENT_SCHEMA_LEDGER_KEY_DOMAIN: &[u8] = b"paranoid.component-schema-ledger.v1";
/// Legacy `0.0.1-pre.14` Queue job payload key prefix byte.
pub const V1_QUEUE_JOB_PAYLOAD_KEY_PREFIX: &[u8] = &[1];
/// Legacy `0.0.1-pre.14` Queue pause key format byte.
pub const V1_QUEUE_PAUSE_KEY_VERSION: u8 = 1;
/// Legacy `0.0.1-pre.14` Queue pause global tag byte.
pub const V1_QUEUE_PAUSE_KEY_GLOBAL_TAG: u8 = 0;
/// Legacy `0.0.1-pre.14` Queue pause task tag byte.
pub const V1_QUEUE_PAUSE_KEY_TASK_TAG: u8 = 1;
/// Legacy `0.0.1-pre.14` Queue `index_fields` lowercase-hex key for `status`.
pub const V1_QUEUE_FIELD_STATUS_HEX: &str = "737461747573";
/// Legacy `0.0.1-pre.14` Queue `index_fields` lowercase-hex key for `task_name`.
pub const V1_QUEUE_FIELD_TASK_NAME_HEX: &str = "7461736b5f6e616d65";
/// Legacy `0.0.1-pre.14` Queue `index_fields` lowercase-hex key for `run_at_or_after`.
pub const V1_QUEUE_FIELD_RUN_AT_OR_AFTER_HEX: &str = "72756e5f61745f6f725f6166746572";
/// Legacy `0.0.1-pre.14` Queue `index_fields` lowercase-hex key for `worker_owner_id`.
pub const V1_QUEUE_FIELD_WORKER_OWNER_ID_HEX: &str = "776f726b65725f6f776e65725f6964";
/// Legacy `0.0.1-pre.14` Queue `index_fields` lowercase-hex key for `execution_started`.
pub const V1_QUEUE_FIELD_EXECUTION_STARTED_HEX: &str = "657865637574696f6e5f73746172746564";
/// Legacy `0.0.1-pre.14` Queue `index_fields` lowercase-hex key for `execution_heartbeat_at`.
pub const V1_QUEUE_FIELD_EXECUTION_HEARTBEAT_AT_HEX: &str =
	"657865637574696f6e5f6865617274626561745f6174";
/// Legacy `0.0.1-pre.14` Queue `index_fields` lowercase-hex key for `finished_at`.
pub const V1_QUEUE_FIELD_FINISHED_AT_HEX: &str = "66696e69736865645f6174";
/// Legacy `0.0.1-pre.14` Queue `index_fields` lowercase-hex key for `active_dedupe_key`.
pub const V1_QUEUE_FIELD_ACTIVE_DEDUPE_KEY_HEX: &str = "6163746976655f6465647570655f6b6579";
/// Legacy `0.0.1-pre.14` Queue `index_fields` lowercase-hex key for `original_job_id`.
pub const V1_QUEUE_FIELD_ORIGINAL_JOB_ID_HEX: &str = "6f726967696e616c5f6a6f625f6964";
/// Legacy `0.0.1-pre.14` Queue `index_fields` lowercase-hex key for `dead_lettered_at`.
pub const V1_QUEUE_FIELD_DEAD_LETTERED_AT_HEX: &str = "646561645f6c657474657265645f6174";
/// Legacy `0.0.1-pre.14` fence version written into `paranoid_control` at V2 cutover.
pub const V1_CONTROL_FENCE_VERSION: u32 = 999_999;
/// Legacy `0.0.1-pre.14` JSON schema identifier for installation control records.
pub const V1_SCHEMA_INSTALLATION_CONTROL: &str = "paranoid.installation-control";
/// Legacy `0.0.1-pre.14` JSON schema identifier for backend registrations.
pub const V1_SCHEMA_BACKEND_REGISTRATION: &str = "paranoid.pg-backend-registration";
/// Legacy `0.0.1-pre.14` JSON schema identifier for runtime participants.
pub const V1_SCHEMA_PARTICIPANT: &str = "paranoid.runtime-participant";
/// Legacy `0.0.1-pre.14` JSON schema identifier for component schema ledger rows.
pub const V1_SCHEMA_COMPONENT_LEDGER: &str = "paranoid.component-schema-ledger";
/// Legacy `0.0.1-pre.14` JSON schema identifier for counters.
pub const V1_SCHEMA_COUNTER: &str = "paranoid.counter";
/// Legacy `0.0.1-pre.14` JSON schema identifier for leases.
pub const V1_SCHEMA_LEASE: &str = "paranoid.lease";
/// Legacy `0.0.1-pre.14` JSON schema identifier for cache epochs.
pub const V1_SCHEMA_CACHE_EPOCH: &str = "paranoid.cache-epoch";
/// Legacy `0.0.1-pre.14` JSON schema identifier for cache entries.
pub const V1_SCHEMA_CACHE_ENTRY: &str = "paranoid.cache-entry";
/// Legacy `0.0.1-pre.14` JSON schema identifier for throttlers.
pub const V1_SCHEMA_THROTTLER: &str = "paranoid.throttler";
/// Legacy `0.0.1-pre.14` JSON schema identifier for queue jobs.
pub const V1_SCHEMA_QUEUE_JOB: &str = "paranoid.queue.job";
/// Legacy `0.0.1-pre.14` JSON schema identifier for queue recovery settings.
pub const V1_SCHEMA_QUEUE_RECOVERY_SETTINGS: &str = "paranoid.queue.recovery-settings";
/// Legacy `0.0.1-pre.14` JSON schema identifier for queue active dedupe rows.
pub const V1_SCHEMA_QUEUE_ACTIVE_DEDUPE: &str = "paranoid.queue.active-dedupe";
/// Legacy `0.0.1-pre.14` JSON schema identifier for queue dead letters.
pub const V1_SCHEMA_QUEUE_DEAD_LETTER: &str = "paranoid.queue.dead-letter";
/// Legacy `0.0.1-pre.14` JSON schema identifier for queue dead-letter originals.
pub const V1_SCHEMA_QUEUE_DEAD_LETTER_ORIGINAL: &str = "paranoid.queue.dead-letter-original";
/// Legacy `0.0.1-pre.14` JSON schema identifier for queue pauses.
pub const V1_SCHEMA_QUEUE_PAUSE: &str = "paranoid.queue.pause";
/// Legacy `0.0.1-pre.14` component identifier for throttlers.
pub const V1_COMPONENT_THROTTLER: &str = "paranoid.throttler";
/// Legacy `0.0.1-pre.14` component identifier for cache entries.
pub const V1_COMPONENT_CACHE_ENTRY: &str = "paranoid.cache-entry";
/// Legacy `0.0.1-pre.14` component identifier for queue jobs.
pub const V1_COMPONENT_QUEUE_JOB: &str = "paranoid.queue.job";
/// Legacy `0.0.1-pre.14` Fleet throttler outcome derivation domain.
pub const V1_FLEET_THROTTLER_OUTCOME_DOMAIN: &[u8] = b"paranoid.fleet.throttler.outcome.v1";
/// Legacy `0.0.1-pre.14` JSONB index field key for lease claim expiry.
pub const V1_LEASE_CLAIM_EXPIRY_FIELD: &str = "claim_expires_at";
/// Imported installations prefix named leases with their original fleet root.
pub const V10_MUTEX_KEY_PART: &str = "mutex";
/// Part of an imported Once lease that pre.14 rekeys at import finalization.
pub const V10_ONCE_KEY_PART: &str = "once";
/// Kind of a cron lease in an imported fleet.
pub const V10_CRON_KEY_PART: &str = "cron";

/// Legacy `0.0.1-pre.14` lease key prefixes translated during `from_v1` migration.
pub const V1_MUTEX_LEASE_KEY_PREFIX: &str = "paranoid.native-mutex.v1";
/// Legacy `0.0.1-pre.14` cron lease key prefix.
pub const V1_CRON_LEASE_KEY_PREFIX: &str = "paranoid.native-cron.v1";
/// Legacy `0.0.1-pre.14` cache lease key prefix.
pub const V1_CACHE_LEASE_KEY_PREFIX: &str = "paranoid.native-cache.v1";
/// Legacy `0.0.1-pre.14` Queue cleanup lease key.
pub const V1_QUEUE_CLEANUP_LEASE_KEY: &str = "paranoid.native-queue-cleanup.v1";
/// Legacy `0.0.1-pre.14` Fleet resource key derivation domain.
pub const V1_FLEET_RESOURCE_DOMAIN: &[u8] = b"paranoid.fleet.resource.v1";
/// Legacy `0.0.1-pre.14` Fleet scalar resource key derivation domain.
pub const V1_FLEET_SCALAR_RESOURCE_DOMAIN: &[u8] = b"paranoid.fleet.scalar-resource.v1";
/// Legacy `0.0.1-pre.14` Fleet payload identity derivation domain.
pub const V1_FLEET_PAYLOAD_IDENTITY_DOMAIN: &[u8] = b"paranoid.fleet.payload.v1";
/// Legacy `0.0.1-pre.14` Fleet throttler family tag.
pub const V1_FLEET_THROTTLER_FAMILY: &[u8] = b"throttler";
/// Maximum number of slots that the V1 throttler can represent.
pub const V1_THROTTLER_MAX_SLOT_COUNT: u16 = 100;
/// Legacy `0.0.1-pre.14` Fleet cache entry family tag.
pub const V1_FLEET_PAYLOAD_CACHE_ENTRY_FAMILY: &[u8] = b"cache-entry";
/// Legacy `0.0.1-pre.14` Fleet cache epoch family tag.
pub const V1_FLEET_SCALAR_CACHE_EPOCH_FAMILY: &[u8] = b"cache-epoch";
/// Internal component name recorded in retired `0.0.0-pre.10` `schema_ledger` tables for the
/// protocol table.
pub const V10_SCHEMA_COMPONENT_PROTOCOL: &str = "paranoid_protocol";
/// Internal component name recorded in retired `0.0.0-pre.10` `schema_ledger` tables for the
/// schema ledger table itself.
pub const V10_SCHEMA_COMPONENT_SCHEMA_LEDGER: &str = "schema_ledger";
/// Internal component name recorded in retired `0.0.0-pre.10` `schema_ledger` tables for the
/// v10 import association binding.
pub const V10_SCHEMA_COMPONENT_IMPORT_BINDING: &str = "paranoid.native_v10_import_binding";
/// Internal component name recorded in retired `0.0.0-pre.10` `schema_ledger` tables for raw KV.
pub const V10_SCHEMA_COMPONENT_KV: &str = "kv";
/// Internal component name recorded in retired `0.0.0-pre.10` `schema_ledger` tables for fleet.
pub const V10_SCHEMA_COMPONENT_FLEET: &str = "fleet";
/// Internal component name recorded in retired `0.0.0-pre.10` `schema_ledger` tables for queue.
pub const V10_SCHEMA_COMPONENT_QUEUE: &str = "queue";

// Published instance key labels. A component name alone does not identify an internal row.
/// Instance key label for the pre.10 table.
pub const V10_TABLE_KEY: &str = "table";
/// Instance key label for the pre.10 protocol table.
pub const V10_PROTOCOL_TABLE_KEY: &str = "protocol_table";
/// Instance key label for the pre.10 root.
pub const V10_FLEET_ROOT_KEY: &str = "root";
/// Instance key label for the pre.10 state table.
pub const V10_STATE_TABLE_KEY: &str = "state_table";
/// Instance key label for the pre.10 coordination table.
pub const V10_COORDINATION_TABLE_KEY: &str = "coordination_table";
/// Instance key label for the pre.10 fencing counter table.
pub const V10_FENCING_COUNTER_TABLE_KEY: &str = "fencing_counter_table";
/// Instance key label for the pre.10 jobs table.
pub const V10_JOBS_TABLE_KEY: &str = "jobs_table";
/// Instance key label for the pre.10 dead letter table.
pub const V10_DEAD_LETTER_TABLE_KEY: &str = "dead_letter_table";
/// Instance key label for the pre.10 pause table.
pub const V10_PAUSE_TABLE_KEY: &str = "pause_table";

/// Paranoid pre.10 stored the protocol version in this table.
pub const V10_BOOTSTRAP_PROTOCOL_TABLE: &str = "protocol";
/// Paranoid pre.10 stored the shared schema ledger in this table.
pub const V10_BOOTSTRAP_SCHEMA_LEDGER_TABLE: &str = V10_SCHEMA_COMPONENT_SCHEMA_LEDGER;
/// Paranoid pre.10 stored raw key-value records in this table.
pub const V10_BOOTSTRAP_KV_TABLE: &str = "kv_store";
/// Paranoid pre.10 stored fleet state in this table.
pub const V10_BOOTSTRAP_FLEET_STATE_TABLE: &str = "fleet_state";
/// Paranoid pre.10 stored fleet coordination in this table.
pub const V10_BOOTSTRAP_FLEET_COORDINATION_TABLE: &str = "fleet_coordination";
/// Paranoid pre.10 stored fencing counters in this table.
pub const V10_BOOTSTRAP_FLEET_FENCING_COUNTER_TABLE: &str = "fleet_fencing_counters";
/// Paranoid pre.10 stored queue jobs in this table.
pub const V10_BOOTSTRAP_QUEUE_JOBS_TABLE: &str = "queue_jobs";
/// Paranoid pre.10 stored dead letters in this table.
pub const V10_BOOTSTRAP_QUEUE_DEAD_LETTER_TABLE: &str = "queue_dead_letters";
/// Paranoid pre.10 stored queue pauses in this table.
pub const V10_BOOTSTRAP_QUEUE_PAUSE_TABLE: &str = "queue_pauses";

// ---------------------------------------------------------------------------
// Database core and executor operation labels
// ---------------------------------------------------------------------------

/// Operation label emitted when opening a pool connection.
pub const DB_CONNECT_LABEL: &str = "db.connect";
/// Operation label emitted when starting a transaction.
pub const DB_BEGIN_TRANSACTION_LABEL: &str = "db.begin_transaction";
/// Operation label emitted when committing a transaction.
pub const DB_TX_COMMIT_LABEL: &str = "db.tx.commit";
/// Operation label emitted for a pre-commit transaction state probe.
pub const DB_TX_COMMIT_PROBE_LABEL: &str = "db.tx.commit_probe";
/// Operation label emitted when rolling back a transaction.
pub const DB_TX_ROLLBACK_LABEL: &str = "db.tx.rollback";
/// Operation label emitted when discarding an interrupted statement on a transaction connection.
pub const DB_TX_DISCARD_INTERRUPTED_STATEMENT_LABEL: &str = "db.tx.discard_interrupted_statement";
/// Operation label emitted when aborting a transaction after a fault hook rejects an operation.
pub const DB_TX_FAULT_ABORT_LABEL: &str = "db.tx.fault_abort";
/// Operation label emitted when setting transaction-local `statement_timeout` for a bounded transaction.
pub const DB_TX_SET_LOCAL_STATEMENT_TIMEOUT_LABEL: &str = "db.tx.set_local_statement_timeout";
/// Operation label emitted by portable queries.
pub const DB_PORTABLE_QUERY_LABEL: &str = "db.portable_query";

/// Operation label emitted by `Executor::execute` on Paranoid pools and transactions.
pub const DB_EXECUTOR_EXECUTE_LABEL: &str = "db.executor.execute";
/// Operation label emitted by `Executor::fetch` on Paranoid pools and transactions.
pub const DB_EXECUTOR_FETCH_LABEL: &str = "db.executor.fetch";
/// Operation label emitted by `Executor::fetch_all` on Paranoid pools and transactions.
pub const DB_EXECUTOR_FETCH_ALL_LABEL: &str = "db.executor.fetch_all";
/// Operation label emitted by `Executor::fetch_one` on Paranoid pools and transactions.
pub const DB_EXECUTOR_FETCH_ONE_LABEL: &str = "db.executor.fetch_one";
/// Operation label emitted by `Executor::fetch_optional` on Paranoid pools and transactions.
pub const DB_EXECUTOR_FETCH_OPTIONAL_LABEL: &str = "db.executor.fetch_optional";

// ---------------------------------------------------------------------------
// Installation, liveness, and upgrade operation labels
// ---------------------------------------------------------------------------

/// Operation label emitted when acquiring the transaction-scoped installation advisory lock.
pub const DB_INSTALLATION_ACQUIRE_TRANSACTION_LOCK_LABEL: &str =
	"db.installation.acquire_transaction_lock";
/// Operation label emitted when creating the installation schema.
pub const DB_INSTALLATION_CREATE_SCHEMA_LABEL: &str = "db.installation.create_schema";
pub(crate) const UPGRADE_SET_LOCAL_LOCK_TIMEOUT: &str = "SET LOCAL lock_timeout = '250ms'";
pub(crate) const INSTANCE_PROTOCOL_COLUMN: &str = "protocol_version";
pub(crate) const INSTANCE_EPOCH_COLUMN: &str = "target_storage_epoch";

/// Transaction label emitted when creating a fresh installation.
pub const DB_INSTALLATION_CREATE_FRESH_LABEL: &str = "db.installation.create_fresh";
/// Operation label for the installation check in each storage transaction.
pub const DB_INSTALLATION_ADMIT_LABEL: &str = "db.installation.admit";
/// Transaction label emitted when opening an existing installation.
pub const DB_INSTALLATION_OPEN_LABEL: &str = "db.installation.open";
/// Transaction label emitted when inspecting an installation.
pub const DB_INSTALLATION_INSPECT_LABEL: &str = "db.installation.inspect";
/// Operation label emitted when creating a V2 table or index.
pub const DB_INSTALLATION_CREATE_TABLE_LABEL: &str = "db.installation.create_table";
/// Operation label emitted when validating a V2 table.
pub const DB_INSTALLATION_VALIDATE_TABLE_LABEL: &str = "db.installation.validate_table";

/// Maximum stale registrations per heartbeat or writer admission check.
pub const REGISTRATION_CLEANUP_BATCH: i32 = 32;
/// Operation label emitted when registering a runtime instance in `paranoid_instances`.
pub const DB_INSTANCES_REGISTER_LABEL: &str = "db.instances.register";
/// Operation label emitted when refreshing a runtime instance heartbeat in `paranoid_instances`.
pub const DB_INSTANCES_HEARTBEAT_LABEL: &str = "db.instances.heartbeat";
/// Operation label emitted when unregistering a runtime instance from `paranoid_instances`.
pub const DB_INSTANCES_UNREGISTER_LABEL: &str = "db.instances.unregister";
/// Operation label emitted when checking for live instances below a target protocol version.
pub const DB_INSTANCES_CHECK_BELOW_LABEL: &str = "db.instances.check_below";
/// Operation label emitted when checking for live instances below a target storage epoch.
pub const DB_INSTANCES_CHECK_EPOCH_LABEL: &str = "db.instances.check_epoch";

/// Transaction label emitted when inspecting upgrade status.
pub const DB_UPGRADE_INSPECT_LABEL: &str = "db.upgrade.inspect";
/// Transaction label emitted during an online upgrade cutover.
pub const DB_UPGRADE_CUTOVER_LABEL: &str = "db.upgrade.cutover";
/// Savepoint operations for changes within a caller-owned transaction.
pub const DB_OPERATION_SAVEPOINT_LABEL: &str = "db.operation.savepoint";
/// Transaction label emitted during a bounded upgrade backfill batch.
pub const DB_UPGRADE_BACKFILL_BATCH_LABEL: &str = "db.upgrade.backfill_batch";
/// Transaction label emitted when finalizing an online upgrade.
pub const DB_UPGRADE_FINALIZE_LABEL: &str = "db.upgrade.finalize";
/// Transaction label emitted when exporting legacy component schema ledger entries.
pub const DB_UPGRADE_EXPORT_LEGACY_COMPONENT_SCHEMAS_LABEL: &str =
	"db.upgrade.export_legacy_component_schemas";
// ---------------------------------------------------------------------------
// KV and Document operation labels
// ---------------------------------------------------------------------------

/// A bounded installation-wide cleanup step.
pub const CLEANUP_LABEL: &str = "runtime.cleanup";
/// Conditional replacement or deletion of a record.
pub const KV_APPLY_IF_CURRENT_LABEL: &str = "kv.apply_if_current";
/// Operation label emitted when reading raw KV bytes.
pub const KV_RAW_GET_BYTES_LABEL: &str = "kv.raw.get_bytes";
/// Operation label emitted when checking raw KV existence.
pub const KV_RAW_EXISTS_LABEL: &str = "kv.raw.exists";
/// Operation label emitted when reading a raw KV header.
pub const KV_RAW_GET_HEADER_LABEL: &str = "kv.raw.get_header";
/// Operation label emitted when reading raw KV lifetime.
pub const KV_RAW_LIFETIME_LABEL: &str = "kv.raw.lifetime";
/// Operation label emitted when writing raw KV bytes.
pub const KV_RAW_SET_BYTES_LABEL: &str = "kv.raw.set_bytes";
/// Operation label emitted when inserting raw KV bytes only if absent or expired.
pub const KV_RAW_SET_BYTES_IF_ABSENT_LABEL: &str = "kv.raw.set_bytes_if_absent";
/// Operation label emitted when deleting a raw KV entry.
pub const KV_RAW_DELETE_LABEL: &str = "kv.raw.delete";
/// Operation label emitted when deleting a live raw KV entry.
pub const KV_RAW_DELETE_LIVE_LABEL: &str = "kv.raw.delete_live";
/// Operation label emitted when mutating a raw KV entry atomically.
pub const KV_RAW_MUTATE_LABEL: &str = "kv.raw.mutate";
/// Operation label emitted when touching a raw KV entry.
pub const KV_RAW_TOUCH_LABEL: &str = "kv.raw.touch";
/// Operation label emitted when setting a raw KV entry's TTL.
pub const KV_RAW_SET_TTL_LABEL: &str = "kv.raw.set_ttl";
/// Operation label emitted when expiring a raw KV entry.
pub const KV_RAW_EXPIRE_LABEL: &str = "kv.raw.expire";
/// Operation label emitted when reading many raw KV entries.
pub const KV_RAW_GET_MANY_LABEL: &str = "kv.raw.get_many";
/// Operation label emitted when writing many raw KV entries.
pub const KV_RAW_SET_MANY_LABEL: &str = "kv.raw.set_many";
/// Operation label emitted when deleting many raw KV entries.
pub const KV_RAW_DELETE_MANY_LABEL: &str = "kv.raw.delete_many";
/// Operation label emitted when counting live raw KV entries.
pub const KV_RAW_COUNT_LIVE_LABEL: &str = "kv.raw.count_live";
/// Operation label emitted when reading a page of raw KV entries.
pub const KV_RAW_READ_PAGE_LABEL: &str = "kv.raw.read_page";
/// Operation label emitted when acquiring a bounded raw KV slot.
pub const KV_RAW_ACQUIRE_SLOT_LABEL: &str = "kv.raw.acquire_slot";
/// Operation label emitted when cleaning up expired raw KV rows.
pub const KV_RAW_CLEANUP_EXPIRED_LABEL: &str = "kv.raw.cleanup_expired";

/// Operation label emitted when reading a document.
pub const KV_DOCUMENT_GET_LABEL: &str = "kv.document.get";
/// Operation label emitted when writing a document.
pub const KV_DOCUMENT_SET_LABEL: &str = "kv.document.set";
/// Operation label emitted when inserting a document only if absent or expired.
pub const KV_DOCUMENT_SET_IF_ABSENT_LABEL: &str = "kv.document.set_if_absent";
/// Operation label emitted when deleting a document.
pub const KV_DOCUMENT_DELETE_LABEL: &str = "kv.document.delete";
/// Operation label emitted when mutating a document atomically.
pub const KV_DOCUMENT_MUTATE_LABEL: &str = "kv.document.mutate";
/// Operation label emitted when updating a document's expiration metadata.
pub const KV_DOCUMENT_UPDATE_METADATA_LABEL: &str = "kv.document.update_metadata";
/// Operation label emitted when reading many documents.
pub const KV_DOCUMENT_GET_MANY_LABEL: &str = "kv.document.get_many";
/// Operation label emitted when writing many documents.
pub const KV_DOCUMENT_SET_MANY_LABEL: &str = "kv.document.set_many";
/// Operation label emitted when acquiring a bounded document slot.
pub const KV_DOCUMENT_ACQUIRE_SLOT_LABEL: &str = "kv.document.acquire_slot";
/// Operation label emitted when cleaning up expired document rows.
pub const KV_DOCUMENT_CLEANUP_EXPIRED_LABEL: &str = "kv.document.cleanup_expired";

// ---------------------------------------------------------------------------
// Fleet operation labels
// ---------------------------------------------------------------------------

/// Operation label emitted when fetching a counter value.
pub const COUNTER_FETCH_VALUE_LABEL: &str = "fleet.counter.fetch_value";
/// Operation label emitted when setting a counter value.
pub const COUNTER_SET_VALUE_LABEL: &str = "fleet.counter.set_value";
/// Operation label emitted when incrementing a counter.
pub const COUNTER_INCREMENT_LABEL: &str = "fleet.counter.increment";
/// Operation label emitted when decrementing a counter.
pub const COUNTER_DECREMENT_LABEL: &str = "fleet.counter.decrement";
/// Operation label emitted when incrementing a capped counter.
pub const COUNTER_INCREMENT_CAPPED_LABEL: &str = "fleet.counter.increment_capped";

/// Operation label emitted when acquiring a lease.
pub const LEASE_ACQUIRE_LABEL: &str = "fleet.lease.acquire";
/// Operation label emitted when renewing a lease.
pub const LEASE_RENEW_LABEL: &str = "fleet.lease.renew";
/// Operation label emitted when releasing a lease.
pub const LEASE_RELEASE_LABEL: &str = "fleet.lease.release";
/// Operation label emitted when fetching a lease holder.
pub const LEASE_FETCH_HOLDER_LABEL: &str = "fleet.lease.fetch_holder";

/// Operation label emitted when fetching a Once completion record.
pub const ONCE_FETCH_COMPLETION_LABEL: &str = "fleet.once.fetch_completion";
/// Operation label emitted when recording a Once completion and releasing its lease.
pub const ONCE_COMPLETE_LABEL: &str = "fleet.once.complete";

/// Operation label emitted when acquiring a semaphore slot.
pub const SEMAPHORE_ACQUIRE_LABEL: &str = "fleet.semaphore.acquire";
/// Operation label emitted when releasing a semaphore slot.
pub const SEMAPHORE_RELEASE_LABEL: &str = "fleet.semaphore.release";
/// Operation label emitted when fetching semaphore status.
pub const SEMAPHORE_FETCH_STATUS_LABEL: &str = "fleet.semaphore.fetch_status";

/// Operation label emitted when acquiring a throttler permit.
pub const THROTTLER_ACQUIRE_LABEL: &str = "fleet.throttler.acquire";
/// Operation label emitted when renewing a throttler probe or slot.
pub const THROTTLER_RENEW_LABEL: &str = "fleet.throttler.renew";
/// Operation label emitted when releasing a throttler permit.
pub const THROTTLER_RELEASE_LABEL: &str = "fleet.throttler.release";
/// Operation label emitted when recording a throttler outcome and releasing its permit.
pub const THROTTLER_RECORD_OUTCOME_LABEL: &str = "fleet.throttler.record_outcome";
/// Operation label emitted when fetching throttler status.
pub const THROTTLER_FETCH_STATUS_LABEL: &str = "fleet.throttler.fetch_status";

/// Operation label emitted when opening or checking a rate-limiter group configuration.
pub const GATE_OPEN_POLICY_LABEL: &str = "fleet.gate.open_policy";
/// Operation label emitted when charging a rate-limiter bucket.
pub const RATE_LIMITER_CHARGE_LABEL: &str = "fleet.rate_limiter.charge";
/// Operation label emitted when cleaning up expired rate-limiter buckets.
pub const RATE_LIMITER_CLEANUP_EXPIRED_LABEL: &str = "fleet.rate_limiter.cleanup_expired";

/// Operation label emitted when fetching a coalescing cache entry with its epoch.
pub const CACHE_FETCH_LABEL: &str = "fleet.cache.fetch";
/// Operation label emitted when publishing a coalescing cache entry and releasing its lease.
pub const CACHE_PUBLISH_LABEL: &str = "fleet.cache.publish";
/// Evicts a stored value without affecting pending publication.
pub const CACHE_EVICT_LABEL: &str = "fleet.cache.evict";
/// Invalidates one cache entry and any pending publication.
pub const CACHE_INVALIDATE_LABEL: &str = "fleet.cache.invalidate";
/// Operation label emitted when advancing a coalescing cache invalidation epoch.
pub const CACHE_INVALIDATE_ALL_LABEL: &str = "fleet.cache.invalidate_all";

/// Operation label emitted when publishing a topic event.
pub const TOPIC_PUBLISH_LABEL: &str = "fleet.topic.publish";
/// Operation label emitted when reading topic events.
pub const TOPIC_READ_EVENTS_LABEL: &str = "fleet.topic.read_events";
/// Operation label emitted when fetching or advancing a topic subscription cursor.
pub const TOPIC_CURSOR_LABEL: &str = "fleet.topic.cursor";
/// Operation label emitted when cleaning up expired topic events.
pub const TOPIC_CLEANUP_EXPIRED_LABEL: &str = "fleet.topic.cleanup_expired";

// ---------------------------------------------------------------------------
// Queue operation labels
// ---------------------------------------------------------------------------

/// Operation label emitted when enqueueing a queue job.
pub const QUEUE_ENQUEUE_LABEL: &str = "queue.enqueue";
/// Operation label emitted when claiming due queue jobs.
pub const QUEUE_CLAIM_DUE_LABEL: &str = "queue.claim_due";
/// Operation label emitted when starting execution of a claimed queue job.
pub const QUEUE_START_EXECUTION_LABEL: &str = "queue.start_execution";
/// Operation label emitted when sending a heartbeat for a running queue job.
pub const QUEUE_HEARTBEAT_LABEL: &str = "queue.heartbeat";
/// Operation label emitted when completing a running queue job.
pub const QUEUE_COMPLETE_LABEL: &str = "queue.complete";
/// Operation label emitted when returning a claimed queue job to pending.
pub const QUEUE_RETURN_PENDING_LABEL: &str = "queue.return_pending";
/// Operation label emitted when scheduling a retry for a running queue job.
pub const QUEUE_SCHEDULE_RETRY_LABEL: &str = "queue.schedule_retry";
/// Operation label emitted when terminally failing or dead-lettering a running queue job.
pub const QUEUE_FAIL_LABEL: &str = "queue.fail";
/// Operation label emitted when canceling a pending queue job.
pub const QUEUE_CANCEL_PENDING_LABEL: &str = "queue.cancel_pending";
/// Operation label emitted when retrying a failed queue job.
pub const QUEUE_RETRY_FAILED_LABEL: &str = "queue.retry_failed";
/// Operation label emitted when reclaiming stale running queue jobs.
pub const QUEUE_RECLAIM_STALE_LABEL: &str = "queue.reclaim_stale";
/// Operation label emitted when cleaning up finished jobs or expired dead letters.
pub const QUEUE_CLEANUP_LABEL: &str = "queue.cleanup";
/// Operation label emitted when pausing or resuming the queue or a task.
pub const QUEUE_PAUSE_LABEL: &str = "queue.pause";
/// Operation label emitted when requeueing a dead letter.
pub const QUEUE_REQUEUE_DEAD_LETTER_LABEL: &str = "queue.requeue_dead_letter";
/// Operation label emitted when deleting a dead letter.
pub const QUEUE_DELETE_DEAD_LETTER_LABEL: &str = "queue.delete_dead_letter";
/// Operation label emitted when fetching or listing queue jobs.
pub const QUEUE_READ_JOBS_LABEL: &str = "queue.read_jobs";
/// Operation label emitted when listing queue dead letters.
pub const QUEUE_LIST_DEAD_LETTERS_LABEL: &str = "queue.list_dead_letters";

// PostgreSQL v3 startup, status, and command tags.
pub(crate) const PG_STARTUP_USER: &str = "user";
pub(crate) const PG_STARTUP_DATABASE: &str = "database";
pub(crate) const PG_STARTUP_APPLICATION: &str = "application_name";
pub(crate) const PG_CLIENT_ENCODING: &str = "client_encoding";
pub(crate) const PG_SERVER_ENCODING: &str = "server_encoding";
pub(crate) const PG_UTF8: &str = "UTF8";
pub(crate) const PG_TAG_COMMIT: &str = "COMMIT";
pub(crate) const PG_TAG_ROLLBACK: &str = "ROLLBACK";
pub(crate) const PG_TAG_BEGIN: &str = "BEGIN";
pub(crate) const PG_TAG_SET: &str = "SET";
pub(crate) const PG_SSL_ACCEPT: u8 = b'S';
pub(crate) const PG_READY_IDLE: u8 = b'I';
pub(crate) const PG_READY_ACTIVE: u8 = b'T';
pub(crate) const PG_READY_FAILED: u8 = b'E';
pub(crate) const PG_JSONB_VERSION: u8 = 1;
pub(crate) const PG_PORTAL: u8 = b'P';
pub(crate) const PG_TCP_PORT: u16 = 5432;
pub(crate) const PG_UNIX_SOCKET_PREFIX: &str = ".s.PGSQL.";
pub(crate) const PG_ERROR_SQL_STATE: u8 = b'C';
pub(crate) const PG_ERROR_MESSAGE: u8 = b'M';
pub(crate) const PG_ERROR_DETAIL: u8 = b'D';
pub(crate) const PG_ERROR_SCHEMA: u8 = b's';
pub(crate) const PG_ERROR_TABLE: u8 = b't';
pub(crate) const PG_ERROR_COLUMN: u8 = b'c';
pub(crate) const PG_ERROR_TYPE: u8 = b'd';
pub(crate) const PG_ERROR_CONSTRAINT: u8 = b'n';

// Certificate signature identifiers for tls-server-end-point (RFC 5929, RFC 9266).
pub(crate) const RSA_SHA256: &str = "1.2.840.113549.1.1.11";
pub(crate) const RSA_SHA384: &str = "1.2.840.113549.1.1.12";
pub(crate) const RSA_SHA512: &str = "1.2.840.113549.1.1.13";
pub(crate) const ECDSA_SHA256: &str = "1.2.840.10045.4.3.2";
pub(crate) const ECDSA_SHA384: &str = "1.2.840.10045.4.3.3";
pub(crate) const ECDSA_SHA512: &str = "1.2.840.10045.4.3.4";
pub(crate) const ED25519: &str = "1.3.101.112";
pub(crate) const RSA_PSS: &str = "1.2.840.113549.1.1.10";
pub(crate) const HASH_SHA256: &str = "2.16.840.1.101.3.4.2.1";
pub(crate) const HASH_SHA384: &str = "2.16.840.1.101.3.4.2.2";
pub(crate) const HASH_SHA512: &str = "2.16.840.1.101.3.4.2.3";

pub(crate) const PG_TLS_CERTIFICATE_BEGIN: &[u8] = b"-----BEGIN CERTIFICATE-----";
pub(crate) const PG_TLS_CERTIFICATE_END: &[u8] = b"-----END CERTIFICATE-----";
pub(crate) const PGBOUNCER_TAG_SHOW: &str = "SHOW";
pub(crate) const PGBOUNCER_RECONNECT_SQL: &str = "RECONNECT";
/// PgBouncer admin console database name.
pub const PGBOUNCER_ADMIN_DATABASE_NAME: &str = "pgbouncer";
/// PgBouncer admin SQL statement returning the running server version.
pub const PGBOUNCER_SHOW_VERSION_SQL: &str = "SHOW VERSION";
/// PgBouncer admin SQL statement returning the active configuration table.
pub const PGBOUNCER_SHOW_CONFIG_SQL: &str = "SHOW CONFIG";
/// Column name in `SHOW CONFIG` holding the setting key.
pub const PGBOUNCER_SHOW_CONFIG_COLUMN_KEY: &str = "key";
/// Column name in `SHOW CONFIG` holding the setting value.
pub const PGBOUNCER_SHOW_CONFIG_COLUMN_VALUE: &str = "value";
/// Column name in `SHOW VERSION` holding the version banner.
pub const PGBOUNCER_SHOW_VERSION_COLUMN_VERSION: &str = "version";

// Durable state machines. Every relation belongs to one additive native extension.
pub(crate) const COHERENCE_MACHINE: i16 = -3;
pub(crate) const FUNCTION_CAPTURE_MACHINE: &str = "paranoid_capture_machine_v1";
pub(crate) const MACHINE_PROTOCOL: i16 = 5;
pub(crate) const MACHINE_KEY_PURPOSE: &str = "paranoid.machine.keys.v1";
pub(crate) const MACHINE_PAYLOAD_PURPOSE: &str = "paranoid.machine.payload.v1";
pub(crate) const INDEX_MACHINE_STATE_KEY: &str = "paranoid_machine_state_key";
pub(crate) const INDEX_MACHINE_SIGNAL_KEY: &str = "paranoid_machine_signal_key";
pub(crate) const INDEX_MACHINE_EFFECT_KEY: &str = "paranoid_machine_effect_key";
/// Current checkpoints, scheduling metadata and child links.
pub const TABLE_PARANOID_MACHINES: &str = "paranoid_machines";
/// Storage protocol admission for machine operations.
pub const TABLE_MACHINE_PROTOCOL: &str = "paranoid_machine_protocol";
/// Active writer contracts, one per machine kind.
pub const TABLE_MACHINE_KINDS: &str = "paranoid_machine_kinds";
/// Behavior and codec registrations tied to process lifetimes.
pub const TABLE_MACHINE_READERS: &str = "paranoid_machine_readers";
/// One outstanding external effect per instance.
pub const TABLE_MACHINE_ATTEMPTS: &str = "paranoid_machine_attempts";
/// Reverse index of current wait registrations, rebuilt on every block.
pub const TABLE_MACHINE_WAKEUPS: &str = "paranoid_machine_wakeups";
pub(crate) const INDEX_MACHINE_WAKEUPS: &str = "paranoid_machine_wakeups_by_key";
/// Maximum number of scheduled machine rows considered by one wakeup pass.
pub const MACHINE_WAKE_PAGE_SIZE: i32 = 32;
/// Maintenance and paging of the wait registration index.
pub const MACHINE_WAKE_LABEL: &str = "machine.wake";
/// Ordered signals, child completions and bounded retry receipts.
pub const TABLE_MACHINE_INBOX: &str = "paranoid_machine_inbox";
pub(crate) const INDEX_MACHINE_DUE: &str = "paranoid_machine_due";
pub(crate) const INDEX_MACHINE_READY: &str = "paranoid_machine_ready";
pub(crate) const INDEX_MACHINE_TERMINAL: &str = "paranoid_machine_terminal";
pub(crate) const INDEX_MACHINE_INBOX: &str = "paranoid_machine_pending";
pub(crate) const INDEX_MACHINE_RECEIPTS: &str = "paranoid_machine_receipts";
pub(crate) const INDEX_MACHINE_READERS: &str = "paranoid_machine_reader_instances";
pub(crate) const MACHINE_PLAIN: u8 = 0;
pub(crate) const MACHINE_ENCRYPTED: u8 = 1;
pub(crate) const MACHINE_AAD: &[u8] = b"paranoid.machine.v1";
pub(crate) const MACHINE_CHILD_ID: &str = "paranoid.machine.child.v1";
pub(crate) const MACHINE_OPERATION_ID: &str = "paranoid.machine.operation.v1";
pub(crate) const MACHINE_CAPABILITY: &str = "paranoid.machine.claim.v1";
pub(crate) const MACHINE_STATE: u8 = 1;
pub(crate) const MACHINE_SIGNAL: u8 = 2;
pub(crate) const MACHINE_REQUEST: u8 = 3;
pub(crate) const MACHINE_COMPLETED: i16 = 1;
pub(crate) const MACHINE_FAILED: i16 = 2;
pub(crate) const MACHINE_CANCELLED: i16 = 3;
/// Installation and compatibility negotiation.
pub const MACHINE_OPEN_LABEL: &str = "machine.open";
/// Registration and writer admission.
pub const MACHINE_ADMIT_LABEL: &str = "machine.admit";
/// New state machine checkpoint.
pub const MACHINE_START_LABEL: &str = "machine.start";
/// Machine projection read.
pub const MACHINE_SNAPSHOT_LABEL: &str = "machine.snapshot";
/// Read-only machine version inspection.
pub const MACHINE_INSPECT_VERSIONS_LABEL: &str = "machine.inspect_versions";
/// Bounded migration of retained machine payloads.
pub const MACHINE_MAINTAIN_LABEL: &str = "machine.maintain_payloads";
/// Signal admission.
pub const MACHINE_SIGNAL_LABEL: &str = "machine.signal";
/// Durable step execution.
pub const MACHINE_RUN_LABEL: &str = "machine.run";
/// Effect intent and claim.
pub const MACHINE_DISPATCH_LABEL: &str = "machine.dispatch";
/// Effect authority renewal.
pub const MACHINE_RENEW_LABEL: &str = "machine.renew";
/// Effect authority validation and settlement.
pub const MACHINE_SETTLE_LABEL: &str = "machine.settle";
/// Child reservation, delivery and acknowledgement.
pub const MACHINE_CHILD_LABEL: &str = "machine.child";
/// Expired terminal states and signal receipts.
pub const MACHINE_CLEANUP_LABEL: &str = "machine.cleanup";
pub(crate) const MACHINE_BEHAVIOR_COLUMN: &str = "behavior";
pub(crate) const MACHINE_STATE_COLUMN: &str = "state_version";
pub(crate) const MACHINE_SIGNAL_COLUMN: &str = "signal_version";
pub(crate) const MACHINE_EFFECT_COLUMN: &str = "effect_version";
pub(crate) const INDEX_MACHINE_BEHAVIOR: &str = "paranoid_machine_behavior";
pub(crate) const INDEX_MACHINE_STATE: &str = "paranoid_machine_state_version";
pub(crate) const INDEX_MACHINE_SIGNAL: &str = "paranoid_machine_signal_version";
pub(crate) const INDEX_MACHINE_EFFECT: &str = "paranoid_machine_effect_version";

pub(crate) const MUTATION_PROTOCOL: i16 = 4;
pub(crate) const MUTATION_OPEN: i16 = 1;
pub(crate) const MUTATION_DRAINING: i16 = 2;
pub(crate) const MUTATION_RECOVERING: i16 = 3;
pub(crate) const MUTATION_EXPIRED: i16 = 4;
pub(crate) const MUTATION_CLOSED: i16 = 1;
pub(crate) const MUTATION_APPLIED: i16 = 2;
pub(crate) const MUTATION_REFUSED: i16 = 3;
pub(crate) const MUTATION_KEY_PURPOSE: &str = "paranoid.mutation.keys.v1";
pub(crate) const MUTATION_TOKEN_PURPOSE: &str = "paranoid.mutation.window.v1";
pub(crate) const MUTATION_PAYLOAD_PURPOSE: &str = "paranoid.mutation.receipt.v1";
pub(crate) const MUTATION_ID_PURPOSE: &str = "paranoid.mutation.id.v1";
pub(crate) const MUTATION_ACTION_KEY_PURPOSE: &str = "paranoid.mutation.action_key.v1";
pub(crate) const MUTATION_COMMAND: &[u8] = b"command";
pub(crate) const MUTATION_OUTCOME: &[u8] = b"outcome";
pub(crate) const MUTATION_ID_SEPARATOR: char = '.';
/// Random bytes generated once for an independent intent.
pub const MUTATION_NONCE_BYTES: usize = 32;
/// The storage admission fence.
pub const TABLE_MUTATION_PROTOCOL: &str = "paranoid_mutation_protocol";
/// Active mutation contracts.
pub const TABLE_MUTATION_KINDS: &str = "paranoid_mutation_kinds";
/// Registered writer targets.
pub const TABLE_MUTATION_READERS: &str = "paranoid_mutation_readers";
/// Admission and recovery periods.
pub const TABLE_MUTATION_WINDOWS: &str = "paranoid_mutation_windows";
/// Closed and completed mutation IDs.
pub const TABLE_MUTATION_RECEIPTS: &str = "paranoid_mutation_receipts";
pub(crate) const INDEX_MUTATION_DEADLINES: &str = "paranoid_mutation_deadlines";
pub(crate) const INDEX_MUTATION_WINDOWS: &str = "paranoid_mutation_window_kinds";
pub(crate) const INDEX_MUTATION_COMMANDS: &str = "paranoid_mutation_commands";
pub(crate) const INDEX_MUTATION_OUTCOMES: &str = "paranoid_mutation_outcomes";
pub(crate) const INDEX_MUTATION_KEYS: &str = "paranoid_mutation_keys";
/// Register a mutation contract.
pub const MUTATION_OPEN_LABEL: &str = "mutation.open";
/// Issue a submission window.
pub const MUTATION_ISSUE_LABEL: &str = "mutation.issue_window";
/// Admit or replay an action.
pub const MUTATION_EXECUTE_LABEL: &str = "mutation.execute";
/// Inspect an existing receipt.
pub const MUTATION_LOOKUP_LABEL: &str = "mutation.lookup";
/// Resolve a previously unused ID.
pub const MUTATION_CLOSE_LABEL: &str = "mutation.close_if_unused";
/// Inspect versions retained for recovery.
pub const MUTATION_INSPECT_LABEL: &str = "mutation.inspect_versions";
/// Rotate or migrate stored payloads.
pub const MUTATION_MAINTAIN_LABEL: &str = "mutation.maintain_payloads";
/// Retire submission windows and receipts.
pub const MUTATION_CLEANUP_LABEL: &str = "mutation.cleanup";
pub(crate) const INDEX_MUTATION_MAINTENANCE: &str = "paranoid_mutation_maintenance";
