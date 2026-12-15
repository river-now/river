//! Isolated `0.0.1-pre.14` (v1) wire codecs, framed key encoders/decoders, lease key translators,
//! and projection-field encoders.
//!
//! Every JSON schema name, envelope version, field name, and binary framing rule in this module
//! matches published `paranoid 0.0.1-pre.14` verbatim.

use std::borrow::Cow;
use std::time::Duration;

use primitives_rs::bytes::append_length_prefixed;
use primitives_rs::encoding::binary_to_text::{ByteEncoding, DecodeOptions};
use primitives_rs::encoding::decimal::parse_canonical_decimal;
use primitives_rs::id::time_sortable::SORTABLE_ID_LEN;
use primitives_rs::serialization::json::deserialize_required_option;
use primitives_rs::serialization::versioned_state::{ParsedStateDocument, encode_state_document};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use zeroize::Zeroize;

use crate::contract::constants as c;
use crate::queue::job_model::StoredJobLifecycleFields;
use crate::queue::{JobExecution, JobLifecycle, JobStatus, WorkerClaimToken, WorkerOwnerId};

use c::V1_THROTTLER_MAX_SLOT_COUNT;

#[derive(Default)]
struct V1IndexFields(serde_json::Map<String, serde_json::Value>);

impl V1IndexFields {
	fn insert(&mut self, field_hex: String, kind: &str, value: serde_json::Value) {
		let mut object = serde_json::Map::with_capacity(2);
		object.insert(
			c::PROJECTION_WIRE_KIND_KEY.to_owned(),
			serde_json::Value::String(kind.to_owned()),
		);
		object.insert(c::PROJECTION_WIRE_VALUE_KEY.to_owned(), value);
		self.0.insert(field_hex, serde_json::Value::Object(object));
	}

	fn text(&mut self, field_hex: &str, value: &str) {
		self.insert(
			field_hex.to_owned(),
			c::PROJECTION_WIRE_KIND_BYTEWISE_TEXT,
			serde_json::Value::String(encode_lower_hex(value.as_bytes())),
		);
	}

	fn bytes(&mut self, field_hex: &str, value: &[u8]) {
		self.insert(
			field_hex.to_owned(),
			c::PROJECTION_WIRE_KIND_BYTES,
			serde_json::Value::String(encode_lower_hex(value)),
		);
	}

	fn timestamp(&mut self, field_hex: impl Into<String>, value: i64) {
		self.insert(
			field_hex.into(),
			c::PROJECTION_WIRE_KIND_TIMESTAMP,
			serde_json::Value::from(value),
		);
	}

	fn boolean(&mut self, field_hex: &str, value: bool) {
		self.insert(
			field_hex.to_owned(),
			c::PROJECTION_WIRE_KIND_BOOLEAN,
			serde_json::Value::from(value),
		);
	}

	fn into_value(self) -> serde_json::Value {
		serde_json::Value::Object(self.0)
	}
}

// ---------------------------------------------------------------------------
// StateDocument JSON envelope (`{"schema": ..., "version": ..., "state": ...}`)
// ---------------------------------------------------------------------------

pub(crate) fn parse_state_document(bytes: &[u8]) -> Result<ParsedStateDocument<'_>, String> {
	ParsedStateDocument::from_slice(bytes)
		.map_err(|error| format!("invalid v1 state document: {error}"))
}

fn require_document<'a>(
	bytes: &'a [u8],
	expected_schema: &str,
	expected_version: u32,
) -> Result<&'a RawValue, String> {
	let doc = parse_state_document(bytes)?;
	if doc.schema_identifier() != expected_schema {
		return Err(format!(
			"expected v1 schema {expected_schema:?}, found {:?}",
			doc.schema_identifier()
		));
	}
	if doc.version() != expected_version {
		return Err(format!(
			"expected v1 schema {expected_schema:?} version {expected_version}, found {}",
			doc.version()
		));
	}
	Ok(doc.raw_state())
}

pub(super) fn decode_doc<'a, T: Deserialize<'a>>(
	bytes: &'a [u8],
	schema: &str,
	version: u32,
	what: &str,
) -> Result<T, String> {
	let state = require_document(bytes, schema, version)?;
	// serde also accepts positional sequences for structs. Only Paranoid's own
	// state documents require objects. Embedded application state stays opaque.
	if !state.get().starts_with('{') {
		return Err(format!("{what} state must be a JSON object"));
	}
	serde_json::from_str(state.get()).map_err(|error| format!("invalid {what} JSON: {error}"))
}

fn encode_doc<T: Serialize + ?Sized>(
	schema: &str,
	version: u32,
	state: &T,
	what: &str,
) -> Result<Vec<u8>, String> {
	encode_state_document(schema, version, state)
		.map_err(|error| format!("failed to encode {what} JSON: {error}"))
}

// ---------------------------------------------------------------------------
// Framed byte keys, hex helpers, and canonical decimal parsers
// ---------------------------------------------------------------------------

/// Encodes ordered byte slices using `0.0.1-pre.14`'s 64-bit big-endian length-prefixed framing.
pub(crate) fn encode_framed_key(parts: &[&[u8]]) -> Vec<u8> {
	let mut out = Vec::new();
	for part in parts {
		append_length_prefixed(&mut out, part);
	}
	out
}

/// Decodes concatenated 64-bit big-endian length-prefixed byte slices.
pub(crate) fn decode_framed_key(bytes: &[u8]) -> Result<Vec<&[u8]>, String> {
	let mut parts = Vec::new();
	let mut cursor = 0_usize;
	while cursor < bytes.len() {
		let len_slice = bytes
			.get(cursor..cursor + 8)
			.ok_or_else(|| "truncated length prefix in framed v1 key".to_owned())?;
		let len_u64 = u64::from_be_bytes(
			len_slice
				.try_into()
				.expect("8-byte slice converts to [u8; 8]"),
		);
		let len = usize::try_from(len_u64)
			.map_err(|_| "framed v1 key part length exceeds platform usize".to_owned())?;
		cursor += 8;
		let end = cursor
			.checked_add(len)
			.ok_or_else(|| "framed v1 key part length overflows".to_owned())?;
		let part = bytes
			.get(cursor..end)
			.ok_or_else(|| "truncated payload in framed v1 key".to_owned())?;
		parts.push(part);
		cursor = end;
	}
	Ok(parts)
}

fn decode_utf8(bytes: &[u8], what: &str) -> Result<String, String> {
	std::str::from_utf8(bytes)
		.map(str::to_owned)
		.map_err(|_| format!("{what} is not UTF-8"))
}

pub(crate) fn encode_lower_hex(bytes: &[u8]) -> String {
	ByteEncoding::HexLower.encode(bytes)
}

pub(crate) fn decode_lower_hex_vec(text: &str) -> Result<Vec<u8>, String> {
	ByteEncoding::HexLower
		.decode(
			text,
			DecodeOptions {
				max_decoded_size: text.len() / 2,
			},
		)
		.map_err(|_| "invalid lowercase hexadecimal byte string".to_owned())
}

fn decode_lower_hex_32(text: &str) -> Result<[u8; 32], String> {
	if text.len() != 64 {
		return Err(
			"expected 64 lowercase hexadecimal characters for 32-byte capability".to_owned(),
		);
	}
	let mut out = [0_u8; 32];
	ByteEncoding::HexLower
		.decode_into(text, &mut out)
		.map_err(|_| "capability token is not valid lowercase hexadecimal".to_owned())?;
	Ok(out)
}

pub(crate) fn parse_i64_decimal(text: &str) -> Result<i64, String> {
	parse_canonical_decimal::<i64>(text)
		.map_err(|_| format!("invalid canonical signed 64-bit decimal: {text:?}"))
}

fn parse_opt_i64(text: Option<&str>) -> Result<Option<i64>, String> {
	text.map(parse_i64_decimal).transpose()
}

pub(crate) fn parse_u64_decimal(text: &str) -> Result<u64, String> {
	parse_canonical_decimal::<u64>(text)
		.map_err(|_| format!("invalid canonical unsigned 64-bit decimal: {text:?}"))
}

fn parse_u128_decimal(text: &str) -> Result<u128, String> {
	parse_canonical_decimal::<u128>(text)
		.map_err(|_| format!("invalid canonical unsigned 128-bit decimal: {text:?}"))
}

fn parse_positive_nanos_and_micros(text: &str) -> Result<(u128, i64), String> {
	let nanos = parse_u128_decimal(text)?;
	if nanos == 0 {
		return Err("duration nanoseconds must be positive".to_owned());
	}
	let micros = i64::try_from(nanos.div_ceil(1_000))
		.map_err(|_| "duration microseconds exceed i64::MAX".to_owned())?;
	Ok((nanos, micros))
}

fn positive_nanos_string(nanos: u128, what: &str) -> Result<String, String> {
	if nanos == 0 {
		return Err(format!("{what} must be positive"));
	}
	Ok(nanos.to_string())
}

fn duration_secs_nanos_to_positive_micros(secs: u64, subsec_nanos: u32) -> Result<i64, String> {
	if subsec_nanos >= 1_000_000_000 {
		return Err("timeout subsec_nanos must be less than 1_000_000_000".to_owned());
	}
	if Duration::new(secs, subsec_nanos).is_zero() {
		return Err("timeout duration must be positive".to_owned());
	}
	let total_nanos = u128::from(secs) * 1_000_000_000 + u128::from(subsec_nanos);
	i64::try_from(total_nanos.div_ceil(1_000))
		.map_err(|_| "timeout microseconds exceed i64::MAX".to_owned())
}

// ---------------------------------------------------------------------------
// Lease key prefix translation (`paranoid.native-*` <-> `paranoid.*`)
// ---------------------------------------------------------------------------

// V1 uses the hex-encoded storage, scope and framed record key. Only a
// reversible identity can follow an active claim through bounded backfill.
pub(crate) fn legacy_cache_lease_key(namespace: &[u8], key: &str) -> Option<String> {
	let mut parts = key.strip_suffix(c::KEY_SEPARATOR)?.split(c::KEY_SEPARATOR);
	if parts.next()? != c::CACHE_LEASE_KEY_PREFIX {
		return None;
	}
	let cache = parts.next()?;
	let suffix = parts.map(str::to_owned).collect::<Vec<_>>();
	let record = cache_entry_key(cache, &suffix);
	let raw = crate::fleet::LeaseKey::from_parts([
		c::V1_CACHE_LEASE_KEY_PREFIX,
		&encode_lower_hex(c::APP_STORAGE_IDENTITY),
		&encode_lower_hex(namespace),
		&encode_lower_hex(&record),
	])
	.ok()?;
	Some(raw.as_str().to_owned())
}

pub(crate) fn native_cache_lease_key(namespace: &[u8], key: &str) -> Option<String> {
	let mut fields = key.strip_suffix(c::KEY_SEPARATOR)?.split(c::KEY_SEPARATOR);
	if fields.next()? != c::V1_CACHE_LEASE_KEY_PREFIX
		|| fields.next()? != encode_lower_hex(c::APP_STORAGE_IDENTITY)
		|| fields.next()? != encode_lower_hex(namespace)
	{
		return None;
	}
	let raw = decode_lower_hex_vec(fields.next()?).ok()?;
	let framed = decode_framed_key(&raw).ok()?;
	let [_, _, cache, _, suffix @ ..] = framed.as_slice() else {
		return None;
	};
	let suffix = suffix
		.iter()
		.map(|part| decode_utf8(part, "cache key part"))
		.collect::<Result<Vec<_>, _>>()
		.ok()?;
	let lease = native_cache_entry_key(std::str::from_utf8(cache).ok()?, &suffix).ok()?;
	// Require a canonical round trip so an ordinary lease with a similar
	// prefix or a different frame cannot become a cache computation lease.
	(legacy_cache_lease_key(namespace, lease.as_str())? == key).then(|| lease.as_str().to_owned())
}

