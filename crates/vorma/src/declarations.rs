//! Task middleware, server view loader, and API endpoint declarations. Creating a
//! declaration starts nothing and registers nothing.

use std::any::TypeId;
use std::fmt;
use std::future::Future;
use std::panic::Location;
use std::path::PathBuf;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::future::{self, BoxFuture, FutureExt};
use http::Method;
use primitives_rs::async_work::memoized_tasks::TaskScope;
use primitives_rs::tsgen::{self as tsgen, TsGen, TypePhase, TypeRef, TypeRegistry};
use serde::Serialize;
use serde::de::DeserializeOwned;
use vorma_contract::contract::{MiddlewareContract, MiddlewarePath};

use crate::access::{Access, AccessInfo, CheckInput, Public, PublicAccess, Rule};
use crate::ctx::{
	ApiEndpointCtx, HandlerFacts, RequestFacts, ServerNotFoundLoaderCtx, ServerViewLoaderCtx,
	TaskMiddlewareCtx,
};
use crate::execution::ViewPreparation;
use crate::form::{FormBody, FormInput};
use crate::outcome::{
	ApiEndpointTypes, EndpointSuccess, HandlerLabel, Outcome, RespondingApiEndpoint,
	from_api_endpoint_result, from_server_view_loader_result, from_task_middleware_result,
	invalid_input_outcome, invalid_server_result_outcome,
};
use crate::pattern::{ApiPatternParams, DecodedMatch, ViewPatternParams, ViewPatternSearch};
use crate::result::{ApiEndpointResult, Continue, Render, RequestRejected, TerminalOutcome};
use crate::search::{
	ParsedSearch, SearchShape, SearchShapeError, derive_client_only_search_shape,
	derive_search_shape,
};
use primitives_rs::http::form_data::{
	FormContentType, FormDecodeConfig, FormDecodeError, decode_form_data,
};
use primitives_rs::serialization::json::JsonObjectPositions;
use vorma_contract::contract::TransitionMode;

/// One handler invocation's request-scoped inputs.
pub(crate) struct Invocation<State, Input> {
	pub(crate) state: Arc<State>,
	pub(crate) facts: Arc<RequestFacts>,
	pub(crate) task_ctx: TaskScope<State>,
	#[cfg(feature = "coherence")]
	pub(crate) evidence: crate::coherence::Evidence,
	pub(crate) decoded_match: DecodedMatch,
	pub(crate) input: Input,
	/// What the handler's reports name.
	pub(crate) label: HandlerLabel,
}

impl<State, Input> Invocation<State, Input> {
	fn check_input(&self) -> CheckInput<State> {
		CheckInput {
			request_parts: self.facts.request_parts.clone(),
			middleware_extensions: self.facts.middleware_extensions.clone(),
			checks: self.facts.checks.clone(),
			tasks: self.task_ctx.clone(),
		}
	}
}

type HandlerInvoker<Input, Output = Outcome> =
	Arc<dyn Fn(Input) -> BoxFuture<'static, Output> + Send + Sync>;

/// The TypeScript types of one handler's input, output, and declared errors.
/// `None` when the handler has no input or no output.
pub(crate) struct HandlerTypeRefs {
	pub(crate) input: Option<TypeRef>,
	pub(crate) output: Option<TypeRef>,
	pub(crate) errors: TypeRef,
}

type CollectTypes = fn(&mut TypeRegistry) -> tsgen::Result<HandlerTypeRefs>;

fn collect_types<Input: TsGen, Output: TsGen, DeclaredError: TsGen>(
	registry: &mut TypeRegistry,
) -> tsgen::Result<HandlerTypeRefs> {
	Input::collect_type_defs_for(TypePhase::Deserialize, registry)?;
	// Input inspection must succeed before an app can serve requests.
	primitives_rs::tsgen::TypeGraph::new(Input::type_ref_for(TypePhase::Deserialize), registry)?;
	Output::collect_type_defs_for(TypePhase::Serialize, registry)?;
	DeclaredError::collect_type_defs_for(TypePhase::Serialize, registry)?;
	Ok(HandlerTypeRefs {
		input: (!is_unit::<Input>()).then(|| Input::type_ref_for(TypePhase::Deserialize)),
		output: (!is_unit::<Output>()).then(|| Output::type_ref_for(TypePhase::Serialize)),
		errors: DeclaredError::type_ref_for(TypePhase::Serialize),
	})
}

fn is_unit<Value: 'static>() -> bool {
	TypeId::of::<Value>() == TypeId::of::<()>()
}

/// A server view loader's search shape. A loader with the input `()` has none.
fn derive_view_search_shape<Input: TsGen + 'static>()
-> Result<Option<SearchShape>, SearchShapeError> {
	if is_unit::<Input>() {
		return Ok(None);
	}
	derive_search_shape::<Input>().map(Some)
}

fn collect_client_only_search_type<Search: TsGen>(
	registry: &mut TypeRegistry,
) -> tsgen::Result<TypeRef> {
	Search::collect_type_defs_for(TypePhase::Deserialize, registry)?;
	let type_ref = Search::type_ref_for(TypePhase::Deserialize);
	primitives_rs::tsgen::TypeGraph::new(type_ref.clone(), registry)?;
	Ok(type_ref)
}

fn is_search_input_valid<Input: DeserializeOwned + TsGen>(value: serde_json::Value) -> bool {
	let Ok(positions) = JsonObjectPositions::of::<Input>() else {
		return false;
	};
	if let Some(objects) = positions {
		let Ok(bytes) = serde_json::to_vec(&value) else {
			return false;
		};
		if !objects.admits(&bytes) {
			return false;
		}
	}
	serde_json::from_value::<Input>(value).is_ok()
}

/// A view's declared client-only search contract.
#[derive(Clone, Copy)]
pub(crate) struct ClientOnlySearchSpec {
	pub(crate) derive_search_shape_fn: fn() -> Result<SearchShape, SearchShapeError>,
	pub(crate) is_search_input_valid_fn: fn(serde_json::Value) -> bool,
	pub(crate) collect_type_fn: fn(&mut TypeRegistry) -> tsgen::Result<TypeRef>,
}

impl<State> View<State> {
	pub(crate) fn client_view_file(&self) -> Option<&std::path::Path> {
		match &self.kind {
			ViewDeclarationKind::ServerLoader {
				client_view_file, ..
			} => client_view_file.as_deref(),
			ViewDeclarationKind::ClientOnly(file) => Some(file),
		}
	}

	/// How diagnostics identify the view declaration.
	pub(crate) fn describe(&self) -> String {
		format!("{} views {:?}", self.location, self.pattern)
	}
}

impl<State> ApiEndpoint<State> {
	/// How messages identify the endpoint: its location, list, method, and
	/// pattern.
	pub(crate) fn describe(&self) -> String {
		format!(
			"{} api_endpoints {} {:?}",
			self.location, self.method, self.pattern
		)
	}
}

impl<State> TaskMiddleware<State> {
	pub(crate) fn filter_contract(&self) -> MiddlewareContract {
		MiddlewareContract {
			request_revision: self.request_revision,
			allows_response_reuse: self.allows_response_reuse,
			methods: self
				.methods
				.as_ref()
				.map(|methods| methods.iter().map(ToString::to_string).collect()),
			paths: self.patterns.clone(),
			allow_unused: self.allow_unused,
		}
	}

	/// How messages identify the middleware: its location and list.
	pub(crate) fn describe(&self) -> String {
		format!("{} task_middlewares", self.location)
	}
}

/// A server view loader's compiled metadata and handler invoker.
pub(crate) struct ServerViewLoader<State> {
	pub(crate) rule: Arc<Rule<State>>,
	#[cfg(feature = "coherence")]
	pub(crate) reusable: bool,
	pub(crate) derive_search_shape_fn: fn() -> Result<Option<SearchShape>, SearchShapeError>,
	/// Whether a search value's fields decode as this loader's input.
	pub(crate) is_search_input_valid_fn: fn(serde_json::Value) -> bool,
	pub(crate) collect_types_fn: CollectTypes,
	pub(crate) invoke_handler_fn:
		HandlerInvoker<Invocation<State, Result<ParsedSearch, ()>>, ViewPreparation>,
}

impl<State> Clone for ServerViewLoader<State> {
	fn clone(&self) -> Self {
		Self {
			rule: self.rule.clone(),
			#[cfg(feature = "coherence")]
			reusable: self.reusable,
			derive_search_shape_fn: self.derive_search_shape_fn,
			is_search_input_valid_fn: self.is_search_input_valid_fn,
			collect_types_fn: self.collect_types_fn,
			invoke_handler_fn: Arc::clone(&self.invoke_handler_fn),
		}
	}
}

/// Whether a view declaration runs a server loader or declares only a client view.
pub(crate) enum ViewDeclarationKind<State> {
	/// A view position with a Rust server loader (and an optional client view file).
	ServerLoader {
		server: ServerViewLoader<State>,
		client_view_file: Option<PathBuf>,
	},
	/// A client-only view position with no server loader and a required client view file.
	ClientOnly(PathBuf),
}

impl<State> Clone for ViewDeclarationKind<State> {
	fn clone(&self) -> Self {
		match self {
			Self::ServerLoader {
				server,
				client_view_file,
			} => Self::ServerLoader {
				server: server.clone(),
				client_view_file: client_view_file.clone(),
			},
			Self::ClientOnly(file) => Self::ClientOnly(file.clone()),
		}
	}
}

/// Name of an immediate pack module. Vorma checks uniqueness and syntax at startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImmediatePackId<'a>(pub &'a str);

