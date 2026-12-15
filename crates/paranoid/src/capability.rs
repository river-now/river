//! V2 stores a verifier for each randomly generated acquisition token.
//! A token authorizes one existing claim. The verifier never authorizes an API call.

use primitives_rs::crypto::{KEY32_LEN, Key32, key_derivation};

pub(crate) fn verifier(token: &[u8; KEY32_LEN], purpose: &'static str) -> [u8; KEY32_LEN] {
	let key = Key32::from_array(*token);
	*key_derivation::derive_key(
		&key,
		key_derivation::Context {
			salt: &[],
			purpose: purpose.as_bytes(),
			fields: &[],
		},
	)
	.expose_secret()
}
