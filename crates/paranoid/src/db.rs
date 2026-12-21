//! PostgreSQL database foundation primitives.
//!
//! This module provides the small Postgres substrate that Paranoid-owned storage primitives build
//! on.
//!
//! Paranoid constructs its own Postgres pools through [`Pool::connect_read`] and
//! [`Pool::connect_write`] so its storage primitives keep their conservative connection
//! configuration. [`Pool`] and [`Tx`] are parameterized by an [`AccessMode`] marker ([`Read`] or
//! [`Write`]). The marker distinguishes read-only APIs from APIs that require write authority from
//! the credentials used to connect; it does not inspect, reduce, or enforce Postgres privileges.
//!
//! # Pools and transactions
//!
//! Choose where each Paranoid operation runs by passing a pool or a transaction.
//! [`Database<Read>`] accepts `&Pool<Read>`, `&Pool<Write>`, `&mut Tx<'_, Read>`, and
//! `&mut Tx<'_, Write>`, and [`Database<Write>`] accepts `&Pool<Write>` and `&mut Tx<'_, Write>`.
//! Read operations take `impl Database<Read>`, and write operations take `impl Database<Write>`.
//! With a pool, Paranoid starts a transaction for the operation. It commits successful writes
//! and rolls back failed writes and reads. When you supply a transaction, the operation
//! joins it, and its owner ends the transaction (`rollback` on [`Tx<'_, Read>`],
//! `commit` or `rollback` on [`Tx<'_, Write>`]). When Paranoid owns the transaction,
//! callbacks receive a [`BorrowedTx`] for application SQL and Paranoid operations.
//! Authorization checks receive a [`LockingReadTx`] for reads and shared locks.
//! Both handles support `reborrow` for successive operations in the same transaction.
//! Applications cannot implement [`Database`].
//!
//! Paranoid's transactions use the `READ COMMITTED` isolation level, so each statement sees the
//! data that was committed when that statement started. Two reads in one transaction can see
//! different data, and the pages of a scan that the application reads with several calls do not
//! form one snapshot, also when all of the calls run in one transaction.
//!
//! # App-owned SQL
//!
//! [`Pool`] (`&Pool<Read>` and `&Pool<Write>`) and [`Tx`] (`&mut Tx<'_, Read>` and
//! `&mut Tx<'_, Write>`) implement [`PortableExecutor`], so applications run pooler-safe
//! [`PortableQuery`] statements (via [`portable_query`], [`PortableQuery::new`], or
//! [`PortableQuery::unparameterized`]) directly on either a pool or a transaction. A statement
//! that runs on a pool uses one pooled connection in an implicit transaction. A statement that runs
//! on a transaction commits or rolls back with the Paranoid operations that run in that
//! transaction.
//!
//! Ordinary parameters and result columns use PostgreSQL binary format.
//! [`PortableQuery::bind`] checks each input before conversion. With
//! [`PortableQuery::dangerous_bind_with_codec`], the application must verify
//! that its [`postgres_types`] codec can represent each input.
//! Typed binary dates and timestamps must be finite. A typed binary `time`
//! must be earlier than 24:00. These limits apply to array elements too.
//! To use special values deliberately, bind text with an explicit SQL cast
//! and read the result as text or with [`PgRow::binary`].
//! [`PortableQuery::fetch`] drives the socket only while the consumer polls.
//! A caller that stops early discards the connection. Savepoint-only
//! commands finish even when the caller leaves. The abandoned transaction
//! cannot continue. A mixed batch that includes work stays interruptible.
//! Inside a Paranoid-managed rollback scope such as a mutation's application
//! callback, any application savepoint command rejects the entire SQL batch
//! with [`DriverError::ManagedSavepoint`] before execution. Use application
//! savepoints around the operation on your own transaction.
//! On a bare pool, partially consumed results do not establish commit.
//! Check [`DatabaseError::statement_outcome_is_unknown`] on transport failure.
//! A local decoding error after execution cannot undo a successful statement.
//!
//! Use bind parameters for values and [`audited_sql!`](crate::audited_sql)
//! for dynamic identifiers. [`Sql::dangerous_dynamic`] requires trusted SQL.
//! On pools and their transactions, keep settings local with `SET LOCAL`
//! and declare temporary tables with `ON COMMIT DROP`. Name the schema when
//! creating persistent objects, including with `SELECT INTO`. A role or database
//! can put the temporary schema first in `search_path`. A local change to
//! `search_path` cannot establish the lifetime of a later object. For extensions,
//! specify `SCHEMA` explicitly. Session state requires a
//! dedicated connection. Application SQL must preserve transaction
//! access, commit durability, and disconnect detection. Paranoid rejects
//! direct session controls and changes to these settings. Before an opening
//! parenthesis, pooled SQL reserves unqualified and `pg_catalog` names for
//! `set_config`, `setseed`, `pg_notify`, and the session advisory lock and
//! unlock functions. Even `SET LOCAL seed` changes the random sequence for
//! subsequent transactions, so Paranoid also rejects this setting. Qualify
//! application objects with their own schema and choose distinct aliases.
//! Borrowed handles and managed savepoints reject all `SET` commands. A transaction
//! owner can request another isolation level for application SQL, but
//! Paranoid storage operations require `READ COMMITTED`.
//!
//! These statement checks cannot determine the effects of arbitrary SQL.
//! The application must enforce the same restrictions in routines, triggers,
//! and extensions. Use database privileges to limit access to data.
//!
//! # Pooler independence
//!
//! Each execution uses the unnamed statement and portal. Parse, Bind,
//! Describe and Execute precede a single Sync, so transaction and statement
//! poolers never need to track a named statement. A batch shares one sync
//! boundary and one implicit transaction. Statement pooling supports application
//! SQL on a bare pool. Explicit transactions, including Paranoid operations,
//! require direct PostgreSQL or transaction pooling.
//!
//! # Database-time discipline
//!
//! Time comparisons in Paranoid database protocols use the PostgreSQL clock rather than the client
//! process clock, so clock skew between application processes does not shift liveness or expiry
//! outcomes.
//!
//! Use [`PortableQuery::unparameterized`] for unparameterized DDL or administration statements
//! that use no parameters. Use [`AuditedSql`], which
//! [`audited_sql!`](crate::audited_sql) builds from a string literal template with quoted
//! identifiers and typed literals, for SQL text that needs dynamic identifiers.
//!
//! # Observing operations in tests
//!
//! A [`DatabaseOperationObserver`] that a test attaches to a pool with
//! [`Pool::clone_with_database_operation_observer`] records every database operation that Paranoid
//! performs through that pool, including application executor calls and transaction begin, commit,
//! and rollback. Each [`DatabaseOperationRecord`] contains the operation's kind, its label, and
//! its redacted SQL template. An executor call that sends several statements produces one record;
//! individual wire messages are not separate records.
//!
//! The `paranoid-testing` crate starts PostgreSQL and PgBouncer containers for an
//! application's own tests.
//!
//! ```rust,no_run
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! use paranoid::db::{DatabaseTls, Pool, PoolConfig, portable_query};
//! use secrecy::SecretString;
//! use std::time::Duration;
//!
//! // The URL carries only the connection's identity and credentials. The configuration
//! // states every other setting.
//! let pool = Pool::connect_write(PoolConfig {
//!     database_url: SecretString::from("postgres://app:secret@db.example.com/app"),
//!     tls: DatabaseTls::VerifyFullWithPublicRoots,
//!     application_name: "example-api".to_owned(),
//!     max_connections: 20,
//!     min_connections: 0,
//!     acquire_timeout: Duration::from_secs(5),
//!     idle_timeout: None,
//!     max_lifetime: Some(Duration::from_secs(1800)),
//!     client_connection_check_interval: Duration::from_millis(500),
//! })
//! .await?;
//!
//! let mut tx = pool.begin_transaction().await?;
//! // Parse and Bind stay in the same exchange even when run on the bare pool.
//! let _count: i64 = portable_query("SELECT $1")
//!     .bind(1_i64)
//!     .fetch_one_scalar(&mut tx)
//!     .await?;
//! tx.commit().await?;
//! pool.close().await;
//! # Ok(())
//! # }
//! ```