/// Explicit declaration of a layout-scoped immediate transition pack.
///
/// On coherent pages the server verifies data-bearing shells even for
/// client-only destinations. A changed shell replaces its server and client
/// outputs together. See [`crate::AppBuilder::immediate_pack`] for disclosure
/// and matching rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImmediatePackDeclaration {
	pub(crate) id: String,
	pub(crate) shell_pattern: &'static str,
	pub(crate) members: Vec<ImmediatePackMember>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImmediatePackMember {
	Local(&'static str),
	Server(&'static str),
}

impl ImmediatePackDeclaration {
	/// The unique identifier shared with build metadata.
	pub fn id(&self) -> &str {
		&self.id
	}
	/// Select the layout that must be mounted before this pack can be used.
	pub fn new<Shell: ViewPatternParams>(id: ImmediatePackId<'_>) -> Self {
		Self {
			id: id.0.to_owned(),
			shell_pattern: Shell::PATTERN,
			members: Vec::new(),
		}
	}
	/// Include an immediate view. Vorma derives routing conflicts, search policy,
	/// and required server checks from the application. The server resolves
	/// possible conflicts. Public routing hints can reveal parts of competing paths.
	pub fn member<Params: ViewPatternParams>(mut self) -> Self {
		self.members
			.push(ImmediatePackMember::Local(Params::PATTERN));
		self
	}
	/// Include a view as a layout for local descendants, but always let the
	/// server resolve it as a destination. Use this when a competing route
	/// cannot be safely separated by a bounded path test.
	pub fn server_member<Params: ViewPatternParams>(mut self) -> Self {
		self.members
			.push(ImmediatePackMember::Server(Params::PATTERN));
		self
	}
}

/// A route can declare a server loader, a client view, or both.
///
/// A view that defines no explicit component is a pass-through view: the
/// client renders its child in its place. A view with a server loader and no client
/// definition is one, and so is a view with a `createView` definition that has no
/// `component`. Its client loader still runs.
///
/// The handler runs in its own Tokio task, so a `tokio::task_local!` value that
/// the host sets is not visible to it. Per-request values that the host
/// computes travel in the request's extensions, which the context's `request_parts`
/// holds.
pub struct View<State> {
	/// Where the application declared the view.
	pub(crate) location: &'static Location<'static>,
	pub(crate) pattern: &'static str,
	pub(crate) client_only_search: Option<ClientOnlySearchSpec>,
	pub(crate) reject_unknown_search_params: bool,
	pub(crate) transition_mode: TransitionMode,
	pub(crate) error_view_file: Option<PathBuf>,
	pub(crate) kind: ViewDeclarationKind<State>,
}

impl<State> Clone for View<State> {
	fn clone(&self) -> Self {
		Self {
			location: self.location,
			pattern: self.pattern,
			client_only_search: self.client_only_search,
			reject_unknown_search_params: self.reject_unknown_search_params,
			transition_mode: self.transition_mode,
			error_view_file: self.error_view_file.clone(),
			kind: self.kind.clone(),
		}
	}
}

impl<State> fmt::Debug for View<State> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.debug_tuple("View").field(&self.pattern).finish()
	}
}

