//! Postgres-only, SQLx-backed database foundation primitives.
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
//! Each Paranoid operation is one method whose database argument decides where the operation runs:
//! [`Database<Read>`] accepts `&Pool<Read>`, `&Pool<Write>`, `&mut Tx<'_, Read>`, and
//! `&mut Tx<'_, Write>`, and [`Database<Write>`] accepts `&Pool<Write>` and `&mut Tx<'_, Write>`.
//! Read operations take `impl Database<Read>`, and write operations take `impl Database<Write>`.
//! With a pool, the operation runs in a transaction of its own: it commits when a write succeeds,
//! rolls back when it fails, and always rolls back when it only reads. With a transaction, the
//! operation joins it, and the caller ends the transaction (`rollback` on [`Tx<'_, Read>`],
//! `commit` or `rollback` on [`Tx<'_, Write>`]). Applications cannot implement [`Database`].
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
//! that runs on a pool uses one pooled connection outside any transaction. A statement that runs
//! on a transaction commits or rolls back with the Paranoid operations that run in that
//! transaction.
//!
//! [`Tx`] (`&mut Tx<'_, Read>` and `&mut Tx<'_, Write>`) also implements [`sqlx::Executor`], so
//! applications can pass Paranoid transactions directly to `sqlx::query!`, `sqlx::query`, and
//! third-party `sqlx` code. Bare pools do not implement [`sqlx::Executor`], so extended-protocol
//! SQL outside an owned transaction is rejected at compile time. The `paranoid::sqlx` re-export is
//! the `sqlx` version that these implementations use.
//!
//! [`PortableQuery`] keeps bound values out of the SQL structure, but it cannot check the SQL
//! text that the application supplies. SQL text that the application builds at run time and passes
//! through [`sqlx::AssertSqlSafe`], and any raw SQLx query, is outside that protection:
//! [`sqlx::AssertSqlSafe`] makes SQLx accept the text without a check, so the application must
//! ensure that the text contains no untrusted input and must send values as bound parameters
//! instead.
//!
//! [`PortableQuery`] also does not check that the SQL text is portable. SQL that depends on the
//! state of one server session, such as temporary tables, a session-level `SET`, and
//! session-level advisory locks, needs the same server connection for all of its statements.
//! The application must run such SQL inside a transaction and must use the forms that end with
//! the transaction: `SET LOCAL`, transaction-level advisory locks, and temporary tables with
//! `ON COMMIT DROP`. Consecutive statements that run on a pool can use different connections,
//! and behind a pooler they can use different server sessions.
//!
//! [`PortableQuery`] sends its statements in the simple query protocol, and PostgreSQL sends the
//! results of such statements as text. When the session's `extra_float_digits` setting is positive,
//! PostgreSQL prints a `real` or `double precision` value as the shortest text that reads back as
//! the same value. Paranoid's connections send no `extra_float_digits` startup parameter, so a
//! session has the value that the server, the database, or the role configures, or the value of a
//! session-level `SET extra_float_digits` that remains on the connection: application SQL on a
//! bare pool leaves such a setting on the pooled connection, and through a pooler in
//! transaction pooling mode another client's setting can remain on the server connection.
//! PostgreSQL's default value is 1. When the value n is zero or negative, PostgreSQL prints
//! 15 + n significant digits for `double precision` and 6 + n for `real`, and at least 1, so
//! the decoded value can differ from the stored value. An application that reads `real` or
//! `double precision` values with these statements where the value can be zero or negative must
//! make the setting positive for those statements, for example with `SET LOCAL` inside a
//! transaction, or must read the exact bytes of each value with `float4send` or `float8send`.
//!
//! PostgreSQL prints a `timestamptz` value in the session's time zone, and without a fraction
//! when the value has a whole number of seconds. An application that reads a `timestamptz` with
//! these statements must read it as [`PgTimestamptz`], which decodes every such text to the
//! correct instant, and not as `time::OffsetDateTime`.
//!
//! # Pooler independence
//!
//! [`PortableQuery`] never uses the Postgres extended protocol (`Parse` then `Bind`/`Execute`):
//! every bound value is rendered as a safely-escaped Postgres literal and substituted into the SQL
//! before it is sent, as a single simple-protocol `Query` with no bind parameters at all. There is
//! no `Parse`/`Bind` split for a connection pooler to land on two different backends, so
//! [`PortableQuery`] is safe to execute directly on a [`Pool`] as well as inside a [`Tx`], under
//! **every** connection-pooler mode, including statement-mode pooling. Raw SQLx queries use the
//! extended protocol and require an owned [`Tx`].
//!
//! In a [`Tx`], Paranoid sends every raw SQLx query with the unnamed statement, and a pooler in
//! transaction pooling mode keeps one server connection for the whole transaction. A raw SQLx
//! query in a transaction therefore leaves no named statement on the server, whatever the pooler's
//! `max_prepared_statements` value is.
//!
//! SQLx uses a named prepared statement for `EXPLAIN EXECUTE` when it describes a query
//! with result columns. Paranoid disables the statement cache, so SQLx can return a protocol
//! error for an unnamed statement even on a direct PostgreSQL connection. Applications that
//! need this metadata can use a separate direct SQLx connection with statement caching enabled.
//!
//! Paranoid's own operations do not have this independence. Each of them runs in a transaction,
//! which must stay on one server connection from its `BEGIN` to its `COMMIT` or `ROLLBACK`. A
//! pooler in transaction pooling mode keeps a connection for a whole transaction, so Paranoid's
//! operations work through it, but a pooler in statement pooling mode does not support a
//! transaction that spans statements. The application must connect Paranoid's operations to
//! PostgreSQL directly or through a pooler in transaction pooling mode. In statement pooling mode,
//! only [`PortableQuery`] statements work, and they must run on a pool, outside a transaction.
//!
//! # Database-time discipline
//!
//! Time comparisons in Paranoid database protocols use the PostgreSQL clock rather than the client
//! process clock, so clock skew between application processes does not shift liveness or expiry
//! outcomes.
//!
//! Use [`PortableQuery::unparameterized`] for unparameterized DDL or administration statements
//! that must run through the PostgreSQL simple-query protocol. Use [`AuditedSql`], which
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
//! implicit SQLx protocol messages are not separate records.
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
//! // Just as safe directly on `pool` itself, without an explicit transaction: there is no
//! // extended-protocol Parse/Bind split for a pooler to land on two different backends.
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
mod pg_timestamptz;
pub(crate) mod pool;
mod portable_query;
mod portable_query_literal;
pub(crate) mod portable_query_template;
pub(crate) mod sql_lexer;
pub(crate) mod sql_state;
pub(crate) mod transaction;
pub(crate) mod transaction_ending;
mod transaction_sql;

