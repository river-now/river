//! Supervised process execution, Cargo builds, and Cargo `.d` depfile parsing.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use primitives_rs::processes::child_processes::{
	ChildProcess, ChildProcessOptions, ChildProcessStdio, ProcessCmd, ProcessEnvironment,
	ProcessError, TerminationOptions, TerminationScope,
};
use primitives_rs::processes::shutdown_signals::{ShutdownSignal, ShutdownSignalListener};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio_util::sync::CancellationToken;

use crate::config::{CommandHook, normalize_lexical_path};
use crate::contract::{
	CARGO_BUILD_DIR_ENV, CARGO_TARGET_DIR_ARG, CARGO_TARGET_DIR_ENV, DEV_SERVER_OUTPUT_PREFIX,
};
use crate::error::BuildError;

#[cfg(unix)]
const SHUTDOWN_SIGNALS: &[ShutdownSignal] = &[
	ShutdownSignal::Interrupt,
	ShutdownSignal::Terminate,
	ShutdownSignal::Hangup,
];
#[cfg(not(unix))]
const SHUTDOWN_SIGNALS: &[ShutdownSignal] = &[ShutdownSignal::Interrupt];

/// Register before starting children. Always wait for their supervisor to
/// finish, even if the signal channel fails or the command is interrupted.
pub(crate) async fn with_shutdown_signals<T, F: Future<Output = Result<T, BuildError>>>(
	run_fn: impl FnOnce(CancellationToken) -> F,
) -> Result<T, BuildError> {
	let mut signals = ShutdownSignalListener::new(SHUTDOWN_SIGNALS)?;
	let cancel = CancellationToken::new();
	let task = run_fn(cancel.clone());
	tokio::pin!(task);
	tokio::select! {
		output = &mut task => output,
		event = signals.recv(&cancel) => {
			cancel.cancel();
			match (task.await, event) {
				(Ok(_) | Err(BuildError::Interrupted), Err(error)) => Err(BuildError::ShutdownChannel(error)),
				(output, _) => output,
			}
		}
	}
}

/// Grace period before escalating `SIGTERM` to `SIGKILL` for supervised process groups.
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(2);

/// Maximum diagnostic bytes retained from command stderr or Cargo compiler output.
const MAX_CAPTURED_DIAGNOSTIC_BYTES: usize = 16 * 1024;

/// Result of a cancellable supervised subprocess operation.
pub(crate) enum CommandOutcome<T> {
	Completed(T),
	Cancelled,
}

/// Cancellation completes only when the supervisor confirms termination.
pub(crate) async fn terminate_child(child: &ChildProcess) -> Result<(), ProcessError> {
	child.terminate().await?;
	Ok(())
}

/// Which standard output streams [`spawn_in_process_group`] pipes to the parent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProcessStreamCapture {
	Discard,
	InheritAll,
	PipeStderr,
	PipeStdoutAndStderr,
}

pub(crate) fn server_command(executable: &Path, args: &[String]) -> Vec<OsString> {
	std::iter::once(executable.as_os_str().to_owned())
		.chain(args.iter().map(OsString::from))
		.collect()
}

/// Replace each placeholder argument with the path. Append the path if the command
/// contains no placeholder.
pub(crate) fn substitute_or_append_path(
	cmd: &[impl AsRef<OsStr>],
	placeholder: &str,
	path: &Path,
) -> Vec<OsString> {
	let mut resolved = Vec::with_capacity(cmd.len() + 1);
	let mut substituted = false;
	for arg in cmd {
		let arg = arg.as_ref();
		if arg == placeholder {
			resolved.push(path.as_os_str().to_owned());
			substituted = true;
		} else {
			resolved.push(arg.to_owned());
		}
	}
	if !substituted {
		resolved.push(path.as_os_str().to_owned());
	}
	resolved
}

fn command_description(cmd: &[impl AsRef<OsStr>]) -> String {
	cmd.iter()
		.map(|arg| {
			let arg = arg.as_ref();
			arg.to_str()
				.map_or_else(|| format!("{arg:?}"), str::to_owned)
		})
		.collect::<Vec<_>>()
		.join(" ")
}

