//! The version 3 hedged encrypted envelope protocol.
//!
//! The payload is padded, encrypted with XChaCha20-Poly1305, and encrypted with
//! AES-256-GCM-SIV. Both AEADs authenticate the base header and caller-associated
//! data. A complete 128-byte outer hedged MAC (`64B HMAC-SHA512 || 64B KMAC256`)
//! authenticates the base header, caller-associated data, and outer ciphertext
//! before either AEAD decrypts. See [`crate::crypto`] for key-commitment
//! assumptions and the shared hedged derivation protocol.

use crate::contract::{
	CRYPTO_ENVELOPE_MAGIC, CRYPTO_ENVELOPE_V3_AES_GCM_SIV_PURPOSE,
	CRYPTO_ENVELOPE_V3_OUTER_MAC_PURPOSE, CRYPTO_ENVELOPE_V3_XCHACHA_PURPOSE,
};
pub use crate::crypto::error::{DecryptError, EncryptError};
use crate::crypto::{
	Key32,
	algorithms::{aes256_gcm_siv, xchacha20_poly1305},
	error::{AllocationFailedError, RandomError},
	key_derivation,
	keysets::{KeyMatch, Keyset},
	mac,
};
use crate::random::secure_bytes::{fill_random_bytes, fill_random_bytes_with_source};
use crate::secret_bytes::{SecretBytes, allocate_byte_buffer};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

/// Maximum plaintext size, in bytes, that encryption accepts.
pub const MAX_PLAINTEXT_LEN: usize = 1 << 20;

/// Maximum associated-data size, in bytes, that encryption and decryption accept.
pub const MAX_ASSOCIATED_DATA_LEN: usize = 1 << 20;

/// Four bytes opening every envelope, identifying the format.
pub const MAGIC: &[u8; 4] = CRYPTO_ENVELOPE_MAGIC;
/// Format version byte following [`MAGIC`].
pub const VERSION: u8 = 3;
/// Suite identifier for XChaCha20-Poly1305, AES-256-GCM-SIV, and the full 128-byte outer MAC.
pub const SUITE_V3: u8 = 3;
/// Size, in bytes, of the per-envelope derivation salt.
pub const SALT_LEN: usize = 32;
/// Size, in bytes, of the true-length prefix inside a padded payload.
pub const TRUE_LENGTH_FIELD_LEN: usize = 8;
/// Combined authentication-tag bytes that the two cascade AEAD layers add.
pub const CASCADE_TAG_OVERHEAD_LEN: usize = xchacha20_poly1305::TAG_LEN + aes256_gcm_siv::TAG_LEN;
/// Header offset, in bytes, at which the derivation salt begins.
pub const SALT_OFFSET: usize = MAGIC.len() + 2;
/// Header offset, in bytes, at which the XChaCha20-Poly1305 nonce begins.
pub const XCHACHA_NONCE_OFFSET: usize = SALT_OFFSET + SALT_LEN;
/// Header offset, in bytes, at which the AES-256-GCM-SIV nonce begins.
pub const AES_GCM_SIV_NONCE_OFFSET: usize = XCHACHA_NONCE_OFFSET + xchacha20_poly1305::NONCE_LEN;
/// Header size, in bytes, before the outer hedged MAC.
pub const BASE_HEADER_LEN: usize = AES_GCM_SIV_NONCE_OFFSET + aes256_gcm_siv::NONCE_LEN;
/// Total bytes in the untruncated two-component outer hedged MAC (`HMAC-SHA512 || KMAC256`).
pub const OUTER_MAC_LEN: usize = mac::TAG_LEN;
/// Total header size, in bytes, preceding the cascade ciphertext.
pub const HEADER_LEN: usize = BASE_HEADER_LEN + OUTER_MAC_LEN;
const ENVELOPE_OVERHEAD_LEN: usize = HEADER_LEN + CASCADE_TAG_OVERHEAD_LEN;
const FIXED_OVERHEAD_LEN: usize = ENVELOPE_OVERHEAD_LEN + TRUE_LENGTH_FIELD_LEN;
/// Smallest byte length that any well-formed envelope can have.
pub const MIN_ENVELOPE_LEN: usize = round_up_to_padme_len(FIXED_OVERHEAD_LEN);

