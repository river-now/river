use crate::contract::{
	DOCKER_AUTH_CONFIG_ENV_VAR, DOCKER_CONFIG_DIR_NAME, DOCKER_CONFIG_ENV_VAR,
	DOCKER_CONFIG_FILE_NAME, DOCKER_CREDENTIAL_HELPER_GET_CMD, DOCKER_CREDENTIAL_HELPER_PREFIX,
	DOCKER_HUB_CANONICAL_HOST, DOCKER_HUB_REGISTRY_HOSTS, DOCKER_HUB_SERVER_ADDRESS,
	DOCKER_IDENTITY_TOKEN_USERNAME, HELPER_CREDENTIALS_NOT_FOUND, HTTP_SCHEME_PREFIX,
	HTTPS_SCHEME_PREFIX, LOCALHOST_REGISTRY_HOST,
};
use bollard::auth::DockerCredentials;
use primitives_rs::encoding::binary_to_text::{ByteEncoding, DecodeOptions};
use primitives_rs::io::bounded_reads::{ReadOptions, read_to_end_async};
use primitives_rs::processes::child_processes::{
	ChildProcessOptions, CmdExecutionOptions, OutputHandling, ProcessCmd, ProcessEnvironment,
	TerminationOptions, TerminationScope, execute_cmd,
};
use primitives_rs::serialization::json::{JsonError, JsonLimits, deserialize_slice};
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Maximum byte size of a Docker `config.json` file or `DOCKER_AUTH_CONFIG` value.
const MAX_DOCKER_CONFIG_BYTES: usize = 1024 * 1024;

/// Maximum JSON container depth of a Docker `config.json` file or `DOCKER_AUTH_CONFIG` value.
const MAX_DOCKER_CONFIG_DEPTH: usize = 16;

/// Maximum byte size of a `docker-credential-<helper>` response on standard output.
const MAX_HELPER_RESPONSE_BYTES: usize = 1024 * 1024;

/// Maximum JSON container depth of a `docker-credential-<helper>` response.
const MAX_HELPER_RESPONSE_DEPTH: usize = 8;

const DOCKER_CONFIG_JSON_LIMITS: JsonLimits = JsonLimits {
	max_size: MAX_DOCKER_CONFIG_BYTES,
	max_depth: MAX_DOCKER_CONFIG_DEPTH,
};

const HELPER_RESPONSE_JSON_LIMITS: JsonLimits = JsonLimits {
	max_size: MAX_HELPER_RESPONSE_BYTES,
	max_depth: MAX_HELPER_RESPONSE_DEPTH,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegistryConfig {
	cred_helpers: Option<HashMap<String, String>>,
	creds_store: Option<String>,
	auths: Option<HashMap<String, StaticCredentials>>,
}

#[derive(Deserialize, PartialEq)]
struct StaticCredentials {
	auth: Option<String>,
	username: Option<String>,
	password: Option<String>,
	identitytoken: Option<String>,
}

enum ResolvedCredential {
	IdentityToken(String),
	UsernamePassword(String, String),
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HelperResponse {
	username: String,
	secret: String,
}

/// A failure to resolve registry credentials that the Docker configuration names. The reason
/// names the configuration, the registry, and the helper, and never contains a credential or
/// the output of a helper.
#[derive(Debug)]
pub(crate) struct RegistryCredentialError {
	reason: String,
}

impl fmt::Display for RegistryCredentialError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str(&self.reason)
	}
}

impl std::error::Error for RegistryCredentialError {}

fn credential_error(reason: String) -> RegistryCredentialError {
	RegistryCredentialError { reason }
}

