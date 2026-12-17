//! LightningCSS bundling, CSS Modules, `@public/` URL rewriting, and Rolldown CSS plugin.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::anyhow;
use cssparser::{ParseErrorKind, Parser as CssParser, ParserInput, Token as CssParserToken};
use lightningcss::bundler::{Bundler as CssBundler, FileProvider};
use lightningcss::css_modules;
use lightningcss::properties::custom::{Function as CssFunction, Token as CssToken, TokenOrValue};
use lightningcss::rules::{CssRule, CssRuleList};
use lightningcss::selector::{
	Component as CssSelectorComponent, Selector as CssSelector, SelectorList as CssSelectorList,
};
use lightningcss::stylesheet::{MinifyOptions, ParserOptions, PrinterOptions, StyleSheet};
use lightningcss::values::image::Image as CssImage;
use lightningcss::values::syntax::ParsedComponent;
use lightningcss::values::url::Url as CssUrl;
use lightningcss::visit_types;
use lightningcss::visitor::{Visit, VisitTypes, Visitor};
use oxc_ast::ast::{
	BindingPattern, ChainElement, Expression, ImportDeclarationSpecifier, PropertyKey, Statement,
	UnaryOperator,
};
use oxc_ast_visit::Visit as VisitJs;
use rolldown_common::{
	ImportAttributes, ImportKind, ImportRecordMeta, ModuleIdx, ModuleTable, ModuleType, Output,
	OutputAsset, side_effects::HookSideEffects,
};
use rolldown_plugin::{
	HookLoadArgs, HookLoadOutput, HookLoadReturn, HookNoopReturn, HookResolveIdArgs,
	HookResolveIdOutput, HookResolveIdReturn, HookTransformAstArgs, HookTransformAstReturn,
	HookUsage, Plugin, PluginContext, PluginHookMeta, PluginOrder, SharedLoadPluginContext,
};

use crate::contract::{
	CSS_FILE_SUFFIX, CSS_MODULE_FILE_SUFFIX, CSS_PLUGIN_NAME, PUBLIC_ASSET_SPECIFIER_PREFIX,
	VIRTUAL_CSS_FROM_QUERY, VIRTUAL_CSS_MOD_PREFIX, VIRTUAL_CSS_PREFIX,
	inline_lazy_stylesheet_loader, lazy_stylesheet_loader_file_name, lazy_stylesheet_loader_module,
};
use crate::error::BuildError;
use crate::public_assets::{StaticPublicAssetProjection, to_published_file_url};

/// Result of compiling one CSS entrypoint with LightningCSS.
#[derive(Clone, Debug)]
struct BundledCss {
	code: String,
	exports: BTreeMap<String, String>,
	css_module_exports: Option<css_modules::CssModuleExports>,
	sources: BTreeSet<PathBuf>,
}

/// Stored pre-pruning CSS Module compilation result for post-parse pruning.
#[derive(Clone, Debug)]
struct CompiledCssModule {
	source_path: PathBuf,
	code: String,
	exports: css_modules::CssModuleExports,
	minify: bool,
}

/// Statically observed usage of one imported CSS Module specifier inside a JS/TS module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CssModuleSpecifierUsage {
	/// Every reference accessed only statically known export names.
	Static(BTreeSet<String>),
	/// At least one reference escaped or used dynamic property access; keep all classes.
	Opaque,
}

impl CssModuleSpecifierUsage {
	fn merge(&mut self, other: Self) {
		match (&mut *self, other) {
			(Self::Opaque, _) => {}
			(_, Self::Opaque) => *self = Self::Opaque,
			(Self::Static(existing), Self::Static(extra)) => existing.extend(extra),
		}
	}
}

/// One emitted CSS file recorded by [`VormaCssPlugin`].
#[derive(Clone, Debug)]
pub(crate) struct CompiledCssArtifact {
	pub(crate) file_name: String,
	pub(crate) url: String,
	pub(crate) hash_hex: String,
	pub(crate) code: String,
}

/// Shared state accumulated by [`VormaCssPlugin`] during one Rolldown build pass.
#[derive(Debug, Default)]
pub(crate) struct CssBuildTracker {
	pub(crate) parsed_modules: Vec<ModuleIdx>,
	required_externals: BTreeMap<ModuleIdx, Vec<RequiredExternal>>,
	/// Include nested @import sources in the invalidation set of every CSS root.
	sources_by_css_root: BTreeMap<String, BTreeSet<PathBuf>>,
	/// Static imports in source order for each parsed module.
	pub(crate) imports: BTreeMap<String, Vec<String>>,
	/// Dynamic imports in source order for each parsed module.
	pub(crate) dynamic_imports: BTreeMap<String, Vec<String>>,
	/// Canonical CSS path -> compiled output CSS artifact.
	pub(crate) compiled: BTreeMap<String, CompiledCssArtifact>,
	/// Canonical CSS Module path -> pre-pruning compiled module details.
	compiled_modules: BTreeMap<String, CompiledCssModule>,
	/// `(importer_module_id, raw_specifier)` -> canonical CSS Module path.
	resolved_css_module_imports: BTreeMap<(String, String), String>,
	/// Module IDs analyzed by [`VormaCssPlugin::transform_ast`].
	analyzed_modules: BTreeSet<String>,
	/// `(importer_module_id, raw_specifier)` -> observed static vs opaque usage.
	specifier_usage: BTreeMap<(String, String), CssModuleSpecifierUsage>,
	/// Watched CSS source files encountered during bundling.
	pub(crate) watched_files: BTreeSet<PathBuf>,
	/// The loader and its importers when multiple chunks use dynamic imports
	/// or a single importer could shadow `globalThis`.
	pub(crate) lazy_loader: Option<LazyStylesheetLoader>,
}

#[derive(Debug)]
pub(crate) struct LazyStylesheetLoader {
	file_name: &'static str,
	pub(crate) url: String,
	pub(crate) importers: BTreeSet<String>,
}

impl LazyStylesheetLoader {
	fn new(asset_base_url: &str) -> Self {
		let file_name = lazy_stylesheet_loader_file_name();
		Self {
			url: to_published_file_url(asset_base_url, file_name),
			file_name,
			importers: BTreeSet::new(),
		}
	}

	// Rendered imports promise immutable bytes at this content-addressed URL.
	// Output hooks can change both the bundle and the files written by Rolldown.
	pub(crate) fn verify_output(
		&self,
		outputs: &[Output],
		public_dir: &Path,
	) -> Result<(), BuildError> {
		let mut matching = outputs
			.iter()
			.filter(|output| output.filename() == self.file_name);
		let source = lazy_stylesheet_loader_module().as_bytes();
		if !matches!(matching.next(), Some(Output::Asset(asset)) if asset.source.as_bytes() == source)
			|| matching.next().is_some()
		{
			return Err(BuildError::Bundle(format!(
				"expected exactly one unchanged stylesheet loader {:?}",
				self.file_name
			)));
		}
		let path = public_dir.join(self.file_name);
		if fs::read(&path).map_err(|err| BuildError::io(&path, err))? != source {
			return Err(BuildError::Bundle(format!(
				"stylesheet loader {:?} changed on disk",
				self.file_name
			)));
		}
		Ok(())
	}
}

#[derive(Debug, PartialEq, Eq)]
struct RequiredExternal {
	specifier: String,
	kind: ImportKind,
	attributes: ImportAttributes,
}

/// Edges of the invalidated subgraph. A change to these edges needs a new
/// resolver snapshot and fresh plugin state, including the watch inventory.
pub(crate) struct InvalidatedModules {
	pub(crate) ids: BTreeSet<String>,
	imports: BTreeMap<String, Vec<String>>,
	dynamic_imports: BTreeMap<String, Vec<String>>,
	css_sources: BTreeMap<String, BTreeSet<PathBuf>>,
}

impl InvalidatedModules {
	pub(crate) fn changed_edges(&self, tracker: &CssBuildTracker) -> bool {
		let imports_differ_fn = |id: &String| {
			self.imports.get(id) != tracker.imports.get(id)
				|| self.dynamic_imports.get(id) != tracker.dynamic_imports.get(id)
		};
		self.ids.iter().any(imports_differ_fn) || self.css_sources != tracker.sources_by_css_root
	}
}

