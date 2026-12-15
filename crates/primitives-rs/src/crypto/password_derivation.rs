//! Hedged password-derived root keys with stored parameters and explicit resource limits.
//!
//! Each derivation runs two fundamentally unrelated memory-hard password-hashing
//! algorithms on the same password, salt, and optional secret:
//! Argon2id version 19 (BLAKE2b ARX) and Balloon Hashing over SHA3-512 (Keccak
//! sponge with password-independent memory indexing). Each branch feeds the shared
//! hedged KDF (`HKDF-SHA512 XOR KMAC256`) with distinct domain separation and the
//! encoded parameters, and the two 32-byte branch outputs are combined with XOR
//! into the final root key. The branches run sequentially, releasing the
//! Argon2id workspace before allocating the Balloon workspace. Retaining a
//! branch's stretching cost assumes its derived key remains hard to compute
//! given the other branch's output.
//!
//! Choose costs for the target devices and bound concurrent invocations. There
//! is no implicit profile, automatic calibration, or downgrade. Applications must
//! measure their selected [`Costs`] on target hardware. Run synchronous derivation
//! on a worker when an event loop must remain responsive. Password bytes are
//! accepted exactly as provided; the application owns text encoding and policy.
//!
//! # Version 2 protocol
//!
//! Parameters encode as `PWDK || 0x02 || argon2_memory_kib:u32be ||
//! argon2_iterations:u32be || argon2_lanes:u32be || balloon_space_blocks:u32be ||
//! balloon_time_rounds:u32be || salt:32`, exactly 57 bytes. Parsing checks both
//! algorithms' bounds without allocating a workspace or authenticating the
//! parameters. An explicit [`ResourceLimits`] policy must accept all costs and the
//! password length before either algorithm allocates or executes. Select that
//! policy independently of untrusted parameters. Applications can compare
//! [`Parameters::profile`] with an approved [`Profile`] to enforce cost floors or
//! an exact allowlist.
//!
//! Compute:
//!
//! ```text
//! A = Argon2id-19(password, salt, argon2_costs, output_len=32, secret, associated_data=empty)
//! B = Balloon-SHA3-512(password, salt, balloon_costs, secret, associated_data=empty)   // 64 bytes
//! R_a = derive_key(A, Context { salt: empty, purpose: "primitives-rs/password-derivation/v2/argon2id", fields: [encoded_parameters] })
//! R_b = derive_key(B[..32], Context { salt: empty, purpose: "primitives-rs/password-derivation/v2/balloon-sha3-512", fields: [B[32..64], encoded_parameters] })
//! root = R_a XOR R_b
//! ```
//!
//! Both workspaces and all intermediate outputs are zeroized on drop. The
//! resulting root is secret key material and must not be stored as a public
//! password verifier.
//!
//! Changing parameters or the password changes the derived root. To preserve
//! encrypted application data across such changes, protect an independently
//! generated master key with [`crate::crypto::password_encrypted_key`].

use crate::crypto::{
	KEY32_LEN, Key32, RandomError,
	algorithms::{argon2id, balloon_sha3_512},
	key_derivation,
};

/// The encoded size of version 2 password-derivation parameters.
pub const PARAMETERS_LEN: usize = 57;
const PREFIX: &[u8; 5] = crate::contract::CRYPTO_PASSWORD_DERIVATION_V2_PREFIX;

/// Explicit resource costs for the Argon2id branch of hedged password derivation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Argon2idCosts {
	/// The memory cost in KiB.
	pub memory_kib: u32,
	/// The number of passes over memory.
	pub iterations: u32,
	/// The number of algorithm lanes, which does not select a thread count.
	pub lanes: u32,
}

/// Explicit resource costs for the Balloon(SHA3-512) branch of hedged password derivation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BalloonCosts {
	/// The number of 64-byte blocks allocated in the workspace.
	pub space_blocks: u32,
	/// The number of mixing rounds over the workspace.
	pub time_rounds: u32,
}

/// Explicit resource costs for both branches of hedged password derivation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Costs {
	/// Resource costs for the Argon2id (BLAKE2b) branch.
	pub argon2id: Argon2idCosts,
	/// Resource costs for the Balloon(SHA3-512) (Keccak sponge) branch.
	pub balloon: BalloonCosts,
}

/// Algorithm-valid costs for both Argon2id and Balloon(SHA3-512).
///
/// Construction validates both profiles without allocating a workspace or
/// approving a resource budget.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Profile {
	argon2id: argon2id::Profile,
	balloon: balloon_sha3_512::Profile,
}

