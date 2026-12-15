//! Shared finite native key-set parsing; it grants no record or transaction authority.

use std::collections::BTreeMap;

use crate::InvalidInputError;

use super::RecordKey;

/// The largest number of records in one many-record read or write.
pub const MAX_MANY_RECORD_ENTRIES: usize = 10_000;

pub fn check_many_record_keys(keys: &[RecordKey], max: usize) -> Result<(), InvalidInputError> {
	index_record_keys(keys.iter(), max).map(drop)
}

pub(crate) fn index_record_keys<K: Ord>(
	keys: impl ExactSizeIterator<Item = K>,
	max: usize,
) -> Result<BTreeMap<K, usize>, InvalidInputError> {
	if keys.len() > max {
		return Err(InvalidInputError::new(
			"keys",
			format!(
				"record batch carries {} entries, maximum is {max}",
				keys.len()
			),
		));
	}
	let mut positions = BTreeMap::new();
	for (input_index, key) in keys.enumerate() {
		if positions.insert(key, input_index).is_some() {
			return Err(InvalidInputError::new(
				"keys",
				format!("record batch repeats a key at input position {input_index}"),
			));
		}
	}
	Ok(positions)
}
