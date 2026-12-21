//! Serialize deliveries with the target checkpoint, never a provider call.
//! Allocate one sequence only after taking the row lock. Both inbox sources
//! share that order, independently of database clock adjustments.
use super::codec::{Binding, MAX_IDENTIFIER_BYTES, Payload};
use super::*;
use crate::db::Tx;
use crate::db::audited_sql::PgClockMicrosSql;
use crate::kv::RecordKey;
use primitives_rs::state_machine::{ChildId, Event, Wait, Wake};

enum Delivery {
	Missing,
	Duplicate,
	Conflict,
	Terminal(MachineRevision),
	Available {
		active: MachineContract,
		generation: SortableId,
		behavior: BehaviorVersion,
		revision: MachineRevision,
		earlier_input: bool,
		full: bool,
	},
}

pub(super) enum Input<'a> {
	Signal {
		key: &'a [u8],
		payload: &'a [u8],
		version: i32,
	},
	Child {
		id: SortableId,
		terminal: i16,
	},
}

impl Storage {
	// Acquire the recipient row in an earlier statement. The statement
	// snapshot then includes every preceding arrival but excludes the
	// delivery CTE's own insert. Only the first pending item may schedule
	// an inbox wake, even when a later arrival has an earlier clock reading.
	pub(super) async fn enqueue(
		&self,
		tx: &mut Tx<'_, Write>,
		kind: &[u8],
		id: SortableId,
		item: Input<'_>,
	) -> Result<(), ParanoidError> {
		let (label, key, payload, version, terminal) = match &item {
			Input::Signal {
				key,
				payload,
				version,
			} => (
				c::MACHINE_SIGNAL_LABEL,
				*key,
				Some(*payload),
				Some(*version),
				None,
			),
			Input::Child { id, terminal } => (
				c::MACHINE_CHILD_LABEL,
				id.as_bytes().as_slice(),
				None,
				None,
				Some(*terminal),
			),
		};
		let sql = audited_sql!(
			"WITH delivery AS (INSERT INTO {inbox} (kind,id,child,key,payload,signal_version,terminal,arrived_at) \
			 VALUES ($1,$2,$3,$4,$5,$6,$7,{clock}) RETURNING CASE WHEN NOT EXISTS (SELECT 1 FROM {inbox} \
			 WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 AND consumed_until IS NULL) \
			 THEN arrived_at END AS head_arrival) \
			 UPDATE {machines} SET reservations=CASE WHEN $3 THEN reservations OPERATOR(pg_catalog.-) 1 ELSE reservations END, \
			 ready=ready OR (accepts_inbox AND head_arrival IS NOT NULL AND (deadline IS NULL OR head_arrival OPERATOR(pg_catalog.<) deadline)), \
			 due_at=CASE WHEN accepts_inbox THEN LEAST(due_at,head_arrival) ELSE due_at END \
			 FROM delivery WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 AND (accepts_inbox OR $3)",
			inbox = &self.inbox,
			machines = &self.machines,
			clock = &PgClockMicrosSql,
		);
		tx.exec(
			label,
			owned_portable_query(sql)
				.bind_validated(kind)
				.bind_validated(id.as_bytes().as_slice())
				.bind_validated(terminal.is_some())
				.bind_validated(key)
				.bind_validated(payload)
				.bind_validated(version)
				.bind_validated(terminal),
		)
		.await?;
		Ok(())
	}
}

