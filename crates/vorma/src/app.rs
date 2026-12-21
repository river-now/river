//! The Vorma app: everything that the application gives Vorma.

use std::error::Error as StdError;
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use primitives_rs::async_work::memoized_tasks::TaskRuntime;
use primitives_rs::http::cross_origin_protection::{
	CrossOriginProtection, OriginSchemePolicy, TrustedOrigin,
};

use crate::build_output::{
	BuildOutput, BuildSnapshot, ClientBuildId, ClientModule, CspSources, DeclarationsHash,
	RuntimeMode, StaticPublicAssets, TestBuild,
};
use crate::csp::{CspPolicy, DefaultCsp};
use crate::declarations::{
	ApiEndpoint, ImmediatePackDeclaration, NotFoundView, TaskMiddleware, View,
};
use crate::declarations_export::{
	ContractError, DeclarationDescription, describe, write_contract_file,
};
use crate::document::{DocumentRules, HeadDedupeRule};
use crate::href::PageHrefs;
use crate::plan::{
	CurrentServingPlan, Declarations, ServingPlan, ServingPlanError, UnavailableBuildError,
};
use crate::service::{
	AppService, AppServiceInner, MountedApp, NotFoundPageService, StaticPublicAssetsLayer,
};
use vorma_contract::contract::{
	DEV_BUILD_DIR_NAME, DEV_DIST_DIR_ENV_VAR, DEV_SERVER_PORT_ENV_VAR, EXPORT_CONTRACT_ARG,
	PROD_BUILD_DIR_NAME,
};

/// Whether `vorma dev` started this process.
pub fn is_dev() -> bool {
	std::env::var_os(DEV_DIST_DIR_ENV_VAR).is_some()
}

/// Reads the optional TCP port from the environment variable that the development
/// runner sets. Applications choose the bind address and how to handle an absent
/// port. A present value must be a valid `u16`, including zero for an ephemeral port.
pub fn server_port_from_env() -> Result<Option<u16>, StartupError> {
	match std::env::var(DEV_SERVER_PORT_ENV_VAR) {
		Ok(raw) => raw.parse().map(Some).map_err(|error| {
			StartupError::from_message(
				StartupErrorKind::Config,
				format!("invalid TCP port in {DEV_SERVER_PORT_ENV_VAR}: {error}"),
			)
		}),
		Err(std::env::VarError::NotPresent) => Ok(None),
		Err(error) => Err(StartupError::from_message(
			StartupErrorKind::Config,
			format!("invalid {DEV_SERVER_PORT_ENV_VAR}: {error}"),
		)),
	}
}

/// The Vorma app: the application's declarations and its dist directory in
/// production. Creating it starts nothing and reads no files. [`App::load`]
/// reads a build directory in the dist directory.
pub struct App<State> {
	/// The dist directory in production: the directory that `dist_dir` in
	/// the Vorma configuration names, or a copy of it. `vorma build` writes the
	/// production build to the build directory `prod` in it, which the server
	/// reads in production. A relative path resolves against the process's
	/// working directory. Under `vorma dev`, the server reads the build
	/// directory `dev` in the dist directory that `vorma dev` names instead.
	pub dist_dir: PathBuf,
	/// Compiler-checked references that this app requires of the browser build.
	pub required_public_assets: Vec<crate::PublicAsset>,
	/// Task middleware, in the order in which its contributions apply.
	///
	/// The middleware that matches a request starts concurrently: no
	/// middleware waits for an earlier one to finish. Only the commit of each
	/// middleware's contributions (its status, headers, cookies, and document
	/// changes) follows this order, whatever order the middleware finishes in.
	pub task_middlewares: Vec<TaskMiddleware<State>>,
	/// All view declarations, including client-only views.
	pub views: Vec<View<State>>,
	/// Dedicated in-layout not-found view rendered by [`NotFoundPageService`]
	/// when mounted explicitly by the host server.
	pub not_found_view: Option<NotFoundView<State>>,
	/// Layout-scoped immediate transition packs.
	pub immediate_packs: Vec<ImmediatePackDeclaration>,
	/// Whether the server returns asset URLs for asset-only page requests.
	/// The server disables this feature by default.
	/// See [`AppBuilder::enable_asset_preloading`] for the access implications.
	pub asset_preloading: bool,
	/// Optional document theme management. See [`AppBuilder::theme`].
	pub theme: Option<crate::ThemeConfig>,
	/// API endpoints.
	pub api_endpoints: Vec<ApiEndpoint<State>>,
	/// Application head identities evaluated before the built-in identities.
	pub head_dedupe_rules: Vec<HeadDedupeRule>,
	/// The largest request body, in bytes, that Vorma reads for an API
	/// endpoint with JSON or form input, including uploaded files.
	/// [`ApiEndpoint::set_max_request_body_size`] overrides it for one
	/// endpoint. A larger body fails the request with status 413. A limit
	/// that the host server sets still applies, and the lower limit wins.
	///
	/// A JSON body is collected in memory, so one request holds up to this
	/// many bytes of body. Vorma then checks the body's objects in one pass,
	/// which uses memory in proportion to the nesting depth of the input type
	/// and not to the size of the body, and the input type's `Deserialize`
	/// decodes it. The decoded input uses the memory that its type stores,
	/// and serde stores a copy of the value of an internally tagged or
	/// untagged enum, or of a struct with a flattened field, while it decodes
	/// that value, which can use several times the size of that part of the
	/// body.
	///
	/// A form body is decoded as it arrives. Its text values stay in memory,
	/// so one request holds up to this many bytes of text, and its uploaded
	/// files are stored in files, which the endpoint's
	/// [`FormInputLimits`](crate::FormInputLimits) bound in number and size.
	pub max_request_body_size: usize,
	/// Additional cross-origin origins that are allowed to submit browser
	/// requests to [`ApiEndpointKind::Mutation`](crate::ApiEndpointKind::Mutation)
	/// endpoints.
	///
	/// By default, Vorma rejects cross-site and same-site cross-origin browser
	/// requests to mutation and non-safe API endpoints using W3C Fetch Metadata
	/// (`Sec-Fetch-Site`) and an `Origin`-versus-`Host` fallback, unless the
	/// endpoint opts out with [`ApiEndpoint::dangerous_allow_cross_origin`]. Non-browser
	/// requests that omit both `Sec-Fetch-Site` and `Origin` are allowed.
	pub trusted_origins: Vec<TrustedOrigin>,
	/// Transport scheme policy applied during `Origin`-versus-authority fallback
	/// checks when `Sec-Fetch-Site` is absent.
	///
	/// [`App::builder`] defaults to [`OriginSchemePolicy::HttpsOrLoopbackHttp`],
	/// which requires `https://` for every non-loopback host while allowing
	/// `http://` on loopback hosts for local development and local previews.
	pub cross_origin_scheme_policy: OriginSchemePolicy,
	/// Default `Content-Security-Policy` header configuration emitted on HTML
	/// document responses when no task middleware or server view loader explicitly sets
	/// a `Content-Security-Policy` header.
	///
	/// [`App::builder`] defaults to [`DefaultCsp::Strict`].
	pub default_csp: DefaultCsp,
}