/// Maximum envelope size accepted by decryption.
pub const MAX_ENVELOPE_LEN: usize = round_up_to_padme_len(FIXED_OVERHEAD_LEN + MAX_PLAINTEXT_LEN);
/// Smallest padded payload, including its true-length field.
pub const MIN_PADDED_PAYLOAD_LEN: usize = MIN_ENVELOPE_LEN - ENVELOPE_OVERHEAD_LEN;
/// Largest padded payload, including its true-length field.
pub const MAX_PADDED_PAYLOAD_LEN: usize = MAX_ENVELOPE_LEN - ENVELOPE_OVERHEAD_LEN;

/// The inputs of [`encrypt`].
#[derive(Clone, Copy)]
pub struct EncryptInput<'a> {
	/// The bytes to encrypt, at most [`MAX_PLAINTEXT_LEN`] bytes. Compute the complete
	/// output length with [`envelope_len_for_plaintext_len`], or the capacity within an
	/// output-size limit with [`max_plaintext_len_for_envelope_limit`].
	pub plaintext: &'a [u8],
	/// Bytes that the envelope authenticates but does not store, at most
	/// [`MAX_ASSOCIATED_DATA_LEN`] bytes. Decryption needs the same bytes.
	pub associated_data: &'a [u8],
}

/// The inputs of [`decrypt`].
#[derive(Clone, Copy, Debug)]
pub struct DecryptInput<'a> {
	/// The envelope that [`encrypt`] returned.
	pub envelope: &'a [u8],
	/// The associated data that encryption used.
	pub associated_data: &'a [u8],
}

/// Encrypts bytes under the latest key in `keyset` and returns the envelope.
pub fn encrypt(keyset: &Keyset, input: EncryptInput<'_>) -> Result<Vec<u8>, EncryptError> {
	encrypt_with_key_and_fill(input, keyset.latest_key(), fill_random_bytes)
}

/// Decrypts an envelope with the first matching key in `keyset`, trying each
/// key from the latest to the oldest.
///
/// Decryption succeeds only with the same associated data, and with a keyset that has the same
/// purpose and holds the key that encrypted the envelope; see [`Keyset`].
pub fn decrypt(keyset: &Keyset, input: DecryptInput<'_>) -> Result<SecretBytes, DecryptError> {
	decrypt_with_key_match(keyset, input).map(|(plaintext, _)| plaintext)
}

pub(crate) fn decrypt_with_key_match(
	keyset: &Keyset,
	input: DecryptInput<'_>,
) -> Result<(SecretBytes, KeyMatch), DecryptError> {
	let envelope = input.envelope;
	validate_envelope_size(envelope)?;
	let parsed = ParsedEnvelope::parse(envelope)?;
	validate_decrypt_associated_data_len(input.associated_data.len())?;

	let mut decrypted = None;
	for (index, key) in keyset.latest_first_keys().iter().enumerate() {
		match decrypt_parsed_with_key(parsed, input.associated_data, key) {
			Ok(plaintext) if decrypted.is_none() => {
				decrypted = Some((plaintext, KeyMatch { index }));
			}
			Ok(_) | Err(DecryptError::DecryptionFailed) => {}
			Err(error) => return Err(error),
		}
	}

	decrypted.ok_or(DecryptError::DecryptionFailed)
}

