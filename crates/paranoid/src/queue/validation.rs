//! Input validation helpers for Queue retry schedules and error messages.

use std::time::Duration;

use crate::invalid_input::InvalidInputError;

/// Returns whether PostgreSQL `text` can store `error_msg` (no NUL bytes).
pub fn is_error_msg_storable(error_msg: &str) -> bool {
	!error_msg.as_bytes().contains(&0)
}

/// Validates that a retry backoff and error message can be stored in PostgreSQL.
pub(in crate::queue) fn validate_retry_schedule(
	retry_after: Duration,
	error_msg: &str,
) -> Result<i64, InvalidInputError> {
	if !is_error_msg_storable(error_msg) {
		return Err(InvalidInputError::new(
			"error_msg",
			"queue error message must not contain null bytes",
		));
	}
	if retry_after.is_zero() {
		return Ok(0);
	}
	if retry_after > super::MAX_RETRY_BACKOFF {
		return Err(InvalidInputError::new(
			"retry_after",
			format!("queue retry backoff exceeds {:?}", super::MAX_RETRY_BACKOFF),
		));
	}
	Ok(
		primitives_rs::time::duration_to_ceil_micros_i64(retry_after)
			.expect("validated retry delay"),
	)
}
