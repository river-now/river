//! V1 throttler coexistence and backfill.

use crate::installation::mode::RuntimeMode;
use std::num::NonZeroU32;
use std::time::Duration;

use subtle::ConstantTimeEq;

use crate::ParanoidError;
use crate::contract::constants as c;
use crate::db::{AccessMode, Tx, Write, owned_portable_query};
use crate::fleet::acquisition_capability::AcquisitionCapability;
use crate::fleet::acquisition_capability::RenewalTokens;
use crate::fleet::gates::{
	RateCharge, charge_token_bucket, credit_units_to_v1_throttler_tokens, hash_gate_probe_token,
	refill_throttler_token_bucket, throttler_available_tokens, throttler_full_refill_duration,
	v1_throttler_tokens_to_credit_units,
};
use crate::fleet::throttler::settings::{PersistedThrottlerSettings, ThrottlerSettings};
use crate::fleet::throttler::{
	CircuitGrant, CircuitState, ThrottlerFinalization, ThrottlerTaskOutcome,
};
use crate::installation::context::RuntimeContext;
use crate::installation::format_fence::{check_row_format_version, write_format_version};
use crate::installation::layout::V1LegacyLayout;
use crate::upgrade::from_v1::V1BridgeError;
use crate::upgrade::from_v1::codec::{
	DecodedV1Slot, DecodedV1Throttler, V1ThrottlerActivity, V1ThrottlerCircuitConfig,
	V1ThrottlerCircuitState, V1ThrottlerConcurrencyConfig, V1ThrottlerPresentActivity,
	V1ThrottlerProbe, V1ThrottlerRateConfig, V1ThrottlerTokenBucket, decode_throttler_body,
	encode_throttler_body, throttler_key,
};
use crate::upgrade::from_v1::detect::{V1AppScopeKind, namespace_for_kind};
use crate::upgrade::from_v1::v1_table::{
	delete_app_row_returning, init_app_row_if_absent_now, insert_migrated_throttler_permits,
	lock_existing_app_row, read_app_row, upsert_permanent_row,
};

use c::V1_THROTTLER_MAX_SLOT_COUNT;
const V1_MIN_THROTTLER_ACTIVITY_TTL: Duration = Duration::from_secs(1);

pub(crate) fn validate_rate(
	rate: primitives_rs::rate_limit::token_bucket::Config,
) -> Result<(), V1BridgeError> {
	if !rate.refill_period.subsec_nanos().is_multiple_of(1000)
		|| rate.refill_period > crate::fleet::MAX_SETTINGS_DURATION
		|| throttler_full_refill_duration(crate::fleet::rate::ResolvedRateLimit(rate))
			> crate::fleet::MAX_SETTINGS_DURATION
	{
		return Err(V1BridgeError::precondition_failed(
			"throttler interval and full refill must fit V1 microsecond settings during coexistence",
		));
	}
	Ok(())
}

/// Status returned when reading a legacy `0.0.1-pre.14` Throttler.
pub(crate) enum V1ThrottlerStatusOutcome {
	Matched {
		available_tokens: f64,
		available_whole_tokens: u64,
		rate_capacity: f64,
		current_concurrency: u32,
		concurrency_capacity: u32,
		circuit_state: CircuitState,
		consecutive_failures: u32,
	},
	SettingsMismatch,
}

/// Outcome of a settings-checked write on a legacy `0.0.1-pre.14` Throttler.
pub(crate) enum V1ThrottlerMutationOutcome {
	Applied,
	SettingsMismatch,
}

/// Outcome of `try_acquire` on a legacy `0.0.1-pre.14` Throttler.
pub(crate) enum V1ThrottlerAcquireOutcome {
	Acquired {
		slot_index: Option<i32>,
		circuit: CircuitGrant<()>,
	},
	Throttled {
		retry_after: Option<Duration>,
	},
	CircuitOpen,
	SettingsMismatch,
}

fn first_free_slot(slots: &[DecodedV1Slot], capacity: i32) -> Option<i32> {
	(0..capacity).find(|&index| !slots.iter().any(|slot| slot.slot_index == index))
}

fn generate_epoch() -> Result<[u8; 32], V1BridgeError> {
	AcquisitionCapability::generate()
		.map(|cap| *cap.as_bytes())
		.map_err(|error| V1BridgeError::Decode(format!("randomness failed: {error}")))
}

async fn lock_or_init_app_row(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	namespace: Option<&[u8]>,
	legacy_key: &[u8],
	label: &'static str,
	init_body_fn: impl FnOnce() -> Result<Vec<u8>, String>,
) -> Result<(Vec<u8>, Vec<u8>, Option<i64>, i64), V1BridgeError> {
	if let Some(existing) = lock_existing_app_row(tx, &v1.app, namespace, legacy_key, label).await?
	{
		return Ok(existing);
	}
	let throttler_namespace = namespace.ok_or_else(|| {
		V1BridgeError::precondition_failed("the V1 installation has no throttler scope")
	})?;
	let init_body = init_body_fn().map_err(V1BridgeError::Decode)?;
	init_app_row_if_absent_now(
		tx,
		&v1.app,
		throttler_namespace,
		legacy_key,
		&init_body,
		label,
	)
	.await?;
	lock_existing_app_row(tx, &v1.app, namespace, legacy_key, label)
		.await?
		.ok_or_else(|| {
			V1BridgeError::Decode(
				"V1 throttler row disappeared immediately after insert".to_owned(),
			)
		})
}