/// Spawns a child process in its own Unix process group (when on Unix) so that
/// terminating it also terminates all descendants.
pub(crate) fn spawn_in_process_group(
	cmd: &[impl AsRef<OsStr>],
	cwd: &Path,
	env: &BTreeMap<String, impl AsRef<OsStr>>,
	capture: ProcessStreamCapture,
) -> Result<ChildProcess, BuildError> {
	if cmd.is_empty() || cmd[0].as_ref().is_empty() {
		return Err(BuildError::Command {
			command: String::new(),
			message: "command executable must not be empty".to_owned(),
		});
	}
	let (stdout, stderr) = match capture {
		ProcessStreamCapture::Discard => (Stdio::null(), Stdio::null()),
		ProcessStreamCapture::InheritAll => (Stdio::inherit(), Stdio::inherit()),
		ProcessStreamCapture::PipeStderr => (Stdio::inherit(), Stdio::piped()),
		ProcessStreamCapture::PipeStdoutAndStderr => (Stdio::piped(), Stdio::piped()),
	};
	ChildProcess::spawn(
		&ProcessCmd {
			program: cmd[0].as_ref().to_owned(),
			args: cmd[1..].iter().map(|arg| arg.as_ref().to_owned()).collect(),
			current_dir: Some(cwd.to_owned()),
			environment: ProcessEnvironment::Inherit {
				remove: Vec::new(),
				set: env
					.iter()
					.map(|(key, value)| (key.into(), value.as_ref().to_owned()))
					.collect(),
			},
		},
		ChildProcessStdio {
			stdin: Stdio::null(),
			stdout,
			stderr,
		},
		ChildProcessOptions {
			termination_scope: TerminationScope::ProcessGroup,
			termination: TerminationOptions {
				grace_period: SHUTDOWN_GRACE_PERIOD,
				reap_timeout: SHUTDOWN_GRACE_PERIOD,
			},
		},
	)
	.map_err(|err| BuildError::Command {
		command: command_description(cmd),
		message: format!("failed to spawn process: {err}"),
	})
}

/// The only machine output of this subprocess is its private result file.
/// Arbitrary startup logging can contain application secrets.
pub(crate) async fn run_private_operation(
	executable: &Path,
	args: &[&OsStr],
	cancel: &CancellationToken,
) -> Result<(), BuildError> {
	let cwd = std::env::current_dir().map_err(|error| BuildError::io(".", error))?;
	let absolute = executable
		.canonicalize()
		.map_err(|error| BuildError::io(executable, error))?;
	let cmd = std::iter::once(absolute.as_os_str())
		.chain(args.iter().copied())
		.collect::<Vec<_>>();
	if cancel.is_cancelled() {
		return Err(BuildError::Interrupted);
	}
	let child = spawn_in_process_group(
		&cmd,
		&cwd,
		&BTreeMap::<String, String>::new(),
		ProcessStreamCapture::Discard,
	)?;
	let status = tokio::select! {
		status=child.wait_for_completion()=>status?,
		_=cancel.cancelled()=>{
			terminate_child(&child).await?;
			return Err(BuildError::Interrupted)
		}
	};
	if status.success() {
		Ok(())
	} else {
		Err(BuildError::Command {
			command: absolute.display().to_string(),
			message: format!("exited with status {status}. Application output was withheld"),
		})
	}
}

struct BoundedByteTail {
	bytes: Vec<u8>,
	limit: usize,
	truncated: bool,
}

impl BoundedByteTail {
	fn new(limit: usize) -> Self {
		Self {
			bytes: Vec::new(),
			limit,
			truncated: false,
		}
	}

	fn push(&mut self, chunk: &[u8]) {
		if self.limit == 0 || chunk.is_empty() {
			return;
		}
		if chunk.len() >= self.limit {
			self.bytes.clear();
			self.bytes
				.extend_from_slice(&chunk[chunk.len() - self.limit..]);
			self.truncated = true;
			return;
		}
		let overflow = self
			.bytes
			.len()
			.saturating_add(chunk.len())
			.saturating_sub(self.limit);
		if overflow > 0 {
			self.bytes.drain(..overflow);
			self.truncated = true;
		}
		self.bytes.extend_from_slice(chunk);
	}

