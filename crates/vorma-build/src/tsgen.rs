//! Generation and atomic publication of `vorma.gen.ts`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::ast::{Program, Statement};
use oxc_parser::Parser;
use oxc_span::SourceType;
use primitives_rs::fs::{Dir, Durability, Permissions, RelativePath, WriteMode, WriteOptions};
use primitives_rs::path_matcher::NestedMatcher;
use primitives_rs::processes::local_locks::DirLock;
use vorma_contract::compile_view_pattern;
use vorma_contract::search::{
	ChainSearchOwner, SearchOwnerKind, SearchShape, find_chain_search_collisions,
};

use crate::contract::{
	ASSET_MODULE_FILE_NAME, ApiEndpointInputKind, CLIENT_DEFINITION_SERVICES_PROP_NAME,
	CLIENT_DEFINITION_TYPE_NAME, CLIENT_FACTORY_EXPORT_NAME, CLIENT_MODULE_FILE_NAME,
	CORE_BINDINGS, CORE_OPERATIONS, CUSTOM_BINDINGS, DEFAULT_EXPORT_NAME, EFFECT_UI_BINDINGS,
	EFFECT_UI_OPERATIONS, GENERATED_ASSET_PREFIX, GENERATED_SOURCE_HEADER,
	GENERATED_TYPES_MODULE_SPECIFIER, NOT_FOUND_VIEW_PATTERN, REACT_BINDINGS, REACT_OPERATIONS,
	TRANSITION_MODE_BLOCKING, TRANSITION_MODE_IMMEDIATE, TransitionMode,
	VIEW_CLIENT_LOADER_PROP_NAME, VIEW_PATTERN_PROP_NAME,
};
use crate::declaration_contract::{
	ClientViewContract, DeclarationContractFile, ServerViewLoaderContract, TypeDeclaration,
	TypeText,
};
use crate::error::BuildError;
use crate::public_assets::StaticPublicAssetProjection;
use std::io::Read;

const GEN_CLIENT_DEFINITION: &str = "$VormaClientDefinition";
const GEN_CLIENT_ENTRY: &str = "$ClientEntry";
const GEN_CLIENT_SERVICES: &str = "$ClientServices";
const GEN_CLIENT_LOADER: &str = "$ClientLoader";
const GEN_EXTRACT: &str = "$Extract";
const GEN_SELECT_VIEW: &str = "$SelectView";
const GEN_ONE_MATCH: &str = "$OneMatch";
const GEN_MATCHES: &str = "$Matches";
const GEN_CHECK_VIEW: &str = "$CheckView";
const GEN_EXPECTED_ASSETS: &str = "$ExpectedAssets";
const GEN_CHECK_ASSETS: &str = "$CheckAssets";
const GEN_VIEWS: &str = "$Views";
const GEN_NOT_FOUND_VIEW: &str = "$NotFoundView";
const GEN_API_ENDPOINTS: &str = "$ApiEndpoints";
const GEN_ASSETS: &str = "$Assets";
const GEN_CLIENT_VIEW_MODULE_PREFIX: &str = "$ClientViewModule";

const RESERVED_GENERATED_IDENTIFIERS: &[&str] = &[
	"$App",
	GEN_CLIENT_DEFINITION,
	GEN_CLIENT_ENTRY,
	GEN_CLIENT_SERVICES,
	GEN_CLIENT_LOADER,
	GEN_EXTRACT,
	GEN_SELECT_VIEW,
	GEN_ONE_MATCH,
	GEN_MATCHES,
	GEN_CHECK_VIEW,
	GEN_EXPECTED_ASSETS,
	GEN_CHECK_ASSETS,
	GEN_VIEWS,
	GEN_NOT_FOUND_VIEW,
	GEN_API_ENDPOINTS,
	GEN_ASSETS,
];