/// Resolves the registry credentials of an image pull as the Docker CLI resolves them, or
/// `None` when the configuration names none for the image's registry. The configuration is the
/// JSON text of `DOCKER_AUTH_CONFIG`, or else `config.json` in `DOCKER_CONFIG` or in
/// `$HOME/.docker`, bounded to [`MAX_DOCKER_CONFIG_BYTES`] bytes; a missing file is no
/// configuration. The registry's `credHelpers` entry comes first, then `credsStore`, and then
/// the `auths` entry; a helper that reports that it has no credentials gives none.
///
/// The caller owns the deadline: dropping the future kills an executing helper. Credentials
/// and helper output never enter an error or diagnostic.
pub(crate) async fn credentials_for_image(
	image_reference: &str,
) -> Result<Option<DockerCredentials>, RegistryCredentialError> {
	let Some(configuration) = read_auth_config().await? else {
		return Ok(None);
	};
	let config: RegistryConfig = deserialize_slice(&configuration.bytes, DOCKER_CONFIG_JSON_LIMITS)
		.map_err(|error| match error {
			JsonError::TooLarge { max, .. } => credential_error(format!(
				"the Docker configuration in {} exceeds {max} bytes",
				configuration.source
			)),
			_ => credential_error(format!(
				"the Docker configuration in {} is not a JSON object of the Docker configuration form",
				configuration.source
			)),
		})?;
	let server = registry_server_address(image_reference);
	let credential_helper_name = select_credential_helper(&config, server)?;
	let credential = match credential_helper_name {
		Some(credential_helper_name) => {
			credential_from_helper(server, credential_helper_name).await?
		}
		None => credential_from_auths(&config, &configuration.source, server)?,
	};
	let Some(credential) = credential else {
		return Ok(None);
	};
	let mut result = DockerCredentials {
		serveraddress: Some(server.to_owned()),
		..DockerCredentials::default()
	};
	match credential {
		ResolvedCredential::IdentityToken(token) => result.identitytoken = Some(token),
		ResolvedCredential::UsernamePassword(username, password) => {
			result.username = Some(username);
			result.password = Some(password);
		}
	}
	Ok(Some(result))
}

/// The raw bytes of a Docker configuration and a description of where it came from.
struct AuthConfiguration {
	source: String,
	bytes: Vec<u8>,
}

/// The Docker configuration, or `None` when no configuration exists.
async fn read_auth_config() -> Result<Option<AuthConfiguration>, RegistryCredentialError> {
	match std::env::var(DOCKER_AUTH_CONFIG_ENV_VAR) {
		Ok(text) if !text.is_empty() => {
			return Ok(Some(AuthConfiguration {
				source: DOCKER_AUTH_CONFIG_ENV_VAR.to_owned(),
				bytes: text.into_bytes(),
			}));
		}
		Err(std::env::VarError::NotUnicode(_)) => {
			return Err(credential_error(format!(
				"{DOCKER_AUTH_CONFIG_ENV_VAR} is not valid Unicode"
			)));
		}
		Ok(_) | Err(std::env::VarError::NotPresent) => {}
	}
	let Some(dir) = std::env::var_os(DOCKER_CONFIG_ENV_VAR)
		.filter(|value| !value.is_empty())
		.map(PathBuf::from)
		.or_else(|| std::env::home_dir().map(|home| home.join(DOCKER_CONFIG_DIR_NAME)))
	else {
		return Ok(None);
	};
	read_auth_config_from_dir(&dir).await
}

async fn read_auth_config_from_dir(
	dir: &Path,
) -> Result<Option<AuthConfiguration>, RegistryCredentialError> {
	let path = dir.join(DOCKER_CONFIG_FILE_NAME);
	let mut file = match tokio::fs::File::open(&path).await {
		Ok(file) => file,
		Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
		Err(error) => {
			return Err(credential_error(format!(
				"could not read the Docker configuration {}: {error}",
				path.display()
			)));
		}
	};
	let mut bytes = Vec::new();
	read_to_end_async(
		&mut file,
		&mut bytes,
		ReadOptions {
			max_size: MAX_DOCKER_CONFIG_BYTES,
		},
	)
	.await
	.map_err(|error| {
		credential_error(format!(
			"could not read the Docker configuration {}: {error}",
			path.display()
		))
	})?;
	Ok(Some(AuthConfiguration {
		source: path.display().to_string(),
		bytes,
	}))
}

fn is_docker_hub_host(host: &str) -> bool {
	DOCKER_HUB_REGISTRY_HOSTS
		.iter()
		.any(|alias| host.eq_ignore_ascii_case(alias))
}

