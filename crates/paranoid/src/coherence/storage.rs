//! PostgreSQL stores the top-level transaction ID with each event. The
//! event and the data change become visible together at commit.

use crate::ParanoidError;
use crate::contract::constants as c;
use crate::db::audited_sql::{PgClockMicrosSql, PgFunctionBodySql, PgRegclassSql};
use crate::db::{AuditedSql, PgIdentifier, PgQualifiedTableName, Tx, Write, owned_portable_query};
use crate::installation::bootstrap_lock::acquire_transaction_lock;
use crate::installation::context::RuntimeContext;
use crate::installation::layout::relation_exists;
use crate::installation::mode::RuntimeMode;

/// A visible event survives at least one full interval. A long-running
/// transaction can cross arbitrarily many intervals before becoming visible.
pub(super) const RETENTION_MICROS: i64 = 300_000_000;

#[derive(Clone)]
pub(super) struct Storage {
	pub(super) events: PgQualifiedTableName,
	pub(super) state: PgQualifiedTableName,
	collections: PgQualifiedTableName,
	prune: PgQualifiedTableName,
	maintain: PgQualifiedTableName,
}

fn identifier(name: &str) -> PgIdentifier {
	PgIdentifier::new(name).expect("valid coherence identifier")
}

#[derive(Clone, Copy)]
enum TriggerSource {
	Records,
	Counters,
	Machines,
}

async fn lock_for_registration(
	tx: &mut Tx<'_, Write>,
	table: &PgQualifiedTableName,
) -> Result<(), ParanoidError> {
	let lock = audited_sql!(
		"LOCK TABLE {table} IN SHARE ROW EXCLUSIVE MODE NOWAIT",
		table = table
	);
	tx.exec(c::COHERENCE_ACTIVATION_LABEL, lock).await?;
	Ok(())
}

impl Storage {
	pub(super) async fn install(ctx: &RuntimeContext) -> Result<Self, ParanoidError> {
		let relation =
			|name| PgQualifiedTableName::new(ctx.layout.schema().clone(), identifier(name));
		let storage = Self {
			events: relation(c::TABLE_COHERENCE_EVENTS),
			state: relation(c::TABLE_COHERENCE_STATE),
			collections: relation(c::TABLE_COHERENCE_COLLECTIONS),
			prune: relation(c::FUNCTION_PRUNE_COHERENCE),
			maintain: relation(c::FUNCTION_MAINTAIN_COHERENCE),
		};
		let label = c::COHERENCE_INSTALL_LABEL;
		crate::db::run_transaction_write(&ctx.background_pool, label, async |tx| {
			acquire_transaction_lock(tx).await?;
			ctx.admit(tx).await?;
			if tx.storage_mode() != RuntimeMode::V2Native {
				return Err(ParanoidError::precondition_failed(
					"coherence requires native V2 storage after backfill",
				));
			}
			if relation_exists(tx, &storage.state).await? {
				storage.check_version(tx).await?;
				return Ok(());
			}
			for statement in storage.ddl() {
				tx.exec(label, statement).await?;
			}
			Ok(())
		})
		.await?;
		Ok(storage)
	}

	async fn check_version(&self, tx: &mut Tx<'_, Write>) -> Result<(), ParanoidError> {
		let statement = audited_sql!("SELECT version FROM {state}", state = &self.state,);
		let version: i16 = tx
			.fetch_one_scalar(c::COHERENCE_INSTALL_LABEL, statement)
			.await?;
		if version != c::COHERENCE_VERSION {
			return Err(ParanoidError::unsupported_version(
				"unsupported coherence storage version",
			));
		}
		Ok(())
	}

