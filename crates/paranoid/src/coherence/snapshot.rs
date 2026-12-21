//! A checkpoint identifies the transactions that a snapshot can see. When
//! a writer commits after that snapshot, its ID is either in the snapshot's
//! in-flight set or at least as large as its exclusive upper bound.

use super::keys::decode_changes;
use super::storage::{RETENTION_MICROS, Storage};
use crate::ParanoidError;
use crate::contract::constants as c;
use crate::db::audited_sql::PgClockMicrosSql;
use crate::db::bytea::Bytea;
use crate::db::{Database, Read, owned_portable_query};
use crate::installation::context::RuntimeContext;
use primitives_rs::coherence::{CheckpointRead, DependencyKey};
use primitives_rs::id::time_sortable::SortableId;
use std::collections::{BTreeMap, BTreeSet};

use crate::contract::constants::COHERENCE_EVENT_LIMIT;

pub(super) struct Checkpoint {
	installation: SortableId,
	pub(super) snapshot: Snapshot,
	pub(super) source_micros: i64,
}

pub(super) struct Snapshot {
	text: String,
	lower: u64,
	upper: u64,
	in_flight: Vec<u64>,
}

impl Snapshot {
	fn parse(text: String) -> Option<Self> {
		if !text
			.bytes()
			.all(|c| c.is_ascii_digit() || matches!(c, b':' | b','))
		{
			return None;
		}
		let mut fields = text.splitn(3, ':');
		let lower = fields.next()?.parse::<u64>().ok()?;
		let upper = fields.next()?.parse::<u64>().ok()?;
		if lower < 3 || lower > upper {
			return None;
		}
		let transactions = fields.next()?;
		let mut in_flight = Vec::new();
		if !transactions.is_empty() {
			for field in transactions.split(',') {
				let xid = field.parse::<u64>().ok()?;
				if !(lower..upper).contains(&xid)
					|| in_flight.last().is_some_and(|last| *last >= xid)
				{
					return None;
				}
				in_flight.push(xid);
			}
		}
		Some(Self {
			text,
			lower,
			upper,
			in_flight,
		})
	}

	/// Check that every transaction visible in the earlier snapshot remains
	/// visible. An unrelated pending writer need not delay pruning.
	fn covers(&self, earlier: &Self) -> bool {
		self.upper >= earlier.upper
			&& self
				.in_flight
				.iter()
				.all(|xid| *xid >= earlier.upper || earlier.in_flight.binary_search(xid).is_ok())
	}

	fn sees(&self, writer: u64) -> bool {
		writer < self.upper && self.in_flight.binary_search(&writer).is_err()
	}

	// PostgreSQL omits the current transaction from its own snapshot. A
	// validating worker can already have a low XID from locking the row and
	// can still make writes after this statement. A future proof must revisit it.
	fn exclude_owner(&mut self, owner: u64) {
		if owner < self.upper
			&& let Err(position) = self.in_flight.binary_search(&owner)
		{
			self.in_flight.insert(position, owner);
			self.lower = self.lower.min(owner);
			self.text = format!(
				"{}:{}:{}",
				self.lower,
				self.upper,
				self.in_flight
					.iter()
					.map(u64::to_string)
					.collect::<Vec<_>>()
					.join(",")
			);
		}
	}
}

impl Checkpoint {
	pub(super) fn covered_by(&self, bytes: &[u8]) -> bool {
		Self::decode(bytes, self.installation)
			.is_some_and(|later| later.snapshot.covers(&self.snapshot))
	}

	pub(super) fn fresh_at(&self, source_micros: i64) -> bool {
		(0..(2 * RETENTION_MICROS)).contains(&source_micros.saturating_sub(self.source_micros))
	}

	pub(super) fn encode(&self) -> Vec<u8> {
		[
			&c::COHERENCE_VERSION.to_be_bytes()[..],
			self.installation.as_bytes(),
			&self.source_micros.to_be_bytes(),
			self.snapshot.text.as_bytes(),
		]
		.concat()
	}

	pub(super) fn decode(bytes: &[u8], installation: SortableId) -> Option<Self> {
		let snapshot = bytes
			.strip_prefix(&c::COHERENCE_VERSION.to_be_bytes())?
			.strip_prefix(installation.as_bytes())?;
		let (source_micros_bytes, snapshot) = snapshot.split_at_checked(size_of::<i64>())?;
		Some(Self {
			installation,
			snapshot: Snapshot::parse(str::from_utf8(snapshot).ok()?.to_owned())?,
			source_micros: i64::from_be_bytes(source_micros_bytes.try_into().ok()?),
		})
	}
}