/// Default maximum request body size (1 MiB) for [`AppBuilder`].
const DEFAULT_MAX_REQUEST_BODY_SIZE: usize = 1024 * 1024;

/// Builds an [`App`] with a 1 MiB body limit, strict default CSP, and empty
/// registrations.
#[must_use]
pub struct AppBuilder<State> {
	app: App<State>,
}

impl<State> App<State> {
	/// Starts building an [`App`] targeting `dist_dir`.
	pub fn builder(dist_dir: impl Into<PathBuf>) -> AppBuilder<State> {
		AppBuilder {
			app: App {
				dist_dir: dist_dir.into(),
				task_middlewares: Vec::new(),
				views: Vec::new(),
				not_found_view: None,
				immediate_packs: Vec::new(),
				asset_preloading: false,
				required_public_assets: Vec::new(),
				theme: None,
				api_endpoints: Vec::new(),
				head_dedupe_rules: Vec::new(),
				max_request_body_size: DEFAULT_MAX_REQUEST_BODY_SIZE,
				trusted_origins: Vec::new(),
				cross_origin_scheme_policy: OriginSchemePolicy::HttpsOrLoopbackHttp,
				default_csp: DefaultCsp::Strict,
			},
		}
	}
}

impl<State> AppBuilder<State> {
	/// Registers the assets defined by a [`crate::public_assets!`] invocation.
	/// Both TypeScript generation and bundling check the required names and
	/// digests against the configured public source directory.
	pub fn public_assets(mut self, assets: impl IntoIterator<Item = crate::PublicAsset>) -> Self {
		self.app.required_public_assets.extend(assets);
		self
	}

	/// Registers one [`View`].
	pub fn view(mut self, view: View<State>) -> Self {
		self.app.views.push(view);
		self
	}

	/// Registers multiple [`View`]s.
	pub fn views(mut self, views: impl IntoIterator<Item = View<State>>) -> Self {
		self.app.views.extend(views);
		self
	}

	/// Registers the dedicated in-layout [`NotFoundView`] served by
	/// [`AppService::not_found_service`] and [`LoadedApp::not_found_service`].
	pub fn not_found_view(mut self, view: NotFoundView<State>) -> Self {
		self.app.not_found_view = Some(view);
		self
	}

	/// Declares an immediate transition pack for a layout. Once the pack and its
	/// stylesheets are ready, the client can commit a locally resolved destination
	/// on its first visit before server or client loaders finish.
	///
	/// A pack makes its views available to everyone who loads the shell,
	/// including when a child fails or the shell hosts the not-found view.
	/// The browser can render those views before server checks finish. A
	/// client-only transition can skip the request only when no task middleware
	/// requires a server check and the shell has no server data to verify
	/// under the page's coherence policy. Without a pending server output to
	/// carry a possible error and retry, the client waits for that check
	/// before commit.
	/// Use blocking navigation when the server must approve every display.
	/// Enforce access to protected operations on the server.
	///
	/// With coherence enabled, Vorma confirms mounted data with the server
	/// and replaces changed server and client outputs together. On other pages
	/// an immediate transition keeps the mounted shell and its ancestors as
	/// a unit, including both server and client outputs. A server response
	/// updates the views below the shell. Rejections and redirects still apply
	/// to the whole page. A local sibling change can keep a settled layout's
	/// server output within the pack when its parameters and server search
	/// inputs are unchanged. Put destination-specific data on the destination
	/// itself or request a full page preparation with `forceServerPreparation`.
	///
	/// Include each view between the shell and a listed destination. Each
	/// member must opt into [`crate::TransitionMode::Immediate`]. The framework
	/// derives bounded routing tests from competing views and GET endpoints.
	/// These tests are public and may reveal parts of competing paths.
	/// A possible conflict or a strict route with unknown search keys always
	/// goes to the server. Tests can conservatively delegate additional paths.
	/// Use [`ImmediatePackDeclaration::server_member`] to delegate a member
	/// with no local resolution, for example a layout shadowed by an index.
	pub fn immediate_pack(mut self, pack: ImmediatePackDeclaration) -> Self {
		self.app.immediate_packs.push(pack);
		self
	}

	/// Enables asset-only preloading for every page, including the not-found
	/// view. The browser's `preloadAssets` request can then discover matching
	/// view modules, dependencies, and stylesheets without running server or
	/// client loaders.
	///
	/// Preloads run task middleware and check search and access policies. They can include
	/// views that a server loader would reject during navigation. Treat browser
	/// assets as public and protect sensitive data and operations on the server.
	///
	/// By default, page requests with the reserved `vorma-assets` key receive
	/// a uniform 404 before middleware, search validation, or build-skew checks.
	/// This setting does not affect API endpoints or normal page navigation.
	pub fn enable_asset_preloading(mut self) -> Self {
		self.app.asset_preloading = true;
		self
	}

	/// Registers one additional [`HeadDedupeRule`].
	pub fn head_dedupe_rule(mut self, rule: HeadDedupeRule) -> Self {
		self.app.head_dedupe_rules.push(rule);
		self
	}

	/// Registers multiple additional [`HeadDedupeRule`]s.
	pub fn head_dedupe_rules(mut self, rules: impl IntoIterator<Item = HeadDedupeRule>) -> Self {
		self.app.head_dedupe_rules.extend(rules);
		self
	}

	/// Registers one [`ApiEndpoint`].
	pub fn endpoint(mut self, endpoint: ApiEndpoint<State>) -> Self {
		self.app.api_endpoints.push(endpoint);
		self
	}

	/// Registers multiple [`ApiEndpoint`]s.
	pub fn endpoints(mut self, endpoints: impl IntoIterator<Item = ApiEndpoint<State>>) -> Self {
		self.app.api_endpoints.extend(endpoints);
		self
	}