	fn into_cleaned_text(self) -> String {
		let mut start = 0;
		if self.truncated {
			while start < self.bytes.len() && (self.bytes[start] & 0b1100_0000) == 0b1000_0000 {
				start += 1;
			}
		}
		let decoded = String::from_utf8_lossy(&self.bytes[start..]);
		let stripped = strip_ansi_csi_sequences(&decoded);
		stripped.trim().to_owned()
	}
}

fn strip_ansi_csi_sequences(input: &str) -> String {
	let mut out = String::with_capacity(input.len());
	let bytes = input.as_bytes();
	let mut index = 0;
	while index < bytes.len() {
		if bytes[index] == 0x1B && index + 1 < bytes.len() && bytes[index + 1] == b'[' {
			index += 2;
			while index < bytes.len() && !(0x40..=0x7E).contains(&bytes[index]) {
				index += 1;
			}
			if index < bytes.len() {
				index += 1;
			}
			continue;
		}
		let ch = input[index..].chars().next().expect("valid UTF-8 boundary");
		out.push(ch);
		index += ch.len_utf8();
	}
	out
}

async fn tee_stderr_with_bounded_tail(
	mut stderr: tokio::process::ChildStderr,
) -> Result<String, std::io::Error> {
	let mut tail = BoundedByteTail::new(MAX_CAPTURED_DIAGNOSTIC_BYTES);
	let mut chunk = [0u8; 4096];
	loop {
		let read = stderr.read(&mut chunk).await?;
		if read == 0 {
			break;
		}
		let slice = &chunk[..read];
		let mut parent_stderr = std::io::stderr();
		let _ = parent_stderr.write_all(slice);
		let _ = parent_stderr.flush();
		tail.push(slice);
	}
	Ok(tail.into_cleaned_text())
}

/// Runs a command to completion inside a supervised process group and fails on non-zero exit.
pub(crate) async fn run_supervised_command(
	cmd: &[impl AsRef<OsStr>],
	cwd: &Path,
	env: &BTreeMap<String, String>,
	cancel: &CancellationToken,
) -> Result<(), BuildError> {
	match run_supervised_command_until_cancelled(cmd, cwd, env, cancel, terminate_child).await? {
		CommandOutcome::Completed(()) => Ok(()),
		CommandOutcome::Cancelled => Err(BuildError::Interrupted),
	}
}

/// Runs a command inside a supervised process group, terminating and reaping its
/// process group before returning if `cancel` is triggered.
pub(crate) async fn run_supervised_command_until_cancelled(
	cmd: &[impl AsRef<OsStr>],
	cwd: &Path,
	env: &BTreeMap<String, String>,
	cancel: &CancellationToken,
	terminate_fn: impl AsyncFnOnce(&ChildProcess) -> Result<(), ProcessError>,
) -> Result<CommandOutcome<()>, BuildError> {
	if cancel.is_cancelled() {
		return Ok(CommandOutcome::Cancelled);
	}
	let mut child = spawn_in_process_group(cmd, cwd, env, ProcessStreamCapture::PipeStderr)?;
	let Some(stderr) = child.take_stderr() else {
		terminate_fn(&child).await?;
		return Err(BuildError::Command {
			command: command_description(cmd),
			message: "missing captured stderr from supervised command".to_owned(),
		});
	};
	let finished = tokio::select! {
		biased;
		_ = cancel.cancelled() => None,
		outcome = async {
			let stderr_result = tee_stderr_with_bounded_tail(stderr).await;
			let status_result = child.wait_for_completion().await;
			(stderr_result, status_result)
		} => Some(outcome),
	};
	let Some((stderr_result, status_result)) = finished else {
		terminate_fn(&child).await?;
		return Ok(CommandOutcome::Cancelled);
	};
	let status = status_result?;
	let captured_stderr = stderr_result.map_err(|err| BuildError::Command {
		command: command_description(cmd),
		message: format!("failed to read command stderr: {err}"),
	})?;
	if !status.success() {
		let message = if captured_stderr.is_empty() {
			format!("exited with status {status}")
		} else {
			format!("exited with status {status}\n{captured_stderr}")
		};
		return Err(BuildError::Command {
			command: command_description(cmd),
			message,
		});
	}
	Ok(CommandOutcome::Completed(()))
}