impl<State: Send + Sync + 'static> View<State> {
	/// Declares the loader of the view pattern that the handler's params type
	/// belongs to: a handler that takes
	/// `ServerViewLoaderCtx<State, UserParams, Input>` loads the pattern
	/// `UserParams::PATTERN`.
	///
	/// The handler's input is the pattern's search input: `()` reads none, and
	/// a serde struct declares the search shape that the browser shares.
	/// A string-keyed map as the input reads every key of the query, so no
	/// other loader at or above the same page can read search keys, and
	/// loading the app fails when one does. A map in a named field of a struct
	/// reads only its own single JSON query parameter, so it has no such limit.
	/// Vorma rejects top-level fields named `vorma-json` or `vorma-assets` at startup.
	/// Its output is the view's data: `()` means none. Its declared
	/// errors are the public errors that the browser's error components
	/// receive.
	///
	/// A view must use its parent layout's parameter names, as in
	/// `/users/:user_id` and `/users/:user_id/posts`. Immediate transitions
	/// compare these parameters by name before reusing a mounted layout.
	/// Siblings can name a parameter independently if no ancestor binds it.
	///
	/// When a `GET` request's path matches both a view pattern and the pattern
	/// of a `GET` [`ApiEndpoint`], the more specific pattern handles the
	/// request. Patterns compare by their segments in order, without the
	/// index segment: at the first position where they differ, a static
	/// segment is more specific than a dynamic segment, and a dynamic segment
	/// is more specific than a splat, and a pattern that ends at that position
	/// is more specific than a longer one. Static text, parameter names, and
	/// trailing slashes do not count. For example, the view pattern `/api/docs`
	/// handles `/api/docs` next to the endpoint pattern `/api/*`, and the
	/// endpoint pattern `/files/recent` handles `/files/recent` next to the
	/// view pattern `/files/*`. Loading the app fails for a view pattern and a
	/// `GET` endpoint pattern that can match one path and are equally
	/// specific, such as the view pattern `/users/_index` and the endpoint
	/// pattern `/users/`.
	///
	/// # URL search parameter rules
	///
	/// When `Input` is not `()`, every top-level field of `Input` owns one URL
	/// query key and encodes using one of three value-disjoint forms:
	///
	/// 1. Plain single value (`?page=2&q=rust`) for non-nullable scalars and
	///    `Option<NonNullableScalar>` (absent decodes as `None`).
	/// 2. Repeated plain keys (`?tag=a&tag=b`) for `Vec<NonNullableScalar>`
	///    (compatible with native `<form method="GET">` checkboxes and
	///    multi-select inputs; absent decodes as `[]` with `#[serde(default)]`).
	/// 3. Compact canonical JSON (`?filter={"min":10}`) for nested structs,
	///    maps, always-object tagged enums, `Option<Object>`, and non-scalar
	///    arrays (`Vec<Struct>`, `Vec<Vec<T>>`).
	///
	/// Because client link building is schema-less without a global route
	/// manifest, startup validation rejects ambiguous top-level field types
	/// (`Option<Vec<T>>`, `Vec<Option<Scalar>>`, `Option<Option<T>>`, required
	/// nullable scalars, root maps with nullable or `Vec<T>` values, mixed
	/// scalar/object enums, and top-level tuples); wrap any of those inside a
	/// nested struct field to encode them as Form 3 JSON. Every top-level query
	/// key across a matched route chain (server loaders and client-only search
	/// declarations) must have exactly one owner. Vorma ignores unrecognized keys
	/// unless [`Self::reject_unknown_search_params`] is enabled.
	#[track_caller]
	pub fn new<Params, Input, Output, DeclaredError, HandlerFn, Fut, G>(
		access: impl Into<Access<State, Params, Input, G>>,
		handler: HandlerFn,
	) -> Self
	where
		G: Send + Sync + 'static,
		Params: ViewPatternParams,
		Input: DeserializeOwned + TsGen,
		Output: Serialize + TsGen,
		DeclaredError: Serialize + TsGen,
		HandlerFn: Fn(ServerViewLoaderCtx<State, Params, Input, G>) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = Result<Render<Output>, TerminalOutcome<DeclaredError>>>
			+ Send
			+ 'static,
	{
		let pattern = Params::PATTERN;
		let access = Arc::new(access.into());
		let rule = access.rule.clone();
		let handler = Arc::new(handler);
		let json_objects =
			JsonObjectPositions::of::<Input>().map(|positions| positions.map(Arc::new));
		let invoke_handler = move |invocation: Invocation<State, Result<ParsedSearch, ()>>| {
			let access = access.clone();
			let handler = Arc::clone(&handler);
			let json_objects = json_objects.clone();
			// Decoding and the handler run inside the returned future, where
			// execution captures a panic, including one before the first await.
			async move {
				let prepared = match access.prepare(invocation.check_input()).await {
					Ok(prepared) => prepared,
					Err(failure) => return failure.into(),
				};
				let label = invocation.label;
				let json_objects = match json_objects {
					Ok(positions) => positions,
					Err(error) => {
						return ViewPreparation::invalid_server_result(&label, &error.to_string());
					}
				};
				let params = match Params::from_decoded_match(invocation.decoded_match) {
					Ok(params) => params,
					Err(error) if error.is_invalid_input() => return ViewPreparation::InvalidInput,
					Err(error) => {
						return ViewPreparation::invalid_server_result(&label, &error.to_string());
					}
				};
				let Ok(search) = invocation.input else {
					return ViewPreparation::InvalidInput;
				};
				let input = match search.raw_json {
					Some(raw) => {
						if let Some(objects) = json_objects.as_deref()
							&& !objects.admits(raw.as_bytes())
						{
							return ViewPreparation::InvalidInput;
						}
						match serde_json::from_slice::<Input>(raw.as_bytes()) {
							Ok(input) => input,
							Err(_) => return ViewPreparation::InvalidInput,
						}
					}
					None => match serde_json::from_value::<Input>(search.value) {
						Ok(input) => input,
						Err(_) => return ViewPreparation::InvalidInput,
					},
				};
				let authorized = match prepared.authorize(&params, &input).await {
					Ok(authorized) => authorized,
					Err(failure) => return failure.into(),
				};
				ViewPreparation::Authorized {
					validity: authorized
						.conditions
						.as_ref()
						.map(|conditions| conditions.reads.clone()),
					loader: async move {
						if matches!(
							&invocation.facts.kind,
							crate::ctx::RequestKind::Page {
								mode: crate::PageRequestMode::AssetPreload(_),
								..
							}
						) {
							return Outcome::skipped_loader();
						}
						#[cfg(feature = "coherence")]
						if invocation
							.evidence
							.authorize(&access.rule.info, &authorized)
						{
							return Outcome::skipped_loader();
						}
						let facts = invocation.facts;
						let task_ctx =
							authorized.handler_scope(&access.rule, invocation.task_ctx, &facts);
						let ctx = facts.to_server_view_loader_ctx(HandlerFacts {
							grant: authorized.grant,
							state: invocation.state,
							params,
							input,
							pattern,
							task_ctx,
						});
						from_server_view_loader_result(
							&label,
							handler(ctx).await,
							&*facts.target_resolver,
							facts.response_target(),
						)
					}
					.boxed(),
				}
			}
			.boxed()
		};
		Self {
			location: Location::caller(),
			pattern,
			client_only_search: None,
			reject_unknown_search_params: false,
			transition_mode: TransitionMode::Blocking,
			error_view_file: None,
			kind: ViewDeclarationKind::ServerLoader {
				client_view_file: None,
				server: ServerViewLoader {
					rule,
					#[cfg(feature = "coherence")]
					reusable: false,
					derive_search_shape_fn: derive_view_search_shape::<Input>,
					is_search_input_valid_fn: is_search_input_valid::<Input>,
					collect_types_fn: collect_types::<Input, Output, DeclaredError>,
					invoke_handler_fn: Arc::new(invoke_handler),
				},
			},
		}
	}

	/// Declare a data-only loader eligible for verified conditional reuse.
	/// Vorma runs middleware and the declared policy before accepting a proof.
	/// A protected result needs a complete visibility scope for every grant.
	/// Record every mutable input through `ctx.task_ctx.reads()`, including
	/// absences and conditions leading to a redirect or failure. Mark the
	/// collector unprovable when reading untracked state. Vorma can skip
	/// the loader when reusing a successful result, so keep request effects
	/// in middleware or an ordinary view. Client loaders run normally.
	#[cfg(feature = "coherence")]
	#[track_caller]
	pub fn reusable<Params, Input, Output, DeclaredError, HandlerFn, Fut, G>(
		access: impl Into<Access<State, Params, Input, G>>,
		handler: HandlerFn,
	) -> Self
	where
		G: Send + Sync + 'static,
		Params: ViewPatternParams,
		Input: DeserializeOwned + TsGen,
		Output: Serialize + TsGen,
		DeclaredError: Serialize + TsGen,
		HandlerFn: Fn(crate::coherence::DataLoaderCtx<State, Params, Input, G>) -> Fut
			+ Send
			+ Sync
			+ 'static,
		Fut: Future<Output = Result<Output, TerminalOutcome<DeclaredError>>> + Send + 'static,
	{
		let mut view = Self::new(
			access,
			move |ctx: ServerViewLoaderCtx<State, Params, Input, G>| {
				let data = crate::coherence::DataLoaderCtx {
					grant: ctx.grant,
					params: ctx.params,
					input: ctx.input,
					task_ctx: ctx.task_ctx.into_reader(),
				};
				let result = handler(data);
				async move { result.await.map(Render::new) }
			},
		);
		let ViewDeclarationKind::ServerLoader { server, .. } = &mut view.kind else {
			unreachable!("new always creates a server loader")
		};
		server.reusable = true;
		view
	}

	/// Declares a server view loader with a search input type fixed at compile time to
	/// [`ViewPatternSearch::Search`], matching [`crate::PageTarget::with_search`].
	#[track_caller]
	pub fn new_typed<Params, Output, DeclaredError, HandlerFn, Fut, G>(
		access: impl Into<Access<State, Params, Params::Search, G>>,
		handler: HandlerFn,
	) -> Self
	where
		G: Send + Sync + 'static,
		Params: ViewPatternSearch,
		Params::Search: DeserializeOwned + TsGen,
		Output: Serialize + TsGen,
		DeclaredError: Serialize + TsGen,
		HandlerFn: Fn(ServerViewLoaderCtx<State, Params, Params::Search, G>) -> Fut
			+ Send
			+ Sync
			+ 'static,
		Fut: Future<Output = Result<Render<Output>, TerminalOutcome<DeclaredError>>>
			+ Send
			+ 'static,
	{
		Self::new(access, handler)
	}

	/// Declares the error component for failures at this position. The module
	/// exports a matching `createErrorView` definition or an array of definitions.
	/// The browser can load it without evaluating the successful view.
	pub fn set_error_view(mut self, file: impl Into<PathBuf>) -> Self {
		self.error_view_file = Some(file.into());
		self
	}

	/// Associates a browser client view module file with this route declaration.
	///
	/// The builder resolves relative paths against its configured project root
	/// and bundles the file for this route.
	pub fn set_client_view(mut self, file: impl Into<PathBuf>) -> Self {
		match &mut self.kind {
			ViewDeclarationKind::ServerLoader {
				client_view_file, ..
			} => *client_view_file = Some(file.into()),
			ViewDeclarationKind::ClientOnly(client_view_file) => *client_view_file = file.into(),
		}
		self
	}

	/// Declares a typed client-only search parameter struct that the browser
	/// client may update locally without a server round trip while staying on
	/// the same path. The browser checks nested JSON against the generated
	/// input type and omits each malformed top-level field independently.
	///
	/// `Search` must be a non-empty struct with every top-level field optional
	/// (`#[serde(default)]`) and non-empty field names. Declared fields apply to
	/// this view and any descendant view rendered under it, flow into generated
	/// TypeScript `input` and `search` types, work with [`crate::PageTarget`]
	/// and [`crate::PageHrefs`], must not name Vorma's reserved transport
	/// parameters (`vorma-json` and `vorma-assets`), and must not collide with any server loader
	/// search parameter or other client-only search parameter on a route chain
	/// that contains this view.
	pub fn set_client_only_search<Search>(mut self) -> Self
	where
		Search: DeserializeOwned + TsGen,
	{
		self.client_only_search = Some(ClientOnlySearchSpec {
			derive_search_shape_fn: derive_client_only_search_shape::<Search>,
			is_search_input_valid_fn: is_search_input_valid::<Search>,
			collect_type_fn: collect_client_only_search_type::<Search>,
		});
		self
	}

	/// Rejects requests matching this view (including descendant views under it)
	/// with HTTP 400 when the URL query contains any parameter key not owned by
	/// a server view loader or client-only search declaration on the matched route
	/// chain (excluding Vorma's transport parameters `vorma-json` and `vorma-assets`).
	///
	/// Typed input and access failures on the matched chain, including a
	/// dedicated not-found loader, take precedence in route order. Earlier
	/// loaders can still contribute or redirect. Otherwise the first strict
	/// view rejects unknown keys without running its loader or later loaders.
	///
	/// Whether keys are recognized or unknown, checks start concurrently.
	/// From the first strict view onward, each loader waits for descendant
	/// checks. A grant that expires while waiting fails access at that view.
	/// An earlier failure or redirect cancels later work.
	/// By default, unrecognized query keys (such as UTM or OAuth parameters)
	/// are ignored during typed search decoding.
	pub fn reject_unknown_search_params(mut self) -> Self {
		self.reject_unknown_search_params = true;
		self
	}

	/// Sets the navigation [`TransitionMode`] for this view route.
	///
	/// Routes default to [`TransitionMode::Blocking`], which waits for server
	/// loaders, `clientLoader`s, view modules, and managed stylesheets before
	/// committing and passes ready `serverOutput` and `clientOutput` props to
	/// the view. Passing [`TransitionMode::Immediate`] (equivalent to
	/// [`Self::immediate`]) allows synchronous commits with typed
	/// `LayerDataState` props when the client can resolve and render the route locally.
	pub fn transition_mode(mut self, mode: TransitionMode) -> Self {
		self.transition_mode = mode;
		self
	}

	/// Opts this view route into [`TransitionMode::Immediate`] transitions.
	///
	/// Immediate routes change how navigation commits and how generated
	/// TypeScript types shape the view's props:
	///
	/// - **Props shape:** When the route has a server loader, `props.serverOutput`
	///   has type `LayerDataState<Output, PageError>` (`idle` with `retryFn`, `pending`, `ready` with
	///   `revalidating`, or `error` with `retryFn`). When the view defines a
	///   `clientLoader`, `props.clientOutput` also uses `LayerDataState`. When
	///   the route is declared with [`Self::client_only`], `props.serverOutput`
	///   is `undefined`.
	/// - **First visits:** Use [`crate::AppBuilder::immediate_pack`] to load
	///   routes with their shell. Once the pack is ready, the client can commit
	///   locally resolved destinations without waiting for loader results.
	///   Installed hosts can supply packs through `NavigationHost.residentImmediatePacks`.
	/// - **Caching and SWR:** Set `staleTimeMillis` and `retainTimeMillis` on
	///   the TypeScript `createView` definition to control per-layer freshness
	///   and stale-while-revalidate revisits independently of ancestor routes.
	pub fn immediate(mut self) -> Self {
		self.transition_mode = TransitionMode::Immediate;
		self
	}

	/// Declares a client-only view route with no Rust server loader.
	///
	/// The `vorma-build` crate bundles `file` for `Params::PATTERN`, and Vorma
	/// serves the route as a client-only view position without executing a
	/// server loader handler. With [`Self::immediate`] and a resident pack, the client
	/// can navigate offline when it can resolve the route locally and no other
	/// position in the chain needs the server.
	#[track_caller]
	pub fn client_only<Params: ViewPatternParams>(
		_access: Public,
		file: impl Into<PathBuf>,
	) -> Self {
		Self {
			location: Location::caller(),
			pattern: Params::PATTERN,
			client_only_search: None,
			reject_unknown_search_params: false,
			transition_mode: TransitionMode::Blocking,
			error_view_file: None,
			kind: ViewDeclarationKind::ClientOnly(file.into()),
		}
	}
}

/// A dedicated not-found view loader's compiled metadata and handler invoker.
pub(crate) struct ServerNotFoundLoader<State> {
	pub(crate) rule: Arc<Rule<State>>,
	pub(crate) collect_types_fn: CollectTypes,
	pub(crate) invoke_handler_fn: HandlerInvoker<Invocation<State, ()>, ViewPreparation>,
}

impl<State> Clone for ServerNotFoundLoader<State> {
	fn clone(&self) -> Self {
		Self {
			rule: self.rule.clone(),
			collect_types_fn: self.collect_types_fn,
			invoke_handler_fn: Arc::clone(&self.invoke_handler_fn),
		}
	}
}