	fn ddl(&self) -> Vec<AuditedSql> {
		vec![
			audited_sql!(
				"CREATE TABLE {state} (\
					version pg_catalog.int2 PRIMARY KEY, \
					retained_from pg_catalog.pg_snapshot NOT NULL, \
					retained_writer pg_catalog.xid8 NOT NULL, \
					candidate pg_catalog.pg_snapshot NOT NULL, \
					candidate_writer pg_catalog.xid8 NOT NULL, \
					rotate_at pg_catalog.int8 NOT NULL, pruning pg_catalog.bool NOT NULL, pruned_by pg_catalog.xid8\
				)",
				state = &self.state,
			),
			audited_sql!(
				"INSERT INTO {state} SELECT {version}, pg_catalog.pg_current_snapshot(), pg_catalog.pg_current_xact_id(), \
				 pg_catalog.pg_current_snapshot(), pg_catalog.pg_current_xact_id(), {clock} OPERATOR(pg_catalog.+) {retention}, FALSE, NULL",
				state = &self.state,
				version = &c::COHERENCE_VERSION,
				clock = &PgClockMicrosSql,
				retention = &RETENTION_MICROS,
			),
			audited_sql!(
				"CREATE TABLE {collections} (domain pg_catalog.int2 NOT NULL, \
					namespace pg_catalog.bytea NOT NULL, PRIMARY KEY (domain, namespace))",
				collections = &self.collections,
			),
			audited_sql!(
				"CREATE TABLE {events} (writer pg_catalog.xid8 NOT NULL DEFAULT pg_catalog.pg_current_xact_id(), \
					payload pg_catalog.bytea NOT NULL)",
				events = &self.events,
			),
			audited_sql!(
				"CREATE INDEX {index} ON {events} (writer)",
				index = &identifier(c::INDEX_COHERENCE_WRITER),
				events = &self.events,
			),
			self.prune_function(),
			self.maintenance_function(),
		]
	}

	// PostgreSQL fires both INSERT and UPDATE statement triggers for an
	// upsert. During the same rotation interval a transaction may drain
	// only one batch, even if it issues several statements.
	fn maintenance_function(&self) -> AuditedSql {
		let body = audited_sql!(
			"BEGIN IF EXISTS (SELECT 1 FROM {state} WHERE rotate_at OPERATOR(pg_catalog.<=) {clock} \
			 OR (pruning AND pruned_by IS DISTINCT FROM pg_catalog.pg_current_xact_id_if_assigned())) \
			 AND EXISTS (SELECT 1 FROM {events} WHERE writer OPERATOR(pg_catalog.=) pg_catalog.pg_current_xact_id_if_assigned()) \
			 THEN PERFORM {prune}(); END IF; RETURN NULL; END",
			state = &self.state,
			events = &self.events,
			clock = &PgClockMicrosSql,
			prune = &self.prune,
		);
		audited_sql!(
			"CREATE FUNCTION {maintain}() RETURNS pg_catalog.trigger LANGUAGE plpgsql VOLATILE \
			 SET search_path = pg_catalog AS {body}",
			maintain = &self.maintain,
			body = &PgFunctionBodySql(&body),
		)
	}

	// Advance the retention floor before deleting events that the previous
	// candidate snapshot could see. PostgreSQL omits the transaction that
	// took the snapshot from the list of pending writers. Exclude that
	// transaction explicitly so that even repeated rotations within a long
	// transaction cannot delete its own uncommitted events. Concurrent
	// writers skip the maintenance row when another transaction locks it.
	fn prune_function(&self) -> AuditedSql {
		let body = audited_sql!(
			"DECLARE horizon pg_catalog.pg_snapshot; origin pg_catalog.xid8; removed pg_catalog.int8; \
			 BEGIN \
			  PERFORM 1 FROM {state} WHERE pruning OR rotate_at OPERATOR(pg_catalog.<=) {clock} \
			   FOR UPDATE SKIP LOCKED; \
			  IF NOT FOUND THEN RETURN FALSE; END IF; \
			  UPDATE {state} SET retained_from = candidate, retained_writer = candidate_writer, \
			   candidate = pg_catalog.pg_current_snapshot(), candidate_writer = pg_catalog.pg_current_xact_id(), \
			   rotate_at = {clock} OPERATOR(pg_catalog.+) {retention} \
			   WHERE rotate_at OPERATOR(pg_catalog.<=) {clock}; \
			  SELECT retained_from, retained_writer INTO STRICT horizon, origin FROM {state}; \
			  WITH retired AS MATERIALIZED (\
			   SELECT ctid FROM {events} WHERE writer OPERATOR(pg_catalog.<) pg_catalog.pg_snapshot_xmax(horizon) \
			   AND writer OPERATOR(pg_catalog.<>) origin \
			   AND pg_catalog.pg_visible_in_snapshot(writer, horizon) LIMIT {limit} FOR UPDATE SKIP LOCKED\
			  ) DELETE FROM {events} AS e USING retired AS r WHERE e.ctid OPERATOR(pg_catalog.=) r.ctid; \
			  GET DIAGNOSTICS removed = ROW_COUNT; \
			  UPDATE {state} SET pruning = removed OPERATOR(pg_catalog.=) {limit}, pruned_by = pg_catalog.pg_current_xact_id(); \
			  RETURN removed OPERATOR(pg_catalog.=) {limit}; \
			 END",
			state = &self.state,
			clock = &PgClockMicrosSql,
			retention = &RETENTION_MICROS,
			events = &self.events,
			limit = &c::COHERENCE_PRUNE_LIMIT,
		);
		audited_sql!(
			"CREATE FUNCTION {prune}() RETURNS pg_catalog.bool LANGUAGE plpgsql VOLATILE \
			 SET search_path = pg_catalog AS {body}",
			prune = &self.prune,
			body = &PgFunctionBodySql(&body),
		)
	}

