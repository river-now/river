//! Stored representation numbers also bind the wire format. Positive
//! numbers denote JSON, negative numbers denote bytes.
use super::*;
use primitives_rs::crypto::encryption::{DecryptInput, EncryptInput, decrypt, encrypt};
use primitives_rs::crypto::mac::TAG_LEN;
use primitives_rs::secret_bytes::SecretBytes;

// Both kind and signal key participate in one PostgreSQL btree key.
pub(super) const MAX_IDENTIFIER_BYTES: usize = 1024;

struct AssociatedData(Vec<u8>);

#[derive(Clone, Copy)]
pub(super) struct Binding<'a> {
	pub id: SortableId,
	pub behavior: BehaviorVersion,
	pub payload: Payload<'a>,
}

#[derive(Clone, Copy)]
pub(super) enum Payload<'a> {
	Checkpoint(MachineRevision),
	Signal {
		generation: SortableId,
		key: &'a [u8],
		expected: Option<MachineRevision>,
	},
	Request(primitives_rs::state_machine::OperationId),
}

impl Binding<'_> {
	fn version(self, active: &MachineContract) -> Result<i32, ParanoidError> {
		match self.payload {
			Payload::Checkpoint(_) => Ok(active.state),
			Payload::Signal { .. } => active
				.signal
				.as_ref()
				.map(|slot| slot.version)
				.ok_or_else(invalid_row),
			Payload::Request(_) => active
				.effect
				.as_ref()
				.map(|slot| slot.version)
				.ok_or_else(invalid_row),
		}
	}

	fn associated_data(
		self,
		installation: SortableId,
		kind: &RecordNamespace,
		schema: &str,
		version: i32,
	) -> AssociatedData {
		fn field(bytes: &mut Vec<u8>, field: &[u8]) {
			bytes.extend_from_slice(&(field.len() as u64).to_be_bytes());
			bytes.extend_from_slice(field);
		}
		let mut bytes = c::MACHINE_AAD.to_vec();
		bytes.extend_from_slice(installation.as_bytes());
		field(&mut bytes, kind.as_bytes());
		bytes.extend_from_slice(self.id.as_bytes());
		bytes.extend_from_slice(&self.behavior.0.get().to_be_bytes());
		field(&mut bytes, schema.as_bytes());
		bytes.extend_from_slice(&version.to_be_bytes());
		match self.payload {
			Payload::Checkpoint(revision) => {
				bytes.push(c::MACHINE_STATE);
				bytes.extend_from_slice(revision.0.as_bytes());
			}
			Payload::Signal {
				generation,
				key,
				expected,
			} => {
				bytes.push(c::MACHINE_SIGNAL);
				bytes.extend_from_slice(generation.as_bytes());
				field(&mut bytes, key);
				if let Some(expected) = expected {
					bytes.extend_from_slice(expected.0.as_bytes());
				}
			}
			Payload::Request(operation) => {
				bytes.push(c::MACHINE_REQUEST);
				bytes.extend_from_slice(&operation.0);
			}
		}
		AssociatedData(bytes)
	}
}

impl Protection {
	fn seal(
		&self,
		plaintext: &SecretBytes,
		associated_data: &AssociatedData,
	) -> Result<Vec<u8>, ParanoidError> {
		let envelope = encrypt(
			&self.data,
			EncryptInput {
				plaintext: plaintext.expose_secret(),
				associated_data: &associated_data.0,
			},
		)?;
		let mut bytes = Vec::with_capacity(1 + TAG_LEN + envelope.len());
		bytes.push(c::MACHINE_ENCRYPTED);
		bytes.extend_from_slice(&self.tag);
		bytes.extend_from_slice(&envelope);
		Ok(bytes)
	}
}

impl<M: Machine, C> PgMachine<M, C> {
	pub(super) fn protection(&self, tag: &[u8]) -> Result<&Protection, ParanoidError> {
		self.keys.iter().find(|key| key.tag == tag).ok_or_else(|| {
			ParanoidError::unsupported_version("a required machine key is unavailable")
		})
	}

	// The header is indexed for registration. It only selects a key.
	// Authenticate the full envelope and its binding before using any data.
	fn open_payload<'a>(
		&self,
		bytes: &'a [u8],
		associated_data: &AssociatedData,
	) -> Result<(&'a [u8], SecretBytes), ParanoidError> {
		let (tag, envelope) = bytes
			.strip_prefix(&[c::MACHINE_ENCRYPTED])
			.and_then(|payload| payload.split_at_checked(TAG_LEN))
			.ok_or_else(invalid_row)?;
		let plaintext = decrypt(
			&self.protection(tag)?.data,
			DecryptInput {
				envelope,
				associated_data: &associated_data.0,
			},
		)?;
		Ok((tag, plaintext))
	}
}

