//! Versioned state with typed adjacent conversions and explicit writer selection.
//!
//! Each version has one concrete wire type. [`StateSchema`] decodes the selected
//! version then upgrades to the current type. [`StateChain`] uses the same
//! [`StateStep`]s for boundaries that already have typed values.
//! Byte representations carry no envelope. JSON documents record the schema,
//! version, and payload without a JSON value tree. Standalone document operations
//! allow 128 nested containers including the outer object. A nested
//! [`EncodedStateDocument`] relies on its enclosing decoder's depth limit.
//!
//! The caller selects the explicit writer that storage or transport permits,
//! bounds input before parsing, and owns codec resource use. Codecs and steps
//! must be pure. This facility neither negotiates versions nor schedules I/O.
//!
//! ```
//! use primitives_rs::serialization::versioned_state::{
//!     StateRepresentationFormat, StateSchema, StateStep, StateVersion,
//! };
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let schema = StateSchema::new("example.counter", StateVersion {
//!     version: 1,
//!     format: StateRepresentationFormat::Json,
//!     decoder: |bytes| serde_json::from_slice::<u32>(bytes),
//!     encoder: Some(serde_json::to_vec),
//! })?.extend(StateVersion {
//!     version: 2,
//!     format: StateRepresentationFormat::Json,
//!     decoder: |bytes| serde_json::from_slice::<u64>(bytes),
//!     encoder: Some(serde_json::to_vec),
//! }, StateStep::Upgrade { upgrade_fn: |counter| Ok(u64::from(counter)) })?;
//! let bytes = schema.encode_document(2, &42)?;
//! let document = schema.decode_document(&bytes)?;
//! assert_eq!(document.version, 2);
//! assert_eq!(document.value, 42);
//! # Ok(())
//! # }
//! ```

use serde_json::value::RawValue;
use zeroize::Zeroizing;

mod chain;
pub use chain::{StateChain, StateStep};
mod document;
pub use document::{
	EncodedStateDocument, ParsedStateDocument, StateDocumentError, encode_state_document,
};

/// The original representation version and the value after all upgrades.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct DecodedStateDocument<T> {
	/// The version stored in the JSON envelope.
	pub version: u32,
	/// The value in the schema's current Rust type.
	pub value: T,
}

impl<T> std::fmt::Debug for DecodedStateDocument<T> {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter
			.debug_struct("DecodedStateDocument")
			.field("version", &self.version)
			.finish_non_exhaustive()
	}
}

/// A function that decodes one stored format into the value type.
pub type StateDecoder<T, E> = fn(&[u8]) -> Result<T, E>;

/// A function that encodes the value type into one stored format.
pub type StateEncoder<T, E> = fn(&T) -> Result<Vec<u8>, E>;

/// The kind of a stored format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StateRepresentationFormat {
	/// Arbitrary bytes. JSON document operations cannot use this kind.
	Bytes,
	/// JSON payloads that document operations wrap with the schema and version.
	Json,
}

/// One version of a schema's stored format.
pub struct StateVersion<T, E> {
	/// The positive version number, unique within the schema.
	pub version: u32,
	/// The kind of the stored format.
	pub format: StateRepresentationFormat,
	/// Decodes the stored format into the value type.
	pub decoder: StateDecoder<T, E>,
	/// Encodes the value type into the stored format, or `None` for a version that the code
	/// can only read.
	pub encoder: Option<StateEncoder<T, E>>,
}

/// Capability information derived from one actual reader/writer registration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StateRepresentationCapability {
	/// The representation encoding.
	pub format: StateRepresentationFormat,
	/// Whether the target has an encoder and every reverse step is available.
	/// Individual values can still be unrepresentable.
	pub writable: bool,
}

/// An immutable, type-erased view of an actual schema declaration.
/// Only `StateSchema::capabilities` constructs this view; it owns no copied version list.
#[derive(Clone, Copy)]
pub struct StateSchemaCapabilities<'a> {
	declaration: &'a dyn RegisteredSchemaCapabilities,
}

trait RegisteredSchemaCapabilities: Send + Sync {
	fn identifier(&self) -> &'static str;
	fn representation(&self, version: u32) -> Option<StateRepresentationCapability>;
	fn visit_representations(
		&self,
		reversible: bool,
		visit_fn: &mut dyn FnMut(u32, StateRepresentationCapability),
	);
}