	pub(super) async fn prune(&self, ctx: &RuntimeContext) -> Result<bool, ParanoidError> {
		crate::db::run_transaction_write(
			&ctx.background_pool,
			c::COHERENCE_PRUNE_LABEL,
			async |tx| {
				ctx.admit(tx).await?;
				let sql = audited_sql!("SELECT {prune}()", prune = &self.prune);
				Ok(tx.fetch_one_scalar(c::COHERENCE_PRUNE_LABEL, sql).await?)
			},
		)
		.await
	}

	/// Register the collection once all earlier writers have finished.
	/// A VOLATILE trigger takes a new READ COMMITTED snapshot after any
	/// wait, even if its statement started before registration committed.
	pub(super) async fn register(
		&self,
		ctx: &RuntimeContext,
		domain: i16,
		namespace: &[u8],
	) -> Result<(), ParanoidError> {
		let mut closing = ctx.lifecycle.subscribe_shutdown();
		loop {
			let error = match self.try_register(ctx, domain, namespace).await {
				Ok(()) => return Ok(()),
				Err(error) => error,
			};
			if error.rollback_error().is_some()
				|| !error.database_error().is_some_and(|failure| {
					failure.operation_label() == c::COHERENCE_ACTIVATION_LABEL
						&& failure.retry() == crate::db::RetryClassification::LockNotAvailable
				}) {
				return Err(error);
			}
			// Retry without queuing a lock that could block unrelated writers.
			tokio::select! {
				_ = closing.wait_for(|stopped| *stopped) => return Err(ParanoidError::runtime_stopped()),
				() = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
			}
		}
	}

	async fn try_register(
		&self,
		ctx: &RuntimeContext,
		domain: i16,
		namespace: &[u8],
	) -> Result<(), ParanoidError> {
		let label = c::COHERENCE_REGISTER_LABEL;
		crate::db::run_transaction_write(&ctx.background_pool, label, async |tx| {
			acquire_transaction_lock(tx).await?;
			ctx.admit(tx).await?;
			if domain == c::COHERENCE_MACHINE {
				return self.register_machine_table(ctx, tx).await;
			}
			let registered = || {
				owned_portable_query(audited_sql!(
					"SELECT EXISTS (SELECT 1 FROM {collections} WHERE domain OPERATOR(pg_catalog.=) $1 \
				 AND namespace OPERATOR(pg_catalog.=) $2)",
					collections = &self.collections,
				))
				.bind_validated(domain)
				.bind_validated(namespace)
			};
			if tx.fetch_one_scalar::<bool>(label, registered()).await? {
				return Ok(());
			}
			let counters = domain == c::COHERENCE_COUNTER;
			let (source, table) = if counters {
				(TriggerSource::Counters, &ctx.layout.counters)
			} else {
				(TriggerSource::Records, &ctx.layout.kv)
			};
			lock_for_registration(tx, table).await?;
			let first = audited_sql!(
				"SELECT NOT EXISTS (SELECT 1 FROM {collections} WHERE \
				 (domain OPERATOR(pg_catalog.=) {counter}) OPERATOR(pg_catalog.=) {counters})",
				collections = &self.collections,
				counter = &c::COHERENCE_COUNTER,
				counters = &counters,
			);
			if tx.fetch_one_scalar::<bool>(label, first).await? {
				for statement in self.trigger(ctx, source, table) {
					tx.exec(label, statement).await?;
				}
			}
			let insert = audited_sql!(
				"INSERT INTO {collections} (domain, namespace) VALUES ($1, $2)",
				collections = &self.collections,
			);
			tx.exec(
				label,
				owned_portable_query(insert)
					.bind_validated(domain)
					.bind_validated(namespace),
			)
			.await?;
			Ok(())
		})
		.await
	}