fn throttler_matches_settings(throttler: &DecodedV1Throttler, settings: ThrottlerSettings) -> bool {
	let exact_micros_nanos = |nanos: u128, micros: i64| -> bool {
		u128::try_from(micros)
			.ok()
			.and_then(|value| value.checked_mul(1_000))
			== Some(nanos)
	};
	if throttler
		.rate
		.is_some_and(|r| !exact_micros_nanos(r.interval_nanos, r.interval_micros))
		|| throttler
			.concurrency
			.is_some_and(|c| !exact_micros_nanos(c.max_hold_nanos, c.max_hold_micros))
		|| throttler.circuit.is_some_and(|c| {
			!exact_micros_nanos(c.open_duration_nanos, c.open_duration_micros)
				|| !exact_micros_nanos(c.probe_max_hold_nanos, c.probe_max_hold_micros)
		}) {
		return false;
	}
	settings.matches_persisted(PersistedThrottlerSettings {
		rate_capacity: throttler.rate.map(|r| r.capacity),
		rate_tokens_per_interval: throttler.rate.map(|r| r.tokens_per_interval),
		rate_interval_micros: throttler.rate.map(|r| r.interval_micros),
		concurrency_capacity: throttler.concurrency.map(|c| c.capacity),
		concurrency_max_hold_micros: throttler.concurrency.map(|c| c.max_hold_micros),
		circuit_failure_threshold: throttler.circuit.map(|c| c.failure_threshold),
		circuit_open_duration_micros: throttler.circuit.map(|c| c.open_duration_micros),
		circuit_probe_max_hold_micros: throttler.circuit.map(|c| c.probe_max_hold_micros),
	})
}

fn scale_v1_throttler_activity_ttl_duration(duration: Duration) -> Duration {
	const V1_ACTIVITY_TTL_MULTIPLIER: u32 = 10;
	let max_duration = Duration::from_micros(i64::MAX as u64);
	duration
		.checked_mul(V1_ACTIVITY_TTL_MULTIPLIER)
		.unwrap_or(max_duration)
		.min(max_duration)
}

pub(super) fn throttler_activity_ttl_micros(settings: ThrottlerSettings) -> i64 {
	let mut ttl = V1_MIN_THROTTLER_ACTIVITY_TTL;
	if let Some(rate) = settings.rate() {
		ttl = ttl.max(scale_v1_throttler_activity_ttl_duration(
			throttler_full_refill_duration(rate),
		));
	}
	if let Some(concurrency) = settings.concurrency() {
		ttl = ttl.max(scale_v1_throttler_activity_ttl_duration(
			Duration::from_micros(concurrency.max_hold_micros().cast_unsigned()),
		));
	}
	if let Some(circ) = settings.circuit() {
		ttl = ttl.max(scale_v1_throttler_activity_ttl_duration(
			Duration::from_micros(circ.open_duration_micros().cast_unsigned()),
		));
		ttl = ttl.max(scale_v1_throttler_activity_ttl_duration(
			Duration::from_micros(circ.probe_max_hold_micros().cast_unsigned()),
		));
	}
	primitives_rs::time::duration_to_ceil_micros_i64(ttl).unwrap_or(i64::MAX)
}

fn new_v1_throttler_state(key: &str, settings: ThrottlerSettings) -> DecodedV1Throttler {
	DecodedV1Throttler {
		key: key.to_owned(),
		rate: settings.rate().map(|rate| V1ThrottlerRateConfig {
			capacity: rate.capacity() as i32,
			tokens_per_interval: rate.tokens_per_interval() as i32,
			interval_nanos: u128::from(rate.interval_micros().cast_unsigned()) * 1_000,
			interval_micros: rate.interval_micros(),
		}),
		concurrency: settings
			.concurrency()
			.map(|concurrency| V1ThrottlerConcurrencyConfig {
				capacity: concurrency.capacity() as i32,
				max_hold_nanos: u128::from(concurrency.max_hold_micros().cast_unsigned()) * 1_000,
				max_hold_micros: concurrency.max_hold_micros(),
			}),
		circuit: settings.circuit().map(|circ| V1ThrottlerCircuitConfig {
			failure_threshold: circ.failure_threshold() as i32,
			open_duration_nanos: u128::from(circ.open_duration_micros().cast_unsigned()) * 1_000,
			open_duration_micros: circ.open_duration_micros(),
			probe_max_hold_nanos: u128::from(circ.probe_max_hold_micros().cast_unsigned()) * 1_000,
			probe_max_hold_micros: circ.probe_max_hold_micros(),
		}),
		updated_at: 0,
		activity: V1ThrottlerActivity::Absent,
	}
}

fn bucket_credit_units(
	interval_micros: i64,
	bucket: V1ThrottlerTokenBucket,
) -> Result<u128, V1BridgeError> {
	v1_throttler_tokens_to_credit_units(interval_micros, bucket.whole, bucket.fraction_numerator)
		.ok_or_else(|| {
			V1BridgeError::Decode("v1 throttler rate bucket state is out of range".to_owned())
		})
}

fn ensure_live_v1_throttler_activity(
	throttler: &mut DecodedV1Throttler,
	settings: ThrottlerSettings,
	now_micros: i64,
) -> &mut V1ThrottlerPresentActivity {
	let expired = match &throttler.activity {
		V1ThrottlerActivity::Absent => true,
		V1ThrottlerActivity::Present(activity) => activity.expires_at <= now_micros,
	};
	if expired {
		throttler.updated_at = now_micros;
		throttler.activity = V1ThrottlerActivity::Present(Box::new(V1ThrottlerPresentActivity {
			expires_at: now_micros.saturating_add(throttler_activity_ttl_micros(settings)),
			updated_at: now_micros,
			token_bucket: settings.rate().map(|r| V1ThrottlerTokenBucket {
				whole: i64::from(r.capacity()),
				fraction_numerator: 0,
				refilled_at: now_micros,
			}),
			circuit_state: V1ThrottlerCircuitState::Closed {
				circuit_epoch: None,
			},
			consecutive_failures: 0,
			slots: Vec::new(),
		}));
	}
	match &mut throttler.activity {
		V1ThrottlerActivity::Present(activity) => activity,
		V1ThrottlerActivity::Absent => unreachable!("activity was just initialized"),
	}
}

#[allow(clippy::too_many_arguments)]
async fn save_v1_throttler(
	tx: &mut Tx<'_, Write>,
	v1: &V1LegacyLayout,
	namespace: &[u8],
	legacy_key: &[u8],
	throttler: &mut DecodedV1Throttler,
	settings: Option<ThrottlerSettings>,
	now_micros: i64,
	label: &'static str,
) -> Result<(), V1BridgeError> {
	if let (Some(settings), V1ThrottlerActivity::Present(activity)) =
		(settings, &mut throttler.activity)
	{
		activity.updated_at = now_micros;
		activity.expires_at = now_micros.saturating_add(throttler_activity_ttl_micros(settings));
	}
	throttler.updated_at = now_micros;
	let encoded = encode_throttler_body(throttler).map_err(V1BridgeError::Decode)?;
	upsert_permanent_row(
		tx, &v1.app, namespace, legacy_key, &encoded, now_micros, label,
	)
	.await
}