	/// Registers one [`TaskMiddleware`] in commit order.
	pub fn middleware(mut self, middleware: TaskMiddleware<State>) -> Self {
		self.app.task_middlewares.push(middleware);
		self
	}

	/// Registers multiple [`TaskMiddleware`]s in commit order.
	pub fn middlewares(
		mut self,
		middlewares: impl IntoIterator<Item = TaskMiddleware<State>>,
	) -> Self {
		self.app.task_middlewares.extend(middlewares);
		self
	}

	/// Sets [`App::max_request_body_size`].
	pub fn max_request_body_size(mut self, bytes: usize) -> Self {
		self.app.max_request_body_size = bytes;
		self
	}

	/// Adds one cross-origin [`TrustedOrigin`] allowed to call mutation endpoints.
	pub fn trusted_origin(mut self, origin: TrustedOrigin) -> Self {
		self.app.trusted_origins.push(origin);
		self
	}

	/// Adds multiple cross-origin [`TrustedOrigin`]s allowed to call mutation endpoints.
	pub fn trusted_origins(mut self, origins: impl IntoIterator<Item = TrustedOrigin>) -> Self {
		self.app.trusted_origins.extend(origins);
		self
	}

	/// Sets [`App::cross_origin_scheme_policy`].
	pub fn cross_origin_scheme_policy(mut self, policy: OriginSchemePolicy) -> Self {
		self.app.cross_origin_scheme_policy = policy;
		self
	}

	/// Enables light, dark, and system themes. Vorma sets the root class before
	/// stylesheets load, follows system and cross-tab changes, and saves the
	/// preference under `vorma.theme` in local storage. The default is system.
	/// The application supplies CSS and controls. Reserve the `light`, `dark`,
	/// and `system` root classes for Vorma. In system mode Vorma also sets the
	/// resolved light or dark class. Vorma includes its script hash in [`CspSources`].
	pub fn theme(self) -> Self {
		self.theme_with(crate::ThemeConfig::default())
	}

	/// Enables theme management with an explicit storage key or default preference.
	pub fn theme_with(mut self, config: crate::ThemeConfig) -> Self {
		self.app.theme = Some(config);
		self
	}

	/// Sets [`App::default_csp`].
	///
	/// Prefer [`Self::csp_policy`] when extending [`CspPolicy::strict_defaults`]
	/// with extra application origins.
	pub fn default_csp(mut self, default_csp: DefaultCsp) -> Self {
		self.app.default_csp = default_csp;
		self
	}

	/// Customizes the default `Content-Security-Policy` header emitted on HTML
	/// document responses when no task middleware or server view loader sets
	/// `Content-Security-Policy`.
	///
	/// `policy_fn` receives each HTML document response's [`CspSources`], which
	/// combines build-derived sources with SHA-512 hashes of surviving
	/// framework-managed structured `<style>` head elements (`HeadElement`).
	/// Vorma also calls it once with the build's sources when validating
	/// a build at startup or after a development rebuild. Start
	/// from `sources.strict_policy()` and extend only the directives that your
	/// application requires (for example `img-src` for external avatars or
	/// `connect-src` for third-party APIs).
	pub fn csp_policy(
		mut self,
		policy_fn: impl Fn(&CspSources) -> CspPolicy + Send + Sync + 'static,
	) -> Self {
		self.app.default_csp = DefaultCsp::custom(policy_fn);
		self
	}

	/// Disables Vorma's default `Content-Security-Policy` header on HTML
	/// document responses.
	pub fn dangerous_disable_default_csp(mut self) -> Self {
		self.app.default_csp = DefaultCsp::DangerousDisabled;
		self
	}

	/// Finishes constructing the [`App`].
	pub fn build(self) -> App<State> {
		self.app
	}
}

/// An independent Vorma API application that serves [`ApiEndpoint`]s and
/// [`TaskMiddleware`]s without a browser build or a distribution directory.
///
/// Use [`ApiApp::builder`] to register endpoints and middleware, export the
/// typed declaration contract with [`ApiApp::export_contract`] (or its JSON and
/// file variants), and validate and load the runtime service synchronously with
/// [`ApiApp::load`].
pub struct ApiApp<State> {
	/// Task middleware, in the order in which its contributions apply.
	pub task_middlewares: Vec<TaskMiddleware<State>>,
	/// API endpoints.
	pub api_endpoints: Vec<ApiEndpoint<State>>,
	/// The largest request body, in bytes, that Vorma reads for an API
	/// endpoint with JSON or form input, including uploaded files.
	pub max_request_body_size: usize,
	/// Additional cross-origin origins that are allowed to submit browser
	/// requests to [`ApiEndpointKind::Mutation`](crate::ApiEndpointKind::Mutation)
	/// endpoints.
	pub trusted_origins: Vec<TrustedOrigin>,
	/// Transport scheme policy applied during `Origin`-versus-authority fallback
	/// checks when `Sec-Fetch-Site` is absent.
	pub cross_origin_scheme_policy: OriginSchemePolicy,
}

/// Builds an [`ApiApp`] with a 1 MiB body limit and empty registrations.
#[must_use]
pub struct ApiAppBuilder<State> {
	app: ApiApp<State>,
}

impl<State> ApiApp<State> {
	/// Starts building an independent [`ApiApp`] without a browser build or a
	/// distribution directory.
	pub fn builder() -> ApiAppBuilder<State> {
		ApiAppBuilder {
			app: ApiApp {
				task_middlewares: Vec::new(),
				api_endpoints: Vec::new(),
				max_request_body_size: DEFAULT_MAX_REQUEST_BODY_SIZE,
				trusted_origins: Vec::new(),
				cross_origin_scheme_policy: OriginSchemePolicy::HttpsOrLoopbackHttp,
			},
		}
	}
}

impl<State> ApiAppBuilder<State> {
	/// Registers one [`ApiEndpoint`].
	pub fn endpoint(mut self, endpoint: ApiEndpoint<State>) -> Self {
		self.app.api_endpoints.push(endpoint);
		self
	}

	/// Registers multiple [`ApiEndpoint`]s.
	pub fn endpoints(mut self, endpoints: impl IntoIterator<Item = ApiEndpoint<State>>) -> Self {
		self.app.api_endpoints.extend(endpoints);
		self
	}

	/// Registers one [`TaskMiddleware`] in commit order.
	pub fn middleware(mut self, middleware: TaskMiddleware<State>) -> Self {
		self.app.task_middlewares.push(middleware);
		self
	}