impl Profile {
	/// Checks both algorithms' cost bounds without allocating memory.
	pub fn new(costs: Costs) -> Result<Self, Error> {
		let argon2id = argon2id::Profile::new(argon2id::Costs {
			memory_kib: costs.argon2id.memory_kib,
			iterations: costs.argon2id.iterations,
			lanes: costs.argon2id.lanes,
		})
		.map_err(|_| Error::InvalidParameters)?;
		let balloon = balloon_sha3_512::Profile::new(balloon_sha3_512::Costs {
			space_blocks: costs.balloon.space_blocks,
			time_rounds: costs.balloon.time_rounds,
		})
		.map_err(|_| Error::InvalidParameters)?;
		Ok(Self { argon2id, balloon })
	}

	/// Returns the exact costs for both branches.
	pub fn costs(&self) -> Costs {
		let argon2id = self.argon2id.costs();
		let balloon = self.balloon.costs();
		Costs {
			argon2id: Argon2idCosts {
				memory_kib: argon2id.memory_kib,
				iterations: argon2id.iterations,
				lanes: argon2id.lanes,
			},
			balloon: BalloonCosts {
				space_blocks: balloon.space_blocks,
				time_rounds: balloon.time_rounds,
			},
		}
	}
}

/// A 32-byte public salt. Generate a fresh salt for each new password record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PasswordSalt([u8; 32]);
impl PasswordSalt {
	/// Generates a salt through the platform's secure random source.
	pub fn generate() -> Result<Self, RandomError> {
		crate::random::secure_bytes::generate_random_byte_array().map(Self)
	}
	/// Wraps an existing protocol's salt bytes.
	pub const fn from_array(bytes: [u8; 32]) -> Self {
		Self(bytes)
	}
	/// Returns the public salt bytes.
	pub const fn as_bytes(&self) -> &[u8; 32] {
		&self.0
	}
}

/// Parsed public parameters. Their validity does not establish their authenticity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Parameters {
	profile: Profile,
	salt: PasswordSalt,
}

/// Secret inputs that the caller must protect and clear.
#[derive(Clone, Copy)]
pub struct Input<'a> {
	/// Exact password bytes, including any embedded zero bytes.
	pub password: &'a [u8],
	/// An optional separately held secret. Every derivation requires the same value.
	pub additional_secret: Option<&'a Key32>,
}

/// Maximum per-invocation costs, chosen independently of an untrusted record.
///
/// These ceilings do not enforce password quality or minimum costs. Argon2id
/// memory is measured in KiB; the lane count does not start additional threads.
/// Balloon workspace memory is `max_balloon_space_blocks * 64` bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResourceLimits {
	/// Maximum Argon2id memory cost in KiB.
	pub max_argon2id_memory_kib: u32,
	/// Maximum Argon2id passes over memory.
	pub max_argon2id_iterations: u32,
	/// Maximum Argon2id algorithm lanes.
	pub max_argon2id_lanes: u32,
	/// Maximum Balloon(SHA3-512) 64-byte workspace blocks.
	pub max_balloon_space_blocks: u32,
	/// Maximum Balloon(SHA3-512) mixing rounds.
	pub max_balloon_time_rounds: u32,
	/// Maximum password length in bytes. Both algorithms also require the length
	/// to fit in a `u32`.
	pub max_password_len: usize,
}
impl ResourceLimits {
	/// Checks all costs for both branches and the password length without allocating a workspace.
	pub fn check(&self, profile: &Profile, password_len: usize) -> Result<(), Error> {
		let costs = profile.costs();
		if costs.argon2id.memory_kib > self.max_argon2id_memory_kib
			|| costs.argon2id.iterations > self.max_argon2id_iterations
			|| costs.argon2id.lanes > self.max_argon2id_lanes
			|| costs.balloon.space_blocks > self.max_balloon_space_blocks
			|| costs.balloon.time_rounds > self.max_balloon_time_rounds
		{
			return Err(Error::ResourceLimitExceeded);
		}
		if password_len > self.max_password_len || password_len > u32::MAX as usize {
			return Err(Error::PasswordTooLong);
		}
		Ok(())
	}
}