/// Whether a dedicated not-found view declaration runs a server loader or declares only a client view.
pub(crate) enum NotFoundViewKind<State> {
	ServerLoader {
		server: ServerNotFoundLoader<State>,
		client_view_file: Option<PathBuf>,
	},
	ClientOnly(PathBuf),
}

impl<State> Clone for NotFoundViewKind<State> {
	fn clone(&self) -> Self {
		match self {
			Self::ServerLoader {
				server,
				client_view_file,
			} => Self::ServerLoader {
				server: server.clone(),
				client_view_file: client_view_file.clone(),
			},
			Self::ClientOnly(file) => Self::ClientOnly(file.clone()),
		}
	}
}

/// A dedicated in-layout not-found view declaration: a server loader, a
/// client-only view, or both together.
///
/// Unlike [`View`], a `NotFoundView` never enters Vorma's route matcher,
/// `ViewPattern`, or [`crate::PageTarget`]. The application explicitly mounts
/// [`crate::AppService::not_found_service`] or
/// [`crate::LoadedApp::not_found_service`] at the point in its fallback chain
/// where unmatched browser page requests should render HTTP 404 inside the root
/// layout.
pub struct NotFoundView<State> {
	pub(crate) location: &'static Location<'static>,
	pub(crate) error_view_file: Option<PathBuf>,
	pub(crate) kind: NotFoundViewKind<State>,
}

impl<State> Clone for NotFoundView<State> {
	fn clone(&self) -> Self {
		Self {
			location: self.location,
			error_view_file: self.error_view_file.clone(),
			kind: self.kind.clone(),
		}
	}
}

impl<State> fmt::Debug for NotFoundView<State> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("NotFoundView")
			.finish_non_exhaustive()
	}
}

impl<State> NotFoundView<State> {
	pub(crate) fn client_view_file(&self) -> Option<&std::path::Path> {
		match &self.kind {
			NotFoundViewKind::ServerLoader {
				client_view_file, ..
			} => client_view_file.as_deref(),
			NotFoundViewKind::ClientOnly(file) => Some(file),
		}
	}

	pub(crate) fn describe(&self) -> String {
		format!("{} not_found_view", self.location)
	}
}

impl<State: Send + Sync + 'static> NotFoundView<State> {
	/// Declares a dedicated not-found view with a Rust server loader.
	#[track_caller]
	pub fn new<Output, DeclaredError, HandlerFn, Fut, G>(
		access: impl Into<Access<State, (), (), G>>,
		handler: HandlerFn,
	) -> Self
	where
		G: Send + Sync + 'static,
		Output: Serialize + TsGen,
		DeclaredError: Serialize + TsGen,
		HandlerFn: Fn(ServerNotFoundLoaderCtx<State, G>) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = Result<Render<Output>, TerminalOutcome<DeclaredError>>>
			+ Send
			+ 'static,
	{
		let access = Arc::new(access.into());
		let rule = access.rule.clone();
		let handler = Arc::new(handler);
		let invoke_handler =
			move |invocation: Invocation<State, ()>| -> BoxFuture<'static, ViewPreparation> {
				let handler = Arc::clone(&handler);
				let access = access.clone();
				async move {
					let prepared = match access.prepare(invocation.check_input()).await {
						Ok(prepared) => prepared,
						Err(failure) => return failure.into(),
					};
					let authorized = match prepared.authorize(&(), &()).await {
						Ok(authorized) => authorized,
						Err(failure) => return failure.into(),
					};
					ViewPreparation::Authorized {
						validity: authorized
							.conditions
							.as_ref()
							.map(|conditions| conditions.reads.clone()),
						loader: async move {
							if matches!(
								&invocation.facts.kind,
								crate::ctx::RequestKind::Page {
									mode: crate::PageRequestMode::AssetPreload(_),
									..
								}
							) {
								return Outcome::skipped_loader();
							}
							let facts = invocation.facts;
							let task_ctx =
								authorized.handler_scope(&access.rule, invocation.task_ctx, &facts);
							let ctx = facts.to_server_not_found_loader_ctx(
								authorized.grant,
								invocation.state,
								task_ctx,
							);
							from_server_view_loader_result(
								&invocation.label,
								handler(ctx).await,
								&*facts.target_resolver,
								facts.response_target(),
							)
						}
						.boxed(),
					}
				}
				.boxed()
			};
		Self {
			location: Location::caller(),
			error_view_file: None,
			kind: NotFoundViewKind::ServerLoader {
				client_view_file: None,
				server: ServerNotFoundLoader {
					rule,
					collect_types_fn: collect_types::<(), Output, DeclaredError>,
					invoke_handler_fn: Arc::new(invoke_handler),
				},
			},
		}
	}

	/// Declares the error component for failures at this position. The module
	/// exports a matching `createErrorView` definition or an array of definitions.
	/// The browser can load it without evaluating the successful view.
	pub fn set_error_view(mut self, file: impl Into<PathBuf>) -> Self {
		self.error_view_file = Some(file.into());
		self
	}

	/// Associates a browser client view module file with this not-found view declaration.
	pub fn set_client_view(mut self, file: impl Into<PathBuf>) -> Self {
		match &mut self.kind {
			NotFoundViewKind::ServerLoader {
				client_view_file, ..
			} => *client_view_file = Some(file.into()),
			NotFoundViewKind::ClientOnly(client_view_file) => *client_view_file = file.into(),
		}
		self
	}

	/// Declares a client-only not-found view with no Rust server loader.
	#[track_caller]
	pub fn client_only(_access: Public, file: impl Into<PathBuf>) -> Self {
		Self {
			location: Location::caller(),
			error_view_file: None,
			kind: NotFoundViewKind::ClientOnly(file.into()),
		}
	}
}

pub use vorma_contract::contract::{ApiEndpointInputKind, ApiEndpointKind};

pub(crate) struct ApiEndpointInvocationInput {
	pub(crate) source: ApiEndpointInputSource,
	pub(crate) validation: Result<(), InputError>,
}

/// An endpoint's raw input, read according to its input kind.
#[doc(hidden)]
pub enum ApiEndpointInputSource {
	/// No input.
	None,
	/// Search parameters, parsed with the endpoint's search shape.
	Search {
		/// Parsed JSON value.
		value: serde_json::Value,
		/// Assembled raw JSON bytes when the shape includes Form 3 JSON fields.
		raw_json: Option<String>,
	},
	/// A collected JSON body.
	Json(Bytes),
	/// A form body, which is read as it is decoded.
	FormData {
		/// The form's media type, read from the request's content type.
		media_type: FormContentType,
		/// The endpoint's body limit, form limits, and upload directory.
		config: FormDecodeConfig,
		/// The body's chunks.
		body: FormBody,
	},
}

/// The limits of an API endpoint's form input and the directory of its
/// uploaded files, which [`ApiEndpoint::set_form_input_limits`] sets.
///
/// Vorma decodes a form as the body arrives. Each multipart part with a
/// `filename` or `filename*` parameter becomes a temporary file in
/// `upload_dir`, which exists until the handler drops its
/// [`UploadedFile`](crate::UploadedFile), and Vorma keeps every text value in
/// memory. The body limit of the endpoint
/// ([`App::max_request_body_size`](crate::App::max_request_body_size) or
/// [`ApiEndpoint::set_max_request_body_size`]) bounds the whole body, and these
/// limits bound its parts. A form that exceeds a limit fails the request with
/// status 413, and the handler does not run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormInputLimits {
	/// The largest number of parts in one form, counting each repeated name
	/// and each file. It also bounds the number of temporary files that one
	/// request creates.
	pub max_parts: usize,
	/// The largest size, in bytes, of one text value.
	pub max_text_size: usize,
	/// The largest size, in bytes, of one uploaded file.
	pub max_file_size: usize,
	/// The directory in which Vorma stores uploaded files.
	pub upload_dir: UploadDir,
}

/// The directory in which Vorma stores the uploaded files of a form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UploadDir {
	/// The system's temporary directory, as [`std::env::temp_dir`] returns
	/// it. On some systems it is a memory-backed file system, such as `tmpfs`.
	SystemTempDir,
	/// This directory, which must exist when a request arrives.
	Path(PathBuf),
}

impl FormInputLimits {
	/// The configuration of the form decoder for a body limit of `max_size`.
	pub(crate) fn to_decode_config(&self, max_size: usize) -> FormDecodeConfig {
		FormDecodeConfig {
			limits: primitives_rs::http::form_data::FormLimits {
				max_size,
				max_parts: Some(self.max_parts),
				max_text_size: Some(self.max_text_size),
				max_file_size: Some(self.max_file_size),
			},
			upload_dir: match &self.upload_dir {
				UploadDir::SystemTempDir => None,
				UploadDir::Path(path) => Some(path.clone()),
			},
		}
	}
}

/// Why endpoint input could not be decoded.
#[doc(hidden)]
#[derive(Debug)]
pub enum InputError {
	/// The input does not fit its type.
	Invalid,
	/// The request's `Content-Type` is not one that the endpoint reads: for a
	/// JSON body, `application/json` or a media type that ends in `+json`; for a
	/// form, `application/x-www-form-urlencoded` or `multipart/form-data`.
	UnsupportedMediaType,
	/// The form exceeded the endpoint's input-size limit.
	PayloadTooLarge,
	/// The request body could not be read.
	BodyRead(Box<dyn std::error::Error + Send + Sync>),
	/// An uploaded file could not be stored.
	Storage(std::io::Error),
}

impl From<FormDecodeError> for InputError {
	fn from(error: FormDecodeError) -> Self {
		match error {
			FormDecodeError::MalformedMultipart => Self::Invalid,
			FormDecodeError::LimitExceeded(_) => Self::PayloadTooLarge,
			FormDecodeError::BodyRead(error) => Self::BodyRead(error),
			FormDecodeError::Storage(error) => Self::Storage(error),
		}
	}
}