impl StateSchemaCapabilities<'_> {
	/// Returns the schema identifier from the borrowed declaration.
	pub fn identifier(&self) -> &'static str {
		self.declaration.identifier()
	}
	/// Returns the registered format and writer availability for a version.
	pub fn representation(&self, version: u32) -> Option<StateRepresentationCapability> {
		self.declaration.representation(version)
	}
	/// Visits every registered version in declaration order without copying the registry.
	pub fn for_each_representation(
		&self,
		mut visit_fn: impl FnMut(u32, StateRepresentationCapability),
	) {
		self.declaration.visit_representations(true, &mut visit_fn);
	}
	/// Tests whether both views borrow the same schema instance.
	///
	/// Equal identifiers and version lists do not make separate declarations the
	/// same instance. Moving a schema requires ending every borrowed view first.
	pub fn is_same_declaration(&self, other: StateSchemaCapabilities<'_>) -> bool {
		std::ptr::eq(
			std::ptr::from_ref(self.declaration).cast::<()>(),
			std::ptr::from_ref(other.declaration).cast::<()>(),
		)
	}
}

/// An invalid schema, or a failure to decode or encode a value.
#[derive(Debug, thiserror::Error)]
pub enum StateSchemaError<E> {
	/// The schema identifier is empty.
	#[error("state schema identifier must not be empty")]
	EmptyIdentifier,
	/// The schema has no version with the stored version number.
	#[error("stored state representation version {version} is not supported")]
	UnsupportedReadVersion {
		/// The unsupported stored version.
		version: u32,
	},
	/// The selected version is absent, lacks an encoder, or cannot be reached in reverse.
	#[error("state representation version {version} has no supported writer")]
	UnsupportedWriteVersion {
		/// The selected version.
		version: u32,
	},
	/// A document operation selected a version of the kind `Bytes`.
	#[error("state representation version {version} is not a JSON state representation")]
	NotJsonRepresentation {
		/// The selected version.
		version: u32,
	},
	/// The stored document records another schema.
	#[error("stored document does not belong to schema {expected}")]
	WrongSchema {
		/// The identifier of this schema.
		expected: &'static str,
	},
	/// The stored document exceeded the default envelope nesting depth.
	#[error("state document JSON exceeds maximum nesting depth of {max}")]
	TooDeep {
		/// Maximum allowed nesting depth.
		max: usize,
	},
	/// The stored document, or the JSON that an encoder produced, is not valid JSON of the
	/// expected form.
	#[error("state document JSON is invalid: {category:?} error at line {line}, column {column}")]
	InvalidDocument {
		/// The JSON parser's error category.
		category: serde_json::error::Category,
		/// The parser's one-based line number.
		line: usize,
		/// The parser's column number.
		column: usize,
	},
	/// A representation version was zero.
	#[error("state representation versions must be positive integers")]
	VersionIsZero,
	/// A path must name its successive versions in strictly increasing order.
	#[error("state representation version {current} must follow {previous} in increasing order")]
	NonIncreasingVersion {
		/// Last registered version.
		previous: u32,
		/// Invalid next version.
		current: u32,
	},
	/// A representation decoder failed.
	#[error("state decoder failed for version {version}")]
	Decode {
		/// Selected decoder.
		version: u32,
		/// The decoder's original error.
		#[source]
		source: E,
	},
	/// A representation encoder failed.
	#[error("state encoder failed for version {version}")]
	Encode {
		/// Selected encoder.
		version: u32,
		/// The encoder's original error.
		#[source]
		source: E,
	},
	/// The application could not interpret a preceding value in the new model.
	#[error("state upgrade from version {from} to {to} failed")]
	Upgrade {
		/// Preceding version.
		from: u32,
		/// Next version.
		to: u32,
		/// The conversion's original error.
		#[source]
		source: E,
	},
	/// The application rejected a projection into an older model.
	#[error("state downgrade from version {from} to {to} failed")]
	Downgrade {
		/// Newer version.
		from: u32,
		/// Preceding version.
		to: u32,
		/// The conversion's original error.
		#[source]
		source: E,
	},
	/// The value recovered through the indicated step was semantically different.
	#[error("state downgrade from version {from} to {to} lost information")]
	LossyDowngrade {
		/// Newer version.
		from: u32,
		/// Preceding version.
		to: u32,
	},
	/// Decoding the selected representation changed the submitted value.
	#[error("state representation version {version} lost information")]
	LossyEncoding {
		/// Selected representation.
		version: u32,
	},
}

