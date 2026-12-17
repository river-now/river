//! Rolldown and LightningCSS build and development pipeline for Vorma applications.
//!
//! Install `vorma-build` for its standalone `vorma` binary. Run `vorma tsgen`,
//! `vorma build` or `vorma dev` from the directory containing `vorma.toml`.
//! Use `vorma tsgen --api` for a standalone endpoint client. The application's
//! Rust server only depends on `vorma`, leaving the bundler and its Cargo
//! features out of the server. For custom orchestration use this library in
//! a separate tooling process.
//!
//! [`VormaBuildConfig::from_dir`] reads `vorma.toml` from the directory that
//! the application selects. Use [`VormaBuildConfig::from_toml_file`] when
//! several configurations share a directory.
//!
//! Use [`generate_api_typescript`] for standalone clients of an API-only
//! or complete application. Its single `vorma.gen.api.ts` module has no UI,
//! browser entry, or asset dependency.
//!
//! Run `tsgen` before type-checking. Each application imports its own operations
//! and UI adapter from `vorma.gen.app.ts`, its Rust types through `ServerTypes` in that
//! module, and its named asset URLs from `vorma.gen.assets.ts`. Set
//! [`ClientConfig::tsgen_out_dir`] to choose an output directory. Include it in
//! the application's TypeScript project so that `vorma.gen.check.ts` validates
//! view and entry exports and infers client services and loader output types.
//!
//! # Build Guarantees
//!
//! - **Zero browser execution during builds:** The build reads declarations and
//!   parses TypeScript without evaluating application modules.
//! - **Conservative CSS Module pruning:** Local CSS Module classes that no
//!   JavaScript module references are pruned statically; any CSS Module
//!   accessed dynamically, spread, passed as an object, or wildcard-re-exported
//!   is treated as opaque and kept intact, and `:global(...)` rules are always
//!   preserved.
//! - **Development and production parity:** Development mode serves browser
//!   live-reload scripts and overlay styles from external same-origin dev
//!   endpoints so that `script-src` and `style-src` match production CSP.
//! - **Atomic staged promotion:** Production builds hash staged public files
//!   with BLAKE3 before running build verifiers and reject promotion if any
//!   staged metadata or asset bytes changed during verification.

#![deny(missing_docs)]
#![deny(rustdoc::broken_intra_doc_links)]
#![forbid(unsafe_code)]

mod build;
mod bundler;
mod cli;
mod config;
mod contract;
mod css;
mod declaration_contract;
mod dev;
mod error;
mod metadata;
mod process;
mod public_assets;
mod publication;
mod refresh;
mod tsgen;

pub use build::{
	ApiTypescriptConfig, ApiTypescriptSummary, BuildSummary, TsgenSummary, build,
	build_with_verifier, generate_api_typescript, generate_typescript,
};
pub use cli::run_cli;
pub use config::{
	ClientConfig, CommandHook, ContractSource, DEFAULT_ASSET_URL_PREFIX, DevAction, DevConfig,
	DevOnChangeRule, JsxMode, ProdSourcemapMode, ServerConfig, StaticPublicAssetsConfig, UiAdapter,
	ViewFileMapFn, VormaBuildConfig,
};
pub use contract::{
	CLI_BUILD_SUBCOMMAND, CLI_DEV_SUBCOMMAND, CLI_TSGEN_SUBCOMMAND, DEFAULT_DEV_PORT,
	DEFAULT_DIST_DIR, DEV_SERVER_PORT_ENV_VAR, EXPORT_CONTRACT_ARG,
};
pub use dev::dev;
pub use error::BuildError;
pub use vorma_contract::contract::DeclarationContract;

/// Internal protocol and build-pipeline constants shared with workspace tests
/// and verification harnesses. They are not part of `vorma-build`'s stable
/// application API.
#[doc(hidden)]
pub mod __internal {
	/// Build-time and shared Vorma protocol constants and wire types.
	pub mod contract {
		pub use crate::contract::*;
	}
}
