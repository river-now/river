//! Settle abandoned grants and retire policy history in bounded windows.
//! An old version remains necessary even to a bucket that predates it.

use std::num::NonZeroU32;

use crate::db::PgRow;

use super::activity::{Circuit, StoredActivity};
use super::policy::{StoredPolicy, invalid_activity};
use crate::ParanoidError;
use crate::contract::constants as c;
use crate::db::bytea::Bytea;
use crate::db::{Tx, Write, owned_portable_query};
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::PgLayout;

#[derive(Clone)]
pub(crate) enum GatePosition {
	Settlements(Option<(Vec<u8>, Vec<u8>)>),
	PolicyAfter(String, i64),
	WithinPolicy {
		group: String,
		generation: i64,
		key: Vec<u8>,
	},
}

pub(crate) struct GateWindow {
	pub examined: u32,
	pub deleted: u32,
	pub next: Option<GatePosition>,
}

pub(crate) async fn reclaim(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	position: &GatePosition,
	limit: NonZeroU32,
) -> Result<GateWindow, ParanoidError> {
	match position {
		GatePosition::Settlements(after) => settlements(tx, layout, after.as_ref(), limit).await,
		GatePosition::PolicyAfter(group, generation) => {
			retire(tx, layout, group, *generation, None, limit).await
		}
		GatePosition::WithinPolicy {
			group,
			generation,
			key,
		} => retire(tx, layout, group, *generation, Some(key), limit).await,
	}
}

async fn settlements(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	after: Option<&(Vec<u8>, Vec<u8>)>,
	limit: NonZeroU32,
) -> Result<GateWindow, ParanoidError> {
	// Registration removal, not a time estimate, establishes abandonment.
	// The settlement itself can be consumed just once, even after readmission.
	let sql = audited_sql!(
		"WITH candidates AS MATERIALIZED (SELECT bucket_key,token_hash FROM {pending} \
		 WHERE (bucket_key,token_hash) OPERATOR(pg_catalog.>) ($1,$2) ORDER BY bucket_key,token_hash LIMIT $3), \
		 locked AS MATERIALIZED (SELECT s.bucket_key,s.token_hash,s.format_version FROM candidates c CROSS JOIN LATERAL \
		   (SELECT * FROM {pending} p WHERE p.bucket_key OPERATOR(pg_catalog.=) c.bucket_key AND p.token_hash OPERATOR(pg_catalog.=) c.token_hash \
		    AND NOT EXISTS (SELECT 1 FROM {instances} i WHERE i.instance_id OPERATOR(pg_catalog.=) p.instance_id) \
		    FOR UPDATE OF p SKIP LOCKED) s), \
		 bad AS (SELECT format_version FROM locked WHERE format_version OPERATOR(pg_catalog.<) 1 OR format_version OPERATOR(pg_catalog.>) {max_format} LIMIT 1), \
		 removed AS (DELETE FROM {pending} p USING locked l WHERE p.bucket_key OPERATOR(pg_catalog.=) l.bucket_key \
		    AND p.token_hash OPERATOR(pg_catalog.=) l.token_hash AND NOT EXISTS (SELECT 1 FROM bad) RETURNING 1) \
		 SELECT (SELECT pg_catalog.count(*) FROM candidates),(SELECT pg_catalog.count(*) FROM removed), \
		    (SELECT format_version FROM bad), tail.bucket_key,tail.token_hash \
		 FROM (SELECT 1) n LEFT JOIN (SELECT * FROM candidates ORDER BY bucket_key DESC,token_hash DESC LIMIT 1) tail ON TRUE",
		pending = &layout.gate_settlements,
		instances = &layout.instances,
		max_format = &c::MAX_SUPPORTED_FORMAT_VERSION,
	);
	let (key, token) = after.map_or((&[][..], &[][..]), |(key, token)| {
		(key.as_slice(), token.as_slice())
	});
	let (examined, deleted, bad, last_key, last_token): (
		i64,
		i64,
		Option<i16>,
		Option<Bytea>,
		Option<Bytea>,
	) = tx
		.fetch_one_as(
			c::CLEANUP_LABEL,
			owned_portable_query(sql)
				.bind_validated(key)
				.bind_validated(token)
				.bind_validated(i64::from(limit.get())),
		)
		.await?;
	if let Some(format) = bad {
		check_row_format_version(format)?
	}
	let next = if examined == i64::from(limit.get()) {
		GatePosition::Settlements(Some((
			last_key.ok_or_else(invalid_activity)?.0,
			last_token.ok_or_else(invalid_activity)?.0,
		)))
	} else {
		GatePosition::PolicyAfter(String::new(), 0)
	};
	Ok(GateWindow {
		examined: examined as u32,
		deleted: deleted as u32,
		next: Some(next),
	})
}