impl CssBuildTracker {
	/// Rolldown populates the import records after `moduleParsed`. The resolved
	/// IDs alone collapse optional and required imports of the same module.
	pub(crate) fn update_required_externals(&mut self, modules: &ModuleTable) -> bool {
		let mut changed = false;
		for &index in &self.parsed_modules {
			let required: Vec<_> = modules[index]
				.import_records()
				.iter()
				.filter(|record| {
					!record.meta.contains(ImportRecordMeta::InTryCatchBlock)
						&& record
							.resolved_module
							.is_some_and(|target| modules[target].as_external().is_some())
				})
				.map(|record| RequiredExternal {
					specifier: record.module_request.to_string(),
					kind: record.kind,
					attributes: record.attributes.clone(),
				})
				.collect();
			if required.is_empty() {
				changed |= self.required_externals.remove(&index).is_some();
			} else if self.required_externals.get(&index) != Some(&required) {
				self.required_externals.insert(index, required);
				changed = true;
			}
		}
		changed
	}

	pub(crate) fn invalidate(&mut self, edits: &[PathBuf]) -> Option<InvalidatedModules> {
		let mut ids = BTreeSet::new();
		for path in edits {
			// A rename can remove this ID and change its importer in one batch.
			// Let a fresh scan discover the replacement from the entry points.
			if !path.is_file() {
				return None;
			}
			let name = path.to_str()?;
			if self.imports.contains_key(name) {
				ids.insert(name.to_owned());
				continue;
			}
			let mut found = false;
			for (root, sources) in &self.sources_by_css_root {
				if !sources.contains(path) {
					continue;
				}
				self.compiled.remove(root);
				self.compiled_modules.remove(root);
				for id in self
					.imports
					.keys()
					.filter(|id| css_module_path(id) == Some(root.as_str()))
				{
					ids.insert(id.clone());
					found = true;
				}
			}
			if !found {
				return None;
			}
		}
		if ids.is_empty() {
			return None;
		}
		self.parsed_modules.clear();
		self.lazy_loader = None;
		self.specifier_usage
			.retain(|(importer, _), _| !ids.contains(importer));
		self.resolved_css_module_imports
			.retain(|(importer, _), _| !ids.contains(importer));
		self.analyzed_modules.retain(|id| !ids.contains(id));
		let imports = ids
			.iter()
			.filter_map(|id| Some((id.clone(), self.imports.get(id)?.clone())))
			.collect();
		let dynamic_imports = ids
			.iter()
			.filter_map(|id| Some((id.clone(), self.dynamic_imports.remove(id)?)))
			.collect();
		Some(InvalidatedModules {
			ids,
			imports,
			dynamic_imports,
			css_sources: self.sources_by_css_root.clone(),
		})
	}
}

/// Returns reachable static chunks in preload order. Dynamic imports begin a separate graph.
pub(crate) fn static_chunk_imports<'a, I: IntoIterator<Item = &'a str>>(
	entry: &'a str,
	read_imports_fn: impl Fn(&'a str) -> I,
) -> Vec<&'a str> {
	let mut seen = BTreeSet::from([entry]);
	let mut queue = VecDeque::from([entry]);
	let mut ordered = Vec::new();
	while let Some(id) = queue.pop_front() {
		ordered.push(id);
		for child in read_imports_fn(id) {
			if seen.insert(child) {
				queue.push_back(child);
			}
		}
	}
	ordered
}

pub(crate) fn css_module_path(id: &str) -> Option<&str> {
	id.strip_prefix(VIRTUAL_CSS_MOD_PREFIX).or_else(|| {
		id.strip_prefix(VIRTUAL_CSS_PREFIX)?
			.rsplit_once(VIRTUAL_CSS_FROM_QUERY)
			.map(|(path, _)| path)
	})
}

impl CssBuildTracker {
	/// Follow source import order to preserve the cascade, independently of chunk placement.
	pub(crate) fn entry_stylesheets<'a>(
		&'a self,
		entry: Option<&'a str>,
		included: &BTreeSet<&str>,
	) -> Vec<&'a CompiledCssArtifact> {
		let mut pending: Vec<_> = entry.into_iter().collect();
		let mut visited = BTreeSet::new();
		let mut seen_urls = BTreeSet::new();
		let mut styles = Vec::new();
		while let Some(id) = pending.pop() {
			if !visited.insert(id) {
				continue;
			}
			if let Some(path) = css_module_path(id) {
				if included.contains(id)
					&& let Some(artifact) = self.compiled.get(path)
					&& seen_urls.insert(&artifact.url)
				{
					styles.push(artifact);
				}
			} else if let Some(imports) = self.imports.get(id) {
				pending.extend(imports.iter().rev().map(String::as_str));
			}
		}
		styles
	}
}

struct PublicUrlRewriter<'a> {
	urls_by_key: &'a BTreeMap<String, String>,
}

impl PublicUrlRewriter<'_> {
	fn rewrite_public_ref(&mut self, raw: &str) -> Result<Option<String>, String> {
		if let Some(rest) = raw.strip_prefix(PUBLIC_ASSET_SPECIFIER_PREFIX) {
			let (encoded_key, suffix) = split_url_suffix(rest);
			let decoded_key = primitives_rs::encoding::percent::decode_percent_text(encoded_key)
				.map_err(|err| {
					format!("invalid percent-encoding in @public URL {encoded_key:?}: {err}")
				})?;
			let published = self.urls_by_key.get(decoded_key.as_ref()).ok_or_else(|| {
				format!("unknown @public asset referenced in CSS: {decoded_key:?}")
			})?;
			let rewritten = if suffix.is_empty() {
				published.clone()
			} else {
				format!("{published}{suffix}")
			};
			return Ok(Some(rewritten));
		}
		if raw.contains(PUBLIC_ASSET_SPECIFIER_PREFIX) {
			return Err(unreplaced_public_ref_error(raw));
		}
		Ok(None)
	}

	fn visit_parsed_component<'i>(
		&mut self,
		component: &mut ParsedComponent<'i>,
	) -> Result<(), String> {
		match component {
			ParsedComponent::Url(url) => self.visit_url(url),
			ParsedComponent::Image(image) => self.visit_image(image),
			ParsedComponent::TokenList(tokens) => tokens.visit(self),
			ParsedComponent::Repeated { components, .. } => {
				for item in components {
					self.visit_parsed_component(item)?;
				}
				Ok(())
			}
			_ => Ok(()),
		}
	}
}

impl<'i> Visitor<'i> for PublicUrlRewriter<'_> {
	type Error = String;

	fn visit_types(&self) -> VisitTypes {
		visit_types!(URLS | IMAGES | FUNCTIONS | RULES)
	}

	fn visit_rule(&mut self, rule: &mut CssRule<'i>) -> Result<(), Self::Error> {
		if let CssRule::Property(property) = rule
			&& let Some(initial_value) = &mut property.initial_value
		{
			self.visit_parsed_component(initial_value)?;
		}
		rule.visit_children(self)
	}

	fn visit_url(&mut self, url: &mut CssUrl<'i>) -> Result<(), Self::Error> {
		if let Some(rewritten) = self.rewrite_public_ref(url.url.as_ref())? {
			url.url = rewritten.into();
		}
		Ok(())
	}

	fn visit_image(&mut self, image: &mut CssImage<'i>) -> Result<(), Self::Error> {
		// `ImageSetOption::image` carries `#[skip_type]` in LightningCSS, so
		// `ImageSet::CHILD_TYPES` omits `URLS`/`IMAGES`; traverse `ImageSet`
		// options explicitly.
		match image {
			CssImage::Url(url) => self.visit_url(url),
			CssImage::ImageSet(set) => {
				for option in &mut set.options {
					self.visit_image(&mut option.image)?;
				}
				Ok(())
			}
			_ => image.visit_children(self),
		}
	}

	fn visit_function(&mut self, function: &mut CssFunction<'i>) -> Result<(), Self::Error> {
		if is_url_or_image_set_fn(&function.name.0) {
			for token in &mut function.arguments.0 {
				if let TokenOrValue::Token(CssToken::String(value)) = token
					&& let Some(rewritten) = self.rewrite_public_ref(value.as_ref())?
				{
					*value = rewritten.into();
				}
			}
		}
		function.visit_children(self)
	}
}

