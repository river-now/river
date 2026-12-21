//! Generation and atomic publication of `vorma.gen.app.ts`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf, Prefix};

use oxc_allocator::Allocator;
use oxc_ast::ast::{Program, Statement};
use oxc_parser::Parser;
use oxc_span::SourceType;
use primitives_rs::fs::{Dir, Durability, Permissions, RelativePath, WriteMode, WriteOptions};
use primitives_rs::path_matcher::{NestedMatcher, Segment};
use primitives_rs::processes::local_locks::DirLock;
use vorma_contract::compile_view_pattern;
use vorma_contract::search::SearchShape;

use crate::contract::{
	ASSET_MODULE_FILE_NAME, ApiEndpointInputKind, CHECK_MODULE_FILE_NAME,
	CLIENT_DEFINITION_SERVICES_PROP_NAME, CLIENT_DEFINITION_TYPE_NAME, CLIENT_FACTORY_EXPORT_NAME,
	CLIENT_INTERNAL_MODULE_SPECIFIER, CLIENT_MODULE_FILE_NAME, CORE_BINDINGS, CORE_OPERATIONS,
	CUSTOM_BINDINGS, DEFAULT_EXPORT_NAME, EFFECT_UI_BINDINGS, EFFECT_UI_OPERATIONS,
	ENDPOINT_BINDING_EXPORT_NAME, GENERATED_ASSET_PREFIX, GENERATED_SOURCE_HEADER,
	GENERATED_TYPES_MODULE_SPECIFIER, NOT_FOUND_VIEW_PATTERN, REACT_BINDINGS, REACT_OPERATIONS,
	TRANSITION_MODE_BLOCKING, TRANSITION_MODE_IMMEDIATE, TransitionMode,
	VIEW_CLIENT_LOADER_PROP_NAME,
};
use crate::declaration_contract::{
	ClientViewContract, DeclarationContractFile, ServerViewLoaderContract, TypeExpressionContract,
};
use crate::error::BuildError;
use crate::public_assets::StaticPublicAssetProjection;
use std::io::Read;

const GEN_CLIENT_DEFINITION: &str = "$VormaClientDefinition";
const GEN_CLIENT_ENTRY: &str = "$ClientEntry";
const GEN_CLIENT_SERVICES: &str = "$ClientServices";
const GEN_CLIENT_LOADER: &str = "$ClientLoader";
const GEN_CHECK_VIEW: &str = "$CheckView";
const GEN_EXPECTED_ASSETS: &str = "$ExpectedAssets";
const GEN_CHECK_ASSETS: &str = "$CheckAssets";
const GEN_VIEWS: &str = "$Views";
const GEN_PAGES: &str = "$Pages";
const GEN_NOT_FOUND_VIEW: &str = "$NotFoundView";
const GEN_API_ENDPOINTS: &str = "$ApiEndpoints";
const GEN_ASSETS: &str = "$Assets";
const GEN_CLIENT_VIEW_MODULE_PREFIX: &str = "$ClientViewModule";

const RESERVED_GENERATED_IDENTIFIERS: &[&str] = &[
	GEN_VIEWS,
	GEN_PAGES,
	"$Checked",
	GEN_NOT_FOUND_VIEW,
	GEN_API_ENDPOINTS,
	GEN_ASSETS,
];

#[derive(Debug)]
pub(crate) struct GeneratedTypes {
	client: String,
	checks: String,
}

fn declaration_sources(
	definitions: &[&crate::contract::TypeDeclarationContract],
) -> Result<Vec<String>, BuildError> {
	let definitions = definitions
		.iter()
		.map(|def| def.with_public_name_keys())
		.collect::<Vec<_>>();
	primitives_rs::__internal::tsgen::render_resolved_module(&definitions)
		.map_err(|error| BuildError::TsGen(error.to_string()))
}

fn render_field(
	expression: Option<&TypeExpressionContract>,
	missing: &str,
) -> Result<String, BuildError> {
	let Some(expression) = expression else {
		return Ok(missing.to_owned());
	};
	let source = primitives_rs::tsgen::render::render_type_ref(expression)
		.map_err(|error| BuildError::TsGen(error.to_string()))?;
	Ok(indent_multiline(&source, 2))
}

fn render_inputs<'a>(
	items: impl Iterator<Item = &'a TypeExpressionContract>,
) -> Result<String, BuildError> {
	let mut inputs = items.peekable();
	let Some(first) = inputs.next() else {
		return Ok("undefined".to_owned());
	};
	if inputs.peek().is_none() {
		return render_field(Some(first), "undefined");
	}
	let intersection = TypeExpressionContract::Intersection(
		std::iter::once(first).chain(inputs).cloned().collect(),
	);
	render_field(Some(&intersection), "undefined")
}

type Versions = vorma_contract::contract::ClientContract;