/// Executes all configured [`CommandHook`] commands sequentially before bundling.
pub(crate) async fn run_pre_build_hooks(
	hooks: &[CommandHook],
	root_dir: &Path,
	cancel: &CancellationToken,
) -> Result<(), BuildError> {
	match run_pre_build_hooks_until_cancelled(hooks, root_dir, cancel, terminate_child).await? {
		CommandOutcome::Completed(()) => Ok(()),
		CommandOutcome::Cancelled => Err(BuildError::Interrupted),
	}
}

/// Executes all configured [`CommandHook`] commands sequentially, terminating and
/// reaping any active hook process group if `cancel` is triggered.
pub(crate) async fn run_pre_build_hooks_until_cancelled(
	hooks: &[CommandHook],
	root_dir: &Path,
	cancel: &CancellationToken,
	terminate_fn: impl AsyncFn(&ChildProcess) -> Result<(), ProcessError>,
) -> Result<CommandOutcome<()>, BuildError> {
	for hook in hooks {
		let cwd = hook.cwd.as_ref().map_or_else(
			|| root_dir.to_path_buf(),
			|dir| normalize_lexical_path(&root_dir.join(dir)),
		);
		if matches!(
			run_supervised_command_until_cancelled(
				&hook.cmd,
				&cwd,
				&hook.env,
				cancel,
				&terminate_fn
			)
			.await?,
			CommandOutcome::Cancelled
		) {
			return Ok(CommandOutcome::Cancelled);
		}
	}
	Ok(CommandOutcome::Completed(()))
}

/// The development supervisor retains this directory through the last server exit.
pub(crate) struct ServerExecutable {
	pub(crate) path: PathBuf,
	pub(crate) _output: tempfile::TempDir,
}

#[derive(serde::Deserialize)]
struct CargoDirectories {
	target_directory: PathBuf,
	build_directory: PathBuf,
}

#[derive(Clone, Copy)]
pub(crate) struct CargoProject<'a> {
	pub(crate) manifest_file: &'a Path,
	pub(crate) cargo_args: &'a [String],
	pub(crate) cwd: &'a Path,
}

