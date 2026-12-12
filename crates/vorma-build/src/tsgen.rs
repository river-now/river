//! Generation and atomic publication of `vorma.gen.ts`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::ast::{Program, Statement};
use oxc_parser::Parser;
use oxc_span::SourceType;
use primitives_rs::fs::WriteMode;
use primitives_rs::path_matcher::NestedMatcher;
use vorma_contract::compile_view_pattern;
use vorma_contract::search::{
	ChainSearchOwner, SearchOwnerKind, SearchShape, find_chain_search_collisions,
};

use crate::contract::{
	AMBIENT_TYPES_FILE_SUFFIX, ApiEndpointInputKind, CLIENT_DEFINITION_SERVICES_PROP_NAME,
	CLIENT_DEFINITION_TYPE_NAME, CLIENT_FACTORY_EXPORT_NAME, CSS_FILE_SUFFIX,
	CSS_MODULE_FILE_SUFFIX, DEFAULT_EXPORT_NAME, DEFAULT_TS_GEN_FILE_NAME, GENERATED_SOURCE_HEADER,
	GENERATED_TYPES_INTERFACE_NAME, GENERATED_TYPES_MODULE_SPECIFIER, NOT_FOUND_VIEW_PATTERN,
	PUBLIC_ASSET_SPECIFIER_PREFIX, TRANSITION_MODE_BLOCKING, TRANSITION_MODE_IMMEDIATE,
	TransitionMode, VIEW_CLIENT_LOADER_PROP_NAME, VIEW_PATTERN_PROP_NAME,
};
use crate::declaration_contract::{
	ClientViewContract, DeclarationContractFile, TypeDeclaration, TypeText, ViewLoaderContract,
};
use crate::error::BuildError;
use crate::public_assets::StaticPublicAssetProjection;
use crate::publication::write_file_atomically;

const GEN_EFFECT: &str = "$Effect";
const GEN_CLIENT_DEFINITION: &str = "$VormaClientDefinition";
const GEN_CLIENT_ENTRY: &str = "$ClientEntry";
const GEN_CLIENT_SERVICES: &str = "$ClientServices";
const GEN_CLIENT_LOADER_SUCCESS: &str = "$ClientLoaderSuccess";
const GEN_EXTRACT: &str = "$Extract";
const GEN_SELECT_VIEW: &str = "$SelectView";
const GEN_VIEWS: &str = "$Views";
const GEN_NOT_FOUND_VIEW: &str = "$NotFoundView";
const GEN_API_ENDPOINTS: &str = "$ApiEndpoints";
const GEN_ASSETS: &str = "$Assets";
const GEN_CLIENT_VIEW_MODULE_PREFIX: &str = "$ClientViewModule";

const RESERVED_GENERATED_IDENTIFIERS: &[&str] = &[
	GEN_EFFECT,
	GEN_CLIENT_DEFINITION,
	GEN_CLIENT_ENTRY,
	GEN_CLIENT_SERVICES,
	GEN_CLIENT_LOADER_SUCCESS,
	GEN_EXTRACT,
	GEN_SELECT_VIEW,
	GEN_VIEWS,
	GEN_NOT_FOUND_VIEW,
	GEN_API_ENDPOINTS,
	GEN_ASSETS,
];

