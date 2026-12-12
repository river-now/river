//! Strict UTF-8 percent decoding.

use std::{borrow::Cow, fmt};

/// The decoder reports malformed escapes before checking UTF-8.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PercentDecodeError {
	/// A percent sign must precede two hexadecimal digits.
	InvalidEscape {
		/// Zero-based byte offset of the first malformed escape in the input.
		byte_offset: usize,
	},
	/// The decoded bytes do not form valid UTF-8.
	InvalidUtf8,
}

impl fmt::Display for PercentDecodeError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::InvalidEscape { byte_offset } => {
				write!(f, "invalid percent escape at byte {byte_offset}")
			}
			Self::InvalidUtf8 => f.write_str("percent-decoded bytes are not valid UTF-8"),
		}
	}
}

impl std::error::Error for PercentDecodeError {}

/// Strictly percent-decodes a UTF-8 string once. Literal plus signs, slashes, and
/// Unicode text retain their meaning. Inputs without escapes remain borrowed.
pub fn decode_percent_text(text: &str) -> Result<Cow<'_, str>, PercentDecodeError> {
	let Some(mut index) = text.find('%') else {
		return Ok(Cow::Borrowed(text));
	};
	let bytes = text.as_bytes();
	let mut decoded = Vec::with_capacity(bytes.len());
	decoded.extend_from_slice(&bytes[..index]);
	while index < bytes.len() {
		if bytes[index] != b'%' {
			decoded.push(bytes[index]);
			index += 1;
			continue;
		}
		let digits = bytes
			.get(index + 1..index + 3)
			.and_then(|pair| Some((decode_hex_digit(pair[0])?, decode_hex_digit(pair[1])?)));
		let Some((high, low)) = digits else {
			return Err(PercentDecodeError::InvalidEscape { byte_offset: index });
		};
		decoded.push((high << 4) | low);
		index += 3;
	}
	String::from_utf8(decoded)
		.map(Cow::Owned)
		.map_err(|_| PercentDecodeError::InvalidUtf8)
}

fn decode_hex_digit(byte: u8) -> Option<u8> {
	match byte {
		b'0'..=b'9' => Some(byte - b'0'),
		b'a'..=b'f' => Some(byte - b'a' + 10),
		b'A'..=b'F' => Some(byte - b'A' + 10),
		_ => None,
	}
}
