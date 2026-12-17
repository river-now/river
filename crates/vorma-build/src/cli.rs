//! Argument handling shared by the standalone binary and custom tools.
use std::{ffi::OsString, path::PathBuf};
mod dispatch;

use crate::build::{
	build_with_verifier_until_cancelled, generate_api_typescript_until_cancelled,
	generate_typescript_until_cancelled,
};
use crate::contract::{
	BUILD_CONFIG_FILE, CLI_API_ARG, CLI_BATCH_ARG, CLI_BUILD_SUBCOMMAND, CLI_COMPARE_SUBCOMMAND,
	CLI_CONFIG_ARG, CLI_CONTRACT_FILE_ARG, CLI_DEV_SUBCOMMAND, CLI_HELP_ARG,
	CLI_INSPECT_SUBCOMMAND, CLI_REQUEST_SUBCOMMAND, CLI_RUN_EXPORTER_ARG, CLI_TEST_BINARY_ARG,
	CLI_TSGEN_SUBCOMMAND, CLI_VERSION_ARG, CONTRACT_FILE, EXPORT_CONTRACT_ARG,
};
use crate::process::with_shutdown_signals;
use crate::{ApiTypescriptConfig, BuildError, VormaBuildConfig, dev};

fn usage() -> String {
	format!(
		"Usage: vorma {CLI_BUILD_SUBCOMMAND}|{CLI_DEV_SUBCOMMAND}|{CLI_TSGEN_SUBCOMMAND} [{CLI_CONFIG_ARG} <path>]\n       vorma {CLI_TSGEN_SUBCOMMAND} {CLI_API_ARG} [{CLI_CONFIG_ARG} <path>]\n       vorma {CLI_INSPECT_SUBCOMMAND} {CLI_CONTRACT_FILE_ARG} <file>\n       vorma {CLI_INSPECT_SUBCOMMAND} {CLI_RUN_EXPORTER_ARG} <trusted-server>\n       vorma {CLI_REQUEST_SUBCOMMAND} {CLI_TEST_BINARY_ARG} <trusted-test-binary> {CLI_BATCH_ARG} <file>\n       vorma {CLI_COMPARE_SUBCOMMAND} <report> <report>\n\nRequests execute real handlers, can apply external effects, and are never replayed. Captured headers and bodies may expose secrets. A missing response is no guarantee of rollback. Comparison reads reports offline. Vorma event streams require JSON events, a valid terminal and clean EOF. Select raw SSE only for an ordinary event handler. A sampled stream reports the selected limit.\nInspection reads only the supplied file unless explicitly asked to execute a trusted exporter. Exporters run arbitrary application startup code. Vorma exports declarations without invoking handlers or listening.\nThe configuration defaults to ./{BUILD_CONFIG_FILE}."
	)
}

fn print_json(value: &impl serde::Serialize) -> Result<(), BuildError> {
	use std::io::Write;
	let mut output = std::io::stdout().lock();
	serde_json::to_writer(&mut output, value).map_err(|error| {
		BuildError::Contract(format!("could not write structured result: {error}"))
	})?;
	writeln!(output).map_err(|error| BuildError::io("stdout", error))
}

fn inspect_file(path: &std::path::Path) -> Result<(), BuildError> {
	let raw = crate::declaration_contract::read_contract_document(path)?;
	let mut file = crate::declaration_contract::parse_contract_json(&raw)?;
	file.contract = file.contract.without_locations();
	print_json(&file)
}

async fn inspect(args: Vec<OsString>) -> Result<(), BuildError> {
	let [mode, path] = args.as_slice() else {
		return Err(BuildError::InvalidConfig(usage()));
	};
	let path = std::path::Path::new(path);
	match mode.to_str() {
		Some(CLI_CONTRACT_FILE_ARG) => inspect_file(path),
		Some(CLI_RUN_EXPORTER_ARG) => {
			with_shutdown_signals(|cancel| async move {
				eprintln!(
					"Running requested exporter. Trusted application startup code can have side effects."
				);
				let private = tempfile::tempdir()
					.map_err(|error| BuildError::io(std::env::temp_dir(), error))?;
				let output = private.path().join(CONTRACT_FILE);
				crate::process::run_private_operation(
					path,
					&[
						std::ffi::OsStr::new(EXPORT_CONTRACT_ARG),
						output.as_os_str(),
					],
					&cancel,
				)
				.await?;
				inspect_file(&output)
			})
			.await
		}
		_ => Err(BuildError::InvalidConfig(usage())),
	}
}

