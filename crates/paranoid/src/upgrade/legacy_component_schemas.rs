//! Migration and read-only export of legacy application schema registrations.

use std::collections::BTreeMap;

use crate::contract::constants as c;
use crate::db::audited_sql::PgStatementMicrosSql;
use crate::db::bytea::Bytea;
use crate::db::{
	AccessMode, AuditedSqlBuilder, Database, PgQualifiedTableName, PgSchemaName, PortableQuery,
	Read, Tx, Write, owned_portable_query, run_transaction_read,
};
use crate::error::ParanoidError;
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::{PgLayout, V1LegacyLayout, relation_exists};
use crate::installation::mode::{RecordedUpgrade, RetiredV10Source, pin_v1_control};
use crate::installation::read_recorded_upgrade;
use crate::upgrade::from_v1::V1BridgeError;
use crate::upgrade::from_v1::codec::{decode_component_ledger_body, decode_component_ledger_key};
use crate::upgrade::from_v1::detect::{
	V1ControlParseOutcome, V1DetectError, read_v1_control_snapshot,
};

enum LedgerQuery {
	Count,
	Export,
	ArchiveBatch { limit: i64 },
}

fn v10_registrations(
	table: &PgQualifiedTableName,
	source: &RetiredV10Source,
	query: LedgerQuery,
) -> PortableQuery {
	let (components, instances): (Vec<String>, Vec<String>) = source
		.internal_ledger_entries(table.schema())
		.into_iter()
		.map(|(component, key)| (component.to_owned(), key))
		.unzip();
	let mut sql = AuditedSqlBuilder::new();
	sql.push_text(match query {
		LedgerQuery::Count => "SELECT pg_catalog.count(*)",
		LedgerQuery::Export => "SELECT component, instance_key, schema_version, schema_fingerprint",
		LedgerQuery::ArchiveBatch { .. } => "WITH batch AS (SELECT ctid",
	});
	sql.push_text(" FROM ONLY ");
	sql.push_argument(table);
	sql.push_text(" WHERE NOT EXISTS (SELECT 1 FROM ROWS FROM (pg_catalog.unnest($1::pg_catalog.text[]), pg_catalog.unnest($2::pg_catalog.text[])) AS reserved(name, instance) \
        WHERE component COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) reserved.name \
          AND instance_key COLLATE pg_catalog.\"C\" OPERATOR(pg_catalog.=) reserved.instance)");
	if let LedgerQuery::ArchiveBatch { .. } = query {
		sql.push_text(" ORDER BY component COLLATE pg_catalog.\"C\", instance_key COLLATE pg_catalog.\"C\" LIMIT $3 FOR UPDATE) \
            DELETE FROM ONLY ");
		sql.push_argument(table);
		sql.push_text(
			" AS s USING batch WHERE s.ctid OPERATOR(pg_catalog.=) batch.ctid \
            RETURNING s.component, s.instance_key, s.schema_version, s.schema_fingerprint, ",
		);
		sql.push_argument(&PgStatementMicrosSql);
	}
	let statement = owned_portable_query(sql.finish())
		.bind_validated(components)
		.bind_validated(instances);
	match query {
		LedgerQuery::ArchiveBatch { limit } => statement.bind_validated(limit),
		_ => statement,
	}
}

/// One legacy application component schema registration exported from `paranoid_core`
/// (`0.0.1-pre.14`) or a retired `0.0.0-pre.10` `schema_ledger` table.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct LegacyComponentSchemaEntry {
	/// Registered component schema family name.
	pub component: String,
	/// Registered component schema instance key.
	pub instance_key: String,
	/// Positive recorded schema version.
	pub version: i32,
	/// Recorded schema fingerprint.
	pub fingerprint: String,
}

