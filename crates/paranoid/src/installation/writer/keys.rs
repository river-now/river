//! Shared key selection for encrypted state and receipt writers.
use crate::ParanoidError;
use crate::contract::WriterKeyContract;
use crate::db::bytea::Bytea;
use crate::installation::context::RuntimeContext;
use primitives_rs::crypto::Key32;
use primitives_rs::crypto::keysets::{
	Keyset, MAX_KEYSET_KEYS, derive_keyset_from_latest_first_keys,
};
use primitives_rs::crypto::mac::{TAG_LEN, authenticate_fields};
use std::num::NonZeroU64;

/// Application-authorized writer key for one kind. Registration remembers the
/// highest generation even when its proposer stops before activation. A writer
/// can rejoin with the exact active generation and key while a newer proposal
/// is pending. Rejoining preserves the newer proposal. To change
/// keys, including a deliberate rollback, choose a higher generation. Reuse the
/// same generation and key when changing behavior or representations alone.
///
/// While live writers disagree they continue writing the active key. Every
/// deployment must read it. Independent recovery servers must also read proposed
/// keys before a rotation can register. Maintenance never activates a proposal.
///
/// Activation can overlap transactions already admitted under the old writer.
/// After rewriting retained data and waiting for all old token windows to close
/// and expire, register without the old key. This waits for those transactions
/// and rechecks the database. A version report or maintenance pass alone cannot
/// establish retirement. Account separately for old read snapshots, backups,
/// other kinds and other installations before destroying any key material.
pub struct WriterKeys {
	/// Positive, monotonically increasing revision of this kind's key choice.
	pub generation: NonZeroU64,
	/// Key requested for writes after promotion.
	pub target: Key32,
	/// Other required read keys in any order. Include all retained payload and
	/// unexpired token keys. Supply at most 16 distinct keys including the target.
	pub additional_readers: Vec<Key32>,
}

impl WriterKeys {
	pub(crate) fn derive(
		self,
		ctx: &RuntimeContext,
		kind: &[u8],
		purpose: &'static str,
	) -> Result<(WriterKeyContract, Vec<ScopedKey>), ParanoidError> {
		let generation = self.generation;
		// The target is named explicitly. Never take the application’s
		// additional readers or a recovery registration as a writer choice.
		let keys = ScopedKey::derive(ctx, kind, self.into_keys(), purpose)?;
		let target = WriterKeyContract {
			generation,
			tag: keys[0].tag.clone(),
		};
		Ok((target, keys))
	}

	/// Use all supplied keys for recovery without proposing any writer.
	pub fn into_keys(self) -> Vec<Key32> {
		std::iter::once(self.target)
			.chain(self.additional_readers)
			.collect()
	}
}

/// Scoped diagnostic identity. Neither field authorizes an operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WriterKeyVersion {
	/// Application's revision of the key choice.
	pub generation: NonZeroU64,
	/// Key identity local to the installation, kind and storage family.
	pub key_id: [u8; 32],
}

impl WriterKeyContract {
	pub(crate) fn version(&self) -> WriterKeyVersion {
		WriterKeyVersion {
			generation: self.generation,
			key_id: key_id(&self.tag),
		}
	}
	pub(super) fn encode_target(key: Option<&Self>) -> Vec<u8> {
		serde_json::to_vec(&key).expect("writer key metadata contains only scalar data")
	}
	pub(crate) fn decode_target(bytes: &[u8]) -> Result<Option<Self>, ParanoidError> {
		serde_json::from_slice::<Option<Self>>(bytes)
			.ok()
			.filter(|key| key.as_ref().is_none_or(|key| key.tag.len() == TAG_LEN))
			.ok_or_else(|| ParanoidError::unsupported_version("unknown writer key target"))
	}
}

fn key_id(tag: &[u8]) -> [u8; 32] {
	*blake3::hash(tag).as_bytes()
}

pub(crate) fn key_ids(tags: Vec<Bytea>) -> Vec<[u8; 32]> {
	tags.into_iter().map(|Bytea(tag)| key_id(&tag)).collect()
}

pub(crate) struct ScopedKey {
	pub tag: Vec<u8>,
	pub root: Keyset,
}

impl ScopedKey {
	pub fn derive(
		ctx: &RuntimeContext,
		kind: &[u8],
		keys: Vec<Key32>,
		purpose: &'static str,
	) -> Result<Vec<Self>, ParanoidError> {
		if !(1..=MAX_KEYSET_KEYS).contains(&keys.len()) {
			return Err(ParanoidError::invalid_input(
				"keys",
				"expected a nonempty bounded key ring",
			));
		}
		let mut result = Vec::<Self>::with_capacity(keys.len());
		for key in keys {
			let root = derive_keyset_from_latest_first_keys([key], purpose).map_err(|error| {
				ParanoidError::internal_with_source("key derivation failed", error)
			})?;
			let tag = authenticate_fields(&root, &[ctx.installation_id.as_bytes(), kind])
				.as_bytes()
				.to_vec();
			if result.iter().any(|older| older.tag == tag) {
				return Err(ParanoidError::invalid_input(
					"keys",
					"duplicate encryption key",
				));
			}
			result.push(Self { tag, root });
		}
		Ok(result)
	}
}
