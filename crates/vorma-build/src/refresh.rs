//! Development-only integration with the renderers' refresh runtimes.
//! Collect families lazily from the exact ESM instances of a committed frame.
//! Import, prefetch and abandoned navigations never publish component updates.

use crate::config::RefreshRenderer;
use crate::contract::*;
use anyhow::anyhow;
use rolldown_common::{ModuleType, Output, OutputChunk, side_effects::HookSideEffects};
use rolldown_plugin::{
	HookLoadArgs, HookLoadOutput, HookLoadReturn, HookResolveIdArgs, HookResolveIdOutput,
	HookResolveIdReturn, HookTransformArgs, HookTransformOutput, HookTransformReturn, HookUsage,
	Plugin, PluginContext, SharedLoadPluginContext, SharedTransformPluginContext,
};
use std::borrow::Cow;
use std::sync::Arc;

#[derive(Debug)]
pub(crate) struct RefreshPlugin {
	pub(crate) entry: String,
	pub(crate) renderer: RefreshRenderer,
}

impl Plugin for RefreshPlugin {
	fn name(&self) -> Cow<'static, str> {
		Cow::Borrowed(REFRESH_PLUGIN_NAME)
	}
	fn register_hook_usage(&self) -> HookUsage {
		HookUsage::ResolveId
			| HookUsage::Load
			| HookUsage::Transform
			| HookUsage::RenderChunk
			| HookUsage::GenerateBundle
	}

	async fn transform(
		&self,
		_ctx: SharedTransformPluginContext,
		args: &HookTransformArgs<'_>,
	) -> HookTransformReturn {
		if args.id != self.entry {
			return Ok(None);
		}
		// React must see its hook before react-dom evaluates.
		let mut source = string_wizard::MagicString::new(args.code.as_str());
		let runtime = serde_json::to_string(REFRESH_RUNTIME_ID)?;
		source.prepend(format!("import {runtime};\n"));
		Ok(Some(HookTransformOutput {
			code: Some(source.to_string()),
			map: source
				.source_map(string_wizard::SourceMapOptions {
					hires: string_wizard::Hires::Boundary,
					include_content: false,
					source: Arc::from(args.id),
				})
				.into(),
			..Default::default()
		}))
	}

	async fn resolve_id(
		&self,
		ctx: &PluginContext,
		args: &HookResolveIdArgs<'_>,
	) -> HookResolveIdReturn {
		if args.importer == Some(REFRESH_RUNTIME_ID) {
			let resolved = ctx
				.resolve(args.specifier, Some(&self.entry), None)
				.await?
				.map_err(|error| {
					anyhow!(
						"live_view_updates requires {:?} in the client development dependencies: {error}",
						args.specifier
					)
				})?;
			return Ok(Some(HookResolveIdOutput::from_resolved_id(resolved)));
		}
		if args.specifier != REFRESH_RUNTIME_ID {
			return Ok(None);
		}
		if args.importer.is_some() && args.importer != Some(self.entry.as_str()) {
			return Err(anyhow!("reserved module {REFRESH_RUNTIME_ID}"));
		}
		Ok(Some(HookResolveIdOutput {
			id: REFRESH_RUNTIME_ID.into(),
			side_effects: Some(HookSideEffects::NoTreeshake),
			..Default::default()
		}))
	}

	async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
		if args.id != REFRESH_RUNTIME_ID {
			return Ok(None);
		}
		let runtime = match self.renderer {
			RefreshRenderer::React => react_refresh_script(),
			RefreshRenderer::EffectUi => effect_refresh_script(),
		};
		Ok(Some(HookLoadOutput {
			code: runtime.into(),
			module_type: Some(ModuleType::Js),
			..Default::default()
		}))
	}

	async fn render_chunk(
		&self,
		_ctx: &PluginContext,
		args: &rolldown_plugin::HookRenderChunkArgs<'_>,
	) -> rolldown_plugin::HookRenderChunkReturn {
		if args
			.chunk
			.exports
			.iter()
			.any(|name| name.as_str() == REFRESH_COLLECTOR)
		{
			return Err(anyhow!("reserved development export {REFRESH_COLLECTOR}"));
		}
		if self.renderer == RefreshRenderer::EffectUi {
			// The emitted source map is available only in generate_bundle.
			return Ok(None);
		}
		let mut code = string_wizard::MagicString::new(args.code.as_str());
		let prefix = binding_prefix(&args.code);
		let mut families = String::from("[");
		let mut react_hooks = false;
		// Key each family by its owning module. Adding or removing a dependency
		// can change the chunk's membership without changing any component.
		let modules = &args.chunk.modules;
		for (id, module) in modules.keys.iter().zip(&modules.values) {
			let Some(rendered) = module.code() else {
				continue;
			};
			if ![REACT_REFRESH_REG, REACT_REFRESH_SIG]
				.iter()
				.any(|property| rendered.contains(property))
			{
				continue;
			}
			let owner = blake3::hash(id.as_str().as_bytes());
			react_hooks |= collect_react_families(&rendered, owner, &mut families)?;
		}
		families.push(']');
		if react_hooks {
			let runtime = args
				.chunks
				.values()
				.find(|chunk| {
					chunk
						.facade_module_id
						.as_ref()
						.is_some_and(|id| id.as_str() == REFRESH_RUNTIME_ID)
				})
				.ok_or_else(|| anyhow!("missing React refresh runtime chunk"))?;
			let import = chunk_specifier(&runtime.filename);
			code.prepend(format!(
				r#"
import {{ {REACT_REFRESH_BIND} as {prefix}Bind }} from {import};
{prefix}Bind(import.meta);
"#
			));
		}
		let imports = args
			.chunk
			.imports
			.iter()
			.filter(|dependency| args.chunks.contains_key(*dependency))
			.map(|dependency| dependency.as_str());
		code.append(Collector { prefix, families }.render(imports));
		Ok(Some(rolldown_plugin::HookRenderChunkOutput {
			code: code.to_string(),
			map: rolldown_plugin::HookTransformOutputMap::from_if_enabled(
				args.options.sourcemap.is_some(),
				|| {
					code.source_map(string_wizard::SourceMapOptions {
						hires: string_wizard::Hires::Boundary,
						include_content: false,
						source: Arc::from(args.chunk.filename.as_str()),
					})
				},
			),
		}))
	}

	async fn generate_bundle(
		&self,
		_ctx: &PluginContext,
		args: &mut rolldown_plugin::HookGenerateBundleArgs<'_>,
	) -> rolldown_plugin::HookNoopReturn {
		if self.renderer == RefreshRenderer::React {
			return Ok(());
		}
		let chunks: std::collections::BTreeSet<_> = args
			.bundle
			.iter()
			.filter_map(|asset| match asset {
				Output::Chunk(chunk) => Some(chunk.filename.clone()),
				Output::Asset(_) => None,
			})
			.collect();
		for asset in &mut *args.bundle {
			let Output::Chunk(chunk) = asset else {
				continue;
			};
			let chunk = Arc::make_mut(chunk);
			let allocator = oxc_allocator::Allocator::default();
			let parsed =
				oxc_parser::Parser::new(&allocator, &chunk.code, oxc_span::SourceType::mjs())
					.parse();
			if !parsed.diagnostics.is_empty() {
				return Err(anyhow!("cannot identify live component declarations"));
			}
			let families = effect_families(chunk, &parsed.program)?;
			let imports = chunk
				.imports
				.iter()
				.filter(|dependency| chunks.contains(*dependency))
				.map(|dependency| dependency.as_str());
			let suffix = Collector {
				prefix: binding_prefix(&chunk.code),
				families,
			}
			.render(imports);
			// Add only unmapped lines after all mapped code.
			let end = effect_collector_offset(&parsed.program);
			chunk.code.insert_str(end, &suffix);
		}
		Ok(())
	}
}