/// The outcome of input that could not be decoded: 400 for invalid input or a
/// body that could not be read, 413 for a body that a body limit stopped, 415
/// for a body with an unsupported media type, and 500 for an upload that could
/// not be stored.
pub(crate) fn input_failure_outcome(label: &HandlerLabel, error: InputError) -> Outcome {
	match error {
		InputError::Invalid => invalid_input_outcome(),
		InputError::PayloadTooLarge => Outcome::Failure {
			contribution: crate::outcome::Contribution::default(),
			status: http::StatusCode::PAYLOAD_TOO_LARGE,
			public_error: None,
		},
		InputError::UnsupportedMediaType => Outcome::Failure {
			contribution: crate::outcome::Contribution::default(),
			status: http::StatusCode::UNSUPPORTED_MEDIA_TYPE,
			public_error: None,
		},
		InputError::BodyRead(error) => Outcome::Failure {
			contribution: crate::outcome::Contribution::default(),
			status: body_read_failure_status(&*error),
			public_error: None,
		},
		InputError::Storage(error) => {
			tracing::error!(
				handler = label.span_name(),
				pattern = label.pattern(),
				error = &error as &(dyn std::error::Error + 'static),
				"Vorma could not store an uploaded file",
			);
			Outcome::internal_server_error()
		}
	}
}

/// A host such as axum can wrap a body limit error in its own error type.
pub(crate) fn body_read_failure_status(
	error: &(dyn std::error::Error + 'static),
) -> http::StatusCode {
	let mut current = Some(error);
	while let Some(error) = current {
		if error.is::<http_body_util::LengthLimitError>() {
			return http::StatusCode::PAYLOAD_TOO_LARGE;
		}
		current = error.source();
	}
	http::StatusCode::BAD_REQUEST
}

/// An API endpoint's input type: `()` for none, [`FormInput`] for a form body,
/// or a serde type. A `GET` endpoint reads a serde type from the URL's search
/// parameters, and any other method reads it from the JSON body. A request
/// with a `Content-Type` other than `application/json` or a media type that ends in
/// `+json` gets a 415 failure because a cross-site form can send a body with
/// another media type without a CORS preflight.
///
/// A JSON body must have an object wherever the input type has a struct, at
/// any depth. serde's derived `Deserialize` would also accept an array of the
/// struct's field values in declaration order, but Vorma answers such a body
/// with a 400 failure and does not run the handler. In an enum, the structs
/// are those of the variant that the body's tag selects; in an untagged enum
/// with variants that have the same JSON shape, a body that one variant admits is
/// admitted. When a key repeats in one JSON object, every occurrence must pass
/// this check. Vorma checks the body in one pass before it decodes the
/// input, and it skips the parts of the body that the input type does not
/// declare as the input's own decoding skips an unknown field, without
/// storing them. A body that is not valid JSON gets a 400 failure, and so does
/// a body that nests arrays and objects deeper than 128 levels where the
/// input type declares a value.
///
/// Every [`ApiEndpointKind::Mutation`] endpoint enforces stateless cross-origin
/// protection by default before task middleware, body decoding, and the handler
/// run, including endpoints with `()` or [`FormInput`] input. Vorma checks
/// `Sec-Fetch-Site` (allowing `"same-origin"` and `"none"`) and falls back to
/// comparing `Origin` against the request authority when `Sec-Fetch-Site` is
/// absent. Requests that omit both headers (such as non-browser clients) are
/// allowed. Cross-origin browser requests receive HTTP 403 unless the origin is
/// listed in [`App::trusted_origins`](crate::App::trusted_origins) or the
/// endpoint opts out with [`ApiEndpoint::dangerous_allow_cross_origin`]. A mutation
/// endpoint cannot use `GET`.
///
/// Vorma reserves `vorma-json` and `vorma-assets` in `GET` endpoint search fields.
pub trait ApiEndpointInput: TsGen + Sized + Send + 'static {
	/// Where this input arrives for an endpoint with this method.
	#[doc(hidden)]
	fn __input_kind(method: &Method) -> Result<ApiEndpointInputKind, &'static str>;

	/// Decodes the input from its raw source.
	#[doc(hidden)]
	fn __decode(source: ApiEndpointInputSource) -> BoxFuture<'static, Result<Self, InputError>>;

	/// Whether this search input, as an endpoint target supplies it, fits the
	/// input type.
	#[doc(hidden)]
	fn __is_search_input_valid(value: serde_json::Value) -> bool;
}

impl<Input: DeserializeOwned + TsGen + Send + 'static> ApiEndpointInput for Input {
	fn __input_kind(method: &Method) -> Result<ApiEndpointInputKind, &'static str> {
		Ok(if is_unit::<Input>() {
			ApiEndpointInputKind::None
		} else {
			vorma_contract::endpoint_value_input(method.as_str())
		})
	}

	fn __decode(source: ApiEndpointInputSource) -> BoxFuture<'static, Result<Self, InputError>> {
		let decoded = match source {
			ApiEndpointInputSource::None => {
				serde_json::from_value(serde_json::Value::Null).map_err(|_| InputError::Invalid)
			}
			ApiEndpointInputSource::Search { value, raw_json } => match raw_json {
				Some(raw) => {
					serde_json::from_slice(raw.as_bytes()).map_err(|_| InputError::Invalid)
				}
				None => serde_json::from_value(value).map_err(|_| InputError::Invalid),
			},
			ApiEndpointInputSource::Json(bytes) => {
				serde_json::from_slice(&bytes).map_err(|_| InputError::Invalid)
			}
			ApiEndpointInputSource::FormData { .. } => Err(InputError::Invalid),
		};
		future::ready(decoded).boxed()
	}

	fn __is_search_input_valid(value: serde_json::Value) -> bool {
		is_search_input_valid::<Input>(value)
	}
}

impl<Form: DeserializeOwned + TsGen> ApiEndpointInput for FormInput<Form> {
	fn __input_kind(method: &Method) -> Result<ApiEndpointInputKind, &'static str> {
		vorma_contract::endpoint_form_input(method.as_str())
	}

	fn __decode(source: ApiEndpointInputSource) -> BoxFuture<'static, Result<Self, InputError>> {
		async move {
			let ApiEndpointInputSource::FormData {
				media_type,
				body,
				config,
			} = source
			else {
				return Err(InputError::Invalid);
			};
			Ok(FormInput(
				decode_form_data(media_type, body, config)
					.await?
					.into_deserialized::<Form>()
					.map_err(|_| InputError::Invalid)?,
			))
		}
		.boxed()
	}

	fn __is_search_input_valid(_value: serde_json::Value) -> bool {
		false
	}
}

#[derive(Clone)]
pub(crate) enum RedirectVersion {
	Primary,
	Exact(String),
}

/// An API endpoint: one method and pattern that answers with data.
///
/// Middleware and request prerequisites precede response format and cursor
/// errors. When the path and query identify the resource without a body,
/// resource authorization also precedes those errors and unknown-key rejection.
/// An invalid response format or cursor never causes a body read.
///
/// The handler runs in its own Tokio task, so a `tokio::task_local!` value that
/// the host sets is not visible to it. Per-request values that the host
/// computes travel in the request's extensions, which the context's `request_parts`
/// holds.
pub struct ApiEndpoint<State> {
	pub(crate) rule: Arc<Rule<State>>,
	pub(crate) semantic_revision: Option<std::num::NonZeroU64>,
	pub(crate) reply_contract: Option<crate::ApiReplyContract>,
	pub(crate) redirects: Vec<(&'static str, RedirectVersion)>,
	pub(crate) request_policy: crate::EndpointRequestPolicy,
	pub(crate) additional: Vec<(String, Self)>,
	#[cfg(feature = "coherence")]
	pub(crate) tracked: bool,
	/// Where the application declared the endpoint.
	pub(crate) location: &'static Location<'static>,
	pub(crate) kind: ApiEndpointKind,
	pub(crate) method: Method,
	pub(crate) pattern: &'static str,
	pub(crate) determine_input_kind_fn: fn(&Method) -> Result<ApiEndpointInputKind, &'static str>,
	pub(crate) derive_search_shape_fn: fn() -> Result<SearchShape, SearchShapeError>,
	pub(crate) is_search_input_valid_fn: fn(serde_json::Value) -> bool,
	pub(crate) max_request_body_size: Option<usize>,
	/// `None` until [`Self::set_form_input_limits`] sets them.
	pub(crate) form_input_limits: Option<FormInputLimits>,
	/// `false` until [`Self::dangerous_allow_cross_origin`] opts a mutation out of default
	/// same-origin protection.
	pub(crate) dangerous_allow_cross_origin: bool,
	/// `false` until [`Self::reject_unknown_search_params`] enables strict
	/// unknown-query-key rejection on a `GET` endpoint.
	pub(crate) reject_unknown_search_params: bool,
	pub(crate) types: ApiEndpointTypes,
	pub(crate) collect_types_fn: CollectTypes,
	pub(crate) invoke_handler_fn: HandlerInvoker<Invocation<State, ApiEndpointInvocationInput>>,
}

impl<State> ApiEndpoint<State> {
	pub(crate) fn access(&self) -> &AccessInfo {
		&self.rule.info
	}
}

impl<State> Clone for ApiEndpoint<State> {
	fn clone(&self) -> Self {
		Self {
			rule: self.rule.clone(),
			location: self.location,
			semantic_revision: self.semantic_revision,
			reply_contract: self.reply_contract.clone(),
			redirects: self.redirects.clone(),
			request_policy: self.request_policy,
			additional: self.additional.clone(),
			kind: self.kind,
			#[cfg(feature = "coherence")]
			tracked: self.tracked,
			method: self.method.clone(),
			pattern: self.pattern,
			determine_input_kind_fn: self.determine_input_kind_fn,
			derive_search_shape_fn: self.derive_search_shape_fn,
			is_search_input_valid_fn: self.is_search_input_valid_fn,
			max_request_body_size: self.max_request_body_size,
			form_input_limits: self.form_input_limits.clone(),
			dangerous_allow_cross_origin: self.dangerous_allow_cross_origin,
			reject_unknown_search_params: self.reject_unknown_search_params,
			types: self.types,
			collect_types_fn: self.collect_types_fn,
			invoke_handler_fn: Arc::clone(&self.invoke_handler_fn),
		}
	}
}

impl<State> fmt::Debug for ApiEndpoint<State> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("ApiEndpoint")
			.field("kind", &self.kind)
			.field("method", &self.method)
			.field("pattern", &self.pattern)
			.finish()
	}
}

