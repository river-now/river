use std::fmt;
use std::str::FromStr;

use serde::de::Visitor;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::tsgen::{IntegerStringDomain, TsGen, TypeRef};

mod sealed {
	pub trait Sealed {
		const DOMAIN: super::IntegerStringDomain;
	}
}

/// An integer type that JavaScript's number cannot hold in full: `i64`, `u64`, `i128`, `u128`,
/// `isize`, `usize`, and their `std::num::NonZero*` variants. No other type implements it.
pub trait WideInteger:
	sealed::Sealed + Copy + fmt::Display + FromStr + Send + Sync + 'static
{
}

macro_rules! wide_integer {
	($($ty:ty => $nonzero:ty),* $(,)?) => {
		$(
			impl sealed::Sealed for $ty {
				const DOMAIN: IntegerStringDomain = IntegerStringDomain {
					bits: Self::BITS,
					signed: Self::MIN != 0,
					nonzero: false,
				};
			}
			impl sealed::Sealed for $nonzero {
				const DOMAIN: IntegerStringDomain = IntegerStringDomain {
					nonzero: true,
					..<$ty as sealed::Sealed>::DOMAIN
				};
			}
			impl WideInteger for $ty {}
			impl WideInteger for $nonzero {}
		)*
	};
}

wide_integer!(
	i64 => std::num::NonZeroI64,
	i128 => std::num::NonZeroI128,
	isize => std::num::NonZeroIsize,
	u64 => std::num::NonZeroU64,
	u128 => std::num::NonZeroU128,
	usize => std::num::NonZeroUsize,
);

/// A 64-bit or 128-bit integer that crosses the wire as its decimal text.
///
/// JavaScript reads a JSON number as a double, which cannot hold every such integer, so a field
/// of a wide integer type has no TypeScript form. A field of this type serializes as a JSON
/// string of decimal digits, with a leading `-` for a negative value, and its TypeScript type is
/// `string`. Browser code converts the text with `BigInt(text)`.
///
/// Deserialization accepts a JSON string with the text that the integer type's `FromStr`
/// accepts, and rejects a JSON number.
///
/// ```
/// use primitives_rs::tsgen::IntegerString;
///
/// let id = IntegerString(18_446_744_073_709_551_615_u64);
/// assert_eq!(serde_json::to_string(&id).unwrap(), "\"18446744073709551615\"");
/// let read: IntegerString<u64> = serde_json::from_str("\"18446744073709551615\"").unwrap();
/// assert_eq!(read.0, u64::MAX);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IntegerString<Integer: WideInteger>(pub Integer);

impl<Integer: WideInteger> From<Integer> for IntegerString<Integer> {
	fn from(integer: Integer) -> Self {
		Self(integer)
	}
}

impl<Integer: WideInteger> fmt::Display for IntegerString<Integer> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.0.fmt(formatter)
	}
}

impl<Integer: WideInteger> Serialize for IntegerString<Integer> {
	fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.collect_str(&self.0)
	}
}

impl<'de, Integer: WideInteger> Deserialize<'de> for IntegerString<Integer> {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		struct TextVisitor<Integer>(std::marker::PhantomData<Integer>);

		impl<Integer: WideInteger> Visitor<'_> for TextVisitor<Integer> {
			type Value = IntegerString<Integer>;

			fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
				formatter.write_str("a string that holds an integer in decimal digits")
			}

			fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Self::Value, E> {
				// The message does not quote the text.
				text.parse().map(IntegerString).map_err(|_| {
					E::custom("the string is not an integer of the field's type in decimal digits")
				})
			}
		}

		deserializer.deserialize_str(TextVisitor(std::marker::PhantomData))
	}
}

impl<Integer: WideInteger> TsGen for IntegerString<Integer> {
	fn type_ref() -> TypeRef {
		TypeRef::IntegerString(Integer::DOMAIN)
	}
}