/// Encrypts `input` under a purpose key using a caller-supplied random byte source.
pub fn encrypt_with_key_and_fill(
	input: EncryptInput<'_>,
	key: &Key32,
	mut random_fill_fn: impl FnMut(&mut [u8]) -> Result<(), RandomError>,
) -> Result<Vec<u8>, EncryptError> {
	let EncryptInput {
		plaintext,
		associated_data,
	} = input;
	let padded_payload_len = padded_payload_len_for_plaintext_len(plaintext.len()).ok_or(
		EncryptError::PlaintextTooLarge {
			actual: plaintext.len(),
			max: MAX_PLAINTEXT_LEN,
		},
	)?;

	if associated_data.len() > MAX_ASSOCIATED_DATA_LEN {
		return Err(EncryptError::AssociatedDataTooLarge {
			actual: associated_data.len(),
			max: MAX_ASSOCIATED_DATA_LEN,
		});
	}

	let mut padded_payload = SecretBytes::zeroed(padded_payload_len)?;
	let (length, payload) = padded_payload
		.expose_secret_mut()
		.split_at_mut(TRUE_LENGTH_FIELD_LEN);
	let (message, padding) = payload.split_at_mut(plaintext.len());
	length.copy_from_slice(&(plaintext.len() as u64).to_le_bytes());
	message.copy_from_slice(plaintext);
	if !padding.is_empty() {
		fill_random_bytes_with_source(padding, &mut random_fill_fn)?;
	}

	let mut salt = [0_u8; SALT_LEN];
	fill_random_bytes_with_source(&mut salt, &mut random_fill_fn)?;
	let mut xchacha_nonce = [0_u8; xchacha20_poly1305::NONCE_LEN];
	fill_random_bytes_with_source(&mut xchacha_nonce, &mut random_fill_fn)?;
	let mut aes_gcm_siv_nonce = [0_u8; aes256_gcm_siv::NONCE_LEN];
	fill_random_bytes_with_source(&mut aes_gcm_siv_nonce, &mut random_fill_fn)?;
	let base_header = build_base_header(&salt, &xchacha_nonce, &aes_gcm_siv_nonce);
	let associated_data_for_layers = build_layer_associated_data(LayerAssociatedDataInput {
		base_header: &base_header,
		associated_data,
	})?;
	let keys = derive_envelope_keys(key, &salt);
	let inner_ciphertext = SecretBytes::from_vec(
		xchacha20_poly1305::encrypt(
			&keys.xchacha,
			xchacha20_poly1305::EncryptInput {
				nonce: &xchacha_nonce,
				associated_data: &associated_data_for_layers,
				plaintext: padded_payload.expose_secret(),
			},
		)
		.map_err(encrypt_error)?,
	);
	drop(padded_payload);
	let ciphertext = aes256_gcm_siv::encrypt(
		&keys.aes_gcm_siv,
		aes256_gcm_siv::EncryptInput {
			nonce: &aes_gcm_siv_nonce,
			associated_data: &associated_data_for_layers,
			plaintext: inner_ciphertext.expose_secret(),
		},
	)
	.map_err(encrypt_error)?;
	drop(inner_ciphertext);
	drop(keys);
	drop(associated_data_for_layers);

	let outer_mac = outer_mac_for_envelope(key, &base_header, associated_data, &ciphertext);
	let header = build_header(&base_header, &outer_mac);
	let mut envelope = allocate_byte_buffer(header.len() + ciphertext.len())?;
	envelope.extend_from_slice(&header);
	envelope.extend_from_slice(&ciphertext);
	debug_assert!(envelope.len() <= MAX_ENVELOPE_LEN);

	Ok(envelope)
}

fn decrypt_parsed_with_key(
	parsed: ParsedEnvelope<'_>,
	associated_data: &[u8],
	key: &Key32,
) -> Result<SecretBytes, DecryptError> {
	let expected_outer_mac = Zeroizing::new(outer_mac_for_envelope(
		key,
		parsed.base_header,
		associated_data,
		parsed.ciphertext,
	));
	if !bool::from(expected_outer_mac.as_slice().ct_eq(parsed.outer_mac)) {
		return Err(DecryptError::DecryptionFailed);
	}
	drop(expected_outer_mac);
	let associated_data_for_layers = build_layer_associated_data(LayerAssociatedDataInput {
		base_header: parsed.base_header,
		associated_data,
	})?;
	let keys = derive_envelope_keys(key, parsed.salt);
	let inner_ciphertext = aes256_gcm_siv::decrypt(
		&keys.aes_gcm_siv,
		aes256_gcm_siv::DecryptInput {
			nonce: parsed.aes_gcm_siv_nonce,
			associated_data: &associated_data_for_layers,
			ciphertext: parsed.ciphertext,
		},
	)
	.map_err(decrypt_error)?;
	let padded_payload = xchacha20_poly1305::decrypt(
		&keys.xchacha,
		xchacha20_poly1305::DecryptInput {
			nonce: parsed.xchacha_nonce,
			associated_data: &associated_data_for_layers,
			ciphertext: inner_ciphertext.expose_secret(),
		},
	)
	.map_err(decrypt_error)?;
	drop(inner_ciphertext);
	drop(keys);
	plaintext_from_padded_payload(padded_payload)
}

fn encrypt_error(error: crate::crypto::AeadError) -> EncryptError {
	match error {
		crate::crypto::AeadError::AllocationFailed => EncryptError::AllocationFailed,
		crate::crypto::AeadError::MsgTooLarge | crate::crypto::AeadError::AuthenticationFailed => {
			unreachable!("envelope input bounds fit both encryption algorithms")
		}
	}
}