/// Normalizes a Docker `auths` or `credHelpers` key into its canonical host identity
/// (matching Docker CLI `convertToHostname` behavior for scheme stripping and Docker Hub aliases).
fn normalize_auth_registry_key(raw: &str) -> String {
	let without_scheme = raw
		.strip_prefix(HTTPS_SCHEME_PREFIX)
		.or_else(|| raw.strip_prefix(HTTP_SCHEME_PREFIX))
		.unwrap_or(raw);
	let host = without_scheme
		.split('/')
		.next()
		.unwrap_or(without_scheme)
		.to_ascii_lowercase();
	if is_docker_hub_host(&host) {
		DOCKER_HUB_CANONICAL_HOST.to_owned()
	} else {
		host
	}
}

/// An exact key takes precedence. Ambiguous aliases must never select a
/// credential or a helper according to the spelling of the registry URL.
fn registry_entry<'a, T: PartialEq>(
	entries: Option<&'a HashMap<String, T>>,
	server: &str,
) -> Result<Option<&'a T>, RegistryCredentialError> {
	let Some(entries) = entries else {
		return Ok(None);
	};
	if let Some(entry) = entries.get(server) {
		return Ok(Some(entry));
	}
	let host = normalize_auth_registry_key(server);
	let mut matches = entries
		.iter()
		.filter(|(key, _)| normalize_auth_registry_key(key) == host)
		.map(|(_, value)| value);
	let Some(first) = matches.next() else {
		return Ok(None);
	};
	if matches.any(|entry| entry != first) {
		return Err(credential_error(format!(
			"conflicting Docker registry aliases for {server}"
		)));
	}
	Ok(Some(first))
}

/// An explicit empty helper disables the default store for this registry.
fn select_credential_helper<'a>(
	config: &'a RegistryConfig,
	server: &str,
) -> Result<Option<&'a str>, RegistryCredentialError> {
	Ok(registry_entry(config.cred_helpers.as_ref(), server)?
		.map(String::as_str)
		.or(config.creds_store.as_deref())
		.filter(|credential_helper_name| !credential_helper_name.is_empty()))
}

/// Decodes a Docker `auths` base64 `"username:password"` string using `primitives-rs`.
fn decode_auth_base64(encoded: &str) -> Option<(String, String)> {
	let trimmed = encoded.trim();
	let encoding = if trimmed.contains('=') {
		ByteEncoding::Base64
	} else {
		ByteEncoding::Base64Unpadded
	};
	let decoded = encoding
		.decode(
			trimmed,
			DecodeOptions {
				max_decoded_size: MAX_DOCKER_CONFIG_BYTES,
			},
		)
		.ok()?;
	let text = String::from_utf8(decoded).ok()?;
	let (username, password) = text.split_once(':')?;
	Some((username.to_owned(), password.to_owned()))
}

/// The credentials of the configuration's `auths` entry for `server`, resolving both exact keys
/// and normalized Docker registry host/scheme aliases without invoking helpers.
fn credential_from_auths(
	config: &RegistryConfig,
	source: &str,
	server: &str,
) -> Result<Option<ResolvedCredential>, RegistryCredentialError> {
	let malformed = || {
		credential_error(format!(
			"the auths entry for {server} in the Docker configuration in {source} cannot be decoded"
		))
	};
	let Some(entry) = registry_entry(config.auths.as_ref(), server)? else {
		return Ok(None);
	};
	if let Some(token) = entry.identitytoken.as_deref().filter(|t| !t.is_empty()) {
		return Ok(Some(ResolvedCredential::IdentityToken(token.to_owned())));
	}
	if let Some(auth) = entry.auth.as_deref().filter(|a| !a.is_empty()) {
		let (username, password) = decode_auth_base64(auth).ok_or_else(malformed)?;
		return Ok(Some(ResolvedCredential::UsernamePassword(
			username, password,
		)));
	}
	match (entry.username.as_deref(), entry.password.as_deref()) {
		(Some(username), Some(password)) if !username.is_empty() || !password.is_empty() => {
			Ok(Some(ResolvedCredential::UsernamePassword(
				username.to_owned(),
				password.to_owned(),
			)))
		}
		(Some(_), None) | (None, Some(_)) => Err(malformed()),
		_ => Ok(None),
	}
}