fn unused_throttler_status(settings: ThrottlerSettings) -> V1ThrottlerStatusOutcome {
	let rate_cap = settings.rate().map_or(0, |r| r.capacity());
	V1ThrottlerStatusOutcome::Matched {
		available_tokens: f64::from(rate_cap),
		available_whole_tokens: u64::from(rate_cap),
		rate_capacity: f64::from(rate_cap),
		current_concurrency: 0,
		concurrency_capacity: settings.concurrency().map_or(0, |c| c.capacity()),
		circuit_state: CircuitState::Closed,
		consecutive_failures: 0,
	}
}

fn compute_v1_throttler_status(
	throttler: &DecodedV1Throttler,
	settings: ThrottlerSettings,
	now_micros: i64,
) -> Result<V1ThrottlerStatusOutcome, V1BridgeError> {
	if !throttler_matches_settings(throttler, settings) {
		return Ok(V1ThrottlerStatusOutcome::SettingsMismatch);
	}
	let V1ThrottlerActivity::Present(activity) = &throttler.activity else {
		return Ok(unused_throttler_status(settings));
	};
	if activity.expires_at <= now_micros {
		return Ok(unused_throttler_status(settings));
	}
	let (available_tokens, available_whole_tokens, rate_capacity) = match settings.rate() {
		Some(rate) => {
			let bucket = activity.token_bucket.unwrap_or(V1ThrottlerTokenBucket {
				whole: i64::from(rate.capacity()),
				fraction_numerator: 0,
				refilled_at: now_micros,
			});
			let credit_units = bucket_credit_units(rate.interval_micros(), bucket)?;
			let (available, whole) =
				throttler_available_tokens(rate, credit_units, bucket.refilled_at, now_micros)
					.ok_or_else(|| {
						V1BridgeError::Decode(
							"v1 throttler rate bucket state is out of range".to_owned(),
						)
					})?;
			(available, whole, f64::from(rate.capacity()))
		}
		None => (0.0, 0, 0.0),
	};
	let current_concurrency = activity
		.slots
		.iter()
		.filter(|slot| slot.expires_at > now_micros)
		.count() as u32;
	let circuit_state = if settings.circuit().is_some() {
		match &activity.circuit_state {
			V1ThrottlerCircuitState::Closed { .. } => CircuitState::Closed,
			V1ThrottlerCircuitState::Open { .. } => CircuitState::Open,
			V1ThrottlerCircuitState::HalfOpen { probe, .. } if now_micros < probe.expires_at => {
				CircuitState::HalfOpen
			}
			V1ThrottlerCircuitState::HalfOpen { .. } => CircuitState::Open,
		}
	} else {
		CircuitState::Closed
	};
	Ok(V1ThrottlerStatusOutcome::Matched {
		available_tokens,
		available_whole_tokens,
		rate_capacity,
		current_concurrency,
		concurrency_capacity: settings.concurrency().map_or(0, |c| c.capacity()),
		circuit_state,
		consecutive_failures: u32::try_from(activity.consecutive_failures).unwrap_or(0),
	})
}

/// Reads throttler status in `V1Coexisting`. Outer `None` means not in v1 or cutover occurred.
pub(crate) async fn fetch_throttler_status_in_v1(
	tx: &mut Tx<'_, impl AccessMode>,
	ctx: &RuntimeContext,
	key: &str,
	settings: ThrottlerSettings,
) -> Result<Option<V1ThrottlerStatusOutcome>, V1BridgeError> {
	let Some(snapshot) = tx.v1_control() else {
		return Ok(None);
	};
	let namespace = namespace_for_kind(&snapshot.app_scopes, V1AppScopeKind::Throttler);
	let legacy_key = throttler_key(key);
	let outcome = match read_app_row(
		tx,
		&ctx.v1_layout.app,
		namespace,
		&legacy_key,
		c::THROTTLER_FETCH_STATUS_LABEL,
	)
	.await?
	{
		None => unused_throttler_status(settings),
		Some((body, _, updated_at, now_micros)) => {
			let throttler = decode_throttler_body(key, &body, updated_at.unwrap_or(now_micros))
				.map_err(V1BridgeError::Decode)?;
			compute_v1_throttler_status(&throttler, settings, now_micros)?
		}
	};
	Ok(Some(outcome))
}

/// Reads an unmigrated throttler status from legacy `paranoid_app` when `ctx.mode == V2Migrating`.
pub(crate) async fn read_v1_throttler_status_for_migrating(
	tx: &mut Tx<'_, impl AccessMode>,
	ctx: &RuntimeContext,
	key: &str,
) -> Result<Option<ImportedActivity>, V1BridgeError> {
	if tx.storage_mode() != RuntimeMode::V2Migrating {
		return Ok(None);
	}
	let bridge = tx.migrating_bridge();
	let namespace = namespace_for_kind(&bridge.app_scopes, V1AppScopeKind::Throttler);
	let legacy_key = throttler_key(key);
	let Some((body, _, updated_at, now_micros)) = read_app_row(
		tx,
		&ctx.v1_layout.app,
		namespace,
		&legacy_key,
		c::THROTTLER_FETCH_STATUS_LABEL,
	)
	.await?
	else {
		return Ok(None);
	};
	let throttler = decode_throttler_body(key, &body, updated_at.unwrap_or(now_micros))
		.map_err(V1BridgeError::Decode)?;
	Ok(Some(
		project_activity(&throttler, bridge.cutover_micros, now_micros)?.0,
	))
}