pub(crate) mod audited_sql;
pub(crate) mod bytea;
mod database;
mod error;
pub(crate) mod identifier;
pub(crate) mod operation_observer;

pub(crate) mod pool;
mod portable_query;
mod portable_query_literal;
pub(crate) mod portable_query_template;
pub(crate) mod sql_lexer;
pub(crate) mod sql_state;
pub(crate) mod transaction;
pub(crate) mod transaction_ending;
mod transaction_sql;
mod wire;

pub use crate::InvalidInputError;
pub(crate) use audited_sql::AuditedSqlBuilder;
pub use audited_sql::{AuditedSql, AuditedSqlArgument};
pub use database::{BorrowedTx, BorrowedWriteTx, Database, LockingReadTx, LockingTx};
pub(crate) use error::{BoundedTransactionFailure, TransactionFailure};
pub use error::{DatabaseError, RetryClassification, TransactionError, TransactionPhase};
pub use identifier::{
	MAX_PG_IDENTIFIER_LEN, PgIdentifier, PgQualifiedTableName, PgSchemaName, QuotedPgIdentifier,
	QuotedPgQualifiedTableName,
};
pub use operation_observer::{
	DatabaseOperationKind, DatabaseOperationObserver, DatabaseOperationRecord,
};
pub(crate) use pool::BeforeCommitHook;
pub use pool::{AccessMode, DatabaseTls, Pool, PoolConfig, Read, Tx, Write};
pub(crate) use portable_query::owned_portable_query;
pub use portable_query::{PortableExecutor, PortableQuery, Sql, portable_query};
pub use portable_query_literal::{PgLiteral, PortableQueryArgument};
pub(crate) use portable_query_template::{SqlTemplate, sql_template};
pub use postgres_types;
pub use sql_state::PgSqlState;
pub(crate) use transaction::{
	finish_pool_owned_rollback_only_transaction_and_preserve_rollback_error,
	finish_pool_owned_write_transaction_and_preserve_rollback_error, run_bounded_write_transaction,
	run_bounded_write_transaction_or_stop, run_transaction_read, run_transaction_write,
};
use wire::Parameter;
pub use wire::{
	ColumnIndex, DriverError, FromRow, PgColumn, PgQueryResult, PgRow, ServerError, Statement,
};
