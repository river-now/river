//! Canonical text encodings of arbitrary bytes.
//!
//! ```
//! use primitives_rs::encoding::binary_to_text::{ByteEncoding, DecodeOptions};
//!
//! let bytes = ByteEncoding::Base64UrlUnpadded.decode(
//!     "aGVsbG8",
//!     DecodeOptions { max_decoded_size: 32 },
//! )?;
//! assert_eq!(ByteEncoding::HexLower.encode(&bytes), "68656c6c6f");
//! # Ok::<(), primitives_rs::encoding::binary_to_text::DecodeError>(())
//! ```
//!
//! Decoders reject whitespace, prefixes, mixed alphabets, incorrect padding,
//! and nonzero unused bits. Limits count decoded bytes. `decode_into` uses a
//! caller-owned buffer and clears that buffer on every failure, including a
//! capacity error. Encoded strings and decoded vectors are ordinary owned
//! values; callers encoding secrets must protect those values as secrets.
//!
//! UTF-8 conversion uses Rust's native `str::as_bytes`, `str::from_utf8`, and
//! `String::from_utf8_lossy`. The strict parser preserves an initial U+FEFF
//! character and rejects malformed UTF-8. The lossy parser replaces malformed
//! sequences with U+FFFD. Rust strings cannot contain unpaired surrogates.

use data_encoding::{DecodeKind, Encoding, Specification};
use std::{fmt, sync::LazyLock};
use zeroize::{Zeroize, Zeroizing};

/// Returns the unpadded Base64 or Base64url character count for `byte_len` raw
/// bytes, or `None` if the result overflows `usize`.
#[cfg(any(feature = "credential-store", feature = "csrf"))]
pub(crate) fn base64_unpadded_encoded_len(byte_len: usize) -> Option<usize> {
	let remainder_chars = match byte_len % 3 {
		0 => 0,
		1 => 2,
		_ => 3,
	};
	(byte_len / 3)
		.checked_mul(4)
		.and_then(|full| full.checked_add(remainder_chars))
}

/// A canonical byte representation. Each variant defines one accepted spelling.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ByteEncoding {
	/// Lowercase hexadecimal without a prefix.
	HexLower,
	/// Uppercase hexadecimal without a prefix.
	HexUpper,
	/// RFC 4648 Base64 with required `=` padding.
	Base64,
	/// RFC 4648 Base64 without padding.
	Base64Unpadded,
	/// RFC 4648 URL-safe Base64 with required `=` padding.
	Base64Url,
	/// RFC 4648 URL-safe Base64 without padding.
	Base64UrlUnpadded,
	/// RFC 4648 uppercase Base32 with required `=` padding.
	Base32,
	/// RFC 4648 uppercase Base32 without padding.
	Base32Unpadded,
	/// The RFC 4648 Base32 alphabet in lowercase, without padding.
	Base32LowerUnpadded,
	/// Uppercase Crockford symbols in MSB-first byte groups, without padding,
	/// aliases, separators, or a check symbol. This is a byte encoding, not
	/// Crockford's integer notation; unused bits at the right must be zero.
	CrockfordBase32,
	/// Bitcoin's Base58 alphabet, preserving each leading zero byte as `1`.
	/// This format does not include a Base58Check checksum.
	Base58Bitcoin,
}

/// An explicit allocation limit for a decoding operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodeOptions {
	/// The maximum permitted decoded length in bytes.
	pub max_decoded_size: usize,
}

/// A decoding failure. Errors never contain the input or decoded content.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DecodeError {
	/// The text length cannot encode whole bytes.
	InvalidLength,
	/// A byte does not belong to the selected alphabet.
	InvalidSymbol {
		/// The zero-based byte offset in the encoded input.
		index: usize,
	},
	/// The final symbol has nonzero unused bits.
	NonZeroTrailingBits {
		/// The zero-based byte offset of the final symbol.
		index: usize,
	},
	/// Padding is missing, misplaced, or excessive.
	InvalidPadding,
	/// The result exceeds the caller's allocation limit or buffer capacity.
	OutputTooSmall,
	/// The allocator could not reserve the result buffer.
	AllocationFailed,
}