/// Resets a throttler in legacy `paranoid_app` in `V1Coexisting`.
pub(crate) async fn reset_throttler_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	key: &str,
	settings: ThrottlerSettings,
) -> Result<Option<V1ThrottlerMutationOutcome>, V1BridgeError> {
	let Some(snapshot) = tx.v1_control() else {
		return Ok(None);
	};
	let namespace = namespace_for_kind(&snapshot.app_scopes, V1AppScopeKind::Throttler);
	let legacy_key = throttler_key(key);
	let Some((namespace, body, updated_at, now_micros)) = lock_existing_app_row(
		tx,
		&ctx.v1_layout.app,
		namespace,
		&legacy_key,
		c::THROTTLER_RELEASE_LABEL,
	)
	.await?
	else {
		return Ok(Some(V1ThrottlerMutationOutcome::Applied));
	};
	let mut throttler = decode_throttler_body(key, &body, updated_at.unwrap_or(now_micros))
		.map_err(V1BridgeError::Decode)?;
	if !throttler_matches_settings(&throttler, settings) {
		return Ok(Some(V1ThrottlerMutationOutcome::SettingsMismatch));
	}
	throttler.activity = V1ThrottlerActivity::Absent;
	save_v1_throttler(
		tx,
		&ctx.v1_layout,
		&namespace,
		&legacy_key,
		&mut throttler,
		None,
		now_micros,
		c::THROTTLER_RELEASE_LABEL,
	)
	.await?;
	Ok(Some(V1ThrottlerMutationOutcome::Applied))
}

/// Manually opens or closes a throttler's circuit in legacy `paranoid_app` in `V1Coexisting`.
pub(crate) async fn set_throttler_circuit_manual_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	key: &str,
	settings: ThrottlerSettings,
	failure_threshold: u32,
	open: bool,
) -> Result<Option<V1ThrottlerMutationOutcome>, V1BridgeError> {
	let Some(snapshot) = tx.v1_control() else {
		return Ok(None);
	};
	let namespace = namespace_for_kind(&snapshot.app_scopes, V1AppScopeKind::Throttler);
	validate_concurrency(settings.concurrency())?;
	let legacy_key = throttler_key(key);
	let (namespace, body, updated_at, now_micros) = lock_or_init_app_row(
		tx,
		&ctx.v1_layout,
		namespace,
		&legacy_key,
		c::THROTTLER_RECORD_OUTCOME_LABEL,
		|| encode_throttler_body(&new_v1_throttler_state(key, settings)),
	)
	.await?;
	let mut throttler = decode_throttler_body(key, &body, updated_at.unwrap_or(now_micros))
		.map_err(V1BridgeError::Decode)?;
	if !throttler_matches_settings(&throttler, settings) {
		return Ok(Some(V1ThrottlerMutationOutcome::SettingsMismatch));
	}
	let activity = ensure_live_v1_throttler_activity(&mut throttler, settings, now_micros);
	if let Some(rate) = settings.rate()
		&& let Some(bucket_state) = activity.token_bucket
		&& let Some(credit_units) = v1_throttler_tokens_to_credit_units(
			rate.interval_micros(),
			bucket_state.whole,
			bucket_state.fraction_numerator,
		)
		&& let Some((refilled_units, refilled_at)) =
			refill_throttler_token_bucket(rate, credit_units, bucket_state.refilled_at, now_micros)
		&& let Some((whole, fraction_numerator)) =
			credit_units_to_v1_throttler_tokens(rate.interval_micros(), refilled_units)
	{
		activity.token_bucket = Some(V1ThrottlerTokenBucket {
			whole,
			fraction_numerator,
			refilled_at,
		});
	}
	let new_epoch = generate_epoch()?;
	if open {
		activity.circuit_state = V1ThrottlerCircuitState::Open {
			opened_at: Some(now_micros),
			circuit_epoch: Some(new_epoch),
		};
		activity.consecutive_failures = activity.consecutive_failures.max(failure_threshold as i32);
	} else {
		activity.circuit_state = V1ThrottlerCircuitState::Closed {
			circuit_epoch: Some(new_epoch),
		};
		activity.consecutive_failures = 0;
	}
	save_v1_throttler(
		tx,
		&ctx.v1_layout,
		&namespace,
		&legacy_key,
		&mut throttler,
		Some(settings),
		now_micros,
		c::THROTTLER_RECORD_OUTCOME_LABEL,
	)
	.await?;
	Ok(Some(V1ThrottlerMutationOutcome::Applied))
}

