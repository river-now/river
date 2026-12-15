//! Vorma's server runtime: an application's server view loaders, API endpoints, and
//! task middleware, served to Vorma's TypeScript browser client through an
//! application-owned HTTP server.
//!
//! An application creates its [`App`] from declarations and calls
//! [`App::load`] to read the build directory when its server starts.
//! In production, the build never changes; in development, Vorma reads the
//! build's metadata again for each request. The application creates a
//! [`memoized_tasks::TaskRuntime`] that holds its state, creates an
//! [`AppService`] with [`LoadedApp::service`], and mounts that Tower service
//! on its own server, together with the layer from
//! [`LoadedApp::static_public_assets_layer`] unless another file server
//! serves the static public assets. Code outside Vorma's requests, such as host
//! routes and background jobs, creates task contexts from the same runtime.
//!
//! An application depends only on `vorma`. The task API is [`memoized_tasks`], and
//! TypeScript generation is [`tsgen`] with the [`TsGen`] derive.
//!
//! Every handler returns `Result<Success, TerminalOutcome<DeclaredError>>`. The
//! success value is a builder: [`Render`] for a server view loader,
//! [`ApiEndpointResult`] for an API endpoint (from [`Respond`],
//! [`ApiEndpointRedirect`], or [`NotModified`], with `.into()`), and [`Continue`]
//! for task middleware. A [`Redirect`] or a [`Failure`] ends a handler through
//! `Err`, and `?` converts either of them into a [`TerminalOutcome`].
//! Unexpected internal errors convert explicitly via [`TerminalOutcome::internal`]
//! or [`Failure::from_undeclared`].
//!
//! # Key application controls
//!
//! - **Blocking and immediate transitions:** View routes default to
//!   [`TransitionMode::Blocking`], waiting for server loaders, `clientLoader`s,
//!   view modules, and managed stylesheets before committing. Use
//!   [`View::immediate`] for routes that can render pending loader
//!   results. [`AppBuilder::immediate_pack`] lets the client resolve a bounded
//!   set of destinations locally once the shell's pack is ready.
//! - **Typed URL search parameters:** Top-level search fields use three
//!   value-disjoint forms: plain single values for non-nullable scalars and
//!   `Option<Scalar>`, repeated plain keys (`?tag=a&tag=b`) for `Vec<Scalar>`,
//!   and compact canonical JSON for nested structs, maps, tagged enums, and
//!   non-scalar arrays. Every top-level query key across a route chain must
//!   have one owner, and unknown query keys are ignored by default unless a
//!   route or `GET` endpoint calls `reject_unknown_search_params`.
//! - **Default strict CSP:** HTML document responses emit
//!   [`DefaultCsp::Strict`] by default, hashing built assets and structured
//!   `<style>` head elements automatically. Extend directives with
//!   [`AppBuilder::csp_policy`], override per route via response headers, or
//!   opt out explicitly with [`AppBuilder::dangerous_disable_default_csp`].
//! - **Asset preloading** is disabled by default. With
//!   [`AppBuilder::enable_asset_preloading`], the server runs middleware and
//!   checks strict search keys before returning asset URLs. A preload skips
//!   server and client loaders, so the response can include assets for a
//!   view that a server loader would reject. Treat
//!   browser assets as public and authorize protected operations on the server.

#![deny(missing_docs)]
#![deny(rustdoc::broken_intra_doc_links)]
#![forbid(unsafe_code)]

mod app;
mod build_output;
mod csp;
mod ctx;
mod declarations;
mod declarations_export;
mod document;
mod execution;
mod finalize;
mod form;
mod href;
mod outcome;
mod pattern;
mod payload;
mod plan;
mod result;
mod search;
mod service;
mod static_public_asset;
mod theme;

pub use app::{
	ApiApp, ApiAppBuilder, App, AppBuilder, LoadedApiApp, LoadedApp, StartupError,
	StartupErrorKind, is_dev, server_port_from_env,
};
pub use build_output::{CspSources, StaticPublicAssets, TestBuild};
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
	ApiEndpointRedirect, ApiEndpointResult, ApiEndpointTarget, Continue, Failure,
	InvalidResultError, NoDeclaredError, NotModified, PageTarget, Redirect, RedirectStatus,
	RedirectTarget, Render, RequestRejected, Respond, TerminalOutcome,
};
pub use service::{
	AppService, NotFound, NotFoundPageService, StaticPublicAssetsLayer, StaticPublicAssetsService,
};
pub use static_public_asset::StaticPublicAssetBody;
pub use theme::{ThemeConfig, ThemeMetaContent, ThemePreference};
pub use tsgen::TsGen;
pub use vorma_contract::contract::{
	DEV_SERVER_PORT_ENV_VAR, DeclarationContract, EXPORT_CONTRACT_ARG, TransitionMode,
};
pub use vorma_macros::{api_pattern, view_pattern};

/// TypeScript generation: the [`TsGen`](trait@tsgen::TsGen) trait that
/// declared inputs, outputs, and errors implement, the types that describe
/// generated TypeScript, and the `TsGen` derive. One import of
/// `vorma::tsgen::TsGen` brings in the trait and the derive.
pub mod tsgen {
	pub use primitives_rs::tsgen::declarations::TsGen;
	pub use primitives_rs::tsgen::{
		Error, FieldDef, FieldPresence, IntegerString, ModuleError, PhaseNaming, RawTsPart,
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