impl fmt::Display for DecodeError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::InvalidLength => f.write_str("invalid encoded length"),
			Self::InvalidSymbol { index } => write!(f, "invalid encoding symbol at byte {index}"),
			Self::NonZeroTrailingBits { index } => write!(f, "nonzero unused bits at byte {index}"),
			Self::InvalidPadding => f.write_str("invalid encoding padding"),
			Self::OutputTooSmall => f.write_str("decoded bytes exceed the output limit"),
			Self::AllocationFailed => f.write_str("could not allocate decoded bytes"),
		}
	}
}
impl std::error::Error for DecodeError {}

static HEXLOWER: Encoding = data_encoding::HEXLOWER;
static HEXUPPER: Encoding = data_encoding::HEXUPPER;
static BASE64: Encoding = data_encoding::BASE64;
static BASE64URL: Encoding = data_encoding::BASE64URL;
static BASE32: Encoding = data_encoding::BASE32;
static BASE64_NOPAD: Encoding = data_encoding::BASE64_NOPAD;
static BASE64URL_NOPAD: Encoding = data_encoding::BASE64URL_NOPAD;
static BASE32_NOPAD: Encoding = data_encoding::BASE32_NOPAD;

static BASE32_LOWER: LazyLock<Encoding> =
	LazyLock::new(|| make_encoding(crate::contract::BASE32_LOWER_ALPHABET));
static CROCKFORD_BASE32: LazyLock<Encoding> =
	LazyLock::new(|| make_encoding(crate::contract::CROCKFORD_BASE32_ALPHABET));

fn make_encoding(symbols: &str) -> Encoding {
	let mut spec = Specification::new();
	spec.symbols.push_str(symbols);
	spec.encoding().expect("the fixed byte alphabet is valid")
}

impl ByteEncoding {
	/// Encodes bytes with this variant's canonical spelling.
	pub fn encode(self, bytes: &[u8]) -> String {
		match self {
			Self::Base58Bitcoin => bs58::encode(bytes).into_string(),
			_ => self.encoding().encode(bytes),
		}
	}

	/// Encodes bytes directly into a zeroizing string without leaving an unzeroized heap copy.
	///
	/// Fixed-radix encodings (`HexLower`, `HexUpper`, `Base32*`, `CrockfordBase32`, `Base64*`)
	/// encode with branchless arithmetic and no secret-indexed lookup tables;
	/// [`Self::Base58Bitcoin`] runs in time that varies with input magnitude and leading zero bytes.
	pub fn encode_zeroizing(self, bytes: &[u8]) -> Zeroizing<String> {
		match self {
			Self::Base58Bitcoin => {
				let max_len = bytes.len() + bytes.len().div_ceil(2);
				let mut buf = Zeroizing::new(vec![0_u8; max_len]);
				let written = bs58::encode(bytes)
					.onto(&mut buf[..])
					.expect("preallocated buffer fits Base58 output");
				buf.truncate(written);
				Zeroizing::new(
					String::from_utf8(std::mem::take(&mut *buf)).expect("Base58 output is ASCII"),
				)
			}
			_ => {
				let encoding = self.encoding();
				let mut output =
					Zeroizing::new(Vec::with_capacity(encoding.encode_len(bytes.len())));
				encode_fixed_radix_constant_time(self, bytes, &mut output);
				Zeroizing::new(
					String::from_utf8(std::mem::take(&mut *output))
						.expect("fixed-radix encoding output is ASCII"),
				)
			}
		}
	}

