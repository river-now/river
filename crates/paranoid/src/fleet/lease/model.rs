use primitives_rs::encoding::binary_to_text::ByteEncoding;
use primitives_rs::id::time_sortable as id;
use primitives_rs::secret_bytes::SecretToken32;
use primitives_rs::time::duration_to_ceil_micros_i64;
use subtle::ConstantTimeEq;

use crate::contract::constants::HOLDER_SEPARATOR;
use crate::error::ParanoidError;
use crate::invalid_input::InvalidInputError;

use super::{
	LEASE_TOKEN_LEN, MAX_CLAIM_DURATION, MAX_HOLDER_ID_LEN, MAX_LEASE_KEY_LEN, MIN_CLAIM_DURATION,
	StdDuration,
};

/// Validated persisted coordination key.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct LeaseKey(pub(super) String);

/// Diagnostic label on a coordination claim, Semaphore slot, or Throttler permit.
///
/// [`HolderPrefix::generate_holder_id`] generates a label for one acquisition from an explicit
/// prefix and a new sortable identifier. Labels and snapshots grant no authority; private
/// acquisition capabilities authorize state changes.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct HolderId(pub(super) String);

/// Validated name of the process that acquires Fleet claims.
///
/// Every holder identifier that a Fleet store generates starts with its prefix. The key of a
/// claim says what is held, so the prefix says which process holds it, such as an instance
/// name or a pod name.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct HolderPrefix(String);

/// Positive lease ownership generation.
///
/// A claim of a key that follows an expired or released claim of the same key gets a larger
/// token than every earlier claim of that key, and a renewal keeps the token of its claim.
/// Paranoid cannot stop a holder from continuing its work after its claim expires. An external
/// resource that must reject such a holder must receive the token with every request, must
/// remember the largest token that it has seen for the key, and must reject a request that
/// carries a smaller token. The claims of a lease, a mutex, a once task, a cron, and a cache
/// computation expose this token. A semaphore slot and a throttler slot have none.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct FencingToken(u64);

#[derive(Clone, Debug)]
pub(crate) struct Token(SecretToken32);

/// Validated coordination claim duration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClaimDuration {
	positive_micros: i64,
}

impl LeaseKey {
	/// Validates and joins key parts into a persisted coordination key.
	pub fn from_parts<S, I>(parts: I) -> Result<Self, InvalidInputError>
	where
		S: AsRef<str>,
		I: IntoIterator<Item = S>,
	{
		crate::records::key_parts::join_key_parts(
			String::new(),
			parts,
			MAX_LEASE_KEY_LEN,
			|actual, _| {
				Err(InvalidInputError::new(
					"lease_key",
					format!(
						"coordination key is at least {actual} bytes, maximum is {MAX_LEASE_KEY_LEN}"
					),
				))
			},
		)
		.map(Self)
	}

	/// Returns the persisted key text.
	pub fn as_str(&self) -> &str {
		&self.0
	}

	/// Builds the lease key of an identity that Paranoid derives, such as a Cache entry or a
	/// Once. The identity keeps the key of `parts`, its present key, whenever that key is at most
	/// `MAX_LEASE_KEY_LEN` bytes long because deployments of different versions must use one key
	/// for one identity. An identity with a longer present key gets the key of `digest_label` and
	/// the lowercase hex BLAKE3 digest of the bytes that `framed_identity_fn` returns.
	pub(crate) fn from_parts_or_digest<S, I, B>(
		parts: I,
		digest_label: &'static str,
		framed_identity_fn: impl FnOnce() -> B,
	) -> Result<Self, InvalidInputError>
	where
		S: AsRef<str>,
		I: IntoIterator<Item = S>,
		B: AsRef<[u8]>,
	{
		crate::records::key_parts::join_key_parts(
			String::new(),
			parts,
			MAX_LEASE_KEY_LEN,
			|_, remaining| {
				for part in remaining {
					crate::records::key_parts::validate_key_part(part.as_ref())?;
				}
				let digest = blake3::hash(framed_identity_fn().as_ref());
				Self::from_parts([
					digest_label,
					ByteEncoding::HexLower.encode(digest.as_bytes()).as_str(),
				])
				.map(|key| key.0)
			},
		)
		.map(Self)
	}
}

impl HolderId {
	/// Validates and copies a coordination holder identifier.
	pub(crate) fn new(input: impl AsRef<str>) -> Result<Self, InvalidInputError> {
		let input = input.as_ref();
		validate_holder_id(input)?;
		Ok(Self(input.to_owned()))
	}

	/// Returns the holder identifier text.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl HolderPrefix {
	/// Validates and copies the name of the process.
	///
	/// The name must be non-empty, must not contain null bytes, and must leave room for the
	/// separator and a sortable identifier within a holder ID's limit of 512 bytes.
	pub fn new(input: impl AsRef<str>) -> Result<Self, InvalidInputError> {
		let input = input.as_ref();
		if input.is_empty() {
			return Err(InvalidInputError::new(
				"holder_prefix",
				"Fleet holder prefix must not be empty",
			));
		}
		if input.as_bytes().contains(&0) {
			return Err(InvalidInputError::new(
				"holder_prefix",
				"Fleet holder prefix must not contain null bytes",
			));
		}
		if input.len() > MAX_HOLDER_PREFIX_LEN {
			return Err(InvalidInputError::new(
				"holder_prefix",
				format!(
					"Fleet holder prefix is {} bytes, maximum is {MAX_HOLDER_PREFIX_LEN}",
					input.len()
				),
			));
		}
		Ok(Self(input.to_owned()))
	}

