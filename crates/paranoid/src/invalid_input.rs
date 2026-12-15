//! Unified validation and input-constraint error type across Paranoid.

use std::borrow::Cow;
use std::error::Error as StdError;
use std::fmt;

/// A caller-supplied identifier, key, duration, policy, query template, request, or configuration
/// value failed validation.
///
/// Formatting never exposes secret credentials or database URLs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvalidInputError {
	field: &'static str,
	message: Cow<'static, str>,
}

impl InvalidInputError {
	pub(crate) fn new(field: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
		Self {
			field,
			message: message.into(),
		}
	}

	/// Returns the static field or input category name that failed validation.
	pub const fn field(&self) -> &'static str {
		self.field
	}

	/// Returns the diagnostic reason describing why the input was rejected.
	pub fn message(&self) -> &str {
		&self.message
	}
}

impl fmt::Display for InvalidInputError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str(&self.message)
	}
}

impl StdError for InvalidInputError {}

/// Check the local clock before any work that depends on the deadline starts.
pub(crate) fn local_deadline(
	field: &'static str,
	duration: std::time::Duration,
) -> Result<tokio::time::Instant, InvalidInputError> {
	tokio::time::Instant::now()
		.checked_add(duration)
		.ok_or_else(|| {
			InvalidInputError::new(
				field,
				format!("{field} exceeds the local monotonic clock domain"),
			)
		})
}