/// Isolate the executable and depfile before Cargo starts. Copying the file
/// after Cargo exits would race another build that uses the same output path.
pub(crate) async fn cargo_build_binary(
	project: CargoProject<'_>,
	cargo_bin: &str,
	cancel: &CancellationToken,
) -> Result<CommandOutcome<ServerExecutable>, BuildError> {
	let CargoProject {
		manifest_file,
		cargo_args,
		cwd,
	} = project;
	if cancel.is_cancelled() {
		return Ok(CommandOutcome::Cancelled);
	}
	let mut cmd: Vec<OsString> = vec![
		"cargo".into(),
		"build".into(),
		"--manifest-path".into(),
		manifest_file.as_os_str().to_owned(),
		"--bin".into(),
		cargo_bin.into(),
		"--message-format=json-render-diagnostics".into(),
	];
	let mut target_dir = None;
	let mut args = cargo_args.iter();
	while let Some(arg) = args.next() {
		let value = if arg == CARGO_TARGET_DIR_ARG {
			Some(
				args.next()
					.ok_or_else(|| {
						BuildError::InvalidConfig(format!("{CARGO_TARGET_DIR_ARG} requires a path"))
					})?
					.as_str(),
			)
		} else {
			arg.strip_prefix(CARGO_TARGET_DIR_ARG)
				.and_then(|suffix| suffix.strip_prefix('='))
		};
		if let Some(path) = value {
			if path.is_empty() || target_dir.replace(path).is_some() {
				return Err(BuildError::InvalidConfig(format!(
					"expected one nonempty {CARGO_TARGET_DIR_ARG} path"
				)));
			}
		} else {
			cmd.push(arg.into());
		}
	}
	let CommandOutcome::Completed(directories) = cargo_metadata::<CargoDirectories>(
		project,
		cancel,
		MetadataQuery::Directories { target_dir },
	)
	.await?
	else {
		return Ok(CommandOutcome::Cancelled);
	};
	let parent = &directories.target_directory;
	fs::create_dir_all(parent).map_err(|err| BuildError::io(parent, err))?;
	let output = tempfile::Builder::new()
		.prefix(DEV_SERVER_OUTPUT_PREFIX)
		.tempdir_in(parent)
		.map_err(|err| BuildError::io(parent, err))?;
	cmd.extend([
		OsString::from(CARGO_TARGET_DIR_ARG),
		output.path().as_os_str().to_owned(),
	]);
	let build_env = BTreeMap::from([(
		CARGO_BUILD_DIR_ENV.to_owned(),
		directories.build_directory.into_os_string(),
	)]);

	let mut child = spawn_in_process_group(
		&cmd,
		cwd,
		&build_env,
		ProcessStreamCapture::PipeStdoutAndStderr,
	)?;
	let (Some(stdout), Some(stderr)) = (child.take_stdout(), child.take_stderr()) else {
		terminate_child(&child).await?;
		return Err(BuildError::Command {
			command: command_description(&cmd),
			message: "missing captured output from cargo build".to_owned(),
		});
	};

	#[derive(serde::Deserialize)]
	struct CargoJsonMessage {
		reason: String,
		#[serde(default)]
		target: Option<CargoArtifactTarget>,
		#[serde(default)]
		executable: Option<String>,
		#[serde(default)]
		message: Option<CargoCompilerDiagnostic>,
	}

	#[derive(serde::Deserialize)]
	struct CargoArtifactTarget {
		name: String,
	}

	#[derive(serde::Deserialize)]
	struct CargoCompilerDiagnostic {
		level: String,
		#[serde(default)]
		rendered: Option<String>,
	}

	let finished = tokio::select! {
		biased;
		_ = cancel.cancelled() => None,
		outcome = async {
			let read_stdout = async {
				let mut executable: Option<PathBuf> = None;
				let mut compiler_errors = BoundedByteTail::new(MAX_CAPTURED_DIAGNOSTIC_BYTES);
				let mut lines = BufReader::new(stdout).lines();
				while let Some(line) = lines.next_line().await? {
					let Ok(msg) = serde_json::from_str::<CargoJsonMessage>(&line) else {
						continue;
					};
					if msg.reason == "compiler-artifact" {
						if msg.target.as_ref().map(|target| target.name.as_str()) == Some(cargo_bin)
							&& let Some(exe) = msg.executable
						{
							executable = Some(PathBuf::from(exe));
						}
					} else if msg.reason == "compiler-message"
						&& let Some(diagnostic) = msg.message
						&& diagnostic.level == "error"
						&& let Some(rendered) = diagnostic.rendered
					{
						compiler_errors.push(rendered.as_bytes());
					}
				}
				Ok::<_, std::io::Error>((executable, compiler_errors.into_cleaned_text()))
			};
			let (stdout_result, stderr_result) =
				tokio::join!(read_stdout, tee_stderr_with_bounded_tail(stderr));
			let status_result = child.wait_for_completion().await;
			(stdout_result, stderr_result, status_result)
		} => Some(outcome),
	};
	let Some((stdout_result, stderr_result, status_result)) = finished else {
		terminate_child(&child).await?;
		return Ok(CommandOutcome::Cancelled);
	};
	let status = status_result?;

	let (executable, compiler_errors) = stdout_result.map_err(|err| BuildError::Command {
		command: command_description(&cmd),
		message: format!("failed to read cargo build output: {err}"),
	})?;
	let captured_stderr = stderr_result.map_err(|err| BuildError::Command {
		command: command_description(&cmd),
		message: format!("failed to read cargo build stderr: {err}"),
	})?;

	if !status.success() {
		let diagnostics = if !compiler_errors.is_empty() {
			compiler_errors
		} else {
			captured_stderr
		};
		let message = if diagnostics.is_empty() {
			format!("cargo build exited with status {status}")
		} else {
			format!("cargo build exited with status {status}\n{diagnostics}")
		};
		return Err(BuildError::Command {
			command: command_description(&cmd),
			message,
		});
	}

	executable
		.filter(|path| path.starts_with(output.path()))
		.map(|path| {
			CommandOutcome::Completed(ServerExecutable {
				path,
				_output: output,
			})
		})
		.ok_or_else(|| BuildError::Command {
			command: command_description(&cmd),
			message: format!("cargo build did not produce an executable for bin {cargo_bin:?}"),
		})
}