	/// Registers multiple [`TaskMiddleware`]s in commit order.
	pub fn middlewares(
		mut self,
		middlewares: impl IntoIterator<Item = TaskMiddleware<State>>,
	) -> Self {
		self.app.task_middlewares.extend(middlewares);
		self
	}

	/// Sets [`ApiApp::max_request_body_size`].
	pub fn max_request_body_size(mut self, bytes: usize) -> Self {
		self.app.max_request_body_size = bytes;
		self
	}

	/// Adds one cross-origin [`TrustedOrigin`] allowed to call mutation endpoints.
	pub fn trusted_origin(mut self, origin: TrustedOrigin) -> Self {
		self.app.trusted_origins.push(origin);
		self
	}

	/// Adds multiple cross-origin [`TrustedOrigin`]s allowed to call mutation endpoints.
	pub fn trusted_origins(mut self, origins: impl IntoIterator<Item = TrustedOrigin>) -> Self {
		self.app.trusted_origins.extend(origins);
		self
	}

	/// Sets [`ApiApp::cross_origin_scheme_policy`].
	pub fn cross_origin_scheme_policy(mut self, policy: OriginSchemePolicy) -> Self {
		self.app.cross_origin_scheme_policy = policy;
		self
	}

	/// Finishes constructing the [`ApiApp`].
	pub fn build(self) -> ApiApp<State> {
		self.app
	}
}

impl<State: Send + Sync + 'static> ApiApp<State> {
	fn describe_declarations(&self) -> Result<DeclarationDescription, ContractError> {
		describe(
			&[],
			None,
			&self.api_endpoints,
			&[],
			false,
			&[],
			&self.task_middlewares,
		)
	}

	/// Computes the BLAKE3 hash of this API application's client-visible
	/// declarations.
	pub fn declarations_hash(&self) -> Result<String, StartupError> {
		self.describe_declarations()
			.map(DeclarationDescription::into_declarations_hash)
			.map_err(|error| StartupError::from_error(StartupErrorKind::Declarations, error))
	}

	/// Builds this API application's typed declaration contract synchronously
	/// without serializing JSON or ending the process.
	pub fn export_contract(&self) -> Result<crate::DeclarationContract, StartupError> {
		self.describe_declarations()
			.map(DeclarationDescription::into_build_contract)
			.map_err(|error| StartupError::from_error(StartupErrorKind::Declarations, error))
	}

	/// Serializes this API application's declaration contract JSON synchronously.
	pub fn export_contract_json(&self) -> Result<String, StartupError> {
		self.describe_declarations()
			.map(|description| description.to_json_string())
			.map_err(|error| StartupError::from_error(StartupErrorKind::Declarations, error))
	}

	/// Atomically writes this API application's declaration contract JSON to `path`.
	pub fn export_contract_to_file(&self, path: &Path) -> Result<(), StartupError> {
		let contract_json = self.export_contract_json()?;
		write_contract_file(path, &contract_json)
			.map_err(|message| StartupError::from_message(StartupErrorKind::Config, message))
	}

	/// Handles the standard `--export-contract <path>` argument convention.
	/// Returns `true` after writing the contract and `false` for other arguments.
	pub fn export_contract_if_requested(
		&self,
		args: impl IntoIterator<Item = impl AsRef<OsStr>>,
	) -> Result<bool, StartupError> {
		let mut args = args.into_iter();
		if !args
			.next()
			.is_some_and(|arg| arg.as_ref() == EXPORT_CONTRACT_ARG)
		{
			return Ok(false);
		}
		let (Some(path), None) = (args.next(), args.next()) else {
			return Err(StartupError::from_message(
				StartupErrorKind::Config,
				format!("{EXPORT_CONTRACT_ARG} requires one output path"),
			));
		};
		self.export_contract_to_file(Path::new(path.as_ref()))?;
		Ok(true)
	}

	/// Validates the declarations and returns a [`LoadedApiApp`] ready to build
	/// an [`AppService`]. Each endpoint has an independent version.
	pub fn load(self) -> Result<LoadedApiApp<State>, StartupError> {
		let app = App {
			dist_dir: PathBuf::new(),
			task_middlewares: self.task_middlewares,
			views: Vec::new(),
			not_found_view: None,
			immediate_packs: Vec::new(),
			asset_preloading: false,
			required_public_assets: Vec::new(),
			theme: None,
			api_endpoints: self.api_endpoints,
			head_dedupe_rules: Vec::new(),
			max_request_body_size: self.max_request_body_size,
			trusted_origins: self.trusted_origins,
			cross_origin_scheme_policy: self.cross_origin_scheme_policy,
			default_csp: DefaultCsp::Strict,
		};
		let mut app = app;
		let description = app.describe_declarations();
		let declarations = app.take_declarations();
		let description = description.map_err(|err| {
			report_description_error(err, &declarations, Some(&Default::default()), None)
		})?;
		let client_contract = description.client_contract.clone();
		let metadata =
			crate::build_output::BuildMetadata::api_only(description.into_declarations_hash())
				.map_err(|err| {
					StartupError::from_message(StartupErrorKind::DeclarationsMismatch, err)
				})?;
		let snapshot = Arc::new(BuildSnapshot::new(metadata, None));
		let build = BuildOutput::from_snapshot(Arc::clone(&snapshot));
		let loaded = app.finish_load(declarations, build, snapshot, client_contract)?;
		Ok(LoadedApiApp { loaded })
	}
}

/// An [`ApiApp`] with validated declarations and policies. It makes
/// the [`AppService`] that the host server mounts without exposing browser-only
/// asset or page-href APIs.
pub struct LoadedApiApp<State> {
	loaded: LoadedApp<State>,
}

impl<State: Send + Sync + 'static> LoadedApiApp<State> {
	/// Inspect the active server plan without running handlers. The result
	/// includes every endpoint version. An unavailable development build
	/// returns its error.
	pub fn operation_access(&self) -> Result<Vec<crate::OperationAccess>, UnavailableBuildError> {
		self.loaded.operation_access()
	}

	/// Returns the primary version for a declared method and pattern.
	pub fn endpoint_version(&self, method: &http::Method, pattern: &str) -> Option<&str> {
		self.loaded.endpoint_version(method, pattern)
	}

	/// The live subscription contract, independent of the application's endpoints.
	pub fn live_version(&self) -> &str {
		self.loaded.live_version()
	}

	/// Makes the Tower [`AppService`] that the host application mounts.
	pub fn service(&self, task_runtime: TaskRuntime<State>) -> AppService<State> {
		AppService::new(self.loaded.service_inner(task_runtime))
	}
}

