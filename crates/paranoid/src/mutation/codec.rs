//! Authorize against authenticated server identities. Token ciphertext is
//! randomized. The validated fields, never the ciphertext, identify the work.
use super::*;
use primitives_rs::bytes::encode_length_prefixed;
use primitives_rs::crypto::encryption::{
	DecryptInput, EncryptInput, decrypt, encrypt, envelope_len_for_plaintext_len,
};
use primitives_rs::crypto::keysets::Keyset;
use primitives_rs::crypto::mac::TAG_LEN;
use primitives_rs::encoding::binary_to_text::{ByteEncoding, DecodeOptions};
use primitives_rs::random::secure_bytes::generate_random_byte_array;
use primitives_rs::secret_bytes::SecretBytes;
use std::str::FromStr;

const TOKEN_BYTES: usize =
	TAG_LEN + envelope_len_for_plaintext_len(size_of::<i64>() + size_of::<u32>()).unwrap();

/// An opaque account-bound window, reusable for distinct actions. Send only
/// with private uncached data. Possession alone grants no authority.
#[derive(Clone)]
pub struct SubmissionWindow(String);
impl SubmissionWindow {
	/// Pass this opaque text unchanged to [`MutationId::from_parts`] with
	/// the action key selected by the caller.
	pub fn as_str(&self) -> &str {
		&self.0
	}
	/// Prepare a new intent. Save the returned ID before dispatch, and never
	/// prepare another ID to retry the same operation.
	pub fn prepare(&self) -> Result<MutationId, ParanoidError> {
		let nonce =
			generate_random_byte_array::<{ c::MUTATION_NONCE_BYTES }>().map_err(|error| {
				ParanoidError::internal_with_source("could not generate mutation nonce", error)
			})?;
		let token = decode_field(self.as_str(), TOKEN_BYTES)?;
		Ok(MutationId::from_decoded(self.as_str(), token, nonce))
	}
}

/// A prepared ID. Parsing validates only the format. The handle checks the
/// token against its installation, operation and caller on every use.
/// Two differently encrypted tokens can identify the same window. Only
/// the handle can establish action identity after authenticating the token.
#[derive(Clone)]
pub struct MutationId {
	text: String,
	token: Vec<u8>,
	nonce: [u8; c::MUTATION_NONCE_BYTES],
}
impl MutationId {
	/// Maximum length of a caller-supplied action key in bytes.
	pub const MAX_ACTION_KEY_BYTES: usize = 256;

	/// Reconstruct a caller-prepared action. The caller chooses a fresh,
	/// random key of 1 to [`Self::MAX_ACTION_KEY_BYTES`] bytes and preserves it
	/// together with the opaque window from [`SubmissionWindow::as_str`].
	/// For text keys, use the exact original UTF-8 bytes. No normalization
	/// or truncation is applied.
	///
	/// Use the same pair for execution, retries, lookup and closure. Changing
	/// the key or moving it to a new window can execute a second action.
	/// This checks the format. The operation authenticates the window and
	/// checks the caller's current authorization on every use.
	pub fn from_parts(window: &str, action_key: &[u8]) -> Result<Self, ParanoidError> {
		if !(1..=Self::MAX_ACTION_KEY_BYTES).contains(&action_key.len()) {
			return Err(ParanoidError::invalid_input(
				"action_key",
				"expected a mutation action key of 1 to 256 bytes",
			));
		}
		let token = decode_field(window, TOKEN_BYTES)?;
		let nonce = blake3::derive_key(c::MUTATION_ACTION_KEY_PURPOSE, action_key);
		Ok(Self::from_decoded(window, token, nonce))
	}

	fn from_decoded(window: &str, token: Vec<u8>, nonce: [u8; c::MUTATION_NONCE_BYTES]) -> Self {
		let text = format!(
			"{window}{}{}",
			c::MUTATION_ID_SEPARATOR,
			ByteEncoding::HexLower.encode(&nonce)
		);
		Self { text, token, nonce }
	}

