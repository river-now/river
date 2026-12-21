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

use primitives_rs::tsgen::{PhaseNaming, TypeDef, TypeModule, TypeRef, TypeRegistry};
use vorma_contract::contract::{
	ApiEndpointContract, CONTRACT_FORMAT_VERSION, ClientViewContract, DeclarationContract,
	DeclarationContractBody, DeclarationContractFile, NotFoundViewContract,
	ServerViewLoaderContract, TransitionMode, TypeDeclarationContract, TypeExpressionContract,
	TypesContract,
};

use crate::declarations::{
	ApiEndpoint, ApiEndpointInputKind, ApiEndpointKind, HandlerTypeRefs, ImmediatePackDeclaration,
	NotFoundView, NotFoundViewKind, RedirectVersion, View, ViewDeclarationKind,
};
use crate::plan::validate_packs;
use crate::search::SearchShape;

/// The declarations as the build reads them.
pub(crate) struct DeclarationDescription {
	/// Typed contract document carrying the computed declarations hash.
	pub(crate) contract_file: DeclarationContractFile,
	pub(crate) client_contract: vorma_contract::contract::ClientContract,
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

/// The declarations cannot form a contract.
#[derive(Debug)]
pub(crate) enum ContractError {
	Declarations(Vec<String>),
	Transport(String),
}

impl ContractError {
	pub(crate) fn problems(&self) -> &[String] {
		match self {
			Self::Declarations(problems) => problems,
			Self::Transport(problem) => std::slice::from_ref(problem),
		}
	}
}

impl fmt::Display for ContractError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str("the Vorma app's declarations cannot be described to the build:")?;
		for problem in self.problems() {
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

	/// Preserve exact input and output definitions, including field presence.
	fn into_module_and_declarations(
		mut self,
	) -> Result<(TypeModule, Vec<TypeDeclarationContract>), ContractError> {
		let module =
			TypeModule::new(self.registry, PhaseNaming::ExactDisambiguated).map_err(|error| {
				self.problems.push(error.to_string());
				ContractError::Declarations(std::mem::take(&mut self.problems))
			})?;
		if !self.problems.is_empty() {
			return Err(ContractError::Declarations(self.problems));
		}
		let declarations = module.type_defs().iter().map(TypeDef::exported).collect();
		Ok((module, declarations))
	}
}

fn resolve_optional_type(
	module: &TypeModule,
	location: &str,
	type_ref: Option<TypeRef>,
	role: &str,
	problems: &mut Vec<String>,
) -> Option<TypeExpressionContract> {
	let type_ref = type_ref?;
	let resolved = match module.resolve_type_ref(&type_ref) {
		Ok(resolved) => resolved,
		Err(error) => {
			problems.push(format!("{location}: its {role} type {error}"));
			return None;
		}
	};
	Some(resolved.exported())
}

fn resolve_pending_types(
	module: &TypeModule,
	location: &str,
	pending: PendingTypeRefs,
	problems: &mut Vec<String>,
) -> TypesContract {
	TypesContract {
		input: resolve_optional_type(module, location, pending.input, "input", problems),
		output: resolve_optional_type(module, location, pending.output, "output", problems),
		error: resolve_optional_type(module, location, pending.error, "declared error", problems),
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
	public_assets: &[crate::PublicAsset],
	task_middlewares: &[crate::TaskMiddleware<State>],
) -> Result<DeclarationDescription, ContractError> {
	let contract = describe_body(
		views,
		not_found_view,
		endpoints,
		immediate_packs,
		theme_enabled,
		public_assets,
		task_middlewares,
	)?;
	let compute_versions = |body: &DeclarationContractBody| {
		body.client_contract().map_err(|error| match error {
			vorma_contract::ClientContractError::Transport(message) => {
				ContractError::Transport(message)
			}
			vorma_contract::ClientContractError::Type(message) => {
				ContractError::Declarations(vec![message])
			}
		})
	};
	let mut client_contract = compute_versions(&contract)?;
	for primary in endpoints
		.iter()
		.filter(|endpoint| !endpoint.additional.is_empty())
	{
		let operation = format!("{} {}", primary.method, primary.pattern);
		let mut seen =
			std::collections::HashSet::from([&client_contract.endpoint_versions[&operation]]);
		// Only form decoders accept form limits. Compare every form variant,
		// even when the primary reads a different encoding.
		let mut form_limits = primary.form_input_limits.as_ref();
		for (version, implementation) in &primary.additional {
			let invalid = |message: &str| {
				ContractError::Declarations(vec![format!(
					"{} additional contract for {operation}: {message}",
					implementation.describe()
				)])
			};
			if !seen.insert(version) {
				return Err(invalid("duplicate version"));
			}
			if !implementation.additional.is_empty() {
				return Err(invalid("register every version on the primary endpoint"));
			}
			if primary.method != implementation.method
				|| primary.pattern != implementation.pattern
				|| primary.kind != implementation.kind
			{
				return Err(invalid(
					"the method, pattern and query or mutation kind must agree",
				));
			}
			if !primary.access().same_policy(implementation.access()) {
				return Err(invalid("all versions must require the same access policy"));
			}
			if primary.request_policy != implementation.request_policy
				|| primary.dangerous_allow_cross_origin
					!= implementation.dangerous_allow_cross_origin
				|| primary.max_request_body_size != implementation.max_request_body_size
			{
				return Err(invalid(
					"all versions must share request, origin and size policies",
				));
			}
			if let Some(limits) = &implementation.form_input_limits {
				if form_limits.is_some_and(|required| required != limits) {
					return Err(invalid("all form versions must share form limits"));
				}
				form_limits = Some(limits);
			}
			#[cfg(feature = "coherence")]
			if primary.tracked != implementation.tracked {
				return Err(invalid("all versions must share the tracking policy"));
			}
			// Isolate each implementation's type namespace. Recompute with
			// the actual request policy, including partial route overlaps.
			let mut variant = describe_body(
				&[],
				None,
				std::slice::from_ref(implementation),
				&[],
				false,
				&[],
				&[],
			)?;
			variant.middleware.clone_from(&contract.middleware);
			let resolved = compute_versions(&variant)?;
			if resolved.endpoint_versions[&operation] != *version {
				return Err(invalid(
					"the frozen version does not match this implementation and its current request policy",
				));
			}
			for (reply, shape) in resolved.reply_shapes {
				if let Some(previous) = client_contract.reply_shapes.insert(reply, shape.clone())
					&& previous != shape
				{
					return Err(invalid(
						"the shared reply contract has inconsistent transports, output or declared errors",
					));
				}
			}
		}
	}
	validate_redirects(endpoints, &client_contract)?;
	let declarations_hash = contract.declarations_hash();
	Ok(DeclarationDescription {
		client_contract,
		contract_file: DeclarationContractFile {
			declarations_hash,
			contract,
		},
	})
}

/// A source's exported contract names the permitted GET patterns and shared
/// result. Only the server needs to know which implementation answers each
/// pattern. A change to the target's input need not invalidate the source.
fn validate_redirects<State>(
	endpoints: &[ApiEndpoint<State>],
	resolved: &vorma_contract::contract::ClientContract,
) -> Result<(), ContractError> {
	let mut sources = endpoints
		.iter()
		.flat_map(|endpoint| {
			std::iter::once(endpoint).chain(endpoint.additional.iter().map(|(_, variant)| variant))
		})
		.filter(|source| !source.redirects.is_empty())
		.peekable();
	if sources.peek().is_none() {
		return Ok(());
	}
	let queries = endpoints
		.iter()
		.filter(|endpoint| {
			endpoint.method == http::Method::GET && endpoint.kind == ApiEndpointKind::Query
		})
		.map(|endpoint| (endpoint.pattern, endpoint))
		.collect::<std::collections::HashMap<_, _>>();
	for source in sources {
		for (pattern, version) in &source.redirects {
			let invalid = |message: &str| {
				ContractError::Declarations(vec![format!(
					"{} typed redirect to GET {pattern}: {message}",
					source.describe()
				)])
			};
			let primary = queries
				.get(pattern)
				.copied()
				.ok_or_else(|| invalid("no such query"))?;
			let destination = match version {
				RedirectVersion::Primary => primary,
				RedirectVersion::Exact(digest)
					if resolved.endpoint_versions[&format!("{} {pattern}", http::Method::GET)]
						== *digest =>
				{
					primary
				}
				RedirectVersion::Exact(digest) => primary
					.additional
					.iter()
					.find_map(|(frozen, variant)| (frozen == digest).then_some(variant))
					.ok_or_else(|| invalid("the selected query version is not served"))?,
			};
			if source.reply_contract.is_none()
				|| source.reply_contract != destination.reply_contract
			{
				return Err(invalid(
					"both endpoints must declare the same reply contract",
				));
			}
			if source.request_policy.cache == crate::ResponseCachePolicy::PublicReuse
				&& destination.request_policy.cache == crate::ResponseCachePolicy::NoStore
			{
				return Err(invalid(
					"a reusable response cannot depend on a no-store query",
				));
			}
		}
	}
	Ok(())
}

fn describe_body<State>(
	views: &[View<State>],
	not_found_view: Option<&NotFoundView<State>>,
	endpoints: &[ApiEndpoint<State>],
	immediate_packs: &[ImmediatePackDeclaration],
	theme_enabled: bool,
	public_assets: &[crate::PublicAsset],
	task_middlewares: &[crate::TaskMiddleware<State>],
) -> Result<DeclarationContractBody, ContractError> {
	let mut collector = TypeCollector {
		registry: TypeRegistry::default(),
		problems: Vec::new(),
	};
	let mut required_public_assets = std::collections::BTreeMap::new();
	for asset in public_assets {
		if let Some(other) =
			required_public_assets.insert(asset.name().to_owned(), asset.digest.to_owned())
			&& other != asset.digest
		{
			collector.problems.push(format!(
				"Rust public asset {:?} has conflicting contents across declarations",
				asset.name()
			));
		}
	}
	let middleware = if task_middlewares.is_empty() {
		Vec::new()
	} else {
		let registered_views = views
			.iter()
			.filter_map(|view| vorma_contract::compile_view_pattern(view.pattern).ok())
			.collect::<Vec<_>>();
		let registered_endpoints = endpoints
			.iter()
			.filter_map(|endpoint| {
				vorma_contract::compile_api_pattern(endpoint.pattern)
					.ok()
					.map(|pattern| (endpoint.method.as_str(), pattern))
			})
			.collect::<Vec<_>>();
		crate::plan::compile_middlewares(
			task_middlewares,
			&vorma_contract::middleware::MiddlewareTargets {
				views: registered_views
					.iter()
					.map(|pattern| pattern.as_pattern())
					.collect(),
				endpoints: registered_endpoints
					.iter()
					.map(|(method, pattern)| (*method, pattern.as_pattern()))
					.collect(),
				has_not_found_view: not_found_view.is_some(),
			},
			&mut collector.problems,
		)
	};
	let packs = validate_packs(
		views,
		endpoints,
		immediate_packs,
		&middleware,
		None,
		None,
		&mut collector.problems,
	);
	struct PendingServerViewLoader {
		requires_server_read: bool,
		reject_unknown_search_params: bool,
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
		reject_unknown_search_params: bool,
		location: String,
		pattern: &'static str,
		client_view_file: String,
		transition_mode: TransitionMode,
		client_only_search_shape: Option<SearchShape>,
		client_only_search_type: Option<TypeRef>,
	}
	struct PendingNotFoundView {
		requires_server_read: bool,
		location: String,
		client_view_file: Option<String>,
		types: Option<PendingTypeRefs>,
	}
	struct PendingApiEndpoint {
		semantic_revision: Option<std::num::NonZeroU64>,
		reply_contract: Option<crate::ApiReplyContract>,
		redirect_patterns: Vec<String>,
		request_policy: crate::EndpointRequestPolicy,
		reject_unknown_search_params: bool,
		location: String,
		api_endpoint_kind: ApiEndpointKind,
		api_endpoint_response_kind: vorma_contract::contract::ApiEndpointResponseKind,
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
					requires_server_read: server.rule.cache == crate::ResponseCachePolicy::NoStore,
					reject_unknown_search_params: view.reject_unknown_search_params,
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
					reject_unknown_search_params: view.reject_unknown_search_params,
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
					requires_server_read: server.rule.cache == crate::ResponseCachePolicy::NoStore,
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
					requires_server_read: false,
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
		let mut redirect_patterns = endpoint
			.redirects
			.iter()
			.map(|(pattern, _)| (*pattern).to_owned())
			.collect::<Vec<_>>();
		redirect_patterns.sort_unstable();
		pending_endpoints.push(PendingApiEndpoint {
			semantic_revision: endpoint.semantic_revision,
			reply_contract: endpoint.reply_contract.clone(),
			redirect_patterns,
			request_policy: endpoint.request_policy,
			reject_unknown_search_params: endpoint.reject_unknown_search_params,
			location,
			api_endpoint_kind: endpoint.kind,
			api_endpoint_response_kind: endpoint.types.response_kind,
			method: endpoint.method.as_str().to_owned(),
			pattern: endpoint.pattern,
			api_endpoint_input_kind: input_kind,
			search_shape,
			types,
		});
	}
	let (module, type_declarations) = collector.into_module_and_declarations()?;
	let mut resolution_problems = Vec::new();
	let mut server_view_loaders: Vec<ServerViewLoaderContract> = pending_server_loaders
		.into_iter()
		.map(|pending| {
			let types = resolve_pending_types(
				&module,
				&pending.location,
				pending.types,
				&mut resolution_problems,
			);
			let client_only_search_type = resolve_optional_type(
				&module,
				&pending.location,
				pending.client_only_search_type,
				"client-only search",
				&mut resolution_problems,
			);
			ServerViewLoaderContract {
				requires_server_read: pending.requires_server_read,
				reject_unknown_search_params: pending.reject_unknown_search_params,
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
			let client_only_search_type = resolve_optional_type(
				&module,
				&pending.location,
				pending.client_only_search_type,
				"client-only search",
				&mut resolution_problems,
			);
			ClientViewContract {
				reject_unknown_search_params: pending.reject_unknown_search_params,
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
			resolve_pending_types(&module, &pending.location, types, &mut resolution_problems)
		});
		Box::new(NotFoundViewContract {
			requires_server_read: pending.requires_server_read,
			location: Some(pending.location),
			client_view_file: pending.client_view_file,
			types,
		})
	});
	let mut api_endpoints: Vec<ApiEndpointContract> = pending_endpoints
		.into_iter()
		.map(|pending| {
			let types = resolve_pending_types(
				&module,
				&pending.location,
				pending.types,
				&mut resolution_problems,
			);
			ApiEndpointContract {
				semantic_revision: pending.semantic_revision,
				reply_contract: pending.reply_contract,
				redirect_patterns: pending.redirect_patterns,
				request_policy: pending.request_policy,
				reject_unknown_search_params: pending.reject_unknown_search_params,
				location: Some(pending.location),
				api_endpoint_kind: pending.api_endpoint_kind,
				api_endpoint_response_kind: pending.api_endpoint_response_kind,
				method: pending.method,
				pattern: pending.pattern.to_owned(),
				api_endpoint_input_kind: pending.api_endpoint_input_kind,
				search_shape: pending.search_shape,
				types,
			}
		})
		.collect();
	if !resolution_problems.is_empty() {
		return Err(ContractError::Declarations(resolution_problems));
	}
	server_view_loaders.sort_by(|left, right| left.pattern.cmp(&right.pattern));
	client_views.sort_by(|left, right| left.pattern.cmp(&right.pattern));
	api_endpoints.sort_by(|left, right| {
		(left.method.as_str(), left.pattern.as_str())
			.cmp(&(right.method.as_str(), right.pattern.as_str()))
	});
	Ok(DeclarationContractBody {
		middleware: task_middlewares
			.iter()
			.map(crate::TaskMiddleware::filter_contract)
			.collect(),
		required_public_assets,
		theme_enabled,
		format_version: CONTRACT_FORMAT_VERSION,
		type_declarations,
		server_view_loaders,
		client_views,
		error_views,
		not_found_view,
		immediate_packs: packs,
		api_endpoints,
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