fn is_url_or_image_set_fn(name: &str) -> bool {
	name.eq_ignore_ascii_case("url")
		|| name.eq_ignore_ascii_case("image-set")
		|| name.eq_ignore_ascii_case("-webkit-image-set")
}

fn unreplaced_public_ref_error(raw: &str) -> String {
	format!(
		"unreplaced static public asset reference {raw:?} in CSS; write {}<key> as the entire URL of url() or as an image in image-set()",
		PUBLIC_ASSET_SPECIFIER_PREFIX,
	)
}

/// Checks that no `@public/` reference survived CSS rewriting inside `url()`,
/// `image-set()`, `-webkit-image-set()`, or unquoted CSS tokens, while
/// permitting ordinary CSS string literals (such as `content: "@public/note"`)
/// and CSS comments.
fn check_no_unreplaced_public_references(css: &str) -> Result<(), String> {
	let mut input = ParserInput::new(css);
	let mut parser = CssParser::new(&mut input);
	let mut unquoted = String::with_capacity(css.len());
	scan_css_tokens(&mut parser, false, &mut unquoted)?;

	if let Some(pos) = unquoted.find(PUBLIC_ASSET_SPECIFIER_PREFIX) {
		let token_start = unquoted[..pos]
			.rmatch_indices(|ch: char| {
				ch.is_whitespace() || matches!(ch, ';' | '{' | '}' | ',' | '(' | ')')
			})
			.next()
			.map_or(0, |(index, delimiter)| index + delimiter.len());
		let token_end = unquoted[pos..]
			.find(|ch: char| ch.is_whitespace() || matches!(ch, ';' | '{' | '}' | ',' | '(' | ')'))
			.map_or(unquoted.len(), |offset| pos + offset);
		let token = &unquoted[token_start..token_end];
		return Err(unreplaced_public_ref_error(token));
	}
	Ok(())
}

fn scan_css_tokens(
	parser: &mut CssParser<'_, '_>,
	in_url_fn: bool,
	unquoted: &mut String,
) -> Result<(), String> {
	while let Ok(token) = parser.next_including_whitespace() {
		match token {
			CssParserToken::QuotedString(value) | CssParserToken::BadString(value) => {
				if in_url_fn && value.contains(PUBLIC_ASSET_SPECIFIER_PREFIX) {
					return Err(unreplaced_public_ref_error(value.as_ref()));
				}
				unquoted.push(' ');
			}
			CssParserToken::UnquotedUrl(value) | CssParserToken::BadUrl(value) => {
				if value.contains(PUBLIC_ASSET_SPECIFIER_PREFIX) {
					return Err(unreplaced_public_ref_error(value.as_ref()));
				}
				unquoted.push(' ');
			}
			CssParserToken::Function(name) => {
				let child_is_url_fn = is_url_or_image_set_fn(name.as_ref());
				unquoted.push_str(name.as_ref());
				unquoted.push('(');
				parser
					.parse_nested_block(|nested| {
						scan_css_tokens(nested, child_is_url_fn, unquoted)
							.map_err(|msg| nested.new_custom_error::<_, String>(msg))
					})
					.map_err(|err| match err.kind {
						ParseErrorKind::Custom(msg) => msg,
						other => format!("CSS token scan failed: {other:?}"),
					})?;
				unquoted.push(')');
			}
			CssParserToken::ParenthesisBlock
			| CssParserToken::SquareBracketBlock
			| CssParserToken::CurlyBracketBlock => {
				let (open, close) = match token {
					CssParserToken::ParenthesisBlock => ('(', ')'),
					CssParserToken::SquareBracketBlock => ('[', ']'),
					_ => ('{', '}'),
				};
				unquoted.push(open);
				parser
					.parse_nested_block(|nested| {
						scan_css_tokens(nested, false, unquoted)
							.map_err(|msg| nested.new_custom_error::<_, String>(msg))
					})
					.map_err(|err| match err.kind {
						ParseErrorKind::Custom(msg) => msg,
						other => format!("CSS token scan failed: {other:?}"),
					})?;
				unquoted.push(close);
			}
			CssParserToken::AtKeyword(name) => {
				unquoted.push('@');
				unquoted.push_str(name.as_ref());
			}
			CssParserToken::Ident(name) => unquoted.push_str(name.as_ref()),
			CssParserToken::Hash(name) | CssParserToken::IDHash(name) => {
				unquoted.push('#');
				unquoted.push_str(name.as_ref());
			}
			CssParserToken::Delim(ch) => unquoted.push(*ch),
			CssParserToken::Dimension { unit, .. } => unquoted.push_str(unit.as_ref()),
			CssParserToken::WhiteSpace(_) | CssParserToken::Comment(_) => unquoted.push(' '),
			CssParserToken::Colon => unquoted.push(':'),
			CssParserToken::Semicolon => unquoted.push(';'),
			CssParserToken::Comma => unquoted.push(','),
			CssParserToken::Number { .. }
			| CssParserToken::Percentage { .. }
			| CssParserToken::IncludeMatch
			| CssParserToken::DashMatch
			| CssParserToken::PrefixMatch
			| CssParserToken::SuffixMatch
			| CssParserToken::SubstringMatch
			| CssParserToken::CDO
			| CssParserToken::CDC
			| CssParserToken::CloseParenthesis
			| CssParserToken::CloseSquareBracket
			| CssParserToken::CloseCurlyBracket => unquoted.push(' '),
		}
	}
	Ok(())
}

/// Splits any trailing `?query` or `#fragment` from an `@public/...` CSS URL.
fn split_url_suffix(rest: &str) -> (&str, &str) {
	match rest.find(['?', '#']) {
		Some(index) => (&rest[..index], &rest[index..]),
		None => (rest, ""),
	}
}

/// Compiles one CSS file with LightningCSS, resolving `@import`, rewriting
/// `url("@public/...")` references, optionally enabling CSS Modules, and
/// optionally minifying the output.
fn bundle_css_file(
	entry: &Path,
	module_config: Option<css_modules::Config>,
	minify: bool,
	urls_by_key: &BTreeMap<String, String>,
) -> Result<BundledCss, BuildError> {
	let fs_provider = FileProvider::new();
	let parser_options = ParserOptions {
		css_modules: module_config,
		..ParserOptions::default()
	};
	let mut bundler = CssBundler::new(&fs_provider, None, parser_options);
	let mut stylesheet = bundler.bundle(entry).map_err(|err| BuildError::Css {
		path: entry.to_path_buf(),
		message: err.to_string(),
	})?;

	let mut rewriter = PublicUrlRewriter { urls_by_key };
	stylesheet
		.visit(&mut rewriter)
		.map_err(|err| BuildError::Css {
			path: entry.to_path_buf(),
			message: err,
		})?;

	if minify {
		stylesheet
			.minify(MinifyOptions::default())
			.map_err(|err| BuildError::Css {
				path: entry.to_path_buf(),
				message: err.to_string(),
			})?;
	}

	let printed = stylesheet
		.to_css(PrinterOptions {
			minify,
			..PrinterOptions::default()
		})
		.map_err(|err| BuildError::Css {
			path: entry.to_path_buf(),
			message: err.to_string(),
		})?;

	check_no_unreplaced_public_references(&printed.code).map_err(|message| BuildError::Css {
		path: entry.to_path_buf(),
		message,
	})?;

	let mut exports = BTreeMap::new();
	if let Some(css_exports) = &printed.exports {
		for (local, export) in css_exports {
			let mut names = vec![export.name.clone()];
			for reference in &export.composes {
				match reference {
					css_modules::CssModuleReference::Local { name }
					| css_modules::CssModuleReference::Global { name } => names.push(name.clone()),
					css_modules::CssModuleReference::Dependency { specifier, name } => {
						return Err(BuildError::Css {
							path: entry.to_owned(),
							message: format!(
								"unresolved composed class {name:?} from {specifier:?}"
							),
						});
					}
				}
			}
			exports.insert(local.clone(), names.join(" "));
		}
	}

	Ok(BundledCss {
		code: printed.code,
		sources: stylesheet
			.sources
			.iter()
			.map(|source| {
				let path = PathBuf::from(source);
				fs::canonicalize(&path).unwrap_or(path)
			})
			.collect(),
		exports,
		css_module_exports: printed.exports,
	})
}

