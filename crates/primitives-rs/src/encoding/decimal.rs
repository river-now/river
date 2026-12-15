//! Strict canonical base-10 integer text parsing.
//!
//! Canonical decimal text consists of `"0"` or an optional leading `"-"` followed by a non-zero
//! ASCII digit and zero or more ASCII digits. Leading `"+"` signs, whitespace, digit separators,
//! `"-0"`, and leading zeros on multi-digit integers are rejected.

use std::error::Error as StdError;
use std::fmt;
use std::num::{
	NonZeroI8, NonZeroI16, NonZeroI32, NonZeroI64, NonZeroI128, NonZeroIsize, NonZeroU8,
	NonZeroU16, NonZeroU32, NonZeroU64, NonZeroU128, NonZeroUsize,
};

/// A failure to parse canonical base-10 integer text into a target integer type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CanonicalDecimalError {
	/// The input text was empty.
	Empty,
	/// The input text contained non-canonical characters, leading `+`, `-0`, or leading zeros.
	NonCanonicalSyntax,
	/// The input text used canonical base-10 syntax, but the value exceeded the target type's domain.
	OutOfRange,
}

impl fmt::Display for CanonicalDecimalError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Empty => f.write_str("decimal text must not be empty"),
			Self::NonCanonicalSyntax => {
				f.write_str("decimal text is not in canonical base-10 form")
			}
			Self::OutOfRange => {
				f.write_str("decimal value is out of range for target integer type")
			}
		}
	}
}

impl StdError for CanonicalDecimalError {}

mod sealed {
	pub trait Sealed {
		fn parse_canonical(input: &str) -> Result<Self, super::CanonicalDecimalError>
		where
			Self: Sized;
	}
}

/// An integer target type that [`parse_canonical_decimal`] supports.
///
/// This trait is sealed to the fixed-width, pointer-width, and non-zero integer types in `std`.
pub trait CanonicalDecimalInteger: sealed::Sealed + Sized {}

/// Parses `input` as canonical base-10 text for `T`.
///
/// Returns [`CanonicalDecimalError::Empty`] for an empty string and
/// [`CanonicalDecimalError::NonCanonicalSyntax`] when `input` contains leading `"+"` signs,
/// whitespace, `"-0"`, or leading zeros on multi-digit values. Returns
/// [`CanonicalDecimalError::OutOfRange`] when `input` is a negative canonical integer such as
/// `"-1"` and `T` is unsigned, when `input` is `"0"` and `T` is a `NonZero*` integer type, or
/// when the integer value exceeds `T`'s range.
pub fn parse_canonical_decimal<T: CanonicalDecimalInteger>(
	input: &str,
) -> Result<T, CanonicalDecimalError> {
	<T as sealed::Sealed>::parse_canonical(input)
}

fn check_canonical_integer_syntax(input: &str) -> Result<(), CanonicalDecimalError> {
	let bytes = input.as_bytes();
	if bytes.is_empty() {
		return Err(CanonicalDecimalError::Empty);
	}
	if bytes == b"0" {
		return Ok(());
	}
	let digits = bytes.strip_prefix(b"-").unwrap_or(bytes);
	let Some((&first, rest)) = digits.split_first() else {
		return Err(CanonicalDecimalError::NonCanonicalSyntax);
	};
	if !matches!(first, b'1'..=b'9') || !rest.iter().all(u8::is_ascii_digit) {
		return Err(CanonicalDecimalError::NonCanonicalSyntax);
	}
	Ok(())
}

macro_rules! impl_canonical_decimal {
	($($ty:ty),* $(,)?) => {
		$(
			impl sealed::Sealed for $ty {
				fn parse_canonical(input: &str) -> Result<Self, CanonicalDecimalError> {
					check_canonical_integer_syntax(input)?;
					input
						.parse::<$ty>()
						.map_err(|_| CanonicalDecimalError::OutOfRange)
				}
			}
			impl CanonicalDecimalInteger for $ty {}
		)*
	};
}

impl_canonical_decimal!(
	u8,
	u16,
	u32,
	u64,
	u128,
	usize,
	i8,
	i16,
	i32,
	i64,
	i128,
	isize,
	NonZeroU8,
	NonZeroU16,
	NonZeroU32,
	NonZeroU64,
	NonZeroU128,
	NonZeroUsize,
	NonZeroI8,
	NonZeroI16,
	NonZeroI32,
	NonZeroI64,
	NonZeroI128,
	NonZeroIsize,
);
