//! Bounded hedged computational-work search and constant-cost verification.
//!
//! The 64-byte digest is `SHA512("primitives-rs/hedged-work/v1" || challenge[128]
//! || nonce:u64be) XOR SHA3-512("primitives-rs/hedged-work/v1" || challenge[128]
//! || nonce:u64be)`, where `challenge` is a complete 128-byte digest from the
//! hedged [`hash`] protocol. Both branches process the complete challenge.
//! A solution has at least the required number of leading zero bits. The
//! expected work assumes those bits of one branch remain unpredictable given
//! the other branch. A single nonce can satisfy different challenges by chance,
//! and a challenge can have no satisfying 64-bit nonce, particularly at
//! difficulties of 64 bits or more. A consuming protocol must authenticate
//! the challenge and difficulty, bind its exact operation and payload, and
//! enforce expiry and replay policy. Computational work is an admission cost, not
//! authentication or a standalone rate limit.

use crate::crypto::{
	algorithms::{sha3_512, sha512},
	hash,
};

const DOMAIN: &[u8] = crate::contract::CRYPTO_HEDGED_WORK_V1_DOMAIN;
const DIGEST_LEN: usize = sha512::DIGEST_LEN;
const _: () = assert!(sha512::DIGEST_LEN == sha3_512::DIGEST_LEN);
const _: () = assert!(DIGEST_LEN == 64);

/// A fixed challenge and explicit hedged computational-work requirement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProofOfWork {
	/// A complete hedged digest that binds the operation being charged.
	pub challenge: hash::Digest,
	/// The required leading zero bits. Zero explicitly disables computational cost.
	pub required_zero_bits: u8,
}

impl ProofOfWork {
	/// Checks one candidate with one SHA-512 hash, one SHA3-512 hash, and no allocation.
	pub fn verify(&self, nonce: u64) -> bool {
		let prefix = self.prefixed_hashers();
		self.matches_digest(&Self::finalize_candidate(&prefix, nonce))
	}

	/// Searches at most `max_candidates` nonces, allowing cancellation between calls.
	pub fn search(&self, input: SearchInput) -> SearchResult {
		let prefix = self.prefixed_hashers();
		let mut nonce = input.start_nonce;
		for _ in 0..input.max_candidates {
			if self.matches_digest(&Self::finalize_candidate(&prefix, nonce)) {
				return SearchResult::Solved { nonce };
			}
			match nonce.checked_add(1) {
				Some(next) => nonce = next,
				None => return SearchResult::Exhausted,
			}
		}
		SearchResult::Continue { next_nonce: nonce }
	}

	fn prefixed_hashers(&self) -> (sha512::Hasher, sha3_512::Hasher) {
		let mut sha2_hasher = sha512::Hasher::new();
		sha2_hasher.update(DOMAIN);
		sha2_hasher.update(self.challenge.as_bytes());
		let mut sha3_hasher = sha3_512::Hasher::new();
		sha3_hasher.update(DOMAIN);
		sha3_hasher.update(self.challenge.as_bytes());
		(sha2_hasher, sha3_hasher)
	}

	fn finalize_candidate(
		prefix: &(sha512::Hasher, sha3_512::Hasher),
		nonce: u64,
	) -> [u8; DIGEST_LEN] {
		let nonce_bytes = nonce.to_be_bytes();
		let mut sha2_hasher = prefix.0.clone();
		sha2_hasher.update(&nonce_bytes);
		let mut combined = [0_u8; DIGEST_LEN];
		sha2_hasher.finalize_into(&mut combined);

		let mut sha3_hasher = prefix.1.clone();
		sha3_hasher.update(&nonce_bytes);
		let mut sha3_digest = [0_u8; DIGEST_LEN];
		sha3_hasher.finalize_into(&mut sha3_digest);

		for (dst, src) in combined.iter_mut().zip(sha3_digest.iter()) {
			*dst ^= *src;
		}
		combined
	}

	fn matches_digest(&self, digest: &[u8; DIGEST_LEN]) -> bool {
		let complete_bytes = usize::from(self.required_zero_bits / 8);
		let remaining_bits = self.required_zero_bits % 8;
		let prefix_is_zero = digest[..complete_bytes].iter().all(|byte| *byte == 0);
		prefix_is_zero
			&& (remaining_bits == 0 || digest[complete_bytes] >> (8 - remaining_bits) == 0)
	}
}

/// Explicit bounds for one synchronous search call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SearchInput {
	/// The first nonce to check.
	pub start_nonce: u64,
	/// The maximum number of candidates to check before returning.
	pub max_candidates: u32,
}

/// The result of one bounded search call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchResult {
	/// A nonce satisfies the work requirement.
	Solved {
		/// The verified nonce.
		nonce: u64,
	},
	/// The search reached its work limit without a solution.
	Continue {
		/// The first unchecked nonce for a subsequent call.
		next_nonce: u64,
	},
	/// Every nonce from the supplied start through `u64::MAX` failed.
	Exhausted,
}