	// Earlier readers interpret every non-counter registration as evidence
	// that the records trigger exists. Keep machines out of that registry.
	// The trigger itself is the installation marker under the bootstrap lock.
	async fn register_machine_table(
		&self,
		ctx: &RuntimeContext,
		tx: &mut Tx<'_, Write>,
	) -> Result<(), ParanoidError> {
		let label = c::COHERENCE_REGISTER_LABEL;
		let table = crate::machine::machine_table(&ctx.layout);
		let query = audited_sql!(
			"SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_trigger WHERE \
			 tgrelid OPERATOR(pg_catalog.=) {table}::pg_catalog.oid \
			 AND tgname OPERATOR(pg_catalog.=) $1::pg_catalog.name \
			 AND tgenabled OPERATOR(pg_catalog.=) 'A')",
			table = &PgRegclassSql(&table),
		);
		if !tx
			.fetch_one_scalar::<bool>(
				label,
				owned_portable_query(query).bind_validated(c::TRIGGER_CAPTURE),
			)
			.await?
		{
			lock_for_registration(tx, &table).await?;
			for statement in self.trigger(ctx, TriggerSource::Machines, &table) {
				tx.exec(label, statement).await?;
			}
		}
		Ok(())
	}

	fn trigger(
		&self,
		ctx: &RuntimeContext,
		source: TriggerSource,
		table: &PgQualifiedTableName,
	) -> [AuditedSql; 5] {
		let function = PgQualifiedTableName::new(
			ctx.layout.schema().clone(),
			identifier(match source {
				TriggerSource::Counters => c::FUNCTION_CAPTURE_COUNTER,
				TriggerSource::Records => c::FUNCTION_CAPTURE_RECORD,
				TriggerSource::Machines => c::FUNCTION_CAPTURE_MACHINE,
			}),
		);
		let payload = match source {
			TriggerSource::Machines => audited_sql!(
				"IF (NEW.id IS NOT NULL AND OLD.id IS NOT NULL AND \
				  (NEW.id IS DISTINCT FROM OLD.id OR NEW.kind IS DISTINCT FROM OLD.kind)) \
				 OR pg_catalog.octet_length(COALESCE(NEW.kind, OLD.kind)) OPERATOR(pg_catalog.>) {budget} \
				 THEN payload_bytes := ''::pg_catalog.bytea; ELSE \
				 payload_bytes := pg_catalog.int2send({domain}) \
				  OPERATOR(pg_catalog.||) COALESCE(NEW.kind, OLD.kind) \
				  OPERATOR(pg_catalog.||) COALESCE(NEW.id, OLD.id); END IF;",
				domain = &c::COHERENCE_MACHINE,
				budget = &i64::try_from(super::keys::MAX_MACHINE_KIND_BYTES)
					.expect("bounded machine kind"),
			),
			TriggerSource::Counters => {
				audited_sql!(
					"IF COALESCE(NEW.domain, OLD.domain) OPERATOR(pg_catalog.<>) {domain} THEN RETURN NULL; END IF; \
				 payload_bytes := pg_catalog.int2send({counter}) OPERATOR(pg_catalog.||) \
				 pg_catalog.convert_to(COALESCE(NEW.key, OLD.key), 'UTF8');",
					domain = &c::COUNTER_DOMAIN_COUNTER,
					counter = &c::COHERENCE_COUNTER,
				)
			}
			TriggerSource::Records => {
				// PostgreSQL can store compressible keys larger than the wire
				// budget. An empty payload makes this delta unprovable without
				// rejecting a valid write or retaining an unbounded identity.
				let budget = i64::try_from(super::keys::MAX_NAMESPACE_AND_KEY_BYTES)
					.expect("bounded record key");
				audited_sql!(
					"IF NOT EXISTS (SELECT 1 FROM {collections} AS s WHERE \
				 s.domain OPERATOR(pg_catalog.=) COALESCE(NEW.domain, OLD.domain) \
				 AND s.namespace OPERATOR(pg_catalog.=) CASE WHEN COALESCE(NEW.domain, OLD.domain) OPERATOR(pg_catalog.=) \
				 ANY(ARRAY[{raw}, {document}, {encrypted_raw}, {encrypted_document}]) THEN \
				 pg_catalog.substr(COALESCE(NEW.namespace, OLD.namespace), 1, 3 \
				  OPERATOR(pg_catalog.+) (pg_catalog.get_byte(COALESCE(NEW.namespace, OLD.namespace), 1) \
				  OPERATOR(pg_catalog.*) 256) OPERATOR(pg_catalog.+) pg_catalog.get_byte(COALESCE(NEW.namespace, OLD.namespace), 2)) \
				 ELSE COALESCE(NEW.namespace, OLD.namespace) END) \
				 THEN RETURN NULL; END IF; \
				 IF pg_catalog.octet_length(COALESCE(NEW.namespace, OLD.namespace))::pg_catalog.int8 \
				  OPERATOR(pg_catalog.+) pg_catalog.octet_length(COALESCE(NEW.key, OLD.key)) \
				  OPERATOR(pg_catalog.>) {budget} THEN payload_bytes := ''::pg_catalog.bytea; ELSE \
				 payload_bytes := pg_catalog.int2send(COALESCE(NEW.domain, OLD.domain)) \
				  OPERATOR(pg_catalog.||) pg_catalog.int4send(pg_catalog.octet_length(COALESCE(NEW.namespace, OLD.namespace))) \
				  OPERATOR(pg_catalog.||) COALESCE(NEW.namespace, OLD.namespace) \
				  OPERATOR(pg_catalog.||) COALESCE(NEW.key, OLD.key); END IF;",
					collections = &self.collections,
					raw = &c::KV_DOMAIN_SCOPED_RAW,
					document = &c::KV_DOMAIN_SCOPED_DOCUMENT,
					encrypted_raw = &c::KV_DOMAIN_SCOPED_ENCRYPTED_RAW,
					encrypted_document = &c::KV_DOMAIN_SCOPED_ENCRYPTED_DOCUMENT,
					budget = &budget,
				)
			}
		};
		let mut body = crate::db::AuditedSqlBuilder::new();
		body.push_text("DECLARE payload_bytes pg_catalog.bytea; BEGIN ");
		body.push_fragment(&payload);
		body.push_fragment(&audited_sql!(
			" INSERT INTO {events} (payload) VALUES (payload_bytes); RETURN NULL; END",
			events = &self.events,
		));
		let trigger = identifier(c::TRIGGER_CAPTURE);
		let maintenance = identifier(c::TRIGGER_MAINTAIN_COHERENCE);
		[
			audited_sql!(
				"CREATE FUNCTION {function}() RETURNS pg_catalog.trigger LANGUAGE plpgsql VOLATILE \
				 SET search_path = pg_catalog AS {body}",
				function = &function,
				body = &PgFunctionBodySql(&body.finish()),
			),
			match source {
				// Every semantic checkpoint change advances revision. Lease,
				// scheduler and lossless payload maintenance preserve the view.
				TriggerSource::Machines => audited_sql!(
					"CREATE TRIGGER {trigger} AFTER INSERT OR DELETE OR UPDATE OF \
					 kind, id, behavior, revision ON {table} \
					 FOR EACH ROW EXECUTE FUNCTION {function}()",
					trigger = &trigger,
					table = table,
					function = &function,
				),
				TriggerSource::Counters | TriggerSource::Records => audited_sql!(
					"CREATE TRIGGER {trigger} AFTER INSERT OR UPDATE OR DELETE ON {table} \
					 FOR EACH ROW EXECUTE FUNCTION {function}()",
					trigger = &trigger,
					table = table,
					function = &function,
				),
			},
			audited_sql!(
				"ALTER TABLE {table} ENABLE ALWAYS TRIGGER {trigger}",
				table = table,
				trigger = &trigger,
			),
			audited_sql!(
				"CREATE TRIGGER {trigger} AFTER INSERT OR UPDATE OR DELETE ON {table} \
				 FOR EACH STATEMENT EXECUTE FUNCTION {function}()",
				trigger = &maintenance,
				table = table,
				function = &self.maintain,
			),
			audited_sql!(
				"ALTER TABLE {table} ENABLE ALWAYS TRIGGER {trigger}",
				table = table,
				trigger = &maintenance,
			),
		]
	}
}
