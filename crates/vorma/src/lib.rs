//! Vorma runs view loaders, API endpoints, and task middleware on an
//! application's HTTP server. The TypeScript client renders views in the browser.
//!
//! An application creates its [`App`] from declarations and calls
//! [`App::load`] to read the build directory when its server starts.
//! Vorma keeps that build in production. In development it reads the build
//! metadata again on each Vorma request.
//!
//! Call [`LoadedApp::service`] with the application's [`memoized_tasks::TaskRuntime`]
//! and a function that mounts Vorma's [`AppService`]. Use
//! [`std::convert::identity`] to serve Vorma's routes directly, or assemble
//! host routes and middleware such as authentication inside the function.
//! Serve the resulting [`MountedApp`] on the HTTP server. It answers
//! development readiness probes directly and sends all other requests to
//! the host service.
//! Use [`LoadedApp::static_public_assets_layer`] unless another file server
//! serves the static public assets. Host routes and background jobs can
//! create task contexts from the same runtime.
//!
//! This crate exports [`memoized_tasks`] for tasks and [`tsgen`] with the
//! [`TsGen`] derive for TypeScript generation.
//!
//! Every handler returns `Result<Success, TerminalOutcome<DeclaredError>>`. The
//! success value for a reusable data loader is the data itself. Other
//! handlers use [`Render`] for a server view loader,
//! [`ApiEndpointResult`] for an API endpoint (from [`Respond`],
//! [`ApiEndpointRedirect`], or [`NotModified`], with `.into()`), and [`Continue`]
//! for task middleware. A [`Redirect`] or a [`Failure`] ends a handler through
//! `Err`, and `?` converts either of them into a [`TerminalOutcome`].
//! Unexpected internal errors convert explicitly via [`TerminalOutcome::internal`]
//! or [`Failure::from_undeclared`].
//!
//! # Access
//!
//! Declare public access or an [`AccessPolicy`] for each view and endpoint.
//! A clone of a policy requires the same check. Compose shared prerequisites
//! with [`AccessPolicy::then`] or [`AccessPolicy::and`]. Use
//! [`AccessPolicy::resource`] to check a decoded resource. Each protected
//! handler receives its typed grant. Check mutable permissions again in the
//! same transaction as the protected operation. Layouts, middleware order,
//! and local navigation groups never grant permission to another operation.
//!
//! [`Public`] permits anyone to run an operation. Server responses default
//! to `no-store`. Use [`PublicWithResponseReuse`] only for reads that all
//! matching callers can share. Each matching task middleware must also
//! allow reuse. HTTP and client caches can each skip a server request.
//! Vorma checks access again before it can reuse protected data through
//! a proof or continue a protected projection.
//!
//! Inspect [the active plan](LoadedApp::operation_access) on the server.
//! Each server that can receive a request, including a rollback target,
//! must enforce the current policy or reject the operation. A proof format
//! or policy version change invalidates evidence. It cannot revoke data
//! that another server or a browser has already received.
//!
//! # Key application controls
//!
//! - View routes default to [`TransitionMode::Blocking`]. The client waits
//!   for server loaders, `clientLoader`s, view modules, and managed stylesheets
//!   before it commits the navigation. Use
//!   [`View::immediate`] for routes that can render pending loader
//!   results. [`AppBuilder::immediate_pack`] lets the client resolve a bounded
//!   set of destinations locally once the shell's pack is ready.
//! - The optional `coherence` feature makes
//!   successful data-only loaders eligible for conditional reuse. Applications
//!   bind each request after middleware and record every mutable dependency.
//!   Active views and queries can also follow committed writes through a
//!   single live subscription. Only reusable loaders can skip an authorized read.
//! - Use a single plain search value for non-nullable scalars and
//!   `Option<Scalar>`. Repeat the key (`?tag=a&tag=b`) for `Vec<Scalar>`.
//!   Use compact canonical JSON for nested structs, maps, tagged enums, and
//!   non-scalar arrays. Every top-level query key across a route chain must
//!   have one owner. Vorma ignores unknown query keys unless a route or
//!   `GET` endpoint calls `reject_unknown_search_params`.
//! - Vorma applies [`DefaultCsp::Strict`] to HTML documents by default and hashes
//!   built assets and structured `<style>` head elements. Extend directives with
//!   [`AppBuilder::csp_policy`], override per route via response headers, or
//!   opt out explicitly with [`AppBuilder::dangerous_disable_default_csp`].
//! - Asset preloading is disabled by default. With
//!   [`AppBuilder::enable_asset_preloading`], the server runs middleware and
//!   checks search input and access policies before returning asset URLs.
//!   A preload skips server and client loaders, so the response can include
//!   assets for a view that a server loader would reject. Treat browser
//!   assets as public and authorize protected operations on the server.

#![deny(missing_docs)]
#![deny(rustdoc::broken_intra_doc_links)]
#![forbid(unsafe_code)]

mod access;
mod app;
mod build_output;
#[cfg(feature = "coherence")]
pub mod coherence;
mod csp;
mod ctx;
mod declarations;
mod declarations_export;
mod document;
mod event_stream;
mod execution;
mod finalize;
mod form;
mod href;
pub mod http_cache;
mod outcome;
mod pattern;
mod payload;
mod plan;
pub mod projection;
mod result;
mod search;
mod service;
mod static_public_asset;
#[cfg(feature = "request-testing")]
pub mod testing;
mod theme;