/// Returns application schema registrations from the legacy sources and their read-only V2
/// archive, ordered by component and instance. V1 registrations supersede retired pre.10 copies.
pub async fn export_legacy_component_schema_entries(
	database: impl Database<Read>,
	schema: &PgSchemaName,
) -> Result<Vec<LegacyComponentSchemaEntry>, ParanoidError> {
	let layout = PgLayout::new(schema);
	let v1_layout = V1LegacyLayout::new(schema);
	run_transaction_read(
		database,
		c::DB_UPGRADE_EXPORT_LEGACY_COMPONENT_SCHEMAS_LABEL,
		async |tx| {
			let has_control = relation_exists(tx, &v1_layout.control).await?;
			if has_control {
				pin_v1_control(tx, &v1_layout).await?;
			}
			let retired_v10 =
				discover_retired_v10_source(tx, &layout, &v1_layout, has_control).await?;

			let mut entries: BTreeMap<(String, String), LegacyComponentSchemaEntry> =
				BTreeMap::new();
			if relation_exists(tx, &v1_layout.core).await? {
				read_v1_core_entries(tx, &v1_layout, &mut entries).await?;
			}
			if let Some(retired) = retired_v10.as_ref() {
				read_retired_v10_entries(tx, &retired.ledger(schema), retired, &mut entries)
					.await?;
			}
			if relation_exists(tx, &layout.kv).await? {
				read_archived_entries(tx, &layout, &mut entries).await?;
			}
			Ok::<_, ParanoidError>(entries.into_values().collect())
		},
	)
	.await
}

async fn read_archived_entries(
	tx: &mut Tx<'_, impl AccessMode>,
	layout: &PgLayout,
	entries: &mut BTreeMap<(String, String), LegacyComponentSchemaEntry>,
) -> Result<(), ParanoidError> {
	let sql = audited_sql!(
		"SELECT namespace, key, schema_version, body, format_version FROM {table} WHERE domain OPERATOR(pg_catalog.=) {domain}",
		table = &layout.kv,
		domain = &c::KV_DOMAIN_LEGACY_SCHEMA,
	);
	let rows: Vec<(Bytea, Bytea, i32, Bytea, i16)> = tx
		.fetch_all_as(
			c::DB_UPGRADE_EXPORT_LEGACY_COMPONENT_SCHEMAS_LABEL,
			owned_portable_query(sql),
		)
		.await?;
	for (Bytea(component), Bytea(instance), version, Bytea(fingerprint), format) in rows {
		check_row_format_version(format)?;
		let text = |bytes| {
			String::from_utf8(bytes)
				.map_err(|_| ParanoidError::invalid_state("invalid UTF-8 in archived registration"))
		};
		let entry = LegacyComponentSchemaEntry {
			component: text(component)?,
			instance_key: text(instance)?,
			version,
			fingerprint: text(fingerprint)?,
		};
		entries.insert((entry.component.clone(), entry.instance_key.clone()), entry);
	}
	Ok(())
}

/// Moves one batch in the same transaction that locks and deletes the source records.
/// Process V1 before pre.10 so that insertion on conflict preserves the authoritative copy.
pub(super) async fn archive_batch(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	limit: i64,
) -> Result<u64, ParanoidError> {
	let sql = audited_sql!(
		"WITH batch AS (SELECT key FROM {table} WHERE namespace OPERATOR(pg_catalog.=) $1 AND body IS NOT NULL ORDER BY key LIMIT $2 FOR UPDATE) \
		 DELETE FROM {table} AS s USING batch WHERE s.namespace OPERATOR(pg_catalog.=) $1 AND s.key OPERATOR(pg_catalog.=) batch.key \
		 RETURNING s.key, s.body, {clock}",
		table = &ctx.v1_layout.core,
		clock = &PgStatementMicrosSql,
	);
	let rows: Vec<(Bytea, Bytea, i64)> = tx
		.fetch_all_as(
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			owned_portable_query(sql)
				.bind_validated(c::V1_NAMESPACE_COMPONENT_SCHEMAS)
				.bind_validated(limit),
		)
		.await?;
	if !rows.is_empty() {
		let count = rows.len() as u64;
		for (Bytea(key), Bytea(body), clock) in rows {
			let (component, instance_key) =
				decode_component_ledger_key(&key).map_err(ParanoidError::invalid_state)?;
			let (version, fingerprint) =
				decode_component_ledger_body(&body).map_err(ParanoidError::invalid_state)?;

			archive_registration(
				tx,
				ctx,
				RegistrationSource::V1,
				LegacyComponentSchemaEntry {
					component,
					instance_key,
					version,
					fingerprint,
				},
				clock,
			)
			.await?;
		}
		return Ok(count);
	}
	if let Some(source) = &tx.migrating_bridge().retired_v10 {
		let table = source.ledger(ctx.layout.schema());
		if relation_exists(tx, &table).await? {
			let rows: Vec<(String, String, i32, String, i64)> = tx
				.fetch_all_as(
					c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
					v10_registrations(&table, source, LedgerQuery::ArchiveBatch { limit }),
				)
				.await?;
			if !rows.is_empty() {
				let count = rows.len() as u64;
				for (component, instance_key, version, fingerprint, clock) in rows {
					archive_registration(
						tx,
						ctx,
						RegistrationSource::RetiredV10,
						LegacyComponentSchemaEntry {
							component,
							instance_key,
							version,
							fingerprint,
						},
						clock,
					)
					.await?;
				}
				return Ok(count);
			}
		}
	}
	Ok(0)
}