/// Reads Cargo's Makefile-syntax `.d` depfile beside `executable` plus the
/// Cargo manifest and lockfile so that `dev` rebuilds whenever any tracked Rust input changes.
pub(crate) fn read_server_source_files(
	executable: &ServerExecutable,
	manifest_file: &Path,
) -> Result<BTreeSet<PathBuf>, BuildError> {
	let executable = &executable.path;
	let stem = executable
		.file_stem()
		.and_then(|s| s.to_str())
		.ok_or_else(|| {
			BuildError::Dev(format!(
				"compiled executable path has no file stem: {}",
				executable.display()
			))
		})?;
	let dep_file = executable.with_file_name(format!("{stem}.d"));
	let text = fs::read_to_string(&dep_file).map_err(|err| {
		BuildError::Dev(format!(
			"could not read Cargo dependency file {}: {err}",
			dep_file.display()
		))
	})?;
	let prerequisites = parse_depfile(&text).ok_or_else(|| {
		BuildError::Dev(format!(
			"Cargo dependency file {} contains no dependency rule",
			dep_file.display()
		))
	})?;

	let mut files = BTreeSet::new();
	for path_str in prerequisites {
		let path = PathBuf::from(path_str);
		if path.exists() {
			files.insert(path);
		}
	}
	if manifest_file.exists() {
		files.insert(manifest_file.to_path_buf());
	}
	// Walk upward from manifest_file to find the workspace Cargo.toml / Cargo.lock if present.
	collect_ancestor_cargo_manifests(manifest_file, &mut files);
	Ok(files)
}

fn collect_ancestor_cargo_manifests(manifest_file: &Path, out: &mut BTreeSet<PathBuf>) {
	let mut cursor = manifest_file.parent();
	while let Some(dir) = cursor {
		let lock = dir.join("Cargo.lock");
		let toml = dir.join("Cargo.toml");
		if lock.is_file() {
			out.insert(lock);
			if toml.is_file() {
				out.insert(toml);
			}
			break;
		}
		cursor = dir.parent();
	}
}

/// Discovers local Cargo package directories (including path dependencies outside
/// the application directory) and workspace manifests so that `vorma dev` can watch
/// server inputs and recover when the initial `cargo build` fails before a `.d`
/// depfile exists.
pub(crate) async fn discover_fallback_server_watch_roots(
	project: CargoProject<'_>,
	cancel: &CancellationToken,
) -> Result<CommandOutcome<BTreeSet<PathBuf>>, BuildError> {
	let manifest_file = project.manifest_file;
	if cancel.is_cancelled() {
		return Ok(CommandOutcome::Cancelled);
	}
	let mut roots = BTreeSet::new();
	if let Some(parent) = manifest_file.parent() {
		roots.insert(parent.to_path_buf());
	}
	roots.insert(manifest_file.to_path_buf());
	collect_ancestor_cargo_manifests(manifest_file, &mut roots);

	match read_cargo_metadata_local_roots(project, cancel).await? {
		CommandOutcome::Cancelled => return Ok(CommandOutcome::Cancelled),
		CommandOutcome::Completed(Some(discovered)) => roots.extend(discovered),
		CommandOutcome::Completed(None) => {}
	}
	Ok(CommandOutcome::Completed(roots))
}

enum MetadataQuery<'a> {
	Directories { target_dir: Option<&'a str> },
	WatchRoots,
}