	/// Decodes canonical text, allocating at most `max_decoded_size` bytes.
	/// The limit is checked before allocation and before Base58's quadratic work.
	pub fn decode(self, text: &str, options: DecodeOptions) -> Result<Vec<u8>, DecodeError> {
		let size = self.buffer_size(text, options.max_decoded_size)?;
		let mut output = Vec::new();
		output
			.try_reserve_exact(size)
			.map_err(|_| DecodeError::AllocationFailed)?;
		output.resize(size, 0);
		let written = match self.decode_into_sized(text, size, &mut output) {
			Ok(written) => written,
			Err(error) => {
				output.zeroize();
				return Err(error);
			}
		};
		output.truncate(written);
		Ok(output)
	}

	/// Decodes into a caller-owned buffer and returns the number of written bytes.
	/// Bytes beyond the returned length are unchanged on success. The entire
	/// supplied buffer is zeroized on failure; no partial result is returned.
	pub fn decode_into(self, text: &str, output: &mut [u8]) -> Result<usize, DecodeError> {
		let result = self
			.buffer_size(text, output.len())
			.and_then(|size| self.decode_into_sized(text, size, output));
		if result.is_err() {
			output.zeroize();
		}
		result
	}

	fn decode_into_sized(
		self,
		text: &str,
		size: usize,
		output: &mut [u8],
	) -> Result<usize, DecodeError> {
		if self == Self::Base58Bitcoin {
			return bs58::decode(text)
				.onto(output)
				.map_err(|error| match error {
					bs58::decode::Error::InvalidCharacter { index, .. }
					| bs58::decode::Error::NonAsciiCharacter { index } => DecodeError::InvalidSymbol { index },
					_ => DecodeError::OutputTooSmall,
				});
		}
		let unpadded = text.trim_end_matches('=');
		self.unpadded_encoding()
			.decode_mut(unpadded.as_bytes(), &mut output[..size])
			.map_err(|partial| map_decode_error(partial.error))
	}

	fn buffer_size(self, text: &str, limit: usize) -> Result<usize, DecodeError> {
		if self == Self::Base58Bitcoin {
			// 1.38 exceeds log(256)/log(58), including leading zero bytes.
			let max_text_size = (limit / 100)
				.saturating_mul(138)
				.saturating_add((limit % 100) * 138 / 100)
				.saturating_add(1);
			if text.len() > max_text_size {
				return Err(DecodeError::OutputTooSmall);
			}
			return Ok(text.len().min(limit));
		}
		let unpadded = text.trim_end_matches('=');
		let padding_size = text.len() - unpadded.len();
		let block_size = match self {
			Self::Base64 | Self::Base64Url => 4,
			Self::Base32 => 8,
			_ => 1,
		};
		if padding_size != (block_size - unpadded.len() % block_size) % block_size
			|| unpadded.contains('=')
		{
			return Err(DecodeError::InvalidPadding);
		}
		// data-encoding requires this bound for its internal size arithmetic.
		if unpadded.len() > usize::MAX / 8 {
			return Err(DecodeError::InvalidLength);
		}
		let size = self
			.unpadded_encoding()
			.decode_len(unpadded.len())
			.map_err(map_decode_error)?;
		if size > limit {
			return Err(DecodeError::OutputTooSmall);
		}
		Ok(size)
	}

	fn encoding(self) -> &'static Encoding {
		match self {
			Self::Base64 => &BASE64,
			Self::Base64Url => &BASE64URL,
			Self::Base32 => &BASE32,
			_ => self.unpadded_encoding(),
		}
	}

	fn unpadded_encoding(self) -> &'static Encoding {
		match self {
			Self::HexLower => &HEXLOWER,
			Self::HexUpper => &HEXUPPER,
			Self::Base64 | Self::Base64Unpadded => &BASE64_NOPAD,
			Self::Base64Url | Self::Base64UrlUnpadded => &BASE64URL_NOPAD,
			Self::Base32 | Self::Base32Unpadded => &BASE32_NOPAD,
			Self::Base32LowerUnpadded => &BASE32_LOWER,
			Self::CrockfordBase32 => &CROCKFORD_BASE32,
			Self::Base58Bitcoin => unreachable!("Base58 uses its own integer codec"),
		}
	}
}

