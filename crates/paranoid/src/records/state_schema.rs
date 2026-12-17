//! Paranoid's bindings to shared versioned serialization.

pub use primitives_rs::serialization::versioned_state::{
	StateDecoder, StateEncoder, StateRepresentationFormat, StateSchema, StateSchemaError,
	StateStep, StateVersion, StateWriteError,
};

use crate::InvalidInputError;

pub(crate) fn validate_schema<T, C>(schema: &StateSchema<T, C>) -> Result<(), InvalidInputError> {
	let mut overflow = None;
	schema.capabilities().for_each_representation(|version, _| {
		if i32::try_from(version).is_err() {
			overflow.get_or_insert(version);
		}
	});
	if let Some(version) = overflow {
		return Err(InvalidInputError::new(
			"schema",
			format!("representation version {version} exceeds PostgreSQL int4 range"),
		));
	}
	Ok(())
}

/// This version fits in a PostgreSQL integer and has a complete encoding path.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WriterVersion(i32);

impl WriterVersion {
	pub(crate) fn new<T, C>(
		schema: &StateSchema<T, C>,
		version: u32,
	) -> Result<Self, InvalidInputError> {
		validate_schema(schema)?;
		if !schema
			.capabilities()
			.representation(version)
			.is_some_and(|cap| cap.writable)
		{
			return Err(InvalidInputError::new(
				"writer_version",
				format!(
					"version {version} has no complete path from the current value to a registered encoder"
				),
			));
		}
		Ok(Self(i32::try_from(version).expect("validated schema")))
	}

	pub(crate) fn version(self) -> u32 {
		self.0.cast_unsigned()
	}
	pub(crate) fn stored(self) -> i32 {
		self.0
	}
}

pub(crate) fn format_code(format: StateRepresentationFormat) -> i16 {
	match format {
		StateRepresentationFormat::Json => crate::contract::constants::STATE_FORMAT_JSON,
		StateRepresentationFormat::Bytes => crate::contract::constants::STATE_FORMAT_BYTES,
	}
}