/// Attempts once to acquire a throttler permit in legacy `paranoid_app` in `V1Coexisting`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn acquire_throttler_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	key: &str,
	settings: ThrottlerSettings,
	cost: NonZeroU32,
	holder_id: Option<&str>,
	slot_capability: Option<&[u8; 32]>,
	probe_capability: Option<&[u8; 32]>,
) -> Result<Option<V1ThrottlerAcquireOutcome>, V1BridgeError> {
	let Some(snapshot) = tx.v1_control() else {
		return Ok(None);
	};
	let namespace = namespace_for_kind(&snapshot.app_scopes, V1AppScopeKind::Throttler);
	validate_concurrency(settings.concurrency())?;
	let legacy_key = throttler_key(key);
	let (namespace, body, updated_at, now_micros) = lock_or_init_app_row(
		tx,
		&ctx.v1_layout,
		namespace,
		&legacy_key,
		c::THROTTLER_ACQUIRE_LABEL,
		|| encode_throttler_body(&new_v1_throttler_state(key, settings)),
	)
	.await?;
	let mut throttler = decode_throttler_body(key, &body, updated_at.unwrap_or(now_micros))
		.map_err(V1BridgeError::Decode)?;
	if !throttler_matches_settings(&throttler, settings) {
		return Ok(Some(V1ThrottlerAcquireOutcome::SettingsMismatch));
	}
	let activity = ensure_live_v1_throttler_activity(&mut throttler, settings, now_micros);

	// 1. Check circuit gate.
	let mut grant = CircuitGrant::Disabled;
	if let Some(circuit) = settings.circuit() {
		match &mut activity.circuit_state {
			V1ThrottlerCircuitState::Closed { circuit_epoch } => {
				let epoch = match *circuit_epoch {
					Some(epoch) => epoch,
					None => *circuit_epoch.insert(generate_epoch()?),
				};
				grant = CircuitGrant::Closed(epoch);
			}
			V1ThrottlerCircuitState::Open { opened_at, .. } => {
				if opened_at.is_some_and(|at| {
					now_micros < at.saturating_add(circuit.open_duration_micros())
				}) {
					return Ok(Some(V1ThrottlerAcquireOutcome::CircuitOpen));
				}
				grant = CircuitGrant::Probe(());
			}
			V1ThrottlerCircuitState::HalfOpen {
				opened_at, probe, ..
			} => {
				if now_micros < probe.expires_at
					|| opened_at.is_some_and(|at| {
						now_micros < at.saturating_add(circuit.open_duration_micros())
					}) {
					return Ok(Some(V1ThrottlerAcquireOutcome::CircuitOpen));
				}
				grant = CircuitGrant::Probe(());
			}
		}
	}

	// 2. Check rate limit without mutating on denial.
	let next_bucket = if let Some(rate) = settings.rate() {
		let bucket = activity.token_bucket.unwrap_or(V1ThrottlerTokenBucket {
			whole: i64::from(rate.capacity()),
			fraction_numerator: 0,
			refilled_at: now_micros,
		});
		let credit_units = bucket_credit_units(rate.interval_micros(), bucket)?;
		match charge_token_bucket(rate, credit_units, bucket.refilled_at, now_micros, cost)
			.ok_or_else(|| {
				V1BridgeError::Decode("v1 throttler rate bucket state is out of range".to_owned())
			})? {
			RateCharge::Allowed {
				credit_units,
				refilled_at_micros,
			} => {
				let (whole, fraction_numerator) =
					credit_units_to_v1_throttler_tokens(rate.interval_micros(), credit_units)
						.ok_or_else(|| {
							V1BridgeError::Decode(
								"v1 throttler rate bucket state is out of range".to_owned(),
							)
						})?;
				Some(V1ThrottlerTokenBucket {
					whole,
					fraction_numerator,
					refilled_at: refilled_at_micros,
				})
			}
			RateCharge::Denied { retry_after } => {
				return Ok(Some(V1ThrottlerAcquireOutcome::Throttled {
					retry_after: Some(retry_after),
				}));
			}
		}
	} else {
		None
	};

	// 3. Check concurrency slots.
	activity.slots.retain(|slot| slot.expires_at > now_micros);
	let chosen_slot = if let Some(concurrency) = settings.concurrency() {
		let Some(slot_index) = first_free_slot(&activity.slots, concurrency.capacity() as i32)
		else {
			return Ok(Some(V1ThrottlerAcquireOutcome::Throttled {
				retry_after: None,
			}));
		};
		Some((slot_index, concurrency.max_hold_micros()))
	} else {
		None
	};

	// 4. Commit mutations.
	if let Some(charged) = next_bucket {
		activity.token_bucket = Some(charged);
	}
	let slot_index = if let Some((slot_index, max_hold)) = chosen_slot {
		let holder = holder_id.ok_or_else(|| {
			V1BridgeError::Decode("throttler concurrency acquisition requires holder_id".to_owned())
		})?;
		let cap_bytes = slot_capability.ok_or_else(|| {
			V1BridgeError::Decode(
				"throttler concurrency acquisition requires slot capability".to_owned(),
			)
		})?;
		activity.slots.push(DecodedV1Slot {
			slot_index,
			holder_id: holder.to_owned(),
			capability_token: *cap_bytes,
			expires_at: now_micros.saturating_add(max_hold),
			updated_at: now_micros,
		});
		Some(slot_index)
	} else {
		None
	};
	if matches!(grant, CircuitGrant::Probe(())) {
		let circuit = settings
			.circuit()
			.expect("probe acquisition requires circuit settings");
		let holder = holder_id.ok_or_else(|| {
			V1BridgeError::Decode("throttler probe acquisition requires holder_id".to_owned())
		})?;
		let probe_bytes = probe_capability.ok_or_else(|| {
			V1BridgeError::Decode("throttler probe acquisition requires probe token".to_owned())
		})?;
		let (opened_at, existing_epoch) = match &activity.circuit_state {
			V1ThrottlerCircuitState::Open {
				opened_at,
				circuit_epoch,
			} => (*opened_at, *circuit_epoch),
			V1ThrottlerCircuitState::HalfOpen {
				opened_at,
				circuit_epoch,
				..
			} => (*opened_at, Some(*circuit_epoch)),
			V1ThrottlerCircuitState::Closed { circuit_epoch } => (None, *circuit_epoch),
		};
		let circuit_epoch = match existing_epoch {
			Some(epoch) => epoch,
			None => generate_epoch()?,
		};
		activity.circuit_state = V1ThrottlerCircuitState::HalfOpen {
			opened_at,
			circuit_epoch,
			probe: V1ThrottlerProbe {
				holder_id: holder.to_owned(),
				token: *probe_bytes,
				expires_at: now_micros.saturating_add(circuit.probe_max_hold_micros()),
			},
		};
	}
	save_v1_throttler(
		tx,
		&ctx.v1_layout,
		&namespace,
		&legacy_key,
		&mut throttler,
		Some(settings),
		now_micros,
		c::THROTTLER_ACQUIRE_LABEL,
	)
	.await?;
	Ok(Some(V1ThrottlerAcquireOutcome::Acquired {
		slot_index,
		circuit: grant,
	}))
}

/// Renews a half-open circuit probe in legacy `paranoid_app` in `V1Coexisting`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn renew_throttler_probe_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	key: &str,
	settings: ThrottlerSettings,
	current_token: &[u8; 32],
	next_token: &[u8; 32],
	probe_max_hold_micros: i64,
) -> Result<Option<bool>, V1BridgeError> {
	let Some(snapshot) = tx.v1_control() else {
		return Ok(None);
	};
	let namespace = namespace_for_kind(&snapshot.app_scopes, V1AppScopeKind::Throttler);
	let legacy_key = throttler_key(key);
	let Some((namespace, body, updated_at, now_micros)) = lock_existing_app_row(
		tx,
		&ctx.v1_layout.app,
		namespace,
		&legacy_key,
		c::THROTTLER_RENEW_LABEL,
	)
	.await?
	else {
		return Ok(Some(false));
	};
	let mut throttler = decode_throttler_body(key, &body, updated_at.unwrap_or(now_micros))
		.map_err(V1BridgeError::Decode)?;
	let V1ThrottlerActivity::Present(activity) = &mut throttler.activity else {
		return Ok(Some(false));
	};
	if activity.expires_at <= now_micros {
		return Ok(Some(false));
	}
	let V1ThrottlerCircuitState::HalfOpen { probe, .. } = &mut activity.circuit_state else {
		return Ok(Some(false));
	};
	if probe.expires_at <= now_micros || !bool::from(probe.token.ct_eq(current_token)) {
		return Ok(Some(false));
	}
	probe.token = *next_token;
	probe.expires_at = now_micros.saturating_add(probe_max_hold_micros);
	save_v1_throttler(
		tx,
		&ctx.v1_layout,
		&namespace,
		&legacy_key,
		&mut throttler,
		Some(settings),
		now_micros,
		c::THROTTLER_RENEW_LABEL,
	)
	.await?;
	Ok(Some(true))
}