	/// The complete opaque ID for storage and transport only. Recover it with
	/// `text.parse::<MutationId>()`, including for a server-prepared action.
	pub fn as_str(&self) -> &str {
		&self.text
	}
}
fn invalid_token() -> ParanoidError {
	ParanoidError::invalid_input("mutation_id", "invalid mutation ID or caller binding")
}
fn decode_field(value: &str, bytes: usize) -> Result<Vec<u8>, ParanoidError> {
	if value.len() != 2 * bytes {
		return Err(invalid_token());
	}
	ByteEncoding::HexLower
		.decode(
			value,
			DecodeOptions {
				max_decoded_size: bytes,
			},
		)
		.map_err(|_| invalid_token())
}
impl FromStr for MutationId {
	type Err = ParanoidError;
	fn from_str(text: &str) -> Result<Self, Self::Err> {
		if text.len() != 2 * (TOKEN_BYTES + c::MUTATION_NONCE_BYTES) + 1 {
			return Err(invalid_token());
		}
		let (window, nonce) = text
			.split_once(c::MUTATION_ID_SEPARATOR)
			.ok_or_else(invalid_token)?;
		Ok(Self {
			text: text.to_owned(),
			token: decode_field(window, TOKEN_BYTES)?,
			nonce: decode_field(nonce, c::MUTATION_NONCE_BYTES)?
				.try_into()
				.map_err(|_| invalid_token())?,
		})
	}
}

pub(super) struct Protection {
	pub tag: Vec<u8>,
	token: Keyset,
	data: Keyset,
}
pub(super) fn protections(keys: Vec<ScopedKey>) -> Result<Vec<Protection>, ParanoidError> {
	keys.into_iter()
		.map(|ScopedKey { tag, root }| {
			let key_error = |error| {
				ParanoidError::internal_with_source("mutation key derivation failed", error)
			};
			Ok(Protection {
				tag,
				token: root
					.derive_child_keyset(c::MUTATION_TOKEN_PURPOSE)
					.map_err(key_error)?,
				data: root
					.derive_child_keyset(c::MUTATION_PAYLOAD_PURPOSE)
					.map_err(key_error)?,
			})
		})
		.collect()
}

pub(super) struct Identity {
	pub window: i64,
	pub behavior: BehaviorVersion,
	pub key: Vec<u8>,
}
impl Identity {
	pub fn signal_key(&self) -> RecordKey {
		let bytes = encode_length_prefixed([self.window.to_be_bytes().as_slice(), &self.key]);
		RecordKey::new(blake3::derive_key(c::MUTATION_ID_PURPOSE, &bytes).to_vec())
	}
}
impl<M: MutationPolicy, C, Role> Registered<M, C, Role> {
	pub(super) fn protection(&self, tag: &[u8]) -> Result<&Protection, ParanoidError> {
		self.keys.iter().find(|key| key.tag == tag).ok_or_else(|| {
			ParanoidError::unsupported_version("a retained mutation key is unavailable")
		})
	}
	pub(super) fn scope(&self, caller: &M::Caller) -> Result<Vec<u8>, ParanoidError> {
		let scope = self.policy.caller_scope(caller);
		if !(1..=256).contains(&scope.as_bytes().len()) {
			return Err(ParanoidError::invalid_input(
				"caller_scope",
				"expected a mutation caller scope of 1 to 256 bytes",
			));
		}
		Ok(encode_length_prefixed([
			self.ctx.installation_id.as_bytes().as_slice(),
			self.kind.as_bytes(),
			scope.as_bytes(),
		]))
	}
	pub(super) fn issue(
		&self,
		scope: &[u8],
		active: &MutationContract,
		window: i64,
	) -> Result<SubmissionWindow, ParanoidError> {
		let key = self.protection(&active.writer_key.tag)?;
		let mut token = key.tag.clone();
		token.extend(encrypt(
			&key.token,
			EncryptInput {
				plaintext: &[
					window.to_be_bytes().as_slice(),
					&active.behavior.to_be_bytes(),
				]
				.concat(),
				associated_data: scope,
			},
		)?);
		Ok(SubmissionWindow(ByteEncoding::HexLower.encode(&token)))
	}
	pub(super) fn validate(
		&self,
		caller: &M::Caller,
		id: &MutationId,
	) -> Result<Identity, ParanoidError> {
		let scope = self.scope(caller)?;
		let (tag, envelope) = id.token.split_at(TAG_LEN);
		let key = self.protection(tag).map_err(|_| invalid_token())?;
		let secret = decrypt(
			&key.token,
			DecryptInput {
				envelope,
				associated_data: &scope,
			},
		)
		.map_err(|_| invalid_token())?;
		let (window, behavior) = secret
			.expose_secret()
			.split_at_checked(8)
			.ok_or_else(invalid_token)?;
		let window = i64::from_be_bytes(window.try_into().map_err(|_| invalid_token())?);
		let behavior = behavior_version(i64::from(u32::from_be_bytes(
			behavior.try_into().map_err(|_| invalid_token())?,
		)))?;
		let key = encode_length_prefixed([scope.as_slice(), id.nonce.as_slice()]);
		Ok(Identity {
			window,
			behavior,
			key,
		})
	}
}

