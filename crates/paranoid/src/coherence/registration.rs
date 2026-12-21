//! Durable scheduling metadata. Only the worker can create or advance a
//! registration. A checkpoint never proves that provisional data committed.

use super::snapshot::ChangeStatus;
use super::{Checkpoint, PgCoherence, Provider};
use crate::contract::constants as c;
use crate::db::{Tx, Write};
use crate::{ParanoidError, WakeHints};
use primitives_rs::coherence::{
	DependencyKey, MAX_DEPENDENCIES, MAX_EVIDENCE_BYTES, RefreshCoherence,
};
use std::sync::Arc;

pub(crate) struct Registration {
	keys: Vec<DependencyKey>,
	checkpoint: Option<Vec<u8>>,
	expires_at_micros: Option<i64>,
}

pub(crate) enum RegistrationCheck {
	Unchanged(Registration),
	Changed(RetryBoundary),
	Unavailable,
}

/// Visibility observed by the fresh validation that triggered the retry.
pub(crate) struct RetryBoundary(Checkpoint);

impl Registration {
	pub(crate) fn from_hints(hints: &WakeHints) -> Option<Self> {
		if hints.keys().is_empty() {
			// The owner caps the timed recheck by any source deadline.
			return None;
		}
		Some(Self {
			keys: hints.keys().to_vec(),
			checkpoint: hints.checkpoint().map(<[u8]>::to_vec),
			expires_at_micros: hints.expires_at_source_micros(),
		})
	}

	pub(crate) fn keys(&self) -> &[DependencyKey] {
		&self.keys
	}

	pub(crate) fn is_portable(&self) -> bool {
		self.checkpoint.is_some()
	}

	pub(crate) fn expires_at_micros(&self) -> Option<i64> {
		self.expires_at_micros
	}

	/// A local poller can still be behind the snapshot that prompted this
	/// retry. Reusing such a checkpoint would repeatedly rediscover the same
	/// change. Keep the keys for early wakeups but require a timed attempt.
	pub(crate) fn discard_stale_checkpoint(&mut self, boundary: &RetryBoundary) {
		if self
			.checkpoint
			.as_deref()
			.is_some_and(|bytes| !boundary.0.covered_by(bytes))
		{
			self.checkpoint = None;
		}
	}

	pub(crate) fn encode(&self) -> Vec<u8> {
		let mut bytes = vec![
			c::MACHINE_REGISTRATION_VERSION,
			u8::from(self.expires_at_micros.is_some()),
		];
		if let Some(expires_at_micros) = self.expires_at_micros {
			bytes.extend_from_slice(&expires_at_micros.to_be_bytes());
		}
		let count = u16::try_from(self.keys.len()).expect("bounded dependency count");
		bytes.extend_from_slice(&count.to_be_bytes());
		for key in &self.keys {
			let length = u16::try_from(key.as_bytes().len()).expect("bounded dependency size");
			bytes.extend_from_slice(&length.to_be_bytes());
			bytes.extend_from_slice(key.as_bytes());
		}
		if let Some(checkpoint) = &self.checkpoint {
			bytes.extend_from_slice(checkpoint);
		}
		bytes
	}

	pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
		if bytes.len() > c::MACHINE_REGISTRATION_MAX_BYTES {
			return None;
		}
		let [c::MACHINE_REGISTRATION_VERSION, has_expiry, rest @ ..] = bytes else {
			return None;
		};
		let (expires_at_micros, rest) = match has_expiry {
			0 => (None, rest),
			1 => {
				let (expiry_bytes, rest) = rest.split_first_chunk()?;
				(Some(i64::from_be_bytes(*expiry_bytes)), rest)
			}
			_ => return None,
		};
		let (count, mut rest) = rest.split_first_chunk()?;
		let count = usize::from(u16::from_be_bytes(*count));
		if !(1..=MAX_DEPENDENCIES).contains(&count) {
			return None;
		}
		let mut keys = Vec::with_capacity(count);
		let mut key_bytes = 0;
		for _ in 0..count {
			let (length, body) = rest.split_first_chunk()?;
			let (key, tail) = body.split_at_checked(usize::from(u16::from_be_bytes(*length)))?;
			key_bytes += key.len();
			let key = DependencyKey::from_bytes(key).ok()?;
			if key_bytes > MAX_EVIDENCE_BYTES || keys.last().is_some_and(|last| last >= &key) {
				return None;
			}
			keys.push(key);
			rest = tail;
		}
		(rest.len() <= MAX_EVIDENCE_BYTES).then(|| Self {
			keys,
			checkpoint: (!rest.is_empty()).then(|| rest.to_vec()),
			expires_at_micros,
		})
	}

	/// A missing proof, changed key, lost history, unsupported definition,
	/// expiry or oversized checkpoint requires a real attempt. Only advance
	/// through the exact snapshot checked, never to a newer local boundary.
	pub(crate) async fn validate(
		mut self,
		source: &PgCoherence,
		tx: &mut Tx<'_, Write>,
	) -> Result<RegistrationCheck, ParanoidError> {
		let Some(checkpoint) = self
			.checkpoint
			.as_deref()
			.and_then(|bytes| Checkpoint::decode(bytes, source.ctx.installation_id))
		else {
			return Ok(RegistrationCheck::Unavailable);
		};
		let provider = Provider(Arc::downgrade(&source.ctx));
		if !self.keys.iter().all(|key| provider.supports(key)) {
			return Ok(RegistrationCheck::Unavailable);
		}
		let observation = source
			.driver()
			.storage
			.observe(&source.ctx, tx, &[&checkpoint.snapshot])
			.await?;
		match observation.status(0, &checkpoint, &self.keys, self.expires_at_micros) {
			ChangeStatus::Changed => {
				return Ok(RegistrationCheck::Changed(RetryBoundary(
					observation.checkpoint,
				)));
			}
			ChangeStatus::Unavailable => return Ok(RegistrationCheck::Unavailable),
			ChangeStatus::Unchanged => {}
		}
		let checkpoint = observation.checkpoint.encode();
		if checkpoint.len() > MAX_EVIDENCE_BYTES {
			return Ok(RegistrationCheck::Unavailable);
		}
		self.checkpoint = Some(checkpoint);
		Ok(RegistrationCheck::Unchanged(self))
	}
}