// pre.14 continues to use the original fleet root after source data retirement.
// Only exact framework keys are reserved. Extra parts belong to the application.
pub(crate) fn v1_lease_key_to_v2(root: Option<&str>, key: &str) -> Option<String> {
	let mut fields = key.strip_suffix(c::KEY_SEPARATOR)?.split(c::KEY_SEPARATOR);
	let prefix = fields.next()?;
	let target = match (root, prefix) {
		(_, c::V1_QUEUE_CLEANUP_LEASE_KEY) if fields.clone().next().is_none() => {
			return lease_key([c::QUEUE_CLEANUP_LEASE_KEY]);
		}
		(None, c::V1_MUTEX_LEASE_KEY_PREFIX) => c::MUTEX_LEASE_KEY_PREFIX,
		(None, c::V1_CRON_LEASE_KEY_PREFIX) => c::CRON_LEASE_KEY_PREFIX,
		(Some(root), _) if prefix == root => match fields.next()? {
			c::V10_MUTEX_KEY_PART => c::MUTEX_LEASE_KEY_PREFIX,
			c::V10_CRON_KEY_PART => c::CRON_LEASE_KEY_PREFIX,
			_ => return None,
		},
		_ => return None,
	};
	let name = fields.next()?;
	if fields.next().is_some() {
		return None;
	}
	lease_key([target, name])
}

pub(crate) fn v2_lease_key_to_v1(root: Option<&str>, key: &str) -> Option<String> {
	let mut fields = key.strip_suffix(c::KEY_SEPARATOR)?.split(c::KEY_SEPARATOR);
	let (native, imported) = match fields.next()? {
		c::QUEUE_CLEANUP_LEASE_KEY if fields.next().is_none() => {
			return lease_key([c::V1_QUEUE_CLEANUP_LEASE_KEY]);
		}
		c::MUTEX_LEASE_KEY_PREFIX => (c::V1_MUTEX_LEASE_KEY_PREFIX, c::V10_MUTEX_KEY_PART),
		c::CRON_LEASE_KEY_PREFIX => (c::V1_CRON_LEASE_KEY_PREFIX, c::V10_CRON_KEY_PART),
		_ => return None,
	};
	let name = fields.next()?;
	if fields.next().is_some() {
		return None;
	}
	match root {
		Some(root) => lease_key([root, imported, name]),
		None => lease_key([native, name]),
	}
}

fn lease_key<const N: usize>(parts: [&str; N]) -> Option<String> {
	crate::fleet::LeaseKey::from_parts(parts)
		.ok()
		.map(|key| key.as_str().to_owned())
}

// ---------------------------------------------------------------------------
// Participants & component schema ledger (`paranoid_core`)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ParticipantStateMinimalWire {
	registration: ParticipantRegistrationMinimalWire,
}

#[derive(Deserialize)]
struct ParticipantRegistrationMinimalWire {
	expires_at: String,
}

/// Extracts `state.registration.expires_at` (Unix microseconds) from a `0.0.1-pre.14` participant
/// row body.
pub(crate) fn decode_participant_expires_at(body: &[u8]) -> Result<i64, String> {
	let wire: ParticipantStateMinimalWire =
		decode_doc(body, c::V1_SCHEMA_PARTICIPANT, 1, "v1 participant state")?;
	parse_i64_decimal(&wire.registration.expires_at)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ComponentLedgerEntryWire {
	version: i32,
	fingerprint: String,
}

pub(crate) fn decode_component_ledger_key(key: &[u8]) -> Result<(String, String), String> {
	let parts = decode_framed_key(key)?;
	let [domain, component, instance_key] = parts.as_slice() else {
		return Err("v1 component ledger key must contain exactly 3 framed parts".to_owned());
	};
	if *domain != c::V1_COMPONENT_SCHEMA_LEDGER_KEY_DOMAIN {
		return Err("v1 component ledger key has unexpected domain".to_owned());
	}
	Ok((
		decode_utf8(component, "v1 component ledger component")?,
		decode_utf8(instance_key, "v1 component ledger instance_key")?,
	))
}

pub(crate) fn decode_component_ledger_body(body: &[u8]) -> Result<(i32, String), String> {
	let wire: ComponentLedgerEntryWire = decode_doc(
		body,
		c::V1_SCHEMA_COMPONENT_LEDGER,
		1,
		"v1 component ledger entry",
	)?;
	if wire.version <= 0 {
		return Err(format!(
			"v1 component ledger version must be positive, got {}",
			wire.version
		));
	}
	Ok((wire.version, wire.fingerprint))
}

// ---------------------------------------------------------------------------
// Integer scalar payloads (counters and cache epochs)
// ---------------------------------------------------------------------------

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct IntegerPayloadWire {
	value: String,
}

fn decode_int_doc(bytes: &[u8], schema: &str, version: u32, what: &str) -> Result<i64, String> {
	let wire: IntegerPayloadWire = decode_doc(bytes, schema, version, what)?;
	parse_i64_decimal(&wire.value)
}

fn decode_nonneg_int_doc(bytes: &[u8], schema: &str, what: &str) -> Result<i64, String> {
	let value = decode_int_doc(bytes, schema, 1, what)?;
	if value < 0 {
		return Err(format!("{what} must be nonnegative"));
	}
	Ok(value)
}

fn encode_int_doc(schema: &str, version: u32, value: i64, what: &str) -> Result<Vec<u8>, String> {
	encode_doc(
		schema,
		version,
		&IntegerPayloadWire {
			value: value.to_string(),
		},
		what,
	)
}

pub(crate) fn decode_counter_body(body: &[u8]) -> Result<i64, String> {
	decode_int_doc(body, c::V1_SCHEMA_COUNTER, 2, "v1 counter")
}

pub(crate) fn encode_counter_body(value: i64) -> Result<Vec<u8>, String> {
	encode_int_doc(c::V1_SCHEMA_COUNTER, 2, value, "v1 counter")
}

// ---------------------------------------------------------------------------
// Leases (`paranoid_core` namespace `b"leases"`)
// ---------------------------------------------------------------------------

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LeaseWire {
	last_fencing_token: String,
	#[serde(deserialize_with = "deserialize_required_option")]
	claim: Option<LeaseClaimWire>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LeaseClaimWire {
	holder_id: String,
	fencing_token: String,
	lease_token: [u8; 32],
	expires_at: String,
}

impl Drop for LeaseClaimWire {
	fn drop(&mut self) {
		self.lease_token.zeroize();
	}
}

/// Active claim fields carried inside a `0.0.1-pre.14` lease record.
pub(crate) struct DecodedV1LeaseClaim {
	pub(crate) holder_id: String,
	pub(crate) fencing_token: i64,
	pub(crate) lease_token: [u8; 32],
	pub(crate) expires_at: i64,
}

impl Drop for DecodedV1LeaseClaim {
	fn drop(&mut self) {
		self.lease_token.zeroize();
	}
}

/// Decoded `0.0.1-pre.14` lease record.
pub(crate) struct DecodedV1Lease {
	pub(crate) last_fencing_token: i64,
	pub(crate) claim: Option<DecodedV1LeaseClaim>,
}

pub(crate) fn decode_lease_body(body: &[u8]) -> Result<DecodedV1Lease, String> {
	let wire: LeaseWire = decode_doc(body, c::V1_SCHEMA_LEASE, 1, "v1 lease")?;
	let last_fencing_token = parse_i64_decimal(&wire.last_fencing_token)?;
	if last_fencing_token < 0 {
		return Err("v1 lease last_fencing_token must be nonnegative".to_owned());
	}
	let claim = match wire.claim {
		None => None,
		Some(claim) => {
			let fencing_token = parse_i64_decimal(&claim.fencing_token)?;
			let expires_at = parse_i64_decimal(&claim.expires_at)?;
			if fencing_token <= 0 || fencing_token > last_fencing_token {
				return Err("v1 lease claim fencing_token is out of range".to_owned());
			}
			Some(DecodedV1LeaseClaim {
				holder_id: claim.holder_id.clone(),
				fencing_token,
				lease_token: claim.lease_token,
				expires_at,
			})
		}
	};
	Ok(DecodedV1Lease {
		last_fencing_token,
		claim,
	})
}

pub(crate) fn encode_lease_body(lease: &DecodedV1Lease) -> Result<Vec<u8>, String> {
	let claim = lease.claim.as_ref().map(|claim| LeaseClaimWire {
		holder_id: claim.holder_id.clone(),
		fencing_token: claim.fencing_token.to_string(),
		lease_token: claim.lease_token,
		expires_at: claim.expires_at.to_string(),
	});
	encode_doc(
		c::V1_SCHEMA_LEASE,
		1,
		&LeaseWire {
			last_fencing_token: lease.last_fencing_token.to_string(),
			claim,
		},
		"v1 lease",
	)
}

pub(crate) fn encode_lease_index_fields(expires_at: Option<i64>) -> serde_json::Value {
	let mut fields = V1IndexFields::default();
	if let Some(ts) = expires_at {
		fields.timestamp(
			encode_lower_hex(c::V1_LEASE_CLAIM_EXPIRY_FIELD.as_bytes()),
			ts,
		);
	}
	fields.into_value()
}

// ---------------------------------------------------------------------------
// Fleet scalars (`paranoid_fleet`)
// ---------------------------------------------------------------------------

fn fleet_scalar_key(family: &[u8], key: &str) -> Vec<u8> {
	encode_framed_key(&[c::V1_FLEET_SCALAR_RESOURCE_DOMAIN, family, key.as_bytes()])
}

fn decode_single_fleet_scalar_key(bytes: &[u8], expected_family: &[u8]) -> Result<String, String> {
	let parts = decode_framed_key(bytes)?;
	let [domain, family, key] = parts.as_slice() else {
		return Err("v1 fleet scalar key must have 3 framed parts".to_owned());
	};
	if *domain != c::V1_FLEET_SCALAR_RESOURCE_DOMAIN || *family != expected_family {
		return Err("v1 fleet scalar key has unexpected domain or family".to_owned());
	}
	decode_utf8(key, "v1 fleet scalar key")
}

pub(crate) fn cache_epoch_key(key: &str) -> Vec<u8> {
	fleet_scalar_key(c::V1_FLEET_SCALAR_CACHE_EPOCH_FAMILY, key)
}

pub(crate) fn decode_cache_epoch_key(bytes: &[u8]) -> Result<String, String> {
	decode_single_fleet_scalar_key(bytes, c::V1_FLEET_SCALAR_CACHE_EPOCH_FAMILY)
}

pub(crate) fn decode_cache_epoch_body(body: &[u8]) -> Result<i64, String> {
	decode_nonneg_int_doc(body, c::V1_SCHEMA_CACHE_EPOCH, "v1 cache epoch")
}

pub(crate) fn encode_cache_epoch_body(epoch: i64) -> Result<Vec<u8>, String> {
	encode_int_doc(c::V1_SCHEMA_CACHE_EPOCH, 1, epoch, "v1 cache epoch")
}

// ---------------------------------------------------------------------------
// Fleet primitives in `paranoid_app` (throttlers and cache entries)
// ---------------------------------------------------------------------------

/// One decoded occupied slot from a `0.0.1-pre.14` throttler.
pub(crate) struct DecodedV1Slot {
	pub(crate) slot_index: i32,
	pub(crate) holder_id: String,
	pub(crate) capability_token: [u8; 32],
	pub(crate) expires_at: i64,
	pub(crate) updated_at: i64,
}

impl Drop for DecodedV1Slot {
	fn drop(&mut self) {
		self.capability_token.zeroize();
	}
}

/// Encodes a `0.0.1-pre.14` framed `paranoid_app` key for a Throttler.
pub(crate) fn throttler_key(key: &str) -> Vec<u8> {
	encode_framed_key(&[
		c::V1_FLEET_RESOURCE_DOMAIN,
		c::V1_FLEET_THROTTLER_FAMILY,
		key.as_bytes(),
	])
}

/// Encodes a `0.0.1-pre.14` framed `paranoid_app` key for a CacheEntry.
pub fn cache_entry_key(cache: &str, key_parts: &[String]) -> Vec<u8> {
	let count_bytes = (key_parts.len() as u64).to_be_bytes();
	let mut parts: Vec<&[u8]> = Vec::with_capacity(4 + key_parts.len());
	parts.extend_from_slice(&[
		c::V1_FLEET_PAYLOAD_IDENTITY_DOMAIN,
		c::V1_FLEET_PAYLOAD_CACHE_ENTRY_FAMILY,
		cache.as_bytes(),
		&count_bytes,
	]);
	parts.extend(key_parts.iter().map(String::as_bytes));
	encode_framed_key(&parts)
}

/// Persisted rate-limit settings in a `0.0.1-pre.14` Throttler record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct V1ThrottlerRateConfig {
	pub(crate) capacity: i32,
	pub(crate) tokens_per_interval: i32,
	pub(crate) interval_nanos: u128,
	pub(crate) interval_micros: i64,
}

/// Persisted concurrency-limit settings in a `0.0.1-pre.14` Throttler record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct V1ThrottlerConcurrencyConfig {
	pub(crate) capacity: i32,
	pub(crate) max_hold_nanos: u128,
	pub(crate) max_hold_micros: i64,
}

