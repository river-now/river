//! Balloon Hashing (ASIACRYPT 2016 Algorithm 1) over SHA3-512 with explicit costs
//! and a zeroizing workspace. This protocol adapts the mixing graph with its own
//! domain tags, field framing, parameter encoding and 128-bit neighbor sampling.
//!
//! This module implements single-buffer Balloon Hashing (`delta = 3`) over
//! [`crate::crypto::algorithms::sha3_512`], producing a 64-byte output with
//! password-independent memory indexing. Every index calculation depends only on
//! the public salt, round, block position, neighbor index, and hash counter.
//!
//! For stored password parameters, resource limits, and the hedged
//! `Argon2id` + `Balloon(SHA3-512)` key schedule, use
//! [`crate::crypto::password_derivation`]. Costs describe one invocation; callers
//! must bound concurrency separately. Execution is synchronous and creates no
//! threads.

use zeroize::Zeroizing;

use crate::contract::CRYPTO_BALLOON_SHA3_512_V1_DOMAIN;
use crate::crypto::algorithms::sha3_512;

/// Output and memory-block size in bytes (512 bits).
pub const BLOCK_LEN: usize = sha3_512::DIGEST_LEN;

/// Number of pseudorandom neighbor reads per block in each mixing round (`delta`).
pub const DELTA: u32 = 3;

/// Minimum supported number of 64-byte blocks in the workspace (`space_blocks`).
pub const MIN_SPACE_BLOCKS: u32 = 2;

/// Minimum supported number of mixing rounds (`time_rounds`).
pub const MIN_TIME_ROUNDS: u32 = 1;

/// Minimum supported salt length in bytes.
pub const MIN_SALT_LEN: usize = 8;

const DOMAIN: &[u8] = CRYPTO_BALLOON_SHA3_512_V1_DOMAIN;
const TAG_EXPAND_FIRST: u8 = 0x01;
const TAG_EXPAND_NEXT: u8 = 0x02;
const TAG_MIX_PREV: u8 = 0x03;
const TAG_MIX_INDEX: u8 = 0x04;
const TAG_MIX_OTHER: u8 = 0x05;

/// The explicit resource costs of one Balloon(SHA3-512) invocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Costs {
	/// The number of 64-byte blocks allocated in the workspace (`s_cost`).
	/// Total workspace memory is `space_blocks * 64` bytes.
	pub space_blocks: u32,
	/// The number of mixing rounds over the workspace (`t_cost`).
	pub time_rounds: u32,
}

/// Algorithm-valid costs for a 64-byte Balloon(SHA3-512) output.
///
/// Construction does not allocate the workspace or approve a resource budget.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Profile(Costs);

/// Borrowed inputs to Balloon(SHA3-512). The caller retains their storage.
pub struct Input<'a> {
	/// Password bytes, without normalization or encoding changes.
	pub password: &'a [u8],
	/// Public salt bytes; this implementation requires at least [`MIN_SALT_LEN`] bytes.
	pub salt: &'a [u8],
	/// Optional independently held secret material; use an empty slice to omit it.
	pub secret: &'a [u8],
	/// Optional algorithm-associated data; use an empty slice to omit it.
	pub associated_data: &'a [u8],
}

impl Profile {
	/// Checks the algorithm's cost bounds without allocating memory.
	pub fn new(costs: Costs) -> Result<Self, Error> {
		if costs.space_blocks < MIN_SPACE_BLOCKS || costs.time_rounds < MIN_TIME_ROUNDS {
			return Err(Error::InvalidProfile);
		}
		let Ok(blocks) = usize::try_from(costs.space_blocks) else {
			return Err(Error::InvalidProfile);
		};
		if blocks
			.checked_mul(BLOCK_LEN)
			.is_none_or(|total| total > isize::MAX as usize)
		{
			return Err(Error::InvalidProfile);
		}
		// Total SHA3-512 calls are space_blocks + time_rounds * space_blocks * (1 + 2 * DELTA).
		// Rejecting profiles that would overflow the 64-bit hash counter keeps every call unique.
		let mix_calls_per_block = 1_u128 + 2_u128 * u128::from(DELTA);
		let total_calls = u128::from(costs.space_blocks)
			* (1_u128 + u128::from(costs.time_rounds) * mix_calls_per_block);
		if total_calls > u128::from(u64::MAX) {
			return Err(Error::InvalidProfile);
		}
		Ok(Self(costs))
	}

	/// Returns the exact costs that participate in the algorithm's input.
	pub const fn costs(&self) -> Costs {
		self.0
	}