/// A checked encoder distinguishes a transport limit from a schema failure.
#[derive(Debug, thiserror::Error)]
pub enum StateWriteError<E, Rejection> {
	/// The selected writer, decoder, or conversion failed.
	#[error(transparent)]
	Schema(#[from] StateSchemaError<E>),
	/// The caller rejected the encoded payload before decoding it.
	#[error("encoded state rejected by the destination")]
	Rejected(#[source] Rejection),
}

/// One version's wire codec and the typed conversions from its predecessors.
///
/// Construct the schema at the oldest retained version and call [`Self::extend`]
/// once per adjacent step. Retiring a prefix only changes the starting version.
/// Retire readers only when no retained data or client can require them.
pub struct StateSchema<T, E> {
	identifier: &'static str,
	current: StateVersion<T, E>,
	history: Option<Box<dyn EarlierVersions<T, E>>>,
}

impl<T, E> RegisteredSchemaCapabilities for StateSchema<T, E> {
	fn identifier(&self) -> &'static str {
		self.identifier
	}

	fn representation(&self, version: u32) -> Option<StateRepresentationCapability> {
		if version == self.current.version {
			Some(self.current.capability())
		} else {
			let history = self.history.as_ref()?;
			let mut capability = history.schema().representation(version)?;
			capability.writable &= history.reversible();
			Some(capability)
		}
	}

	fn visit_representations(
		&self,
		reversible: bool,
		visit_fn: &mut dyn FnMut(u32, StateRepresentationCapability),
	) {
		if let Some(history) = &self.history {
			history
				.schema()
				.visit_representations(reversible && history.reversible(), visit_fn);
		}
		let mut capability = self.current.capability();
		capability.writable &= reversible;
		visit_fn(self.current.version, capability);
	}
}

impl<T, E> StateVersion<T, E> {
	/// Resolves this concrete type's declared Serde shape for comparison with
	/// a frozen contract. Check both phases and keep actual wire fixtures too.
	/// A custom codec can emit different bytes from the type's declared shape.
	#[cfg(feature = "tsgen")]
	pub fn type_graph(
		&self,
		phase: crate::tsgen::TypePhase,
	) -> crate::tsgen::Result<crate::tsgen::TypeGraph>
	where
		T: crate::tsgen::TsGen,
	{
		let mut registry = crate::tsgen::TypeRegistry::default();
		T::collect_type_defs_for(phase, &mut registry)?;
		crate::tsgen::TypeGraph::new(T::type_ref_for(phase), &registry)
	}

	fn capability(&self) -> StateRepresentationCapability {
		StateRepresentationCapability {
			format: self.format,
			writable: self.encoder.is_some(),
		}
	}
}

type Verified<T, E, R = ()> = Result<(Zeroizing<Vec<u8>>, T), StateWriteError<E, R>>;

// Erase only the predecessor's type. Each edge still receives and returns its
// exact Rust types. No intermediate serialization, downcast, or copied registry.
trait EarlierVersions<T, E>: Send + Sync {
	fn schema(&self) -> &dyn RegisteredSchemaCapabilities;
	fn reversible(&self) -> bool;
	fn decode(&self, version: u32, bytes: &[u8]) -> Result<T, StateSchemaError<E>>;
	fn project(
		&self,
		version: u32,
		value: &T,
		check_fn: &mut dyn FnMut(&[u8]) -> Result<(), ()>,
	) -> Verified<T, E>;
}

struct Predecessor<Old, New, E> {
	schema: StateSchema<Old, E>,
	transition: chain::Transition<Old, New, E>,
}

impl<Old, New, E> EarlierVersions<New, E> for Predecessor<Old, New, E> {
	fn schema(&self) -> &dyn RegisteredSchemaCapabilities {
		&self.schema
	}

	fn reversible(&self) -> bool {
		self.transition.step.reversible()
	}

	fn decode(&self, version: u32, bytes: &[u8]) -> Result<New, StateSchemaError<E>> {
		self.transition.upgrade(self.schema.decode(version, bytes)?)
	}