impl<M: Machine, C: Error + Send + Sync + 'static> PgMachine<M, C> {
	/// Deliver an unconditional signal to whichever incarnation owns this ID.
	/// Use [`Self::instance_signals`] to restrict delivery to an authorized
	/// incarnation, and [`Self::instance_commands`] for revision checks.
	/// Signal keys are limited to 1024 bytes for both operations.
	pub async fn signal(
		&self,
		database: impl Database<Write>,
		id: SortableId,
		key: &RecordKey,
		signal: &M::Signal,
	) -> Result<SignalDelivery, ParanoidError>
	where
		M::Signal: Eq,
	{
		self.signal_target(database, Target::current(id), key, signal)
			.await
	}

	pub(super) async fn signal_target(
		&self,
		database: impl Database<Write>,
		target: Target,
		key: &RecordKey,
		signal: &M::Signal,
	) -> Result<SignalDelivery, ParanoidError>
	where
		M::Signal: Eq,
	{
		let id = target.id;
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		let label = c::MACHINE_SIGNAL_LABEL;
		self.ctx
			.write_with_savepoint(database, label, async |tx| {
				let key = key.as_bytes();
				let (active, generation, behavior) =
					match self.prepare_delivery(tx, target, None, key, signal).await? {
						Delivery::Duplicate => return Ok(SignalDelivery::Duplicate),
						Delivery::Conflict => return Ok(SignalDelivery::Conflict),
						Delivery::Missing => return Ok(SignalDelivery::Missing),
						Delivery::Terminal(_) => return Ok(SignalDelivery::Terminal),
						Delivery::Available { full: true, .. } => return Ok(SignalDelivery::Full),
						Delivery::Available {
							active,
							generation,
							behavior,
							..
						} => (active, generation, behavior),
					};
				let binding = Binding {
					id,
					behavior,
					payload: Payload::Signal {
						generation,
						key,
						expected: None,
					},
				};
				let (payload, _) =
					self.encode(self.config.signal.codec()?, binding, &active, signal, None)?;
				let input = Input::Signal {
					key,
					payload: &payload,
					version: active.signal.as_ref().ok_or_else(invalid_row)?.version,
				};
				self.storage
					.enqueue(tx, self.kind.as_bytes(), id, input)
					.await?;
				self.track(tx);
				Ok(SignalDelivery::Accepted)
			})
			.await
	}

	/// Apply a command directly to the observed checkpoint in this transaction.
	/// Returns [`CommandDelivery::NotReady`] without enqueueing when a prior event
	/// has precedence or the machine is not accepting input. An accepted
	/// command consumes the revision and returns its replacement checkpoint
	/// in this transaction. A rollback undoes the command and receipt. A retry
	/// with the same payload, revision and key returns [`CommandDelivery::Duplicate`]
	/// while retained.
	pub async fn signal_if_current(
		&self,
		database: impl Database<Write>,
		id: SortableId,
		revision: MachineRevision,
		key: &RecordKey,
		signal: &M::Signal,
	) -> Result<CommandDelivery<M::State>, crate::TaskError<M::Error>>
	where
		M::Signal: Eq,
		M::State: PartialEq,
	{
		self.command_target(database, Target::current(id), revision, key, signal)
			.await
	}

	pub(super) async fn command_target(
		&self,
		database: impl Database<Write>,
		target: Target,
		revision: MachineRevision,
		key: &RecordKey,
		signal: &M::Signal,
	) -> Result<CommandDelivery<M::State>, crate::TaskError<M::Error>>
	where
		M::Signal: Eq,
		M::State: PartialEq,
	{
		let id = target.id;
		let _work = self.ctx.lifecycle.enter_database_work(&database)?;
		let label = c::MACHINE_SIGNAL_LABEL;
		self.ctx
			.write_with_savepoint(database, label, async |tx| {
				let key = key.as_bytes();
				let (active, generation, behavior) = match self.prepare_delivery(tx, target, Some(revision), key, signal).await? {
					Delivery::Duplicate => return Ok(CommandDelivery::Duplicate),
					Delivery::Conflict => return Ok(CommandDelivery::Conflict),
					Delivery::Missing => return Ok(CommandDelivery::Missing),
					Delivery::Terminal(current) | Delivery::Available { revision: current, .. }
						if current != revision => return Ok(CommandDelivery::Stale),
					Delivery::Terminal(_) => return Ok(CommandDelivery::Terminal),
					Delivery::Available { earlier_input: true, .. } => return Ok(CommandDelivery::NotReady),
					Delivery::Available { full: true, .. } => return Ok(CommandDelivery::Full),
					Delivery::Available {
						active,
						generation,
						behavior,
						..
					} => (active, generation, behavior),
				};
				let binding = Binding {
					id,
					behavior,
					payload: Payload::Signal {
						generation,
						key,
						expected: Some(revision),
					},
				};
				let (payload, signal) = self.encode(self.config.signal.codec()?, binding, &active, signal, None)?;
				let sql = audited_sql!(
					"WITH arrival AS MATERIALIZED (SELECT {clock} AS now_micros), \
				 receipt AS (INSERT INTO {inbox} (kind,id,child,key,payload,signal_version,expected_revision,arrived_at,consumed_until) \
				 SELECT kind,id,FALSE,$3,$4,$5,$6,now_micros,now_micros OPERATOR(pg_catalog.+) receipt_micros \
				 FROM {machines} CROSS JOIN arrival WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 \
				 AND accepts_inbox AND (deadline IS NULL OR deadline OPERATOR(pg_catalog.>) now_micros) RETURNING kind,id) \
				 SELECT checkpoint,state_version,wait_generation FROM {machines} m JOIN receipt r ON \
				 m.kind OPERATOR(pg_catalog.=) r.kind AND m.id OPERATOR(pg_catalog.=) r.id",
					machines = &self.storage.machines,
					inbox = &self.storage.inbox,
					clock = &PgClockMicrosSql,
				);
				let Some((Bytea(bytes), version, wait_generation)) = tx
					.fetch_optional_as::<(Bytea, i32,Option<Bytea>)>(
						label,
						owned_portable_query(sql)
							.bind_validated(self.kind.as_bytes())
							.bind_validated(id.as_bytes().as_slice())
							.bind_validated(key)
							.bind_validated(payload.as_slice())
							.bind_validated(active.signal.as_ref().ok_or_else(invalid_row)?.version)
							.bind_validated(revision.0.as_bytes().as_slice()),
					)
					.await?
				else {
					return Ok(CommandDelivery::NotReady);
				};
				let snapshot = self.decode_snapshot(id, revision, i64::from(behavior.0.get()), version, &bytes)?;
				let locked = worker::Locked {
					id,
					generation,
					snapshot,
					outstanding_attempt_id: None,
					max_checkpoint_bytes: None,
					wait_generation:wait_generation.map(|Bytea(bytes)|stored_id(&bytes)).transpose()?,
				};
				let next = self.transition(tx, &active, &locked, Event::Signal(signal)).await?;
				Ok(CommandDelivery::Accepted(next))
			})
			.await
	}

	async fn prepare_delivery(
		&self,
		tx: &mut Tx<'_, Write>,
		target: Target,
		expected: Option<MachineRevision>,
		key: &[u8],
		signal: &M::Signal,
	) -> Result<Delivery, ParanoidError>
	where
		M::Signal: Eq,
	{
		if key.len() > MAX_IDENTIFIER_BYTES {
			return Err(ParanoidError::invalid_input(
				"key",
				"signal key exceeds the key size bound",
			));
		}
		let label = c::MACHINE_SIGNAL_LABEL;
		let kind = self.kind.as_bytes();
		let id = target.id;
		let id_bytes = id.as_bytes().as_slice();
		let storage = &self.storage;
		let active = self.admit(tx).await?;
		let sql = audited_sql!(
			"SELECT behavior,generation,revision,retention_due_at IS NOT NULL,capacity,receipt_capacity \
				 FROM {machines} WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 \
				 AND ($3::pg_catalog.bytea IS NULL OR generation OPERATOR(pg_catalog.=) $3) FOR UPDATE",
			machines = &storage.machines,
		);
		let Some((behavior, Bytea(generation), revision, terminal, available, receipt_capacity)) =
			tx.fetch_optional_as::<(i64, Bytea, Bytea, bool, i64, i64)>(
				label,
				owned_portable_query(sql)
					.bind_validated(kind)
					.bind_validated(id_bytes)
					.bind_validated(
						target
							.generation
							.as_ref()
							.map(|generation| generation.as_bytes().as_slice()),
					),
			)
			.await?
		else {
			return Ok(Delivery::Missing);
		};
		let behavior = behavior_version(behavior)?;
		let generation = stored_id(&generation)?;
		self.behavior(behavior)?;
		let sql = audited_sql!(
			"DELETE FROM {inbox} WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 \
				 AND consumed_until OPERATOR(pg_catalog.<=) {clock}",
			inbox = &storage.inbox,
			clock = &PgClockMicrosSql,
		);
		tx.exec(
			label,
			owned_portable_query(sql)
				.bind_validated(kind)
				.bind_validated(id_bytes),
		)
		.await?;
		let sql = audited_sql!(
			"SELECT signal_version,payload,expected_revision FROM {inbox} \
				 WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 AND NOT child AND key OPERATOR(pg_catalog.=) $3",
			inbox = &storage.inbox,
		);
		let binding = || Binding {
			id,
			behavior,
			payload: Payload::Signal {
				generation,
				key,
				expected,
			},
		};
		let expected_bytes = expected
			.as_ref()
			.map(|revision| revision.0.as_bytes().as_slice());
		if let Some((version, Bytea(bytes), previous)) = tx
			.fetch_optional_as::<(i32, Bytea, Option<Bytea>)>(
				label,
				owned_portable_query(sql)
					.bind_validated(kind)
					.bind_validated(id_bytes)
					.bind_validated(key),
			)
			.await?
		{
			let matches = previous.as_ref().map(|value| value.0.as_slice()) == expected_bytes
				&& self.decode(self.config.signal.codec()?, binding(), version, &bytes)? == *signal;
			return Ok(if matches {
				Delivery::Duplicate
			} else {
				Delivery::Conflict
			});
		}
		let revision = MachineRevision::from_stored(revision)?;
		if terminal {
			return Ok(Delivery::Terminal(revision));
		}
		let sql = audited_sql!(
			"SELECT pg_catalog.count(*) FILTER (WHERE consumed_until IS NULL AND NOT child), pg_catalog.count(*) FILTER (WHERE NOT child), pg_catalog.count(*) FILTER (WHERE child) \
				 FROM {inbox} WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2",
			inbox = &storage.inbox,
		);
		let (pending, receipts, children) = tx
			.fetch_one_as::<(i64, i64, i64)>(
				label,
				owned_portable_query(sql)
					.bind_validated(kind)
					.bind_validated(id_bytes),
			)
			.await?;
		Ok(Delivery::Available {
			active,
			generation,
			behavior,
			revision,
			earlier_input: pending != 0 || children != 0,
			full: pending >= available || receipts >= receipt_capacity,
		})
	}

	pub(super) async fn wake_if_eligible(
		&self,
		tx: &mut Tx<'_, Write>,
		locked: &worker::Locked<M::State>,
		wait: Wait,
		cutoff_micros: i64,
	) -> Result<Option<Event<M::Signal, M::Outcome>>, ParanoidError> {
		let label = c::MACHINE_RUN_LABEL;
		let id = locked.id;
		let behavior = locked.snapshot.behavior_version;
		let generation = locked.generation;
		let kind = self.kind.as_bytes();
		let id_bytes = id.as_bytes().as_slice();
		let sql = audited_sql!(
			"SELECT seq,arrived_at,key,signal_version,payload,expected_revision,terminal \
			 FROM {inbox} WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 \
			 AND consumed_until IS NULL ORDER BY seq LIMIT 1",
			inbox = &self.storage.inbox,
		);
		let head = tx
			.fetch_optional_as::<(
				i64,
				i64,
				Bytea,
				Option<i32>,
				Option<Bytea>,
				Option<Bytea>,
				Option<i16>,
			)>(
				label,
				owned_portable_query(sql)
					.bind_validated(kind)
					.bind_validated(id_bytes),
			)
			.await?;
		// Use the same database observation that selected this due row.
		// A clock adjustment between statements cannot undo that decision.
		match wait.wake(head.as_ref().map(|row| row.1), cutoff_micros) {
			None => return Ok(None),
			Some(Wake::Deadline) => return Ok(Some(Event::Deadline)),
			Some(Wake::Inbox) => {}
		}
		let (seq, _, Bytea(key), version, payload, expected, terminal) =
			head.ok_or_else(invalid_row)?;
		let (event, sql) = match (terminal, version, payload) {
			(Some(terminal), None, None) => (
				Event::ChildCompleted {
					child_id: ChildId(stored_id(&key)?.into_bytes()),
					terminal: children::terminal(terminal)?,
				},
				audited_sql!(
					"DELETE FROM {inbox} WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 AND seq OPERATOR(pg_catalog.=) $3",
					inbox = &self.storage.inbox
				),
			),
			(None, Some(version), Some(Bytea(bytes))) => {
				let expected = expected.map(MachineRevision::from_stored).transpose()?;
				let binding = Binding {
					id,
					behavior,
					payload: Payload::Signal {
						generation,
						key: &key,
						expected,
					},
				};
				let signal = self.decode(self.config.signal.codec()?, binding, version, &bytes)?;
				(
					Event::Signal(signal),
					audited_sql!(
						"UPDATE {inbox} AS i SET consumed_until={clock} OPERATOR(pg_catalog.+) m.receipt_micros \
					 FROM {machines} AS m WHERE i.kind OPERATOR(pg_catalog.=) $1 AND i.id OPERATOR(pg_catalog.=) $2 \
					 AND i.seq OPERATOR(pg_catalog.=) $3 AND m.kind OPERATOR(pg_catalog.=) i.kind AND m.id OPERATOR(pg_catalog.=) i.id",
						inbox = &self.storage.inbox,
						machines = &self.storage.machines,
						clock = &PgClockMicrosSql
					),
				)
			}
			_ => return Err(invalid_row()),
		};
		tx.exec(
			label,
			owned_portable_query(sql)
				.bind_validated(kind)
				.bind_validated(id_bytes)
				.bind_validated(seq),
		)
		.await?;
		Ok(Some(event))
	}
}