/// Runs the standalone CLI with arguments following the executable name.
/// Registers process-wide shutdown signal handlers before starting children.
/// Use the individual build or generation functions in other host applications.
pub async fn run_cli(args: impl IntoIterator<Item = OsString>) -> Result<(), BuildError> {
	let mut args = args.into_iter().peekable();
	let command = args.next();
	let command = match command.as_deref().and_then(std::ffi::OsStr::to_str) {
		Some(CLI_INSPECT_SUBCOMMAND) => return inspect(args.collect()).await,
		Some(CLI_REQUEST_SUBCOMMAND) => return dispatch::request(args.collect()).await,
		Some(CLI_COMPARE_SUBCOMMAND) => return dispatch::compare(args.collect()),
		Some(CLI_HELP_ARG) if args.peek().is_none() => {
			println!("{}", usage());
			return Ok(());
		}
		Some(CLI_VERSION_ARG) if args.peek().is_none() => {
			println!("vorma {}", env!("CARGO_PKG_VERSION"));
			return Ok(());
		}
		Some(command @ (CLI_TSGEN_SUBCOMMAND | CLI_BUILD_SUBCOMMAND | CLI_DEV_SUBCOMMAND)) => {
			command
		}
		_ => return Err(BuildError::InvalidConfig(usage())),
	};
	let mut file = None;
	let mut api = false;
	while let Some(arg) = args.next() {
		match arg.to_str() {
			Some(CLI_API_ARG) if !api && command == CLI_TSGEN_SUBCOMMAND => api = true,
			Some(CLI_CONFIG_ARG) if file.is_none() => {
				file = Some(PathBuf::from(
					args.next()
						.filter(|path| !path.is_empty() && !path.to_string_lossy().starts_with('-'))
						.ok_or_else(|| {
							BuildError::InvalidConfig(format!("{CLI_CONFIG_ARG} requires a path"))
						})?,
				));
			}
			_ => {
				return Err(BuildError::InvalidConfig(format!(
					"unexpected argument {arg:?}\n{}",
					usage()
				)));
			}
		}
	}
	let path = file.unwrap_or_else(|| PathBuf::from(BUILD_CONFIG_FILE));
	if api {
		let config = ApiTypescriptConfig::from_toml_file(path)?;
		return with_shutdown_signals(|cancel| async move {
			let summary = generate_api_typescript_until_cancelled(&config, &cancel).await?;
			eprintln!(
				"[vorma {CLI_TSGEN_SUBCOMMAND}] wrote {}",
				summary.api_module_out_file.display()
			);
			Ok(())
		})
		.await;
	}
	let config = VormaBuildConfig::from_toml_file(path)?;
	if command == CLI_DEV_SUBCOMMAND {
		return dev(&config).await;
	}
	with_shutdown_signals(|cancel| async move {
		if command == CLI_BUILD_SUBCOMMAND {
			let summary =
				build_with_verifier_until_cancelled(&config, |_| async { Ok(()) }, &cancel).await?;
			eprintln!(
				"[vorma {command}] wrote {} ({} views, {} published files, {} ms)",
				summary.build_dir.display(),
				summary.view_count,
				summary.published_file_count,
				summary.duration_millis
			);
		} else {
			let summary = generate_typescript_until_cancelled(&config, &cancel).await?;
			eprintln!(
				"[vorma {command}] wrote {}, {} and {} ({} views, {} assets, {} ms)",
				summary.client_module_out_file.display(),
				summary.asset_module_out_file.display(),
				summary.check_module_out_file.display(),
				summary.view_count,
				summary.asset_count,
				summary.duration_millis
			);
		}
		Ok(())
	})
	.await
}
