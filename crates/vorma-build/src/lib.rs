//! Rolldown and LightningCSS build and development pipeline for Vorma applications.
//!
//! Applications invoke `vorma-build` through an ordinary Cargo binary entrypoint
//! (for example `cargo run --bin vorma -- build`, `tsgen`, or `dev`), keeping
//! `vorma-build` out of the production server binary.
//!
//! [`VormaBuildConfig::from_dir`] reads `vorma.toml` from the directory that
//! the application selects. Use [`VormaBuildConfig::from_toml_file`] when
//! several configurations share a directory.
//!
//! Run `tsgen` before type-checking. Each application imports its own operations
//! and UI adapter from `vorma.gen.ts`, its Rust types through `ServerTypes` in that
//! module, and its named asset URLs from `vorma.gen.assets.ts`. Set
//! [`ClientConfig::tsgen_out_dir`] if the entry directory cannot hold both files.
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
//!
//! # Cargo Workspace Isolation
//!
//! `vorma-build` depends on `rolldown` and `oxc_resolver`, which unconditionally
//! enable additive Cargo features on `serde_json` (`arbitrary_precision`,
//! `preserve_order`, `raw_value`, and `unbounded_depth`) and `tracing-subscriber`
//! (`ansi`). If you want to prevent Cargo feature unification from enabling those
//! features in your runtime server crates, place your `vorma-build` binary crate
//! in its own standalone Cargo workspace (excluded from the server workspace's
//! `members` list and declaring its own `[workspace]` table).

#![deny(missing_docs)]
#![deny(rustdoc::broken_intra_doc_links)]
#![forbid(unsafe_code)]

mod build;
mod bundler;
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
mod tsgen;

pub use build::{BuildSummary, TsgenSummary, build, build_with_verifier, generate_typescript};
pub use config::{
	ClientConfig, CommandHook, ContractSource, DEFAULT_ASSET_URL_PREFIX, DevAction, DevConfig,
	DevOnChangeRule, DevServerConfig, JsxMode, ProdSourcemapMode, StaticPublicAssetsConfig,
	UiAdapter, ViewFileMapFn, VormaBuildConfig,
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

/// Runs a minimal `tsgen` / `build` / `dev` CLI entrypoint using `std::env::args()`.
///
/// Accepts `tsgen` (runs [`generate_typescript`]), `build` (runs [`build`]), or `dev` (runs
/// [`dev`]) as the first positional argument. Applications can call this
/// directly from `src/bin/vorma.rs`.
pub async fn run_cli(config: &VormaBuildConfig) -> Result<(), BuildError> {
	let mut args = std::env::args().skip(1);
	let subcommand = args.next();
	match subcommand.as_deref() {
		Some(CLI_TSGEN_SUBCOMMAND) => {
			if let Some(extra) = args.next() {
				return Err(BuildError::InvalidConfig(format!(
					"unexpected argument after `{CLI_TSGEN_SUBCOMMAND}`: {extra:?}"
				)));
			}
			let summary = generate_typescript(config).await?;
			eprintln!(
				"[vorma {CLI_TSGEN_SUBCOMMAND}] wrote {} and {} ({} views, {} assets, {} ms)",
				summary.client_module_out_file.display(),
				summary.asset_module_out_file.display(),
				summary.view_count,
				summary.asset_count,
				summary.duration_millis,
			);
			Ok(())
		}
		Some(CLI_BUILD_SUBCOMMAND) => {
			if let Some(extra) = args.next() {
				return Err(BuildError::InvalidConfig(format!(
					"unexpected argument after `{CLI_BUILD_SUBCOMMAND}`: {extra:?}"
				)));
			}
			let summary = build(config).await?;
			eprintln!(
				"[vorma {CLI_BUILD_SUBCOMMAND}] wrote {} ({} views, {} published files, {} ms)",
				summary.build_dir.display(),
				summary.view_count,
				summary.published_file_count,
				summary.duration_millis,
			);
			Ok(())
		}
		Some(CLI_DEV_SUBCOMMAND) => {
			if let Some(extra) = args.next() {
				return Err(BuildError::InvalidConfig(format!(
					"unexpected argument after `{CLI_DEV_SUBCOMMAND}`: {extra:?}"
				)));
			}
			dev(config).await
		}
		Some(other) => Err(BuildError::InvalidConfig(format!(
			"unknown subcommand {other:?}; expected `{CLI_TSGEN_SUBCOMMAND}`, `{CLI_BUILD_SUBCOMMAND}`, or `{CLI_DEV_SUBCOMMAND}`"
		))),
		None => Err(BuildError::InvalidConfig(format!(
			"missing subcommand; expected `{CLI_TSGEN_SUBCOMMAND}`, `{CLI_BUILD_SUBCOMMAND}`, or `{CLI_DEV_SUBCOMMAND}`"
		))),
	}
}
