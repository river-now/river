//! Validated Queue identifiers: task names, dedupe keys, worker names, and worker owner labels.

use std::borrow::Cow;
use std::fmt;

use primitives_rs::id::time_sortable as id;

use crate::error::ParanoidError;
use crate::invalid_input::InvalidInputError;

use super::constants::{
	MAX_DEDUPE_KEY_LEN, MAX_QUEUE_WORKER_NAME_LEN, MAX_TASK_NAME_LEN, MAX_WORKER_OWNER_ID_LEN,
	QUEUE_WORKER_OWNER_ID_SEPARATOR,
};

const fn is_task_name_first_byte(byte: u8) -> bool {
	byte == b'_' || byte.is_ascii_alphanumeric()
}

const fn is_task_name_trailing_byte(byte: u8) -> bool {
	is_task_name_first_byte(byte) || byte == b'.' || byte == b'-'
}

enum TaskNameRejection {
	Empty,
	TooLong { actual: usize },
	InvalidByte,
}

const fn check_task_name(text: &str) -> Result<(), TaskNameRejection> {
	let bytes = text.as_bytes();
	if bytes.is_empty() {
		return Err(TaskNameRejection::Empty);
	}
	if bytes.len() > MAX_TASK_NAME_LEN {
		return Err(TaskNameRejection::TooLong {
			actual: bytes.len(),
		});
	}
	if !is_task_name_first_byte(bytes[0]) {
		return Err(TaskNameRejection::InvalidByte);
	}
	let mut index = 1;
	while index < bytes.len() {
		if !is_task_name_trailing_byte(bytes[index]) {
			return Err(TaskNameRejection::InvalidByte);
		}
		index += 1;
	}
	Ok(())
}

enum WorkerNameRejection {
	Empty,
	TooLong { actual: usize },
	ContainsNullByte,
}

const fn check_worker_name(text: &str) -> Result<(), WorkerNameRejection> {
	let bytes = text.as_bytes();
	if bytes.is_empty() {
		return Err(WorkerNameRejection::Empty);
	}
	if bytes.len() > MAX_QUEUE_WORKER_NAME_LEN {
		return Err(WorkerNameRejection::TooLong {
			actual: bytes.len(),
		});
	}
	let mut index = 0;
	while index < bytes.len() {
		if bytes[index] == 0 {
			return Err(WorkerNameRejection::ContainsNullByte);
		}
		index += 1;
	}
	Ok(())
}

fn check_dedupe_key(text: &str) -> Result<(), InvalidInputError> {
	if text.is_empty() {
		return Err(InvalidInputError::new(
			"dedupe_key",
			"queue dedupe key is required",
		));
	}
	if text.len() > MAX_DEDUPE_KEY_LEN {
		return Err(InvalidInputError::new(
			"dedupe_key",
			format!(
				"queue dedupe key is {} bytes, maximum is {MAX_DEDUPE_KEY_LEN}",
				text.len()
			),
		));
	}
	if text.as_bytes().contains(&0) {
		return Err(InvalidInputError::new(
			"dedupe_key",
			"queue dedupe key must not contain null bytes",
		));
	}
	Ok(())
}

pub(in crate::queue) fn check_worker_owner_id(text: &str) -> Result<(), InvalidInputError> {
	if text.is_empty() {
		return Err(InvalidInputError::new(
			"worker_owner_id",
			"queue worker owner id is required",
		));
	}
	if text.len() > MAX_WORKER_OWNER_ID_LEN {
		return Err(InvalidInputError::new(
			"worker_owner_id",
			format!(
				"queue worker owner id is {} bytes, maximum is {MAX_WORKER_OWNER_ID_LEN}",
				text.len()
			),
		));
	}
	if text.as_bytes().contains(&0) {
		return Err(InvalidInputError::new(
			"worker_owner_id",
			"queue worker owner id must not contain null bytes",
		));
	}
	Ok(())
}

/// The name of a queue task.
///
/// A task name has 1 to [`MAX_TASK_NAME_LEN`] bytes, consists of ASCII letters, digits,
/// underscores, hyphens, and dots, and starts with an ASCII letter, digit, or underscore.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct TaskName(Cow<'static, str>);

impl TaskName {
	/// Parses a task name from runtime text.
	pub fn new(text: impl Into<String>) -> Result<Self, InvalidInputError> {
		let text = text.into();
		check_task_name(&text).map_err(|err| match err {
			TaskNameRejection::Empty => {
				InvalidInputError::new("task_name", "queue task name is required")
			}
			TaskNameRejection::TooLong { actual } => InvalidInputError::new(
				"task_name",
				format!("queue task name is {actual} bytes, maximum is {MAX_TASK_NAME_LEN}"),
			),
			TaskNameRejection::InvalidByte => InvalidInputError::new(
				"task_name",
				"queue task name must contain only ASCII letters, digits, underscores, hyphens, or dots, and must start with an ASCII letter, digit, or underscore",
			),
		})?;
		Ok(Self(Cow::Owned(text)))
	}