fn decrypt_error(error: crate::crypto::AeadError) -> DecryptError {
	match error {
		crate::crypto::AeadError::AllocationFailed => DecryptError::AllocationFailed,
		crate::crypto::AeadError::MsgTooLarge | crate::crypto::AeadError::AuthenticationFailed => {
			DecryptError::DecryptionFailed
		}
	}
}

struct EnvelopeKeys {
	xchacha: Key32,
	aes_gcm_siv: Key32,
}

fn derive_envelope_keys(key: &Key32, salt: &[u8; SALT_LEN]) -> EnvelopeKeys {
	let derive = |purpose| {
		key_derivation::derive_key(
			key,
			key_derivation::Context {
				salt,
				purpose,
				fields: &[],
			},
		)
	};
	EnvelopeKeys {
		xchacha: derive(CRYPTO_ENVELOPE_V3_XCHACHA_PURPOSE),
		aes_gcm_siv: derive(CRYPTO_ENVELOPE_V3_AES_GCM_SIV_PURPOSE),
	}
}

fn outer_mac_for_envelope(
	key: &Key32,
	base_header: &[u8; BASE_HEADER_LEN],
	associated_data: &[u8],
	ciphertext: &[u8],
) -> [u8; OUTER_MAC_LEN] {
	let outer_mac_key = key_derivation::derive_key(
		key,
		key_derivation::Context {
			salt: &base_header[SALT_OFFSET..XCHACHA_NONCE_OFFSET],
			purpose: CRYPTO_ENVELOPE_V3_OUTER_MAC_PURPOSE,
			fields: &[],
		},
	);
	let mut tag = [0_u8; OUTER_MAC_LEN];
	mac::authenticate_fields_with_key_into(
		&outer_mac_key,
		&[base_header, associated_data, ciphertext],
		&mut tag,
	);
	tag
}

/// Assembles the fixed base header fields authenticated by both AEADs and the outer MAC.
pub fn build_base_header(
	salt: &[u8; SALT_LEN],
	xchacha_nonce: &[u8; xchacha20_poly1305::NONCE_LEN],
	aes_gcm_siv_nonce: &[u8; aes256_gcm_siv::NONCE_LEN],
) -> [u8; BASE_HEADER_LEN] {
	let mut header = [0_u8; BASE_HEADER_LEN];
	header[..MAGIC.len()].copy_from_slice(MAGIC);
	header[MAGIC.len()] = VERSION;
	header[MAGIC.len() + 1] = SUITE_V3;
	header[SALT_OFFSET..XCHACHA_NONCE_OFFSET].copy_from_slice(salt);
	header[XCHACHA_NONCE_OFFSET..AES_GCM_SIV_NONCE_OFFSET].copy_from_slice(xchacha_nonce);
	header[AES_GCM_SIV_NONCE_OFFSET..BASE_HEADER_LEN].copy_from_slice(aes_gcm_siv_nonce);
	header
}

/// Appends the full 128-byte outer hedged MAC to the fixed base header fields.
pub fn build_header(
	base_header: &[u8; BASE_HEADER_LEN],
	outer_mac: &[u8; OUTER_MAC_LEN],
) -> [u8; HEADER_LEN] {
	let mut header = [0; HEADER_LEN];
	header[..BASE_HEADER_LEN].copy_from_slice(base_header);
	header[BASE_HEADER_LEN..].copy_from_slice(outer_mac);
	header
}

/// The inputs of [`build_layer_associated_data`].
#[derive(Clone, Copy)]
pub struct LayerAssociatedDataInput<'a> {
	/// The 74-byte base header preceding the outer hedged MAC.
	pub base_header: &'a [u8],
	/// The caller associated data.
	pub associated_data: &'a [u8],
}

/// Concatenates the base header and caller associated data into the byte string
/// that both cascade AEAD layers authenticate.
///
/// The caller checks `associated_data` against [`MAX_ASSOCIATED_DATA_LEN`]
/// first.
pub fn build_layer_associated_data(
	input: LayerAssociatedDataInput<'_>,
) -> Result<Vec<u8>, AllocationFailedError> {
	let total_len = input
		.base_header
		.len()
		.checked_add(input.associated_data.len())
		.ok_or(AllocationFailedError)?;
	let mut combined = allocate_byte_buffer(total_len)?;
	combined.extend_from_slice(input.base_header);
	combined.extend_from_slice(input.associated_data);
	Ok(combined)
}