fn map_decode_error(error: data_encoding::DecodeError) -> DecodeError {
	match error.kind {
		DecodeKind::Length => DecodeError::InvalidLength,
		DecodeKind::Symbol => DecodeError::InvalidSymbol {
			index: error.position,
		},
		DecodeKind::Trailing => DecodeError::NonZeroTrailingBits {
			index: error.position,
		},
		DecodeKind::Padding => DecodeError::InvalidPadding,
	}
}

fn encode_fixed_radix_constant_time(encoding: ByteEncoding, bytes: &[u8], output: &mut Vec<u8>) {
	match encoding {
		ByteEncoding::HexLower => encode_hex_ct(bytes, true, output),
		ByteEncoding::HexUpper => encode_hex_ct(bytes, false, output),
		ByteEncoding::Base64 => encode_base64_ct(bytes, false, true, output),
		ByteEncoding::Base64Unpadded => encode_base64_ct(bytes, false, false, output),
		ByteEncoding::Base64Url => encode_base64_ct(bytes, true, true, output),
		ByteEncoding::Base64UrlUnpadded => encode_base64_ct(bytes, true, false, output),
		ByteEncoding::Base32 => encode_base32_ct(bytes, ct_base32_upper, true, output),
		ByteEncoding::Base32Unpadded => encode_base32_ct(bytes, ct_base32_upper, false, output),
		ByteEncoding::Base32LowerUnpadded => {
			encode_base32_ct(bytes, ct_base32_lower, false, output);
		}
		ByteEncoding::CrockfordBase32 => {
			encode_base32_ct(bytes, ct_crockford_base32, false, output);
		}
		ByteEncoding::Base58Bitcoin => unreachable!("Base58 uses its own integer codec"),
	}
}

fn ct_hex_nibble(nibble: u8, lower: bool) -> u8 {
	let value = i16::from(nibble);
	let alpha_offset = if lower {
		i16::from(b'a' - b'0' - 10)
	} else {
		i16::from(b'A' - b'0' - 10)
	};
	let is_alpha = (9 - value) >> 8;
	(value + i16::from(b'0') + (is_alpha & alpha_offset)) as u8
}

fn encode_hex_ct(bytes: &[u8], lower: bool, output: &mut Vec<u8>) {
	for &byte in bytes {
		output.push(ct_hex_nibble(byte >> 4, lower));
		output.push(ct_hex_nibble(byte & 0x0f, lower));
	}
}

fn ct_base64_sextet(sextet: u8, url_safe: bool) -> u8 {
	let value = i16::from(sextet);
	let ge_26 = (25 - value) >> 8;
	let ge_52 = (51 - value) >> 8;
	let ge_62 = (61 - value) >> 8;
	let is_63 = (62 - value) >> 8;
	let (offset_62, offset_63) = if url_safe { (13, 49) } else { (15, 3) };
	(value + 65 + (ge_26 & 6) - (ge_52 & 75) - (ge_62 & offset_62) + (is_63 & offset_63)) as u8
}

fn encode_base64_ct(bytes: &[u8], url_safe: bool, padded: bool, output: &mut Vec<u8>) {
	let (chunks, remainder) = bytes.as_chunks::<3>();
	for &[b0, b1, b2] in chunks {
		output.push(ct_base64_sextet(b0 >> 2, url_safe));
		output.push(ct_base64_sextet(((b0 & 0x03) << 4) | (b1 >> 4), url_safe));
		output.push(ct_base64_sextet(((b1 & 0x0f) << 2) | (b2 >> 6), url_safe));
		output.push(ct_base64_sextet(b2 & 0x3f, url_safe));
	}
	match *remainder {
		[] => {}
		[b0] => {
			output.push(ct_base64_sextet(b0 >> 2, url_safe));
			output.push(ct_base64_sextet((b0 & 0x03) << 4, url_safe));
			if padded {
				output.extend_from_slice(b"==");
			}
		}
		[b0, b1] => {
			output.push(ct_base64_sextet(b0 >> 2, url_safe));
			output.push(ct_base64_sextet(((b0 & 0x03) << 4) | (b1 >> 4), url_safe));
			output.push(ct_base64_sextet((b1 & 0x0f) << 2, url_safe));
			if padded {
				output.push(b'=');
			}
		}
		_ => unreachable!("remainder of 3-byte chunks has at most two bytes"),
	}
}