fn validate_credential_helper_name(
	credential_helper_name: &str,
) -> Result<(), RegistryCredentialError> {
	if credential_helper_name.is_empty()
		|| credential_helper_name == "."
		|| credential_helper_name == ".."
		|| credential_helper_name.contains(['/', '\\', '\0'])
	{
		return Err(credential_error(format!(
			"the Docker credential helper name {credential_helper_name:?} contains an invalid path character"
		)));
	}
	Ok(())
}

/// Runs `docker-credential-<helper> get` for `server`. A helper that reports that it has no
/// credentials gives `None`.
async fn credential_from_helper(
	server: &str,
	credential_helper_name: &str,
) -> Result<Option<ResolvedCredential>, RegistryCredentialError> {
	validate_credential_helper_name(credential_helper_name)?;
	let failure = |what: &str| {
		credential_error(format!(
			"the credential helper {DOCKER_CREDENTIAL_HELPER_PREFIX}{credential_helper_name} {what} for the registry {server}"
		))
	};
	// Credential responses are small JSON objects. The limit bounds a defective
	// helper without recording either its output or its discarded diagnostics.
	let command = ProcessCmd {
		program: format!("{DOCKER_CREDENTIAL_HELPER_PREFIX}{credential_helper_name}").into(),
		args: vec![DOCKER_CREDENTIAL_HELPER_GET_CMD.into()],
		current_dir: None,
		environment: ProcessEnvironment::Inherit {
			remove: Vec::new(),
			set: Default::default(),
		},
	};
	let output = execute_cmd(
		&command,
		server.as_bytes(),
		CmdExecutionOptions {
			process: ChildProcessOptions {
				termination_scope: TerminationScope::ProcessGroup,
				termination: TerminationOptions {
					grace_period: Duration::ZERO,
					reap_timeout: Duration::from_secs(5),
				},
			},
			stdout: OutputHandling::Capture {
				max_size: MAX_HELPER_RESPONSE_BYTES,
			},
			stderr: OutputHandling::Discard,
		},
		// The caller's deadline drops this future, which kills the helper, so nothing cancels
		// this token. `execute_cmd` requires one.
		&CancellationToken::new(),
	)
	.await
	.map_err(|_| failure("could not run or wrote too much output"))?;
	let stdout = output.stdout.as_deref().unwrap_or_default();
	if !output.status.success() {
		if String::from_utf8_lossy(stdout).trim() == HELPER_CREDENTIALS_NOT_FOUND {
			return Ok(None);
		}
		return Err(failure(&format!("failed with {}", output.status)));
	}
	let response: HelperResponse = deserialize_slice(stdout, HELPER_RESPONSE_JSON_LIMITS)
		.map_err(|_| failure("wrote a malformed response"))?;
	Ok(Some(
		if response.username == DOCKER_IDENTITY_TOKEN_USERNAME {
			ResolvedCredential::IdentityToken(response.secret)
		} else {
			ResolvedCredential::UsernamePassword(response.username, response.secret)
		},
	))
}

/// The server address under which the Docker CLI keeps the credentials of the image's
/// registry. As in the Docker CLI, the first component of a name with a `/` is a registry when
/// it contains `.` or `:`, is `localhost`, or contains an uppercase letter; every other name is
/// on Docker Hub, which also has the registry names `docker.io` and `index.docker.io`.
fn registry_server_address(image_reference: &str) -> &str {
	let registry = match image_reference.split_once('/') {
		Some((first, _))
			if first.contains(['.', ':'])
				|| first == LOCALHOST_REGISTRY_HOST
				|| first.bytes().any(|byte| byte.is_ascii_uppercase()) =>
		{
			first
		}
		_ => return DOCKER_HUB_SERVER_ADDRESS,
	};
	if is_docker_hub_host(registry) {
		DOCKER_HUB_SERVER_ADDRESS
	} else {
		registry
	}
}
