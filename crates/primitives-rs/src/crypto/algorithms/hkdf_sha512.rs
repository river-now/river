//! HKDF-SHA512 extraction and expansion from RFC 5869.

use ::hmac::digest::{FixedOutput, KeyInit, Update};

const HASH_LEN: usize = 64;

/// The maximum HKDF output size in bytes.
pub const MAX_OUTPUT_LEN: usize = 255 * HASH_LEN;

/// Public extraction and expansion inputs from RFC 5869.
#[derive(Clone, Copy, Debug)]
pub struct Context<'a> {
	/// The extraction salt; an empty slice has RFC 5869's empty-salt meaning.
	pub salt: &'a [u8],
	/// The expansion information, concatenated without framing.
	pub info: &'a [&'a [u8]],
}

/// Extracts from input key material and expands into the caller's output buffer.
///
/// The caller must protect and clear the input and output. An invalid output
/// length leaves the output unchanged. HKDF does not stretch passwords.
pub fn derive_into(
	input_key_material: &[u8],
	context: Context<'_>,
	output: &mut [u8],
) -> Result<(), crate::crypto::OutputLengthError> {
	if output.len() > MAX_OUTPUT_LEN {
		return Err(crate::crypto::OutputLengthError {
			actual: output.len(),
			min: 0,
			max: MAX_OUTPUT_LEN,
		});
	}
	if output.is_empty() {
		return Ok(());
	}
	type Hmac = ::hmac::Hmac<::sha2::Sha512>;

	// RFC 5869 extraction and expansion finalize into protected storage.
	let mut extracted_key = zeroize::Zeroizing::new([0_u8; HASH_LEN]);
	let mut extract =
		<Hmac as KeyInit>::new_from_slice(context.salt).expect("HMAC accepts every key length");
	Update::update(&mut extract, input_key_material);
	extract.finalize_into((&mut *extracted_key).into());
	let expand =
		<Hmac as KeyInit>::new_from_slice(&*extracted_key).expect("HMAC accepts every key length");
	drop(extracted_key);

	let mut previous = zeroize::Zeroizing::new([0_u8; HASH_LEN]);
	for (index, chunk) in output.chunks_mut(HASH_LEN).enumerate() {
		let mut block = expand.clone();
		if index != 0 {
			Update::update(&mut block, &*previous);
		}
		for info in context.info {
			Update::update(&mut block, info);
		}
		Update::update(&mut block, &[(index + 1) as u8]);
		block.finalize_into((&mut *previous).into());
		chunk.copy_from_slice(&previous[..chunk.len()]);
	}
	Ok(())
}