async fn cargo_metadata<T: serde::de::DeserializeOwned>(
	project: CargoProject<'_>,
	cancel: &CancellationToken,
	query: MetadataQuery<'_>,
) -> Result<CommandOutcome<T>, BuildError> {
	let CargoProject {
		manifest_file,
		cargo_args,
		cwd,
	} = project;
	if cancel.is_cancelled() {
		return Ok(CommandOutcome::Cancelled);
	}
	let mut args = vec![
		"metadata".into(),
		"--format-version=1".into(),
		"--manifest-path".into(),
		manifest_file.as_os_str().to_os_string(),
	];
	let mut env = BTreeMap::new();
	let stderr = match query {
		MetadataQuery::Directories { target_dir } => {
			args.push("--no-deps".into());
			if let Some(path) = target_dir {
				env.insert(CARGO_TARGET_DIR_ENV.into(), path.into());
			}
			Stdio::inherit()
		}
		MetadataQuery::WatchRoots => Stdio::null(),
	};
	let mut flags = cargo_args.iter();
	while let Some(flag) = flags.next() {
		if matches!(flag.as_str(), "--offline" | "--frozen" | "--locked")
			|| flag.starts_with("--config=")
		{
			args.push(flag.into());
		} else if flag == "--config" {
			args.push(flag.into());
			if let Some(value) = flags.next() {
				args.push(value.into());
			}
		}
	}
	let mut child = ChildProcess::spawn(
		&ProcessCmd {
			program: "cargo".into(),
			args,
			current_dir: Some(cwd.to_owned()),
			environment: ProcessEnvironment::Inherit {
				remove: Vec::new(),
				set: env,
			},
		},
		ChildProcessStdio {
			stdin: Stdio::null(),
			stdout: Stdio::piped(),
			stderr,
		},
		ChildProcessOptions {
			termination_scope: TerminationScope::ProcessGroup,
			termination: TerminationOptions {
				grace_period: SHUTDOWN_GRACE_PERIOD,
				reap_timeout: SHUTDOWN_GRACE_PERIOD,
			},
		},
	)?;

	let Some(mut stdout) = child.take_stdout() else {
		terminate_child(&child).await?;
		return Err(BuildError::Dev(
			"cargo metadata did not provide stdout".into(),
		));
	};
	let finished = tokio::select! {
		biased;
		_ = cancel.cancelled() => None,
		outcome = async {
			let mut raw = String::new();
			let read_ok = stdout.read_to_string(&mut raw).await.is_ok();
			let status = child.wait_for_completion().await;
			(raw, read_ok, status)
		} => Some(outcome),
	};
	let Some((raw, read_ok, status)) = finished else {
		terminate_child(&child).await?;
		return Ok(CommandOutcome::Cancelled);
	};
	let status = status?;
	if !read_ok || !status.success() {
		return Err(BuildError::Dev(format!(
			"could not read cargo metadata ({status})"
		)));
	}
	serde_json::from_str(&raw)
		.map(CommandOutcome::Completed)
		.map_err(|err| BuildError::Dev(format!("invalid cargo metadata: {err}")))
}