fn effect_collector_offset(program: &oxc_ast::ast::Program<'_>) -> usize {
	let code = program.source_text;
	// Rolldown can percent-encode the URL. The parsed comment identifies the
	// directive even at byte zero and excludes text inside template literals.
	if let Some(comment) = program.comments.last()
		&& comment.is_line()
		&& comment
			.span
			.source_text(code)
			.starts_with(SOURCEMAP_URL_COMMENT)
		&& code[comment.span.end as usize..].trim().is_empty()
	{
		return comment.span.start as usize;
	}
	code.len()
}

// Rolldown has already linked the chunk, so it cannot rename injected
// references, including collector parameters that might hide a family.
fn binding_prefix(code: &str) -> String {
	let mut prefix = REFRESH_BINDING_PREFIX.to_owned();
	while code.contains(&prefix) {
		prefix.push('$');
	}
	prefix
}

fn chunk_specifier(filename: &str) -> String {
	serde_json::to_string(&format!("./{filename}")).expect("chunk specifier serializes")
}

// Collectors take a map to handle shared chunks and cycles without
// retaining every evaluation or depending on import completion order.
struct Collector {
	prefix: String,
	families: String,
}

impl Collector {
	fn render<'a>(self, imports: impl Iterator<Item = &'a str>) -> String {
		let Self { prefix, families } = self;
		let graph = format!("{prefix}Graph");
		let collector = format!("{prefix}Collect");
		let mut code = String::new();
		let mut collect = String::new();
		for (index, dependency) in imports.enumerate() {
			let import = chunk_specifier(dependency);
			code.push_str(&format!(
				"\nimport {{ {REFRESH_COLLECTOR} as {prefix}{index} }} from {import};"
			));
			collect.push_str(&format!("\n\t{prefix}{index}({graph});"));
		}
		format!(
			r#"{code}
function {collector}({graph}) {{
	if ({graph}.has(import.meta.url)) return;
	{graph}.set(import.meta.url, {families});{collect}
}}
export {{ {collector} as {REFRESH_COLLECTOR} }};
"#
		)
	}
}

