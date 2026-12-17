//! PostgreSQL calendar limits for typed binary values and SQL literals.

use std::ops::Range;
use std::time::{Duration, SystemTime};

use crate::InvalidInputError;
use fallible_iterator::FallibleIterator;
use postgres_protocol::types;
use postgres_types::{Kind, Type};

// PostgreSQL defines the finite limits in src/include/datatype/timestamp.h
// as half-open Julian day ranges. They do not depend on the time crate's features.
pub(in crate::db) const DATE_JULIAN_DAYS: Range<i32> = 0..2_147_483_494;
const TIMESTAMP_JULIAN_DAYS: Range<i32> = 0..109_203_528;
const PG_EPOCH: time::OffsetDateTime = match time::Date::from_ordinal_date(2000, 1) {
	Ok(date) => date.midnight().assume_utc(),
	Err(_) => unreachable!(),
};
const EPOCH_JULIAN_DAY: i32 = PG_EPOCH.date().to_julian_day();
const MICROS_PER_DAY: i64 = 86_400_000_000;
const DATE_DAYS: Range<i32> =
	(DATE_JULIAN_DAYS.start - EPOCH_JULIAN_DAY)..(DATE_JULIAN_DAYS.end - EPOCH_JULIAN_DAY);
const TIMESTAMP_MICROS: Range<i64> = ((TIMESTAMP_JULIAN_DAYS.start - EPOCH_JULIAN_DAY) as i64
	* MICROS_PER_DAY)
	..((TIMESTAMP_JULIAN_DAYS.end - EPOCH_JULIAN_DAY) as i64 * MICROS_PER_DAY);

/// A finite PostgreSQL timestamptz at its exact binary precision.
#[derive(Clone, Copy)]
pub(in crate::db) struct PgInstant(i64);

impl PgInstant {
	pub(in crate::db) fn from_system_time(
		value: SystemTime,
		field: &'static str,
	) -> Result<Self, InvalidInputError> {
		let epoch =
			SystemTime::UNIX_EPOCH + Duration::from_secs(PG_EPOCH.unix_timestamp().cast_unsigned());
		let (duration, sign) = match value.duration_since(epoch) {
			Ok(duration) => (duration, 1),
			Err(before) => (before.duration(), -1),
		};
		let nanos =
			i128::try_from(duration.as_nanos()).expect("a Duration has at most u64::MAX seconds");
		Self::from_epoch_nanos(sign * nanos, field)
	}

	pub(in crate::db) fn from_offset_date_time(
		value: time::OffsetDateTime,
		field: &'static str,
	) -> Result<Self, InvalidInputError> {
		// The instant can fit PostgreSQL even when its UTC date exceeds
		// the time crate's calendar range.
		Self::from_epoch_nanos(
			value.unix_timestamp_nanos() - PG_EPOCH.unix_timestamp_nanos(),
			field,
		)
	}

	pub(in crate::db) fn from_epoch_nanos(
		nanos: i128,
		field: &'static str,
	) -> Result<Self, InvalidInputError> {
		// Check the original instant before truncation. Otherwise, the instant
		// just before Julian day zero would round into the supported range.
		if nanos < i128::from(TIMESTAMP_MICROS.start) * 1_000
			|| nanos >= i128::from(TIMESTAMP_MICROS.end) * 1_000
		{
			return Err(InvalidInputError::new(
				field,
				"timestamp is outside PostgreSQL timestamptz range",
			));
		}
		Ok(Self(
			i64::try_from(nanos / 1_000).expect("validated PostgreSQL timestamp"),
		))
	}

	pub(super) fn micros(self) -> i64 {
		self.0
	}

	pub(in crate::db) fn utc_components(self) -> (i32, time::Month, u8, time::Time) {
		// Gregorian dates repeat every 400 years. Convert the remainder
		// within one cycle so even year 294276 works without time/large-dates.
		const CYCLE_MICROS: i64 = 146_097 * MICROS_PER_DAY;
		let cycles = i32::try_from(self.0 / CYCLE_MICROS).expect("the cycle count fits in i32");
		let utc = PG_EPOCH + time::Duration::microseconds(self.0 % CYCLE_MICROS);
		(
			utc.year() + cycles * 400,
			utc.month(),
			utc.day(),
			utc.time(),
		)
	}
}

type CodecError = Box<dyn std::error::Error + Send + Sync>;

// Some Rust codecs interpret PostgreSQL's two infinity sentinels as ordinary
// offsets from the epoch, or 24:00 as midnight. Check the PostgreSQL type
// before decoding and after encoding, including inside nullable arrays.
pub(super) fn validate_binary(ty: &Type, bytes: &[u8]) -> Result<(), CodecError> {
	let element = match ty.kind() {
		Kind::Array(element) => element,
		_ => ty,
	};
	let in_range_fn: fn(&[u8]) -> Result<bool, CodecError> = match *element {
		Type::DATE => |bytes| Ok(DATE_DAYS.contains(&types::date_from_sql(bytes)?)),
		Type::TIMESTAMP | Type::TIMESTAMPTZ => {
			|bytes| Ok(TIMESTAMP_MICROS.contains(&types::timestamp_from_sql(bytes)?))
		}
		Type::TIME => |bytes| Ok((0..MICROS_PER_DAY).contains(&types::time_from_sql(bytes)?)),
		_ => return Ok(()),
	};
	if matches!(ty.kind(), Kind::Array(_)) {
		let array = types::array_from_sql(bytes)?;
		if array.element_type() != element.oid() {
			return Err("array element type disagrees with its PostgreSQL type".into());
		}
		let mut values = array.values();
		while let Some(value) = values.next()? {
			if let Some(value) = value
				&& !in_range_fn(value)?
			{
				return Err("array element is outside the supported date or time range".into());
			}
		}
	} else if !in_range_fn(bytes)? {
		return Err("value is outside the supported date or time range".into());
	}
	Ok(())
}