/// The app cannot load: `dist_dir` is empty, `vorma dev` did not name
/// the dist directory, the build directory's contents are missing or
/// unreadable, the build directory holds a build of the other mode than the
/// process runs in, the build directory was built for other declarations, or
/// the declarations are invalid.
///
/// Its message is the whole text of the failure, and its source is the cause
/// below that failure, such as the I/O error of a file that could not be read,
/// so a report that follows the sources prints no text twice. Its `Debug`
/// output is the message followed by each cause so that a `main` that returns
/// the error prints readable text.
pub struct StartupError {
	kind: StartupErrorKind,
	message: String,
	/// The error that the message describes. Its own source is this error's source.
	described: Option<Box<dyn StdError + Send + Sync>>,
}

impl fmt::Debug for StartupError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str(&self.message)?;
		let mut source = StdError::source(self);
		while let Some(error) = source {
			write!(formatter, "\n\nCaused by: {error}")?;
			source = error.source();
		}
		Ok(())
	}
}

impl fmt::Display for StartupError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str(&self.message)
	}
}

impl StdError for StartupError {
	fn source(&self) -> Option<&(dyn StdError + 'static)> {
		self.described
			.as_deref()
			.and_then(|described| described.source())
	}
}

/// The stage of [`App::load`] that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StartupErrorKind {
	/// The configuration is invalid, such as an empty build directory or a
	/// malformed trusted origin.
	Config,
	/// The build directory's contents are missing, unreadable, or invalid,
	/// such as a client build ID that is `_` or is not one or more visible
	/// ASCII characters, or the build directory holds a development build in a
	/// process that is not a development process, or a production build in a
	/// development process. For [`App::load_for_tests`], the client build ID
	/// of the [`TestBuild`] is `_` or is not one or more visible ASCII
	/// characters.
	BuildOutput,
	/// The declarations are invalid: they cannot be described to the build.
	Declarations,
	/// The build directory was built for other declarations than the binary
	/// has.
	DeclarationsMismatch,
	/// The declarations and the build directory's client views do not make a
	/// valid request plan.
	ServingPlan,
}

impl StartupError {
	/// The stage of [`App::load`] that failed.
	pub fn kind(&self) -> StartupErrorKind {
		self.kind
	}

	fn from_message(kind: StartupErrorKind, message: String) -> Self {
		Self {
			kind,
			message,
			described: None,
		}
	}

	fn from_error(kind: StartupErrorKind, error: impl StdError + Send + Sync + 'static) -> Self {
		Self {
			kind,
			message: error.to_string(),
			described: Some(Box::new(error)),
		}
	}
}