/// Returns the exact envelope length in bytes for a plaintext length, or `None`
/// when the plaintext length exceeds [`MAX_PLAINTEXT_LEN`].
///
/// The length includes the encrypted length field, padding, public header, outer
/// hedged MAC, and AEAD authentication tags. Subtract `plaintext_len` from the
/// result to obtain the complete size overhead. Associated data and the keyset
/// purpose are not stored in the envelope and do not affect its length. This
/// calculation allocates nothing and does not encrypt or validate associated data.
pub const fn envelope_len_for_plaintext_len(plaintext_len: usize) -> Option<usize> {
	if plaintext_len > MAX_PLAINTEXT_LEN {
		return None;
	}
	Some(round_up_to_padme_len(FIXED_OVERHEAD_LEN + plaintext_len))
}

/// Returns the largest plaintext length in bytes that produces a complete envelope
/// within `envelope_len_limit`, or `None` when even an empty plaintext cannot fit.
///
/// The result accounts for padding buckets and never exceeds [`MAX_PLAINTEXT_LEN`],
/// even when the limit exceeds [`MAX_ENVELOPE_LEN`]. Every plaintext length from
/// zero through the result fits; a larger permitted plaintext does not fit.
/// This calculation allocates nothing.
///
/// For nested encryption, pass the outer layer's available plaintext capacity as
/// `envelope_len_limit`. Reserve any framing or encoding around the inner envelope
/// before this calculation, and subtract any framing inside the inner plaintext
/// from the result. See the [module example](crate::crypto::encryption#size-planning).
pub fn max_plaintext_len_for_envelope_limit(envelope_len_limit: usize) -> Option<usize> {
	if envelope_len_limit < MIN_ENVELOPE_LEN {
		return None;
	}
	let bounded_limit = envelope_len_limit.min(MAX_ENVELOPE_LEN);
	let multiple = padme_padding_multiple(bounded_limit);
	let envelope_len = bounded_limit & !(multiple - 1);
	Some((envelope_len - FIXED_OVERHEAD_LEN).min(MAX_PLAINTEXT_LEN))
}

// Inputs are bounded complete-envelope lengths, all greater than one byte.
const fn padme_padding_multiple(envelope_len: usize) -> usize {
	let exponent = envelope_len.ilog2();
	let precision = exponent.ilog2() + 1;
	1 << (exponent - precision)
}

const fn round_up_to_padme_len(unpadded_envelope_len: usize) -> usize {
	let multiple = padme_padding_multiple(unpadded_envelope_len);
	(unpadded_envelope_len + multiple - 1) & !(multiple - 1)
}

/// Returns the padding-bucket size that a plaintext of the given length occupies,
/// or `None` when `plaintext_len` exceeds [`MAX_PLAINTEXT_LEN`].
pub fn padded_payload_len_for_plaintext_len(plaintext_len: usize) -> Option<usize> {
	envelope_len_for_plaintext_len(plaintext_len)
		.map(|envelope_len| envelope_len - ENVELOPE_OVERHEAD_LEN)
}

pub(crate) fn is_valid_padded_payload_len(len: usize) -> bool {
	if !(MIN_PADDED_PAYLOAD_LEN..=MAX_PADDED_PAYLOAD_LEN).contains(&len) {
		return false;
	}
	let envelope_len = len + ENVELOPE_OVERHEAD_LEN;
	round_up_to_padme_len(envelope_len) == envelope_len
}

fn plaintext_from_padded_payload(
	mut padded_payload: SecretBytes,
) -> Result<SecretBytes, DecryptError> {
	if !is_valid_padded_payload_len(padded_payload.len()) {
		return Err(DecryptError::DecryptionFailed);
	}
	let mut length_bytes = [0_u8; TRUE_LENGTH_FIELD_LEN];
	length_bytes.copy_from_slice(&padded_payload.expose_secret()[..TRUE_LENGTH_FIELD_LEN]);
	let plaintext_len_u64 = u64::from_le_bytes(length_bytes);
	length_bytes.zeroize();
	let plaintext_len =
		usize::try_from(plaintext_len_u64).map_err(|_| DecryptError::DecryptionFailed)?;
	if plaintext_len > MAX_PLAINTEXT_LEN {
		return Err(DecryptError::DecryptionFailed);
	}
	let canonical_padded_len = padded_payload_len_for_plaintext_len(plaintext_len)
		.ok_or(DecryptError::DecryptionFailed)?;
	if canonical_padded_len != padded_payload.len() {
		return Err(DecryptError::DecryptionFailed);
	}

	let plaintext_start = TRUE_LENGTH_FIELD_LEN;
	let plaintext_end = plaintext_start + plaintext_len;
	padded_payload.retain_range(plaintext_start..plaintext_end);
	Ok(padded_payload)
}