/// Compiles optional `critical.css` for inline `<style>` embedding in `<head>`.
pub(crate) fn bundle_critical_css(
	critical_css_file: Option<&Path>,
	minify: bool,
	urls_by_key: &BTreeMap<String, String>,
) -> Result<(String, BTreeSet<PathBuf>), BuildError> {
	let Some(path) = critical_css_file else {
		return Ok(Default::default());
	};
	let bundled = bundle_css_file(path, None, minify, urls_by_key)?;
	Ok((bundled.code, bundled.sources))
}

/// Rolldown plugin that compiles plain `.css` and `*.module.css` imports with
/// LightningCSS, emits content-hashed `<stem>-<hash>.css` files, and records exact
/// per-module CSS attribution without creating empty shared JS chunks.
#[derive(Debug)]
pub(crate) struct VormaCssPlugin {
	pub(crate) public_assets: Arc<StaticPublicAssetProjection>,
	pub(crate) asset_base_url: String,
	pub(crate) minify: bool,
	pub(crate) tracker: Arc<Mutex<CssBuildTracker>>,
}

#[derive(Default)]
struct DynamicImports<'a> {
	literals: Vec<(&'a str, oxc_span::Span)>,
	shadows_global_this: bool,
}

impl<'a> VisitJs<'a> for DynamicImports<'a> {
	fn visit_binding_identifier(&mut self, identifier: &oxc_ast::ast::BindingIdentifier<'a>) {
		self.shadows_global_this |= identifier.name == "globalThis";
	}

	fn visit_import_expression(&mut self, expr: &oxc_ast::ast::ImportExpression<'a>) {
		if let oxc_ast::ast::Expression::StringLiteral(literal) = &expr.source
			&& let Some(value) = literal.value.as_str()
		{
			self.literals.push((value, expr.span));
		}
		oxc_ast_visit::walk::walk_import_expression(self, expr);
	}
}