impl<State: Send + Sync + 'static> App<State> {
	fn describe_declarations(&self) -> Result<DeclarationDescription, ContractError> {
		describe(
			&self.views,
			self.not_found_view.as_ref(),
			&self.api_endpoints,
			&self.immediate_packs,
			self.theme.is_some(),
			&self.required_public_assets,
			&self.task_middlewares,
		)
	}

	fn take_declarations(&mut self) -> Declarations<State> {
		Declarations {
			endpoint_versions: Arc::default(),
			task_middlewares: std::mem::take(&mut self.task_middlewares),
			views: std::mem::take(&mut self.views),
			not_found_view: self.not_found_view.take(),
			api_endpoints: std::mem::take(&mut self.api_endpoints),
			immediate_packs: std::mem::take(&mut self.immediate_packs),
		}
	}

	/// Computes the BLAKE3 hash of the app's client-visible declarations.
	///
	/// `vorma-build` writes this hash into the build directory's metadata file,
	/// and [`App::load`] verifies that the build directory matches this hash.
	pub fn declarations_hash(&self) -> Result<String, StartupError> {
		self.describe_declarations()
			.map(DeclarationDescription::into_declarations_hash)
			.map_err(|error| StartupError::from_error(StartupErrorKind::Declarations, error))
	}

	/// Builds the app's typed declaration contract synchronously without
	/// serializing JSON, loading build output, or ending the process.
	///
	/// Applications that link their route declarations directly into a
	/// `vorma-build` Rust entrypoint can pass this value directly to
	/// `vorma_build::ContractSource::Inline`.
	pub fn export_contract(&self) -> Result<crate::DeclarationContract, StartupError> {
		self.describe_declarations()
			.map(DeclarationDescription::into_build_contract)
			.map_err(|error| StartupError::from_error(StartupErrorKind::Declarations, error))
	}

	/// Serializes the app's declaration contract JSON synchronously without
	/// loading build output or ending the process.
	///
	/// Prefer [`App::export_contract`] when calling `vorma-build` in-process so
	/// that declarations transfer directly without a JSON round-trip.
	pub fn export_contract_json(&self) -> Result<String, StartupError> {
		self.describe_declarations()
			.map(|description| description.to_json_string())
			.map_err(|error| StartupError::from_error(StartupErrorKind::Declarations, error))
	}

	/// Atomically writes the app's declaration contract JSON to `path` without
	/// loading build output or ending the process.
	pub fn export_contract_to_file(&self, path: &Path) -> Result<(), StartupError> {
		let contract_json = self.export_contract_json()?;
		write_contract_file(path, &contract_json)
			.map_err(|message| StartupError::from_message(StartupErrorKind::Config, message))
	}

	/// Handles the development runner's standard contract export request. Pass
	/// application arguments excluding the executable name. Returns `true` after
	/// writing the contract, so the caller can return from `main` before starting
	/// its server. Other first arguments return `false` for the application's CLI.
	pub fn export_contract_if_requested(
		&self,
		args: impl IntoIterator<Item = impl AsRef<OsStr>>,
	) -> Result<bool, StartupError> {
		let mut args = args.into_iter();
		if !args
			.next()
			.is_some_and(|arg| arg.as_ref() == EXPORT_CONTRACT_ARG)
		{
			return Ok(false);
		}
		let (Some(path), None) = (args.next(), args.next()) else {
			return Err(StartupError::from_message(
				StartupErrorKind::Config,
				format!("{EXPORT_CONTRACT_ARG} requires one output path"),
			));
		};
		self.export_contract_to_file(Path::new(path.as_ref()))?;
		Ok(true)
	}

	/// Handles Vorma's declaration export and staged production verification.
	/// Pass the arguments after the executable name. Return from the process
	/// on `None`, or use the returned app to start serving.
	pub async fn handle_build_command(
		self,
		args: impl IntoIterator<Item = impl AsRef<OsStr>>,
	) -> Result<Option<Self>, StartupError> {
		use vorma_contract::contract::VERIFY_BUILD_ARG;
		let mut args = args.into_iter();
		let Some(command) = args.next() else {
			return Ok(Some(self));
		};
		let command = command.as_ref();
		if command != EXPORT_CONTRACT_ARG && command != VERIFY_BUILD_ARG {
			return Ok(Some(self));
		}
		let (Some(path), None) = (args.next(), args.next()) else {
			return Err(StartupError::from_message(
				StartupErrorKind::Config,
				format!("{} requires one path", command.to_string_lossy()),
			));
		};
		let path = Path::new(path.as_ref());
		if command == EXPORT_CONTRACT_ARG {
			self.export_contract_to_file(path)?;
		} else {
			self.verify_build_dir(path).await?;
		}
		Ok(None)
	}

	/// Verifies a staged build directory against this app's declarations and
	/// request plan without starting a server or ending the process.
	pub async fn verify_build_dir(mut self, build_dir: &Path) -> Result<(), StartupError> {
		let description = self.describe_declarations();
		let declarations = self.take_declarations();
		self.load_from_explicit_build_dir(build_dir, declarations, description, None)
			.await?;
		Ok(())
	}

	/// The build directory to read: `dev` in the dist directory that `vorma dev`
	/// names in development, and `prod` in `dist_dir` otherwise.
	fn build_dir_to_read(&self) -> Result<(PathBuf, RuntimeMode), StartupError> {
		if let Some(value) = std::env::var_os(DEV_DIST_DIR_ENV_VAR) {
			if value.is_empty() {
				return Err(StartupError::from_message(
					StartupErrorKind::Config,
					format!(
						"`vorma dev` started this process with an empty {DEV_DIST_DIR_ENV_VAR}"
					),
				));
			}
			return Ok((
				PathBuf::from(value).join(DEV_BUILD_DIR_NAME),
				RuntimeMode::Dev,
			));
		}
		if self.dist_dir.as_os_str().is_empty() {
			return Err(StartupError::from_message(
				StartupErrorKind::Config,
				"dist_dir is empty; set it to the dist directory that `vorma build` wrote the production build in"
					.to_owned(),
			));
		}
		Ok((self.dist_dir.join(PROD_BUILD_DIR_NAME), RuntimeMode::Prod))
	}

	/// Reads the build directory and returns the [`LoadedApp`] that builds the
	/// [`MountedApp`] and the static public assets layer. A production app reads build
	/// metadata once and opens public assets from disk as requests arrive. Keep
	/// that build directory intact while the app serves it. In development,
	/// Vorma reads the latest build metadata for each request that it handles.
	/// Vorma checks the declarations against each other, against
	/// the client views of the build directory's build, and against the
	/// declarations that the build directory was built for, and it reports
	/// every problem.
	///
	/// A build entry point can call [`App::export_contract`],
	/// [`App::export_contract_json`], or [`App::verify_build_dir`] without
	/// starting the server.
	pub async fn load(mut self) -> Result<LoadedApp<State>, StartupError> {
		let description = self.describe_declarations();
		let declarations = self.take_declarations();
		let (build_dir, mode) = match self.build_dir_to_read() {
			Ok(dir) => dir,
			Err(config_err) => {
				if let Err(desc_err) = description {
					return Err(report_description_error(
						desc_err,
						&declarations,
						None,
						None,
					));
				}
				return Err(config_err);
			}
		};
		self.load_from_explicit_build_dir(&build_dir, declarations, description, Some(mode))
			.await
	}

	async fn load_from_explicit_build_dir(
		self,
		build_dir: &Path,
		declarations: Declarations<State>,
		description: Result<DeclarationDescription, ContractError>,
		expected_mode: Option<RuntimeMode>,
	) -> Result<LoadedApp<State>, StartupError> {
		let description = match description {
			Ok(description) => description,
			Err(error) => {
				let snapshot = BuildOutput::load(build_dir, self.theme.as_ref())
					.await
					.ok()
					.map(|(_, snapshot)| snapshot);
				return Err(report_description_error(
					error,
					&declarations,
					snapshot
						.as_ref()
						.and_then(|snapshot| snapshot.metadata.browser())
						.map(|browser| &browser.client_views),
					snapshot
						.as_ref()
						.and_then(|snapshot| snapshot.metadata.browser())
						.and_then(|browser| browser.not_found_view.as_ref()),
				));
			}
		};
		let (build, snapshot) = BuildOutput::load(build_dir, self.theme.as_ref())
			.await
			.map_err(|error| StartupError::from_error(StartupErrorKind::BuildOutput, error))?;
		let loaded_mode = snapshot
			.metadata
			.runtime_mode()
			.expect("disk build metadata always represents a browser build");
		match (loaded_mode, expected_mode) {
			(RuntimeMode::Dev, Some(RuntimeMode::Prod)) => {
				return Err(StartupError::from_message(
					StartupErrorKind::BuildOutput,
					format!(
						"the build directory {} holds a development build, but `vorma dev` did not start this process, so it runs production builds only. Run `vorma build`, which writes the production build to `{PROD_BUILD_DIR_NAME}` in the dist directory.",
						build_dir.display()
					),
				));
			}
			(RuntimeMode::Prod, Some(RuntimeMode::Dev)) => {
				return Err(StartupError::from_message(
					StartupErrorKind::BuildOutput,
					format!(
						"the build directory {} holds a production build, but `vorma dev` started this process, so it runs development builds only. `vorma dev` writes the development build to `{DEV_BUILD_DIR_NAME}` in the dist directory that it names.",
						build_dir.display()
					),
				));
			}
			_ => {}
		}
		if snapshot.metadata.declarations_hash.as_str() != description.declarations_hash()
			|| !snapshot
				.metadata
				.static_public_asset_urls
				.agrees_with(&description.contract_file.contract.required_public_assets)
		{
			return Err(StartupError::from_message(
				StartupErrorKind::DeclarationsMismatch,
				format!(
					"the build directory {} was built for other declarations than this binary has. Rebuild with `vorma build` against these declarations, and deploy the resulting build directory together with the binary.",
					build_dir.display()
				),
			));
		}
		self.finish_load(
			declarations,
			build,
			snapshot,
			description.client_contract.clone(),
		)
	}

	/// Loads the application for a test with a stand-in for the client build,
	/// without a build directory and without `vorma build`. The [`LoadedApp`]
	/// makes the same service as [`App::load`] makes, so a test sends requests
	/// to it, for example with `tower::ServiceExt::oneshot`, and reads the
	/// responses: the status, the headers, the cookies, the document, and the
	/// payload of a whole request, with the contributions of task middleware
	/// and of every loader merged.
	///
	/// It checks the declarations as [`App::load`] does and reports every
	/// problem, including the problems that otherwise appear only when
	/// `vorma build` reads the declarations.
	///
	/// The stand-in uses the application’s declared browser views, including
	/// client-only routes. Browser module URLs are placeholders, so documents
	/// from these tests cannot run in a browser. Use [`App::load`] to serve
	/// the built application.
	///
	/// This does not read the build's or the development session's environment
	/// variables: it never writes declarations for a build, never ends the
	/// process, and always loads the stand-in as a production build.
	pub fn load_for_tests(mut self, build: TestBuild) -> Result<LoadedApp<State>, StartupError> {
		let client_build_id =
			ClientBuildId::parse(build.client_build_id.clone()).map_err(|problem| {
				StartupError::from_message(
					StartupErrorKind::BuildOutput,
					format!("the test build is invalid: {problem}"),
				)
			})?;
		let description = self.describe_declarations();
		let declarations = self.take_declarations();
		let client_view_patterns = || {
			declarations
				.views
				.iter()
				.filter(|view| view.client_view_file().is_some())
				.map(|view| view.pattern)
		};
		let has_not_found_client_view = declarations
			.not_found_view
			.as_ref()
			.and_then(NotFoundView::client_view_file)
			.is_some();
		let description = match description {
			Ok(description) => description,
			Err(error) => {
				let client_views = TestBuild::client_views(client_view_patterns());
				let not_found_view = TestBuild::not_found_view(has_not_found_client_view);
				return Err(report_description_error(
					error,
					&declarations,
					Some(&client_views),
					not_found_view.as_ref(),
				));
			}
		};
		let error_views = description
			.contract_file
			.contract
			.error_views
			.keys()
			.cloned()
			.collect::<Vec<_>>();
		let immediate_packs = TestBuild::immediate_packs(&description.contract_file.contract);
		let client_contract = description.client_contract.clone();
		let declarations_hash = DeclarationsHash::parse(description.into_declarations_hash())
			.map_err(|problem| {
				StartupError::from_message(
					StartupErrorKind::BuildOutput,
					format!("the test build is invalid: {problem}"),
				)
			})?;
		let snapshot = Arc::new(BuildSnapshot::new(
			build.into_metadata(
				client_build_id,
				declarations_hash,
				client_view_patterns(),
				has_not_found_client_view,
				error_views,
				immediate_packs,
			),
			self.theme
				.as_ref()
				.map(crate::theme::ThemeScript::new)
				.map(Arc::new),
		));
		let build = BuildOutput::from_snapshot(Arc::clone(&snapshot));
		self.finish_load(declarations, build, snapshot, client_contract)
	}

	/// Compiles the request plan for a build that matches the declarations.
	fn finish_load(
		self,
		mut declarations: Declarations<State>,
		build: BuildOutput,
		snapshot: Arc<BuildSnapshot>,
		client_contract: vorma_contract::contract::ClientContract,
	) -> Result<LoadedApp<State>, StartupError> {
		declarations.endpoint_versions = Arc::new(client_contract.endpoint_versions);
		let has_not_found_view = declarations.not_found_view.is_some();
		snapshot
			.validate_default_csp(&self.default_csp)
			.map_err(|error| {
				let kind = if matches!(self.default_csp, DefaultCsp::Custom(_)) {
					StartupErrorKind::Config
				} else {
					StartupErrorKind::BuildOutput
				};
				StartupError::from_error(kind, error)
			})?;
		let plan = ServingPlan::compile(&declarations, snapshot)
			.map_err(|error| StartupError::from_error(StartupErrorKind::ServingPlan, error))?;
		let cross_origin_protection =
			CrossOriginProtection::new(self.cross_origin_scheme_policy, self.trusted_origins)
				.map_err(|error| StartupError::from_error(StartupErrorKind::Config, error))?;
		Ok(LoadedApp {
			endpoint_versions: Arc::clone(&declarations.endpoint_versions),
			live_version: http::HeaderValue::try_from(client_contract.live_version)
				.expect("hex subscription version is a valid header"),
			contract_version: http::HeaderValue::try_from(client_contract.contract_version)
				.expect("hex page version is a valid header"),
			has_not_found_view,
			asset_preloading: self.asset_preloading,
			document_rules: Arc::new(
				DocumentRules::new(self.head_dedupe_rules, self.theme.is_some())
					.map_err(|msg| StartupError::from_message(StartupErrorKind::Config, msg))?,
			),
			build: Arc::new(build),
			plan: Arc::new(CurrentServingPlan::new(Arc::new(plan), declarations)),
			max_request_body_size: self.max_request_body_size,
			cross_origin_protection: Arc::new(cross_origin_protection),
			default_csp: self.default_csp,
		})
	}
}

