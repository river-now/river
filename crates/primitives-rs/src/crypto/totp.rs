//! RFC 6238 HMAC-SHA512 TOTP with explicit time and verification windows.
//!
//! This module implements RFC 4226 dynamic truncation and RFC 6238 time-step
//! calculation over [`crate::crypto::algorithms::hmac_sha512`], together with
//! canonical code parsing, bounded interval enumeration, constant-time window
//! comparisons, and the matched time step that a consuming protocol can
//! atomically consume. Enrollment, rate limits, and replay storage belong to
//! that protocol. No operation reads a clock or stores consumption state.
//!
//! RFC 6238 TOTP is an external interoperability protocol for authenticator
//! applications rather than a hedged post-quantum construction, because
//! external authenticator applications do not implement a hedged MAC format.
//! This module permits only `HMAC-SHA512` with secrets of at least
//! [`MIN_SECRET_LEN`] (32) bytes and rejects shorter secrets.

use std::fmt;
use std::num::NonZeroU64;

use crate::crypto::algorithms::hmac_sha512;
use crate::encoding::binary_to_text::ByteEncoding;
use crate::secret_bytes::SecretBytes;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use subtle::{Choice, ConditionallySelectable, ConstantTimeEq, CtOption};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// Minimum allowed TOTP shared-secret length in bytes (256 bits).
pub const MIN_SECRET_LEN: usize = 32;

/// The decimal code length.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "tsgen", derive(crate::tsgen::TsGen))]
#[serde(rename_all = "snake_case")]
pub enum Digits {
	/// Six decimal digits.
	Six,
	/// Seven decimal digits.
	Seven,
	/// Eight decimal digits.
	Eight,
}

impl Digits {
	/// Returns the number of decimal digits.
	pub const fn count(self) -> usize {
		match self {
			Self::Six => 6,
			Self::Seven => 7,
			Self::Eight => 8,
		}
	}

	const fn modulus(self) -> u32 {
		match self {
			Self::Six => 1_000_000,
			Self::Seven => 10_000_000,
			Self::Eight => 100_000_000,
		}
	}
}

/// The explicit decimal length and time-step duration for RFC 6238 HMAC-SHA512 TOTP.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
	/// The number of decimal digits.
	pub digits: Digits,
	/// The duration of one time step, in seconds.
	pub step_secs: NonZeroU64,
}

/// The adjacent time steps to consider during verification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VerificationWindow {
	/// The number of preceding time steps that may match.
	pub past_steps: u8,
	/// The number of following time steps that may match.
	pub future_steps: u8,
}

/// Canonical decimal digits with redacted debug output and zeroizing storage.
pub struct Code {
	bytes: [u8; 8],
	digits: Digits,
}

impl Code {
	/// Parses exactly the configured number of ASCII digits, including leading zeros.
	pub fn parse(text: &str, digits: Digits) -> Result<Self, Error> {
		if text.len() != digits.count() || !text.as_bytes().iter().all(u8::is_ascii_digit) {
			return Err(Error::InvalidCode);
		}
		let mut bytes = [0; 8];
		bytes[..text.len()].copy_from_slice(text.as_bytes());
		Ok(Self { bytes, digits })
	}

	/// Exposes the canonical code for display or protocol transmission.
	pub fn expose_secret(&self) -> &str {
		std::str::from_utf8(&self.bytes[..self.digits.count()])
			.expect("a parsed TOTP code contains ASCII digits")
	}
}

impl Drop for Code {
	fn drop(&mut self) {
		self.bytes.zeroize();
	}
}

impl ZeroizeOnDrop for Code {}

impl fmt::Debug for Code {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str("Code([redacted])")
	}
}

/// One generated code and its exact RFC time-step counter.
#[derive(Debug)]
pub struct StepCode {
	/// The counter, equal to Unix seconds divided by the configured step duration.
	pub step: u64,
	/// The code for that counter.
	pub code: Code,
}

/// A secret-backed RFC 6238 HMAC-SHA512 TOTP generator with an explicit, fixed configuration.
pub struct Totp {
	secret: SecretBytes,
	config: Config,
}

impl ZeroizeOnDrop for Totp {}

impl Totp {
	/// Copies a secret of at least [`MIN_SECRET_LEN`] (32) bytes into zeroizing storage.
	pub fn new(config: Config, secret: &[u8]) -> Result<Self, Error> {
		if secret.len() < MIN_SECRET_LEN {
			return Err(Error::InvalidSecret);
		}
		let secret = SecretBytes::from_slice(secret).map_err(|_| Error::AllocationFailed)?;
		Ok(Self { secret, config })
	}

	/// Returns the configuration without exposing the secret.
	pub fn config(&self) -> Config {
		self.config
	}