	fn project(
		&self,
		version: u32,
		value: &New,
		check_fn: &mut dyn FnMut(&[u8]) -> Result<(), ()>,
	) -> Verified<New, E> {
		self.transition.project(value, version, |older| {
			self.schema.project(version, &older, check_fn)
		})
	}
}

impl<T, E> StateSchema<T, E> {
	/// Starts with one positive, concrete version. No writer is selected.
	pub fn new(
		identifier: &'static str,
		first: StateVersion<T, E>,
	) -> Result<Self, StateSchemaError<E>> {
		if identifier.is_empty() {
			return Err(StateSchemaError::EmptyIdentifier);
		}
		if first.version == 0 {
			return Err(StateSchemaError::VersionIsZero);
		}
		Ok(Self {
			identifier,
			current: first,
			history: None,
		})
	}

	/// Adds one newer version without changing any preceding decoder.
	/// Version tags must increase and may have gaps. Only the target encoder
	/// and the intervening reverse steps determine writer availability.
	pub fn extend<Next: 'static>(
		self,
		next: StateVersion<Next, E>,
		step: StateStep<T, Next, E>,
	) -> Result<StateSchema<Next, E>, StateSchemaError<E>>
	where
		T: 'static,
		E: 'static,
	{
		let transition = chain::Transition::new(
			chain::StepVersions {
				previous: self.current.version,
				current: next.version,
			},
			step,
		)?;
		Ok(StateSchema {
			identifier: self.identifier,
			current: next,
			history: Some(Box::new(Predecessor {
				schema: self,
				transition,
			})),
		})
	}