fn ct_base32_upper(quintet: u8) -> u8 {
	let value = i16::from(quintet);
	let ge_26 = (25 - value) >> 8;
	(value + 65 - (ge_26 & 41)) as u8
}

fn ct_base32_lower(quintet: u8) -> u8 {
	let value = i16::from(quintet);
	let ge_26 = (25 - value) >> 8;
	(value + 97 - (ge_26 & 73)) as u8
}

fn ct_crockford_base32(quintet: u8) -> u8 {
	let value = i16::from(quintet);
	let ge_10 = (9 - value) >> 8;
	let ge_18 = (17 - value) >> 8;
	let ge_20 = (19 - value) >> 8;
	let ge_22 = (21 - value) >> 8;
	let ge_27 = (26 - value) >> 8;
	(value + 48 + (ge_10 & 7) + (ge_18 & 1) + (ge_20 & 1) + (ge_22 & 1) + (ge_27 & 1)) as u8
}

fn encode_base32_ct(bytes: &[u8], map_fn: fn(u8) -> u8, padded: bool, output: &mut Vec<u8>) {
	let (chunks, remainder) = bytes.as_chunks::<5>();
	for &[b0, b1, b2, b3, b4] in chunks {
		output.push(map_fn(b0 >> 3));
		output.push(map_fn(((b0 & 0x07) << 2) | (b1 >> 6)));
		output.push(map_fn((b1 >> 1) & 0x1f));
		output.push(map_fn(((b1 & 0x01) << 4) | (b2 >> 4)));
		output.push(map_fn(((b2 & 0x0f) << 1) | (b3 >> 7)));
		output.push(map_fn((b3 >> 2) & 0x1f));
		output.push(map_fn(((b3 & 0x03) << 3) | (b4 >> 5)));
		output.push(map_fn(b4 & 0x1f));
	}
	match *remainder {
		[] => {}
		[b0] => {
			output.push(map_fn(b0 >> 3));
			output.push(map_fn((b0 & 0x07) << 2));
			if padded {
				output.extend_from_slice(b"======");
			}
		}
		[b0, b1] => {
			output.push(map_fn(b0 >> 3));
			output.push(map_fn(((b0 & 0x07) << 2) | (b1 >> 6)));
			output.push(map_fn((b1 >> 1) & 0x1f));
			output.push(map_fn((b1 & 0x01) << 4));
			if padded {
				output.extend_from_slice(b"====");
			}
		}
		[b0, b1, b2] => {
			output.push(map_fn(b0 >> 3));
			output.push(map_fn(((b0 & 0x07) << 2) | (b1 >> 6)));
			output.push(map_fn((b1 >> 1) & 0x1f));
			output.push(map_fn(((b1 & 0x01) << 4) | (b2 >> 4)));
			output.push(map_fn((b2 & 0x0f) << 1));
			if padded {
				output.extend_from_slice(b"===");
			}
		}
		[b0, b1, b2, b3] => {
			output.push(map_fn(b0 >> 3));
			output.push(map_fn(((b0 & 0x07) << 2) | (b1 >> 6)));
			output.push(map_fn((b1 >> 1) & 0x1f));
			output.push(map_fn(((b1 & 0x01) << 4) | (b2 >> 4)));
			output.push(map_fn(((b2 & 0x0f) << 1) | (b3 >> 7)));
			output.push(map_fn((b3 >> 2) & 0x1f));
			output.push(map_fn((b3 & 0x03) << 3));
			if padded {
				output.push(b'=');
			}
		}
		_ => unreachable!("remainder of 5-byte chunks has at most four bytes"),
	}
}