/// Persisted circuit-breaker settings in a `0.0.1-pre.14` Throttler record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct V1ThrottlerCircuitConfig {
	pub(crate) failure_threshold: i32,
	pub(crate) open_duration_nanos: u128,
	pub(crate) open_duration_micros: i64,
	pub(crate) probe_max_hold_nanos: u128,
	pub(crate) probe_max_hold_micros: i64,
}

/// Exact integer token-bucket balance decoded from a `0.0.1-pre.14` Throttler record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct V1ThrottlerTokenBucket {
	pub(crate) whole: i64,
	pub(crate) fraction_numerator: i64,
	pub(crate) refilled_at: i64,
}

/// Active half-open probe ownership decoded from a `0.0.1-pre.14` Throttler record.
pub(crate) struct V1ThrottlerProbe {
	pub(crate) holder_id: String,
	pub(crate) token: [u8; 32],
	pub(crate) expires_at: i64,
}

impl Drop for V1ThrottlerProbe {
	fn drop(&mut self) {
		self.token.zeroize();
	}
}

/// Explicit circuit-breaker state machine of a `0.0.1-pre.14` Throttler record.
pub(crate) enum V1ThrottlerCircuitState {
	Closed {
		circuit_epoch: Option<[u8; 32]>,
	},
	Open {
		opened_at: Option<i64>,
		circuit_epoch: Option<[u8; 32]>,
	},
	HalfOpen {
		opened_at: Option<i64>,
		circuit_epoch: [u8; 32],
		probe: V1ThrottlerProbe,
	},
}

impl Drop for V1ThrottlerCircuitState {
	fn drop(&mut self) {
		match self {
			Self::Closed { circuit_epoch } | Self::Open { circuit_epoch, .. } => {
				if let Some(epoch) = circuit_epoch {
					epoch.zeroize();
				}
			}
			Self::HalfOpen { circuit_epoch, .. } => circuit_epoch.zeroize(),
		}
	}
}

/// Active runtime state carried inside a `0.0.1-pre.14` Throttler record.
pub(crate) struct V1ThrottlerPresentActivity {
	pub(crate) expires_at: i64,
	pub(crate) updated_at: i64,
	pub(crate) token_bucket: Option<V1ThrottlerTokenBucket>,
	pub(crate) circuit_state: V1ThrottlerCircuitState,
	pub(crate) consecutive_failures: i32,
	pub(crate) slots: Vec<DecodedV1Slot>,
}

/// Explicit activity presence state of a `0.0.1-pre.14` Throttler record.
pub(crate) enum V1ThrottlerActivity {
	Absent,
	Present(Box<V1ThrottlerPresentActivity>),
}