impl<M: Machine, C: Error + Send + Sync + 'static> PgMachine<M, C> {
	// Keep a current representation byte-for-byte intact across key rotation.
	// When migrating a codec, start from the retained value, including for
	// external requests. A new decision might request a different effect.
	pub(super) fn refresh_payload<T: PartialEq>(
		&self,
		codec: &StateCodec<T, C>,
		binding: Binding<'_>,
		stored: i32,
		bytes: &[u8],
		max_checkpoint_bytes: Option<NonZeroU32>,
	) -> Result<Option<(i32, Vec<u8>)>, ParanoidError> {
		// Maintenance admission already checked the target writer key and
		// codecs against the active contract in this transaction.
		let current = binding.version(&self.target)?;
		if stored != current {
			let value = self.decode(codec, binding, stored, bytes)?;
			let (payload, _) =
				self.encode(codec, binding, &self.target, &value, max_checkpoint_bytes)?;
			return Ok(Some((current, payload)));
		}
		let Some(key) = &self.target.writer_key else {
			return Ok(None);
		};
		let associated_data = binding.associated_data(
			self.ctx.installation_id,
			&self.kind,
			codec.schema.identifier(),
			current,
		);
		let (tag, plaintext) = self.open_payload(bytes, &associated_data)?;
		if tag == key.tag {
			return Ok(None);
		}
		let payload = self
			.protection(&key.tag)?
			.seal(&plaintext, &associated_data)?;
		Ok(Some((current, payload)))
	}

	pub(super) fn encode<T: PartialEq>(
		&self,
		codec: &StateCodec<T, C>,
		binding: Binding<'_>,
		active: &MachineContract,
		value: &T,
		max_checkpoint_bytes: Option<NonZeroU32>,
	) -> Result<(Vec<u8>, T), ParanoidError> {
		let version = binding.version(active)?;
		codec.require_writer(version)?;
		let (bytes, decoded) = codec
			.schema
			.encode_lossless(version.unsigned_abs(), value)
			.map_err(|error| ParanoidError::codec(error, None, None, None))?;
		let plaintext = SecretBytes::from_vec(bytes);
		if active.operation().is_some() != max_checkpoint_bytes.is_some() {
			return Err(invalid_row());
		}
		if let Some(limit) = max_checkpoint_bytes
			&& plaintext.len() > limit.get() as usize
		{
			return Err(ParanoidError::invalid_input(
				"checkpoint",
				"operation checkpoint exceeds its encoded byte limit",
			));
		}
		let payload = match &active.writer_key {
			None => {
				let mut payload = Vec::with_capacity(1 + plaintext.len());
				payload.push(c::MACHINE_PLAIN);
				payload.extend_from_slice(plaintext.expose_secret());
				payload
			}
			Some(key) => {
				let associated_data = binding.associated_data(
					self.ctx.installation_id,
					&self.kind,
					codec.schema.identifier(),
					version,
				);
				self.protection(&key.tag)?
					.seal(&plaintext, &associated_data)?
			}
		};
		Ok((payload, decoded))
	}

	pub(super) fn decode<T>(
		&self,
		codec: &StateCodec<T, C>,
		binding: Binding<'_>,
		version: i32,
		bytes: &[u8],
	) -> Result<T, ParanoidError> {
		codec.require_reader(version)?;
		let secret;
		let payload = match &self.target.writer_key {
			None => bytes
				.strip_prefix(&[c::MACHINE_PLAIN])
				.ok_or_else(invalid_row)?,
			Some(_) => {
				let associated_data = binding.associated_data(
					self.ctx.installation_id,
					&self.kind,
					codec.schema.identifier(),
					version,
				);
				secret = self.open_payload(bytes, &associated_data)?.1;
				secret.expose_secret()
			}
		};
		codec
			.schema
			.decode(version.unsigned_abs(), payload)
			.map_err(|error| ParanoidError::codec(error, None, None, None))
	}

	pub(super) fn decode_snapshot(
		&self,
		id: SortableId,
		revision: MachineRevision,
		behavior: i64,
		representation: i32,
		checkpoint: &[u8],
	) -> Result<MachineSnapshot<M::State>, ParanoidError> {
		let behavior_version = behavior_version(behavior)?;
		self.behavior(behavior_version)?;
		let binding = Binding {
			id,
			behavior: behavior_version,
			payload: Payload::Checkpoint(revision),
		};
		let state = self.decode(&self.config.state, binding, representation, checkpoint)?;
		Ok(MachineSnapshot {
			state,
			revision,
			behavior_version,
		})
	}
}