	/// Exposes an `otpauth://` enrollment URI in zeroizing string storage.
	///
	/// The URI always includes `&algorithm=SHA512` because external authenticator
	/// applications default to SHA-1 when the algorithm parameter is omitted.
	/// Returns [`Error::InvalidProvisioningLabels`] when `labels.issuer` or `labels.account` is
	/// empty or contains `':'`.
	pub fn provisioning_uri(
		&self,
		labels: ProvisioningLabels<'_>,
	) -> Result<Zeroizing<String>, Error> {
		use std::fmt::Write as _;

		if labels.issuer.is_empty()
			|| labels.account.is_empty()
			|| labels.issuer.contains(':')
			|| labels.account.contains(':')
		{
			return Err(Error::InvalidProvisioningLabels);
		}
		const RESERVED: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
			.remove(b'-')
			.remove(b'_')
			.remove(b'.')
			.remove(b'~');
		let issuer_encoded_len = utf8_percent_encode(labels.issuer, RESERVED)
			.try_fold(0usize, |total_len, part| total_len.checked_add(part.len()))
			.ok_or(Error::AllocationFailed)?;
		let account_encoded_len = utf8_percent_encode(labels.account, RESERVED)
			.try_fold(0usize, |total_len, part| total_len.checked_add(part.len()))
			.ok_or(Error::AllocationFailed)?;
		let digits = match self.config.digits {
			Digits::Six => "",
			Digits::Seven => crate::contract::TOTP_URI_DIGITS_7_PARAM,
			Digits::Eight => crate::contract::TOTP_URI_DIGITS_8_PARAM,
		};
		let algorithm = crate::contract::TOTP_URI_ALGORITHM_SHA512_PARAM;
		let period_len = if self.config.step_secs.get() == 30 {
			0
		} else {
			crate::contract::TOTP_URI_PERIOD_PARAM.len()
				+ self.config.step_secs.ilog10() as usize
				+ 1
		};
		let secret = self.secret.expose_secret();
		let encoded_size = (secret.len() / 5)
			.checked_mul(8)
			.and_then(|full| full.checked_add((secret.len() % 5 * 8).div_ceil(5)))
			.ok_or(Error::AllocationFailed)?;
		let fixed_len = crate::contract::TOTP_URI_PREFIX.len()
			+ 1
			+ crate::contract::TOTP_URI_SECRET_QUERY.len()
			+ crate::contract::TOTP_URI_ISSUER_PARAM.len();
		let capacity = fixed_len
			.checked_add(
				issuer_encoded_len
					.checked_mul(2)
					.ok_or(Error::AllocationFailed)?,
			)
			.and_then(|total| total.checked_add(account_encoded_len))
			.and_then(|total| total.checked_add(encoded_size))
			.and_then(|total| total.checked_add(digits.len()))
			.and_then(|total| total.checked_add(algorithm.len()))
			.and_then(|total| total.checked_add(period_len))
			.ok_or(Error::AllocationFailed)?;
		let mut uri = Zeroizing::new(String::new());
		uri.try_reserve_exact(capacity)
			.map_err(|_| Error::AllocationFailed)?;
		uri.push_str(crate::contract::TOTP_URI_PREFIX);
		for part in utf8_percent_encode(labels.issuer, RESERVED) {
			uri.push_str(part);
		}
		uri.push(':');
		for part in utf8_percent_encode(labels.account, RESERVED) {
			uri.push_str(part);
		}
		uri.push_str(crate::contract::TOTP_URI_SECRET_QUERY);
		// Five input bytes produce eight Base32 characters. Aligned chunks keep
		// encoder allocations bounded without adding padding between chunks.
		for chunk in secret.chunks(5 * 1024) {
			let encoded = ByteEncoding::Base32Unpadded.encode_zeroizing(chunk);
			uri.push_str(&encoded);
		}
		uri.push_str(digits);
		uri.push_str(algorithm);
		uri.push_str(crate::contract::TOTP_URI_ISSUER_PARAM);
		for part in utf8_percent_encode(labels.issuer, RESERVED) {
			uri.push_str(part);
		}
		if self.config.step_secs.get() != 30 {
			let _ = write!(
				&mut *uri,
				"{}{}",
				crate::contract::TOTP_URI_PERIOD_PARAM,
				self.config.step_secs
			);
		}
		debug_assert_eq!(uri.len(), capacity);
		Ok(uri)
	}

	/// Generates the code at an explicit Unix time.
	pub fn code_at(&self, unix_secs: u64) -> Code {
		self.code_for_step(unix_secs / self.config.step_secs)
	}