pub use access::{
	Access, AccessCtx, AccessFailure, AccessInfo, AccessPolicy, Grant, OperationAccess, PolicyInfo,
	Public, PublicAccess, PublicWithResponseReuse, ResourcePolicy,
};
pub use app::{
	ApiApp, ApiAppBuilder, App, AppBuilder, LoadedApiApp, LoadedApp, StartupError,
	StartupErrorKind, is_dev, server_port_from_env,
};
pub use build_output::{
	CspSources, MissingPublicAsset, PublicAsset, StaticPublicAssets, TestBuild,
};
pub use csp::{CspPolicy, CspPolicyError, DefaultCsp};
pub use ctx::{
	ApiEndpointCtx, MatchedApiEndpoint, MatchedPage, PageRenderMode, PageRequestMode, PatternMatch,
	RequestMatch, RequestedBuild, ServerNotFoundLoaderCtx, ServerViewLoaderCtx, TaskMiddlewareCtx,
};
pub use declarations::{
	ApiEndpoint, ApiEndpointInput, ApiEndpointKind, FormInputLimits, ImmediatePackDeclaration,
	ImmediatePackId, NotFoundView, TaskMiddleware, UploadDir, View,
};
pub use document::{
	AttrMatch, AttrValue, HeadChild, HeadDedupeRule, HeadElement, HeadItem, HeadReplacement,
};
pub use event_stream::{
	EventProducer, EventSender, EventStreamError, EventStreamFailure, InvalidLastEventId,
};
pub use finalize::VormaBody;
pub use form::{FormInput, UploadedFile};
pub use href::{HrefError, PageHrefs};
pub use pattern::{ApiPatternParams, ParamDecodeError, ViewPatternParams, ViewPatternSearch};
pub use plan::UnavailableBuildError;
pub use primitives_rs::async_work::memoized_tasks;
pub use primitives_rs::http::cross_origin_protection::{
	OriginSchemePolicy, TrustedOrigin, TrustedOriginError,
};
pub use result::{
	ApiEndpointRedirect, ApiEndpointResult, ApiEndpointTarget, ConditionalGet, ConditionalRequest,
	ConditionalResponse, Continue, EventStream, Failure, InvalidResultError, NoDeclaredError,
	NotModified, PageTarget, Redirect, RedirectStatus, RedirectTarget, Render, RequestRejected,
	Respond, TerminalOutcome,
};
pub use service::{
	AppService, MountedApp, NotFound, NotFoundPageService, StaticPublicAssetsLayer,
	StaticPublicAssetsService,
};
pub use static_public_asset::StaticPublicAssetBody;
pub use theme::{ThemeConfig, ThemeMetaContent, ThemePreference};
pub use tsgen::TsGen;
pub use vorma_contract::contract::{
	ApiEndpointResponseKind, ApiReplyContract, DEFAULT_DEV_PORT, DEFAULT_DIST_DIR,
	DEV_SERVER_PORT_ENV_VAR, DeclarationContract, EXPORT_CONTRACT_ARG, EndpointAdmission,
	EndpointRequestPolicy, ResponseCachePolicy, TransitionMode, VERIFY_BUILD_ARG,
};
pub use vorma_macros::{api_pattern, public_assets, view_pattern};

/// TypeScript generation: the [`TsGen`](trait@tsgen::TsGen) trait that
/// declared inputs, outputs, and errors implement, the types that describe
/// generated TypeScript, and the `TsGen` derive. One import of
/// `vorma::tsgen::TsGen` brings in the trait and the derive.
pub mod tsgen {
	pub use primitives_rs::tsgen::declarations::TsGen;
	pub use primitives_rs::tsgen::{
		Error, Exported, ExportedField, ExportedTypeDef, ExportedTypeRef, FieldDef, FieldPresence,
		IntegerDomain, IntegerString, IntegerStringDomain, ModuleError, PhaseNaming, RawTsPart,
		RecordType, Result, TypeDef, TypeGraph, TypeIdentity, TypeModule, TypePhase, TypeRef,
		TypeRegistry, WideInteger, declarations, render,
	};
	pub use vorma_macros::TsGen;
}

/// Internal protocol constants, macro support items, and wire types shared with
/// generated code, workspace tests, and sibling crates. They are not part of
/// Vorma's stable application API.
#[doc(hidden)]
pub mod __internal {
	pub use crate::build_output::{PublicAssetDigest, checked_public_asset};
	pub use crate::declarations::{ApiEndpointInputKind, ApiEndpointInputSource, InputError};
	pub use crate::form::FormBody;
	pub use crate::pattern::DecodedMatch;
	pub use vorma_contract::{canonicalize_destination, compile_view_pattern};

	/// Shared Vorma protocol constants, filename helpers, and build/declaration contract types.
	pub mod contract {
		pub use vorma_contract::contract::*;
	}

	/// Static development browser assets shared between `vorma` and `vorma-build`.
	pub mod dev_assets {
		pub use vorma_contract::dev_assets::*;
	}

	/// Shared Vorma HTTP/JSON wire payload types.
	pub mod wire {
		pub use vorma_contract::wire::*;
	}

	/// Search parameter contract and parsing internals for workspace tests.
	pub mod search {
		pub use crate::search::{
			PermittedStrings, QueryIndex, SearchField, SearchFieldShape, SearchJsonField,
			SearchJsonKind, SearchJsonNode, SearchParamsError, SearchScalar, SearchSerializeError,
			SearchShape, SearchShapeError, derive_search_shape, serialize_search_params,
		};
	}
}