fn append_api_endpoints(
	lines: &mut Vec<String>,
	body: &crate::contract::DeclarationContractBody,
	versions: &Versions,
) -> Result<(), BuildError> {
	lines.push(format!("type {GEN_API_ENDPOINTS} = {{"));
	for endpoint in &body.api_endpoints {
		let identity = format!("{} {}", endpoint.method, endpoint.pattern);
		let version = &versions.endpoint_versions[&identity];
		let cache_policy =
			serde_json::to_string(&endpoint.request_policy.cache).expect("cache policy serializes");
		let key = serde_json::to_string(&identity).expect("endpoint key serializes");
		let kind_lit = serde_json::to_string(&endpoint.api_endpoint_kind).expect("kind serializes");
		let response_lit = serde_json::to_string(&endpoint.api_endpoint_response_kind)
			.expect("response kind serializes");
		let input_prop = if endpoint.api_endpoint_input_kind == ApiEndpointInputKind::FormData {
			"formInput"
		} else {
			"input"
		};
		let input_type = render_field(endpoint.types.input.as_ref(), "undefined")?;
		let output_type = render_field(endpoint.types.output.as_ref(), "undefined")?;
		let error_type = render_field(endpoint.types.error.as_ref(), "never")?;

		lines.push(format!("\treadonly {key}: {{"));
		lines.push(format!("\t\treadonly kind: {kind_lit};"));
		lines.push(format!("\t\treadonly apiVersion: \"{version}\";"));
		lines.push(format!("\t\treadonly cachePolicy: {cache_policy};"));
		lines.push(format!("\t\treadonly responseKind: {response_lit};"));
		lines.push(format!("\t\treadonly {input_prop}: {input_type};"));
		lines.push(format!("\t\treadonly output: {output_type};"));
		lines.push(format!("\t\treadonly error: {error_type};"));
		lines.push("\t};".to_owned());
	}
	lines.push("};".to_owned());
	lines.push(String::new());
	Ok(())
}

pub(crate) fn render_api_typescript(
	body: &crate::contract::DeclarationContractBody,
	versions: &Versions,
) -> Result<String, BuildError> {
	let mut lines = vec![
		GENERATED_SOURCE_HEADER.to_owned(),
		"export declare namespace ServerTypes {".to_owned(),
	];
	let declarations = body.reachable_type_declarations(&body.api_type_roots());
	for declaration in &declarations {
		if declaration.name() == GEN_API_ENDPOINTS {
			return Err(BuildError::TsGen(format!(
				"{} conflicts with the API endpoint contract",
				declaration.name()
			)));
		}
	}
	lines.extend(declaration_sources(&declarations)?);
	append_api_endpoints(&mut lines, body, versions)?;
	for line in &mut lines[2..] {
		if !line.is_empty() {
			*line = format!("\t{}", indent_multiline(line, 1));
		}
	}
	lines.push("}".to_owned());
	lines.push(crate::contract::API_BINDINGS.to_owned());
	lines.push(render_endpoint_bindings(
		body,
		versions,
		EndpointModule::StandaloneApi,
	));
	Ok(lines.join("\n"))
}

pub(crate) struct GeneratedTypesInput<'a> {
	pub(crate) contract: &'a DeclarationContractFile,
	pub(crate) client_entry_file: Option<&'a Path>,
	pub(crate) view_files_by_pattern: &'a BTreeMap<String, PathBuf>,
	pub(crate) error_view_files: &'a BTreeMap<String, PathBuf>,
	pub(crate) not_found_view_file: Option<&'a Path>,
	pub(crate) client_module_out_file: &'a Path,
	pub(crate) ui_adapter: crate::UiAdapter,
}

