//! Validated persisted text keys and prefixes composed from colon-delimited parts.

use crate::InvalidInputError;
use crate::records::RecordKey;

/// Separator used when composing persisted KV keys from key parts.
pub const KEY_SEPARATOR: &str = crate::contract::constants::KEY_SEPARATOR;

/// Maximum accepted persisted KV key length, in bytes.
pub const MAX_KEY_LEN: usize = 2048;

/// Validated persisted KV key.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Key(String);

/// Validated persisted KV key prefix.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct KeyPrefix(String);

impl Key {
	/// Validates and joins key parts into a persisted KV key.
	pub fn from_parts<S, I>(parts: I) -> Result<Self, InvalidInputError>
	where
		S: AsRef<str>,
		I: IntoIterator<Item = S>,
	{
		build_key(String::new(), parts).map(Self)
	}

	/// Validates and joins suffix parts onto an already validated key prefix.
	pub fn from_prefix_and_parts<S, I>(
		prefix: &KeyPrefix,
		suffix_parts: I,
	) -> Result<Self, InvalidInputError>
	where
		S: AsRef<str>,
		I: IntoIterator<Item = S>,
	{
		build_key(prefix.as_str().to_owned(), suffix_parts).map(Self)
	}

	/// Returns the persisted key text.
	pub fn as_str(&self) -> &str {
		&self.0
	}

	/// Returns the persisted key text as an owned `String`.
	pub fn into_string(self) -> String {
		self.0
	}

	/// Reads key text from a stored row, which is canonical only when it consists of the parts that
	/// `from_parts` would join: each part nonempty, with no colon and no NUL byte, and the
	/// separator after every part including the last.
	pub fn from_persisted_text(text: String) -> Result<Self, InvalidInputError> {
		let parts = text.strip_suffix(KEY_SEPARATOR).ok_or_else(|| {
			InvalidInputError::new("key", "stored KV key does not end with the key separator")
		})?;
		Self::from_parts(parts.split(KEY_SEPARATOR))
	}
}

impl From<&Key> for RecordKey {
	/// Converts the key's persisted text into bytes.
	fn from(key: &Key) -> Self {
		Self::new(key.as_str().as_bytes().to_vec())
	}
}

impl KeyPrefix {
	/// Parses the exact persisted parts grammar through the complete-key parser.
	pub fn from_persisted_text(text: String) -> Result<Self, InvalidInputError> {
		Key::from_persisted_text(text).map(|key| Self(key.0))
	}

	/// Validates and joins key parts into a persisted KV key prefix.
	pub fn from_parts<S, I>(parts: I) -> Result<Self, InvalidInputError>
	where
		S: AsRef<str>,
		I: IntoIterator<Item = S>,
	{
		build_key(String::new(), parts).map(Self)
	}

	/// Returns the persisted prefix text.
	pub fn as_str(&self) -> &str {
		&self.0
	}

	/// Reports whether a full persisted key belongs to this prefix.
	pub fn contains_key(&self, key: &Key) -> bool {
		key.as_str().starts_with(self.as_str())
	}
}

fn build_key<S: AsRef<str>>(
	prefix: String,
	parts: impl IntoIterator<Item = S>,
) -> Result<String, InvalidInputError> {
	join_key_parts(prefix, parts, MAX_KEY_LEN, |actual, _| {
		Err(InvalidInputError::new(
			"key",
			format!("KV key is at least {actual} bytes, maximum is {MAX_KEY_LEN}"),
		))
	})
}

/// Bound the copy even for oversized inputs. A digest can represent a long
/// key only if every part, including the remaining suffix, is valid.
pub(crate) fn join_key_parts<S: AsRef<str>, I: IntoIterator<Item = S>>(
	mut key: String,
	parts: I,
	limit: usize,
	on_oversize_fn: impl FnOnce(usize, I::IntoIter) -> Result<String, InvalidInputError>,
) -> Result<String, InvalidInputError> {
	let mut parts = parts.into_iter();
	while let Some(part) = parts.next() {
		let part = part.as_ref();
		validate_key_part(part)?;
		let len = key
			.len()
			.saturating_add(part.len())
			.saturating_add(KEY_SEPARATOR.len());
		if len > limit {
			return on_oversize_fn(len, parts);
		}
		key.push_str(part);
		key.push_str(KEY_SEPARATOR);
	}
	if key.is_empty() {
		return Err(InvalidInputError::new(
			"key",
			"KV key must contain at least one part",
		));
	}
	Ok(key)
}

pub(crate) fn validate_key_part(part: &str) -> Result<(), InvalidInputError> {
	if part.is_empty() {
		return Err(InvalidInputError::new(
			"key_part",
			"KV key part must not be empty",
		));
	}
	if part.as_bytes().contains(&b':') {
		return Err(InvalidInputError::new(
			"key_part",
			"KV key part must not contain ':'",
		));
	}
	if part.as_bytes().contains(&0) {
		return Err(InvalidInputError::new(
			"key_part",
			"KV key part must not contain null bytes",
		));
	}
	Ok(())
}
