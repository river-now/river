//! The declaration contract: what `vorma-build` reads from the application's
//! declarations via [`crate::App::export_contract`],
//! [`crate::App::export_contract_json`], or
//! [`crate::App::export_contract_to_file`].
//!
//! The declarations hash identifies the declarations that the contract
//! describes. The build records it in the build directory, and
//! [`crate::App::load`] compares it with the hash of its own declarations.

use std::fmt;
use std::path::Path;

use primitives_rs::tsgen::declarations::SharedTypeNameConflict;
use primitives_rs::tsgen::render::{render_exported_type_def, render_type_ref};
use primitives_rs::tsgen::{ModuleError, PhaseNaming, TypeModule, TypeRef, TypeRegistry};
use vorma_contract::contract::{
	ApiEndpointContract, CONTRACT_FORMAT_VERSION, ClientViewContract, DeclarationContract,
	DeclarationContractBody, DeclarationContractFile, NotFoundViewContract,
	ServerViewLoaderContract, TransitionMode, TypeDeclarationContract, TypeTextContract,
	TypesContract,
};

use crate::declarations::{
	ApiEndpoint, ApiEndpointInputKind, ApiEndpointKind, HandlerTypeRefs, ImmediatePackDeclaration,
	NotFoundView, NotFoundViewKind, View, ViewDeclarationKind,
};
use crate::plan::validate_packs;
use crate::search::SearchShape;

/// The declarations as the build reads them.
pub(crate) struct DeclarationDescription {
	/// Typed contract document carrying the computed declarations hash.
	pub(crate) contract_file: DeclarationContractFile,
}

impl DeclarationDescription {
	pub(crate) fn declarations_hash(&self) -> &str {
		&self.contract_file.declarations_hash
	}

	pub(crate) fn into_declarations_hash(self) -> String {
		self.contract_file.declarations_hash
	}

	pub(crate) fn into_build_contract(self) -> DeclarationContract {
		self.contract_file
	}

	pub(crate) fn to_json_string(&self) -> String {
		serde_json::to_string(&self.contract_file).expect("the declaration contract serializes")
	}
}

/// The hash of the contract's canonical form: its JSON without the
/// `location` fields, which hold source locations, and with all object keys
/// sorted lexicographically regardless of whether `serde_json/preserve_order`
/// is unified elsewhere in the workspace.
fn compute_declarations_hash(contract: &DeclarationContractBody) -> String {
	let mut canonical = serde_json::to_value(contract.without_locations())
		.expect("the declaration contract serializes");
	canonical.sort_all_objects();
	let text = serde_json::to_vec(&canonical).expect("the canonical contract serializes");
	blake3::hash(&text).to_hex().to_string()
}

/// The declarations cannot form a contract.
#[derive(Debug)]
pub(crate) struct ContractError {
	problems: Vec<String>,
}

impl ContractError {
	pub(crate) fn problems(&self) -> &[String] {
		&self.problems
	}
}

impl fmt::Display for ContractError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str("the Vorma app's declarations cannot be described to the build:")?;
		for problem in &self.problems {
			write!(formatter, "\n- {problem}")?;
		}
		Ok(())
	}
}

impl std::error::Error for ContractError {}

struct PendingTypeRefs {
	input: Option<TypeRef>,
	output: Option<TypeRef>,
	error: Option<TypeRef>,
}

struct TypeCollector {
	registry: TypeRegistry,
	problems: Vec<String>,
}