/// Finalizes a throttler outcome and releases its concurrency slot / probe in `V1Coexisting`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn finalize_throttler_in_v1(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	key: &str,
	settings: ThrottlerSettings,
	slot: Option<(i32, &[u8; 32])>,
	grant: CircuitGrant<RenewalTokens<&[u8; 32]>>,
	outcome: ThrottlerTaskOutcome,
) -> Result<Option<ThrottlerFinalization>, V1BridgeError> {
	let Some(snapshot) = tx.v1_control() else {
		return Ok(None);
	};
	let namespace = namespace_for_kind(&snapshot.app_scopes, V1AppScopeKind::Throttler);
	let legacy_key = throttler_key(key);
	let missing = match grant {
		CircuitGrant::Disabled if slot.is_none() => ThrottlerFinalization::Complete,
		CircuitGrant::Disabled => ThrottlerFinalization::SlotLost,
		_ => ThrottlerFinalization::CircuitLost,
	};
	let Some((namespace, body, updated_at, now_micros)) = lock_existing_app_row(
		tx,
		&ctx.v1_layout.app,
		namespace,
		&legacy_key,
		c::THROTTLER_RECORD_OUTCOME_LABEL,
	)
	.await?
	else {
		return Ok(Some(missing));
	};
	let mut throttler = decode_throttler_body(key, &body, updated_at.unwrap_or(now_micros))
		.map_err(V1BridgeError::Decode)?;
	let V1ThrottlerActivity::Present(activity) = &mut throttler.activity else {
		return Ok(Some(missing));
	};
	if activity.expires_at <= now_micros {
		return Ok(Some(missing));
	}
	let mut owned = ThrottlerFinalization::Complete;
	let mut changed = false;
	if let Some((slot_index, token)) = slot {
		if let Some(pos) = activity
			.slots
			.iter()
			.position(|s| s.slot_index == slot_index && bool::from(s.capability_token.ct_eq(token)))
		{
			activity.slots.remove(pos);
			changed = true;
		} else {
			owned = ThrottlerFinalization::SlotLost;
		}
	}
	if let Some(circuit) = settings.circuit() {
		if let CircuitGrant::Probe(probe_token) = grant {
			let requires_live_probe = matches!(
				outcome,
				ThrottlerTaskOutcome::Succeeded | ThrottlerTaskOutcome::Failed
			);
			let matched = match &activity.circuit_state {
				V1ThrottlerCircuitState::HalfOpen {
					opened_at,
					circuit_epoch,
					probe,
				} if probe_token.matches(|token| probe.token.ct_eq(*token))
					&& (!requires_live_probe || probe.expires_at > now_micros) =>
				{
					Some((*opened_at, *circuit_epoch))
				}
				_ => None,
			};
			if let Some((opened_at, existing_epoch)) = matched {
				changed = true;
				match outcome {
					ThrottlerTaskOutcome::Succeeded => {
						activity.circuit_state = V1ThrottlerCircuitState::Closed {
							circuit_epoch: Some(generate_epoch()?),
						};
						activity.consecutive_failures = 0;
					}
					ThrottlerTaskOutcome::Failed => {
						activity.circuit_state = V1ThrottlerCircuitState::Open {
							opened_at: Some(now_micros),
							circuit_epoch: Some(generate_epoch()?),
						};
						activity.consecutive_failures = activity
							.consecutive_failures
							.saturating_add(1)
							.max(circuit.failure_threshold() as i32);
					}
					ThrottlerTaskOutcome::NotExecuted => {
						activity.circuit_state = V1ThrottlerCircuitState::Open {
							opened_at,
							circuit_epoch: Some(existing_epoch),
						};
					}
				}
			} else {
				owned = ThrottlerFinalization::CircuitLost;
			}
		} else if let CircuitGrant::Closed(epoch) = grant
			&& let V1ThrottlerCircuitState::Closed {
				circuit_epoch: Some(current),
			} = &activity.circuit_state
			&& bool::from(epoch.ct_eq(current))
		{
			match outcome {
				ThrottlerTaskOutcome::Succeeded if activity.consecutive_failures != 0 => {
					activity.consecutive_failures = 0;
					changed = true;
				}
				ThrottlerTaskOutcome::Failed => {
					activity.consecutive_failures = activity.consecutive_failures.saturating_add(1);
					if activity.consecutive_failures >= circuit.failure_threshold() as i32 {
						activity.circuit_state = V1ThrottlerCircuitState::Open {
							opened_at: Some(now_micros),
							circuit_epoch: Some(generate_epoch()?),
						};
					}
					changed = true;
				}
				_ => {}
			}
		} else if !matches!(outcome, ThrottlerTaskOutcome::NotExecuted) {
			owned = ThrottlerFinalization::CircuitLost;
		}
	}
	if changed {
		save_v1_throttler(
			tx,
			&ctx.v1_layout,
			&namespace,
			&legacy_key,
			&mut throttler,
			Some(settings),
			now_micros,
			c::THROTTLER_RECORD_OUTCOME_LABEL,
		)
		.await?;
	}
	Ok(Some(owned))
}