fn validate_decrypt_associated_data_len(len: usize) -> Result<(), DecryptError> {
	if len > MAX_ASSOCIATED_DATA_LEN {
		return Err(DecryptError::AssociatedDataTooLarge {
			actual: len,
			max: MAX_ASSOCIATED_DATA_LEN,
		});
	}
	Ok(())
}

fn validate_envelope_size(envelope: &[u8]) -> Result<(), DecryptError> {
	if envelope.is_empty() {
		return Err(DecryptError::EmptyEnvelope);
	}
	if envelope.len() > MAX_ENVELOPE_LEN {
		return Err(DecryptError::EnvelopeTooLarge {
			actual: envelope.len(),
			max: MAX_ENVELOPE_LEN,
		});
	}
	Ok(())
}

/// Checks the format identifier before a streaming reader accepts the remaining bytes.
pub(crate) fn validate_prefix(prefix: &[u8; SALT_OFFSET]) -> Result<(), DecryptError> {
	if &prefix[..MAGIC.len()] != MAGIC {
		return Err(DecryptError::InvalidMagic);
	}
	let version = prefix[MAGIC.len()];
	if version != VERSION {
		return Err(DecryptError::UnsupportedVersion { version });
	}
	let suite = prefix[MAGIC.len() + 1];
	if suite != SUITE_V3 {
		return Err(DecryptError::UnsupportedSuite { suite });
	}
	Ok(())
}

#[derive(Clone, Copy)]
struct ParsedEnvelope<'a> {
	base_header: &'a [u8; BASE_HEADER_LEN],
	salt: &'a [u8; SALT_LEN],
	xchacha_nonce: &'a [u8; xchacha20_poly1305::NONCE_LEN],
	aes_gcm_siv_nonce: &'a [u8; aes256_gcm_siv::NONCE_LEN],
	ciphertext: &'a [u8],
	outer_mac: &'a [u8; OUTER_MAC_LEN],
}

impl<'a> ParsedEnvelope<'a> {
	fn parse(envelope: &'a [u8]) -> Result<Self, DecryptError> {
		if envelope.len() < MIN_ENVELOPE_LEN {
			return Err(DecryptError::EnvelopeTooShort {
				actual: envelope.len(),
				min: MIN_ENVELOPE_LEN,
			});
		}
		validate_prefix(
			envelope
				.first_chunk()
				.expect("a complete envelope contains the prefix"),
		)?;

		let ciphertext_len = envelope.len() - HEADER_LEN;
		let padded_payload_len = ciphertext_len - CASCADE_TAG_OVERHEAD_LEN;
		if !is_valid_padded_payload_len(padded_payload_len) {
			return Err(DecryptError::InvalidEnvelopeLength {
				actual: envelope.len(),
			});
		}

		Ok(Self {
			base_header: envelope[..BASE_HEADER_LEN]
				.try_into()
				.expect("the parsed base header has a fixed size"),
			salt: envelope[SALT_OFFSET..XCHACHA_NONCE_OFFSET]
				.try_into()
				.expect("the parsed salt has a fixed size"),
			xchacha_nonce: envelope[XCHACHA_NONCE_OFFSET..AES_GCM_SIV_NONCE_OFFSET]
				.try_into()
				.expect("the parsed XChaCha20-Poly1305 nonce has a fixed size"),
			aes_gcm_siv_nonce: envelope[AES_GCM_SIV_NONCE_OFFSET..BASE_HEADER_LEN]
				.try_into()
				.expect("the parsed AES-256-GCM-SIV nonce has a fixed size"),
			ciphertext: &envelope[HEADER_LEN..],
			outer_mac: envelope[BASE_HEADER_LEN..HEADER_LEN]
				.try_into()
				.expect("the parsed outer MAC has a fixed size"),
		})
	}
}

pub(crate) fn validate_envelope_structure(envelope: &[u8]) -> Result<(), DecryptError> {
	validate_envelope_size(envelope)?;
	ParsedEnvelope::parse(envelope).map(|_| ())
}