enum RegistrationSource {
	V1,
	RetiredV10,
}

async fn archive_registration(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	source: RegistrationSource,
	entry: LegacyComponentSchemaEntry,
	clock: i64,
) -> Result<(), ParanoidError> {
	if entry.version <= 0
		|| entry.component.is_empty()
		|| entry.instance_key.is_empty()
		|| entry.fingerprint.is_empty()
	{
		return Err(ParanoidError::invalid_state(
			"invalid legacy component schema registration",
		));
	}
	let sql = audited_sql!(
		"INSERT INTO {table} (domain, namespace, key, format_version, schema_version, body, updated_at) \
         VALUES ({domain}, $1, $2, {format_version}, $3, $4, $5) \
         ON CONFLICT (domain, namespace, key) DO NOTHING",
		table = &ctx.layout.kv,
		domain = &c::KV_DOMAIN_LEGACY_SCHEMA,
		format_version = &write_format_version(),
	);
	let result = tx
		.exec(
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			owned_portable_query(sql)
				.bind_validated(entry.component.as_bytes())
				.bind_validated(entry.instance_key.as_bytes())
				.bind_validated(entry.version)
				.bind_validated(entry.fingerprint.as_bytes())
				.bind_validated(clock),
		)
		.await?;
	if result.rows_affected() == 0 && matches!(source, RegistrationSource::V1) {
		return Err(ParanoidError::invalid_state(
			"duplicate V1 application schema registration",
		));
	}
	Ok(())
}

/// Counts remaining legacy component schema ledger rows in `paranoid_core` and any retired
/// `0.0.0-pre.10` ledger tables so V1-to-V2 table retirement preserves every unarchived registration.
pub(crate) async fn count_remaining_legacy_component_schema_entries(
	tx: &mut Tx<'_, impl AccessMode>,
	v1_layout: &V1LegacyLayout,
	retired_v10: Option<&RetiredV10Source>,
) -> Result<u64, V1BridgeError> {
	let mut total: u64 = 0;
	if relation_exists(tx, &v1_layout.core).await? {
		let sql = audited_sql!(
			"SELECT pg_catalog.count(*)::pg_catalog.int8 \
			 FROM {table} \
			 WHERE namespace OPERATOR(pg_catalog.=) $1 \
			   AND body IS NOT NULL",
			table = &v1_layout.core,
		);
		let count: i64 = tx
			.fetch_one_scalar(
				c::DB_UPGRADE_INSPECT_LABEL,
				owned_portable_query(sql).bind_validated(c::V1_NAMESPACE_COMPONENT_SCHEMAS),
			)
			.await?;
		total = total.saturating_add(u64::try_from(count).unwrap_or(0));
	}

	if let Some(retired) = retired_v10 {
		let table = retired.ledger(v1_layout.core.schema());
		if relation_exists(tx, &table).await? {
			let count: i64 = tx
				.fetch_one_scalar(
					c::DB_UPGRADE_INSPECT_LABEL,
					v10_registrations(&table, retired, LedgerQuery::Count),
				)
				.await?;
			total = total.saturating_add(u64::try_from(count).unwrap_or(0));
		}
	}

	Ok(total)
}