/// Renders `vorma.gen.ts` from the server declaration contract, optional client
/// entry module, resolved client view paths and optional not-found view path.
pub(crate) fn render_generated_types(
	error_view_files: &BTreeMap<String, PathBuf>,
	contract: &DeclarationContractFile,
	client_entry_file: Option<&Path>,
	view_files_by_pattern: &BTreeMap<String, PathBuf>,
	not_found_view_file: Option<&Path>,
	client_module_out_file: &Path,
	ui_adapter: crate::UiAdapter,
) -> Result<String, BuildError> {
	let body = &contract.contract;
	for decl in &body.type_declarations {
		if is_reserved_generated_identifier(&decl.name) {
			return Err(BuildError::TsGen(format!(
				"the server's TypeScript declaration {} conflicts with an internal identifier in {CLIENT_MODULE_FILE_NAME}; rename the Rust type",
				decl.name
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
		pattern: String,
		server_loader: Option<&'a ServerViewLoaderContract>,
		transition_mode: TransitionMode,
		client_only_search_shape: Option<&'a SearchShape>,
		client_only_search_type: Option<&'a TypeText>,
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
	let chain_owners = views.iter().zip(&chains).map(|(view, chain)| {
		let mut owners = Vec::new();
		for &index in chain {
			let ancestor = &views[index];
			if let Some(server_loader) = ancestor.server_loader
				&& let Some(shape) = server_loader.search_shape.as_ref()
			{
				owners.push(ChainSearchOwner {
					pattern: server_loader.pattern.as_str(),
					location: server_loader.location.as_deref(),
					kind: SearchOwnerKind::Server,
					shape,
				});
			}
			if let Some(shape) = ancestor.client_only_search_shape {
				owners.push(ChainSearchOwner {
					pattern: ancestor.pattern.as_str(),
					location: None,
					kind: SearchOwnerKind::ClientOnly,
					shape,
				});
			}
		}
		(view.pattern.as_str(), owners)
	});
	let collisions = find_chain_search_collisions(chain_owners);
	if !collisions.is_empty() {
		let details = collisions
			.into_iter()
			.map(|collision| collision.to_string())
			.collect::<Vec<_>>()
			.join("\n- ");
		return Err(BuildError::TsGen(format!(
			"search parameter key collision across route chain:\n- {details}"
		)));
	}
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
	let mut root_refs: BTreeSet<String> = BTreeSet::new();
	for server_loader in &body.server_view_loaders {
		for text in [
			&server_loader.types.input,
			&server_loader.types.output,
			&server_loader.types.error,
			&server_loader.client_only_search_type,
		]
		.into_iter()
		.flatten()
		{
			root_refs.extend(text.references.iter().cloned());
		}
	}
	for client_view in &body.client_views {
		if let Some(text) = &client_view.client_only_search_type {
			root_refs.extend(text.references.iter().cloned());
		}
	}
	if let Some(not_found_view) = &body.not_found_view
		&& let Some(types) = &not_found_view.types
	{
		for text in [&types.output, &types.error].into_iter().flatten() {
			root_refs.extend(text.references.iter().cloned());
		}
	}
	for endpoint in &body.api_endpoints {
		for text in [
			&endpoint.types.input,
			&endpoint.types.output,
			&endpoint.types.error,
		]
		.into_iter()
		.flatten()
		{
			root_refs.extend(text.references.iter().cloned());
		}
	}
	let selected_declarations =
		select_reachable_type_declarations(&body.type_declarations, &root_refs);

	if let Some(entry_path) = client_entry_file {
		validate_client_entry_default_export(entry_path, ui_adapter)?;
	}

	let mut lines: Vec<String> = Vec::new();
	lines.push(GENERATED_SOURCE_HEADER.to_owned());
	lines.push(format!(
		r#"/// <reference types="{GENERATED_TYPES_MODULE_SPECIFIER}/ambient" />"#
	));

	lines.push(String::new());

	if client_entry_file.is_some() {
		lines.push(format!(
			"import type {{ {CLIENT_DEFINITION_TYPE_NAME} as {GEN_CLIENT_DEFINITION} }} from {};",
			serde_json::to_string(GENERATED_TYPES_MODULE_SPECIFIER).expect("specifier serializes")
		));
	}
	if let Some(entry_path) = client_entry_file {
		let specifier = relative_module_specifier(client_module_out_file, entry_path);
		lines.push(format!(
			"import type * as {GEN_CLIENT_ENTRY} from {};",
			serde_json::to_string(&specifier).expect("specifier serializes")
		));
	}
	for (path, ident) in &module_ids {
		let specifier = relative_module_specifier(client_module_out_file, path);
		lines.push(format!(
			"import type * as {ident} from {};",
			serde_json::to_string(&specifier).expect("specifier serializes")
		));
	}
	lines.push("export {};".to_owned());

	if client_entry_file.is_some() {
		let default_lit =
			serde_json::to_string(DEFAULT_EXPORT_NAME).expect("default literal serializes");
		let services_lit = serde_json::to_string(CLIENT_DEFINITION_SERVICES_PROP_NAME)
			.expect("services property literal serializes");
		lines.push(String::new());
		lines.push(format!("type {GEN_CLIENT_SERVICES}<"));
		lines.push("\tEntry extends {".to_owned());
		lines.push(format!(
			"\t\treadonly {DEFAULT_EXPORT_NAME}: globalThis.Omit<{GEN_CLIENT_DEFINITION}<$App, never, unknown>, {services_lit}> & {{"
		));
		lines.push(format!(
			"\t\t\treadonly {CLIENT_DEFINITION_SERVICES_PROP_NAME}?: () => unknown;"
		));
		lines.push("\t\t};".to_owned());
		lines.push("\t},".to_owned());
		lines.push(format!(
			"> = {services_lit} extends keyof Entry[{default_lit}]"
		));
		lines.push(format!(
			"\t? Entry[{default_lit}] extends {{ readonly {CLIENT_DEFINITION_SERVICES_PROP_NAME}?: () => infer Services }}"
		));
		lines.push("\t\t? Services".to_owned());
		lines.push("\t\t: never".to_owned());
		lines.push("\t: never;".to_owned());
	}

	let has_client_loader_modules = views.iter().any(|v| v.client_view_file.is_some())
		|| (body.not_found_view.is_some() && not_found_view_file.is_some());
	if !module_ids.is_empty() {
		lines.push(String::new());
		lines.push(format!(
			"type {GEN_EXTRACT}<T, U> = T extends U ? T : never;"
		));
		if has_client_loader_modules {
			lines.push(format!(
				"type {GEN_SELECT_VIEW}<Exported, Pattern extends string> = Exported extends readonly (infer Item)[] ? {GEN_EXTRACT}<Item, $CoreRuntime.BrandedView & {{ readonly {VIEW_PATTERN_PROP_NAME}: Pattern }}> : Exported;"
			));
			lines.push(String::new());
			let client_loader_property_literal =
				serde_json::to_string(VIEW_CLIENT_LOADER_PROP_NAME)
					.expect("client loader property serializes");
			lines.push(format!(
				"type {GEN_CLIENT_LOADER}<View> = {client_loader_property_literal} extends keyof View ? View[{client_loader_property_literal}] : undefined;"
			));
		}
	}
	let client_loader_type = |path: Option<&Path>, pattern: &str| {
		let Some(path) = path else {
			return "undefined".to_owned();
		};
		let ident = &module_ids[path];
		let pat_lit = serde_json::to_string(pattern).expect("pattern serializes");
		let default_lit =
			serde_json::to_string(DEFAULT_EXPORT_NAME).expect("default literal serializes");
		format!(
			"{GEN_CLIENT_LOADER}<{GEN_SELECT_VIEW}<(typeof {ident})[{default_lit}], {pat_lit}>>"
		)
	};

	lines.push(String::new());
	// Server types may have the same names as client helpers or UI adapter props.
	lines.push("export declare namespace ServerTypes {".into());
	let server_start = lines.len();
	if !selected_declarations.is_empty() {
		for decl in selected_declarations {
			lines.push(decl.declaration.clone());
		}
		lines.push(String::new());
	}

	lines.push(format!("type {GEN_VIEWS} = {{"));
	for (index, view) in views.iter().enumerate() {
		let own_inputs: Vec<&str> = [
			view.server_loader
				.and_then(|server_loader| server_loader.types.input.as_ref()),
			view.client_only_search_type,
		]
		.into_iter()
		.flatten()
		.map(|t| t.text.as_str())
		.collect();
		let input_type = if own_inputs.is_empty() {
			"undefined".to_owned()
		} else {
			own_inputs.join(" &\n\t\t\t")
		};
		let output_type = view
			.server_loader
			.and_then(|server_loader| server_loader.types.output.as_ref())
			.map_or("undefined", |t| t.text.as_str());
		let chain_inputs: Vec<&str> = chains[index]
			.iter()
			.flat_map(|&ancestor_index| {
				[
					views[ancestor_index]
						.server_loader
						.and_then(|server_loader| server_loader.types.input.as_ref()),
					views[ancestor_index].client_only_search_type,
				]
			})
			.flatten()
			.map(|t| t.text.as_str())
			.collect();
		let search_type = if chain_inputs.is_empty() {
			"undefined".to_owned()
		} else {
			chain_inputs.join(" &\n\t\t\t")
		};
		let client_loader_type = client_loader_type(view.client_view_file, &view.pattern);
		let error_type = render_error_type(
			view.server_loader
				.and_then(|server_loader| server_loader.types.error.as_ref()),
		);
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
		let output_type = not_found_view
			.types
			.as_ref()
			.and_then(|t| t.output.as_ref())
			.map_or("undefined", |t| t.text.as_str());
		let error_type =
			render_error_type(not_found_view.types.as_ref().and_then(|t| t.error.as_ref()));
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

	lines.push(format!("type {GEN_API_ENDPOINTS} = {{"));
	for endpoint in &body.api_endpoints {
		let key = serde_json::to_string(&format!("{} {}", endpoint.method, endpoint.pattern))
			.expect("endpoint key serializes");
		let kind_lit = serde_json::to_string(&endpoint.api_endpoint_kind).expect("kind serializes");
		let input_prop = if endpoint.api_endpoint_input_kind == ApiEndpointInputKind::FormData {
			"formInput"
		} else {
			"input"
		};
		let input_type = endpoint
			.types
			.input
			.as_ref()
			.map_or("undefined", |t| t.text.as_str());
		let output_type = endpoint
			.types
			.output
			.as_ref()
			.map_or("undefined", |t| t.text.as_str());
		let error_type = render_error_type(endpoint.types.error.as_ref());

		lines.push(format!("\treadonly {key}: {{"));
		lines.push(format!("\t\treadonly kind: {kind_lit};"));
		lines.push(format!("\t\treadonly {input_prop}: {input_type};"));
		lines.push(format!("\t\treadonly output: {output_type};"));
		lines.push(format!("\t\treadonly error: {error_type};"));
		lines.push("\t};".to_owned());
	}
	lines.push("};".to_owned());
	lines.push(String::new());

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
	if client_entry_file.is_some() {
		lines.push(format!(
			"\treadonly services: {GEN_CLIENT_SERVICES}<typeof {GEN_CLIENT_ENTRY}>;"
		));
	} else {
		lines.push("\treadonly services: never;".into());
	}
	lines.push(format!("\treadonly views: ServerTypes.{GEN_VIEWS};"));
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
		let default_lit =
			serde_json::to_string(DEFAULT_EXPORT_NAME).expect("default literal serializes");
		lines.push(format!(
			r#"type {GEN_ONE_MATCH}<Items extends readonly unknown[], Pattern, Brand, Found extends boolean = false> =
	Items extends readonly [infer First, ...infer Rest]
		? First extends Brand & {{ readonly {VIEW_PATTERN_PROP_NAME}: Pattern }}
			? Found extends true ? false : {GEN_ONE_MATCH}<Rest, Pattern, Brand, true>
			: {GEN_ONE_MATCH}<Rest, Pattern, Brand, Found>
		: Found;
type {GEN_MATCHES}<Definition, Pattern, Brand> = Definition extends readonly unknown[]
	? number extends Definition["length"]
		? [{GEN_EXTRACT}<Definition[number], Brand & {{ readonly {VIEW_PATTERN_PROP_NAME}: Pattern }}>] extends [never] ? false : true
		: {GEN_ONE_MATCH}<Definition, Pattern, Brand>
	: Definition extends Brand & {{ readonly {VIEW_PATTERN_PROP_NAME}: Pattern }} ? true : false;
type {GEN_CHECK_VIEW}<Match extends true> = Match;
void (0 as unknown as (..._checks: ["#
		));
		for (pattern, path) in view_files_by_pattern
			.iter()
			.map(|(pattern, file)| (pattern.as_str(), file.as_path()))
			.chain(not_found_view_file.map(|path| (NOT_FOUND_VIEW_PATTERN, path)))
		{
			let expected = serde_json::to_string(pattern).expect("pattern serializes");
			let specifier = relative_module_specifier(client_module_out_file, path);
			let message = serde_json::to_string(&format!(
				"Expected exactly one view for {pattern} in {specifier}"
			))
			.expect("diagnostic serializes");
			let module = &module_ids[path];
			lines.push(format!(
				"\t{GEN_CHECK_VIEW}<{GEN_MATCHES}<(typeof {module})[{default_lit}], {expected}, $CoreRuntime.BrandedView> extends true ? true : {message}>,"
			));
		}
		for (pattern, path) in error_view_files {
			let expected = serde_json::to_string(pattern).expect("pattern serializes");
			let specifier = relative_module_specifier(client_module_out_file, path);
			let message = serde_json::to_string(&format!(
				"Expected exactly one error view for {pattern} in {specifier}"
			))
			.expect("diagnostic serializes");
			let module = &module_ids[path.as_path()];
			lines.push(format!(
				"\t{GEN_CHECK_VIEW}<{GEN_MATCHES}<(typeof {module})[{default_lit}], {expected}, $CoreRuntime.BrandedErrorView> extends true ? true : {message}>,"
			));
		}
		lines.push("]) => void);".to_owned());
	}
	lines.push(String::new());
	Ok(lines.join("\n"))
}

// All applications share the runtime. Specialize its types at the module boundary
// and keep each reference static so Rolldown can remove unused operations.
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

/// Each file imports the other for type checking. The asset keys are the only
/// application-specific input to the asset module. Check them in both directions
/// so that a process interruption cannot silently add or drop an asset.
pub(crate) fn write_generated_modules(
	client_path: &Path,
	mut client: String,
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
	write_generated_types_atomically(&[(&asset_path, &assets), (client_path, &client)])?;
	Ok(asset_path)
}

/// Named exports let applications import individual URLs without including
/// unused assets in a browser bundle. Each app has its own set of exports.
pub(crate) fn render_asset_module(public_assets: &StaticPublicAssetProjection) -> String {
	let mut lines = vec![
		GENERATED_SOURCE_HEADER.to_owned(),
		format!(r#"/// <reference types="{GENERATED_TYPES_MODULE_SPECIFIER}/ambient" />"#),
		format!(r#"import type {{}} from "./{CLIENT_MODULE_FILE_NAME}";"#),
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
	lock.validate_at(dir).map_err(|err| {
		BuildError::Publication(format!(
			"could not validate lock for {}: {err}",
			dir.display()
		))
	})?;
	let output = lock.dir();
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

fn render_error_type(error: Option<&TypeText>) -> String {
	let Some(error) = error else {
		return "never".to_owned();
	};
	indent_multiline(&error.text, 2)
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
	if RESERVED_GENERATED_IDENTIFIERS.contains(&name) {
		return true;
	}
	name.strip_prefix(GEN_CLIENT_VIEW_MODULE_PREFIX)
		.is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn select_reachable_type_declarations<'a>(
	all: &'a [TypeDeclaration],
	roots: &BTreeSet<String>,
) -> Vec<&'a TypeDeclaration> {
	let by_name: HashMap<&str, &TypeDeclaration> =
		all.iter().map(|decl| (decl.name.as_str(), decl)).collect();
	let mut seen = BTreeSet::new();
	let mut queue = VecDeque::new();
	for root in roots {
		if seen.insert(root.as_str()) {
			queue.push_back(root.as_str());
		}
	}
	while let Some(name) = queue.pop_front() {
		if let Some(decl) = by_name.get(name) {
			for dep in &decl.references {
				if seen.insert(dep.as_str()) {
					queue.push_back(dep.as_str());
				}
			}
		}
	}
	all.iter()
		.filter(|decl| seen.contains(decl.name.as_str()))
		.collect()
}

pub(crate) fn relative_module_specifier(from_file: &Path, to_file: &Path) -> String {
	let from_dir = from_file.parent().unwrap_or_else(|| Path::new("."));
	let normalized_source_dir = crate::config::normalize_lexical_path(from_dir);
	let normalized_target_file = crate::config::normalize_lexical_path(to_file);

	let from_parts: Vec<Component<'_>> = normalized_source_dir.components().collect();
	let to_parts: Vec<Component<'_>> = normalized_target_file.components().collect();
	let mut common = 0;
	while common < from_parts.len()
		&& common < to_parts.len()
		&& from_parts[common] == to_parts[common]
	{
		common += 1;
	}
	let mut relative_path_parts = Vec::new();
	for _ in common..from_parts.len() {
		relative_path_parts.push("..".to_owned());
	}
	for path_component in &to_parts[common..] {
		relative_path_parts.push(path_component.as_os_str().to_string_lossy().into_owned());
	}
	let joined = relative_path_parts.join("/");
	if joined.starts_with("./") || joined.starts_with("../") {
		joined
	} else {
		format!("./{joined}")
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