#[derive(Clone, Copy)]
pub(super) struct Binding<'a> {
	pub id: &'a Identity,
	pub decision: i16,
	pub role: &'static [u8],
}
impl Binding<'_> {
	fn associated_data(&self, schema: &str, version: i32) -> Vec<u8> {
		encode_length_prefixed([
			self.id.key.as_slice(),
			&self.id.window.to_be_bytes(),
			&self.id.behavior.0.get().to_be_bytes(),
			&self.decision.to_be_bytes(),
			self.role,
			schema.as_bytes(),
			&version.to_be_bytes(),
		])
	}
}

// Command validation precedes the application callback. Its authenticated
// binding includes the decision, which becomes available only afterwards.
pub(super) struct EncodedPayload<'a> {
	schema: &'a str,
	version: i32,
	plaintext: SecretBytes,
}

impl<'a> EncodedPayload<'a> {
	pub(super) fn encode<T: PartialEq, C: Error + Send + Sync + 'static>(
		codec: &'a StateCodec<T, C>,
		version: i32,
		value: &T,
		limit: u32,
	) -> Result<Self, ParanoidError> {
		codec.require_writer(version)?;
		let (bytes, _) = codec
			.schema
			.encode_lossless(version.unsigned_abs(), value)
			.map_err(|error| ParanoidError::codec(error, None, None, None))?;
		let plaintext = SecretBytes::from_vec(bytes);
		if plaintext.len() > limit as usize {
			return Err(ParanoidError::invalid_input(
				"payload",
				"mutation payload exceeds its configured byte limit",
			));
		}
		Ok(Self {
			schema: codec.schema.identifier(),
			version,
			plaintext,
		})
	}

	pub(super) fn seal(
		self,
		key: &Protection,
		binding: Binding<'_>,
	) -> Result<Vec<u8>, ParanoidError> {
		let associated_data = binding.associated_data(self.schema, self.version);
		Ok(encrypt(
			&key.data,
			EncryptInput {
				plaintext: self.plaintext.expose_secret(),
				associated_data: &associated_data,
			},
		)?)
	}
}

impl Protection {
	// Re-encoding the same version could exceed a previously issued
	// window's byte budget even for a lossless encoder. Only a representation
	// change needs a codec. Authenticate the original context in either case.
	pub(super) fn refresh<T: PartialEq, C: Error + Send + Sync + 'static>(
		&self,
		writer: &Protection,
		codec: &StateCodec<T, C>,
		binding: Binding<'_>,
		(stored, envelope): (i32, Vec<u8>),
		(current, limit): (i32, u32),
	) -> Result<Vec<u8>, ParanoidError> {
		if stored != current {
			let value = self.decode(&codec.schema, binding, stored, &envelope)?;
			return EncodedPayload::encode(codec, current, &value, limit)?.seal(writer, binding);
		}
		let associated_data = binding.associated_data(codec.schema.identifier(), stored);
		let plaintext = decrypt(
			&self.data,
			DecryptInput {
				envelope: &envelope,
				associated_data: &associated_data,
			},
		)?;
		if self.tag == writer.tag {
			return Ok(envelope);
		}
		Ok(encrypt(
			&writer.data,
			EncryptInput {
				plaintext: plaintext.expose_secret(),
				associated_data: &associated_data,
			},
		)?)
	}
	pub(super) fn decode<T, C: Error + Send + Sync + 'static>(
		&self,
		schema: &StateSchema<T, C>,
		binding: Binding<'_>,
		version: i32,
		envelope: &[u8],
	) -> Result<T, ParanoidError> {
		crate::installation::codec::require_reader(schema, version)?;
		let associated_data = binding.associated_data(schema.identifier(), version);
		let plaintext = decrypt(
			&self.data,
			DecryptInput {
				envelope,
				associated_data: &associated_data,
			},
		)?;
		schema
			.decode(version.unsigned_abs(), plaintext.expose_secret())
			.map_err(|error| ParanoidError::codec(error, None, None, None))
	}
}