impl<State: Send + Sync + 'static> ApiEndpoint<State> {
	/// Declares an endpoint of the API pattern that the handler's params type
	/// belongs to: a handler that takes
	/// `ApiEndpointCtx<State, UserApiParams, Input>` serves the pattern
	/// `UserApiParams::PATTERN`. `kind` decides how the browser treats a
	/// call, and `method` decides where input arrives, as
	/// [`ApiEndpointInput`] describes.
	///
	/// Vorma reads at most
	/// [`App::max_request_body_size`](crate::App::max_request_body_size) of
	/// a JSON or form body, including uploaded files, unless
	/// [`Self::set_max_request_body_size`] sets another limit for this
	/// endpoint. An endpoint with [`FormInput`] input must also state its form
	/// limits with [`Self::set_form_input_limits`], and loading the app fails
	/// for one that does not.
	///
	/// When a `GET` request's path matches both a `GET` endpoint's pattern and
	/// a view pattern, the more specific pattern handles the request, by the
	/// rule that [`View::new`] describes. Loading the app fails for a
	/// `GET` endpoint pattern and a view pattern that can match one path and
	/// are equally specific.
	#[track_caller]
	pub fn new<Params, Input, Output, DeclaredError, HandlerFn, Fut, G>(
		access: impl Into<Access<State, Params, Input, G>>,
		kind: ApiEndpointKind,
		method: Method,
		handler: HandlerFn,
	) -> Self
	where
		G: Send + Sync + 'static,
		Params: ApiPatternParams,
		Input: ApiEndpointInput,
		Output: Serialize + TsGen + 'static,
		DeclaredError: Serialize + TsGen + 'static,
		HandlerFn: Fn(ApiEndpointCtx<State, Params, Input, G>) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = Result<ApiEndpointResult<Output>, TerminalOutcome<DeclaredError>>>
			+ Send
			+ 'static,
	{
		Self::declare(access, kind, method, handler)
	}

	/// Declares a typed server-sent event endpoint. Queries and mutations have
	/// the same input, middleware, and cross-origin rules as [`Self::new`].
	/// A public producer controls its own reads and can queue events. Use
	/// [`Self::protected_projection`] for data that requires continuing access.
	#[track_caller]
	pub fn event_stream<Params, Input, Event, DeclaredError, HandlerFn, Fut>(
		access: impl PublicAccess,
		kind: ApiEndpointKind,
		method: Method,
		handler: HandlerFn,
	) -> Self
	where
		Params: ApiPatternParams,
		Input: ApiEndpointInput,
		Event: Serialize + TsGen + 'static,
		DeclaredError: Serialize + TsGen + Send + 'static,
		HandlerFn: Fn(ApiEndpointCtx<State, Params, Input>) -> Fut + Send + Sync + 'static,
		Fut: Future<
				Output = Result<
					crate::EventStream<Event, DeclaredError>,
					TerminalOutcome<DeclaredError>,
				>,
			> + Send
			+ 'static,
	{
		Self::declare(access, kind, method, handler)
	}

	#[track_caller]
	pub(crate) fn declare<Params, Input, Success, DeclaredError, HandlerFn, Fut, G>(
		access: impl Into<Access<State, Params, Input, G>>,
		kind: ApiEndpointKind,
		method: Method,
		handler: HandlerFn,
	) -> Self
	where
		G: Send + Sync + 'static,
		Params: ApiPatternParams,
		Input: ApiEndpointInput,
		Success: EndpointSuccess + 'static,
		DeclaredError: Serialize + TsGen + 'static,
		HandlerFn: Fn(ApiEndpointCtx<State, Params, Input, G>) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = Result<Success, TerminalOutcome<DeclaredError>>> + Send + 'static,
	{
		let types = ApiEndpointTypes {
			response_kind: Success::RESPONSE_KIND,
			input: TypeId::of::<Input>(),
			output: TypeId::of::<Success::Output>(),
			declared_error: TypeId::of::<DeclaredError>(),
		};
		let pattern = Params::PATTERN;
		let access = Arc::new(access.into());
		let rule = access.rule.clone();
		let handler = Arc::new(handler);
		let json_objects = if matches!(
			Input::__input_kind(&method),
			Ok(ApiEndpointInputKind::Json | ApiEndpointInputKind::Search)
		) {
			JsonObjectPositions::of::<Input>().map(|positions| positions.map(Arc::new))
		} else {
			Ok(None)
		};
		let invoke_handler = move |invocation: Invocation<State, ApiEndpointInvocationInput>| {
			let crate::ctx::RequestKind::ApiEndpoint { matched, .. } = &invocation.facts.kind
			else {
				unreachable!("endpoint invocation requires a selected endpoint");
			};
			let responding = RespondingApiEndpoint {
				conditional_request: invocation.facts.conditional_request.clone(),
				request_policy: matched.request_policy,
				method: matched.method.clone(),
				pattern: matched.pattern,
				typed_version: invocation
					.facts
					.request_parts
					.headers
					.contains_key(crate::finalize::API_VERSION_HEADER)
					.then(|| matched.version.clone()),
			};
			let access = access.clone();
			let handler = Arc::clone(&handler);
			let json_objects = json_objects.clone();
			async move {
				let prepared = match access.prepare(invocation.check_input()).await {
					Ok(prepared) => prepared,
					Err(failure) => return failure.into(),
				};
				let label = invocation.label;
				let json_objects = match json_objects {
					Ok(positions) => positions,
					Err(error) => return invalid_server_result_outcome(&label, &error.to_string()),
				};
				let params = match Params::from_decoded_match(invocation.decoded_match) {
					Ok(params) => params,
					Err(error) if error.is_invalid_input() => {
						return input_failure_outcome(&label, InputError::Invalid);
					}
					Err(error) => return invalid_server_result_outcome(&label, &error.to_string()),
				};
				// The input type's own decoding then reads the same bytes so that it keeps
				// rejecting what it rejects, such as a repeated field.
				if let Some(objects) = json_objects.as_deref() {
					let bytes = match &invocation.input.source {
						ApiEndpointInputSource::Json(bytes) => Some(bytes.as_ref()),
						ApiEndpointInputSource::Search {
							raw_json: Some(raw),
							..
						} => Some(raw.as_bytes()),
						_ => None,
					};
					if let Some(bytes) = bytes
						&& !objects.admits(bytes)
					{
						return input_failure_outcome(&label, InputError::Invalid);
					}
				}
				let input = match Input::__decode(invocation.input.source).await {
					Ok(input) => input,
					Err(error) => return input_failure_outcome(&label, error),
				};
				let authorized = match prepared.authorize(&params, &input).await {
					Ok(authorized) => authorized,
					Err(failure) => return failure.into(),
				};
				if let Err(error) = invocation.input.validation {
					return input_failure_outcome(&label, error);
				}
				#[cfg(feature = "coherence")]
				invocation
					.evidence
					.authorize(&access.rule.info, &authorized);
				let task_ctx =
					authorized.handler_scope(&access.rule, invocation.task_ctx, &invocation.facts);
				let ctx = invocation.facts.to_api_endpoint_ctx(HandlerFacts {
					grant: authorized.grant,
					state: invocation.state,
					params,
					input,
					pattern,
					task_ctx,
				});
				from_api_endpoint_result(
					&label,
					&responding,
					handler(ctx).await,
					&*invocation.facts.target_resolver,
				)
			}
			.boxed()
		};
		Self {
			location: Location::caller(),
			semantic_revision: None,
			reply_contract: None,
			redirects: Vec::new(),
			request_policy: crate::EndpointRequestPolicy {
				cache: rule.cache,
				..Default::default()
			},
			rule,
			additional: Vec::new(),
			kind,
			method,
			pattern,
			determine_input_kind_fn: Input::__input_kind,
			derive_search_shape_fn: derive_search_shape::<Input>,
			is_search_input_valid_fn: Input::__is_search_input_valid,
			max_request_body_size: None,
			form_input_limits: None,
			dangerous_allow_cross_origin: false,
			#[cfg(feature = "coherence")]
			tracked: false,
			reject_unknown_search_params: false,
			types,
			collect_types_fn: |registry| {
				let mut types = collect_types::<Input, Success::Output, DeclaredError>(registry)?;
				if Success::RESPONSE_KIND == crate::ApiEndpointResponseKind::EventStream {
					types.output = Some(Success::Output::type_ref_for(TypePhase::Serialize));
				}
				Ok(types)
			},
			invoke_handler_fn: Arc::new(invoke_handler),
		}
	}

	/// Change this revision when an operation changes meaning without changing
	/// its wire shape. Examples include changes to defaults, path parameters,
	/// custom decoders, unknown fields or the order of overlapping untagged
	/// alternatives. Omission denotes the original meaning. Never reuse a
	/// revision for incompatible semantics.
	///
	/// If endpoints share a [reply contract](Self::reply_contract), use its
	/// revision for changes to result semantics such as units or stream cursors.
	/// An input-only change does not require a new reply revision.
	pub fn semantic_revision(mut self, revision: std::num::NonZeroU64) -> Self {
		self.semantic_revision = Some(revision);
		self
	}

	/// Declare the shared meaning of a redirect source or destination.
	/// A given meaning and revision must always have the same output, declared
	/// errors and transport, including stream event and cursor semantics.
	/// Vorma checks structural wire shapes independently of Rust type names.
	/// Typed redirects require a shared contract. Ordinary HTTP redirects can
	/// omit it on both endpoints when the transport, output and declared error
	/// types match exactly. Forwarding a body always requires identical input types.
	pub fn reply_contract(mut self, contract: crate::ApiReplyContract) -> Self {
		self.reply_contract = Some(contract);
		self
	}

	/// Permit a typed redirect to this GET query's primary declaration. Both
	/// endpoints must declare the same [`Self::reply_contract`]. Loading
	/// verifies the binding. The concrete URL must also reach that query.
	/// The follow-up request runs its own middleware and access checks.
	pub fn allow_redirect_to<Params: ApiPatternParams>(mut self) -> Self {
		self.redirects
			.push((Params::PATTERN, RedirectVersion::Primary));
		self
	}

	/// Permit a typed redirect to a specific version of a GET query. This
	/// applies the same checks as [`Self::allow_redirect_to`] and keeps the
	/// destination version fixed when the primary query changes. Declare a
	/// destination only once per source pattern and version.
	pub fn allow_redirect_to_version<Params: ApiPatternParams>(
		mut self,
		version: impl Into<String>,
	) -> Self {
		self.redirects
			.push((Params::PATTERN, RedirectVersion::Exact(version.into())));
		self
	}

	/// Require a matching typed contract before middleware runs. By default,
	/// ordinary HTTP requests can also call the primary declaration.
	pub fn typed_only(mut self) -> Self {
		self.request_policy.admission = crate::EndpointAdmission::TypedOnly;
		self
	}

	/// Serve another complete request and reply contract on this route.
	/// Supply the endpoint digest from the frozen client declaration. Loading
	/// fails if the digest, including current shared request requirements,
	/// differs. Only the primary handler is exported or accessible to ordinary
	/// HTTP requests. The additional handler must enforce the same current
	/// permissions and reach the same domain operation. Each version defines
	/// its input encoding and response transport. All versions share admission,
	/// origin protection, applicable limits and reuse policy.
	///
	/// Apply an older edit under its original concurrency precondition and
	/// preserve fields that the older client cannot name. Before committing,
	/// ensure that the selected version can represent every possible outcome,
	/// including declared errors. A lost reply can still leave a caller
	/// uncertain about the outcome.
	pub fn also_serve(mut self, frozen_version: impl Into<String>, endpoint: Self) -> Self {
		self.additional.push((frozen_version.into(), endpoint));
		self
	}

	/// Track a JSON query for selective invalidation. Return an output other
	/// than `()` and read mutable data through the task context. Vorma runs
	/// the query even when a previous result has a valid proof.
	#[cfg(feature = "coherence")]
	#[track_caller]
	pub fn tracked_query<Params, Input, Output, DeclaredError, HandlerFn, Fut, G>(
		access: impl Into<Access<State, Params, Input, G>>,
		method: Method,
		handler: HandlerFn,
	) -> Self
	where
		G: Send + Sync + 'static,
		Params: ApiPatternParams,
		Input: ApiEndpointInput,
		Output: Serialize + TsGen + 'static,
		DeclaredError: Serialize + TsGen + 'static,
		HandlerFn: Fn(crate::coherence::DataLoaderCtx<State, Params, Input, G>) -> Fut
			+ Send
			+ Sync
			+ 'static,
		Fut: Future<Output = Result<ApiEndpointResult<Output>, TerminalOutcome<DeclaredError>>>
			+ Send
			+ 'static,
	{
		let mut endpoint = Self::query(
			access,
			method,
			move |ctx: ApiEndpointCtx<State, Params, Input, G>| {
				handler(crate::coherence::DataLoaderCtx {
					grant: ctx.grant,
					params: ctx.params,
					input: ctx.input,
					task_ctx: ctx.task_ctx.into_reader(),
				})
			},
		);
		endpoint.tracked = true;
		endpoint
	}

	/// Track a JSON mutation for selective invalidation. Capture each transaction
	/// in the write collector and invalidate the source on commit. An uncertain
	/// outcome or failed validation requires the browser to revalidate all results.
	#[cfg(feature = "coherence")]
	#[track_caller]
	pub fn tracked_mutation<Params, Input, Output, DeclaredError, HandlerFn, Fut, G>(
		access: impl Into<Access<State, Params, Input, G>>,
		method: Method,
		handler: HandlerFn,
	) -> Self
	where
		G: Send + Sync + 'static,
		Params: ApiPatternParams,
		Input: ApiEndpointInput,
		Output: Serialize + TsGen + 'static,
		DeclaredError: Serialize + TsGen + 'static,
		HandlerFn: Fn(ApiEndpointCtx<State, Params, Input, G>) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = Result<ApiEndpointResult<Output>, TerminalOutcome<DeclaredError>>>
			+ Send
			+ 'static,
	{
		let mut endpoint = Self::new(access, ApiEndpointKind::Mutation, method, handler);
		endpoint.tracked = true;
		endpoint
	}

	/// Declares a `GET` query API endpoint. Rejects [`FormInput`] at compile
	/// time because `GET` endpoints read query parameters rather than request bodies.
	///
	/// `Input` follows the same three value-disjoint URL query forms as
	/// [`View::new`] (plain scalars and `Option<Scalar>`, repeated plain
	/// keys for `Vec<Scalar>`, and compact canonical JSON for nested structs,
	/// maps, tagged enums, and non-scalar arrays). Unrecognized query keys are
	/// ignored by default unless [`Self::reject_unknown_search_params`] is set.
	#[track_caller]
	pub fn get_query<Params, Input, Output, DeclaredError, HandlerFn, Fut, G>(
		access: impl Into<Access<State, Params, Input, G>>,
		handler: HandlerFn,
	) -> Self
	where
		G: Send + Sync + 'static,
		Params: ApiPatternParams,
		Input: DeserializeOwned + TsGen + Send + 'static,
		Output: Serialize + TsGen + 'static,
		DeclaredError: Serialize + TsGen + 'static,
		HandlerFn: Fn(ApiEndpointCtx<State, Params, Input, G>) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = Result<ApiEndpointResult<Output>, TerminalOutcome<DeclaredError>>>
			+ Send
			+ 'static,
	{
		Self::new(access, ApiEndpointKind::Query, Method::GET, handler)
	}

	/// Declares a query API endpoint with the given HTTP method.
	#[track_caller]
	pub fn query<Params, Input, Output, DeclaredError, HandlerFn, Fut, G>(
		access: impl Into<Access<State, Params, Input, G>>,
		method: Method,
		handler: HandlerFn,
	) -> Self
	where
		G: Send + Sync + 'static,
		Params: ApiPatternParams,
		Input: ApiEndpointInput,
		Output: Serialize + TsGen + 'static,
		DeclaredError: Serialize + TsGen + 'static,
		HandlerFn: Fn(ApiEndpointCtx<State, Params, Input, G>) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = Result<ApiEndpointResult<Output>, TerminalOutcome<DeclaredError>>>
			+ Send
			+ 'static,
	{
		Self::new(access, ApiEndpointKind::Query, method, handler)
	}

	/// Declares a `POST` mutation API endpoint with JSON (or empty `()`) input.
	/// Use [`Self::form_mutation`] for endpoints accepting [`FormInput`].
	#[track_caller]
	pub fn post_mutation<Params, Input, Output, DeclaredError, HandlerFn, Fut, G>(
		access: impl Into<Access<State, Params, Input, G>>,
		handler: HandlerFn,
	) -> Self
	where
		G: Send + Sync + 'static,
		Params: ApiPatternParams,
		Input: DeserializeOwned + TsGen + Send + 'static,
		Output: Serialize + TsGen + 'static,
		DeclaredError: Serialize + TsGen + 'static,
		HandlerFn: Fn(ApiEndpointCtx<State, Params, Input, G>) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = Result<ApiEndpointResult<Output>, TerminalOutcome<DeclaredError>>>
			+ Send
			+ 'static,
	{
		Self::new(access, ApiEndpointKind::Mutation, Method::POST, handler)
	}

	/// Declares a mutation API endpoint with the given HTTP method and JSON
	/// (or empty `()`) input. Use [`Self::form_mutation`] for [`FormInput`].
	#[track_caller]
	pub fn mutation<Params, Input, Output, DeclaredError, HandlerFn, Fut, G>(
		access: impl Into<Access<State, Params, Input, G>>,
		method: Method,
		handler: HandlerFn,
	) -> Self
	where
		G: Send + Sync + 'static,
		Params: ApiPatternParams,
		Input: DeserializeOwned + TsGen + Send + 'static,
		Output: Serialize + TsGen + 'static,
		DeclaredError: Serialize + TsGen + 'static,
		HandlerFn: Fn(ApiEndpointCtx<State, Params, Input, G>) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = Result<ApiEndpointResult<Output>, TerminalOutcome<DeclaredError>>>
			+ Send
			+ 'static,
	{
		Self::new(access, ApiEndpointKind::Mutation, method, handler)
	}

	/// Declares a mutation API endpoint with [`FormInput`] input and its
	/// required [`FormInputLimits`] so that form limits cannot be omitted.
	#[track_caller]
	pub fn form_mutation<Params, Form, Output, DeclaredError, HandlerFn, Fut, G>(
		access: impl Into<Access<State, Params, FormInput<Form>, G>>,
		method: Method,
		limits: FormInputLimits,
		handler: HandlerFn,
	) -> Self
	where
		G: Send + Sync + 'static,
		Params: ApiPatternParams,
		Form: DeserializeOwned + TsGen + Send + 'static,
		Output: Serialize + TsGen + 'static,
		DeclaredError: Serialize + TsGen + 'static,
		HandlerFn:
			Fn(ApiEndpointCtx<State, Params, FormInput<Form>, G>) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = Result<ApiEndpointResult<Output>, TerminalOutcome<DeclaredError>>>
			+ Send
			+ 'static,
	{
		Self::new(access, ApiEndpointKind::Mutation, method, handler).set_form_input_limits(limits)
	}

	/// Sets the largest request body, in bytes, that Vorma reads for this
	/// endpoint, instead of [`App::max_request_body_size`](crate::App::max_request_body_size).
	/// The limit applies to an endpoint with JSON or form input, and a form
	/// body's limit includes its uploaded files. A larger body fails the
	/// request with status 413. A limit that the host server sets still
	/// applies, and the lower limit wins. The memory and files that one
	/// request can use are described on
	/// [`App::max_request_body_size`](crate::App::max_request_body_size).
	pub fn set_max_request_body_size(mut self, size: usize) -> Self {
		self.max_request_body_size = Some(size);
		self
	}

	/// Sets the form limits and the upload directory of an endpoint with
	/// [`FormInput`] input. An application must call it for an endpoint with
	/// [`FormInput`] input and must not call it for any other endpoint:
	/// loading the app fails for an endpoint with form input and no form
	/// limits, and for an endpoint without form input that sets them. The
	/// limits apply in addition to the endpoint's body limit.
	pub fn set_form_input_limits(mut self, limits: FormInputLimits) -> Self {
		self.form_input_limits = Some(limits);
		self
	}

	/// Opts this mutation or non-safe-method endpoint out of Vorma's default
	/// `Sec-Fetch-Site` and `Origin` cross-origin protection.
	///
	/// Use this only for endpoints that intentionally accept cross-origin
	/// browser requests, such as public webhooks or cross-origin form targets.
	/// Calling this on a safe-method (`GET`, `HEAD`, or `OPTIONS`)
	/// [`ApiEndpointKind::Query`] endpoint fails when loading the app.
	pub fn dangerous_allow_cross_origin(mut self) -> Self {
		self.dangerous_allow_cross_origin = true;
		self
	}

	/// Rejects requests to this `GET` endpoint with HTTP 400 when the URL query
	/// contains any parameter key not owned by the endpoint's search input
	/// (excluding Vorma's transport parameters `vorma-json` and `vorma-assets`).
	///
	/// By default, unrecognized query keys are ignored during typed search
	/// decoding. Calling this on a non-`GET` endpoint fails when loading the app.
	pub fn reject_unknown_search_params(mut self) -> Self {
		self.reject_unknown_search_params = true;
		self
	}
}