async fn discover_retired_v10_source(
	tx: &mut Tx<'_, impl AccessMode>,
	layout: &PgLayout,
	v1_layout: &V1LegacyLayout,
	has_control: bool,
) -> Result<Option<RetiredV10Source>, ParanoidError> {
	if let Some(upgrade_state) = read_recorded_upgrade(
		tx,
		layout,
		crate::installation::RecordedInstallationIdentity::DiscoverRecorded,
	)
	.await?
	{
		return match upgrade_state {
			RecordedUpgrade::FromV1Migrating(bridge) => Ok(bridge.retired_v10),
			RecordedUpgrade::FromV1Draining(retired) => Ok(retired),
			RecordedUpgrade::Idle => Ok(None),
		};
	}

	if has_control {
		return match read_v1_control_snapshot(tx, v1_layout).await {
			Ok(V1ControlParseOutcome::Active(snapshot)) => Ok(snapshot.retired_v10),
			Ok(V1ControlParseOutcome::FencedForV2) => Ok(None),
			Err(V1DetectError::Database(error)) => Err(ParanoidError::from(error)),
			Err(V1DetectError::ActiveV10SourceData) => Err(ParanoidError::precondition_failed(
				"v1 installation still holds unmigrated data in 0.0.0-pre.10 tables",
			)),
			Err(V1DetectError::InvalidControl(message)) => {
				Err(ParanoidError::invalid_state(message))
			}
		};
	}

	Ok(None)
}

async fn read_v1_core_entries(
	tx: &mut Tx<'_, impl AccessMode>,
	v1_layout: &V1LegacyLayout,
	out: &mut BTreeMap<(String, String), LegacyComponentSchemaEntry>,
) -> Result<(), ParanoidError> {
	let sql = audited_sql!(
		"SELECT key, body \
		 FROM {table} \
		 WHERE namespace OPERATOR(pg_catalog.=) $1 \
		   AND body IS NOT NULL \
		 ORDER BY key",
		table = &v1_layout.core,
	);
	let rows: Vec<(Bytea, Bytea)> = tx
		.fetch_all_as(
			c::DB_UPGRADE_EXPORT_LEGACY_COMPONENT_SCHEMAS_LABEL,
			owned_portable_query(sql).bind_validated(c::V1_NAMESPACE_COMPONENT_SCHEMAS),
		)
		.await?;
	for (Bytea(key), Bytea(body)) in rows {
		let (component, instance_key) =
			decode_component_ledger_key(&key).map_err(ParanoidError::invalid_state)?;
		let (version, fingerprint) =
			decode_component_ledger_body(&body).map_err(ParanoidError::invalid_state)?;
		out.insert(
			(component.clone(), instance_key.clone()),
			LegacyComponentSchemaEntry {
				component,
				instance_key,
				version,
				fingerprint,
			},
		);
	}
	Ok(())
}

async fn read_retired_v10_entries(
	tx: &mut Tx<'_, impl AccessMode>,
	table: &PgQualifiedTableName,
	source: &RetiredV10Source,
	out: &mut BTreeMap<(String, String), LegacyComponentSchemaEntry>,
) -> Result<(), ParanoidError> {
	if relation_exists(tx, table).await? {
		let rows: Vec<(String, String, i32, String)> = tx
			.fetch_all_as(
				c::DB_UPGRADE_EXPORT_LEGACY_COMPONENT_SCHEMAS_LABEL,
				v10_registrations(table, source, LedgerQuery::Export),
			)
			.await?;
		for (component, instance_key, version, fingerprint) in rows {
			if component.is_empty() || instance_key.is_empty() || fingerprint.is_empty() {
				return Err(ParanoidError::invalid_state(
					"retired 0.0.0-pre.10 schema_ledger row contains an empty text field",
				));
			}
			if version <= 0 {
				return Err(ParanoidError::invalid_state(format!(
					"retired 0.0.0-pre.10 schema_ledger version must be positive, got {version}"
				)));
			}
			out.entry((component.clone(), instance_key.clone()))
				.or_insert(LegacyComponentSchemaEntry {
					component,
					instance_key,
					version,
					fingerprint,
				});
		}
	}
	Ok(())
}