	fn code_for_step(&self, step: u64) -> Code {
		let counter = step.to_be_bytes();
		let tag = Zeroizing::new(hmac_sha512::authenticate_parts(
			self.secret.expose_secret(),
			&[&counter],
		));
		// RFC 4226 Section 5.3 dynamic truncation selects 4 bytes at offset = tag[last] & 0x0f.
		// Scanning all 16 positions avoids secret-dependent indexing into the HMAC output.
		let offset = tag[hmac_sha512::TAG_LEN - 1] & 0x0f;
		let mut selected_bytes = Zeroizing::new([0_u8; 4]);
		for candidate in 0_u8..16 {
			let matched = candidate.ct_eq(&offset);
			let index = usize::from(candidate);
			selected_bytes[0].conditional_assign(&tag[index], matched);
			selected_bytes[1].conditional_assign(&tag[index + 1], matched);
			selected_bytes[2].conditional_assign(&tag[index + 2], matched);
			selected_bytes[3].conditional_assign(&tag[index + 3], matched);
		}
		selected_bytes[0] &= 0x7f;
		let digits = self.config.digits;
		let mut value = Zeroizing::new(u32::from_be_bytes(*selected_bytes) % digits.modulus());
		let mut bytes = [0_u8; 8];
		for slot in bytes[..digits.count()].iter_mut().rev() {
			*slot = b'0' + (*value % 10) as u8;
			*value /= 10;
		}
		Code { bytes, digits }
	}

	/// Checks every step in the window and returns the newest matching step.
	///
	/// The comparison does not stop after a match. A protocol must consume the
	/// returned step atomically and reject an already-consumed step. At the Unix
	/// epoch and maximum timestamp, the window excludes unrepresentable steps.
	pub fn verify_code(
		&self,
		code: &Code,
		unix_secs: u64,
		window: VerificationWindow,
	) -> Option<u64> {
		if code.digits != self.config.digits {
			return None;
		}
		let current = unix_secs / self.config.step_secs;
		let start = current.saturating_sub(u64::from(window.past_steps));
		let end = current
			.saturating_add(u64::from(window.future_steps))
			.min(u64::MAX / self.config.step_secs);
		let mut matched_step = CtOption::new(0_u64, Choice::from(0));
		for step in start..=end {
			let candidate = self.code_for_step(step);
			let is_match = candidate.bytes.ct_eq(&code.bytes);
			matched_step.conditional_assign(&CtOption::new(step, Choice::from(1)), is_match);
		}
		Option::from(matched_step)
	}

	/// Enumerates all time steps intersecting an inclusive Unix-time interval.
	///
	/// The operation checks `step_limit` before allocating or generating codes.
	/// A verifier can seal keyed verifiers of these codes for preliminary rejection
	/// while retaining authoritative time and replay checks at acceptance.
	pub fn codes_in_interval(&self, interval: CodeInterval) -> Result<Vec<StepCode>, Error> {
		if interval.start_unix_secs > interval.end_unix_secs {
			return Err(Error::InvalidInterval);
		}
		let start = interval.start_unix_secs / self.config.step_secs;
		let end = interval.end_unix_secs / self.config.step_secs;
		let count = end
			.checked_sub(start)
			.and_then(|difference| difference.checked_add(1))
			.filter(|count| *count <= u64::from(interval.step_limit))
			.ok_or(Error::IntervalLimitExceeded)?;
		let mut codes = Vec::new();
		codes
			.try_reserve_exact(count as usize)
			.map_err(|_| Error::AllocationFailed)?;
		for step in start..=end {
			codes.push(StepCode {
				step,
				code: self.code_for_step(step),
			});
		}
		Ok(codes)
	}
}

impl fmt::Debug for Totp {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("Totp")
			.field("config", &self.config)
			.finish_non_exhaustive()
	}
}

/// An inclusive time interval and an explicit generation-work limit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CodeInterval {
	/// The first Unix second to cover.
	pub start_unix_secs: u64,
	/// The last Unix second to cover.
	pub end_unix_secs: u64,
	/// The maximum number of time steps to generate.
	pub step_limit: u16,
}

/// Labels displayed by an authenticator app during enrollment.
#[derive(Clone, Copy)]
pub struct ProvisioningLabels<'a> {
	/// The nonempty application or organization name, without a colon.
	pub issuer: &'a str,
	/// The nonempty account label, without a colon.
	pub account: &'a str,
}

impl fmt::Debug for ProvisioningLabels<'_> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("ProvisioningLabels")
			.field("issuer", &self.issuer)
			.field("account", &"[redacted]")
			.finish()
	}
}

/// A malformed code, secret, or interval.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
	/// The code has the wrong length or contains a non-ASCII digit.
	InvalidCode,
	/// The secret is shorter than [`MIN_SECRET_LEN`].
	InvalidSecret,
	/// The interval ends before it starts.
	InvalidInterval,
	/// The interval contains more steps than the caller permits.
	IntervalLimitExceeded,
	/// An enrollment label cannot be encoded in the provisioning URI.
	InvalidProvisioningLabels,
	/// Storage for the secret, generated codes or provisioning URI could not be allocated.
	AllocationFailed,
}

impl fmt::Display for Error {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::InvalidCode => "invalid TOTP code",
			Self::InvalidSecret => "invalid TOTP secret",
			Self::InvalidInterval => "invalid TOTP time interval",
			Self::IntervalLimitExceeded => "TOTP interval exceeds the step limit",
			Self::InvalidProvisioningLabels => "invalid TOTP provisioning labels",
			Self::AllocationFailed => "TOTP allocation failed",
		})
	}
}

impl std::error::Error for Error {}