	/// Returns the prefix text.
	pub fn as_str(&self) -> &str {
		&self.0
	}

	/// Generates a holder identifier for one acquisition: the prefix, a separator, and a new
	/// sortable identifier.
	pub fn generate_holder_id(&self) -> Result<HolderId, ParanoidError> {
		Self::generate_holder_id_for_prefix(&self.0)
	}

	/// Generates a holder identifier from an already-validated prefix string.
	pub(crate) fn generate_holder_id_for_prefix(prefix: &str) -> Result<HolderId, ParanoidError> {
		let id = id::SortableId::generate().map_err(|error| {
			ParanoidError::internal_with_source(
				"failed to generate a Fleet holder identifier",
				error,
			)
		})?;
		let holder_id = format!("{prefix}{HOLDER_SEPARATOR}{}", id.to_text());
		Ok(HolderId::new(holder_id)
			.expect("a valid prefix, a separator, and a sortable identifier form a valid holder"))
	}
}

/// Maximum accepted holder prefix length, in bytes.
pub const MAX_HOLDER_PREFIX_LEN: usize =
	MAX_HOLDER_ID_LEN - HOLDER_SEPARATOR.len() - id::SORTABLE_ID_TEXT_LEN;

impl FencingToken {
	/// Returns the unsigned generation. Compare all 64 bits in unsigned order.
	/// A V1 claim keeps its positive signed value. Native claims use the upper
	/// half of the unsigned range, so every grant exceeds every imported token.
	pub fn as_u64(self) -> u64 {
		self.0
	}

	// PostgreSQL stores the same bits in an int8. The native identity
	// sequence runs from i64::MIN to -1, in unsigned order, without cycling.
	pub(crate) fn from_native(value: i64) -> Result<Self, ParanoidError> {
		if value >= 0 {
			return Err(ParanoidError::invalid_state(
				"expected a native fencing token",
			));
		}
		Ok(Self(value.cast_unsigned()))
	}

	pub(crate) fn from_storage(value: i64) -> Result<Self, ParanoidError> {
		if value < 0 {
			Self::from_native(value)
		} else {
			Self::from_i64(value)
		}
	}

	pub(crate) fn from_i64(value: i64) -> Result<Self, ParanoidError> {
		if value <= 0 {
			return Err(ParanoidError::invalid_state(format!(
				"persisted coordination fencing token must be positive, got {value}"
			)));
		}
		Ok(Self(value.cast_unsigned()))
	}
}

impl Token {
	pub(crate) fn generate() -> Result<Self, ParanoidError> {
		SecretToken32::generate().map(Self).map_err(|error| {
			ParanoidError::internal_with_source(
				"failed to generate a coordination claim token",
				error,
			)
		})
	}

	pub(crate) fn as_bytes(&self) -> &[u8; LEASE_TOKEN_LEN] {
		self.0.expose_secret()
	}
}

impl PartialEq for Token {
	fn eq(&self, other: &Self) -> bool {
		self.0.ct_eq(&other.0).into()
	}
}

impl Eq for Token {}

impl ClaimDuration {
	/// Validates a coordination claim duration. The local monotonic clock must
	/// support the deadline after rounding up to whole microseconds.
	pub fn new(duration: StdDuration) -> Result<Self, InvalidInputError> {
		if !(MIN_CLAIM_DURATION..=MAX_CLAIM_DURATION).contains(&duration) {
			return Err(InvalidInputError::new(
				"claim_duration",
				format!(
					"coordination claim duration must be between {MIN_CLAIM_DURATION:?} and {MAX_CLAIM_DURATION:?} inclusive"
				),
			));
		}
		let positive_micros =
			duration_to_ceil_micros_i64(duration).expect("validated claim duration");
		let claim = Self { positive_micros };
		claim.deadline()?;
		Ok(claim)
	}

	pub(crate) fn deadline(self) -> Result<tokio::time::Instant, InvalidInputError> {
		crate::invalid_input::local_deadline("claim_duration", self.as_duration())
	}

	/// Returns the claim duration rounded up to whole database microseconds.
	pub fn as_duration(self) -> StdDuration {
		StdDuration::from_micros(self.positive_micros as u64)
	}

	pub(crate) fn positive_micros(self) -> i64 {
		self.positive_micros
	}
}

fn validate_holder_id(holder_id: &str) -> Result<(), InvalidInputError> {
	if holder_id.is_empty() {
		return Err(InvalidInputError::new(
			"holder_id",
			"coordination holder identifier must not be empty",
		));
	}
	if holder_id.as_bytes().contains(&0) {
		return Err(InvalidInputError::new(
			"holder_id",
			"coordination holder identifier must not contain null bytes",
		));
	}
	let actual = holder_id.len();
	if actual > MAX_HOLDER_ID_LEN {
		return Err(InvalidInputError::new(
			"holder_id",
			format!(
				"coordination holder identifier is {actual} bytes, maximum is {MAX_HOLDER_ID_LEN}"
			),
		));
	}
	Ok(())
}