impl Plugin for VormaCssPlugin {
	fn name(&self) -> Cow<'static, str> {
		Cow::Borrowed(CSS_PLUGIN_NAME)
	}

	fn register_hook_usage(&self) -> HookUsage {
		HookUsage::ResolveId
			| HookUsage::Load
			| HookUsage::TransformAst
			| HookUsage::ModuleParsed
			| HookUsage::RenderStart
			| HookUsage::RenderChunk
			| HookUsage::GenerateBundle
	}

	fn transform_ast_meta(&self) -> Option<PluginHookMeta> {
		Some(PluginHookMeta {
			order: Some(PluginOrder::Post),
		})
	}

	async fn transform_ast(
		&self,
		_ctx: &PluginContext,
		args: HookTransformAstArgs<'_>,
	) -> HookTransformAstReturn {
		if !args.id.starts_with(VIRTUAL_CSS_PREFIX) && !args.id.starts_with(VIRTUAL_CSS_MOD_PREFIX)
		{
			let usage = analyze_module_specifier_usage(args.ast.program());
			let mut tracker = self
				.tracker
				.lock()
				.expect("CSS tracker lock is not poisoned");
			tracker.analyzed_modules.insert(args.id.to_owned());
			for (specifier, spec_usage) in usage {
				tracker
					.specifier_usage
					.entry((args.id.to_owned(), specifier))
					.and_modify(|existing| existing.merge(spec_usage.clone()))
					.or_insert(spec_usage);
			}
		}
		Ok(args.ast)
	}

	async fn module_parsed(
		&self,
		_ctx: &PluginContext,
		info: Arc<rolldown_common::ModuleInfo>,
		module: &rolldown_common::NormalModule,
	) -> HookNoopReturn {
		let mut tracker = self
			.tracker
			.lock()
			.expect("CSS tracker lock is not poisoned");
		tracker.parsed_modules.push(module.idx);
		tracker.imports.insert(
			info.id.to_string(),
			info.imported_ids.iter().map(ToString::to_string).collect(),
		);
		if !info.dynamically_imported_ids.is_empty() {
			tracker.dynamic_imports.insert(
				info.id.to_string(),
				info.dynamically_imported_ids
					.iter()
					.map(ToString::to_string)
					.collect(),
			);
		}
		let path = Path::new(info.id.as_str());
		if path.is_absolute() && path.is_file() {
			tracker
				.watched_files
				.insert(fs::canonicalize(path).unwrap_or_else(|_| path.to_owned()));
		}
		Ok(())
	}

	async fn render_start(
		&self,
		_ctx: &PluginContext,
		_args: &rolldown_plugin::HookRenderStartArgs<'_>,
	) -> HookNoopReturn {
		let mut tracker = self
			.tracker
			.lock()
			.expect("CSS tracker lock is not poisoned");
		tracker
			.prune_unused_css_modules(&self.asset_base_url)
			.map_err(|err| anyhow!("{err}"))?;
		Ok(())
	}

	fn generate_bundle_meta(&self) -> Option<PluginHookMeta> {
		Some(PluginHookMeta {
			order: Some(PluginOrder::Pre),
		})
	}

	async fn generate_bundle(
		&self,
		_ctx: &PluginContext,
		args: &mut rolldown_plugin::HookGenerateBundleArgs<'_>,
	) -> HookNoopReturn {
		let tracker = self
			.tracker
			.lock()
			.expect("CSS tracker lock is not poisoned");
		if let Some(loader) = &tracker.lazy_loader {
			if args
				.bundle
				.iter()
				.any(|output| output.filename() == loader.file_name)
			{
				return Err(anyhow!(
					"conflicting output for stylesheet loader {:?}",
					loader.file_name
				));
			}
			// Rolldown's file emitter suppresses identical assets on partial rebuilds.
			// Each stage needs the complete bundle before application output hooks run.
			args.bundle.push(Output::Asset(Arc::new(OutputAsset {
				filename: loader.file_name.into(),
				source: lazy_stylesheet_loader_module().to_owned().into(),
				names: Vec::new(),
				original_file_names: Vec::new(),
			})));
		}
		Ok(())
	}

	async fn render_chunk(
		&self,
		_ctx: &PluginContext,
		args: &rolldown_plugin::HookRenderChunkArgs<'_>,
	) -> rolldown_plugin::HookRenderChunkReturn {
		if args.chunk.dynamic_imports.is_empty() {
			return Ok(None);
		}
		let mut tracker = self
			.tracker
			.lock()
			.expect("CSS tracker lock is not poisoned");
		let mut styles_by_chunk = BTreeMap::new();
		for filename in &args.chunk.dynamic_imports {
			let Some(target) = args.chunks.get(filename) else {
				continue;
			};
			let reachable = static_chunk_imports(filename.as_str(), |file| {
				args.chunks
					.get(file)
					.into_iter()
					.flat_map(|chunk| chunk.imports.iter().map(|id| id.as_str()))
			});
			let included = reachable
				.into_iter()
				.filter_map(|file| args.chunks.get(file))
				.flat_map(|chunk| chunk.modules.keys.iter().map(|id| id.as_str()))
				.collect();
			let styles = tracker.entry_stylesheets(
				target.facade_module_id.as_ref().map(|id| id.as_str()),
				&included,
			);
			if !styles.is_empty() {
				let urls: Vec<_> = styles.iter().map(|style| &style.url).collect();
				styles_by_chunk.insert(filename.as_str(), serde_json::to_string(&urls)?);
			}
		}
		if styles_by_chunk.is_empty() {
			return Ok(None);
		}
		let allocator = oxc_allocator::Allocator::default();
		let parsed =
			oxc_parser::Parser::new(&allocator, args.code.as_str(), oxc_span::SourceType::mjs())
				.parse();
		if !parsed.diagnostics.is_empty() {
			return Err(anyhow!(
				"could not locate dynamic imports in {}",
				args.chunk.filename
			));
		}
		let mut imports = DynamicImports::default();
		imports.visit_program(&parsed.program);
		let mut code = string_wizard::MagicString::new(args.code.as_str());
		let mut load_style = "__vormaLoadStyledModule".to_owned();
		while args.code.contains(&load_style) {
			load_style.push('$');
		}
		let mut rewritten = false;
		for (specifier, span) in imports.literals {
			let Some(urls) = specifier
				.strip_prefix("./")
				.and_then(|file| styles_by_chunk.get(file))
			else {
				continue;
			};
			code.prepend_right(
				span.start,
				format!(
					"{load_style}({}, import.meta.url, {urls}, () => ",
					serde_json::to_string(specifier)?
				),
			)
			.map_err(anyhow::Error::msg)?;
			code.append_left(span.end, ")")
				.map_err(anyhow::Error::msg)?;
			rewritten = true;
		}
		if !rewritten {
			return Ok(None);
		}
		// After linking, generated references no longer participate in scope
		// resolution. Isolate the loader if the chunk could capture its global.
		if !imports.shadows_global_this
			&& args
				.chunks
				.values()
				.filter(|chunk| !chunk.dynamic_imports.is_empty())
				.take(2)
				.count()
				== 1
		{
			code.prepend(inline_lazy_stylesheet_loader(&load_style));
		} else {
			let loader = tracker
				.lazy_loader
				.get_or_insert_with(|| LazyStylesheetLoader::new(&self.asset_base_url));
			loader.importers.insert(args.chunk.filename.to_string());
			code.prepend(format!(
				"import {load_style} from {};\n",
				serde_json::to_string(&loader.url)?
			));
		}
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

	async fn resolve_id(
		&self,
		ctx: &PluginContext,
		args: &HookResolveIdArgs<'_>,
	) -> HookResolveIdReturn {
		let Some(importer) = args.importer else {
			if css_module_path(args.specifier).is_some()
				&& self
					.tracker
					.lock()
					.expect("CSS tracker lock is not poisoned")
					.imports
					.contains_key(args.specifier)
			{
				return Ok(Some(HookResolveIdOutput {
					id: args.specifier.into(),
					side_effects: Some(if args.specifier.starts_with(VIRTUAL_CSS_MOD_PREFIX) {
						HookSideEffects::False
					} else {
						HookSideEffects::NoTreeshake
					}),
					..Default::default()
				}));
			}
			return Ok(None);
		};
		if args.specifier.starts_with('\0')
			|| ((args.specifier.starts_with('.') || Path::new(args.specifier).is_absolute())
				&& !args.specifier.ends_with(CSS_FILE_SUFFIX))
		{
			return Ok(None);
		}
		let resolved = ctx
			.resolve(
				args.specifier,
				Some(importer),
				Some(rolldown_plugin::PluginContextResolveOptions {
					import_kind: args.kind,
					custom: Arc::clone(&args.custom),
					attributes: args.attributes.clone(),
					..Default::default()
				}),
			)
			.await?;
		let resolved = match resolved {
			Ok(id) => id,
			Err(err) if args.specifier.ends_with(CSS_FILE_SUFFIX) => {
				return Err(anyhow!(
					"failed to resolve CSS import {:?} from {importer:?}: {err}",
					args.specifier
				));
			}
			Err(_) => return Ok(None),
		};
		if resolved.external.is_external()
			|| !resolved.id.raw_id().ends_with(CSS_FILE_SUFFIX)
			|| !Path::new(resolved.id.raw_id()).is_file()
		{
			return Ok(Some(HookResolveIdOutput::from_resolved_id(resolved)));
		}
		let canonical_str = resolved.id.raw_id();

		let is_module = canonical_str.ends_with(CSS_MODULE_FILE_SUFFIX);
		let (id, side_effects) = if is_module {
			let mut tracker = self
				.tracker
				.lock()
				.expect("CSS tracker lock is not poisoned");
			tracker.resolved_css_module_imports.insert(
				(importer.to_owned(), args.specifier.to_owned()),
				canonical_str.to_owned(),
			);
			(
				format!("{VIRTUAL_CSS_MOD_PREFIX}{canonical_str}"),
				HookSideEffects::False,
			)
		} else {
			// Plain `.css` imports use a per-importer virtual ID (`?from=<importer_hash>`) with
			// `NoTreeshake` and empty JS output so that Rolldown emits zero empty shared JS chunks
			// for shared stylesheets without dropping CSS imported by constant-only modules.
			let importer_hex = blake3::hash(importer.as_bytes()).to_hex();
			let importer_hash = &importer_hex.as_str()[..12];
			(
				format!(
					"{VIRTUAL_CSS_PREFIX}{canonical_str}{VIRTUAL_CSS_FROM_QUERY}{importer_hash}"
				),
				HookSideEffects::NoTreeshake,
			)
		};
		Ok(Some(HookResolveIdOutput {
			id: id.into(),
			side_effects: Some(side_effects),
			..Default::default()
		}))
	}

	async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
		let (canonical_str, is_module) =
			if let Some(rest) = args.id.strip_prefix(VIRTUAL_CSS_MOD_PREFIX) {
				(rest, true)
			} else if let Some(rest) = args.id.strip_prefix(VIRTUAL_CSS_PREFIX) {
				(
					rest.rsplit_once(VIRTUAL_CSS_FROM_QUERY)
						.map_or(rest, |(path, _)| path),
					false,
				)
			} else {
				return Ok(None);
			};

		let cached_plain = !is_module
			&& self
				.tracker
				.lock()
				.expect("CSS tracker lock is not poisoned")
				.compiled
				.contains_key(canonical_str);
		let mut js_code = String::new();
		if !cached_plain {
			let path = Path::new(canonical_str);
			let bundled = bundle_css_file(
				path,
				is_module.then(css_modules::Config::default),
				self.minify,
				&self.public_assets.urls_by_key,
			)
			.map_err(|err| anyhow!("{err}"))?;
			if is_module {
				js_code = render_css_module_js(&bundled.exports)?;
			}
			let mut tracker = self
				.tracker
				.lock()
				.expect("CSS tracker lock is not poisoned");
			tracker
				.watched_files
				.extend(bundled.sources.iter().cloned());
			tracker.sources_by_css_root.insert(
				canonical_str.to_owned(),
				bundled.sources.iter().cloned().collect(),
			);
			if is_module && let Some(css_module_exports) = bundled.css_module_exports.clone() {
				tracker.compiled_modules.insert(
					canonical_str.to_owned(),
					CompiledCssModule {
						source_path: path.to_owned(),
						code: bundled.code.clone(),
						exports: css_module_exports,
						minify: self.minify,
					},
				);
			}
			tracker.compiled.insert(
				canonical_str.to_owned(),
				css_artifact(path, is_module, bundled.code, &self.asset_base_url),
			);
		}

		let side_effects = if is_module {
			HookSideEffects::False
		} else {
			HookSideEffects::NoTreeshake
		};

		Ok(Some(HookLoadOutput {
			code: js_code.into(),
			side_effects: Some(side_effects),
			module_type: Some(ModuleType::Js),
			..Default::default()
		}))
	}
}

fn css_artifact(
	source_path: &Path,
	is_module: bool,
	code: String,
	asset_base_url: &str,
) -> CompiledCssArtifact {
	let hash = blake3::hash(code.as_bytes());
	let hash_hex = hash.to_hex().to_string();
	let suffix = &hash_hex[..12];
	let raw_stem = source_path
		.file_stem()
		.and_then(|s| s.to_str())
		.unwrap_or("style");
	let stem = if is_module {
		raw_stem.trim_end_matches(".module")
	} else {
		raw_stem
	};
	let sanitized_stem: String = stem
		.chars()
		.map(|ch| {
			if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
				ch
			} else {
				'_'
			}
		})
		.collect();
	let file_name = format!("{sanitized_stem}-{suffix}{CSS_FILE_SUFFIX}");
	let url = to_published_file_url(asset_base_url, &file_name);
	CompiledCssArtifact {
		file_name,
		url,
		hash_hex,
		code,
	}
}