/// Branchless, lookup-table-free unpadded Base64url decoder for secret material.
///
/// For an admissible input length and sufficient output capacity, inspects
/// every byte without early exit. Clears `output` on every error.
#[cfg(feature = "crypto")]
pub(crate) fn decode_base64url_unpadded_constant_time(
	text: &str,
	output: &mut [u8],
) -> Result<usize, ()> {
	let bytes = text.as_bytes();
	let remainder = bytes.len() % 4;
	if remainder == 1 {
		output.zeroize();
		return Err(());
	}
	let decoded_len = (bytes.len() / 4) * 3
		+ match remainder {
			0 => 0,
			2 => 1,
			3 => 2,
			_ => unreachable!(),
		};
	if decoded_len > output.len() {
		output.zeroize();
		return Err(());
	}
	let mut all_valid: u8 = 0xff;
	let mut out_index = 0;
	let (chunks, remainder) = bytes.as_chunks::<4>();
	for &[c0, c1, c2, c3] in chunks {
		let (v0, ok0) = ct_base64url_value(c0);
		let (v1, ok1) = ct_base64url_value(c1);
		let (v2, ok2) = ct_base64url_value(c2);
		let (v3, ok3) = ct_base64url_value(c3);
		all_valid &= ok0 & ok1 & ok2 & ok3;
		output[out_index] = (v0 << 2) | (v1 >> 4);
		output[out_index + 1] = (v1 << 4) | (v2 >> 2);
		output[out_index + 2] = (v2 << 6) | v3;
		out_index += 3;
	}
	match remainder {
		[] => {}
		&[c0, c1] => {
			let (v0, ok0) = ct_base64url_value(c0);
			let (v1, ok1) = ct_base64url_value(c1);
			let trailing_zero = ct_in_range(v1 & 0x0f, 0, 0) as u8;
			all_valid &= ok0 & ok1 & trailing_zero;
			output[out_index] = (v0 << 2) | (v1 >> 4);
			out_index += 1;
		}
		&[c0, c1, c2] => {
			let (v0, ok0) = ct_base64url_value(c0);
			let (v1, ok1) = ct_base64url_value(c1);
			let (v2, ok2) = ct_base64url_value(c2);
			let trailing_zero = ct_in_range(v2 & 0x03, 0, 0) as u8;
			all_valid &= ok0 & ok1 & ok2 & trailing_zero;
			output[out_index] = (v0 << 2) | (v1 >> 4);
			output[out_index + 1] = (v1 << 4) | (v2 >> 2);
			out_index += 2;
		}
		_ => unreachable!("remainder length 1 is rejected above"),
	}
	debug_assert_eq!(out_index, decoded_len);
	if all_valid == 0xff {
		Ok(decoded_len)
	} else {
		output.zeroize();
		Err(())
	}
}

#[cfg(feature = "crypto")]
#[inline]
fn ct_in_range(byte: u8, lo: u8, hi: u8) -> i16 {
	let ge_lo = (i16::from(lo) - 1 - i16::from(byte)) >> 8;
	let le_hi = (i16::from(byte) - 1 - i16::from(hi)) >> 8;
	ge_lo & le_hi
}

#[cfg(feature = "crypto")]
#[inline]
fn ct_base64url_value(byte: u8) -> (u8, u8) {
	let upper = ct_in_range(byte, b'A', b'Z');
	let lower = ct_in_range(byte, b'a', b'z');
	let digit = ct_in_range(byte, b'0', b'9');
	let dash = ct_in_range(byte, b'-', b'-');
	let under = ct_in_range(byte, b'_', b'_');
	let valid = upper | lower | digit | dash | under;
	let widened_byte = i16::from(byte);
	let value = (upper & (widened_byte - 65))
		| (lower & (widened_byte - 71))
		| (digit & (widened_byte + 4))
		| (dash & 62)
		| (under & 63);
	(value as u8, valid as u8)
}
