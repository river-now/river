//! Each versioned row must use a representation that this binary understands.
//! Transaction admission also protects deletes and operations on absent rows.

use crate::ParanoidError;
use crate::contract::constants::{CURRENT_FORMAT_VERSION, MAX_SUPPORTED_FORMAT_VERSION};

// A binary must be able to read every row it writes.
const _: () =
	assert!(CURRENT_FORMAT_VERSION >= 1 && CURRENT_FORMAT_VERSION <= MAX_SUPPORTED_FORMAT_VERSION);

/// Verifies that a row's `format_version` is within `1..=MAX_SUPPORTED_FORMAT_VERSION`.
pub(crate) fn check_row_format_version(found: i16) -> Result<(), ParanoidError> {
	if (1..=MAX_SUPPORTED_FORMAT_VERSION).contains(&found) {
		Ok(())
	} else {
		Err(ParanoidError::unsupported_row_format_version(
			found,
			MAX_SUPPORTED_FORMAT_VERSION,
		))
	}
}

/// Returns the `format_version` that this binary writes into newly inserted or updated rows.
pub(crate) const fn write_format_version() -> i16 {
	CURRENT_FORMAT_VERSION
}