impl Parameters {
	/// Combines a chosen profile with an existing protocol salt.
	pub fn new(profile: Profile, salt: PasswordSalt) -> Self {
		Self { profile, salt }
	}
	/// Generates a fresh salt for a chosen profile.
	pub fn generate(profile: Profile) -> Result<Self, RandomError> {
		Ok(Self::new(profile, PasswordSalt::generate()?))
	}
	/// Returns the hedged password-derivation profile without performing derivation.
	pub fn profile(&self) -> &Profile {
		&self.profile
	}
	/// Returns the public salt.
	pub fn salt(&self) -> &PasswordSalt {
		&self.salt
	}
	/// Encodes the version, exact costs for both branches, and salt.
	pub fn to_bytes(&self) -> [u8; PARAMETERS_LEN] {
		let mut bytes = [0; PARAMETERS_LEN];
		bytes[..5].copy_from_slice(PREFIX);
		let costs = self.profile.costs();
		bytes[5..9].copy_from_slice(&costs.argon2id.memory_kib.to_be_bytes());
		bytes[9..13].copy_from_slice(&costs.argon2id.iterations.to_be_bytes());
		bytes[13..17].copy_from_slice(&costs.argon2id.lanes.to_be_bytes());
		bytes[17..21].copy_from_slice(&costs.balloon.space_blocks.to_be_bytes());
		bytes[21..25].copy_from_slice(&costs.balloon.time_rounds.to_be_bytes());
		bytes[25..].copy_from_slice(self.salt.as_bytes());
		bytes
	}
	/// Parses an exact version 2 encoding without allocating a workspace.
	pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
		if bytes.len() != PARAMETERS_LEN || &bytes[..5] != PREFIX {
			return Err(Error::InvalidParameters);
		}
		let number = |range: std::ops::Range<usize>| {
			u32::from_be_bytes(bytes[range].try_into().expect("four bytes"))
		};
		let profile = Profile::new(Costs {
			argon2id: Argon2idCosts {
				memory_kib: number(5..9),
				iterations: number(9..13),
				lanes: number(13..17),
			},
			balloon: BalloonCosts {
				space_blocks: number(17..21),
				time_rounds: number(21..25),
			},
		})?;
		Ok(Self::new(
			profile,
			PasswordSalt::from_array(bytes[25..].try_into().expect("32 bytes")),
		))
	}
	/// Derives a hedged root key after checking the explicit resource limits.
	pub fn derive_key(&self, input: Input<'_>, limits: ResourceLimits) -> Result<Key32, Error> {
		limits.check(&self.profile, input.password.len())?;
		let secret = input
			.additional_secret
			.map_or(&[][..], |key| key.expose_secret());
		let encoded_params = self.to_bytes();

		let argon2_out = self
			.profile
			.argon2id
			.derive_key(argon2id::Input {
				password: input.password,
				salt: self.salt.as_bytes(),
				secret,
				associated_data: b"",
			})
			.map_err(Error::Argon2id)?;
		let branch_a = key_derivation::derive_key(
			&argon2_out,
			key_derivation::Context {
				salt: b"",
				purpose: crate::contract::CRYPTO_PASSWORD_DERIVATION_V2_ARGON2ID_PURPOSE,
				fields: &[&encoded_params],
			},
		);
		drop(argon2_out);

		let balloon_out = self
			.profile
			.balloon
			.derive_bytes(balloon_sha3_512::Input {
				password: input.password,
				salt: self.salt.as_bytes(),
				secret,
				associated_data: b"",
			})
			.map_err(Error::Balloon)?;
		let mut balloon_key = Key32::zeroed();
		balloon_key
			.as_mut_bytes()
			.copy_from_slice(&balloon_out[..KEY32_LEN]);
		let branch_b = key_derivation::derive_key(
			&balloon_key,
			key_derivation::Context {
				salt: b"",
				purpose: crate::contract::CRYPTO_PASSWORD_DERIVATION_V2_BALLOON_PURPOSE,
				fields: &[&balloon_out[KEY32_LEN..], &encoded_params],
			},
		);
		drop(balloon_key);
		drop(balloon_out);

		let mut combined = Key32::zeroed();
		for ((dst, a), b) in combined
			.as_mut_bytes()
			.iter_mut()
			.zip(branch_a.expose_secret().iter())
			.zip(branch_b.expose_secret().iter())
		{
			*dst = *a ^ *b;
		}
		Ok(combined)
	}
}

/// A parameter, resource-policy, or derivation failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
	/// The parameter encoding, version, or algorithm costs are invalid.
	InvalidParameters,
	/// At least one cost exceeds the caller's resource budget.
	ResourceLimitExceeded,
	/// The password length exceeds the caller's limit or the algorithms' bound.
	PasswordTooLong,
	/// The Argon2id branch rejected an input or could not complete.
	Argon2id(argon2id::Error),
	/// The Balloon(SHA3-512) branch rejected an input or could not complete.
	Balloon(balloon_sha3_512::Error),
}
impl std::fmt::Display for Error {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::InvalidParameters => f.write_str("invalid password-derivation parameters"),
			Self::ResourceLimitExceeded => {
				f.write_str("password-derivation resource limit exceeded")
			}
			Self::PasswordTooLong => f.write_str("password length limit exceeded"),
			Self::Argon2id(error) => error.fmt(f),
			Self::Balloon(error) => error.fmt(f),
		}
	}
}
impl std::error::Error for Error {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Argon2id(error) => Some(error),
			Self::Balloon(error) => Some(error),
			_ => None,
		}
	}
}