async fn read_cargo_metadata_local_roots(
	project: CargoProject<'_>,
	cancel: &CancellationToken,
) -> Result<CommandOutcome<Option<BTreeSet<PathBuf>>>, BuildError> {
	#[derive(serde::Deserialize)]
	struct CargoMetadataDoc {
		workspace_members: Vec<String>,
		workspace_root: PathBuf,
		packages: Vec<CargoMetadataPackage>,
		resolve: CargoMetadataResolve,
	}

	#[derive(serde::Deserialize)]
	struct CargoMetadataPackage {
		id: String,
		manifest_path: PathBuf,
		source: Option<String>,
	}

	#[derive(serde::Deserialize)]
	struct CargoMetadataResolve {
		root: Option<String>,
		nodes: Vec<CargoMetadataNode>,
	}

	#[derive(serde::Deserialize)]
	struct CargoMetadataNode {
		id: String,
		deps: Vec<CargoMetadataDep>,
	}

	#[derive(serde::Deserialize)]
	struct CargoMetadataDep {
		pkg: String,
		dep_kinds: Vec<CargoMetadataDepKind>,
	}

	#[derive(serde::Deserialize)]
	struct CargoMetadataDepKind {
		kind: Option<String>,
	}

	let doc = match cargo_metadata::<CargoMetadataDoc>(project, cancel, MetadataQuery::WatchRoots)
		.await
	{
		Ok(CommandOutcome::Completed(doc)) => doc,
		Ok(CommandOutcome::Cancelled) => return Ok(CommandOutcome::Cancelled),
		Err(err @ BuildError::Dev(_)) => {
			// A broken manifest must remain editable while discovery is unavailable.
			eprintln!("[vorma dev] cannot discover package watch roots: {err}");
			return Ok(CommandOutcome::Completed(None));
		}
		Err(err) => return Err(err),
	};
	let mut roots = BTreeSet::new();
	let workspace_toml = doc.workspace_root.join("Cargo.toml");
	if workspace_toml.exists() {
		roots.insert(workspace_toml);
	}
	let workspace_lock = doc.workspace_root.join("Cargo.lock");
	if workspace_lock.exists() {
		roots.insert(workspace_lock);
	}

	{
		let nodes: BTreeMap<&str, &CargoMetadataNode> = doc
			.resolve
			.nodes
			.iter()
			.map(|node| (node.id.as_str(), node))
			.collect();
		let mut reached = BTreeSet::new();
		let mut stack: Vec<&str> = match &doc.resolve.root {
			Some(root_id) => vec![root_id.as_str()],
			None => doc.workspace_members.iter().map(String::as_str).collect(),
		};
		while let Some(id) = stack.pop() {
			if !reached.insert(id) {
				continue;
			}
			if let Some(node) = nodes.get(id) {
				for dep in &node.deps {
					if dep
						.dep_kinds
						.iter()
						.any(|kind| kind.kind.as_deref() != Some("dev"))
					{
						stack.push(dep.pkg.as_str());
					}
				}
			}
		}
		for pkg in &doc.packages {
			if pkg.source.is_none()
				&& reached.contains(pkg.id.as_str())
				&& let Some(dir) = pkg.manifest_path.parent()
			{
				roots.insert(dir.to_path_buf());
			}
		}
	}

	Ok(CommandOutcome::Completed(Some(roots)))
}

fn find_rule_separator(rule: &str) -> Option<usize> {
	let bytes = rule.as_bytes();
	for (index, &byte) in bytes.iter().enumerate() {
		if byte != b':' {
			continue;
		}
		let preceding_backslashes = bytes[..index]
			.iter()
			.rev()
			.take_while(|&&b| b == b'\\')
			.count();
		let at_end_or_before_whitespace =
			index + 1 == bytes.len() || bytes[index + 1].is_ascii_whitespace();
		if preceding_backslashes % 2 == 0 && at_end_or_before_whitespace {
			return Some(index);
		}
	}
	None
}

fn parse_depfile(text: &str) -> Option<Vec<String>> {
	let unfolded = text.replace("\\\r\n", " ").replace("\\\n", " ");
	let mut found_rule = false;
	let mut files = Vec::new();
	for rule in unfolded
		.lines()
		.map(str::trim)
		.filter(|line| !line.is_empty() && !line.starts_with('#'))
	{
		let Some(colon) = find_rule_separator(rule) else {
			continue;
		};
		found_rule = true;
		let prereqs = &rule[colon + 1..];
		let mut current = String::new();
		let mut chars = prereqs.chars().peekable();
		while let Some(ch) = chars.next() {
			if ch == '\\'
				&& let Some(&next @ (' ' | '#' | '\\')) = chars.peek()
			{
				current.push(next);
				chars.next();
			} else if ch == ' ' || ch == '\t' {
				if !current.is_empty() {
					files.push(std::mem::take(&mut current));
				}
			} else {
				current.push(ch);
			}
		}
		if !current.is_empty() {
			files.push(current);
		}
	}
	found_rule.then_some(files)
}