/// The startup error for declarations that cannot be described. When a build
/// is available, the plan's checks run against it as well, and their problems
/// that the description has not reported join the message so that one run
/// reports every problem.
fn report_description_error<State: Send + Sync + 'static>(
	error: ContractError,
	declarations: &Declarations<State>,
	client_views: Option<&std::collections::BTreeMap<String, ClientModule>>,
	not_found_view: Option<&ClientModule>,
) -> StartupError {
	let plan_error = client_views.and_then(|views| {
		ServingPlan::check_declarations(declarations, views, not_found_view).err()
	});
	let mut message = error.to_string();
	if let Some(plan_error) = plan_error {
		// The serving plan reports every routing conflict with its source
		// location. Its diagnostics include the contract's first conflict.
		if matches!(error, ContractError::Transport(_)) {
			return StartupError::from_error(StartupErrorKind::ServingPlan, plan_error);
		}
		let unreported: Vec<String> = plan_error
			.problems
			.into_iter()
			.filter(|problem| !error.problems().contains(problem))
			.collect();
		if !unreported.is_empty() {
			message.push('\n');
			message.push_str(
				&ServingPlanError {
					problems: unreported,
				}
				.to_string(),
			);
		}
	}
	StartupError {
		kind: StartupErrorKind::Declarations,
		message,
		described: Some(Box::new(error)),
	}
}