pub(super) type Changes = BTreeSet<DependencyKey>;

type SnapshotRow = (
	String,
	String,
	String,
	i64,
	Vec<i32>,
	Vec<Bytea>,
	bool,
	Option<String>,
);

pub(super) enum ChangeStatus {
	Unchanged,
	Changed,
	Unavailable,
}

pub(super) struct Observation {
	pub(super) checkpoint: Checkpoint,
	// A gap or an event count above the limit prevents validation of that snapshot.
	pub(super) changes: Vec<Option<Changes>>,
}

impl Observation {
	pub(super) fn status(
		&self,
		index: usize,
		earlier: &Checkpoint,
		keys: &[DependencyKey],
		expires_at_source_micros: Option<i64>,
	) -> ChangeStatus {
		let source_micros = self.checkpoint.source_micros;
		let Some(delta) = &self.changes[index] else {
			return ChangeStatus::Unavailable;
		};
		if !earlier.fresh_at(source_micros)
			|| expires_at_source_micros.is_some_and(|expiry_micros| source_micros >= expiry_micros)
		{
			ChangeStatus::Unavailable
		} else if keys.iter().any(|key| delta.contains(key)) {
			ChangeStatus::Changed
		} else {
			ChangeStatus::Unchanged
		}
	}
}

impl Storage {
	/// Read the clock, retention floor, current snapshot, and every delta in
	/// a single statement. Each branch can use the index on `writer`. Empty
	/// input establishes the initial snapshot without scanning old events.
	pub(super) async fn observe(
		&self,
		ctx: &RuntimeContext,
		database: impl Database<Read>,
		starts: &[&Snapshot],
	) -> Result<Observation, ParanoidError> {
		let snapshots: Vec<_> = starts.iter().map(|start| start.text.clone()).collect();
		let event_limit = i32::try_from(COHERENCE_EVENT_LIMIT + 1).expect("bounded event limit");
		// Bound the scan independently for every distinct snapshot. Only tuple
		// identifiers repeat. Committed changes since successive checkpoints
		// form nested sets, so their union fits in the largest complete delta.
		// The outer bound also protects against inconsistent supplied evidence.
		let query = audited_sql!(
			"WITH status AS MATERIALIZED (SELECT retained_from, retained_writer FROM {state} \
			  WHERE version OPERATOR(pg_catalog.=) {version}), \
			 starts AS MATERIALIZED (SELECT s::pg_catalog.pg_snapshot AS prior, ord::pg_catalog.int4 AS position \
			  FROM pg_catalog.unnest($1::pg_catalog.text[]) WITH ORDINALITY AS input(s, ord)), \
			 deltas AS MATERIALIZED (SELECT position, ARRAY(\
			    SELECT ctid FROM {events} WHERE writer OPERATOR(pg_catalog.>=) pg_catalog.pg_snapshot_xmax(starts.prior) \
			    UNION ALL \
			    SELECT ctid FROM {events} WHERE writer OPERATOR(pg_catalog.=) ANY(ARRAY(SELECT pg_catalog.pg_snapshot_xip(starts.prior))) \
			    LIMIT {limit}) AS ids FROM starts CROSS JOIN status \
			   WHERE pg_catalog.pg_snapshot_xmax(prior) OPERATOR(pg_catalog.>=) pg_catalog.pg_snapshot_xmax(retained_from)), \
			 complete AS MATERIALIZED (SELECT position, ids FROM deltas WHERE pg_catalog.cardinality(ids) OPERATOR(pg_catalog.<) {limit}) \
			 SELECT pg_catalog.pg_current_snapshot()::pg_catalog.text, retained_from::pg_catalog.text, retained_writer::pg_catalog.text, {clock}, \
			  ARRAY(SELECT position FROM complete), \
			  ARRAY(SELECT pg_catalog.xid8send(writer) OPERATOR(pg_catalog.||) payload FROM {events} \
			   WHERE ctid OPERATOR(pg_catalog.=) ANY(ARRAY(SELECT pg_catalog.unnest(ids) FROM complete)) LIMIT {limit}), \
			  {in_recovery}, pg_catalog.pg_current_xact_id_if_assigned()::pg_catalog.text FROM status",
			in_recovery = &crate::db::audited_sql::PgInRecoverySql,
			clock = &PgClockMicrosSql,
			events = &self.events,
			limit = &event_limit,
			state = &self.state,
			version = &c::COHERENCE_VERSION,
		);
		let query = owned_portable_query(query).bind_validated(snapshots);
		let label = c::COHERENCE_REFRESH_LABEL;
		let (
			current,
			retained_from,
			retained_writer,
			source_micros,
			complete,
			rows,
			in_recovery,
			owner,
		): SnapshotRow = if let Some(pool) = ctx.native_pool(&database) {
			ctx.mode
				.read_optional_native_point(&ctx.layout, pool, label, None, query)
				.await?
		} else if database.standalone_pool().is_none() {
			ctx.read(database, label, async |tx| {
				Ok(tx.fetch_optional_as(label, query).await?)
			})
			.await?
		} else {
			return Err(ParanoidError::precondition_failed(
				"coherence requires native V2 storage",
			));
		}
		.ok_or_else(|| ParanoidError::unsupported_version("missing coherence protocol"))?;
		if in_recovery {
			return Err(ParanoidError::precondition_failed(
				"coherence requires a primary database",
			));
		}
		let malformed = || ParanoidError::invalid_state("invalid coherence observation");
		let mut checkpoint = Checkpoint {
			installation: ctx.installation_id,
			snapshot: Snapshot::parse(current).ok_or_else(malformed)?,
			source_micros,
		};
		if let Some(owner) = owner {
			checkpoint
				.snapshot
				.exclude_owner(owner.parse().ok().ok_or_else(malformed)?);
		}
		let mut floor = Snapshot::parse(retained_from).ok_or_else(malformed)?;
		// The maintenance transaction itself was never eligible for removal.
		let owner = retained_writer.parse::<u64>().map_err(|_| malformed())?;
		if owner < floor.upper
			&& let Err(position) = floor.in_flight.binary_search(&owner)
		{
			floor.in_flight.insert(position, owner);
		}
		let mut changes = vec![None; starts.len()];
		if rows.len() <= COHERENCE_EVENT_LIMIT {
			for position in complete {
				let index = usize::try_from(position)
					.ok()
					.and_then(|p| p.checked_sub(1))
					.ok_or_else(malformed)?;
				let start = starts.get(index).ok_or_else(malformed)?;
				if start.covers(&floor) && checkpoint.snapshot.covers(start) {
					changes[index] = Some(Changes::new());
				}
			}
			let mut keys = Changes::new();
			for Bytea(row) in rows {
				let (writer, payload) = row
					.split_at_checked(size_of::<u64>())
					.ok_or_else(malformed)?;
				let writer = u64::from_be_bytes(writer.try_into().expect("eight bytes"));
				keys.clear();
				let decoded = decode_changes(&mut keys, payload).is_some();
				for (start, result) in starts.iter().zip(&mut changes) {
					if !start.sees(writer) {
						if decoded {
							if let Some(delta) = result {
								delta.extend(keys.iter().cloned());
							}
						} else {
							*result = None;
						}
					}
				}
			}
		}
		Ok(Observation {
			checkpoint,
			changes,
		})
	}

	pub(super) async fn validate(
		&self,
		ctx: &RuntimeContext,
		reads: &[CheckpointRead<'_>],
	) -> Vec<bool> {
		let mut valid = vec![false; reads.len()];
		let checkpoints: Vec<_> = reads
			.iter()
			.enumerate()
			.filter_map(|(index, read)| {
				Some((
					index,
					Checkpoint::decode(read.checkpoint, ctx.installation_id)?,
				))
			})
			.collect();
		if checkpoints.is_empty() {
			return valid;
		}
		let mut positions = BTreeMap::new();
		let mut starts = Vec::new();
		for (_, checkpoint) in &checkpoints {
			positions
				.entry(&checkpoint.snapshot.text)
				.or_insert_with(|| {
					starts.push(&checkpoint.snapshot);
					starts.len() - 1
				});
		}
		if let Ok(observation) = self.observe(ctx, &ctx.app_pool, &starts).await {
			for (index, checkpoint) in &checkpoints {
				let read = &reads[*index];
				valid[*index] = matches!(
					observation.status(
						positions[&checkpoint.snapshot.text],
						checkpoint,
						read.keys,
						read.expires_at_source_micros,
					),
					ChangeStatus::Unchanged
				);
			}
		}
		valid
	}
}
