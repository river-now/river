//! PostgreSQL-backed distributed systems primitives.
//!
//! An application starts one [`Paranoid`] runtime per process with [`Paranoid::start`], or
//! inspects an existing installation without spawning background tasks through
//! [`Paranoid::inspect`] or [`DetachedObserver`]. Every primitive handle comes from [`Paranoid`]:
//! raw bytes and typed documents ([`kv`]), counters, leases, mutexes, crons, once tasks,
//! coalescing caches, semaphores, throttlers, rate limiters, topics ([`fleet`]), and the durable
//! queue ([`queue`]).
//!
//! The `uuid` feature adds a pooler-safe literal encoding for `uuid::Uuid` values.
//!
//! Cryptographic sealing and identifier generation come from `primitives-rs`
//! (`primitives_rs::crypto`, `primitives_rs::id`); this crate composes them into PostgreSQL-backed
//! primitives.
//!
//! # Tested PostgreSQL and PgBouncer versions
//!
//! Paranoid is verified against PostgreSQL 14, 15, 16, 17, and 18, connected directly and through
//! PgBouncer in transaction pooling, and its statement-pooling behavior is verified through
//! PgBouncer in statement pooling. The verified releases are PostgreSQL 14.24, 15.19, 16.16,
//! 17.11, and 18.6.
//!
//! Paranoid sends its statements in the simple query protocol and disables the `sqlx` statement
//! cache on its pools, so Paranoid does not depend on PgBouncer's `max_prepared_statements`
//! setting. The verified PgBouncer releases are 1.21.0, 1.23.1, 1.26.0, and 1.26.1 with
//! PostgreSQL 16, with `max_prepared_statements` at 0 and at 200.
//!
//! # Application obligations
//!
//! - Connect Paranoid operations to PostgreSQL directly or through a pooler in transaction
//!   pooling mode: [`db`](db#pooler-independence).
//! - Leave `PGOPTIONS`, `PGSSLCERT`, `PGSSLKEY`, and `PGSSLROOTCERT` unset, leave `PGPASSWORD`
//!   unset when the database URL has no password, and leave `PGHOSTADDR` unset when the database
//!   URL has no `hostaddr` parameter: [`PoolConfig`](db::PoolConfig).
//! - Run extended-protocol SQL inside an owned transaction: [`db`](db#pooler-independence).
//! - Pass one transaction to Paranoid operations and application SQL when they must commit
//!   together: [`db`](db#pools-and-transactions).
//! - Treat every table, column, constraint, and index inside Paranoid's installation schema as
//!   exclusively owned by Paranoid, and interact with Paranoid storage exclusively through
//!   Paranoid's Rust APIs: [`installation`].
//! - Keep every Queue worker's heartbeat interval below the installation's stale threshold:
//!   [`QueueRecoveryPolicy`](installation::QueueRecoveryPolicy).
//! - Keep the Tokio runtime that started a [`Paranoid`] instance alive until its shutdown
//!   finishes.
//! - Use the same key texts in every process that shares state: [`fleet`] and [`kv::Key`].
//! - Make task effects safe to repeat for Queue handlers, Once tasks, and coalescing cache
//!   computations, and make tasks safe to overlap when a claim expires.
//! - Send [`FencingToken`](fleet::FencingToken) to external resources that must reject an expired
//!   holder, and never use [`HolderId`](fleet::HolderId) or [`WorkerOwnerId`](queue::WorkerOwnerId)
//!   as authority.
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(rustdoc::broken_intra_doc_links)]
#![deny(clippy::mod_module_files)]

/// The `sqlx` crate that Paranoid's transactions use. Paranoid's [`db::Tx`] implements
/// [`sqlx::Executor`], and an application that uses this re-export builds its queries against the
/// same `sqlx` version.
pub use sqlx;

