//! Versioned writers shared by machines and mutation receipts.
use crate::ParanoidError;
use crate::records::state_schema::{StateRepresentationFormat, StateSchema, WriterVersion};
/// A type's versioned readers and preferred writer. The runtime checks
/// the decoded value for equality before every write. Equality must
/// distinguish all meaningful differences, including in external requests.
pub struct StateCodec<T, C> {
	/// Keep its identifier stable across compatible changes.
	pub schema: std::sync::Arc<StateSchema<T, C>>,
	/// Desired version after any older writers drain.
	pub writer_version: u32,
}
impl<T, C> StateCodec<T, C> {
	pub(crate) fn writer(&self) -> Result<i32, ParanoidError> {
		let version = WriterVersion::new(&self.schema, self.writer_version)?;
		self.stored_version(version.stored())
	}
	pub(crate) fn stored_version(&self, version: i32) -> Result<i32, ParanoidError> {
		stored_version(&self.schema, version)
	}
	pub(crate) fn require_reader(&self, stored: i32) -> Result<(), ParanoidError> {
		require_reader(&self.schema, stored)
	}

	pub(crate) fn require_writer(&self, stored: i32) -> Result<(), ParanoidError> {
		if stored.unsigned_abs() > self.writer_version
			|| !self
				.schema
				.capabilities()
				.representation(stored.unsigned_abs())
				.is_some_and(|entry| entry.writable)
		{
			return Err(unsupported());
		}
		self.require_reader(stored)
	}
}

fn stored_version<T, C>(schema: &StateSchema<T, C>, version: i32) -> Result<i32, ParanoidError> {
	let representation = schema
		.capabilities()
		.representation(version.unsigned_abs())
		.ok_or_else(unsupported)?;
	Ok(match representation.format {
		StateRepresentationFormat::Json => version,
		StateRepresentationFormat::Bytes => -version,
	})
}

pub(crate) fn require_reader<T, C>(
	schema: &StateSchema<T, C>,
	stored: i32,
) -> Result<(), ParanoidError> {
	if stored_version(schema, stored.checked_abs().ok_or_else(unsupported)?)? != stored {
		return Err(unsupported());
	}
	Ok(())
}

pub(crate) fn reader_versions<T, C>(schema: &StateSchema<T, C>) -> Result<Vec<i32>, ParanoidError> {
	crate::records::state_schema::validate_schema(schema)?;
	let mut versions = Vec::new();
	schema
		.capabilities()
		.for_each_representation(|version, capability| {
			let version = i32::try_from(version).expect("validated schema version");
			versions.push(match capability.format {
				StateRepresentationFormat::Json => version,
				StateRepresentationFormat::Bytes => -version,
			});
		});
	versions.sort_unstable();
	Ok(versions)
}

fn unsupported() -> ParanoidError {
	ParanoidError::unsupported_version("incompatible representation or writer version")
}

/// A version and its on-disk encoding in a state schema.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StateCodecVersion {
	/// Positive version number in this schema.
	pub version: u32,
	/// The wire format is part of the representation's identity.
	pub format: StateRepresentationFormat,
}
impl StateCodecVersion {
	pub(crate) fn from_stored(stored: i32) -> Result<Self, ParanoidError> {
		let version = stored
			.checked_abs()
			.filter(|v| *v != 0)
			.ok_or_else(unsupported)?;
		Ok(Self {
			version: version.cast_unsigned(),
			format: if stored > 0 {
				StateRepresentationFormat::Json
			} else {
				StateRepresentationFormat::Bytes
			},
		})
	}

	pub(crate) fn retained(versions: Vec<i32>) -> Result<Vec<Self>, ParanoidError> {
		let mut versions = versions
			.into_iter()
			.map(Self::from_stored)
			.collect::<Result<Vec<_>, _>>()?;
		versions.sort_by_key(|representation| representation.version);
		Ok(versions)
	}
}