/// Atomically moves one unmigrated Throttler from legacy `paranoid_app` into gate activity
/// and `paranoid_gate_permits` when `ctx.mode == V2Migrating`.
pub(crate) async fn lazy_migrate_throttler(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	key: &str,
) -> Result<(), ParanoidError> {
	if tx.storage_mode() != RuntimeMode::V2Migrating {
		return Ok(());
	}
	let bridge = tx.migrating_bridge();
	let namespace = namespace_for_kind(&bridge.app_scopes, V1AppScopeKind::Throttler);
	let legacy_key = throttler_key(key);
	let Some((body, _, updated_at, now_micros)) =
		delete_app_row_returning(tx, &ctx.v1_layout.app, namespace, &legacy_key, "throttler")
			.await?
	else {
		return Ok(());
	};
	let throttler =
		decode_throttler_body(key, &body, updated_at).map_err(ParanoidError::invalid_state)?;
	insert_migrated_throttler(tx, ctx, &throttler, now_micros).await
}

/// Inserts one decoded v1 Throttler (and its live slots, hashing probe and permit capability
/// tokens with the same derivation as native writes) into
/// native gate activity and permits, resetting activity that expired before cutover.
pub(crate) async fn insert_migrated_throttler(
	tx: &mut Tx<'_, Write>,
	ctx: &RuntimeContext,
	throttler: &DecodedV1Throttler,
	now_micros: i64,
) -> Result<(), ParanoidError> {
	let format_version = write_format_version();
	let gate_kind = c::GATE_KIND_THROTTLER;
	let (projected, slots) =
		project_activity(throttler, tx.migrating_bridge().cutover_micros, now_micros)?;
	// A coexistence binding carries the exact generation that first
	// governed this resource. No separate balance exists before this write.
	let insert_throttler_sql = audited_sql!(
		"INSERT INTO {table} AS target (kind, group_name, bucket_key, generation, format_version, imported_capacity, imported_refill, imported_interval_nanos, \
         credit_units, refilled_at, expires_at, circuit_state, consecutive_failures, opened_at,probe_holder_id,probe_token_hash,probe_expires_at,circuit_epoch,imported_slots) \
         VALUES ({gate_kind},$1,$2,0,{format_version},$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16) \
         ON CONFLICT(kind,bucket_key) WHERE kind OPERATOR(pg_catalog.<>) {limiter} DO UPDATE SET \
          credit_units=EXCLUDED.credit_units,refilled_at=EXCLUDED.refilled_at, expires_at=EXCLUDED.expires_at, \
          circuit_state=EXCLUDED.circuit_state,consecutive_failures=EXCLUDED.consecutive_failures,opened_at=EXCLUDED.opened_at, \
          probe_holder_id=EXCLUDED.probe_holder_id,probe_token_hash=EXCLUDED.probe_token_hash,probe_expires_at=EXCLUDED.probe_expires_at, \
          circuit_epoch=EXCLUDED.circuit_epoch,format_version=EXCLUDED.format_version \
         WHERE target.expires_at IS NULL AND target.format_version OPERATOR(pg_catalog.>=) 1 AND target.format_version OPERATOR(pg_catalog.<=) {max_format}",
		table = &ctx.layout.gate_activity,
		gate_kind = &gate_kind,
		format_version = &format_version,
		max_format = &c::MAX_SUPPORTED_FORMAT_VERSION,
		limiter = &c::GATE_KIND_RATE_LIMITER,
	);
	let updated = tx
		.exec(
			c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
			owned_portable_query(insert_throttler_sql)
				.bind_validated(c::UNBOUND_GATE_POLICY)
				.bind_validated(throttler.key.as_bytes())
				.bind_validated(projected.capacity)
				.bind_validated(projected.refill)
				.bind_validated(projected.interval.as_ref().map(|bytes| bytes.as_slice()))
				.bind_validated(projected.credit.as_ref().map(|bytes| bytes.as_slice()))
				.bind_validated(projected.refilled)
				.bind_validated(projected.expires)
				.bind_validated(projected.state)
				.bind_validated(projected.failures)
				.bind_validated(projected.opened)
				.bind_validated(projected.holder)
				.bind_validated(projected.probe.as_ref().map(|bytes| bytes.as_slice()))
				.bind_validated(projected.probe_expiry)
				.bind_validated(projected.epoch.as_ref().map(|bytes| bytes.as_slice()))
				.bind_validated(projected.slots),
		)
		.await?;
	if updated.rows_affected() != 1 {
		// The rejected ON CONFLICT update still holds the row lock. Use a
		// fresh snapshot to cover a row committed while the insert waited.
		let conflict = audited_sql!(
			"SELECT format_version FROM {table} WHERE kind OPERATOR(pg_catalog.=) {gate_kind} \
			 AND bucket_key OPERATOR(pg_catalog.=) $1",
			table = &ctx.layout.gate_activity,
			gate_kind = &gate_kind,
		);
		let version: i16 = tx
			.fetch_one_scalar(
				c::DB_UPGRADE_BACKFILL_BATCH_LABEL,
				owned_portable_query(conflict).bind_validated(throttler.key.as_bytes()),
			)
			.await?;
		check_row_format_version(version)?;
		return Err(ParanoidError::invalid_state(
			"unexpected activity at V1 gate identity",
		));
	}
	insert_migrated_throttler_permits(tx, ctx, &throttler.key, slots, now_micros).await?;
	Ok(())
}

/// One projection for read-only status, lazy migration and bounded backfill.
pub(crate) struct ImportedActivity {
	pub capacity: Option<i32>,
	pub refill: Option<i32>,
	pub interval: Option<[u8; 16]>,
	pub credit: Option<[u8; 16]>,
	pub refilled: Option<i64>,
	pub expires: i64,
	pub slots: Option<i32>,
	pub live_slots: i64,
	pub state: i16,
	pub failures: i32,
	pub opened: Option<i64>,
	pub holder: Option<String>,
	pub probe: Option<[u8; 32]>,
	pub probe_expiry: Option<i64>,
	pub epoch: Option<[u8; 32]>,
}