impl TypeCollector {
	/// Collects one handler's raw `TypeRef`s into the registry before module-wide
	/// name disambiguation runs.
	fn collect(
		&mut self,
		location: &str,
		collect_types_fn: fn(&mut TypeRegistry) -> primitives_rs::tsgen::Result<HandlerTypeRefs>,
	) -> PendingTypeRefs {
		let refs = match collect_types_fn(&mut self.registry) {
			Ok(refs) => refs,
			Err(error) => {
				self.problems.push(format!("{location}: {error}"));
				return PendingTypeRefs {
					input: None,
					output: None,
					error: None,
				};
			}
		};
		// `NoDeclaredError` renders as `never`, which declares no error.
		let error = match refs.errors {
			TypeRef::Union(members) if members.is_empty() => None,
			errors => Some(errors),
		};
		PendingTypeRefs {
			input: refs.input,
			output: refs.output,
			error,
		}
	}

	fn collect_client_only_search(
		&mut self,
		location: &str,
		spec: crate::declarations::ClientOnlySearchSpec,
	) -> (Option<SearchShape>, Option<TypeRef>) {
		let shape = (spec.derive_search_shape_fn)()
			.map_err(|error| {
				self.problems
					.push(format!("{location}: its client-only search input {error}"));
			})
			.ok();
		let type_ref = (spec.collect_type_fn)(&mut self.registry)
			.map_err(|error| {
				self.problems
					.push(format!("{location}: its client-only search type {error}"));
			})
			.ok();
		(shape, type_ref)
	}

	/// Builds the disambiguated `TypeModule`, renders every declaration, and
	/// provides the resolved module for rendering handler type references.
	fn into_module_and_declarations(
		mut self,
	) -> Result<(TypeModule, Vec<TypeDeclarationContract>), ContractError> {
		let module = match TypeModule::new(self.registry, PhaseNaming::SharedDisambiguated) {
			Ok(module) => module,
			Err(ModuleError::SharedName { name, keys, reason }) => {
				self.problems.push(describe_conflict(&name, &keys, reason));
				return Err(ContractError {
					problems: self.problems,
				});
			}
			Err(error) => {
				self.problems.push(error.to_string());
				return Err(ContractError {
					problems: self.problems,
				});
			}
		};
		let mut declarations = Vec::new();
		for def in module.type_defs() {
			let mut declaration = String::new();
			match render_exported_type_def(def, &mut declaration) {
				Ok(()) => declarations.push(TypeDeclarationContract {
					name: def.name().to_owned(),
					references: def.type_ref().referenced_names(),
					declaration,
				}),
				Err(error) => self
					.problems
					.push(format!("the type {}: {error}", def.name())),
			}
		}
		if self.problems.is_empty() {
			Ok((module, declarations))
		} else {
			Err(ContractError {
				problems: self.problems,
			})
		}
	}
}

fn render_optional_type(
	module: &TypeModule,
	location: &str,
	type_ref: Option<TypeRef>,
	role: &str,
	problems: &mut Vec<String>,
) -> Option<TypeTextContract> {
	let type_ref = type_ref?;
	let resolved = match module.resolve_type_ref(&type_ref) {
		Ok(resolved) => resolved,
		Err(error) => {
			problems.push(format!("{location}: its {role} type {error}"));
			return None;
		}
	};
	match render_type_ref(&resolved) {
		Ok(text) => {
			let references = resolved.referenced_names();
			Some(TypeTextContract { text, references })
		}
		Err(error) => {
			problems.push(format!("{location}: its {role} type {error}"));
			None
		}
	}
}

fn render_pending_types(
	module: &TypeModule,
	location: &str,
	pending: PendingTypeRefs,
	problems: &mut Vec<String>,
) -> TypesContract {
	TypesContract {
		input: render_optional_type(module, location, pending.input, "input", problems),
		output: render_optional_type(module, location, pending.output, "output", problems),
		error: render_optional_type(module, location, pending.error, "declared error", problems),
	}
}