struct Candidate {
	key: Vec<u8>,
	stored: Option<StoredActivity>,
}

impl crate::db::FromRow for Candidate {
	fn from_row(row: &PgRow) -> Result<Self, crate::db::DriverError> {
		Ok(Self {
			key: row.try_get::<Bytea, _>(0)?.0,
			stored: row
				.try_get::<Option<i16>, _>(2)?
				.map(|_| StoredActivity::read(row, 1))
				.transpose()?,
		})
	}
}

struct Transition {
	name: String,
	source: StoredPolicy,
	successor: StoredPolicy,
}

impl crate::db::FromRow for Transition {
	fn from_row(row: &PgRow) -> Result<Self, crate::db::DriverError> {
		Ok(Self {
			name: row.try_get(0)?,
			source: StoredPolicy::read(row, 1)?,
			successor: StoredPolicy::read(row, 1 + StoredPolicy::WIDTH)?,
		})
	}
}

async fn retire(
	tx: &mut Tx<'_, Write>,
	layout: &PgLayout,
	group: &str,
	generation: i64,
	after: Option<&[u8]>,
	limit: NonZeroU32,
) -> Result<GateWindow, ParanoidError> {
	let label = c::CLEANUP_LABEL;
	// Only the immediate successor is needed. Even a long sequence of missed
	// changes costs at most one transition per candidate per cleanup step.
	let sql = audited_sql!(
		"WITH stale AS MATERIALIZED (SELECT * FROM {policies} WHERE superseded_at IS NOT NULL \
		 AND (group_name,generation) OPERATOR(pg_catalog.>=) ($1::pg_catalog.text COLLATE pg_catalog.\"C\",$2) \
		 AND ($3 OR (group_name,generation) OPERATOR(pg_catalog.>) ($1::pg_catalog.text COLLATE pg_catalog.\"C\",$2)) \
		 ORDER BY group_name,generation LIMIT 1) \
		 SELECT p.group_name,p.format_version,p.kind,p.generation,p.activated_at,p.capacity,p.tokens_per_interval,p.interval_nanos, \
		 p.concurrency_capacity,p.concurrency_max_hold_micros,p.circuit_failure_threshold,p.circuit_open_duration_micros,p.circuit_probe_max_hold_micros,p.circuit_probe_heartbeat_nanos,p.circuit_probe_failure_limit, \
		 n.format_version,n.kind,n.generation,n.activated_at,n.capacity,n.tokens_per_interval,n.interval_nanos, \
		 n.concurrency_capacity,n.concurrency_max_hold_micros,n.circuit_failure_threshold,n.circuit_open_duration_micros,n.circuit_probe_max_hold_micros,n.circuit_probe_heartbeat_nanos,n.circuit_probe_failure_limit \
		 FROM stale p CROSS JOIN LATERAL (SELECT * FROM {policies} v WHERE v.group_name OPERATOR(pg_catalog.=) p.group_name \
		 AND v.generation OPERATOR(pg_catalog.>) p.generation ORDER BY v.generation LIMIT 1) n",
		policies = &layout.gate_policies,
	);
	let Some(pair) = tx
		.fetch_optional_as::<Transition>(
			label,
			owned_portable_query(sql)
				.bind_validated(group)
				.bind_validated(generation)
				.bind_validated(after.is_some()),
		)
		.await?
	else {
		return Ok(GateWindow {
			examined: 0,
			deleted: 0,
			next: None,
		});
	};
	let old = pair.source.decode()?;
	let next = pair.successor.decode()?;
	let lower = if group == pair.name && generation == old.generation {
		after
	} else {
		None
	};
	let group = pair.name;
	let candidates = audited_sql!(
		"WITH candidates AS MATERIALIZED (SELECT bucket_key FROM {activity} \
		  WHERE group_name OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" AND generation OPERATOR(pg_catalog.=) $2 \
		    AND ($3::pg_catalog.bytea IS NULL OR bucket_key OPERATOR(pg_catalog.>) $3) ORDER BY bucket_key LIMIT $4) \
		 SELECT c.bucket_key,b.group_name,b.format_version,b.generation,b.credit_units,b.refilled_at,b.expires_at,b.circuit_state,b.circuit_epoch,b.consecutive_failures, \
		 b.opened_at,b.probe_holder_id,b.probe_token_hash,b.probe_expires_at,b.imported_capacity,b.imported_refill,b.imported_interval_nanos,b.imported_slots \
		 FROM candidates c LEFT JOIN LATERAL (SELECT * FROM {activity} a WHERE a.group_name OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		   AND a.generation OPERATOR(pg_catalog.=) $2 AND a.bucket_key OPERATOR(pg_catalog.=) c.bucket_key AND a.expires_at IS NOT NULL FOR UPDATE SKIP LOCKED) b ON TRUE \
		 ORDER BY c.bucket_key",
		activity = &layout.gate_activity,
	);
	let rows = tx
		.fetch_all_as::<Candidate>(
			label,
			owned_portable_query(candidates)
				.bind_validated(group.as_str())
				.bind_validated(old.generation)
				.bind_validated(lower)
				.bind_validated(i64::from(limit.get())),
		)
		.await?;
	let examined = rows.len() as u32;
	let mut keys = vec![];
	let mut credits = vec![];
	let mut refills = vec![];
	let mut expiries = vec![];
	let mut openings = vec![];
	let last = rows.last().map(|row| row.key.clone());
	for row in rows {
		let Some(stored) = row.stored else { continue };
		let state = stored.resolve(&group, &[old, next], next.activated)?;
		keys.push(row.key);
		if let Some(bucket) = state.balance {
			credits.push(bucket.credit_units.to_vec());
			refills.push(bucket.refilled_at);
			expiries.push(bucket.expires_at);
		}
		openings.push(if let Circuit::Open { opened_at, .. } = state.circuit {
			Some(opened_at)
		} else {
			None
		});
	}
	if !keys.is_empty() {
		let update = audited_sql!(
			"UPDATE {activity} a SET generation=$3,format_version={format}, \
			  credit_units=i.credit,refilled_at=i.refill,expires_at=COALESCE(i.expiry,a.expires_at), \
			  circuit_state=CASE WHEN i.opened IS NULL THEN a.circuit_state ELSE {open} END, \
			  circuit_epoch=CASE WHEN i.opened IS NULL THEN a.circuit_epoch END,opened_at=COALESCE(i.opened,a.opened_at) \
			 FROM ROWS FROM (pg_catalog.unnest($4::pg_catalog.bytea[]),pg_catalog.unnest($5::pg_catalog.bytea[]), \
			     pg_catalog.unnest($6::pg_catalog.int8[]),pg_catalog.unnest($7::pg_catalog.int8[]),pg_catalog.unnest($8::pg_catalog.int8[])) i(k,credit,refill,expiry,opened) \
			 WHERE a.group_name OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" AND a.generation OPERATOR(pg_catalog.=) $2 \
			  AND a.bucket_key OPERATOR(pg_catalog.=) i.k",
			activity = &layout.gate_activity,
			format = &write_format_version(),
			open = &c::THROTTLER_CIRCUIT_OPEN,
		);
		tx.exec(
			label,
			owned_portable_query(update)
				.bind_validated(group.as_str())
				.bind_validated(old.generation)
				.bind_validated(next.generation)
				.bind_validated(keys)
				.bind_validated(credits)
				.bind_validated(refills)
				.bind_validated(expiries)
				.bind_validated(openings),
		)
		.await?;
	}
	if examined == limit.get() {
		return Ok(GateWindow {
			examined,
			deleted: 0,
			next: Some(GatePosition::WithinPolicy {
				group,
				generation: old.generation,
				key: last.ok_or_else(invalid_activity)?,
			}),
		});
	}
	// Activations waited for every writer using the old policy. No later
	// admission can create an old bucket. Earlier generations can still need
	// this transition, even if none of its own keys remain.
	let remove = audited_sql!(
		"WITH target AS MATERIALIZED (SELECT generation FROM {policies} p WHERE p.group_name OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 AND p.generation OPERATOR(pg_catalog.=) $2 AND p.superseded_at IS NOT NULL \
		 AND NOT EXISTS (SELECT 1 FROM {activity} b WHERE b.group_name OPERATOR(pg_catalog.=) p.group_name AND b.generation OPERATOR(pg_catalog.<=) p.generation) \
		 FOR UPDATE SKIP LOCKED) DELETE FROM {policies} p USING target t WHERE p.group_name OPERATOR(pg_catalog.=) $1::pg_catalog.text COLLATE pg_catalog.\"C\" \
		 AND p.generation OPERATOR(pg_catalog.=) t.generation",
		policies = &layout.gate_policies,
		activity = &layout.gate_activity,
	);
	let deleted = tx
		.exec(
			label,
			owned_portable_query(remove)
				.bind_validated(group.as_str())
				.bind_validated(old.generation),
		)
		.await?
		.rows_affected() as u32;
	Ok(GateWindow {
		examined: examined + 1,
		deleted,
		next: Some(GatePosition::PolicyAfter(group, old.generation)),
	})
}