pub use crate::InvalidInputError;
pub(crate) use audited_sql::AuditedSqlBuilder;
pub use audited_sql::{AuditedSql, AuditedSqlArgument};
pub use database::Database;
pub(crate) use error::{BoundedTransactionFailure, TransactionFailure};
pub use error::{DatabaseError, RetryClassification, TransactionError, TransactionPhase};
pub use identifier::{
	MAX_PG_IDENTIFIER_LEN, PgIdentifier, PgQualifiedTableName, PgSchemaName, QuotedPgIdentifier,
	QuotedPgQualifiedTableName,
};
pub use operation_observer::{
	DatabaseOperationKind, DatabaseOperationObserver, DatabaseOperationRecord,
};
pub use pg_timestamptz::PgTimestamptz;
pub(crate) use pool::BeforeCommitHook;
pub use pool::{AccessMode, DatabaseTls, Pool, PoolConfig, Read, Tx, Write};
pub use portable_query::{PortableExecutor, PortableQuery, portable_query};
pub(crate) use portable_query::{owned_portable_query, raw_simple_sql};
pub use portable_query_literal::{PgLiteral, PortableQueryArgument};
pub(crate) use portable_query_template::{SqlTemplate, sql_template};
pub use sql_state::PgSqlState;
pub(crate) use transaction::{
	finish_pool_owned_rollback_only_transaction_and_preserve_rollback_error,
	finish_pool_owned_write_transaction_and_preserve_rollback_error, run_bounded_write_transaction,
	run_bounded_write_transaction_or_stop, run_transaction_read, run_transaction_write,
};