#[derive(Default)]
struct ReactHooks {
	used: bool,
}

impl<'a> oxc_ast_visit::Visit<'a> for ReactHooks {
	fn visit_call_expression(&mut self, call: &oxc_ast::ast::CallExpression<'a>) {
		use oxc_ast::ast::Expression;
		if let Expression::StaticMemberExpression(member) = &call.callee
			&& matches!(member.object, Expression::ImportMeta(_))
			&& matches!(
				member.property.name.as_str(),
				REACT_REFRESH_REG | REACT_REFRESH_SIG
			) {
			self.used = true;
		} else {
			oxc_ast_visit::walk::walk_call_expression(self, call);
		}
	}
}

/// Inspect emitted declarations without evaluating application code. The
/// renderer recognizes its components by brand at runtime. Reading bindings
/// only after module evaluation keeps ESM cycles valid.
fn collect_react_families(
	code: &str,
	owner: blake3::Hash,
	output: &mut String,
) -> anyhow::Result<bool> {
	use oxc_ast::ast::{Argument, Expression, Statement};
	use oxc_ast_visit::Visit;
	let allocator = oxc_allocator::Allocator::default();
	let parsed = oxc_parser::Parser::new(&allocator, code, oxc_span::SourceType::mjs()).parse();
	if !parsed.diagnostics.is_empty() {
		return Err(anyhow!("cannot identify live component declarations"));
	}
	let mut hooks = ReactHooks::default();
	let owner = owner.to_hex();
	hooks.visit_program(&parsed.program);
	for statement in &parsed.program.body {
		if let Statement::ExpressionStatement(expr) = statement
			&& let Expression::CallExpression(call) = &expr.expression
			&& let Expression::StaticMemberExpression(member) = &call.callee
			&& matches!(member.object, Expression::ImportMeta(_))
			&& member.property.name.as_str() == REACT_REFRESH_REG
			&& let [
				Argument::Identifier(binding),
				Argument::StringLiteral(literal),
			] = call.arguments.as_slice()
		{
			let name = literal
				.value
				.as_str()
				.ok_or_else(|| anyhow!("invalid React component name"))?;
			let key = serde_json::to_string(&format!("{}:{name}", &owner[..24]))?;
			// The local name may repeat across modules. OXC's linked
			// registration variable already identifies the exact value.
			output.push_str(&format!("[{key}, {}],", binding.name));
		}
	}
	Ok(hooks.used)
}

// Effect components are recognized by the renderer after evaluation. Their
// identity must follow the original binding, even when a new dependency makes
// Rolldown rename an unchanged sibling from e.g. graph$1 to graph$2.
fn effect_families(
	chunk: &OutputChunk,
	program: &oxc_ast::ast::Program<'_>,
) -> anyhow::Result<String> {
	use oxc_ast::ast::{Declaration, Statement};
	let mut bindings = Vec::new();
	for statement in &program.body {
		let variables = match statement {
			Statement::VariableDeclaration(variables) => variables,
			Statement::ExportDeclaration(export) => match &export.declaration {
				Declaration::VariableDeclaration(variables) => variables,
				_ => continue,
			},
			_ => continue,
		};
		for declarator in &variables.declarations {
			bindings.extend(declarator.id.get_binding_identifiers());
		}
	}
	if bindings.is_empty() {
		return Ok("[]".to_owned());
	}
	let map = chunk
		.map
		.as_ref()
		.ok_or_else(|| anyhow!("missing development source map for {}", chunk.filename))?;
	let lookup = map.generate_lookup_table();
	let mut output = String::from("[");
	let (mut offset, mut line, mut column) = (0, 0, 0);
	bindings.sort_unstable_by_key(|binding| binding.span.start);
	for binding in bindings {
		let next = binding.span.start as usize;
		// OXC spans are bytes, source map columns are UTF-16 code units.
		for unit in chunk.code[offset..next].encode_utf16() {
			if unit == u16::from(b'\n') {
				line += 1;
				column = 0;
			} else {
				column += 1;
			}
		}
		offset = next;
		let Some(token) = map.lookup_source_view_token(&lookup, line, column) else {
			continue;
		};
		let Some(source) = token.get_source() else {
			continue;
		};
		let owner = blake3::hash(source.as_bytes()).to_hex();
		let id = binding.name.as_str();
		let name = token.get_name().unwrap_or(id);
		let key = serde_json::to_string(&format!("{}:{name}", &owner[..24]))?;
		output.push_str(&format!("[{key}, {id}],"));
	}
	output.push(']');
	Ok(output)
}