/// Whether Vorma enforces default `Sec-Fetch-Site` and `Origin` cross-origin
/// protection for an API endpoint with the given kind and HTTP method.
pub(crate) fn endpoint_requires_cross_origin_protection(
	kind: ApiEndpointKind,
	method: &Method,
) -> bool {
	kind == ApiEndpointKind::Mutation
		|| !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

/// Task middleware: request work that runs before the request's server view loaders
/// or API endpoint.
///
/// The middleware that matches a request starts concurrently: no middleware
/// waits for an earlier one to finish. Only the commit of each middleware's
/// contributions (its status, headers, cookies, extensions, and document
/// changes) follows the order in [`App::task_middlewares`](crate::App::task_middlewares),
/// whatever order the middleware finishes in. A middleware that redirects or
/// fails ends the request, and the contributions of the middleware after it
/// do not apply.
///
/// The handler runs in its own Tokio task, so a `tokio::task_local!` value that
/// the host sets is not visible to it. Per-request values that the host
/// computes travel in the request's extensions, which the context's `request_parts`
/// holds, and middleware can attach typed values for downstream handlers with
/// [`Continue::set_extension`].
pub struct TaskMiddleware<State> {
	pub(crate) allows_response_reuse: bool,
	pub(crate) request_revision: Option<std::num::NonZeroU64>,
	/// Where the application declared the middleware.
	pub(crate) location: &'static Location<'static>,
	/// `None` until [`Self::set_patterns`] or [`Self::set_subtrees`] sets them:
	/// the middleware runs for every path.
	pub(crate) patterns: Option<Vec<MiddlewarePath>>,
	/// `None` until [`Self::set_methods`] sets them: the middleware runs for
	/// every method.
	pub(crate) methods: Option<Vec<Method>>,
	/// When `true`, skips the startup error for patterns or methods that match
	/// zero registered routes.
	pub(crate) allow_unused: bool,
	pub(crate) invoke_handler_fn: HandlerInvoker<Invocation<State, ()>>,
}

impl<State> TaskMiddleware<State> {
	/// Whether the middleware runs for requests with `method`.
	pub(crate) fn selects_method(&self, method: &Method) -> bool {
		self.methods
			.as_ref()
			.is_none_or(|methods| methods.contains(method))
	}
}

impl<State> Clone for TaskMiddleware<State> {
	fn clone(&self) -> Self {
		Self {
			location: self.location,
			patterns: self.patterns.clone(),
			request_revision: self.request_revision,
			allows_response_reuse: self.allows_response_reuse,
			methods: self.methods.clone(),
			allow_unused: self.allow_unused,
			invoke_handler_fn: Arc::clone(&self.invoke_handler_fn),
		}
	}
}

impl<State> fmt::Debug for TaskMiddleware<State> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("TaskMiddleware")
			.field("patterns", &self.patterns)
			.field("methods", &self.methods)
			.field("allow_unused", &self.allow_unused)
			.finish()
	}
}

