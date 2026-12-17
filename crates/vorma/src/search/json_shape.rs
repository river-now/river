//! Check nested search data before treating it as a valid route input.
use serde_json::Value;
use std::collections::HashMap;
use vorma_contract::search::SearchJsonNode as Node;

type Pair<'a> = (usize, &'a Value);
fn key((node, value): Pair<'_>) -> (usize, *const Value) {
	(node, std::ptr::from_ref(value))
}
enum Step<'a> {
	Check(Pair<'a>),
	Every(Pair<'a>, Vec<Pair<'a>>),
	Any(Pair<'a>, Vec<Pair<'a>>),
}

// Each (schema node, JSON position) is independent of its caller. Record
// false while evaluating so a cycle without consuming data cannot validate
// itself. Shared unions cost at most one evaluation per distinct pair.
pub(super) fn matches(schema: &[Node], root: &Value) -> bool {
	let mut results = HashMap::new();
	let mut pending = vec![Step::Check((0, root))];
	while let Some(step) = pending.pop() {
		let pair = match step {
			Step::Check(pair) => pair,
			Step::Every(parent, parts) => {
				let valid = parts.into_iter().all(|part| results[&key(part)]);
				results.insert(key(parent), valid);
				continue;
			}
			Step::Any(parent, parts) => {
				let valid = parts.into_iter().any(|part| results[&key(part)]);
				results.insert(key(parent), valid);
				continue;
			}
		};
		if results.contains_key(&key(pair)) {
			continue;
		}
		let (index, value) = pair;
		let Some(node) = schema.get(index) else {
			return false;
		};
		results.insert(key(pair), false);
		let mut parts = Vec::new();
		let valid = match node {
			Node::Null => value.is_null(),
			Node::Number => value.as_f64().is_some_and(f64::is_finite),
			Node::Float32 => value
				.as_f64()
				.is_some_and(|number| (number as f32).is_finite()),
			// With arbitrary_precision, as_i64 reads -0 as 0. Typed JSON
			// integers reject this floating-point token. Its sign survives
			// in the binary64 conversion under both representations.
			Node::Integer(domain) => value.as_i64().is_some_and(|i| {
				domain.contains(i) && (i != 0 || value.as_f64().is_some_and(f64::is_sign_positive))
			}),
			Node::IntegerString(domain) => value.as_str().is_some_and(|text| domain.accepts(text)),
			Node::Boolean => value.is_boolean(),
			Node::String => value.is_string(),
			Node::Literal(text) => value.as_str() == Some(text.as_str()),
			Node::Nullable(inner) => {
				if !value.is_null() {
					parts.push((*inner, value));
				}
				true
			}
			Node::Array(item) | Node::FixedArray { item, .. } => {
				let Some(values) = value.as_array() else {
					continue;
				};
				if matches!(node, Node::FixedArray { length, .. } if *length != values.len()) {
					continue;
				}
				parts.extend(values.iter().map(|v| (*item, v)));
				true
			}
			Node::Tuple(items) => {
				let Some(values) = value.as_array() else {
					continue;
				};
				if items.len() != values.len() {
					continue;
				}
				parts.extend(items.iter().copied().zip(values));
				true
			}
			Node::Union(items) | Node::Intersection(items) => {
				parts.extend(items.iter().map(|i| (*i, value)));
				!items.is_empty()
			}
			Node::Object(fields) => {
				let Some(values) = value.as_object() else {
					continue;
				};
				fields.iter().all(|(name, field)| {
					if let Some(value) = values.get(name) {
						parts.push((field.node, value));
						true
					} else {
						field.optional
					}
				})
			}
			Node::Record { key, item } => {
				let Some(values) = value.as_object() else {
					continue;
				};
				values.iter().all(|(name, value)| {
					parts.push((*item, value));
					key.allows(name)
				})
			}
		};
		if !valid {
			continue;
		}
		if parts.is_empty() {
			results.insert(key(pair), true);
		} else {
			let start = pending.len();
			let combine = if matches!(node, Node::Union(_)) {
				Step::Any
			} else {
				Step::Every
			};
			pending.extend(parts.iter().copied().map(Step::Check));
			pending.insert(start, combine(pair, parts));
		}
	}
	results.get(&key((0, root))).copied().unwrap_or(false)
}