	/// Parses a task name from a static string literal, panicking if invalid.
	pub const fn from_static(text: &'static str) -> Self {
		match check_task_name(text) {
			Ok(()) => Self(Cow::Borrowed(text)),
			Err(TaskNameRejection::Empty) => panic!("queue task name is required"),
			Err(TaskNameRejection::TooLong { .. }) => panic!("queue task name is too long"),
			Err(TaskNameRejection::InvalidByte) => panic!(
				"queue task name must contain only ASCII letters, digits, underscores, hyphens, or dots, and must start with an ASCII letter, digit, or underscore"
			),
		}
	}

	/// Returns the task name text.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl AsRef<str> for TaskName {
	fn as_ref(&self) -> &str {
		self.as_str()
	}
}

impl fmt::Display for TaskName {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str(self.as_str())
	}
}

/// Active deduplication key preventing duplicate pending or running jobs for the same
/// `(task_name, dedupe_key)` pair.
///
/// A dedupe key has 1 to [`MAX_DEDUPE_KEY_LEN`] bytes and contains no null byte. Once the active
/// job completes, fails, is cancelled, or moves to dead-letter storage, another job may be
/// enqueued for that task with the same key. Active dedupe keys are scoped per `(task_name,
/// dedupe_key)`.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DedupeKey(String);

impl DedupeKey {
	/// Parses a dedupe key.
	pub fn new(text: impl Into<String>) -> Result<Self, InvalidInputError> {
		let text = text.into();
		check_dedupe_key(&text)?;
		Ok(Self(text))
	}

	/// Returns the dedupe key text.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl AsRef<str> for DedupeKey {
	fn as_ref(&self) -> &str {
		self.as_str()
	}
}

impl fmt::Display for DedupeKey {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str(self.as_str())
	}
}

/// Logical name of a queue worker.
///
/// A worker name has 1 to [`MAX_QUEUE_WORKER_NAME_LEN`] bytes and contains no null byte.
/// [`WorkerOwnerId::generate`] derives an observable claim label from it.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct WorkerName(Cow<'static, str>);

impl WorkerName {
	/// Parses a worker name from runtime text.
	pub fn new(text: impl Into<String>) -> Result<Self, InvalidInputError> {
		let text = text.into();
		check_worker_name(&text).map_err(|err| match err {
			WorkerNameRejection::Empty => {
				InvalidInputError::new("worker_name", "queue worker name is required")
			}
			WorkerNameRejection::TooLong { actual } => InvalidInputError::new(
				"worker_name",
				format!(
					"queue worker name is {actual} bytes, maximum is {MAX_QUEUE_WORKER_NAME_LEN}"
				),
			),
			WorkerNameRejection::ContainsNullByte => InvalidInputError::new(
				"worker_name",
				"queue worker name must not contain null bytes",
			),
		})?;
		Ok(Self(Cow::Owned(text)))
	}

	/// Parses a worker name from a static string literal, panicking if invalid.
	pub const fn from_static(text: &'static str) -> Self {
		match check_worker_name(text) {
			Ok(()) => Self(Cow::Borrowed(text)),
			Err(WorkerNameRejection::Empty) => panic!("queue worker name is required"),
			Err(WorkerNameRejection::TooLong { .. }) => panic!("queue worker name is too long"),
			Err(WorkerNameRejection::ContainsNullByte) => {
				panic!("queue worker name must not contain null bytes")
			}
		}
	}

	/// Returns the worker name text.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl AsRef<str> for WorkerName {
	fn as_ref(&self) -> &str {
		self.as_str()
	}
}

impl fmt::Display for WorkerName {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str(self.as_str())
	}
}

/// Observable diagnostic label identifying the worker batch that claimed a job.
///
/// This label grants no mutation authority. [`PgClaimedJob`](crate::queue::PgClaimedJob) carries
/// the private 32-byte claim capability authorizing state transitions.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct WorkerOwnerId {
	value: String,
}

impl WorkerOwnerId {
	/// Creates a fresh observable worker owner ID from a worker name and a sortable ID suffix.
	pub fn generate(worker_name: &WorkerName) -> Result<Self, ParanoidError> {
		let suffix = id::SortableId::generate()
			.map_err(|error| {
				ParanoidError::internal_with_source(
					"queue worker owner id generation failed",
					error,
				)
			})?
			.to_text();
		let value = format!(
			"{}{QUEUE_WORKER_OWNER_ID_SEPARATOR}{suffix}",
			worker_name.as_str()
		);
		Ok(Self::from_validated_text(value)
			.expect("a worker name and a generated suffix form a valid worker owner id"))
	}

	/// Returns the worker owner label text.
	pub fn as_str(&self) -> &str {
		&self.value
	}

	pub(crate) fn from_validated_text(value: String) -> Result<Self, InvalidInputError> {
		check_worker_owner_id(&value)?;
		Ok(Self { value })
	}
}

impl AsRef<str> for WorkerOwnerId {
	fn as_ref(&self) -> &str {
		self.as_str()
	}
}

impl fmt::Display for WorkerOwnerId {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str(self.as_str())
	}
}