/// Builds [`db::AuditedSql`] from a string literal template with named placeholders.
///
/// ```text
/// audited_sql!(
///     "CREATE TABLE IF NOT EXISTS {items} ({kind} pg_catalog.text NOT NULL)",
///     items = &items_table,
///     kind = &kind_column,
/// )
/// ```
///
/// The template must be a string literal. A placeholder is `{name}`, and `{{` and `}}` write
/// a literal brace. Each placeholder uses the argument of the same name; an argument named with
/// a raw identifier, such as `r#type`, has the name without `r#`. The argument's type implements
/// [`db::AuditedSqlArgument`]: a quoted identifier ([`db::PgIdentifier`], [`db::PgSchemaName`],
/// or [`db::PgQualifiedTableName`]) or a typed literal that Paranoid's encoders render (`bool`,
/// `i16`, `i32`, `i64`, `f64`, or bytes). A placeholder may appear more than once.
#[macro_export]
macro_rules! audited_sql {
	($template:literal $(,)?) => {{
		const _TEMPLATE: &'static str = $template;
		const _PIECE_COUNT: usize =
			$crate::__internal::count_audited_sql_pieces(_TEMPLATE, &[]);
		const _PLAN: $crate::__internal::AuditedSqlPlan<_PIECE_COUNT> =
			$crate::__internal::build_audited_sql_plan(_TEMPLATE, &[]);
		const _HAS_BRACES: bool = $crate::__internal::audited_sql_has_braces(_TEMPLATE);
		const _SEG_COUNT: usize = $crate::__internal::count_static_portable_segments(
			&_PLAN.pieces,
			_HAS_BRACES,
			_PLAN.portable_param_count,
		);
		const _STATIC_SEGMENTS: [$crate::__internal::TemplateSegment; _SEG_COUNT] =
			$crate::__internal::build_static_portable_segments(
				&_PLAN.pieces,
				_HAS_BRACES,
				_PLAN.portable_param_count,
			);
		const _STATIC_SEGMENTS_SLICE: &'static [$crate::__internal::TemplateSegment] =
			&_STATIC_SEGMENTS;
		$crate::__internal::audited_sql_from_static_plan(
			_TEMPLATE,
			&_PLAN.pieces,
			_HAS_BRACES,
			_PLAN.portable_param_count,
			_STATIC_SEGMENTS_SLICE,
		)
	}};
	($template:literal, $($name:ident = $value:expr),+ $(,)?) => {{
		const _TEMPLATE: &'static str = $template;
		const _ARG_NAMES: &[&'static str] = &[$(::core::stringify!($name)),+];
		const _PIECE_COUNT: usize =
			$crate::__internal::count_audited_sql_pieces(_TEMPLATE, _ARG_NAMES);
		const _PLAN: $crate::__internal::AuditedSqlPlan<_PIECE_COUNT> =
			$crate::__internal::build_audited_sql_plan(_TEMPLATE, _ARG_NAMES);
		$crate::__internal::render_audited_sql_plan(
			_TEMPLATE,
			&_PLAN.pieces,
			_PLAN.portable_param_count,
			&[$($crate::__internal::audited_sql_argument(&($value))),+],
		)
	}};
	($template:literal, $($bad:tt)+) => {
		::core::compile_error!(
			"audited_sql! arguments must be `name = value` pairs separated by commas"
		)
	};
	($($other:tt)*) => {
		::core::compile_error!(
			"audited_sql! requires a string literal as its first argument so that the SQL structure is fixed at compile time"
		)
	};
}

/// Non-public macro support and protocol constants re-exported for expansions, tests, and sibling
/// workspace crates. Not part of the public API.
#[doc(hidden)]
pub mod __internal {
	pub use crate::db::audited_sql::{
		AuditedSqlPlan, AuditedTemplatePiece, audited_sql_from_static_plan, audited_sql_has_braces,
		build_audited_sql_plan, build_static_portable_segments, count_audited_sql_pieces,
		count_static_portable_segments, render_audited_sql_plan, strip_raw_ident,
		validate_audited_sql_template,
	};
	pub use crate::db::portable_query_template::TemplateSegment;

	pub fn audited_sql_argument<A: crate::db::AuditedSqlArgument>(
		argument: &A,
	) -> &dyn crate::db::AuditedSqlArgument {
		argument
	}

	pub use crate::db::operation_observer::DatabaseOperationFault;

	pub fn with_operation_fault_hook(
		observer: crate::db::DatabaseOperationObserver,
		hook: impl Fn(&crate::db::DatabaseOperationRecord) -> Option<DatabaseOperationFault>
		+ Send
		+ Sync
		+ 'static,
	) -> crate::db::DatabaseOperationObserver {
		observer.with_operation_fault_hook(hook)
	}

	pub fn faulted_operation_label(error: &crate::db::DatabaseError) -> Option<&'static str> {
		error.faulted_operation_label()
	}

	pub fn abort_statement_error(
		error: &crate::db::DatabaseError,
	) -> Option<&crate::db::DatabaseError> {
		error.abort_statement_error()
	}

	/// PostgreSQL lexical scanner re-exported for repository source-guard tests.
	pub mod sql_lexer {
		pub use crate::db::sql_lexer::{
			PgLexError, PgLexeme, PgLexer, PgLiteralMode, is_identifier_byte,
			is_identifier_start_byte, is_pg_ascii_whitespace,
		};
	}

	pub fn retained_runtime_guards(tx: &crate::db::Tx<'_, impl crate::db::AccessMode>) -> usize {
		tx.retained::<crate::installation::lifecycle::RuntimeWorkGuard>()
			.count()
	}

	pub async fn __test_cutover_v1_to_migrating_only(
		runtime: &crate::runtime::Paranoid,
	) -> Result<(), crate::ParanoidError> {
		crate::upgrade::from_v1::cutover::perform_atomic_cutover(runtime.context()).await
	}

	pub use crate::upgrade::format_upgrade::{MigrationStep, NativeMigration, run_native_step};
	pub use crate::upgrade::from_v1::codec::{
		cache_entry_key as v1_cache_entry_key, encode_active_dedupe_body, encode_active_dedupe_key,
		v1_cache_entry_schema_version,
	};

	/// Shared PostgreSQL environment variables, SQLSTATE codes, operation labels, and SQL fragments.
	pub mod contract {
		pub use crate::contract::constants::*;
		pub use crate::queue::constants::MAX_RECLAIM_BATCH;
	}
}

pub use error::{ParanoidError, ParanoidErrorKind, TaskError};
pub use invalid_input::InvalidInputError;
pub use runtime::{BackgroundPool, DetachedObserver, InstallationPolicy, Paranoid, ParanoidConfig};

mod capability;
pub(crate) mod contract;
pub mod db;
mod error;
pub mod fleet;
pub mod installation;
mod invalid_input;
pub mod kv;
pub mod queue;
pub(crate) mod records;
pub mod runtime;
pub mod upgrade;