/// Generate the browser bindings and type checks from the server declarations
/// and the resolved client modules.
pub(crate) fn render_generated_types(
	input: GeneratedTypesInput<'_>,
) -> Result<GeneratedTypes, BuildError> {
	let GeneratedTypesInput {
		contract,
		client_entry_file,
		view_files_by_pattern,
		error_view_files,
		not_found_view_file,
		client_module_out_file,
		ui_adapter,
	} = input;
	let body = &contract.contract;
	for decl in &body.type_declarations {
		if is_reserved_generated_identifier(decl.name()) {
			return Err(BuildError::TsGen(format!(
				"the server's TypeScript declaration {} conflicts with an internal identifier in {CLIENT_MODULE_FILE_NAME}; rename the Rust type",
				decl.name()
			)));
		}
	}

	let mut server_loaders_by_pattern: BTreeMap<String, &ServerViewLoaderContract> =
		BTreeMap::new();
	for server_loader in &body.server_view_loaders {
		server_loaders_by_pattern
			.entry(server_loader.pattern.clone())
			.or_insert(server_loader);
	}
	let mut client_views_by_pattern: BTreeMap<String, &ClientViewContract> = BTreeMap::new();
	for client_view in &body.client_views {
		client_views_by_pattern
			.entry(client_view.pattern.clone())
			.or_insert(client_view);
	}

	let mut all_patterns = BTreeSet::new();
	for pattern in server_loaders_by_pattern.keys() {
		all_patterns.insert(pattern.clone());
	}
	for pattern in client_views_by_pattern.keys() {
		all_patterns.insert(pattern.clone());
	}
	for pattern in view_files_by_pattern.keys() {
		all_patterns.insert(pattern.clone());
	}

	struct LinkedView<'a> {
		segments: Vec<Segment>,
		pattern: String,
		server_loader: Option<&'a ServerViewLoaderContract>,
		transition_mode: TransitionMode,
		client_only_search_shape: Option<&'a SearchShape>,
		client_only_search_type: Option<&'a TypeExpressionContract>,
		client_view_file: Option<&'a Path>,
	}

	let mut registrations = Vec::with_capacity(all_patterns.len());
	let mut views: Vec<LinkedView<'_>> = Vec::with_capacity(all_patterns.len());
	for pattern in all_patterns {
		let compiled = compile_view_pattern(&pattern)
			.map_err(|err| BuildError::TsGen(format!("invalid view pattern {pattern:?}: {err}")))?;
		let server_loader = server_loaders_by_pattern.get(&pattern).copied();
		let client_view = client_views_by_pattern.get(&pattern).copied();
		let transition_mode = server_loader
			.map(|l| l.transition_mode)
			.or_else(|| client_view.map(|v| v.transition_mode))
			.unwrap_or(TransitionMode::Blocking);
		let client_only_search_shape = server_loader
			.and_then(|l| l.client_only_search_shape.as_ref())
			.or_else(|| client_view.and_then(|v| v.client_only_search_shape.as_ref()));
		let client_only_search_type = server_loader
			.and_then(|l| l.client_only_search_type.as_ref())
			.or_else(|| client_view.and_then(|v| v.client_only_search_type.as_ref()));
		views.push(LinkedView {
			segments: compiled.as_pattern().segments().to_vec(),
			server_loader,
			transition_mode,
			client_only_search_shape,
			client_only_search_type,
			client_view_file: view_files_by_pattern.get(&pattern).map(PathBuf::as_path),
			pattern,
		});
		registrations.push((compiled, ()));
	}

	let chains = NestedMatcher::new(registrations)
		.map_err(|error| BuildError::TsGen(error.to_string()))?
		.registration_chains();
	// Collect unique view module paths in deterministic sorted order.
	let mut unique_modules: BTreeSet<&Path> = BTreeSet::new();
	for view in &views {
		if let Some(path) = view.client_view_file {
			unique_modules.insert(path);
		}
	}
	if let Some(path) = not_found_view_file {
		unique_modules.insert(path);
	}
	unique_modules.extend(error_view_files.values().map(PathBuf::as_path));
	let module_ids: BTreeMap<&Path, String> = unique_modules
		.iter()
		.enumerate()
		.map(|(index, path)| (*path, format!("{GEN_CLIENT_VIEW_MODULE_PREFIX}{index}")))
		.collect();

	// Collect root type references that appear in rendered contracts.
	let mut root_refs = body.api_type_roots();
	root_refs.extend(body.page_type_roots());
	let selected_declarations = body.reachable_type_declarations(&root_refs);

	if let Some(entry_path) = client_entry_file {
		validate_client_entry_default_export(entry_path, ui_adapter)?;
	}

	let mut lines: Vec<String> = Vec::new();
	lines.push(GENERATED_SOURCE_HEADER.to_owned());
	lines.push(format!(
		r#"/// <reference types="{GENERATED_TYPES_MODULE_SPECIFIER}/ambient" />"#
	));

	lines.push(String::new());

	let mut checks = vec![GENERATED_SOURCE_HEADER.to_owned()];
	if client_entry_file.is_some() {
		checks.push(format!(
			r#"import type {{ VormaApp as $App }} from "./{CLIENT_MODULE_FILE_NAME}";"#
		));
	}
	if !module_ids.is_empty() {
		checks.push(format!(
			r#"import type * as $CoreRuntime from "{CLIENT_INTERNAL_MODULE_SPECIFIER}";"#
		));
	}
	if client_entry_file.is_some() {
		checks.push(format!(
			"import type {{ {CLIENT_DEFINITION_TYPE_NAME} as {GEN_CLIENT_DEFINITION} }} from {};",
			serde_json::to_string(GENERATED_TYPES_MODULE_SPECIFIER).expect("specifier serializes")
		));
	}
	if let Some(entry_path) = client_entry_file {
		let specifier = ModuleImport {
			importer: client_module_out_file,
			target: entry_path,
		}
		.relative_specifier()?;
		checks.push(format!(
			"import type * as {GEN_CLIENT_ENTRY} from {};",
			serde_json::to_string(&specifier).expect("specifier serializes")
		));
	}
	for (path, ident) in &module_ids {
		let specifier = ModuleImport {
			importer: client_module_out_file,
			target: path,
		}
		.relative_specifier()?;
		checks.push(format!(
			"import type {ident} from {};",
			serde_json::to_string(&specifier).expect("specifier serializes")
		));
	}
	checks.push("export {};".to_owned());

	if client_entry_file.is_some() {
		let default_lit =
			serde_json::to_string(DEFAULT_EXPORT_NAME).expect("default literal serializes");
		let services_lit = serde_json::to_string(CLIENT_DEFINITION_SERVICES_PROP_NAME)
			.expect("services property literal serializes");
		checks.push(String::new());
		checks.push(format!("type {GEN_CLIENT_SERVICES}<"));
		checks.push("\tEntry extends {".to_owned());
		checks.push(format!(
			"\t\treadonly {DEFAULT_EXPORT_NAME}: globalThis.Omit<{GEN_CLIENT_DEFINITION}<$App, never, unknown>, {services_lit}> & {{"
		));
		checks.push(format!(
			"\t\t\treadonly {CLIENT_DEFINITION_SERVICES_PROP_NAME}?: () => unknown;"
		));
		checks.push("\t\t};".to_owned());
		checks.push("\t},".to_owned());
		checks.push(format!(
			"> = {services_lit} extends keyof Entry[{default_lit}]"
		));
		checks.push(format!(
			"\t? Entry[{default_lit}] extends {{ readonly {CLIENT_DEFINITION_SERVICES_PROP_NAME}?: () => infer Services }}"
		));
		checks.push("\t\t? Services".to_owned());
		checks.push("\t\t: never".to_owned());
		checks.push("\t: never;".to_owned());
	}

	let has_client_loader_modules = views.iter().any(|v| v.client_view_file.is_some())
		|| (body.not_found_view.is_some() && not_found_view_file.is_some());
	if has_client_loader_modules {
		let client_loader_property_literal = serde_json::to_string(VIEW_CLIENT_LOADER_PROP_NAME)
			.expect("client loader property serializes");
		checks.push(format!(
				"type {GEN_CLIENT_LOADER}<View> = {client_loader_property_literal} extends keyof View ? View[{client_loader_property_literal}] : undefined;"
			));
	}

	checks.push("type $ClientDefinitions = {".to_owned());
	if client_entry_file.is_some() {
		checks.push(format!(
			"\treadonly services: {GEN_CLIENT_SERVICES}<typeof {GEN_CLIENT_ENTRY}>;"
		));
	} else {
		checks.push("\treadonly services: never;".to_owned());
	}
	checks.push("\treadonly loaders: {".to_owned());
	let mut client_loader_type = |path: Option<&Path>, pattern: &str| {
		let Some(path) = path else {
			return "undefined".to_owned();
		};
		let ident = &module_ids[path];
		let pat_lit = serde_json::to_string(pattern).expect("pattern serializes");
		checks.push(format!(
			"\t\treadonly {pat_lit}: {GEN_CLIENT_LOADER}<$CoreRuntime.SelectViewExport<typeof {ident}, {pat_lit}, $CoreRuntime.BrandedView>>;"
		));
		format!(r#"$Checked["loaders"][{pat_lit}]"#)
	};

	lines.push(String::new());
	// Server types may have the same names as client helpers or UI adapter props.
	lines.push("export declare namespace ServerTypes {".into());
	let server_start = lines.len();
	if !selected_declarations.is_empty() {
		lines.extend(declaration_sources(&selected_declarations)?);
		lines.push(String::new());
	}

	lines.push(format!("type {GEN_VIEWS} = {{"));
	for (index, view) in views.iter().enumerate() {
		fn own_inputs<'a>(view: &LinkedView<'a>) -> [Option<&'a TypeExpressionContract>; 2] {
			[
				view.server_loader
					.and_then(|loader| loader.types.input.as_ref()),
				view.client_only_search_type,
			]
		}
		let input_type = render_inputs(own_inputs(view).into_iter().flatten())?;
		let output_type = render_field(
			view.server_loader
				.and_then(|loader| loader.types.output.as_ref()),
			"undefined",
		)?;
		let search_type = render_inputs(
			chains[index]
				.iter()
				.flat_map(|&ancestor_index| own_inputs(&views[ancestor_index]))
				.flatten(),
		)?;
		let client_loader_type = client_loader_type(view.client_view_file, &view.pattern);
		let error_type = render_field(
			view.server_loader
				.and_then(|loader| loader.types.error.as_ref()),
			"never",
		)?;
		let transition_mode_lit = match view.transition_mode {
			TransitionMode::Blocking => {
				serde_json::to_string(TRANSITION_MODE_BLOCKING).expect("transition mode serializes")
			}
			TransitionMode::Immediate => serde_json::to_string(TRANSITION_MODE_IMMEDIATE)
				.expect("transition mode serializes"),
		};
		let has_server_loader_lit = view.server_loader.is_some();

		let key = serde_json::to_string(&view.pattern).expect("pattern serializes");
		lines.push(format!("\treadonly {key}: {{"));
		lines.push(format!("\t\treadonly input: {input_type};"));
		lines.push(format!("\t\treadonly output: {output_type};"));
		lines.push(format!("\t\treadonly search: {search_type};"));
		lines.push(format!(
			"\t\treadonly {VIEW_CLIENT_LOADER_PROP_NAME}: {client_loader_type};"
		));
		lines.push(format!("\t\treadonly error: {error_type};"));
		lines.push(format!(
			"\t\treadonly transitionMode: {transition_mode_lit};"
		));
		lines.push(format!(
			"\t\treadonly hasServerLoader: {has_server_loader_lit};"
		));
		lines.push("\t};".to_owned());
	}
	lines.push("};".to_owned());
	lines.push(String::new());

	if let Some(not_found_view) = &body.not_found_view {
		let output_type = render_field(
			not_found_view
				.types
				.as_ref()
				.and_then(|t| t.output.as_ref()),
			"undefined",
		)?;
		let error_type = render_field(
			not_found_view.types.as_ref().and_then(|t| t.error.as_ref()),
			"never",
		)?;
		let client_loader_type = client_loader_type(not_found_view_file, NOT_FOUND_VIEW_PATTERN);
		lines.push(format!("type {GEN_NOT_FOUND_VIEW} = {{"));
		lines.push(format!("\treadonly output: {output_type};"));
		lines.push(format!(
			"\treadonly {VIEW_CLIENT_LOADER_PROP_NAME}: {client_loader_type};"
		));
		lines.push(format!("\treadonly error: {error_type};"));
		lines.push("};".to_owned());
		lines.push(String::new());
	}

	checks.push("\t};\n};".to_owned());
	// An explicit index and its layout spell the same URL. Either spelling
	// must carry the whole index chain's search input.
	let mut pages: BTreeMap<&str, usize> = views
		.iter()
		.enumerate()
		.map(|(index, view)| (view.pattern.as_str(), index))
		.collect();
	for (index, view) in views.iter().enumerate() {
		if matches!(view.segments.last(), Some(Segment::Index)) {
			let (prefix, _) = view
				.pattern
				.rsplit_once('/')
				.expect("absolute index pattern");
			pages.insert(if prefix.is_empty() { "/" } else { prefix }, index);
		}
	}
	lines.push(format!("type {GEN_PAGES} = {{"));
	for (pattern, index) in pages {
		let view = &views[index];
		let key = serde_json::to_string(pattern).expect("pattern serializes");
		let source = serde_json::to_string(&view.pattern).expect("pattern serializes");
		let params: Vec<_> = view
			.segments
			.iter()
			.filter_map(|segment| match segment {
				Segment::Dynamic { param_name } => Some(format!(
					"readonly {}: string;",
					serde_json::to_string(param_name).expect("param serializes")
				)),
				_ => None,
			})
			.collect();
		let params = if params.is_empty() {
			"params?: never".to_owned()
		} else {
			format!("params: {{ {} }}", params.join(" "))
		};
		let splat = if matches!(view.segments.last(), Some(Segment::Splat)) {
			"splatValues: readonly string[]"
		} else {
			"splatValues?: never"
		};
		let mut has_input = false;
		let mut required = false;
		for &ancestor_index in &chains[index] {
			let ancestor = &views[ancestor_index];
			has_input |= ancestor
				.server_loader
				.is_some_and(|loader| loader.types.input.is_some())
				|| ancestor.client_only_search_type.is_some();
			for shape in [
				ancestor
					.server_loader
					.and_then(|loader| loader.search_shape.as_ref()),
				ancestor.client_only_search_shape,
			]
			.into_iter()
			.flatten()
			{
				required |= matches!(shape,SearchShape::Object{fields} if fields.values().any(|field| !field.optional));
			}
		}
		let input = if has_input {
			format!(
				r#"input{}: {GEN_VIEWS}[{source}]["search"]"#,
				if required { "" } else { "?" }
			)
		} else {
			"input?: never".to_owned()
		};
		lines.push(format!("\treadonly {key}: {{ readonly href?: never; readonly hash?: string; readonly {params}; readonly {splat}; readonly {input}; }};"));
	}
	lines.push("};".to_owned());
	lines.push(String::new());

	let versions = body
		.client_contract()
		.map_err(|error| BuildError::Contract(error.to_string()))?;
	append_api_endpoints(&mut lines, body, &versions)?;
	lines.push(format!(
		r#"type {GEN_ASSETS} = keyof typeof import("./{ASSET_MODULE_FILE_NAME}");"#
	));
	for line in &mut lines[server_start..] {
		if !line.is_empty() {
			*line = format!("\t{}", indent_multiline(line, 1));
		}
	}
	lines.push("}".to_owned());
	// Declare the contract directly. Aliasing the whole namespace contract makes
	// TypeScript resolve a view's own client loader while inferring its props.
	lines.push("type $App = {".to_owned());
	lines.push(r#"	readonly services: $Checked["services"];"#.to_owned());
	lines.push(format!("\treadonly views: ServerTypes.{GEN_VIEWS};"));
	lines.push(format!("\treadonly pages: ServerTypes.{GEN_PAGES};"));
	if body.not_found_view.is_some() {
		lines.push(format!(
			"\treadonly notFoundView: ServerTypes.{GEN_NOT_FOUND_VIEW};"
		));
	}
	lines.push(format!(
		"\treadonly apiEndpoints: ServerTypes.{GEN_API_ENDPOINTS};"
	));
	lines.push(format!("\treadonly assets: ServerTypes.{GEN_ASSETS};"));
	lines.push("};".to_owned());

	lines.push("export type { $App as VormaApp };".into());
	lines.push(CORE_BINDINGS.to_owned());
	lines.push(render_client_contract(&versions));
	lines.push(render_endpoint_bindings(
		body,
		&versions,
		EndpointModule::Application,
	));
	if ui_adapter != crate::UiAdapter::Custom {
		lines.push(crate::contract::GENERATED_CLIENT_FACTORY.to_owned());
	}
	append_operations(&mut lines, "Core", CORE_OPERATIONS);
	match ui_adapter {
		crate::UiAdapter::React => {
			lines.push(REACT_BINDINGS.to_owned());
			append_operations(&mut lines, "UiAdapter", REACT_OPERATIONS);
		}
		crate::UiAdapter::EffectUi => {
			lines.push(EFFECT_UI_BINDINGS.to_owned());
			append_operations(&mut lines, "UiAdapter", EFFECT_UI_OPERATIONS);
		}
		crate::UiAdapter::Custom => lines.push(CUSTOM_BINDINGS.to_owned()),
	}
	// Validate each view and error-view export independently of loader inference
	// without polluting the module's public exports. TypeScript widens ordinary
	// arrays to a union, so only tuples retain multiplicity.
	if !module_ids.is_empty() {
		checks.push(format!(
			r#"type {GEN_CHECK_VIEW}<Match extends true> = Match;
export type $CheckedExports = ["#
		));
		for (pattern, path) in view_files_by_pattern
			.iter()
			.map(|(pattern, file)| (pattern.as_str(), file.as_path()))
			.chain(not_found_view_file.map(|path| (NOT_FOUND_VIEW_PATTERN, path)))
		{
			let expected = serde_json::to_string(pattern).expect("pattern serializes");
			let specifier = ModuleImport {
				importer: client_module_out_file,
				target: path,
			}
			.relative_specifier()?;
			let message = serde_json::to_string(&format!(
				"Expected exactly one view for {pattern} in {specifier}. Use as const on arrays to preserve each export."
			))
			.expect("diagnostic serializes");
			let module = &module_ids[path];
			checks.push(format!(
				"\t{GEN_CHECK_VIEW}<[$CoreRuntime.SelectViewExport<typeof {module}, {expected}, $CoreRuntime.BrandedView>] extends [never] ? {message} : true>,"
			));
		}
		for (pattern, path) in error_view_files {
			let expected = serde_json::to_string(pattern).expect("pattern serializes");
			let specifier = ModuleImport {
				importer: client_module_out_file,
				target: path,
			}
			.relative_specifier()?;
			let message = serde_json::to_string(&format!(
				"Expected exactly one error view for {pattern} in {specifier}. Use as const on arrays to preserve each export."
			))
			.expect("diagnostic serializes");
			let module = &module_ids[path.as_path()];
			checks.push(format!(
				"\t{GEN_CHECK_VIEW}<[$CoreRuntime.SelectViewExport<typeof {module}, {expected}, $CoreRuntime.BrandedErrorView>] extends [never] ? {message} : true>,"
			));
		}
		checks.push("];".to_owned());
	}
	// The type checker loads checks as a project root. Module augmentation
	// shares only the services and loader signatures with this specific client.
	// A missing, excluded, or stale check file cannot silently skip validation.
	let checks = checks.join("\n");
	let marker = blake3::hash(checks.as_bytes()).to_hex();
	let checks = format!(
		r#"{checks}
declare module "./{CLIENT_MODULE_FILE_NAME}" {{
	interface $CheckedClientModules {{
		readonly "{marker}": $ClientDefinitions;
	}}
}}
"#
	);
	lines.push(format!(
		r#"// Include {CHECK_MODULE_FILE_NAME} in this TypeScript project.
export interface $CheckedClientModules {{}}
type $Checked = $CheckedClientModules["{marker}"];
"#
	));
	Ok(GeneratedTypes {
		client: lines.join("\n"),
		checks,
	})
}

/// The generated module and the tree-shaken facade bind the same immutable
/// protocol and server types. No pattern table enters the browser.
pub(crate) fn render_client_contract(versions: &Versions) -> String {
	let contract = serde_json::to_string(versions).expect("client contract serializes");
	format!("export const clientContract = /* @__PURE__ */ Object.freeze({contract});")
}

pub(crate) enum EndpointModule {
	StandaloneApi,
	Application,
	BrowserFacade,
}

pub(crate) fn render_endpoint_bindings(
	body: &crate::contract::DeclarationContractBody,
	versions: &Versions,
	module: EndpointModule,
) -> String {
	let mut source = String::new();
	if body.api_endpoints.is_empty() {
		return source;
	}
	let runtime = match module {
		EndpointModule::StandaloneApi => "$ApiRuntime",
		EndpointModule::Application => "$CoreRuntime",
		EndpointModule::BrowserFacade => {
			source.push_str(&format!(
				"\nimport * as $CoreRuntime from \"{CLIENT_INTERNAL_MODULE_SPECIFIER}\";\n"
			));
			"$CoreRuntime"
		}
	};
	for (index, endpoint) in body.api_endpoints.iter().enumerate() {
		let identity = format!("{} {}", endpoint.method, endpoint.pattern);
		let key = serde_json::to_string(&identity).expect("endpoint name serializes");
		let descriptor = serde_json::to_string(&crate::contract::EndpointBinding {
			api_version: &versions.endpoint_versions[&identity],
			kind: endpoint.api_endpoint_kind,
			method: &endpoint.method,
			pattern: &endpoint.pattern,
			cache_policy: endpoint.request_policy.cache,
			response_kind: endpoint.api_endpoint_response_kind,
		})
		.expect("the generated endpoint binding serializes");
		let parameter = match module {
			EndpointModule::StandaloneApi => {
				format!("...args: {runtime}.EndpointArguments<$ApiContract, {key}>")
			}
			EndpointModule::Application => {
				format!("...args: {runtime}.EndpointArguments<$App, {key}>")
			}
			EndpointModule::BrowserFacade => "...args".to_owned(),
		};
		source.push_str(&format!("\nconst $endpoint{index} = ({parameter}) => {runtime}.{ENDPOINT_BINDING_EXPORT_NAME}({descriptor}, args[0]);\nexport {{ $endpoint{index} as {key} }};\n"));
	}
	source
}

// All applications share the runtime. Specialize its types at the module boundary
// and keep each reference static so that Rolldown can remove unused operations.
fn append_operations(lines: &mut Vec<String>, source: &str, operations: &[&str]) {
	for name in operations {
		lines.push(format!(
			r#"export const {name} = ${source}Runtime.{name} as unknown as ${source}Bindings["{name}"];"#
		));
	}
}

pub(crate) fn asset_module_path(client_module_out_file: &Path) -> PathBuf {
	client_module_out_file.with_file_name(ASSET_MODULE_FILE_NAME)
}

pub(crate) fn check_module_path(client_module_out_file: &Path) -> PathBuf {
	client_module_out_file.with_file_name(CHECK_MODULE_FILE_NAME)
}

/// Check asset keys in both directions so that a process interruption
/// cannot silently add or drop an asset.
pub(crate) fn write_generated_modules(
	client_path: &Path,
	GeneratedTypes { mut client, checks }: GeneratedTypes,
	public_assets: &StaticPublicAssetProjection,
) -> Result<PathBuf, BuildError> {
	let asset_path = asset_module_path(client_path);
	let assets = render_asset_module(public_assets);
	client.push_str(&format!("type {GEN_EXPECTED_ASSETS} = never"));
	for asset in &public_assets.assets {
		client.push_str(" | ");
		client.push_str(&serde_json::to_string(&asset.source_key).expect("asset key serializes"));
	}
	let asset_mismatch_message = serde_json::to_string(
		"Generated asset module does not match expected static public assets",
	)
	.expect("diagnostic serializes");
	client.push_str(&format!(
		";\ntype {GEN_CHECK_ASSETS}<Match extends true> = Match;\nvoid (0 as unknown as (_check: {GEN_CHECK_ASSETS}<[ServerTypes.{GEN_ASSETS}, {GEN_EXPECTED_ASSETS}] extends [{GEN_EXPECTED_ASSETS}, ServerTypes.{GEN_ASSETS}] ? true : {asset_mismatch_message}>) => void);\n"
	));
	write_generated_types_atomically(&[
		(&asset_path, &assets),
		(&check_module_path(client_path), &checks),
		(client_path, &client),
	])?;
	Ok(asset_path)
}

/// Named exports let applications import individual URLs without including
/// unused assets in a browser bundle. Each app has its own set of exports.
pub(crate) fn render_asset_module(public_assets: &StaticPublicAssetProjection) -> String {
	let mut lines = vec![
		GENERATED_SOURCE_HEADER.to_owned(),
		format!(r#"/// <reference types="{GENERATED_TYPES_MODULE_SPECIFIER}/ambient" />"#),
		"export {};".to_owned(),
	];
	for asset in &public_assets.assets {
		let name = serde_json::to_string(&asset.source_key).expect("asset key serializes");
		let specifier =
			serde_json::to_string(&format!("{GENERATED_ASSET_PREFIX}{}", asset.source_key))
				.expect("asset specifier serializes");
		lines.push(format!("export {{ default as {name} }} from {specifier};"));
	}
	lines.push(String::new());
	lines.join("\n")
}

/// Check ownership of each output before writing any file in the pair.
fn needs_write(
	dir: &Dir,
	path: &RelativePath,
	file_path: &Path,
	source: &str,
) -> Result<bool, BuildError> {
	match dir.open_file(path) {
		Ok(mut file) => {
			let mut existing = String::new();
			file.read_to_string(&mut existing)
				.map_err(|err| BuildError::io(file_path, err))?;
			let first_line = existing.lines().next().unwrap_or("");
			if first_line != GENERATED_SOURCE_HEADER {
				return Err(BuildError::TsGen(format!(
					"refusing to overwrite {}: file does not start with {:?}",
					file_path.display(),
					GENERATED_SOURCE_HEADER
				)));
			}
			if existing == source {
				return Ok(false);
			}
		}
		Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
		Err(err) => return Err(BuildError::io(file_path, err)),
	}

	Ok(true)
}

pub(crate) fn write_generated_types_atomically(files: &[(&Path, &str)]) -> Result<(), BuildError> {
	let Some((first, _)) = files.first() else {
		return Ok(());
	};
	let dir = first
		.parent()
		.ok_or_else(|| BuildError::TsGen("missing output parent".into()))?;
	fs::create_dir_all(dir).map_err(|err| BuildError::io(dir, err))?;
	let lock = DirLock::try_acquire(dir).map_err(|err| {
		BuildError::Publication(format!("could not lock {}: {err}", dir.display()))
	})?;
	let output = lock.validate_at(dir).map_err(|err| {
		BuildError::Publication(format!(
			"could not validate lock for {}: {err}",
			dir.display()
		))
	})?;
	let mut pending = Vec::new();
	for &(file_path, source) in files {
		let relative = file_path
			.strip_prefix(dir)
			.map_err(|err| BuildError::TsGen(err.to_string()))?;
		let path = RelativePath::new(relative).map_err(|err| BuildError::TsGen(err.to_string()))?;
		if needs_write(output, &path, file_path, source)? {
			pending.push((path, source));
		}
	}
	for (path, source) in pending {
		lock.validate_at(dir).map_err(|err| {
			BuildError::Publication(format!(
				"could not validate lock for {}: {err}",
				dir.display()
			))
		})?;
		output
			.write_file_atomically(
				&path,
				source.as_bytes(),
				WriteOptions {
					permissions: Permissions::PlatformDefault,
					mode: WriteMode::IfChanged,
					durability: Durability::None,
				},
			)
			.map_err(|err| BuildError::TsGen(err.to_string()))?;
	}
	Ok(())
}

fn indent_multiline(text: &str, tabs: usize) -> String {
	let prefix = "\t".repeat(tabs);
	let mut out = String::new();
	for (index, line) in text.split('\n').enumerate() {
		if index > 0 {
			out.push('\n');
			out.push_str(&prefix);
		}
		out.push_str(line);
	}
	out
}

fn is_reserved_generated_identifier(name: &str) -> bool {
	RESERVED_GENERATED_IDENTIFIERS.contains(&name)
}

pub(crate) struct ModuleImport<'a> {
	pub(crate) importer: &'a Path,
	pub(crate) target: &'a Path,
}

// Windows canonicalization adds a verbatim prefix that an absolute override
// may omit. Compare the drive or share without reinterpreting the path body.
fn module_import_prefix(prefix: Prefix<'_>) -> Prefix<'_> {
	match prefix {
		Prefix::VerbatimDisk(drive) => Prefix::Disk(drive),
		Prefix::VerbatimUNC(server, share) => Prefix::UNC(server, share),
		other => other,
	}
}

impl ModuleImport<'_> {
	pub(crate) fn relative_specifier(self) -> Result<String, BuildError> {
		let Self {
			importer: from_file,
			target: to_file,
		} = self;
		let from_dir = from_file.parent().unwrap_or_else(|| Path::new("."));
		let normalized_source_dir = crate::config::normalize_lexical_path(from_dir);
		let normalized_target_file = crate::config::normalize_lexical_path(to_file);

		let from_parts: Vec<Component<'_>> = normalized_source_dir.components().collect();
		let to_parts: Vec<Component<'_>> = normalized_target_file.components().collect();
		let common = from_parts
			.iter()
			.zip(&to_parts)
			.take_while(|(source, target)| match (source, target) {
				(Component::Prefix(source), Component::Prefix(target)) => {
					module_import_prefix(source.kind()) == module_import_prefix(target.kind())
				}
				_ => source == target,
			})
			.count();
		let source_tail = &from_parts[common..];
		let target_tail = &to_parts[common..];
		// A relative import cannot change roots or recover the name of a
		// directory that the importer reached through an unmatched "..".
		if from_file.file_name().is_none()
			|| to_file.file_name().is_none()
			|| source_tail
				.iter()
				.any(|part| !matches!(part, Component::Normal(_)))
			|| target_tail
				.iter()
				.any(|part| matches!(part, Component::Prefix(_) | Component::RootDir))
			|| !matches!(target_tail.last(), Some(Component::Normal(_)))
		{
			return Err(BuildError::TsGen(format!(
				"Cannot express the import from {from_file:?} to {to_file:?} as a relative module path"
			)));
		}
		let mut relative_path_parts = Vec::new();
		for _ in source_tail {
			relative_path_parts.push("..".to_owned());
		}
		for path_component in target_tail {
			let component = path_component.as_os_str().to_str().ok_or_else(|| {
				BuildError::TsGen(format!(
					"The relative import from {from_file:?} to {to_file:?} must be UTF-8"
				))
			})?;
			// TypeScript treats a backslash as a separator even in a Unix filename.
			if matches!(path_component, Component::Normal(_)) && component.contains('\\') {
				return Err(BuildError::TsGen(format!(
					"The relative import from {from_file:?} to {to_file:?} contains a literal backslash in a filename"
				)));
			}
			relative_path_parts.push(component.to_owned());
		}
		let joined = relative_path_parts.join("/");
		Ok(if joined.starts_with("./") || joined.starts_with("../") {
			joined
		} else {
			format!("./{joined}")
		})
	}
}

fn validate_client_entry_default_export(
	entry_path: &Path,
	ui_adapter: crate::UiAdapter,
) -> Result<(), BuildError> {
	let source = fs::read_to_string(entry_path).map_err(|err| BuildError::io(entry_path, err))?;
	let source_type = SourceType::from_path(entry_path).map_err(|err| {
		BuildError::TsGen(format!(
			"cannot determine module syntax for client.entry_file {}: {err}",
			entry_path.display()
		))
	})?;
	let allocator = Allocator::default();
	let parsed = Parser::new(&allocator, &source, source_type).parse();
	if !parsed.diagnostics.is_empty() {
		let diagnostics: Vec<String> = parsed.diagnostics.iter().map(ToString::to_string).collect();
		return Err(BuildError::TsGen(format!(
			"failed to parse client.entry_file {}: {}",
			entry_path.display(),
			diagnostics.join("; ")
		)));
	}
	if !program_has_value_default_export(&parsed.program) {
		let factory_name = match ui_adapter {
			crate::UiAdapter::React | crate::UiAdapter::EffectUi => CLIENT_FACTORY_EXPORT_NAME,
			crate::UiAdapter::Custom => crate::contract::CUSTOM_CLIENT_FACTORY_EXPORT_NAME,
		};
		return Err(BuildError::TsGen(format!(
			"client.entry_file ({}) must default-export the value returned by {factory_name}(...) (for example `export default client;`) so that TypeScript can infer ClientServices through {CLIENT_MODULE_FILE_NAME}",
			entry_path.display()
		)));
	}
	Ok(())
}

fn program_has_value_default_export(program: &Program<'_>) -> bool {
	program.body.iter().any(|stmt| match stmt {
		Statement::ExportDefaultDeclaration(decl) => !decl.is_typescript_syntax(),
		Statement::ExportNamedDeclaration(decl) if !decl.export_kind.is_type() => decl
			.specifiers
			.iter()
			.any(|spec| !spec.export_kind.is_type() && spec.exported.name() == DEFAULT_EXPORT_NAME),
		Statement::ExportFromDeclaration(decl) if !decl.export_kind.is_type() => decl
			.specifiers
			.iter()
			.any(|spec| !spec.export_kind.is_type() && spec.exported.name() == DEFAULT_EXPORT_NAME),
		_ => false,
	})
}
