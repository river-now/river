//! Declaration contract parsing and loading from the Rust server.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(crate) use vorma_contract::contract::{
	CONTRACT_FORMAT_VERSION, ClientViewContract, DeclarationContract as DeclarationContractFile,
	ServerViewLoaderContract, TypeDeclarationContract as TypeDeclaration,
	TypeTextContract as TypeText,
};
use vorma_contract::packs::ViewRegistry;

use tokio_util::sync::CancellationToken;

use crate::config::ContractSource;
use crate::contract::CONTRACT_FILE_ARG_PLACEHOLDER;
use crate::error::BuildError;
use crate::process::{
	CommandOutcome, run_supervised_command_until_cancelled, substitute_or_append_arg,
};

/// Loads the declaration contract from an in-process struct or a server command.
pub(crate) async fn load_contract(
	source: &ContractSource,
	root_dir: &Path,
	extra_env: &BTreeMap<String, String>,
) -> Result<DeclarationContractFile, BuildError> {
	match source {
		ContractSource::Inline(contract) => validate_contract(contract.clone()),
		ContractSource::ServerCommand(cmd) => {
			let never_cancelled = CancellationToken::new();
			let CommandOutcome::Completed(json) = read_contract_via_command_until_cancelled(
				cmd,
				root_dir,
				extra_env,
				&never_cancelled,
			)
			.await?
			else {
				unreachable!("uncancelled token cannot cancel");
			};
			parse_contract_json(&json)
		}
	}
}

/// Runs `cmd` with the temporary contract output path supplied explicitly on
/// the command line (substituting `{vorma_contract_file}` if present, or appending
/// the path as the final argument) and returns the JSON text written by the command,
/// terminating and reaping the subprocess group cleanly if `cancel` is triggered.
pub(crate) async fn read_contract_via_command_until_cancelled(
	cmd: &[String],
	cwd: &Path,
	extra_env: &BTreeMap<String, String>,
	cancel: &CancellationToken,
) -> Result<CommandOutcome<String>, BuildError> {
	if cmd.is_empty() || cmd[0].is_empty() {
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
	let temp_path = scratch.path().join("contract.json");
	let resolved_cmd = substitute_or_append_arg(
		cmd,
		CONTRACT_FILE_ARG_PLACEHOLDER,
		&temp_path.to_string_lossy(),
	);

	if matches!(
		run_supervised_command_until_cancelled(&resolved_cmd, cwd, extra_env, cancel).await?,
		CommandOutcome::Cancelled
	) {
		return Ok(CommandOutcome::Cancelled);
	}
	std::fs::read_to_string(&temp_path)
		.map(CommandOutcome::Completed)
		.map_err(|err| {
			BuildError::Contract(format!(
				"server command exited 0 without writing declaration contract file {}: {err}",
				temp_path.display()
			))
		})
}

/// Parse a declaration contract and check its version. View validation
/// requires the renderer's resolved file mapping.
pub(crate) fn parse_contract_json(raw: &str) -> Result<DeclarationContractFile, BuildError> {
	let contract: DeclarationContractFile = serde_json::from_str(raw)
		.map_err(|err| BuildError::Contract(format!("invalid declaration contract JSON: {err}")))?;
	validate_contract(contract)
}

fn validate_contract(
	contract: DeclarationContractFile,
) -> Result<DeclarationContractFile, BuildError> {
	if contract.contract.format_version != CONTRACT_FORMAT_VERSION {
		return Err(BuildError::Contract(format!(
			"unsupported declaration contract format version {} (expected {})",
			contract.contract.format_version, CONTRACT_FORMAT_VERSION
		)));
	}
	Ok(contract)
}

pub(crate) fn validate_views(
	body: &vorma_contract::contract::DeclarationContractBody,
	files: &BTreeMap<String, PathBuf>,
) -> Result<(), BuildError> {
	let views = body
		.server_view_loaders
		.iter()
		.map(|view| (view.pattern.as_str(), view.transition_mode))
		.chain(
			body.client_views
				.iter()
				.map(|view| (view.pattern.as_str(), view.transition_mode)),
		);
	let registry = ViewRegistry::new(views).map_err(BuildError::Contract)?;
	for pattern in body.error_views.keys() {
		if !(registry.chain(pattern).is_some()
			|| (pattern == crate::contract::NOT_FOUND_VIEW_PATTERN
				&& body.not_found_view.is_some()))
		{
			return Err(BuildError::Contract(format!(
				"error view for undeclared route {pattern:?}"
			)));
		}
	}
	let problems = registry.validate_packs(
		&body.immediate_packs,
		body.api_endpoints
			.iter()
			.filter(|endpoint| endpoint.method == crate::contract::VIEW_REQUEST_METHOD)
			.map(|endpoint| endpoint.pattern.as_str()),
		Some(files),
	);
	if problems.is_empty() {
		Ok(())
	} else {
		Err(BuildError::Contract(problems.join("\n")))
	}
}