/// Decoded `0.0.1-pre.14` Throttler settings, exact integer token-bucket balance, circuit state,
/// and occupied concurrency slots.
pub(crate) struct DecodedV1Throttler {
	pub(crate) key: String,
	pub(crate) rate: Option<V1ThrottlerRateConfig>,
	pub(crate) concurrency: Option<V1ThrottlerConcurrencyConfig>,
	pub(crate) circuit: Option<V1ThrottlerCircuitConfig>,
	pub(crate) updated_at: i64,
	pub(crate) activity: V1ThrottlerActivity,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ThrottlerStateWire {
	key: String,
	settings: ThrottlerSettingsWire,
	activity: ThrottlerActivityWire,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ThrottlerSettingsWire {
	#[serde(deserialize_with = "deserialize_required_option")]
	rate: Option<ThrottlerRateWire>,
	#[serde(deserialize_with = "deserialize_required_option")]
	concurrency: Option<ThrottlerConcurrencyWire>,
	#[serde(deserialize_with = "deserialize_required_option")]
	circuit: Option<ThrottlerCircuitSettingsWire>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ThrottlerRateWire {
	capacity: u32,
	tokens_per_interval: u32,
	interval_nanos: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ThrottlerConcurrencyWire {
	capacity: u16,
	max_hold_nanos: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ThrottlerCircuitSettingsWire {
	failure_threshold: u32,
	recovery_timeout_nanos: String,
	probe_window_nanos: String,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ThrottlerActivityWire {
	Absent {},
	Present(Box<ThrottlerPresentActivityWire>),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ThrottlerPresentActivityWire {
	expires_at: String,
	updated_at: String,
	tokens_bits: String,
	last_refill: String,
	slots: Vec<ThrottlerSlotWire>,
	failures: u32,
	circuit: ThrottlerCircuitWire,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ThrottlerSlotWire {
	number: u16,
	expires_at: String,
	ownership: ThrottlerSlotOwnershipWire,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ThrottlerSlotOwnershipWire {
	NativePrivate { holder: String, capability: String },
}

#[derive(Deserialize, Serialize)]
enum ThrottlerCircuitStateWire {
	Closed,
	Open,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ThrottlerCircuitWire {
	state: ThrottlerCircuitStateWire,
	#[serde(deserialize_with = "deserialize_required_option")]
	opened_at: Option<String>,
	ownership: ThrottlerCircuitOwnershipWire,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ThrottlerCircuitOwnershipWire {
	Uninitialized {},
	Native {
		epoch: String,
		#[serde(deserialize_with = "deserialize_required_option")]
		probe: Option<ThrottlerProbeWire>,
	},
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ThrottlerProbeWire {
	holder: String,
	capability: String,
	expires_at: String,
}

/// Returns the state key, or None for a well-formed ephemeral outcome anchor.
pub(crate) fn decode_v1_throttler_key(bytes: &[u8]) -> Result<Option<&str>, String> {
	let (key, outcome) = match decode_framed_key(bytes)?.as_slice() {
		[c::V1_FLEET_THROTTLER_OUTCOME_DOMAIN, key, id] if id.len() == 32 => (*key, true),
		[
			c::V1_FLEET_RESOURCE_DOMAIN,
			c::V1_FLEET_THROTTLER_FAMILY,
			key,
		] => (*key, false),
		_ => return Err("invalid v1 throttler key framing".to_owned()),
	};
	let key = std::str::from_utf8(key).map_err(|_| "invalid v1 throttler key encoding")?;
	crate::fleet::ThrottlerKey::new(key).map_err(|_| "invalid v1 throttler key")?;
	Ok((!outcome).then_some(key))
}

pub(crate) fn decode_throttler_body(
	expected_key: &str,
	body: &[u8],
	envelope_updated_at: i64,
) -> Result<DecodedV1Throttler, String> {
	let wire: ThrottlerStateWire = decode_doc(body, c::V1_SCHEMA_THROTTLER, 1, "v1 throttler")?;
	if wire.key != expected_key {
		return Err("v1 throttler body does not match its record key".to_owned());
	}

	let rate = wire
		.settings
		.rate
		.map(|rate| {
			let capacity = i32::try_from(rate.capacity)
				.map_err(|_| "v1 throttler rate capacity exceeds i32::MAX".to_owned())?;
			let tokens_per_interval = i32::try_from(rate.tokens_per_interval)
				.map_err(|_| "v1 throttler tokens_per_interval exceeds i32::MAX".to_owned())?;
			if capacity <= 0 || tokens_per_interval <= 0 {
				return Err("v1 throttler rate settings must be positive".to_owned());
			}
			let (interval_nanos, interval_micros) =
				parse_positive_nanos_and_micros(&rate.interval_nanos)?;
			Ok(V1ThrottlerRateConfig {
				capacity,
				tokens_per_interval,
				interval_nanos,
				interval_micros,
			})
		})
		.transpose()?;

	let concurrency = wire
		.settings
		.concurrency
		.map(|concurrency| {
			if !(1..=V1_THROTTLER_MAX_SLOT_COUNT).contains(&concurrency.capacity) {
				return Err("v1 throttler concurrency capacity is out of range".to_owned());
			}
			let (max_hold_nanos, max_hold_micros) =
				parse_positive_nanos_and_micros(&concurrency.max_hold_nanos)?;
			Ok(V1ThrottlerConcurrencyConfig {
				capacity: i32::from(concurrency.capacity),
				max_hold_nanos,
				max_hold_micros,
			})
		})
		.transpose()?;

	let circuit = wire
		.settings
		.circuit
		.map(|circuit| {
			let failure_threshold = i32::try_from(circuit.failure_threshold).map_err(|_| {
				"v1 throttler circuit failure_threshold exceeds i32::MAX".to_owned()
			})?;
			if failure_threshold <= 0 {
				return Err("v1 throttler failure_threshold must be positive".to_owned());
			}
			let (open_duration_nanos, open_duration_micros) =
				parse_positive_nanos_and_micros(&circuit.recovery_timeout_nanos)?;
			let (probe_max_hold_nanos, probe_max_hold_micros) =
				parse_positive_nanos_and_micros(&circuit.probe_window_nanos)?;
			Ok(V1ThrottlerCircuitConfig {
				failure_threshold,
				open_duration_nanos,
				open_duration_micros,
				probe_max_hold_nanos,
				probe_max_hold_micros,
			})
		})
		.transpose()?;

	let mut updated_at = envelope_updated_at;
	let activity = match wire.activity {
		ThrottlerActivityWire::Absent {} => V1ThrottlerActivity::Absent,
		ThrottlerActivityWire::Present(activity) => {
			let activity = *activity;
			let expires_at = parse_i64_decimal(&activity.expires_at)?;
			updated_at = parse_i64_decimal(&activity.updated_at)?;
			let last_refill = parse_i64_decimal(&activity.last_refill)?;
			let balance = decode_f64_hex_bits(&activity.tokens_bits)?;
			let token_bucket = rate
				.map(|rate_config| {
					if balance > f64::from(rate_config.capacity) {
						return Err(format!(
							"v1 throttler token balance {balance} exceeds rate capacity {}",
							rate_config.capacity
						));
					}
					let whole_f = balance.floor();
					let fraction = (balance - whole_f).clamp(0.0, 1.0);
					let fraction_numerator = ((fraction * (rate_config.interval_micros as f64))
						.floor() as i64)
						.clamp(0, rate_config.interval_micros.saturating_sub(1));
					Ok(V1ThrottlerTokenBucket {
						whole: whole_f as i64,
						fraction_numerator,
						refilled_at: last_refill,
					})
				})
				.transpose()?;
			let consecutive_failures = i32::try_from(activity.failures)
				.map_err(|_| "v1 throttler failures exceed i32::MAX".to_owned())?;
			let opened_at = parse_opt_i64(activity.circuit.opened_at.as_deref())?;
			let (circuit_epoch, probe) = match activity.circuit.ownership {
				ThrottlerCircuitOwnershipWire::Uninitialized {} => (None, None),
				ThrottlerCircuitOwnershipWire::Native { epoch, probe } => {
					(Some(decode_lower_hex_32(&epoch)?), probe)
				}
			};
			let circuit_state = match (activity.circuit.state, circuit_epoch, probe) {
				(ThrottlerCircuitStateWire::Closed, circuit_epoch, None) => {
					V1ThrottlerCircuitState::Closed { circuit_epoch }
				}
				(ThrottlerCircuitStateWire::Closed, _, Some(_)) => {
					return Err(
						"v1 throttler closed circuit cannot hold an active probe".to_owned()
					);
				}
				(ThrottlerCircuitStateWire::Open, circuit_epoch, None) => {
					V1ThrottlerCircuitState::Open {
						opened_at,
						circuit_epoch,
					}
				}
				(ThrottlerCircuitStateWire::Open, Some(circuit_epoch), Some(probe)) => {
					V1ThrottlerCircuitState::HalfOpen {
						opened_at,
						circuit_epoch,
						probe: V1ThrottlerProbe {
							holder_id: probe.holder,
							token: decode_lower_hex_32(&probe.capability)?,
							expires_at: parse_i64_decimal(&probe.expires_at)?,
						},
					}
				}
				(ThrottlerCircuitStateWire::Open, None, Some(_)) => {
					return Err("v1 throttler active probe requires a circuit epoch".to_owned());
				}
			};
			let capacity = concurrency.map_or(0, |settings| settings.capacity);
			let mut occupied = [false; V1_THROTTLER_MAX_SLOT_COUNT as usize];
			let slots = activity
				.slots
				.into_iter()
				.map(|slot| {
					if !(1..=capacity).contains(&i32::from(slot.number)) {
						return Err(format!(
							"v1 throttler slot number {} is invalid",
							slot.number
						));
					}
					if std::mem::replace(&mut occupied[usize::from(slot.number - 1)], true) {
						return Err("duplicate v1 throttler slot number".to_owned());
					}
					let ThrottlerSlotOwnershipWire::NativePrivate { holder, capability } =
						slot.ownership;
					Ok(DecodedV1Slot {
						slot_index: i32::from(slot.number - 1),
						holder_id: holder,
						capability_token: decode_lower_hex_32(&capability)?,
						expires_at: parse_i64_decimal(&slot.expires_at)?,
						updated_at,
					})
				})
				.collect::<Result<Vec<_>, _>>()?;

			V1ThrottlerActivity::Present(Box::new(V1ThrottlerPresentActivity {
				expires_at,
				updated_at,
				token_bucket,
				circuit_state,
				consecutive_failures,
				slots,
			}))
		}
	};

	Ok(DecodedV1Throttler {
		key: wire.key,
		rate,
		concurrency,
		circuit,
		updated_at,
		activity,
	})
}

fn circuit_ownership_wire(
	epoch: Option<&[u8; 32]>,
	probe: Option<ThrottlerProbeWire>,
) -> ThrottlerCircuitOwnershipWire {
	match epoch {
		Some(epoch) => ThrottlerCircuitOwnershipWire::Native {
			epoch: encode_lower_hex(epoch),
			probe,
		},
		None => ThrottlerCircuitOwnershipWire::Uninitialized {},
	}
}

/// Encodes a `DecodedV1Throttler` into a `0.0.1-pre.14` `paranoid.throttler` v1 document body.
pub(crate) fn encode_throttler_body(throttler: &DecodedV1Throttler) -> Result<Vec<u8>, String> {
	let rate = throttler
		.rate
		.map(|cfg| {
			Ok::<_, String>(ThrottlerRateWire {
				capacity: u32::try_from(cfg.capacity)
					.map_err(|_| "v1 throttler rate capacity must be nonnegative".to_owned())?,
				tokens_per_interval: u32::try_from(cfg.tokens_per_interval).map_err(|_| {
					"v1 throttler tokens_per_interval must be nonnegative".to_owned()
				})?,
				interval_nanos: positive_nanos_string(cfg.interval_nanos, "v1 throttler interval")?,
			})
		})
		.transpose()?;
	let concurrency = throttler
		.concurrency
		.map(|cfg| {
			let capacity = u16::try_from(cfg.capacity)
				.ok()
				.filter(|&c| (1..=V1_THROTTLER_MAX_SLOT_COUNT).contains(&c))
				.ok_or_else(|| {
					format!(
						"v1 throttler concurrency capacity {} exceeds 1..={V1_THROTTLER_MAX_SLOT_COUNT}",
						cfg.capacity
					)
				})?;
			Ok::<_, String>(ThrottlerConcurrencyWire {
				capacity,
				max_hold_nanos: positive_nanos_string(
					cfg.max_hold_nanos,
					"v1 throttler max_hold_nanos",
				)?,
			})
		})
		.transpose()?;
	let circuit = throttler
		.circuit
		.map(|cfg| {
			Ok::<_, String>(ThrottlerCircuitSettingsWire {
				failure_threshold: u32::try_from(cfg.failure_threshold)
					.map_err(|_| "v1 throttler failure_threshold must be nonnegative".to_owned())?,
				recovery_timeout_nanos: positive_nanos_string(
					cfg.open_duration_nanos,
					"v1 throttler open duration",
				)?,
				probe_window_nanos: positive_nanos_string(
					cfg.probe_max_hold_nanos,
					"v1 throttler probe duration",
				)?,
			})
		})
		.transpose()?;

	let activity = match &throttler.activity {
		V1ThrottlerActivity::Absent => ThrottlerActivityWire::Absent {},
		V1ThrottlerActivity::Present(activity) => {
			let balance = match (activity.token_bucket, throttler.rate) {
				(Some(bucket), Some(cfg))
					if (0..=i64::from(cfg.capacity)).contains(&bucket.whole)
						&& (0..cfg.interval_micros).contains(&bucket.fraction_numerator)
						&& (bucket.whole < i64::from(cfg.capacity)
							|| bucket.fraction_numerator == 0) =>
				{
					(bucket.whole as f64)
						+ (bucket.fraction_numerator as f64) / (cfg.interval_micros as f64)
				}
				(None, None) => 0.0,
				_ => return Err("invalid v1 throttler token balance".to_owned()),
			};
			let mut slots = activity
				.slots
				.iter()
				.map(|slot| {
					let number = slot
						.slot_index
						.checked_add(1)
						.and_then(|v| u16::try_from(v).ok())
						.filter(|n| {
							concurrency
								.as_ref()
								.is_some_and(|cfg| (1..=cfg.capacity).contains(n))
						})
						.ok_or_else(|| {
							format!("v1 throttler slot_index {} out of range", slot.slot_index)
						})?;
					Ok::<_, String>(ThrottlerSlotWire {
						number,
						expires_at: slot.expires_at.to_string(),
						ownership: ThrottlerSlotOwnershipWire::NativePrivate {
							holder: slot.holder_id.clone(),
							capability: encode_lower_hex(&slot.capability_token),
						},
					})
				})
				.collect::<Result<Vec<_>, _>>()?;
			slots.sort_by_key(|slot| slot.number);
			if slots
				.windows(2)
				.any(|pair| pair[0].number == pair[1].number)
			{
				return Err("duplicate v1 throttler slot number".to_owned());
			}
			let failures = u32::try_from(activity.consecutive_failures)
				.map_err(|_| "v1 throttler consecutive_failures must be nonnegative".to_owned())?;
			let (circuit_state_wire, opened_at, ownership) = match &activity.circuit_state {
				V1ThrottlerCircuitState::Closed { circuit_epoch } => (
					ThrottlerCircuitStateWire::Closed,
					None,
					circuit_ownership_wire(circuit_epoch.as_ref(), None),
				),
				V1ThrottlerCircuitState::Open {
					opened_at,
					circuit_epoch,
				} => (
					ThrottlerCircuitStateWire::Open,
					*opened_at,
					circuit_ownership_wire(circuit_epoch.as_ref(), None),
				),
				V1ThrottlerCircuitState::HalfOpen {
					opened_at,
					circuit_epoch,
					probe,
				} => (
					ThrottlerCircuitStateWire::Open,
					*opened_at,
					circuit_ownership_wire(
						Some(circuit_epoch),
						Some(ThrottlerProbeWire {
							holder: probe.holder_id.clone(),
							capability: encode_lower_hex(&probe.token),
							expires_at: probe.expires_at.to_string(),
						}),
					),
				),
			};
			ThrottlerActivityWire::Present(Box::new(ThrottlerPresentActivityWire {
				expires_at: activity.expires_at.to_string(),
				updated_at: activity.updated_at.to_string(),
				tokens_bits: format!("{:016x}", balance.to_bits()),
				last_refill: activity
					.token_bucket
					.map_or(activity.updated_at, |bucket| bucket.refilled_at)
					.to_string(),
				slots,
				failures,
				circuit: ThrottlerCircuitWire {
					state: circuit_state_wire,
					opened_at: opened_at.map(|ts| ts.to_string()),
					ownership,
				},
			}))
		}
	};

	encode_doc(
		c::V1_SCHEMA_THROTTLER,
		1,
		&ThrottlerStateWire {
			key: throttler.key.clone(),
			settings: ThrottlerSettingsWire {
				rate,
				concurrency,
				circuit,
			},
			activity,
		},
		"v1 throttler",
	)
}

fn decode_f64_hex_bits(text: &str) -> Result<f64, String> {
	if text.len() != 16
		|| !text
			.bytes()
			.all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
	{
		return Err("v1 throttler tokens_bits must be 16 lowercase hex digits".to_owned());
	}
	let bits = u64::from_str_radix(text, 16)
		.map_err(|_| "v1 throttler tokens_bits is not valid hex".to_owned())?;
	let value = f64::from_bits(bits);
	if !value.is_finite() || value < 0.0 {
		return Err("v1 throttler token balance must be finite and nonnegative".to_owned());
	}
	Ok(value)
}

// ---------------------------------------------------------------------------
// Fleet payloads in `paranoid_app` (cache entries)
// ---------------------------------------------------------------------------

#[derive(Deserialize, Serialize)]
#[serde(
	rename_all = "snake_case",
	deny_unknown_fields,
	bound(deserialize = "'de: 'a")
)]
enum FleetPayloadWire<'a> {
	OpaqueJson {
		#[serde(borrow)]
		value: &'a RawValue,
	},
	OpaqueBytes {
		bytes: Cow<'a, str>,
	},
	SourceSchema {
		identifier: Cow<'a, str>,
		version: u32,
		bytes: Cow<'a, str>,
	},
	NativeSchemaDocument {
		#[serde(borrow)]
		document: &'a RawValue,
	},
}

fn with_encoded_fleet_payload<R>(
	policy: &crate::installation::mode::V1CachePayloadPolicy,
	schema_identifier: &str,
	schema_version: u32,
	is_json: bool,
	payload: &[u8],
	encode_fn: impl FnOnce(FleetPayloadWire<'_>) -> Result<R, String>,
) -> Result<R, String> {
	match policy {
		crate::installation::mode::V1CachePayloadPolicy::Opaque => {
			let payload_wire = if is_json {
				let value: &RawValue = serde_json::from_slice(payload)
					.map_err(|error| format!("invalid v1 opaque JSON payload: {error}"))?;
				FleetPayloadWire::OpaqueJson { value }
			} else {
				FleetPayloadWire::OpaqueBytes {
					bytes: Cow::Owned(encode_lower_hex(payload)),
				}
			};
			encode_fn(payload_wire)
		}
		crate::installation::mode::V1CachePayloadPolicy::Schema { .. } => {
			let native_doc = is_json
				.then(|| {
					let state: &RawValue = serde_json::from_slice(payload)
						.map_err(|error| format!("invalid v1 state payload JSON: {error}"))?;
					encode_doc(schema_identifier, schema_version, state, "v1 cache payload")
				})
				.transpose()?;
			let payload_wire = match native_doc.as_deref() {
				Some(doc_bytes) => FleetPayloadWire::NativeSchemaDocument {
					document: serde_json::from_slice(doc_bytes).map_err(|error| {
						format!("failed to parse encoded native fleet payload document: {error}")
					})?,
				},
				None => FleetPayloadWire::SourceSchema {
					identifier: Cow::Borrowed(schema_identifier),
					version: schema_version,
					bytes: Cow::Owned(encode_lower_hex(payload)),
				},
			};
			encode_fn(payload_wire)
		}
	}
}

/// Decoded payload framing of a `0.0.1-pre.14` coalescing cache entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum DecodedV1CachePayloadKind {
	Opaque,
	Schema {
		identifier: String,
		envelope: crate::installation::mode::V1PayloadEnvelope,
	},
}

fn decode_fleet_payload(
	wire: FleetPayloadWire<'_>,
) -> Result<(i32, DecodedV1CachePayloadKind, Vec<u8>), String> {
	match wire {
		FleetPayloadWire::OpaqueJson { value } => Ok((
			1,
			DecodedV1CachePayloadKind::Opaque,
			value.get().as_bytes().to_vec(),
		)),
		FleetPayloadWire::OpaqueBytes { bytes } => Ok((
			1,
			DecodedV1CachePayloadKind::Opaque,
			decode_lower_hex_vec(&bytes)?,
		)),
		FleetPayloadWire::SourceSchema {
			identifier,
			version,
			bytes,
		} => {
			if identifier.is_empty() {
				return Err("v1 source payload schema identifier must not be empty".to_owned());
			}
			if version == 0 {
				return Err("v1 source payload version must be positive".to_owned());
			}
			let schema_version = i32::try_from(version)
				.map_err(|_| "v1 source payload version exceeds i32::MAX".to_owned())?;
			Ok((
				schema_version,
				DecodedV1CachePayloadKind::Schema {
					identifier: identifier.into_owned(),
					envelope: crate::installation::mode::V1PayloadEnvelope::SourceBytes,
				},
				decode_lower_hex_vec(&bytes)?,
			))
		}
		FleetPayloadWire::NativeSchemaDocument { document } => {
			let parsed = parse_state_document(document.get().as_bytes())?;
			let version = i32::try_from(parsed.version())
				.map_err(|_| "V1 payload version exceeds i32::MAX")?;
			Ok((
				version,
				DecodedV1CachePayloadKind::Schema {
					identifier: parsed.schema_identifier().to_owned(),
					envelope: crate::installation::mode::V1PayloadEnvelope::NativeJson,
				},
				parsed.state().to_vec(),
			))
		}
	}
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, bound(deserialize = "'de: 'a"))]
struct CacheEntryStateWire<'a> {
	cache: String,
	key_parts: Vec<String>,
	epoch: String,
	#[serde(borrow)]
	payload: FleetPayloadWire<'a>,
}

fn native_cache_entry_key(cache: &str, parts: &[String]) -> Result<crate::fleet::LeaseKey, String> {
	let cache = crate::fleet::CoalescingCacheKey::new(cache).map_err(|error| error.to_string())?;
	crate::fleet::namespace_keys::cache_lease_key(&cache, parts).map_err(|error| error.to_string())
}

/// Decoded `0.0.1-pre.14` coalescing cache entry.
pub(crate) struct DecodedV1CacheEntry {
	pub(crate) cache: String,
	pub(crate) key: crate::fleet::LeaseKey,
	pub(crate) epoch: i64,
	pub(crate) schema_version: i32,
	pub(crate) payload_kind: DecodedV1CachePayloadKind,
	pub(crate) payload: Vec<u8>,
}

/// Reads the stored payload version after checking the cache entry identity.
pub fn v1_cache_entry_schema_version(record_key: &[u8], body: &[u8]) -> Result<i32, String> {
	Ok(decode_cache_entry_body(record_key, body)?.schema_version)
}

pub(crate) fn decode_cache_entry_body(
	record_key: &[u8],
	body: &[u8],
) -> Result<DecodedV1CacheEntry, String> {
	let wire: CacheEntryStateWire<'_> =
		decode_doc(body, c::V1_SCHEMA_CACHE_ENTRY, 1, "v1 cache entry")?;
	let epoch = parse_i64_decimal(&wire.epoch)?;
	if epoch < 0 {
		return Err("v1 cache entry epoch must be nonnegative".to_owned());
	}
	let (schema_version, payload_kind, payload) = decode_fleet_payload(wire.payload)?;
	if cache_entry_key(&wire.cache, &wire.key_parts) != record_key {
		return Err("V1 cache entry identity does not match its storage key".to_owned());
	}
	let key = native_cache_entry_key(&wire.cache, &wire.key_parts)?;
	Ok(DecodedV1CacheEntry {
		cache: wire.cache,
		key,
		epoch,
		schema_version,
		payload_kind,
		payload,
	})
}

/// Encodes a `0.0.1-pre.14` `paranoid.cache-entry` v1 document body.
#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_cache_entry_body(
	policy: &crate::installation::mode::V1CachePayloadPolicy,
	cache: &str,
	key_parts: &[String],
	epoch: i64,
	schema_identifier: &str,
	schema_version: u32,
	is_json: bool,
	payload: &[u8],
) -> Result<Vec<u8>, String> {
	if epoch < 0 {
		return Err("v1 cache entry epoch must be nonnegative".to_owned());
	}
	with_encoded_fleet_payload(
		policy,
		schema_identifier,
		schema_version,
		is_json,
		payload,
		|payload| {
			encode_doc(
				c::V1_SCHEMA_CACHE_ENTRY,
				1,
				&CacheEntryStateWire {
					cache: cache.to_owned(),
					key_parts: key_parts.to_vec(),
					epoch: epoch.to_string(),
					payload,
				},
				"v1 cache entry",
			)
		},
	)
}

// ---------------------------------------------------------------------------
// Queue (`paranoid_queue`)
// ---------------------------------------------------------------------------

/// Encodes a UTF-8 string into lowercase hexadecimal for `0.0.1-pre.14` `index_fields` queries.
pub(crate) fn encode_v1_index_text(text: &str) -> String {
	encode_lower_hex(text.as_bytes())
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum V1PayloadEncoding {
	OpaqueJson {},
	SourceSchema {
		schema_identifier: String,
		representation_version: u32,
	},
	NativeSchemaDocument {},
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum V1TimeoutWire {
	RegisteredDef {},
	NoTimeout {},
	ExpiresAfter { secs: String, subsec_nanos: u32 },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum OwnershipWire {
	Inactive {},
	NativePrivate {},
	RetiredPublished {},
}

#[derive(Deserialize, Serialize)]
#[serde(transparent)]
struct ClaimTokenWire([u8; 32]);

impl Drop for ClaimTokenWire {
	fn drop(&mut self) {
		self.0.zeroize();
	}
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct JobWire {
	id: [u8; SORTABLE_ID_LEN],
	task_name: String,
	#[serde(deserialize_with = "deserialize_required_option")]
	payload_json: Option<String>,
	payload_encoding: V1PayloadEncoding,
	status: String,
	run_at_or_after_unix_micros: String,
	#[serde(deserialize_with = "deserialize_required_option")]
	#[serde(rename = "last_error_message")]
	last_error_msg: Option<String>,
	retry_count: u32,
	max_retries: u32,
	timeout: V1TimeoutWire,
	#[serde(deserialize_with = "deserialize_required_option")]
	dedupe_key: Option<String>,
	#[serde(deserialize_with = "deserialize_required_option")]
	worker_owner_id: Option<String>,
	#[serde(deserialize_with = "deserialize_required_option")]
	worker_claim_token: Option<ClaimTokenWire>,
	#[serde(deserialize_with = "deserialize_required_option")]
	claimed_by_worker_at_unix_micros: Option<String>,
	#[serde(deserialize_with = "deserialize_required_option")]
	execution_started_at_unix_micros: Option<String>,
	#[serde(deserialize_with = "deserialize_required_option")]
	execution_heartbeat_at_unix_micros: Option<String>,
	#[serde(deserialize_with = "deserialize_required_option")]
	finished_at_unix_micros: Option<String>,
	created_at_unix_micros: String,
	updated_at_unix_micros: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct JobVersionOneWire {
	ownership: OwnershipWire,
	job: JobWire,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum JobVersionTwoWire {
	JobMetadata {
		ownership: OwnershipWire,
		job: Box<JobWire>,
	},
	JobPayload {
		job_id: [u8; SORTABLE_ID_LEN],
		created_at_unix_micros: String,
		payload_json: String,
	},
}

/// Storage layout of a `0.0.1-pre.14` Queue job payload.
pub(crate) enum V1JobPayloadStorage {
	/// Version 1: payload stored inline inside the job metadata record.
	Inline(String),
	/// Version 2: payload stored in a sibling row keyed by `[1] || job_id`.
	SeparateRow,
}

/// Imported running jobs can lack private authority. Recovery is the only
/// transition available to such a job.
pub(crate) enum V1JobClaim {
	NativePrivate(WorkerClaimToken),
	RetiredPublished,
}

pub(crate) enum V1JobLifecycle {
	Pending,
	Running {
		worker_owner_id: WorkerOwnerId,
		claim: V1JobClaim,
		claimed_at: i64,
		execution_started_at: Option<i64>,
		execution_heartbeat_at: i64,
	},
	Completed {
		finished_at: i64,
	},
	Failed {
		finished_at: i64,
	},
}

impl V1JobLifecycle {
	fn from_wire(
		fields: StoredJobLifecycleFields,
		ownership: OwnershipWire,
		token: Option<ClaimTokenWire>,
	) -> Result<Self, String> {
		let lifecycle = JobLifecycle::from_stored_fields(fields)
			.ok_or("v1 queue job lifecycle fields disagree with status")?;
		match (lifecycle, ownership, token) {
			(JobLifecycle::Pending, OwnershipWire::Inactive {}, None) => Ok(Self::Pending),
			(
				JobLifecycle::Completed {
					finished_at_unix_micros,
				},
				OwnershipWire::Inactive {},
				None,
			) => Ok(Self::Completed {
				finished_at: finished_at_unix_micros,
			}),
			(
				JobLifecycle::Failed {
					finished_at_unix_micros,
				},
				OwnershipWire::Inactive {},
				None,
			) => Ok(Self::Failed {
				finished_at: finished_at_unix_micros,
			}),
			(
				JobLifecycle::Running {
					worker_owner_id,
					claimed_at_unix_micros,
					execution,
					execution_heartbeat_at_unix_micros,
				},
				ownership,
				token,
			) => {
				let claim = match (ownership, token) {
					(OwnershipWire::NativePrivate {}, Some(token)) => {
						V1JobClaim::NativePrivate(WorkerClaimToken::from_persisted_bytes(token.0))
					}
					(OwnershipWire::RetiredPublished {}, None) => V1JobClaim::RetiredPublished,
					_ => return Err("invalid v1 running job claim".into()),
				};
				Ok(Self::Running {
					worker_owner_id,
					claim,
					claimed_at: claimed_at_unix_micros,
					execution_started_at: match execution {
						JobExecution::Started {
							started_at_unix_micros,
						} => Some(started_at_unix_micros),
						JobExecution::Unstarted => None,
					},
					execution_heartbeat_at: execution_heartbeat_at_unix_micros,
				})
			}
			_ => Err("inactive v1 queue job cannot have a claim".into()),
		}
	}

	pub(crate) fn into_public(self) -> JobLifecycle {
		match self {
			Self::Pending => JobLifecycle::Pending,
			Self::Running {
				worker_owner_id,
				claimed_at,
				execution_started_at,
				execution_heartbeat_at,
				..
			} => JobLifecycle::Running {
				worker_owner_id,
				claimed_at_unix_micros: claimed_at,
				execution: match execution_started_at {
					None => JobExecution::Unstarted,
					Some(started_at_unix_micros) => JobExecution::Started {
						started_at_unix_micros,
					},
				},
				execution_heartbeat_at_unix_micros: execution_heartbeat_at,
			},
			Self::Completed { finished_at } => JobLifecycle::Completed {
				finished_at_unix_micros: finished_at,
			},
			Self::Failed { finished_at } => JobLifecycle::Failed {
				finished_at_unix_micros: finished_at,
			},
		}
	}

	fn status(&self) -> JobStatus {
		match self {
			Self::Pending => JobStatus::Pending,
			Self::Running { .. } => JobStatus::Running,
			Self::Completed { .. } => JobStatus::Completed,
			Self::Failed { .. } => JobStatus::Failed,
		}
	}

	pub(crate) fn status_code(&self) -> i16 {
		self.status().to_code()
	}

	pub(crate) fn status_str(&self) -> &'static str {
		self.status().as_str()
	}

	pub(crate) fn worker_owner_id(&self) -> Option<&str> {
		match self {
			Self::Running {
				worker_owner_id, ..
			} => Some(worker_owner_id.as_str()),
			_ => None,
		}
	}

	pub(crate) fn claim_token(&self) -> Option<&[u8; 32]> {
		match self {
			Self::Running {
				claim: V1JobClaim::NativePrivate(token),
				..
			} => Some(token.as_bytes()),
			_ => None,
		}
	}

	pub(crate) fn claimed_at(&self) -> Option<i64> {
		match self {
			Self::Running { claimed_at, .. } => Some(*claimed_at),
			_ => None,
		}
	}

	pub(crate) fn execution_started_at(&self) -> Option<i64> {
		match self {
			Self::Running {
				execution_started_at,
				..
			} => *execution_started_at,
			_ => None,
		}
	}

	pub(crate) fn execution_heartbeat_at(&self) -> Option<i64> {
		match self {
			Self::Running {
				execution_heartbeat_at,
				..
			} => Some(*execution_heartbeat_at),
			_ => None,
		}
	}

	pub(crate) fn finished_at(&self) -> Option<i64> {
		match self {
			Self::Completed { finished_at } | Self::Failed { finished_at } => Some(*finished_at),
			_ => None,
		}
	}
}

/// Decoded `0.0.1-pre.14` Queue job metadata (version 1 inline or version 2 separate payload).
pub(crate) struct DecodedV1Job {
	pub(crate) id: [u8; 16],
	pub(crate) task_name: String,
	pub(crate) payload: V1JobPayloadStorage,
	pub(crate) payload_encoding: V1PayloadEncoding,
	pub(crate) dedupe_key: Option<String>,
	pub(crate) run_at_or_after: i64,
	pub(crate) retry_count: i32,
	pub(crate) max_retries: i32,
	pub(crate) timeout_kind: i16,
	pub(crate) timeout_micros: Option<i64>,
	pub(crate) raw_timeout: V1TimeoutWire,
	pub(crate) lifecycle: V1JobLifecycle,
	pub(crate) last_error: Option<String>,
	pub(crate) created_at: i64,
	pub(crate) updated_at: i64,
}

impl DecodedV1Job {
	pub(crate) fn active_dedupe(&self) -> Option<(&str, &str)> {
		match self.lifecycle {
			V1JobLifecycle::Pending | V1JobLifecycle::Running { .. } => self
				.dedupe_key
				.as_deref()
				.map(|key| (self.task_name.as_str(), key)),
			V1JobLifecycle::Completed { .. } | V1JobLifecycle::Failed { .. } => None,
		}
	}

	pub(crate) fn has_separate_payload(&self) -> bool {
		matches!(self.payload, V1JobPayloadStorage::SeparateRow)
	}
}

pub(crate) fn queue_job_payload_key(job_id: &[u8; 16]) -> Vec<u8> {
	let mut key = Vec::with_capacity(1 + 16);
	key.extend_from_slice(c::V1_QUEUE_JOB_PAYLOAD_KEY_PREFIX);
	key.extend_from_slice(job_id);
	key
}

pub(crate) fn decode_queue_job_body(
	record_key: &[u8],
	body: &[u8],
) -> Result<DecodedV1Job, String> {
	let doc = parse_state_document(body)?;
	if doc.schema_identifier() != c::V1_SCHEMA_QUEUE_JOB {
		return Err(format!(
			"unexpected v1 queue job schema {:?}",
			doc.schema_identifier()
		));
	}
	if !doc.raw_state().get().starts_with('{') {
		return Err("v1 job state must be a JSON object".to_owned());
	}
	let (wire, ownership) = match doc.version() {
		1 => {
			let v1: JobVersionOneWire = serde_json::from_str(doc.raw_state().get())
				.map_err(|error| format!("invalid v1 queue job version-1 JSON: {error}"))?;
			(v1.job, v1.ownership)
		}
		2 => match serde_json::from_str::<JobVersionTwoWire>(doc.raw_state().get())
			.map_err(|error| format!("invalid v1 queue job version-2 JSON: {error}"))?
		{
			JobVersionTwoWire::JobMetadata { job, ownership } => (*job, ownership),
			JobVersionTwoWire::JobPayload { .. } => {
				return Err("expected job metadata record, found job payload record".to_owned());
			}
		},
		other => return Err(format!("unsupported v1 queue job version {other}")),
	};

	if wire.id.as_slice() != record_key {
		return Err("v1 queue job record key does not match encoded job id".to_owned());
	}
	let payload = match (doc.version(), wire.payload_json) {
		(1, Some(payload)) => V1JobPayloadStorage::Inline(payload),
		(2, None) => V1JobPayloadStorage::SeparateRow,
		_ => {
			return Err(
				"v1 queue job payload placement disagrees with representation version".into(),
			);
		}
	};

	let raw_timeout = wire.timeout.clone();
	let (timeout_kind, timeout_micros) = decode_timeout_wire(wire.timeout)?;
	let retry_count = i32::try_from(wire.retry_count)
		.map_err(|_| "v1 queue job retry_count exceeds i32::MAX".to_owned())?;
	let max_retries = i32::try_from(wire.max_retries)
		.map_err(|_| "v1 queue job max_retries exceeds i32::MAX".to_owned())?;
	let status = JobStatus::ALL
		.into_iter()
		.find(|status| status.as_str() == wire.status)
		.ok_or("invalid v1 queue job status")?;
	let lifecycle = V1JobLifecycle::from_wire(
		StoredJobLifecycleFields {
			status,
			worker_owner_id: wire
				.worker_owner_id
				.map(WorkerOwnerId::from_validated_text)
				.transpose()
				.map_err(|_| "invalid v1 worker owner id")?,
			claimed_at: parse_opt_i64(wire.claimed_by_worker_at_unix_micros.as_deref())?,
			started_at: parse_opt_i64(wire.execution_started_at_unix_micros.as_deref())?,
			heartbeat_at: parse_opt_i64(wire.execution_heartbeat_at_unix_micros.as_deref())?,
			finished_at: parse_opt_i64(wire.finished_at_unix_micros.as_deref())?,
		},
		ownership,
		wire.worker_claim_token,
	)?;

	Ok(DecodedV1Job {
		id: wire.id,
		task_name: wire.task_name,
		payload,
		payload_encoding: wire.payload_encoding,
		dedupe_key: wire.dedupe_key,
		run_at_or_after: parse_i64_decimal(&wire.run_at_or_after_unix_micros)?,
		retry_count,
		max_retries,
		timeout_kind,
		timeout_micros,
		raw_timeout,
		lifecycle,
		last_error: wire.last_error_msg,
		created_at: parse_i64_decimal(&wire.created_at_unix_micros)?,
		updated_at: parse_i64_decimal(&wire.updated_at_unix_micros)?,
	})
}

pub(crate) fn decode_queue_job_payload_body(
	body: &[u8],
) -> Result<([u8; 16], i64, String), String> {
	match decode_doc::<JobVersionTwoWire>(body, c::V1_SCHEMA_QUEUE_JOB, 2, "v1 queue payload")? {
		JobVersionTwoWire::JobPayload {
			job_id,
			created_at_unix_micros,
			payload_json,
		} => Ok((
			job_id,
			parse_i64_decimal(&created_at_unix_micros)?,
			payload_json,
		)),
		JobVersionTwoWire::JobMetadata { .. } => {
			Err("expected v1 job payload record, found job metadata record".to_owned())
		}
	}
}

/// Explicit timeout specification for a newly enqueued `0.0.1-pre.14` queue job.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum V1NewJobTimeout {
	NoTimeout,
	ExpiresAfterMicros(i64),
}

/// Inputs for encoding a newly enqueued pending job in `0.0.1-pre.14` format.
pub(crate) struct NewV1QueueJob<'a> {
	pub(crate) id: [u8; 16],
	pub(crate) task_name: &'a str,
	pub(crate) payload_json: &'a str,
	pub(crate) max_retries: u32,
	pub(crate) timeout: V1NewJobTimeout,
	pub(crate) run_at_or_after: i64,
	pub(crate) dedupe_key: Option<&'a str>,
	pub(crate) now_micros: i64,
}

/// Encoded legacy Queue job bytes and index fields for v1 coexistence writes.
pub(crate) type EncodedV1QueueJob = (Vec<u8>, Option<Vec<u8>>, serde_json::Value);

/// Builds the exact `0.0.1-pre.14` `index_fields` projection for a queue job in any status.
fn encode_queue_job_index_fields(job: &DecodedV1Job) -> serde_json::Value {
	let mut fields = V1IndexFields::default();
	fields.text(c::V1_QUEUE_FIELD_STATUS_HEX, job.lifecycle.status_str());
	fields.text(c::V1_QUEUE_FIELD_TASK_NAME_HEX, &job.task_name);
	if matches!(job.lifecycle, V1JobLifecycle::Pending) {
		fields.timestamp(c::V1_QUEUE_FIELD_RUN_AT_OR_AFTER_HEX, job.run_at_or_after);
	}
	if let Some(owner) = job.lifecycle.worker_owner_id() {
		fields.text(c::V1_QUEUE_FIELD_WORKER_OWNER_ID_HEX, owner);
		fields.boolean(
			c::V1_QUEUE_FIELD_EXECUTION_STARTED_HEX,
			job.lifecycle.execution_started_at().is_some(),
		);
	}
	if let Some(heartbeat) = job.lifecycle.execution_heartbeat_at() {
		fields.timestamp(c::V1_QUEUE_FIELD_EXECUTION_HEARTBEAT_AT_HEX, heartbeat);
	}
	if let Some(finished) = job.lifecycle.finished_at() {
		fields.timestamp(c::V1_QUEUE_FIELD_FINISHED_AT_HEX, finished);
	}
	if let Some((_, dk)) = job.active_dedupe() {
		fields.text(c::V1_QUEUE_FIELD_ACTIVE_DEDUPE_KEY_HEX, dk);
	}
	fields.into_value()
}

/// Encodes an updated `DecodedV1Job` (in any lifecycle state) preserving its storage version
/// (`1` inline or `2` separate payload) and deriving exact `0.0.1-pre.14` `index_fields`.
pub(crate) fn encode_queue_job_body_and_index(
	job: &DecodedV1Job,
) -> Result<(Vec<u8>, serde_json::Value), String> {
	let retry_count = u32::try_from(job.retry_count)
		.map_err(|_| "v1 queue job retry_count must be nonnegative".to_owned())?;
	let max_retries = u32::try_from(job.max_retries)
		.map_err(|_| "v1 queue job max_retries must be nonnegative".to_owned())?;
	let ownership = match &job.lifecycle {
		V1JobLifecycle::Running {
			claim: V1JobClaim::NativePrivate(_),
			..
		} => OwnershipWire::NativePrivate {},
		V1JobLifecycle::Running {
			claim: V1JobClaim::RetiredPublished,
			..
		} => OwnershipWire::RetiredPublished {},
		_ => OwnershipWire::Inactive {},
	};
	let (payload_json, has_separate_payload) = match &job.payload {
		V1JobPayloadStorage::Inline(json) => (Some(json.clone()), false),
		V1JobPayloadStorage::SeparateRow => (None, true),
	};
	let wire = JobWire {
		id: job.id,
		task_name: job.task_name.clone(),
		payload_json,
		payload_encoding: job.payload_encoding.clone(),
		status: job.lifecycle.status_str().to_owned(),
		run_at_or_after_unix_micros: job.run_at_or_after.to_string(),
		last_error_msg: job.last_error.clone(),
		retry_count,
		max_retries,
		timeout: job.raw_timeout.clone(),
		dedupe_key: job.dedupe_key.clone(),
		worker_owner_id: job.lifecycle.worker_owner_id().map(str::to_owned),
		worker_claim_token: job.lifecycle.claim_token().copied().map(ClaimTokenWire),
		claimed_by_worker_at_unix_micros: job.lifecycle.claimed_at().map(|v| v.to_string()),
		execution_started_at_unix_micros: job
			.lifecycle
			.execution_started_at()
			.map(|v| v.to_string()),
		execution_heartbeat_at_unix_micros: job
			.lifecycle
			.execution_heartbeat_at()
			.map(|v| v.to_string()),
		finished_at_unix_micros: job.lifecycle.finished_at().map(|v| v.to_string()),
		created_at_unix_micros: job.created_at.to_string(),
		updated_at_unix_micros: job.updated_at.to_string(),
	};
	let body = if has_separate_payload {
		encode_doc(
			c::V1_SCHEMA_QUEUE_JOB,
			2,
			&JobVersionTwoWire::JobMetadata {
				ownership,
				job: Box::new(wire),
			},
			"v1 queue job metadata",
		)?
	} else {
		encode_doc(
			c::V1_SCHEMA_QUEUE_JOB,
			1,
			&JobVersionOneWire {
				ownership,
				job: wire,
			},
			"v1 inline queue job",
		)?
	};
	Ok((body, encode_queue_job_index_fields(job)))
}

/// Encodes a new pending Queue job into `(metadata_body, optional_payload_body, index_fields)`
/// matching `writer_version` (`1` = inline payload, `2` = separate payload record).
pub(crate) fn encode_queue_pending_job(
	writer_version: u32,
	input: &NewV1QueueJob<'_>,
) -> Result<EncodedV1QueueJob, String> {
	let raw_timeout = match input.timeout {
		V1NewJobTimeout::NoTimeout => V1TimeoutWire::NoTimeout {},
		V1NewJobTimeout::ExpiresAfterMicros(micros) => {
			if micros <= 0 {
				return Err("timeout duration must be positive".to_owned());
			}
			let secs = u64::try_from(micros / 1_000_000)
				.map_err(|_| "timeout seconds must be nonnegative".to_owned())?;
			let subsec_nanos = u32::try_from((micros % 1_000_000) * 1_000)
				.map_err(|_| "timeout subsec_nanos conversion failed".to_owned())?;
			V1TimeoutWire::ExpiresAfter {
				secs: secs.to_string(),
				subsec_nanos,
			}
		}
	};
	encode_queue_pending_job_with_wire(
		writer_version,
		input.id,
		input.task_name,
		input.payload_json,
		V1PayloadEncoding::OpaqueJson {},
		input.max_retries,
		raw_timeout,
		input.run_at_or_after,
		input.dedupe_key,
		input.now_micros,
	)
}

#[allow(
	clippy::too_many_arguments,
	reason = "internal queue encoder preserving exact v1 payload_encoding and timeout wire variants"
)]
pub(crate) fn encode_queue_pending_job_with_wire(
	writer_version: u32,
	id: [u8; 16],
	task_name: &str,
	payload_json: &str,
	payload_encoding: V1PayloadEncoding,
	max_retries: u32,
	raw_timeout: V1TimeoutWire,
	run_at_or_after: i64,
	dedupe_key: Option<&str>,
	now_micros: i64,
) -> Result<EncodedV1QueueJob, String> {
	let (timeout_kind, timeout_micros) = decode_timeout_wire(raw_timeout.clone())?;
	let max_retries_i32 = i32::try_from(max_retries)
		.map_err(|_| "v1 queue job max_retries exceeds i32::MAX".to_owned())?;
	let payload = match writer_version {
		1 => V1JobPayloadStorage::Inline(payload_json.to_owned()),
		2 => V1JobPayloadStorage::SeparateRow,
		other => return Err(format!("unsupported v1 queue job writer version {other}")),
	};
	let has_separate_payload = matches!(payload, V1JobPayloadStorage::SeparateRow);
	let decoded = DecodedV1Job {
		id,
		task_name: task_name.to_owned(),
		payload,
		payload_encoding,
		dedupe_key: dedupe_key.map(str::to_owned),
		run_at_or_after,
		retry_count: 0,
		max_retries: max_retries_i32,
		timeout_kind,
		timeout_micros,
		raw_timeout,
		lifecycle: V1JobLifecycle::Pending,
		last_error: None,
		created_at: now_micros,
		updated_at: now_micros,
	};
	let (meta_body, index_fields) = encode_queue_job_body_and_index(&decoded)?;
	let payload_body = has_separate_payload
		.then(|| {
			encode_doc(
				c::V1_SCHEMA_QUEUE_JOB,
				2,
				&JobVersionTwoWire::JobPayload {
					job_id: id,
					created_at_unix_micros: now_micros.to_string(),
					payload_json: payload_json.to_owned(),
				},
				"v1 queue job payload",
			)
		})
		.transpose()?;
	Ok((meta_body, payload_body, index_fields))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ActiveDedupeWire {
	task_name: String,
	dedupe_key: String,
	job_id: [u8; SORTABLE_ID_LEN],
}

/// Encodes a V1 queue deduplication key as an ordered pair of length-prefixed UTF-8 strings.
pub fn encode_active_dedupe_key(task_name: &str, dedupe_key: &str) -> Result<Vec<u8>, String> {
	let task = task_name.as_bytes();
	let dedupe = dedupe_key.as_bytes();
	let task_len =
		u32::try_from(task.len()).map_err(|_| "task_name length exceeds u32".to_owned())?;
	let dedupe_len =
		u32::try_from(dedupe.len()).map_err(|_| "dedupe_key length exceeds u32".to_owned())?;
	let mut bytes = Vec::with_capacity(9 + task.len() + dedupe.len());
	bytes.push(1);
	bytes.extend_from_slice(&task_len.to_be_bytes());
	bytes.extend_from_slice(task);
	bytes.extend_from_slice(&dedupe_len.to_be_bytes());
	bytes.extend_from_slice(dedupe);
	Ok(bytes)
}

/// Encodes the V1 active deduplication mapping from a task and deduplication key to its owner.
pub fn encode_active_dedupe_body(
	task_name: &str,
	dedupe_key: &str,
	job_id: [u8; 16],
) -> Result<Vec<u8>, String> {
	encode_doc(
		c::V1_SCHEMA_QUEUE_ACTIVE_DEDUPE,
		1,
		&ActiveDedupeWire {
			task_name: task_name.to_owned(),
			dedupe_key: dedupe_key.to_owned(),
			job_id,
		},
		"v1 active_dedupe",
	)
}

pub(crate) fn decode_active_dedupe_body(
	record_key: &[u8],
	body: &[u8],
) -> Result<[u8; 16], String> {
	let wire: ActiveDedupeWire = decode_doc(
		body,
		c::V1_SCHEMA_QUEUE_ACTIVE_DEDUPE,
		1,
		"v1 active_dedupe",
	)?;
	if encode_active_dedupe_key(&wire.task_name, &wire.dedupe_key)? != record_key {
		return Err(
			"v1 active dedupe record key does not match encoded task and dedupe key".to_owned(),
		);
	}
	Ok(wire.job_id)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DeadLetterWire {
	id: [u8; SORTABLE_ID_LEN],
	original_job_id: [u8; SORTABLE_ID_LEN],
	task_name: String,
	payload_json: String,
	payload_encoding: V1PayloadEncoding,
	#[serde(rename = "last_error_message")]
	last_error_msg: String,
	retry_count: u32,
	max_retries: u32,
	timeout: V1TimeoutWire,
	#[serde(deserialize_with = "deserialize_required_option")]
	dedupe_key: Option<String>,
	reason: String,
	dead_lettered_at_unix_micros: String,
	created_at_unix_micros: String,
	updated_at_unix_micros: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DeadLetterOriginalWire {
	original_job_id: [u8; SORTABLE_ID_LEN],
	dead_letter_id: [u8; SORTABLE_ID_LEN],
}

/// Decoded `0.0.1-pre.14` Queue dead-letter record.
pub(crate) struct DecodedV1DeadLetter {
	pub(crate) id: [u8; 16],
	pub(crate) original_job_id: [u8; 16],
	pub(crate) task_name: String,
	pub(crate) payload_json: String,
	pub(crate) payload_encoding: V1PayloadEncoding,
	pub(crate) dedupe_key: Option<String>,
	pub(crate) retry_count: i32,
	pub(crate) max_retries: i32,
	pub(crate) timeout_kind: i16,
	pub(crate) timeout_micros: Option<i64>,
	pub(crate) raw_timeout: V1TimeoutWire,
	pub(crate) last_error: Option<String>,
	pub(crate) reason_code: i16,
	pub(crate) dead_lettered_at: i64,
	pub(crate) created_at: i64,
}

pub(crate) fn decode_queue_dead_letter_body(
	record_key: &[u8],
	body: &[u8],
) -> Result<DecodedV1DeadLetter, String> {
	let wire: DeadLetterWire =
		decode_doc(body, c::V1_SCHEMA_QUEUE_DEAD_LETTER, 1, "v1 dead letter")?;
	if wire.id.as_slice() != record_key {
		return Err("v1 dead letter record key does not match encoded dead letter id".to_owned());
	}
	let raw_timeout = wire.timeout.clone();
	let (timeout_kind, timeout_micros) = decode_timeout_wire(wire.timeout)?;
	let reason_code = parse_dead_letter_reason_code(&wire.reason)?;
	let retry_count = i32::try_from(wire.retry_count)
		.map_err(|_| "v1 dead letter retry_count exceeds i32::MAX".to_owned())?;
	let max_retries = i32::try_from(wire.max_retries)
		.map_err(|_| "v1 dead letter max_retries exceeds i32::MAX".to_owned())?;
	Ok(DecodedV1DeadLetter {
		id: wire.id,
		original_job_id: wire.original_job_id,
		task_name: wire.task_name,
		payload_json: wire.payload_json,
		payload_encoding: wire.payload_encoding,
		dedupe_key: wire.dedupe_key,
		retry_count,
		max_retries,
		timeout_kind,
		timeout_micros,
		raw_timeout,
		last_error: Some(wire.last_error_msg),
		reason_code,
		dead_lettered_at: parse_i64_decimal(&wire.dead_lettered_at_unix_micros)?,
		created_at: parse_i64_decimal(&wire.created_at_unix_micros)?,
	})
}

/// Encodes a `DecodedV1DeadLetter` into a `0.0.1-pre.14` `paranoid.queue.dead-letter` document
/// body and exact `index_fields`.
pub(crate) fn encode_queue_dead_letter_body_and_index(
	dead_letter: &DecodedV1DeadLetter,
	updated_at: i64,
) -> Result<(Vec<u8>, serde_json::Value), String> {
	let retry_count = u32::try_from(dead_letter.retry_count)
		.map_err(|_| "v1 dead letter retry_count must be nonnegative".to_owned())?;
	let max_retries = u32::try_from(dead_letter.max_retries)
		.map_err(|_| "v1 dead letter max_retries must be nonnegative".to_owned())?;
	let body = encode_doc(
		c::V1_SCHEMA_QUEUE_DEAD_LETTER,
		1,
		&DeadLetterWire {
			id: dead_letter.id,
			original_job_id: dead_letter.original_job_id,
			task_name: dead_letter.task_name.clone(),
			payload_json: dead_letter.payload_json.clone(),
			payload_encoding: dead_letter.payload_encoding.clone(),
			last_error_msg: dead_letter.last_error.clone().unwrap_or_default(),
			retry_count,
			max_retries,
			timeout: dead_letter.raw_timeout.clone(),
			dedupe_key: dead_letter.dedupe_key.clone(),
			reason: dead_letter_reason_code_to_str(dead_letter.reason_code)?.to_owned(),
			dead_lettered_at_unix_micros: dead_letter.dead_lettered_at.to_string(),
			created_at_unix_micros: dead_letter.created_at.to_string(),
			updated_at_unix_micros: updated_at.to_string(),
		},
		"v1 dead letter",
	)?;
	let mut fields = V1IndexFields::default();
	fields.text(c::V1_QUEUE_FIELD_TASK_NAME_HEX, &dead_letter.task_name);
	fields.bytes(
		c::V1_QUEUE_FIELD_ORIGINAL_JOB_ID_HEX,
		&dead_letter.original_job_id,
	);
	fields.timestamp(
		c::V1_QUEUE_FIELD_DEAD_LETTERED_AT_HEX,
		dead_letter.dead_lettered_at,
	);
	Ok((body, fields.into_value()))
}

pub(crate) fn validate_queue_dead_letter_original(
	dead_letter: &DecodedV1DeadLetter,
	body: &[u8],
) -> Result<(), String> {
	let wire: DeadLetterOriginalWire = decode_doc(
		body,
		c::V1_SCHEMA_QUEUE_DEAD_LETTER_ORIGINAL,
		1,
		"v1 dead letter original",
	)?;
	if wire.original_job_id != dead_letter.original_job_id || wire.dead_letter_id != dead_letter.id
	{
		return Err("v1 dead letter original mapping disagrees with dead letter".to_owned());
	}
	Ok(())
}

/// Encodes a `0.0.1-pre.14` `paranoid.queue.dead-letter-original` mapping body.
pub(crate) fn encode_queue_dead_letter_original_body(
	original_job_id: [u8; 16],
	dead_letter_id: [u8; 16],
) -> Result<Vec<u8>, String> {
	encode_doc(
		c::V1_SCHEMA_QUEUE_DEAD_LETTER_ORIGINAL,
		1,
		&DeadLetterOriginalWire {
			original_job_id,
			dead_letter_id,
		},
		"v1 dead letter original",
	)
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum PauseWire {
	Global {},
	Task { task: String },
}

/// Encodes a `0.0.1-pre.14` queue pause key (`None` = global, `Some(task)` = per-task).
pub(crate) fn encode_queue_pause_key(task_name: Option<&str>) -> Vec<u8> {
	match task_name {
		None => vec![
			c::V1_QUEUE_PAUSE_KEY_VERSION,
			c::V1_QUEUE_PAUSE_KEY_GLOBAL_TAG,
		],
		Some(task) => {
			let mut key = Vec::with_capacity(2 + task.len());
			key.push(c::V1_QUEUE_PAUSE_KEY_VERSION);
			key.push(c::V1_QUEUE_PAUSE_KEY_TASK_TAG);
			key.extend_from_slice(task.as_bytes());
			key
		}
	}
}

/// Encodes a `0.0.1-pre.14` queue pause key, body, and exact `index_fields`.
pub(crate) fn encode_queue_pause_key_body_and_index(
	task_name: Option<&str>,
) -> Result<(Vec<u8>, Vec<u8>, serde_json::Value), String> {
	let key = encode_queue_pause_key(task_name);
	let mut fields = V1IndexFields::default();
	let wire = match task_name {
		None => PauseWire::Global {},
		Some(task) => {
			fields.text(c::V1_QUEUE_FIELD_TASK_NAME_HEX, task);
			PauseWire::Task {
				task: task.to_owned(),
			}
		}
	};
	let body = encode_doc(c::V1_SCHEMA_QUEUE_PAUSE, 1, &wire, "v1 queue pause")?;
	Ok((key, body, fields.into_value()))
}

pub(crate) fn decode_queue_pause_body(record_key: &[u8], body: &[u8]) -> Result<String, String> {
	let wire: PauseWire = decode_doc(body, c::V1_SCHEMA_QUEUE_PAUSE, 1, "v1 queue pause")?;
	let task = match &wire {
		PauseWire::Global {} => None,
		PauseWire::Task { task } => Some(task.as_str()),
	};
	if encode_queue_pause_key(task) != record_key {
		return Err("v1 queue pause record key does not match encoded scope".to_owned());
	}
	Ok(match task {
		None => c::QUEUE_PAUSE_GLOBAL_SCOPE_KEY.to_owned(),
		Some(task) => format!("{}{task}", c::QUEUE_PAUSE_TASK_SCOPE_PREFIX),
	})
}

const DEAD_LETTER_REASONS: [(i16, &str); 4] = [
	(
		c::QUEUE_DEAD_LETTER_REASON_CODE_MAX_RETRIES_EXCEEDED,
		c::QUEUE_DEAD_LETTER_REASON_MAX_RETRIES_EXCEEDED,
	),
	(
		c::QUEUE_DEAD_LETTER_REASON_CODE_PERMANENT_ERROR,
		c::QUEUE_DEAD_LETTER_REASON_PERMANENT_ERROR,
	),
	(
		c::QUEUE_DEAD_LETTER_REASON_CODE_OPERATOR_ACTION,
		c::QUEUE_DEAD_LETTER_REASON_OPERATOR_ACTION,
	),
	(
		c::QUEUE_DEAD_LETTER_REASON_CODE_EXECUTION_EXPIRED,
		c::QUEUE_DEAD_LETTER_REASON_EXECUTION_EXPIRED,
	),
];

fn parse_dead_letter_reason_code(reason: &str) -> Result<i16, String> {
	DEAD_LETTER_REASONS
		.iter()
		.find_map(|&(code, name)| (name == reason).then_some(code))
		.ok_or_else(|| format!("invalid v1 dead letter reason {reason:?}"))
}

fn dead_letter_reason_code_to_str(code: i16) -> Result<&'static str, String> {
	DEAD_LETTER_REASONS
		.iter()
		.find_map(|&(c_code, name)| (c_code == code).then_some(name))
		.ok_or_else(|| format!("invalid v1 dead letter reason code {code}"))
}

fn decode_timeout_wire(wire: V1TimeoutWire) -> Result<(i16, Option<i64>), String> {
	match wire {
		V1TimeoutWire::NoTimeout {} => Ok((c::QUEUE_TIMEOUT_KIND_NONE, None)),
		V1TimeoutWire::RegisteredDef {} => Err(
			"unsupported legacy v10 registered_def queue timeout; no active consumer retains registered_def rows"
				.to_owned(),
		),
		V1TimeoutWire::ExpiresAfter { secs, subsec_nanos } => Ok((
			c::QUEUE_TIMEOUT_KIND_DURATION,
			Some(duration_secs_nanos_to_positive_micros(
				parse_u64_decimal(&secs)?,
				subsec_nanos,
			)?),
		)),
	}
}