/// Renders a side-effect-free ESM facade for a compiled CSS Module exporting
/// both named exports and a `default` mapping of local names to compiled class lists.
fn render_css_module_js(exports: &BTreeMap<String, String>) -> anyhow::Result<String> {
	let mut js = String::new();
	let mut properties = String::new();
	for (index, (local, compiled)) in exports.iter().enumerate() {
		// Class names can be reserved words or collide with generated identifiers.
		// Only use them as export names and computed keys (including "__proto__").
		let binding = format!("__vormaCssExport{index}");
		let key = serde_json::to_string(local)?;
		let value = serde_json::to_string(compiled)?;
		js.push_str(&format!("const {binding} = {value};\n"));
		if local != "default" {
			js.push_str(&format!("export {{ {binding} as {key} }};\n"));
		}
		properties.push_str(&format!("[{key}]: {binding},\n"));
	}
	js.push_str(&format!("export default {{\n{properties}}};\n"));
	Ok(js)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObjectBindingKind {
	Default,
	Namespace,
}

/// Statically analyzes every import and export declaration in one JS/TS module
/// to determine which export names are accessed for each module specifier.
///
/// Any dynamic property access, rest destructuring, aliasing, mutation, method
/// invocation, value escape, or wildcard re-export marks the specifier as
/// [`CssModuleSpecifierUsage::Opaque`] so that pruning preserves every potentially used rule.
pub(crate) fn analyze_module_specifier_usage(
	program: &oxc_ast::ast::Program<'_>,
) -> BTreeMap<String, CssModuleSpecifierUsage> {
	let mut usage: BTreeMap<String, CssModuleSpecifierUsage> = BTreeMap::new();
	let mut object_bindings: BTreeMap<String, (String, ObjectBindingKind)> = BTreeMap::new();

	for stmt in &program.body {
		match stmt {
			Statement::ImportDeclaration(import) => {
				if import.import_kind.is_type() {
					continue;
				}
				let Some(specifier) = import.source.value.as_str() else {
					continue;
				};
				let entry = usage
					.entry(specifier.to_owned())
					.or_insert_with(|| CssModuleSpecifierUsage::Static(BTreeSet::new()));
				let Some(specifiers) = &import.specifiers else {
					continue;
				};
				for spec in specifiers {
					match spec {
						ImportDeclarationSpecifier::ImportSpecifier(named) => {
							if named.import_kind.is_type() {
								continue;
							}
							let imported_name = named.imported.name().as_str();
							if imported_name == "default" {
								object_bindings.insert(
									named.local.name.as_str().to_owned(),
									(specifier.to_owned(), ObjectBindingKind::Default),
								);
							} else if let CssModuleSpecifierUsage::Static(names) = entry {
								names.insert(imported_name.to_owned());
							}
						}
						ImportDeclarationSpecifier::ImportDefaultSpecifier(default_spec) => {
							object_bindings.insert(
								default_spec.local.name.as_str().to_owned(),
								(specifier.to_owned(), ObjectBindingKind::Default),
							);
						}
						ImportDeclarationSpecifier::ImportNamespaceSpecifier(
							namespace_specifier,
						) => {
							object_bindings.insert(
								namespace_specifier.local.name.as_str().to_owned(),
								(specifier.to_owned(), ObjectBindingKind::Namespace),
							);
						}
					}
				}
			}
			Statement::ExportAllDeclaration(export_all) => {
				if export_all.export_kind.is_type() {
					continue;
				}
				if let Some(specifier) = export_all.source.value.as_str() {
					usage.insert(specifier.to_owned(), CssModuleSpecifierUsage::Opaque);
				}
			}
			Statement::ExportFromDeclaration(export_from) => {
				if export_from.export_kind.is_type() {
					continue;
				}
				if let Some(specifier) = export_from.source.value.as_str() {
					let entry = usage
						.entry(specifier.to_owned())
						.or_insert_with(|| CssModuleSpecifierUsage::Static(BTreeSet::new()));
					for spec in &export_from.specifiers {
						if spec.export_kind.is_type() {
							continue;
						}
						let local_name = spec.local.name().as_str();
						if local_name == "default" {
							*entry = CssModuleSpecifierUsage::Opaque;
						} else if let CssModuleSpecifierUsage::Static(names) = entry {
							names.insert(local_name.to_owned());
						}
					}
				}
			}
			Statement::ExportNamedDeclaration(export_named) => {
				if export_named.export_kind.is_type() {
					continue;
				}
				for spec in &export_named.specifiers {
					if spec.export_kind.is_type() {
						continue;
					}
					if let Some((specifier, _)) = object_bindings.get(spec.local.name().as_str()) {
						usage.insert(specifier.clone(), CssModuleSpecifierUsage::Opaque);
					}
				}
			}
			_ => {}
		}
	}

	let mut visitor = SpecifierUsageVisitor {
		object_bindings: &object_bindings,
		usage: &mut usage,
	};
	visitor.visit_program(program);
	usage
}

struct SpecifierUsageVisitor<'a> {
	object_bindings: &'a BTreeMap<String, (String, ObjectBindingKind)>,
	usage: &'a mut BTreeMap<String, CssModuleSpecifierUsage>,
}

#[derive(Clone, Copy)]
struct ImportedObject<'a> {
	specifier: &'a str,
	kind: ObjectBindingKind,
}

impl<'bindings> SpecifierUsageVisitor<'bindings> {
	fn mark_opaque(&mut self, specifier: &str) {
		self.usage
			.insert(specifier.to_owned(), CssModuleSpecifierUsage::Opaque);
	}

	fn record_static_access(&mut self, binding: ImportedObject<'_>, property: &str) {
		let ImportedObject { specifier, kind } = binding;
		if kind == ObjectBindingKind::Namespace && property == "default" {
			self.mark_opaque(specifier);
			return;
		}
		match self
			.usage
			.entry(specifier.to_owned())
			.or_insert_with(|| CssModuleSpecifierUsage::Static(BTreeSet::new()))
		{
			CssModuleSpecifierUsage::Static(names) => {
				names.insert(property.to_owned());
			}
			CssModuleSpecifierUsage::Opaque => {}
		}
	}

	fn tracked_binding(&self, expr: &Expression<'_>) -> Option<ImportedObject<'bindings>> {
		let mut current = expr;
		loop {
			match current {
				Expression::ParenthesizedExpression(inner) => current = &inner.expression,
				Expression::TSNonNullExpression(inner) => current = &inner.expression,
				Expression::Identifier(ident) => {
					let (specifier, kind) = self.object_bindings.get(ident.name.as_str())?;
					return Some(ImportedObject {
						specifier,
						kind: *kind,
					});
				}
				_ => return None,
			}
		}
	}

	fn member_callee_binding<'b>(&'b self, callee: &Expression<'_>) -> Option<&'b str> {
		let mut current = callee;
		loop {
			match current {
				Expression::ParenthesizedExpression(inner) => current = &inner.expression,
				Expression::TSNonNullExpression(inner) => current = &inner.expression,
				Expression::StaticMemberExpression(member) => {
					return self
						.tracked_binding(&member.object)
						.map(|binding| binding.specifier);
				}
				Expression::ComputedMemberExpression(member) => {
					return self
						.tracked_binding(&member.object)
						.map(|binding| binding.specifier);
				}
				Expression::ChainExpression(chain) => match &chain.expression {
					ChainElement::StaticMemberExpression(member) => {
						return self
							.tracked_binding(&member.object)
							.map(|binding| binding.specifier);
					}
					ChainElement::ComputedMemberExpression(member) => {
						return self
							.tracked_binding(&member.object)
							.map(|binding| binding.specifier);
					}
					_ => return None,
				},
				_ => return None,
			}
		}
	}
}

fn static_string_expr<'a>(expr: &'a Expression<'a>) -> Option<&'a str> {
	let mut current = expr;
	loop {
		match current {
			Expression::ParenthesizedExpression(inner) => current = &inner.expression,
			Expression::StringLiteral(lit) => return lit.value.as_str(),
			Expression::TemplateLiteral(template)
				if template.expressions.is_empty() && template.quasis.len() == 1 =>
			{
				return template.quasis[0]
					.value
					.cooked
					.as_ref()
					.and_then(|s| s.as_str());
			}
			_ => return None,
		}
	}
}

fn static_binding_property_name<'a>(key: &'a PropertyKey<'a>, computed: bool) -> Option<&'a str> {
	if computed {
		return match key {
			PropertyKey::StringLiteral(lit) => lit.value.as_str(),
			PropertyKey::TemplateLiteral(template)
				if template.expressions.is_empty() && template.quasis.len() == 1 =>
			{
				template.quasis[0]
					.value
					.cooked
					.as_ref()
					.and_then(|s| s.as_str())
			}
			_ => None,
		};
	}
	match key {
		PropertyKey::StaticIdentifier(ident) => Some(ident.name.as_str()),
		PropertyKey::StringLiteral(lit) => lit.value.as_str(),
		_ => None,
	}
}

impl<'a> VisitJs<'a> for SpecifierUsageVisitor<'_> {
	fn visit_import_expression(&mut self, expr: &oxc_ast::ast::ImportExpression<'a>) {
		if let Some(specifier) = static_string_expr(&expr.source) {
			self.mark_opaque(specifier);
		}
		oxc_ast_visit::walk::walk_import_expression(self, expr);
	}