	/// Derives a 64-byte output and clears the allocated workspace before returning.
	///
	/// Approve untrusted costs before calling this operation, or use the bounded
	/// API in [`crate::crypto::password_derivation`]. Input errors precede allocation.
	pub fn derive_bytes(&self, input: Input<'_>) -> Result<Zeroizing<[u8; BLOCK_LEN]>, Error> {
		if input.password.len() > u32::MAX as usize
			|| input.salt.len() < MIN_SALT_LEN
			|| input.salt.len() > u32::MAX as usize
			|| input.secret.len() > u32::MAX as usize
			|| input.associated_data.len() > u32::MAX as usize
		{
			return Err(Error::InvalidInput);
		}

		let space_blocks = self.0.space_blocks as usize;
		let mut blocks: Zeroizing<Vec<[u8; BLOCK_LEN]>> = Zeroizing::new(Vec::new());
		blocks
			.try_reserve_exact(space_blocks)
			.map_err(|_| Error::AllocationFailed)?;
		blocks.resize(space_blocks, [0_u8; BLOCK_LEN]);

		let mut hash_counter: u64 = 0;

		// Step 1: Expand.
		{
			let mut hasher = sha3_512::Hasher::new();
			hasher.update(DOMAIN);
			hasher.update(&[TAG_EXPAND_FIRST]);
			hasher.update(&hash_counter.to_be_bytes());
			hash_counter += 1;
			for field in [
				input.password,
				input.salt,
				input.secret,
				input.associated_data,
			] {
				hasher.update(&(field.len() as u64).to_be_bytes());
				hasher.update(field);
			}
			hasher.update(&self.0.space_blocks.to_be_bytes());
			hasher.update(&self.0.time_rounds.to_be_bytes());
			hasher.update(&DELTA.to_be_bytes());
			hasher.finalize_into(&mut blocks[0]);
		}

		let mut expand_prefix = sha3_512::Hasher::new();
		expand_prefix.update(DOMAIN);
		expand_prefix.update(&[TAG_EXPAND_NEXT]);
		for m in 1..space_blocks {
			let mut hasher = expand_prefix.clone();
			hasher.update(&hash_counter.to_be_bytes());
			hash_counter += 1;
			hasher.update(&blocks[m - 1]);
			hasher.finalize_into(&mut blocks[m]);
		}

		// Step 2: Mix with data-independent neighbor indices.
		let mut mix_prev_prefix = sha3_512::Hasher::new();
		mix_prev_prefix.update(DOMAIN);
		mix_prev_prefix.update(&[TAG_MIX_PREV]);

		let mut mix_index_prefix = sha3_512::Hasher::new();
		mix_index_prefix.update(DOMAIN);
		mix_index_prefix.update(&[TAG_MIX_INDEX]);

		let mut mix_other_prefix = sha3_512::Hasher::new();
		mix_other_prefix.update(DOMAIN);
		mix_other_prefix.update(&[TAG_MIX_OTHER]);

		let salt_len_be = (input.salt.len() as u64).to_be_bytes();
		let space_blocks_u128 = u128::from(self.0.space_blocks);
		let mut next_block = Zeroizing::new([0_u8; BLOCK_LEN]);
		let mut mix_index_block = Zeroizing::new([0_u8; BLOCK_LEN]);

		for t in 0..self.0.time_rounds {
			let t_be = t.to_be_bytes();
			for m in 0..space_blocks {
				let prev_index = if m == 0 { space_blocks - 1 } else { m - 1 };
				let mut hasher = mix_prev_prefix.clone();
				hasher.update(&hash_counter.to_be_bytes());
				hash_counter += 1;
				hasher.update(&blocks[prev_index]);
				hasher.update(&blocks[m]);
				hasher.finalize_into(&mut next_block);
				blocks[m] = *next_block;

				let m_be = (m as u32).to_be_bytes();
				for i in 0..DELTA {
					let mut mix_index_hasher = mix_index_prefix.clone();
					mix_index_hasher.update(&hash_counter.to_be_bytes());
					hash_counter += 1;
					mix_index_hasher.update(&salt_len_be);
					mix_index_hasher.update(input.salt);
					mix_index_hasher.update(&t_be);
					mix_index_hasher.update(&m_be);
					mix_index_hasher.update(&i.to_be_bytes());
					mix_index_hasher.finalize_into(&mut mix_index_block);
					let other = (u128::from_be_bytes(
						mix_index_block[..16]
							.try_into()
							.expect("64-byte SHA3-512 digest holds 16 index bytes"),
					) % space_blocks_u128) as usize;

					let mut other_hasher = mix_other_prefix.clone();
					other_hasher.update(&hash_counter.to_be_bytes());
					hash_counter += 1;
					other_hasher.update(&blocks[m]);
					other_hasher.update(&blocks[other]);
					other_hasher.finalize_into(&mut next_block);
					blocks[m] = *next_block;
				}
			}
		}

		// Step 3: Extract.
		Ok(Zeroizing::new(blocks[space_blocks - 1]))
	}
}

/// A Balloon(SHA3-512) parameter, input, or allocation failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
	/// The costs violate the algorithm's bounds.
	InvalidProfile,
	/// An input length violates the implementation's documented bounds.
	InvalidInput,
	/// The workspace could not be allocated.
	AllocationFailed,
}

impl std::fmt::Display for Error {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(match self {
			Self::InvalidProfile => "invalid Balloon(SHA3-512) profile",
			Self::InvalidInput => "invalid Balloon(SHA3-512) input",
			Self::AllocationFailed => "Balloon(SHA3-512) workspace allocation failed",
		})
	}
}

impl std::error::Error for Error {}