	/// The schema's identifier.
	pub fn identifier(&self) -> &'static str {
		self.identifier
	}

	/// Borrows the actual reader and writer registrations.
	pub fn capabilities(&self) -> StateSchemaCapabilities<'_> {
		StateSchemaCapabilities { declaration: self }
	}

	/// Decodes the selected wire type once and upgrades it to the current type.
	pub fn decode(&self, version: u32, bytes: &[u8]) -> Result<T, StateSchemaError<E>> {
		if self.current.version == version {
			(self.current.decoder)(bytes)
				.map_err(|source| StateSchemaError::Decode { version, source })
		} else {
			self.history
				.as_ref()
				.ok_or(StateSchemaError::UnsupportedReadVersion { version })?
				.decode(version, bytes)
		}
	}

	/// Writes exactly the selected version. Verifies that its decoder accepts
	/// the encoded bytes and checks semantic equality at each reverse step.
	/// Use [`Self::encode_lossless`] to check the final value for equality too.
	pub fn encode(&self, version: u32, value: &T) -> Result<Vec<u8>, StateSchemaError<E>> {
		let (mut bytes, _) = self.round_trip(version, value)?;
		Ok(std::mem::take(&mut *bytes))
	}

	/// Return the encoded bytes and the value decoded from those exact bytes.
	/// Refuse a change even in the latest version. [`PartialEq`] must distinguish
	/// every difference that matters to the consumer of the stored value.
	pub fn encode_lossless(
		&self,
		version: u32,
		value: &T,
	) -> Result<(Vec<u8>, T), StateSchemaError<E>>
	where
		T: PartialEq,
	{
		let (mut bytes, decoded) = self.round_trip(version, value)?;
		if decoded != *value {
			return Err(StateSchemaError::LossyEncoding { version });
		}
		Ok((std::mem::take(&mut *bytes), decoded))
	}

	fn round_trip(
		&self,
		version: u32,
		value: &T,
	) -> Result<(Zeroizing<Vec<u8>>, T), StateSchemaError<E>> {
		match self.checked_projection(version, value, |_| Ok::<_, std::convert::Infallible>(())) {
			Ok(projection) => Ok(projection),
			Err(StateWriteError::Schema(error)) => Err(error),
			Err(StateWriteError::Rejected(never)) => match never {},
		}
	}

	/// Validates size or transport constraints on the exact encoded bytes before
	/// decoding them. A rejection skips verification and returns no payload.
	pub fn encode_checked<R>(
		&self,
		version: u32,
		value: &T,
		check_fn: impl FnMut(&[u8]) -> Result<(), R>,
	) -> Result<Vec<u8>, StateWriteError<E, R>> {
		let (mut bytes, _) = self.checked_projection(version, value, check_fn)?;
		Ok(std::mem::take(&mut *bytes))
	}

	fn checked_projection<R>(
		&self,
		version: u32,
		value: &T,
		mut check_fn: impl FnMut(&[u8]) -> Result<(), R>,
	) -> Verified<T, E, R> {
		self.writer(version)?;
		// Keep the caller's concrete error outside the type-erased history.
		let mut rejection = None;
		let result = self.project(version, value, &mut |bytes| {
			check_fn(bytes).map_err(|error| rejection = Some(error))
		});
		match result {
			Ok(projection) => Ok(projection),
			Err(StateWriteError::Schema(error)) => Err(StateWriteError::Schema(error)),
			Err(StateWriteError::Rejected(())) => Err(StateWriteError::Rejected(
				rejection.expect("a failed check recorded its error"),
			)),
		}
	}

	fn project(
		&self,
		version: u32,
		value: &T,
		check_fn: &mut dyn FnMut(&[u8]) -> Result<(), ()>,
	) -> Verified<T, E> {
		if self.current.version != version {
			return self
				.history
				.as_ref()
				.ok_or(StateSchemaError::UnsupportedWriteVersion { version })?
				.project(version, value, check_fn);
		}
		let encoder = self
			.current
			.encoder
			.ok_or(StateSchemaError::UnsupportedWriteVersion { version })?;
		let bytes = Zeroizing::new(
			encoder(value).map_err(|source| StateSchemaError::Encode { version, source })?,
		);
		check_fn(&bytes).map_err(StateWriteError::Rejected)?;
		let decoded = self.decode(version, &bytes)?;
		Ok((bytes, decoded))
	}

	fn writer(&self, version: u32) -> Result<StateRepresentationFormat, StateSchemaError<E>> {
		self.representation(version)
			.filter(|capability| capability.writable)
			.map(|capability| capability.format)
			.ok_or(StateSchemaError::UnsupportedWriteVersion { version })
	}

	/// Parses the strict envelope and exact schema identity without invoking a state reader.
	pub fn parse_document<'a>(
		&self,
		bytes: &'a [u8],
	) -> Result<ParsedStateDocument<'a>, StateSchemaError<E>> {
		let document = ParsedStateDocument::from_slice(bytes).map_err(document_error)?;
		if document.schema_identifier() != self.identifier {
			return Err(StateSchemaError::WrongSchema {
				expected: self.identifier,
			});
		}
		Ok(document)
	}

	/// Parses a JSON envelope and returns its representation version and decoded value.
	pub fn decode_document(
		&self,
		bytes: &[u8],
	) -> Result<DecodedStateDocument<T>, StateSchemaError<E>> {
		let document = self.parse_document(bytes)?;
		let version = document.version();
		let registered = self
			.representation(version)
			.ok_or(StateSchemaError::UnsupportedReadVersion { version })?;
		if registered.format != StateRepresentationFormat::Json {
			return Err(StateSchemaError::NotJsonRepresentation { version });
		}
		Ok(DecodedStateDocument {
			version,
			value: self.decode(version, document.state())?,
		})
	}

	/// Encodes the selected writer's JSON state inside the schema/version envelope.
	pub fn encode_document(&self, version: u32, value: &T) -> Result<Vec<u8>, StateSchemaError<E>> {
		if self.writer(version)? != StateRepresentationFormat::Json {
			return Err(StateSchemaError::NotJsonRepresentation { version });
		}
		// The decoder may enforce its own recursion limit. Reject payloads
		// that cannot fit inside the envelope before calling that decoder.
		let state = match self.encode_checked(version, value, document::check_payload) {
			Ok(bytes) => Zeroizing::new(bytes),
			Err(StateWriteError::Schema(error)) => return Err(error),
			Err(StateWriteError::Rejected(error)) => return Err(document_error(error)),
		};
		let state: &RawValue = serde_json::from_slice(&state)
			.map_err(document::json_error)
			.map_err(document_error)?;
		encode_state_document(self.identifier, version, state).map_err(document_error)
	}
}

fn document_error<E>(error: StateDocumentError) -> StateSchemaError<E> {
	match error {
		StateDocumentError::EmptySchema => StateSchemaError::EmptyIdentifier,
		StateDocumentError::VersionIsZero => StateSchemaError::VersionIsZero,
		StateDocumentError::TooDeep { max } => StateSchemaError::TooDeep { max },
		StateDocumentError::NonUtf8 => StateSchemaError::InvalidDocument {
			category: serde_json::error::Category::Syntax,
			line: 0,
			column: 0,
		},
		StateDocumentError::Json {
			category,
			line,
			column,
		} => StateSchemaError::InvalidDocument {
			category,
			line,
			column,
		},
	}
}