/// An [`App`] that has loaded its build. Call [`Self::service`] to assemble
/// the host application and Vorma's routes into one [`MountedApp`].
pub struct LoadedApp<State> {
	endpoint_versions: Arc<std::collections::BTreeMap<String, String>>,
	live_version: http::HeaderValue,
	contract_version: http::HeaderValue,
	has_not_found_view: bool,
	asset_preloading: bool,
	document_rules: Arc<DocumentRules>,
	build: Arc<BuildOutput>,
	plan: Arc<CurrentServingPlan<State>>,
	max_request_body_size: usize,
	cross_origin_protection: Arc<CrossOriginProtection>,
	default_csp: DefaultCsp,
}

impl<State: Send + Sync + 'static> LoadedApp<State> {
	/// Inspect the active server plan without running handlers. The result
	/// includes every endpoint version. An unavailable development build
	/// returns its error. Inspect live access on the separate coherence configuration.
	pub fn operation_access(&self) -> Result<Vec<crate::OperationAccess>, UnavailableBuildError> {
		Ok(self.plan.read_serving_plan()?.operation_access())
	}

	/// Page data contract, independent of browser assets and endpoint declarations.
	pub fn contract_version(&self) -> &str {
		self.contract_version.to_str().expect("hex page version")
	}

	/// Returns the primary version for a declared method and pattern.
	/// HEAD shares the GET declaration.
	pub fn endpoint_version(&self, method: &http::Method, pattern: &str) -> Option<&str> {
		let method = if method == http::Method::HEAD {
			&http::Method::GET
		} else {
			method
		};
		self.endpoint_versions
			.get(&format!("{method} {pattern}"))
			.map(String::as_str)
	}

	/// The live subscription contract, independent of the application's endpoints.
	pub fn live_version(&self) -> &str {
		self.live_version
			.to_str()
			.expect("hex subscription version")
	}

	fn service_inner(&self, task_runtime: TaskRuntime<State>) -> AppServiceInner<State> {
		AppServiceInner {
			#[cfg(feature = "coherence")]
			coherence: None,
			live_version: self.live_version.clone(),
			contract_version: self.contract_version.clone(),
			has_not_found_view: self.has_not_found_view,
			asset_preloading: self.asset_preloading,
			document_rules: Arc::clone(&self.document_rules),
			build: Arc::clone(&self.build),
			plan: Arc::clone(&self.plan),
			max_request_body_size: self.max_request_body_size,
			tasks: task_runtime,
			cross_origin_protection: Arc::clone(&self.cross_origin_protection),
			default_csp: self.default_csp.clone(),
		}
	}

	/// Builds the Tower service that receives requests from the HTTP server.
	/// `mount_fn` takes Vorma's routes and returns a cloneable host service. Use
	/// [`std::convert::identity`] to serve the routes directly. To add host
	/// routes, a fallback, or middleware such as authentication, compose them
	/// with the routes inside `mount_fn`.
	///
	/// In development, [`MountedApp`] answers readiness probes before the host
	/// checks credentials. Middleware that must see every response, including
	/// readiness, can wrap the returned service.
	///
	/// Vorma confines task sharing to each request. Host routes and background
	/// jobs can use a clone of `task_runtime` to run and invalidate the same
	/// tasks. Dropping the service does not close the runtime.
	/// The runtime closes when every clone is dropped or when the application
	/// calls [`TaskRuntime::close`].
	pub fn service<Host: Clone>(
		&self,
		task_runtime: TaskRuntime<State>,
		mount_fn: impl FnOnce(AppService<State>) -> Host,
	) -> MountedApp<State, Host> {
		MountedApp::new(self.service_inner(task_runtime), mount_fn)
	}

	/// Builds the same service as [`Self::service`] with proof-based reuse,
	/// selective mutation invalidation, and optional live notifications.
	/// The task runtime owns the source. Middleware tasks always stay within
	/// the request. After successful binding, handlers may share tasks across
	/// requests with identical bindings under this configuration. Each task
	/// input must include all remaining caller-specific variation.
	#[cfg(feature = "coherence")]
	pub fn service_with_coherence<Host: Clone>(
		&self,
		task_runtime: TaskRuntime<State>,
		config: crate::coherence::CoherenceConfig<State>,
		mount_fn: impl FnOnce(AppService<State>) -> Host,
	) -> MountedApp<State, Host> {
		let mut inner = self.service_inner(task_runtime);
		inner.coherence = Some(Arc::new(config));
		MountedApp::new(inner, mount_fn)
	}

	/// Makes the composable in-layout not-found Tower service when the
	/// application declared [`App::not_found_view`], or returns `None` when no
	/// not-found view was declared.
	///
	/// In the mount function that [`Self::service`] calls, place this service
	/// after host routes, API 404 handlers, and missing static asset handling.
	/// Unmatched `GET` and `HEAD` requests then render HTTP 404 documents and
	/// navigation payloads inside the root layout. To share the routes' task
	/// runtime and configuration, use [`AppService::not_found_service`].
	pub fn not_found_service(
		&self,
		task_runtime: TaskRuntime<State>,
	) -> Option<NotFoundPageService<State>> {
		self.has_not_found_view
			.then(|| NotFoundPageService::new(Arc::new(self.service_inner(task_runtime))))
	}

	/// Returns the [`PageHrefs`] for code outside a request, such as host
	/// routes and background jobs. They resolve targets against the build that
	/// Vorma most recently planned: the build that this app loaded, or, in
	/// development, the build that the latest request to the service used.
	/// While Vorma rejects the latest development build, every target returns
	/// an [`HrefError`](crate::HrefError).
	pub fn page_hrefs(&self) -> PageHrefs {
		PageHrefs::new(self.plan.clone())
	}

	/// Returns the asset URL map for the latest build that the service
	/// inspected, or [`UnavailableBuildError`] in development if the service
	/// rejected the latest development build.
	pub fn static_public_assets(&self) -> Result<Arc<StaticPublicAssets>, UnavailableBuildError> {
		let plan = self.plan.read_serving_plan()?;
		Ok(Arc::clone(&plan.snapshot.metadata.static_public_asset_urls))
	}

	/// Makes the layer that serves the build directory's static public assets
	/// and Vorma's browser modules. Apply it to the host service inside the
	/// mount function unless another file server serves those files.
	pub fn static_public_assets_layer(&self) -> StaticPublicAssetsLayer {
		StaticPublicAssetsLayer::new(Arc::clone(&self.build))
	}
}