	fn visit_variable_declarator(&mut self, decl: &oxc_ast::ast::VariableDeclarator<'a>) {
		if let Some(init) = &decl.init
			&& let Some(binding) = self.tracked_binding(init)
			&& let BindingPattern::ObjectPattern(obj_pat) = &decl.id
		{
			if obj_pat.rest.is_some() {
				self.mark_opaque(binding.specifier);
				oxc_ast_visit::walk::walk_object_pattern(self, obj_pat);
				return;
			}
			let mut all_static = true;
			let mut keys = Vec::with_capacity(obj_pat.properties.len());
			for prop in &obj_pat.properties {
				if let Some(name) = static_binding_property_name(&prop.key, prop.computed) {
					keys.push(name);
				} else {
					all_static = false;
					break;
				}
			}
			if all_static {
				for key in keys {
					self.record_static_access(binding, key);
				}
				// Walk the pattern itself so that any default initializer expression
				// referencing the tracked binding is still observed.
				oxc_ast_visit::walk::walk_object_pattern(self, obj_pat);
				return;
			}
			self.mark_opaque(binding.specifier);
			oxc_ast_visit::walk::walk_object_pattern(self, obj_pat);
			return;
		}
		oxc_ast_visit::walk::walk_variable_declarator(self, decl);
	}

	fn visit_unary_expression(&mut self, expr: &oxc_ast::ast::UnaryExpression<'a>) {
		if expr.operator == UnaryOperator::Delete
			&& let Some(specifier) = self.member_callee_binding(&expr.argument)
		{
			let specifier = specifier.to_owned();
			self.mark_opaque(&specifier);
		}
		oxc_ast_visit::walk::walk_unary_expression(self, expr);
	}

	fn visit_expression(&mut self, expr: &Expression<'a>) {
		match expr {
			Expression::StaticMemberExpression(member) => {
				if let Some(binding) = self.tracked_binding(&member.object) {
					self.record_static_access(binding, member.property.name.as_str());
					return;
				}
			}
			Expression::ComputedMemberExpression(member) => {
				if let Some(binding) = self.tracked_binding(&member.object)
					&& let Some(key) = static_string_expr(&member.expression)
				{
					self.record_static_access(binding, key);
					return;
				}
			}
			Expression::CallExpression(call) => {
				if let Some(specifier) = self.member_callee_binding(&call.callee) {
					let specifier = specifier.to_owned();
					self.mark_opaque(&specifier);
				}
			}
			_ => {}
		}
		oxc_ast_visit::walk::walk_expression(self, expr);
	}

	fn visit_chain_element(&mut self, element: &ChainElement<'a>) {
		match element {
			ChainElement::StaticMemberExpression(member) => {
				if let Some(binding) = self.tracked_binding(&member.object) {
					self.record_static_access(binding, member.property.name.as_str());
					return;
				}
			}
			ChainElement::ComputedMemberExpression(member) => {
				if let Some(binding) = self.tracked_binding(&member.object)
					&& let Some(key) = static_string_expr(&member.expression)
				{
					self.record_static_access(binding, key);
					return;
				}
			}
			ChainElement::CallExpression(call) => {
				if let Some(specifier) = self.member_callee_binding(&call.callee) {
					let specifier = specifier.to_owned();
					self.mark_opaque(&specifier);
				}
			}
			_ => {}
		}
		oxc_ast_visit::walk::walk_chain_element(self, element);
	}

	fn visit_identifier_reference(&mut self, ident: &oxc_ast::ast::IdentifierReference<'a>) {
		if let Some((specifier, _)) = self.object_bindings.get(ident.name.as_str()) {
			let specifier = specifier.clone();
			self.mark_opaque(&specifier);
		}
	}
}

impl CssBuildTracker {
	/// Prunes provably unreferenced local class and ID rules from compiled
	/// `*.module.css` files when all importers access only statically known export names.
	pub(crate) fn prune_unused_css_modules(
		&mut self,
		asset_base_url: &str,
	) -> Result<(), BuildError> {
		let compiled_modules: Vec<(String, CompiledCssModule)> = self
			.compiled_modules
			.iter()
			.map(|(path, module)| (path.clone(), module.clone()))
			.collect();

		for (canonical_path, compiled_module) in compiled_modules {
			// Restore the full source first. A newly opaque consumer must undo
			// pruning from a previous graph even if no CSS file changed.
			self.compiled.insert(
				canonical_path.clone(),
				css_artifact(
					&compiled_module.source_path,
					true,
					compiled_module.code.clone(),
					asset_base_url,
				),
			);
			let virtual_id = format!("{VIRTUAL_CSS_MOD_PREFIX}{canonical_path}");

			// Any dynamic import of a CSS Module keeps all classes conservatively.
			let dynamically_imported = self
				.dynamic_imports
				.values()
				.any(|targets| targets.iter().any(|target| target == &virtual_id));
			if dynamically_imported {
				continue;
			}

			let mut importers: BTreeSet<&str> = self
				.imports
				.iter()
				.filter(|(_, targets)| targets.iter().any(|target| target == &virtual_id))
				.map(|(importer, _)| importer.as_str())
				.collect();
			for ((importer, _), resolved_path) in &self.resolved_css_module_imports {
				if resolved_path == &canonical_path {
					importers.insert(importer.as_str());
				}
			}
			if importers.is_empty() {
				continue;
			}

			let mut used_locals: BTreeSet<String> = BTreeSet::new();
			let mut is_opaque = false;
			for importer in importers {
				if !self.analyzed_modules.contains(importer) {
					is_opaque = true;
					break;
				}
				let mut matched_any_specifier = false;
				for ((importer_path, raw_spec), resolved_path) in &self.resolved_css_module_imports
				{
					if importer_path != importer || resolved_path != &canonical_path {
						continue;
					}
					matched_any_specifier = true;
					match self
						.specifier_usage
						.get(&(importer.to_owned(), raw_spec.clone()))
					{
						Some(CssModuleSpecifierUsage::Static(names)) => {
							used_locals.extend(names.iter().cloned());
						}
						Some(CssModuleSpecifierUsage::Opaque) | None => {
							is_opaque = true;
							break;
						}
					}
				}
				if is_opaque || !matched_any_specifier {
					is_opaque = true;
					break;
				}
			}
			if is_opaque {
				continue;
			}

			let unused_hashed =
				compute_unused_hashed_symbols(&compiled_module.exports, &used_locals);
			if unused_hashed.is_empty() {
				continue;
			}

			let pruned_code = prune_unused_css_module_rules(
				&compiled_module.code,
				&unused_hashed,
				compiled_module.minify,
			)
			.map_err(|message| BuildError::Css {
				path: compiled_module.source_path.clone(),
				message,
			})?;

			self.compiled.insert(
				canonical_path,
				css_artifact(
					&compiled_module.source_path,
					true,
					pruned_code,
					asset_base_url,
				),
			);
		}
		Ok(())
	}
}