fn project_activity(
	throttler: &DecodedV1Throttler,
	cutover_micros: i64,
	now_micros: i64,
) -> Result<(ImportedActivity, &[DecodedV1Slot]), V1BridgeError> {
	// A native policy change between cutover and migration can extend a
	// bucket's life beyond its former expiration. The V1 clock stops at
	// cutover. Native policy replay decides what happened afterwards.
	let live_activity = match &throttler.activity {
		V1ThrottlerActivity::Present(activity) if activity.expires_at > cutover_micros => {
			Some(activity.as_ref())
		}
		_ => None,
	};
	let (rate_credit_units, rate_refilled_at) = match throttler.rate {
		Some(r) => {
			if r.capacity <= 0 || r.interval_micros <= 0 {
				return Err(V1BridgeError::Decode(
					"v1 throttler rate configuration is out of range".to_owned(),
				));
			}
			let max_credit =
				v1_throttler_tokens_to_credit_units(r.interval_micros, i64::from(r.capacity), 0)
					.ok_or_else(|| {
						V1BridgeError::Decode(
							"v1 throttler rate capacity is out of range".to_owned(),
						)
					})?;
			match live_activity {
				Some(activity) => {
					let bucket = activity.token_bucket.unwrap_or(V1ThrottlerTokenBucket {
						whole: i64::from(r.capacity),
						fraction_numerator: 0,
						refilled_at: activity.updated_at,
					});
					let credit = bucket_credit_units(r.interval_micros, bucket)?;
					if credit > max_credit {
						return Err(V1BridgeError::Decode(
							"v1 throttler rate bucket balance exceeds capacity".to_owned(),
						));
					}
					(Some(credit.to_be_bytes()), Some(bucket.refilled_at))
				}
				None => (Some(max_credit.to_be_bytes()), Some(cutover_micros)),
			}
		}
		None => (None, None),
	};
	let (
		circuit_state,
		consecutive_failures,
		opened_at,
		probe_holder_id,
		probe_token_hash,
		probe_expires_at,
		updated_at,
		slots,
	) = match live_activity {
		Some(activity) => {
			let normalized_opened_at = |opened_at: Option<i64>| -> i64 {
				opened_at.unwrap_or_else(|| {
					let open_duration = throttler
						.circuit
						.map_or(0, |circuit| circuit.open_duration_micros);
					cutover_micros.saturating_sub(open_duration)
				})
			};
			let (code, opened_at, holder, hash, expires_at_value) = match &activity.circuit_state {
				V1ThrottlerCircuitState::Closed { .. } => {
					(c::THROTTLER_CIRCUIT_CLOSED, None, None, None, None)
				}
				V1ThrottlerCircuitState::Open { opened_at, .. } => (
					c::THROTTLER_CIRCUIT_OPEN,
					Some(normalized_opened_at(*opened_at)),
					None,
					None,
					None,
				),
				V1ThrottlerCircuitState::HalfOpen {
					opened_at, probe, ..
				} => (
					c::THROTTLER_CIRCUIT_HALF_OPEN,
					Some(normalized_opened_at(*opened_at)),
					Some(probe.holder_id.as_str()),
					Some(hash_gate_probe_token(&probe.token)),
					Some(probe.expires_at),
				),
			};
			(
				code,
				activity.consecutive_failures,
				opened_at,
				holder,
				hash,
				expires_at_value,
				activity.updated_at,
				activity.slots.as_slice(),
			)
		}
		None => (
			c::THROTTLER_CIRCUIT_CLOSED,
			0_i32,
			None,
			None,
			None,
			None,
			throttler.updated_at,
			&[][..],
		),
	};

	let epoch = match live_activity.map(|activity| &activity.circuit_state) {
		Some(V1ThrottlerCircuitState::Closed {
			circuit_epoch: Some(epoch),
		}) => Some(*epoch),
		_ if throttler.circuit.is_some() => Some(generate_epoch()?),
		_ => None,
	};
	// The application alone knows which group owns an opaque V1 key. Keep its
	// source units until first use, with a unique identity independent of group.
	// An idle imported rate can disappear as soon as it would be full.
	let interval = throttler
		.rate
		.map(|r| (r.interval_micros.cast_unsigned() as u128 * 1000).to_be_bytes());
	let expires_at = if live_activity.is_none() {
		cutover_micros
	} else if let (Some(rate), Some(credit), Some(last)) =
		(throttler.rate, rate_credit_units, rate_refilled_at)
	{
		use primitives_rs::rate_limit::token_bucket::{Snapshot, TokenBucket};
		let invalid = || V1BridgeError::Decode("invalid V1 rate activity".to_owned());
		let config = crate::fleet::RateLimit {
			capacity: rate.capacity.try_into().map_err(|_| invalid())?,
			tokens_per_interval: rate.tokens_per_interval.try_into().map_err(|_| invalid())?,
			interval: Duration::from_micros(rate.interval_micros.cast_unsigned()),
		}
		.bucket()
		.map_err(|_| invalid())?;
		let bucket = TokenBucket::from_snapshot(
			config,
			Snapshot {
				credit_units: u128::from_be_bytes(credit),
				last_time: crate::fleet::gates::pg_micros_to_biased_duration(last),
			},
		)
		.map_err(|_| invalid())?;
		crate::fleet::rate::BucketWrite::from_bucket(&bucket, last)
			.map_err(|_| invalid())?
			.expires_at
	} else {
		updated_at
	};
	Ok((
		ImportedActivity {
			capacity: throttler.rate.map(|rate| rate.capacity),
			refill: throttler.rate.map(|rate| rate.tokens_per_interval),
			interval,
			credit: rate_credit_units,
			refilled: rate_refilled_at,
			expires: expires_at,
			slots: throttler.concurrency.map(|limit| limit.capacity),
			live_slots: slots
				.iter()
				.filter(|slot| slot.expires_at > now_micros)
				.count() as i64,
			state: circuit_state,
			failures: consecutive_failures,
			opened: opened_at,
			holder: probe_holder_id.map(str::to_owned),
			probe: probe_token_hash,
			probe_expiry: probe_expires_at,
			epoch,
		},
		slots,
	))
}

pub(crate) fn validate_concurrency(
	limit: Option<crate::fleet::ConcurrencyLimit>,
) -> Result<(), V1BridgeError> {
	if let Some(concurrency) = limit
		&& concurrency.capacity() > u32::from(V1_THROTTLER_MAX_SLOT_COUNT)
	{
		return Err(V1BridgeError::precondition_failed(format!(
			"throttler concurrency capacity {} exceeds the legacy v1 limit of {V1_THROTTLER_MAX_SLOT_COUNT}; complete upgrade to V2 before using larger capacities",
			concurrency.capacity()
		)));
	}
	Ok(())
}