/// Renders `vorma.gen.ts` from the server declaration contract, optional client
/// entry module, resolved client view paths, optional not-found view path, and
/// static public asset keys.
pub(crate) fn render_generated_types(
	contract: &DeclarationContractFile,
	client_entry_file: Option<&Path>,
	view_files_by_pattern: &BTreeMap<String, PathBuf>,
	not_found_view_file: Option<&Path>,
	public_assets: &StaticPublicAssetProjection,
	ts_gen_out_file: &Path,
) -> Result<String, BuildError> {
	let body = &contract.contract;
	for decl in &body.type_declarations {
		if is_reserved_generated_identifier(&decl.name) {
			return Err(BuildError::TsGen(format!(
				"the server's TypeScript declaration {} conflicts with an internal identifier in {DEFAULT_TS_GEN_FILE_NAME}; rename the Rust type",
				decl.name
			)));
		}
	}

	let mut loaders_by_pattern: BTreeMap<String, &ViewLoaderContract> = BTreeMap::new();
	for loader in &body.view_loaders {
		loaders_by_pattern
			.entry(loader.pattern.clone())
			.or_insert(loader);
	}
	let mut client_views_by_pattern: BTreeMap<String, &ClientViewContract> = BTreeMap::new();
	for client_view in &body.client_views {
		client_views_by_pattern
			.entry(client_view.pattern.clone())
			.or_insert(client_view);
	}

	let mut all_patterns = BTreeSet::new();
	for pattern in loaders_by_pattern.keys() {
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
		loader: Option<&'a ViewLoaderContract>,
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
		let loader = loaders_by_pattern.get(&pattern).copied();
		let client_view = client_views_by_pattern.get(&pattern).copied();
		let transition_mode = loader
			.map(|l| l.transition_mode)
			.or_else(|| client_view.map(|v| v.transition_mode))
			.unwrap_or(TransitionMode::Blocking);
		let client_only_search_shape = loader
			.and_then(|l| l.client_only_search_shape.as_ref())
			.or_else(|| client_view.and_then(|v| v.client_only_search_shape.as_ref()));
		let client_only_search_type = loader
			.and_then(|l| l.client_only_search_type.as_ref())
			.or_else(|| client_view.and_then(|v| v.client_only_search_type.as_ref()));
		views.push(LinkedView {
			loader,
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
			if let Some(loader) = ancestor.loader
				&& let Some(shape) = loader.search_shape.as_ref()
			{
				owners.push(ChainSearchOwner {
					pattern: loader.pattern.as_str(),
					location: loader.location.as_deref(),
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
	let module_ids: BTreeMap<&Path, String> = unique_modules
		.iter()
		.enumerate()
		.map(|(idx, path)| (*path, format!("{GEN_CLIENT_VIEW_MODULE_PREFIX}{idx}")))
		.collect();

	// Collect root type references that appear in rendered contracts.
	let mut root_refs: BTreeSet<String> = BTreeSet::new();
	for loader in &body.view_loaders {
		for text in [
			&loader.types.input,
			&loader.types.output,
			&loader.types.error,
			&loader.client_only_search_type,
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
		validate_client_entry_default_export(entry_path)?;
	}

	let mut lines: Vec<String> = Vec::new();
	lines.push(GENERATED_SOURCE_HEADER.to_owned());
	let ambient_path = ambient_types_path(ts_gen_out_file);
	if let Some(ambient_name) = ambient_path.file_name().and_then(|n| n.to_str()) {
		lines.push(format!("/// <reference path=\"./{ambient_name}\" />"));
	}
	lines.push(String::new());

	if client_entry_file.is_some() {
		lines.push(format!(
			"import type {{ {CLIENT_DEFINITION_TYPE_NAME} as {GEN_CLIENT_DEFINITION} }} from {};",
			serde_json::to_string(GENERATED_TYPES_MODULE_SPECIFIER).expect("specifier serializes")
		));
	}
	if !module_ids.is_empty() {
		lines.push(format!(
			"import type {{ Effect as {GEN_EFFECT} }} from {};",
			serde_json::to_string(crate::contract::EFFECT_MODULE_SPECIFIER)
				.expect("specifier serializes")
		));
	}
	if let Some(entry_path) = client_entry_file {
		let specifier = relative_module_specifier(ts_gen_out_file, entry_path);
		lines.push(format!(
			"import type * as {GEN_CLIENT_ENTRY} from {};",
			serde_json::to_string(&specifier).expect("specifier serializes")
		));
	}
	for (path, ident) in &module_ids {
		let specifier = relative_module_specifier(ts_gen_out_file, path);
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
			"\t\treadonly {DEFAULT_EXPORT_NAME}: Omit<{GEN_CLIENT_DEFINITION}<never, unknown>, {services_lit}> & {{"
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

	if !module_ids.is_empty() {
		lines.push(String::new());
		lines.push(format!(
			"type {GEN_EXTRACT}<T, U> = T extends U ? T : never;"
		));
		lines.push(format!(
			"type {GEN_SELECT_VIEW}<Exported, Pattern extends string> = Exported extends ReadonlyArray<infer Item> ? {GEN_EXTRACT}<Item, {{ readonly {VIEW_PATTERN_PROP_NAME}: Pattern }}> : Exported;"
		));
		lines.push(String::new());
		lines.push(
			"/** The output of a view's client loader; `undefined` for a view without one. */"
				.to_owned(),
		);
		lines.push(format!(
			"type {GEN_CLIENT_LOADER_SUCCESS}<View> = View extends {{"
		));
		lines.push(format!(
			"\treadonly {VIEW_CLIENT_LOADER_PROP_NAME}?: infer Loader;"
		));
		lines.push("}".to_owned());
		lines.push(format!(
			"\t? Loader extends (ctx: never) => {GEN_EFFECT}<infer Output, any, any>"
		));
		lines.push("\t\t? Output".to_owned());
		lines.push("\t\t: undefined".to_owned());
		lines.push("\t: undefined;".to_owned());
	}

	lines.push(String::new());
	if !selected_declarations.is_empty() {
		for decl in selected_declarations {
			lines.push(decl.declaration.clone());
		}
		lines.push(String::new());
	}

	lines.push(format!("type {GEN_VIEWS} = {{"));
	for (index, view) in views.iter().enumerate() {
		let own_inputs: Vec<&str> = [
			view.loader.and_then(|l| l.types.input.as_ref()),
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
			.loader
			.and_then(|l| l.types.output.as_ref())
			.map_or("undefined", |t| t.text.as_str());
		let chain_inputs: Vec<&str> = chains[index]
			.iter()
			.flat_map(|&anc| {
				[
					views[anc].loader.and_then(|l| l.types.input.as_ref()),
					views[anc].client_only_search_type,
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
		let client_loader_type = match view.client_view_file {
			Some(path) => {
				let ident = &module_ids[path];
				let pat_lit = serde_json::to_string(&view.pattern).expect("pattern serializes");
				let default_lit =
					serde_json::to_string(DEFAULT_EXPORT_NAME).expect("default literal serializes");
				format!(
					"{{ readonly success: {GEN_CLIENT_LOADER_SUCCESS}<{GEN_SELECT_VIEW}<(typeof {ident})[{default_lit}], {pat_lit}>> }}"
				)
			}
			None => "{ readonly success: undefined }".to_owned(),
		};
		let error_type = render_error_type(view.loader.and_then(|l| l.types.error.as_ref()));
		let transition_mode_lit = match view.transition_mode {
			TransitionMode::Blocking => {
				serde_json::to_string(TRANSITION_MODE_BLOCKING).expect("transition mode serializes")
			}
			TransitionMode::Immediate => serde_json::to_string(TRANSITION_MODE_IMMEDIATE)
				.expect("transition mode serializes"),
		};
		let has_server_loader_lit = view.loader.is_some();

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
		let client_loader_type = match not_found_view_file {
			Some(path) => {
				let ident = &module_ids[path];
				let pat_lit =
					serde_json::to_string(NOT_FOUND_VIEW_PATTERN).expect("pattern serializes");
				let default_lit =
					serde_json::to_string(DEFAULT_EXPORT_NAME).expect("default literal serializes");
				format!(
					"{{ readonly success: {GEN_CLIENT_LOADER_SUCCESS}<{GEN_SELECT_VIEW}<(typeof {ident})[{default_lit}], {pat_lit}>> }}"
				)
			}
			None => "{ readonly success: undefined }".to_owned(),
		};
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

	if public_assets.assets.is_empty() {
		lines.push(format!("type {GEN_ASSETS} = never;"));
	} else {
		let union = public_assets
			.assets
			.iter()
			.map(|asset| serde_json::to_string(&asset.source_key).expect("asset key serializes"))
			.collect::<Vec<_>>()
			.join(" | ");
		lines.push(format!("type {GEN_ASSETS} = {union};"));
	}
	lines.push(String::new());

	lines.push(format!(
		"declare module {} {{",
		serde_json::to_string(GENERATED_TYPES_MODULE_SPECIFIER).expect("specifier serializes")
	));
	lines.push(format!("\tinterface {GENERATED_TYPES_INTERFACE_NAME} {{"));
	if client_entry_file.is_some() {
		lines.push(format!(
			"\t\treadonly services: {GEN_CLIENT_SERVICES}<typeof {GEN_CLIENT_ENTRY}>;"
		));
	}
	lines.push(format!("\t\treadonly views: {GEN_VIEWS};"));
	if body.not_found_view.is_some() {
		lines.push(format!("\t\treadonly notFoundView: {GEN_NOT_FOUND_VIEW};"));
	}
	lines.push(format!("\t\treadonly apiEndpoints: {GEN_API_ENDPOINTS};"));
	lines.push(format!("\t\treadonly assets: {GEN_ASSETS};"));
	lines.push("\t}".to_owned());
	lines.push("}".to_owned());
	lines.push(String::new());
	Ok(lines.join("\n"))
}

/// Computes the sibling ambient declaration path for `ts_gen_out_file`
/// (for example `client/vorma.gen.ts` -> `client/vorma.gen.ambient.d.ts`).
pub(crate) fn ambient_types_path(ts_gen_out_file: &Path) -> PathBuf {
	let file_name = ts_gen_out_file
		.file_name()
		.and_then(|name| name.to_str())
		.unwrap_or(DEFAULT_TS_GEN_FILE_NAME);
	let stem = file_name
		.strip_suffix(".ts")
		.or_else(|| file_name.strip_suffix(".mts"))
		.unwrap_or(file_name);
	ts_gen_out_file.with_file_name(format!("{stem}{AMBIENT_TYPES_FILE_SUFFIX}"))
}

/// Renders the sibling ambient declaration file declaring `*.module.css`,
/// `*.css`, and every exact `@public/<key>` static public asset module.
///
/// This file intentionally contains no top-level `import` or `export` statements
/// so TypeScript treats its `declare module` blocks as ambient module
/// declarations even when `moduleDetection` is set to `"force"`.
pub(crate) fn render_ambient_types(public_assets: &StaticPublicAssetProjection) -> String {
	let mut lines: Vec<String> = vec![
		GENERATED_SOURCE_HEADER.to_owned(),
		String::new(),
		"interface ImportMetaEnv {".to_owned(),
		"\treadonly MODE: string;".to_owned(),
		"\treadonly DEV: boolean;".to_owned(),
		"\treadonly PROD: boolean;".to_owned(),
		"}".to_owned(),
		String::new(),
		"interface ImportMeta {".to_owned(),
		"\treadonly env: ImportMetaEnv;".to_owned(),
		"}".to_owned(),
		String::new(),
		format!("declare module \"*{CSS_MODULE_FILE_SUFFIX}\" {{"),
		"\tconst classes: Readonly<Record<string, string>>;".to_owned(),
		"\texport default classes;".to_owned(),
		"}".to_owned(),
		String::new(),
		format!("declare module \"*{CSS_FILE_SUFFIX}\" {{}}"),
	];

	for asset in &public_assets.assets {
		let specifier = serde_json::to_string(&format!(
			"{PUBLIC_ASSET_SPECIFIER_PREFIX}{}",
			asset.source_key
		))
		.expect("public specifier serializes");
		lines.push(String::new());
		lines.push(format!("declare module {specifier} {{"));
		lines.push("\tconst url: string;".to_owned());
		lines.push("\texport default url;".to_owned());
		lines.push("}".to_owned());
	}

	lines.push(String::new());
	lines.join("\n")
}

/// Atomically writes `vorma.gen.ts`, refusing to overwrite any existing file
/// that does not start with [`GENERATED_SOURCE_HEADER`], and skipping writes
/// when the contents are unchanged.
pub(crate) fn write_generated_types_atomically(
	file_path: &Path,
	source: &str,
) -> Result<(), BuildError> {
	match fs::read_to_string(file_path) {
		Ok(existing) => {
			let first_line = existing.lines().next().unwrap_or("");
			if first_line != GENERATED_SOURCE_HEADER {
				return Err(BuildError::TsGen(format!(
					"refusing to overwrite {}: file does not start with {:?}",
					file_path.display(),
					GENERATED_SOURCE_HEADER
				)));
			}
			if existing == source {
				return Ok(());
			}
		}
		Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
		Err(err) => return Err(BuildError::io(file_path, err)),
	}

	write_file_atomically(
		file_path,
		source.as_bytes(),
		WriteMode::IfChanged,
		BuildError::TsGen,
	)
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
	for (idx, line) in text.split('\n').enumerate() {
		if idx > 0 {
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

fn relative_module_specifier(from_file: &Path, to_file: &Path) -> String {
	let from_dir = from_file.parent().unwrap_or_else(|| Path::new("."));
	let from_norm = crate::config::normalize_lexical_path(from_dir);
	let to_norm = crate::config::normalize_lexical_path(to_file);

	let from_parts: Vec<Component<'_>> = from_norm.components().collect();
	let to_parts: Vec<Component<'_>> = to_norm.components().collect();
	let mut common = 0;
	while common < from_parts.len()
		&& common < to_parts.len()
		&& from_parts[common] == to_parts[common]
	{
		common += 1;
	}
	let mut rel = Vec::new();
	for _ in common..from_parts.len() {
		rel.push("..".to_owned());
	}
	for comp in &to_parts[common..] {
		rel.push(comp.as_os_str().to_string_lossy().into_owned());
	}
	let joined = rel.join("/");
	if joined.starts_with("./") || joined.starts_with("../") {
		joined
	} else {
		format!("./{joined}")
	}
}

fn validate_client_entry_default_export(entry_path: &Path) -> Result<(), BuildError> {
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
		return Err(BuildError::TsGen(format!(
			"client.entry_file ({}) must default-export the value returned by {CLIENT_FACTORY_EXPORT_NAME}(...) (for example `export default client;`) so that TypeScript can infer ClientServices through {DEFAULT_TS_GEN_FILE_NAME}",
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