fn compute_unused_hashed_symbols(
	exports: &css_modules::CssModuleExports,
	used_locals: &BTreeSet<String>,
) -> BTreeSet<String> {
	let by_hashed: BTreeMap<&str, &css_modules::CssModuleExport> = exports
		.values()
		.map(|export| (export.name.as_str(), export))
		.collect();

	let mut used_hashed: BTreeSet<String> = BTreeSet::new();
	let mut queue: VecDeque<String> = VecDeque::new();
	for (local, export) in exports {
		if (used_locals.contains(local) || export.is_referenced)
			&& used_hashed.insert(export.name.clone())
		{
			queue.push_back(export.name.clone());
		}
	}
	while let Some(hashed) = queue.pop_front() {
		if let Some(export) = by_hashed.get(hashed.as_str()) {
			for reference in &export.composes {
				if let css_modules::CssModuleReference::Local { name } = reference
					&& used_hashed.insert(name.clone())
				{
					queue.push_back(name.clone());
				}
			}
		}
	}

	exports
		.values()
		.filter(|export| !used_hashed.contains(&export.name))
		.map(|export| export.name.clone())
		.collect()
}

/// Removes a style rule if all selectors require an unused hashed CSS Module
/// class or ID. Preserves `:global(...)`, `@keyframes`,
/// `@font-face`, `@layer` (including empty `@layer` blocks), `@property`,
/// `:root`, custom properties, `:not(...)`, and any selector list containing
/// at least one used selector.
pub(crate) fn prune_unused_css_module_rules(
	code: &str,
	unused_hashed_symbols: &BTreeSet<String>,
	minify: bool,
) -> Result<String, String> {
	if unused_hashed_symbols.is_empty() {
		return Ok(code.to_owned());
	}
	let mut stylesheet = StyleSheet::parse(code, ParserOptions::default())
		.map_err(|err| format!("failed to parse compiled CSS module for pruning: {err}"))?;
	prune_rule_list(&mut stylesheet.rules, unused_hashed_symbols, false);
	let printed = stylesheet
		.to_css(PrinterOptions {
			minify,
			..PrinterOptions::default()
		})
		.map_err(|err| format!("failed to print pruned CSS module: {err}"))?;
	Ok(printed.code)
}

fn prune_rule_list(
	rules: &mut CssRuleList<'_>,
	unused_hashed_symbols: &BTreeSet<String>,
	parent_is_unused: bool,
) {
	rules.0.retain_mut(|rule| match rule {
		CssRule::Style(style) => prune_style_rule(style, unused_hashed_symbols, parent_is_unused),
		CssRule::Nesting(nesting) => {
			prune_style_rule(&mut nesting.style, unused_hashed_symbols, parent_is_unused)
		}
		CssRule::NestedDeclarations(_) => !parent_is_unused,
		CssRule::Media(media) => {
			prune_rule_list(&mut media.rules, unused_hashed_symbols, parent_is_unused);
			!media.rules.0.is_empty()
		}
		CssRule::Supports(supports) => {
			prune_rule_list(&mut supports.rules, unused_hashed_symbols, parent_is_unused);
			!supports.rules.0.is_empty()
		}
		CssRule::Container(container) => {
			prune_rule_list(
				&mut container.rules,
				unused_hashed_symbols,
				parent_is_unused,
			);
			!container.rules.0.is_empty()
		}
		CssRule::StartingStyle(starting) => {
			prune_rule_list(&mut starting.rules, unused_hashed_symbols, parent_is_unused);
			!starting.rules.0.is_empty()
		}
		CssRule::MozDocument(doc) => {
			prune_rule_list(&mut doc.rules, unused_hashed_symbols, parent_is_unused);
			!doc.rules.0.is_empty()
		}
		CssRule::Scope(scope) => {
			if scope.scope_start.as_ref().is_some_and(|list| {
				selector_list_is_unused(list, unused_hashed_symbols, parent_is_unused)
			}) {
				return false;
			}
			prune_rule_list(&mut scope.rules, unused_hashed_symbols, parent_is_unused);
			!scope.rules.0.is_empty()
		}
		CssRule::LayerBlock(layer) => {
			prune_rule_list(&mut layer.rules, unused_hashed_symbols, parent_is_unused);
			true
		}
		_ => true,
	});
}

fn prune_style_rule(
	style: &mut lightningcss::rules::style::StyleRule<'_>,
	unused_hashed_symbols: &BTreeSet<String>,
	parent_is_unused: bool,
) -> bool {
	let self_is_unused =
		selector_list_is_unused(&style.selectors, unused_hashed_symbols, parent_is_unused);
	prune_rule_list(&mut style.rules, unused_hashed_symbols, self_is_unused);
	if self_is_unused {
		if style.rules.0.is_empty() {
			return false;
		}
		style.declarations.declarations.clear();
		style.declarations.important_declarations.clear();
	}
	true
}

fn selector_list_is_unused(
	selectors: &CssSelectorList<'_>,
	unused_hashed_symbols: &BTreeSet<String>,
	parent_is_unused: bool,
) -> bool {
	!selectors.0.is_empty()
		&& selectors.0.iter().all(|selector| {
			// Only the outer selector gets an implicit parent. A branch
			// such as .active in :is(&, .active) can match on its own.
			(parent_is_unused && !selector_contains_nesting(selector))
				|| selector_is_unused(selector, unused_hashed_symbols, parent_is_unused)
		})
}

fn selector_contains_nesting(selector: &CssSelector<'_>) -> bool {
	selector
		.iter_raw_match_order()
		.any(|component| match component {
			CssSelectorComponent::Nesting => true,
			CssSelectorComponent::Is(list)
			| CssSelectorComponent::Where(list)
			| CssSelectorComponent::Any(_, list)
			| CssSelectorComponent::Has(list)
			| CssSelectorComponent::Negation(list) => list.iter().any(selector_contains_nesting),
			CssSelectorComponent::Slotted(inner) => selector_contains_nesting(inner),
			CssSelectorComponent::Host(Some(inner)) => selector_contains_nesting(inner),
			CssSelectorComponent::NthOf(nth) => {
				nth.selectors().iter().any(selector_contains_nesting)
			}
			_ => false,
		})
}

fn selector_is_unused(
	selector: &CssSelector<'_>,
	unused_hashed_symbols: &BTreeSet<String>,
	parent_is_unused: bool,
) -> bool {
	for component in selector.iter_raw_match_order() {
		match component {
			CssSelectorComponent::Class(name) | CssSelectorComponent::ID(name) => {
				if unused_hashed_symbols.contains(name.0.as_ref()) {
					return true;
				}
			}
			CssSelectorComponent::Is(list)
			| CssSelectorComponent::Where(list)
			| CssSelectorComponent::Any(_, list)
			| CssSelectorComponent::Has(list) => {
				if !list.is_empty()
					&& list
						.iter()
						.all(|s| selector_is_unused(s, unused_hashed_symbols, parent_is_unused))
				{
					return true;
				}
			}
			CssSelectorComponent::Slotted(inner) => {
				if selector_is_unused(inner, unused_hashed_symbols, parent_is_unused) {
					return true;
				}
			}
			CssSelectorComponent::Host(Some(inner)) => {
				if selector_is_unused(inner, unused_hashed_symbols, parent_is_unused) {
					return true;
				}
			}
			CssSelectorComponent::NthOf(nth) => {
				if !nth.selectors().is_empty()
					&& nth
						.selectors()
						.iter()
						.all(|s| selector_is_unused(s, unused_hashed_symbols, parent_is_unused))
				{
					return true;
				}
			}
			CssSelectorComponent::Nesting => {
				if parent_is_unused {
					return true;
				}
			}
			CssSelectorComponent::Negation(_) => {}
			_ => {}
		}
	}
	false
}