impl<State: Send + Sync + 'static> TaskMiddleware<State> {
	/// Declares middleware that runs for every request that Vorma handles
	/// unless [`Self::set_patterns`], [`Self::set_subtrees`], or
	/// [`Self::set_methods`] restricts it.
	#[track_caller]
	pub fn new<HandlerFn, Fut>(handler: HandlerFn) -> Self
	where
		HandlerFn: Fn(TaskMiddlewareCtx<State>) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = Result<Continue, TerminalOutcome<RequestRejected>>> + Send + 'static,
	{
		let handler = Arc::new(handler);
		let invoke_handler =
			move |invocation: Invocation<State, ()>| -> BoxFuture<'static, Outcome> {
				let Invocation {
					state,
					facts,
					task_ctx,
					label,
					..
				} = invocation;
				let handler = Arc::clone(&handler);
				// The handler runs inside the returned future, where execution
				// captures a panic, including one before its first await.
				async move {
					let ctx = facts.to_task_middleware_ctx(state, task_ctx);
					from_task_middleware_result(
						&label,
						handler(ctx).await,
						&*facts.target_resolver,
						facts.response_target(),
					)
				}
				.boxed()
			};
		Self {
			location: Location::caller(),
			patterns: None,
			request_revision: None,
			allows_response_reuse: false,
			methods: None,
			allow_unused: false,
			invoke_handler_fn: Arc::new(invoke_handler),
		}
	}

	/// Allow callers to share a response that includes this middleware's
	/// contribution. All effects of running or skipping the middleware must
	/// be interchangeable for those callers. This includes any extensions
	/// that the middleware supplies to handlers. Each server loader and
	/// query must also permit reuse.
	pub fn allow_response_reuse(mut self) -> Self {
		self.allows_response_reuse = true;
		self
	}

	/// Version a client-visible request requirement such as a required
	/// tenant header. The revision affects every endpoint, page contract
	/// and subscription the filters can select. Update it when the requirement
	/// changes. Give distinct requirements distinct revisions when replacing
	/// rules or moving them between filters. Access changes alone belong to
	/// current authorization policy. Update the coherence policy version
	/// when authorization bindings change.
	pub fn request_revision(mut self, revision: std::num::NonZeroU64) -> Self {
		self.request_revision = Some(revision);
		self
	}

	/// Runs the middleware only for requests with a path that matches one of
	/// these flat patterns. The list replaces any earlier pattern or subtree
	/// filter. Middleware without this call runs for every path. An empty list
	/// selects no request.
	///
	/// A pattern that ends with a splat matches the paths below its prefix and
	/// not the prefix itself: `/admin/*` matches `/admin/users` and does not
	/// match `/admin`. To guard an entire subtree including its root path, use
	/// [`Self::set_subtrees`].
	pub fn set_patterns<Pattern: Into<String>>(
		mut self,
		patterns: impl IntoIterator<Item = Pattern>,
	) -> Self {
		self.patterns = Some(
			patterns
				.into_iter()
				.map(|pattern| MiddlewarePath::Exact(pattern.into()))
				.collect(),
		);
		self
	}

	/// Runs the middleware for every listed subtree prefix and all descendant
	/// paths below it: `set_subtrees(["/admin"])` covers both `/admin` and
	/// `/admin/*` (and `set_subtrees(["/"])` covers both `/` and `/*`).
	///
	/// The list replaces any earlier pattern or subtree filter. At startup,
	/// each subtree must match at least one registered page or API endpoint
	/// (either at its prefix or among its descendants) unless
	/// [`Self::allow_unused`] is set.
	pub fn set_subtrees<Prefix: Into<String>>(
		mut self,
		prefixes: impl IntoIterator<Item = Prefix>,
	) -> Self {
		self.patterns = Some(
			prefixes
				.into_iter()
				.map(|prefix| MiddlewarePath::Subtree(prefix.into()))
				.collect(),
		);
		self
	}

	/// Allows this middleware to remain registered even when its patterns,
	/// subtrees, or methods match zero registered routes.
	pub fn allow_unused(mut self) -> Self {
		self.allow_unused = true;
		self
	}

	/// Runs the middleware only for requests with one of these methods, where
	/// a `HEAD` request counts as `GET`. The list replaces any earlier list.
	/// Middleware without this call runs for every method. Vorma rejects
	/// `HEAD` and unsupported methods in this list at startup. An empty list selects no request.
	pub fn set_methods(mut self, methods: impl IntoIterator<Item = Method>) -> Self {
		self.methods = Some(methods.into_iter().collect());
		self
	}
}
