//! Declaration contract parsing and loading from the Rust server.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;

pub(crate) use vorma_contract::contract::{
	ClientViewContract, DeclarationContract as DeclarationContractFile, ServerViewLoaderContract,
	TypeExpressionContract,
};

use tokio_util::sync::CancellationToken;

use crate::config::ContractSource;
use crate::contract::CONTRACT_FILE_ARG_PLACEHOLDER;
use crate::error::BuildError;
use crate::process::{
	CommandOutcome, run_supervised_command_until_cancelled, server_command,
	substitute_or_append_path, terminate_child,
};

pub(crate) async fn read_contract_from_executable(
	executable: &crate::process::ServerExecutable,
	export_contract_args: &[String],
	cwd: &Path,
	extra_env: &BTreeMap<String, String>,
	cancel: &CancellationToken,
) -> Result<CommandOutcome<DeclarationContractFile>, BuildError> {
	let cmd = server_command(&executable.path, export_contract_args);
	match read_contract_via_command_until_cancelled(&cmd, cwd, extra_env, cancel).await? {
		CommandOutcome::Cancelled => Ok(CommandOutcome::Cancelled),
		CommandOutcome::Completed(raw) => parse_contract_json(&raw).map(CommandOutcome::Completed),
	}
}

/// Keep the exact executable that issued the declarations until verification.
pub(crate) struct LoadedContract<'server> {
	pub(crate) declaration: DeclarationContractFile,
	verifier: Option<(
		crate::process::ServerExecutable,
		&'server BTreeMap<String, String>,
	)>,
}

impl LoadedContract<'_> {
	pub(crate) async fn verify_staged(
		&self,
		stage_dir: &Path,
		layout: &crate::config::ResolvedLayout,
		cancel: &CancellationToken,
	) -> Result<(), BuildError> {
		if let Some((executable, env)) = &self.verifier {
			let cmd = [
				executable.path.as_os_str().to_owned(),
				OsString::from(crate::contract::VERIFY_BUILD_ARG),
				stage_dir.as_os_str().to_owned(),
			];
			crate::process::run_supervised_command(&cmd, &layout.root_dir, env, cancel).await?;
		}
		Ok(())
	}
}

pub(crate) async fn load_contract<'server>(
	source: &'server ContractSource,
	root_dir: &Path,
	cancel: &CancellationToken,
) -> Result<LoadedContract<'server>, BuildError> {
	let declaration = match source {
		ContractSource::Cargo(server) => {
			server.validate()?;
			let manifest =
				crate::config::normalize_lexical_path(&root_dir.join(&server.cargo_manifest_file));
			let CommandOutcome::Completed(executable) = crate::process::cargo_build_binary(
				crate::process::CargoProject {
					manifest_file: &manifest,
					cargo_args: &server.cargo_args,
					cwd: root_dir,
				},
				&server.cargo_bin,
				cancel,
			)
			.await?
			else {
				return Err(BuildError::Interrupted);
			};
			let CommandOutcome::Completed(declaration) = read_contract_from_executable(
				&executable,
				&server.export_contract_args,
				root_dir,
				&server.env,
				cancel,
			)
			.await?
			else {
				return Err(BuildError::Interrupted);
			};
			return Ok(LoadedContract {
				declaration,
				verifier: Some((executable, &server.env)),
			});
		}
		ContractSource::Inline(contract) => validate_contract(contract.clone())?,
		ContractSource::ServerCommand(cmd) => {
			let CommandOutcome::Completed(json) =
				read_contract_via_command_until_cancelled(cmd, root_dir, &BTreeMap::new(), cancel)
					.await?
			else {
				return Err(BuildError::Interrupted);
			};
			parse_contract_json(&json)?
		}
	};
	Ok(LoadedContract {
		declaration,
		verifier: None,
	})
}

/// Runs `cmd` with the temporary contract output path supplied explicitly on
/// the command line (substituting `{vorma_contract_file}` if present, or appending
/// the path as the final argument) and returns the JSON text written by the command,
/// terminating and reaping the subprocess group cleanly if `cancel` is triggered.
pub(crate) async fn read_contract_via_command_until_cancelled(
	cmd: &[impl AsRef<OsStr>],
	cwd: &Path,
	extra_env: &BTreeMap<String, String>,
	cancel: &CancellationToken,
) -> Result<CommandOutcome<String>, BuildError> {
	if cmd.is_empty() || cmd[0].as_ref().is_empty() {
		return Err(BuildError::Contract(
			"contract server command must contain a non-empty executable".to_owned(),
		));
	}
	let scratch = tempfile::Builder::new()
		.prefix("vorma-contract-")
		.tempdir()
		.map_err(|err| {
			BuildError::Contract(format!(
				"could not create the contract output directory: {err}"
			))
		})?;
	let temp_path = scratch.path().join(crate::contract::CONTRACT_FILE);
	let resolved_cmd = substitute_or_append_path(cmd, CONTRACT_FILE_ARG_PLACEHOLDER, &temp_path);

	if matches!(
		run_supervised_command_until_cancelled(
			&resolved_cmd,
			cwd,
			extra_env,
			cancel,
			terminate_child
		)
		.await?,
		CommandOutcome::Cancelled
	) {
		return Ok(CommandOutcome::Cancelled);
	}
	read_contract_document(&temp_path).map(CommandOutcome::Completed)
}

pub(crate) fn read_contract_document(path: &Path) -> Result<String, BuildError> {
	use std::io::Read;
	let limit = crate::contract::MAX_DECLARATION_BYTES;
	let mut raw = String::new();
	std::fs::File::open(path)
		.and_then(|file| file.take((limit + 1) as u64).read_to_string(&mut raw))
		.map_err(|error| {
			BuildError::Contract(format!(
				"could not read declaration document {}: {error}",
				path.display()
			))
		})?;
	if raw.len() > limit {
		return Err(BuildError::Contract(
			"declaration document exceeds the byte limit".into(),
		));
	}
	Ok(raw)
}

/// Parse and validate a declaration contract and its integrity. View validation
/// requires the renderer's resolved file mapping.
pub(crate) fn parse_contract_json(raw: &str) -> Result<DeclarationContractFile, BuildError> {
	let contract: DeclarationContractFile = serde_json::from_str(raw).map_err(|err| {
		BuildError::Contract(format!(
			"invalid declaration contract JSON at line {}, column {}",
			err.line(),
			err.column()
		))
	})?;
	validate_contract(contract)
}

fn validate_contract(
	contract: DeclarationContractFile,
) -> Result<DeclarationContractFile, BuildError> {
	contract
		.contract
		.client_contract()
		.map_err(|error| BuildError::Contract(error.to_string()))?;
	contract
		.validate_middleware()
		.map_err(BuildError::Contract)?;
	if contract.declarations_hash != contract.contract.declarations_hash() {
		return Err(BuildError::Contract(
			"declaration hash does not match contents".into(),
		));
	}
	Ok(contract)
}