/// The problem, with its fix, of the definitions that export `name`. `keys`
/// are the definitions' keys. A derived type's key is its module path, its
/// name, and its phase, so the keys name the types' modules.
fn describe_conflict(name: &str, keys: &[String], conflict: SharedTypeNameConflict) -> String {
	let keys = keys.join(", ");
	match conflict {
		SharedTypeNameConflict::UnrelatedTypes => format!(
			"more than one Rust type in the contract is named {name} (definition keys {keys}); rename one of them"
		),
		SharedTypeNameConflict::FieldOptionalOnlyInSerializePhase { field_name } => format!(
			"the Rust type {name} (definition keys {keys}) can omit its field {field_name} as output but requires it as input; add #[serde(default)] to the field"
		),
		SharedTypeNameConflict::DivergentPhaseShape { member_name } => {
			let location = match member_name {
				Some(member_name) => format!(" at its field {member_name}"),
				None => String::new(),
			};
			format!(
				"the Rust type {name} (definition keys {keys}) has a different shape as input than as output{location}; declare separate input and output types"
			)
		}
	}
}

/// Describes the declarations as the build reads them, with their hash. The
/// declaration read and [`crate::App::load`] both call it, so the hash that
/// the build records and the hash that `load` compares come from one
/// computation.
pub(crate) fn describe<State>(
	views: &[View<State>],
	not_found_view: Option<&NotFoundView<State>>,
	endpoints: &[ApiEndpoint<State>],
	immediate_packs: &[ImmediatePackDeclaration],
	theme_enabled: bool,
) -> Result<DeclarationDescription, ContractError> {
	let mut collector = TypeCollector {
		registry: TypeRegistry::default(),
		problems: Vec::new(),
	};
	let packs = validate_packs(
		views,
		endpoints,
		immediate_packs,
		None,
		None,
		&mut collector.problems,
	);
	struct PendingServerViewLoader {
		location: String,
		pattern: &'static str,
		client_view_file: Option<String>,
		transition_mode: TransitionMode,
		search_shape: Option<SearchShape>,
		client_only_search_shape: Option<SearchShape>,
		client_only_search_type: Option<TypeRef>,
		types: PendingTypeRefs,
	}
	struct PendingClientView {
		location: String,
		pattern: &'static str,
		client_view_file: String,
		transition_mode: TransitionMode,
		client_only_search_shape: Option<SearchShape>,
		client_only_search_type: Option<TypeRef>,
	}
	struct PendingNotFoundView {
		location: String,
		client_view_file: Option<String>,
		types: Option<PendingTypeRefs>,
	}
	struct PendingApiEndpoint {
		location: String,
		api_endpoint_kind: ApiEndpointKind,
		method: String,
		pattern: &'static str,
		api_endpoint_input_kind: ApiEndpointInputKind,
		search_shape: Option<SearchShape>,
		types: PendingTypeRefs,
	}

	let describe_file = |file: &Path| file.to_string_lossy().replace('\\', "/");
	let validate_client_view_file =
		|problems: &mut Vec<String>, location: &str, kind_label: &str, file: &str| {
			if file.is_empty() {
				problems.push(format!(
					"{location}: {kind_label} must specify a non-empty client view file"
				));
				false
			} else {
				true
			}
		};
	let mut error_views = std::collections::BTreeMap::new();
	for (pattern, file) in views
		.iter()
		.map(|view| (view.pattern, &view.error_view_file))
		.chain(not_found_view.iter().map(|view| {
			(
				vorma_contract::contract::NOT_FOUND_VIEW_PATTERN,
				&view.error_view_file,
			)
		})) {
		if let Some(path) = file {
			let file = describe_file(path);
			if validate_client_view_file(&mut collector.problems, pattern, "error view", &file) {
				error_views.insert(pattern.to_owned(), file);
			}
		}
	}
	let mut pending_server_loaders = Vec::with_capacity(views.len());
	let mut pending_client_views = Vec::new();
	for view in views {
		let location = view.describe();
		let (client_only_search_shape, client_only_search_type) = match view.client_only_search {
			Some(spec) => collector.collect_client_only_search(&location, spec),
			None => (None, None),
		};
		match &view.kind {
			ViewDeclarationKind::ServerLoader {
				server,
				client_view_file,
			} => {
				let client_view_file = client_view_file.as_deref().map(describe_file);
				if let Some(file) = client_view_file.as_deref()
					&& !validate_client_view_file(
						&mut collector.problems,
						&location,
						"a view declaration with a client view",
						file,
					) {
					continue;
				}
				let search_shape = (server.derive_search_shape_fn)().unwrap_or_else(|error| {
					collector
						.problems
						.push(format!("{location}: its search input {error}"));
					None
				});
				let types = collector.collect(&location, server.collect_types_fn);
				pending_server_loaders.push(PendingServerViewLoader {
					location,
					pattern: view.pattern,
					client_view_file,
					transition_mode: view.transition_mode,
					search_shape,
					client_only_search_shape,
					client_only_search_type,
					types,
				});
			}
			ViewDeclarationKind::ClientOnly(file) => {
				let client_view_file = describe_file(file);
				if !validate_client_view_file(
					&mut collector.problems,
					&location,
					"a client-only view declaration",
					&client_view_file,
				) {
					continue;
				}
				pending_client_views.push(PendingClientView {
					location,
					pattern: view.pattern,
					client_view_file,
					transition_mode: view.transition_mode,
					client_only_search_shape,
					client_only_search_type,
				});
			}
		}
	}
	let pending_not_found_view = not_found_view.and_then(|view| {
		let location = view.describe();
		match &view.kind {
			NotFoundViewKind::ServerLoader {
				server,
				client_view_file,
			} => {
				let client_view_file = client_view_file.as_deref().map(describe_file);
				if let Some(file) = client_view_file.as_deref()
					&& !validate_client_view_file(
						&mut collector.problems,
						&location,
						"a not-found view declaration with a client view",
						file,
					) {
					return None;
				}
				let types = collector.collect(&location, server.collect_types_fn);
				Some(PendingNotFoundView {
					location,
					client_view_file,
					types: Some(types),
				})
			}
			NotFoundViewKind::ClientOnly(file) => {
				let client_view_file = describe_file(file);
				if !validate_client_view_file(
					&mut collector.problems,
					&location,
					"a client-only not-found view declaration",
					&client_view_file,
				) {
					return None;
				}
				Some(PendingNotFoundView {
					location,
					client_view_file: Some(client_view_file),
					types: None,
				})
			}
		}
	});
	let mut pending_endpoints = Vec::with_capacity(endpoints.len());
	for endpoint in endpoints {
		let location = endpoint.describe();
		let input_kind = match (endpoint.determine_input_kind_fn)(&endpoint.method) {
			Ok(input_kind) => input_kind,
			Err(problem) => {
				collector.problems.push(format!("{location}: {problem}"));
				continue;
			}
		};
		let search_shape = if input_kind == ApiEndpointInputKind::Search {
			(endpoint.derive_search_shape_fn)()
				.map_err(|error| {
					collector
						.problems
						.push(format!("{location}: its search input {error}"))
				})
				.ok()
		} else {
			None
		};
		let types = collector.collect(&location, endpoint.collect_types_fn);
		pending_endpoints.push(PendingApiEndpoint {
			location,
			api_endpoint_kind: endpoint.kind,
			method: endpoint.method.as_str().to_owned(),
			pattern: endpoint.pattern,
			api_endpoint_input_kind: input_kind,
			search_shape,
			types,
		});
	}
	let (module, type_declarations) = collector.into_module_and_declarations()?;
	let mut render_problems = Vec::new();
	let mut server_view_loaders: Vec<ServerViewLoaderContract> = pending_server_loaders
		.into_iter()
		.map(|pending| {
			let types = render_pending_types(
				&module,
				&pending.location,
				pending.types,
				&mut render_problems,
			);
			let client_only_search_type = render_optional_type(
				&module,
				&pending.location,
				pending.client_only_search_type,
				"client-only search",
				&mut render_problems,
			);
			ServerViewLoaderContract {
				location: Some(pending.location),
				pattern: pending.pattern.to_owned(),
				client_view_file: pending.client_view_file,
				transition_mode: pending.transition_mode,
				search_shape: pending.search_shape,
				client_only_search_shape: pending.client_only_search_shape,
				client_only_search_type,
				types,
			}
		})
		.collect();
	let mut client_views: Vec<ClientViewContract> = pending_client_views
		.into_iter()
		.map(|pending| {
			let client_only_search_type = render_optional_type(
				&module,
				&pending.location,
				pending.client_only_search_type,
				"client-only search",
				&mut render_problems,
			);
			ClientViewContract {
				location: Some(pending.location),
				pattern: pending.pattern.to_owned(),
				client_view_file: pending.client_view_file,
				transition_mode: pending.transition_mode,
				client_only_search_shape: pending.client_only_search_shape,
				client_only_search_type,
			}
		})
		.collect();
	let not_found_view = pending_not_found_view.map(|pending| {
		let types = pending.types.map(|types| {
			render_pending_types(&module, &pending.location, types, &mut render_problems)
		});
		Box::new(NotFoundViewContract {
			location: Some(pending.location),
			client_view_file: pending.client_view_file,
			types,
		})
	});
	let mut api_endpoints: Vec<ApiEndpointContract> = pending_endpoints
		.into_iter()
		.map(|pending| {
			let types = render_pending_types(
				&module,
				&pending.location,
				pending.types,
				&mut render_problems,
			);
			ApiEndpointContract {
				location: Some(pending.location),
				api_endpoint_kind: pending.api_endpoint_kind,
				method: pending.method,
				pattern: pending.pattern.to_owned(),
				api_endpoint_input_kind: pending.api_endpoint_input_kind,
				search_shape: pending.search_shape,
				types,
			}
		})
		.collect();
	if !render_problems.is_empty() {
		return Err(ContractError {
			problems: render_problems,
		});
	}
	server_view_loaders.sort_by(|left, right| left.pattern.cmp(&right.pattern));
	client_views.sort_by(|left, right| left.pattern.cmp(&right.pattern));
	api_endpoints.sort_by(|left, right| {
		(left.method.as_str(), left.pattern.as_str())
			.cmp(&(right.method.as_str(), right.pattern.as_str()))
	});
	let contract = DeclarationContractBody {
		theme_enabled,
		format_version: CONTRACT_FORMAT_VERSION,
		type_declarations,
		server_view_loaders,
		client_views,
		error_views,
		not_found_view,
		immediate_packs: packs,
		api_endpoints,
	};
	let declarations_hash = compute_declarations_hash(&contract);
	Ok(DeclarationDescription {
		contract_file: DeclarationContractFile {
			declarations_hash,
			contract,
		},
	})
}

/// Atomically writes serialized declaration contract JSON to `path`.
pub(crate) fn write_contract_file(path: &Path, contract_json: &str) -> Result<(), String> {
	use primitives_rs::fs::{Dir, Durability, Permissions, RelativePath, WriteMode, WriteOptions};
	let parent = path
		.parent()
		.filter(|path| !path.as_os_str().is_empty())
		.unwrap_or(Path::new("."));
	let name = path
		.file_name()
		.ok_or_else(|| format!("contract destination must name a file: {}", path.display()))?;
	Dir::open(parent)
		.and_then(|dir| {
			dir.write_file_atomically(
				&RelativePath::new(name).map_err(std::io::Error::other)?,
				contract_json.as_bytes(),
				WriteOptions {
					permissions: Permissions::PlatformDefault,
					mode: WriteMode::IfChanged,
					durability: Durability::None,
				},
			)
			.map_err(std::io::Error::other)
		})
		.map_err(|error| {
			format!(
				"Vorma could not write its declaration contract to {}: {error}",
				path.display()
			)
		})?;
	Ok(())
}
