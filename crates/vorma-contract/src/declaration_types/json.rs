//! Transport checks on a validated symbolic graph. Never materialize a
//! concrete tree for JSON, which may share subtrees or be recursive.

use std::collections::BTreeMap;

use super::{DeclarationContractBody, DefinitionIndex, Expression, MAX_RECURSIVE_TYPE_WORK};
use crate::contract::ApiEndpointInputKind;

type ScopedExpression<'a> = (Option<usize>, &'a Expression);

#[derive(Default)]
enum ParameterUse<'a> {
	#[default]
	Unused,
	Waiting(Vec<ScopedExpression<'a>>),
	Used,
}

#[derive(Default)]
struct ParameterUses<'a>(BTreeMap<(usize, &'a str), ParameterUse<'a>>);

impl<'a> ParameterUses<'a> {
	fn bind(
		&mut self,
		parameter: (usize, &'a str),
		argument: ScopedExpression<'a>,
		pending: &mut Vec<ScopedExpression<'a>>,
	) {
		let usage = self.0.entry(parameter).or_default();
		match usage {
			ParameterUse::Unused => *usage = ParameterUse::Waiting(vec![argument]),
			ParameterUse::Waiting(args) => args.push(argument),
			ParameterUse::Used => pending.push(argument),
		}
	}

	fn activate(&mut self, parameter: (usize, &'a str), pending: &mut Vec<ScopedExpression<'a>>) {
		if let Some(ParameterUse::Waiting(args)) = self.0.insert(parameter, ParameterUse::Used) {
			pending.extend(args);
		}
	}
}

impl<'a> DefinitionIndex<'a> {
	// Only a parameter reached without consuming a nested value exposes
	// its arguments to the alias graph. Each activation resumes all pending
	// arguments, including those forwarded through other generic aliases.
	pub(super) fn unguarded_dependencies(&self) -> Vec<Vec<usize>> {
		let mut aliases = vec![Vec::new(); self.definitions.len()];
		let mut parameters = ParameterUses::default();
		let mut pending = self
			.definitions
			.iter()
			.enumerate()
			.map(|(index, def)| (Some(index), def.type_ref()))
			.collect::<Vec<_>>();
		while let Some((scope, expr)) = pending.pop() {
			let owner = scope.expect("an alias belongs to a definition");
			match expr {
				Expression::Object(_)
				| Expression::FixedArray { .. }
				| Expression::Array(_)
				| Expression::Tuple(_) => {}
				Expression::Record(record) => pending.push((scope, &record.key)),
				Expression::Named {
					name, type_args, ..
				} => {
					let index = self.by_name[name.as_str()];
					aliases[owner].push(index);
					for (param, arg) in self.definitions[index].type_params().iter().zip(type_args)
					{
						parameters.bind((index, param), (scope, arg), &mut pending);
					}
				}
				Expression::Parameter(name) => parameters.activate((owner, name), &mut pending),
				_ => expr.visit_children(&mut |child| pending.push((scope, child))),
			}
		}
		aliases
	}

	// A parameter carries its arguments only if its declaration uses it as
	// a value. Defer the argument until we encounter that use, including
	// when it is forwarded through another generic. Visit each body once.
	pub(super) fn check_json_values(
		&self,
		body: &'a DeclarationContractBody,
	) -> Result<(), String> {
		let mut pending = body
			.page_types()
			.chain(body.api_endpoints.iter().flat_map(|endpoint| {
				let [input, output, error] = endpoint.types.roots_by_role();
				// Form inputs have their own transport. Their output and errors
				// are still JSON, as are the data and error events of a stream.
				[
					input.filter(|_| {
						endpoint.api_endpoint_input_kind != ApiEndpointInputKind::FormData
					}),
					output,
					error,
				]
				.into_iter()
				.flatten()
			}))
			.map(|root| (None, root))
			.collect::<Vec<_>>();
		let mut seen = vec![false; self.definitions.len()];
		let mut parameters = ParameterUses::default();
		while let Some((scope, expr)) = pending.pop() {
			match expr {
				Expression::Blob | Expression::FormData => {
					return Err("a JSON value cannot carry Blob or FormData. Use a file field on a form input or declare its JSON representation".into());
				}
				Expression::Undefined => {
					return Err("undefined is not a JSON value. Declare optional fields with optional presence and absent output with unit".into());
				}
				Expression::Named {
					name, type_args, ..
				} => {
					let index = self.by_name[name.as_str()];
					let def = &self.definitions[index];
					if !std::mem::replace(&mut seen[index], true) {
						pending.push((Some(index), def.type_ref()));
					}
					for (param, arg) in def.type_params().iter().zip(type_args) {
						parameters.bind((index, param), (scope, arg), &mut pending);
					}
				}
				Expression::Parameter(name) => {
					let index = scope.expect("validated parameter scope");
					parameters.activate((index, name), &mut pending);
				}
				_ => expr.visit_children(&mut |child| pending.push((scope, child))),
			}
		}
		Ok(())
	}

	pub(super) fn check_json_contracts(
		&self,
		body: &'a DeclarationContractBody,
	) -> Result<(), String> {
		let mut checks = RecordKeyChecks {
			types: self,
			applications: BTreeMap::new(),
			remaining: MAX_RECURSIVE_TYPE_WORK,
		};
		let mut pending = Vec::new();
		for root in self
			.definitions
			.iter()
			.map(|def| def.type_ref())
			.chain(body.page_types())
			.chain(
				body.api_endpoints
					.iter()
					.flat_map(|endpoint| endpoint.types.roots()),
			) {
			pending.push(root);
			while let Some(expr) = pending.pop() {
				if let Expression::Record(record) = expr
					&& !checks.permits_record_key(&record.key)?
				{
					return Err(
						"a record key must describe a string or numeric property name".into(),
					);
				}
				expr.visit_children(&mut |child| pending.push(child));
			}
		}
		Ok(())
	}
}

// JSON object properties are strings. A numeric index denotes the decimal
// spelling of the number. A union requires every possible key to qualify,
// an intersection needs at least one constraint guaranteeing that property.
// Parameters have no implicit key constraint in a declaration. A concrete
// application such as Identity<string> can supply one.
struct RecordKeyChecks<'index, 'a> {
	types: &'index DefinitionIndex<'a>,
	applications: BTreeMap<(usize, Vec<bool>), bool>,
	remaining: usize,
}

struct RecordKeyScope<'a> {
	application: (usize, Vec<bool>),
	bindings: BTreeMap<&'a str, bool>,
}

impl<'a> RecordKeyChecks<'_, 'a> {
	fn permits_record_key(&mut self, root: &'a Expression) -> Result<bool, String> {
		enum Step<'a> {
			Check(&'a Expression),
			All(usize),
			Any(usize),
			Apply(usize),
			Finish,
		}
		let mut stack = vec![Step::Check(root)];
		let mut results = Vec::<bool>::new();
		let mut scopes = Vec::<RecordKeyScope<'a>>::new();
		while let Some(step) = stack.pop() {
			self.remaining = self
				.remaining
				.checked_sub(1)
				.ok_or("JSON constraints exceed the declaration work limit")?;
			match step {
				Step::Check(expr) => match expr {
					Expression::Named {
						name, type_args, ..
					} => {
						stack.push(Step::Apply(self.types.by_name[name.as_str()]));
						stack.extend(type_args.iter().rev().map(Step::Check));
					}
					Expression::Documented { type_ref, .. } => stack.push(Step::Check(type_ref)),
					Expression::Parameter(name) => results.push(
						scopes
							.last()
							.is_some_and(|scope| scope.bindings[name.as_str()]),
					),
					Expression::Union(members) | Expression::Intersection(members) => {
						stack.push(if matches!(expr, Expression::Union(_)) {
							Step::All(members.len())
						} else {
							Step::Any(members.len())
						});
						stack.extend(members.iter().map(Step::Check));
					}
					Expression::String
					| Expression::StringLiteral(_)
					| Expression::IntegerString(_)
					| Expression::Number
					| Expression::Float32
					| Expression::Integer(_) => results.push(true),
					_ => results.push(false),
				},
				Step::Apply(index) => {
					let def = &self.types.definitions[index];
					let args = results.split_off(results.len() - def.type_params().len());
					let application = (index, args);
					if let Some(result) = self.applications.get(&application) {
						results.push(*result);
					} else {
						let bindings = def
							.type_params()
							.iter()
							.map(String::as_str)
							.zip(application.1.iter().copied())
							.collect();
						scopes.push(RecordKeyScope {
							application,
							bindings,
						});
						stack.push(Step::Finish);
						stack.push(Step::Check(def.type_ref()));
					}
				}
				Step::Finish => {
					self.applications
						.insert(scopes.pop().unwrap().application, *results.last().unwrap());
				}
				Step::All(len) | Step::Any(len) => {
					let start = results.len() - len;
					let valid = if matches!(step, Step::All(_)) {
						results[start..].iter().all(|value| *value)
					} else {
						results[start..].iter().any(|value| *value)
					};
					results.truncate(start);
					results.push(valid);
				}
			}
		}
		Ok(results[0])
	}
}
