//! Development orchestrator: Cargo server supervision, fast Rolldown rebuilds,
//! portable file watching, and loopback SSE live updates.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod browser;
mod watch;
use watch::{DevWatcher, WatchSets};

use primitives_rs::processes::child_processes::{
	ChildProcess, LoopbackHttpProbe, ReadinessError, ReadinessOptions, wait_for_readiness,
};
use primitives_rs::processes::shutdown_signals::{
	ShutdownEvent, ShutdownSignal, ShutdownSignalListener,
};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use crate::build::{BuildPassInput, BuildPassOutput, DevMetadataReuse, run_build_into_dir};
use crate::config::{
	DevAction, DevConfig, DevOnChangeRule, ResolvedLayout, VormaBuildConfig, resolve_path,
};
use crate::contract::{
	CLIENT_BUILD_ID_HEADER_NAME, CSS_FILE_SUFFIX, CSS_MODULE_FILE_SUFFIX, DEFAULT_DEV_PORT,
	DEV_DIST_DIR_ENV_VAR, DEV_EVENTS_PATH, DEV_LOCK_FILE_NAME, DEV_READINESS_PATH,
	DEV_READY_STDOUT_PREFIX, DEV_SERVER_PORT_ENV_VAR, DevCspMetadata, RuntimeMode,
};
use crate::css::bundle_critical_css;
use crate::declaration_contract::{
	DeclarationContractFile, parse_contract_json, read_contract_via_command,
};
use crate::error::BuildError;
use crate::metadata::{DevMetadataExtras, ServerBuildMetadata, write_metadata_atomically};
use crate::process::{
	cargo_build_binary, discover_fallback_server_watch_roots, read_server_source_files,
	run_pre_build_hooks, spawn_in_process_group,
};
use crate::publication::lock_output;

const WATCH_CSS_QUIET_WINDOW: Duration = Duration::from_millis(20);
const WATCH_REBUILD_QUIET_WINDOW: Duration = Duration::from_millis(150);
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(40);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_SSE_REQUEST_HEADER_BYTES: usize = 4096;

/// Explicit lifecycle state machine for the supervised Rust application server.
enum DevProcessState {
	/// No application server process is running.
	Idle,
	/// Application server is running and answered `/.vorma/healthz` with HTTP 200.
	Ready { child: ChildProcess },
}

impl DevProcessState {
	async fn stop(&mut self) -> Result<(), BuildError> {
		if let Self::Ready { child } = std::mem::replace(self, Self::Idle) {
			child
				.terminate()
				.await
				.map_err(|err| BuildError::Dev(err.to_string()))?;
		}
		Ok(())
	}
}

/// Explicit lifecycle state of the compiled Rust server binary and its contract.
enum ServerBuildState {
	/// No server build has succeeded yet; watch fallback local Cargo roots until a `.d` depfile exists.
	Unbuilt { fallback_roots: BTreeSet<PathBuf> },
	/// Server binary compiled, `.d` sources parsed, and declaration contract exported.
	/// `recovery_roots` is empty while the server build is healthy and holds local Cargo
	/// fallback roots when a later rebuild fails (for example after adding a new module or
	/// path dependency in `Cargo.toml` before Cargo writes an updated `.d` depfile).
	Built {
		executable: PathBuf,
		server_sources: BTreeSet<PathBuf>,
		contract: Box<DeclarationContractFile>,
		recovery_roots: BTreeSet<PathBuf>,
	},
}

/// Explicit lifecycle state of the development client bundle.
enum ClientBuildState {
	/// No client build has succeeded yet.
	Unbuilt,
	/// At least one client build pass has succeeded.
	Built(Box<BuildPassOutput>),
}

/// Explicit lifecycle state of the announced development server TCP port.
#[derive(Clone, Copy)]
enum AnnouncedPort {
	/// Waiting for the first healthy server start before announcing `Vorma development: <url>`.
	Unannounced { preferred: u16 },
	/// Initial URL has been announced; subsequent restarts keep the same port.
	Announced { port: u16 },
}

enum PipelineOutcome {
	Completed {
		css_link_replacements: Option<Vec<(String, String)>>,
		client_rebuilt: bool,
		just_announced: bool,
	},
	Failed,
	Cancelled,
}

static EMPTY_PATH_SET: BTreeSet<PathBuf> = BTreeSet::new();

fn current_watch_sets<'a>(
	server_state: &'a ServerBuildState,
	client_state: &'a ClientBuildState,
) -> WatchSets<'a> {
	let (server_sources, fallback_server_roots) = match server_state {
		ServerBuildState::Unbuilt { fallback_roots } => (&EMPTY_PATH_SET, fallback_roots),
		ServerBuildState::Built {
			server_sources,
			recovery_roots,
			..
		} => (server_sources, recovery_roots),
	};
	let (client_watched, critical_css_sources) = match client_state {
		ClientBuildState::Unbuilt => (&EMPTY_PATH_SET, &EMPTY_PATH_SET),
		ClientBuildState::Built(pass) => (&pass.watched_files, &pass.critical_css_sources),
	};
	WatchSets {
		server_sources,
		fallback_server_roots,
		client_watched,
		critical_css_sources,
	}
}

/// Messages broadcast over Server-Sent Events (SSE) to connected development browsers.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum DevEvent {
	Rebuilding,
	Reload,
	Revalidate,
	Css,
	CssLinks { replacements: Vec<(String, String)> },
	Error { msg: String },
	Ready,
}

#[cfg(unix)]
const DEV_SHUTDOWN_SIGNALS: &[ShutdownSignal] = &[
	ShutdownSignal::Interrupt,
	ShutdownSignal::Terminate,
	ShutdownSignal::Hangup,
];
#[cfg(not(unix))]
const DEV_SHUTDOWN_SIGNALS: &[ShutdownSignal] = &[ShutdownSignal::Interrupt];

/// Runs the Vorma development loop until `Ctrl+C` (SIGINT), SIGTERM, or SIGHUP.
///
/// Compiles and supervises the Rust application server, bundles client modules
/// into `<dist_dir>/dev` without minification, serves a loopback SSE live
/// update stream, and watches client files, static public assets, Cargo
/// dependency files, pre-build hooks, and custom `dev.on_change` rules.
///
/// If an initial hook, Cargo compile, contract export, client build, or server
/// startup fails, the watch loop stays active and recovers once the developer
/// saves a fix.
pub async fn dev(config: &VormaBuildConfig) -> Result<(), BuildError> {
	let dev_cfg = config.dev.as_ref().ok_or_else(|| {
		BuildError::InvalidConfig("dev configuration is required to run vorma dev".to_owned())
	})?;
	let layout = config.resolve_layout(RuntimeMode::Dev)?;
	fs::create_dir_all(&layout.dist_dir).map_err(|err| BuildError::io(&layout.dist_dir, err))?;

	let _lock = lock_output(&layout.dist_dir, DEV_LOCK_FILE_NAME)?;
	fs::create_dir_all(&layout.public_dir)
		.map_err(|err| BuildError::io(&layout.public_dir, err))?;

	let shutdown_token = CancellationToken::new();
	let _shutdown_watcher = match ShutdownSignalListener::new(DEV_SHUTDOWN_SIGNALS) {
		Ok(mut listener) => {
			let token = shutdown_token.clone();
			Some(AbortOnDropHandle::new(tokio::spawn(async move {
				if matches!(listener.recv(&token).await, Ok(ShutdownEvent::Signal(_))) {
					token.cancel();
				}
			})))
		}
		Err(err) => {
			eprintln!("[vorma dev] warning: could not register shutdown signal handlers: {err}");
			None
		}
	};

	let app_port = Arc::new(AtomicU16::new(0));
	let (events_origin, event_tx, _sse_task) =
		start_dev_events_server(Arc::clone(&app_port)).await?;
	let dev_extras = build_dev_metadata_extras(&events_origin);

	let manifest_file = resolve_path(&layout.root_dir, &dev_cfg.server.cargo_manifest_file);
	let initial_fallback_roots = discover_fallback_server_watch_roots(
		&manifest_file,
		&dev_cfg.server.cargo_args,
		&layout.root_dir,
	)
	.await;
	let mut server_state = ServerBuildState::Unbuilt {
		fallback_roots: initial_fallback_roots,
	};
	let mut client_state = ClientBuildState::Unbuilt;
	let mut critical_css_failed = false;
	let mut announced_port = AnnouncedPort::Unannounced {
		preferred: dev_cfg.server.preferred_port,
	};
	let mut process_state = DevProcessState::Idle;

	let mut watcher = DevWatcher::new()?;
	let mut snapshot = watcher.snapshot(
		config,
		&layout,
		&current_watch_sets(&server_state, &client_state),
	)?;

	let mut pending = BTreeSet::from([
		DevBuildStep::BuildServer,
		DevBuildStep::BuildClient,
		DevBuildStep::RestartServer,
	]);
	if !config.pre_build_hooks.is_empty() {
		pending.insert(DevBuildStep::RunHooks);
	}

	let initial_outcome = execute_pending_steps(ExecuteStepsInput {
		config,
		dev_cfg,
		layout: &layout,
		manifest_file: &manifest_file,
		dev_extras: &dev_extras,
		app_port: &app_port,
		shutdown_token: &shutdown_token,
		event_tx: &event_tx,
		preserve_plain_css_build_id: false,
		watcher: &mut watcher,
		snapshot: &mut snapshot,
		pending: &mut pending,
		server_state: &mut server_state,
		client_state: &mut client_state,
		announced_port: &mut announced_port,
		process_state: &mut process_state,
	})
	.await?;

	let result = match initial_outcome {
		PipelineOutcome::Cancelled => Ok(()),
		PipelineOutcome::Completed { .. } | PipelineOutcome::Failed => {
			if matches!(initial_outcome, PipelineOutcome::Completed { .. }) {
				let _ = event_tx.send(DevEvent::Ready);
			}
			let mut debounce = WatchDebounceState::Idle;
			loop {
				let classification = match wait_for_next_dev_event(WaitForChangeInput {
					watcher: &mut watcher,
					snapshot: &mut snapshot,
					debounce: &mut debounce,
					config,
					dev_cfg,
					layout: &layout,
					server_state: &server_state,
					client_state: &client_state,
					process_state: &process_state,
					pending: &pending,
					critical_css_failed,
					shutdown_token: &shutdown_token,
				})
				.await?
				{
					DevWatchOutcome::Shutdown => break Ok(()),
					DevWatchOutcome::ServerExited(status) => {
						let msg = format!("development server exited unexpectedly ({status})");
						eprintln!("[vorma dev] {msg}");
						let _ = event_tx.send(DevEvent::Error { msg });
						process_state = DevProcessState::Idle;
						pending.insert(DevBuildStep::RestartServer);
						continue;
					}
					DevWatchOutcome::ChangesReady(classification) => classification,
				};

				// Fast path: only `critical.css` or its `@import`ed stylesheets changed.
				if classification.only_critical_css()
					&& pending.is_empty()
					&& matches!(process_state, DevProcessState::Ready { .. })
					&& let ClientBuildState::Built(build_pass) = &mut client_state
				{
					match rebuild_critical_css_only(&layout, &mut build_pass.metadata) {
						Ok(sources) => {
							critical_css_failed = false;
							build_pass.critical_css_sources = sources;
							watcher.reconcile_post_build(
								&mut snapshot,
								config,
								&layout,
								&current_watch_sets(&server_state, &client_state),
							)?;
							let _ = event_tx.send(DevEvent::Css);
						}
						Err(err) => {
							critical_css_failed = true;
							eprintln!("[vorma dev] critical CSS rebuild failed: {err}");
							let _ = event_tx.send(DevEvent::Error {
								msg: err.to_string(),
							});
						}
					}
					continue;
				}

				// Fast path: only `on_change` requested client data revalidation.
				if classification.only_revalidate()
					&& pending.is_empty()
					&& matches!(process_state, DevProcessState::Ready { .. })
				{
					let _ = event_tx.send(DevEvent::Revalidate);
					continue;
				}

				let recovering = !pending.is_empty();
				let plain_css_hot_swap = classification.only_plain_css()
					&& !recovering
					&& matches!(process_state, DevProcessState::Ready { .. })
					&& matches!(client_state, ClientBuildState::Built(_));
				if !plain_css_hot_swap {
					let _ = event_tx.send(DevEvent::Rebuilding);
				}

				if classification.run_hooks {
					pending.insert(DevBuildStep::RunHooks);
				}
				if classification.rebuild_server {
					pending.insert(DevBuildStep::BuildServer);
					pending.insert(DevBuildStep::RestartServer);
				}
				if classification.restart_server {
					pending.insert(DevBuildStep::RestartServer);
				}
				if classification.needs_client_build() {
					pending.insert(DevBuildStep::BuildClient);
				}

				match execute_pending_steps(ExecuteStepsInput {
					config,
					dev_cfg,
					layout: &layout,
					manifest_file: &manifest_file,
					dev_extras: &dev_extras,
					app_port: &app_port,
					shutdown_token: &shutdown_token,
					event_tx: &event_tx,
					preserve_plain_css_build_id: plain_css_hot_swap,
					watcher: &mut watcher,
					snapshot: &mut snapshot,
					pending: &mut pending,
					server_state: &mut server_state,
					client_state: &mut client_state,
					announced_port: &mut announced_port,
					process_state: &mut process_state,
				})
				.await?
				{
					PipelineOutcome::Cancelled => break Ok(()),
					PipelineOutcome::Failed => continue,
					PipelineOutcome::Completed {
						css_link_replacements,
						client_rebuilt,
						just_announced,
					} => {
						if client_rebuilt {
							critical_css_failed = false;
						}
						let event = if just_announced {
							DevEvent::Ready
						} else {
							select_post_build_dev_event(
								recovering,
								&classification,
								css_link_replacements,
							)
						};
						let _ = event_tx.send(event);
					}
				}
			}
		}
	};

	process_state.stop().await?;
	result
}

struct ExecuteStepsInput<'a> {
	config: &'a VormaBuildConfig,
	dev_cfg: &'a DevConfig,
	layout: &'a ResolvedLayout,
	manifest_file: &'a Path,
	dev_extras: &'a DevMetadataExtras,
	app_port: &'a AtomicU16,
	shutdown_token: &'a CancellationToken,
	event_tx: &'a broadcast::Sender<DevEvent>,
	preserve_plain_css_build_id: bool,
	watcher: &'a mut DevWatcher,
	snapshot: &'a mut BTreeMap<PathBuf, watch::FileStamp>,
	pending: &'a mut BTreeSet<DevBuildStep>,
	server_state: &'a mut ServerBuildState,
	client_state: &'a mut ClientBuildState,
	announced_port: &'a mut AnnouncedPort,
	process_state: &'a mut DevProcessState,
}

async fn execute_pending_steps(
	input: ExecuteStepsInput<'_>,
) -> Result<PipelineOutcome, BuildError> {
	let ExecuteStepsInput {
		config,
		dev_cfg,
		layout,
		manifest_file,
		dev_extras,
		app_port,
		shutdown_token,
		event_tx,
		preserve_plain_css_build_id,
		watcher,
		snapshot,
		pending,
		server_state,
		client_state,
		announced_port,
		process_state,
	} = input;

	if shutdown_token.is_cancelled() {
		return Ok(PipelineOutcome::Cancelled);
	}

	if pending.contains(&DevBuildStep::RunHooks) {
		if let Err(err) = run_pre_build_hooks(&config.pre_build_hooks, &layout.root_dir).await {
			eprintln!("[vorma dev] pre-build hook failed: {err}");
			let _ = event_tx.send(DevEvent::Error {
				msg: err.to_string(),
			});
			return Ok(PipelineOutcome::Failed);
		}
		// Absorb files written by pre-build hooks before bundling so hook outputs
		// do not retrigger another rebuild or infinite loop, while keeping pre-hook
		// server source stamps whenever the server is not being rebuilt in this pass.
		let mut post_hook_snapshot = watcher.snapshot(
			config,
			layout,
			&current_watch_sets(server_state, client_state),
		)?;
		if !pending.contains(&DevBuildStep::BuildServer)
			&& let ServerBuildState::Built { server_sources, .. } = server_state
		{
			for source in server_sources.iter() {
				if let Some(previous_stamp) = snapshot.get(source) {
					post_hook_snapshot.insert(source.clone(), previous_stamp.clone());
				} else {
					post_hook_snapshot.remove(source);
				}
			}
		}
		*snapshot = post_hook_snapshot;
		pending.remove(&DevBuildStep::RunHooks);
	}

	if shutdown_token.is_cancelled() {
		return Ok(PipelineOutcome::Cancelled);
	}

	if pending.contains(&DevBuildStep::BuildServer) {
		match cargo_build_binary(
			manifest_file,
			&dev_cfg.server.cargo_bin,
			&dev_cfg.server.cargo_args,
			&layout.root_dir,
		)
		.await
		{
			Ok(new_exe) => {
				let new_sources = match read_server_source_files(&new_exe, manifest_file) {
					Ok(sources) => sources,
					Err(err) => {
						eprintln!("[vorma dev] could not read server build inputs: {err}");
						let _ = event_tx.send(DevEvent::Error {
							msg: err.to_string(),
						});
						return Ok(PipelineOutcome::Failed);
					}
				};
				match read_contract_from_executable(
					&new_exe,
					&dev_cfg.server.export_contract_args,
					&layout.root_dir,
					&dev_cfg.server.env,
				)
				.await
				{
					Ok(new_contract) => {
						let declarations_changed = match client_state {
							ClientBuildState::Unbuilt => true,
							ClientBuildState::Built(pass) => {
								new_contract.declarations_hash != pass.metadata.declarations_hash
							}
						};
						if declarations_changed {
							pending.insert(DevBuildStep::BuildClient);
						}
						*server_state = ServerBuildState::Built {
							executable: new_exe,
							server_sources: new_sources,
							contract: Box::new(new_contract),
							recovery_roots: BTreeSet::new(),
						};
						pending.remove(&DevBuildStep::BuildServer);
					}
					Err(err) => {
						eprintln!("[vorma dev] contract read failed: {err}");
						let _ = event_tx.send(DevEvent::Error {
							msg: err.to_string(),
						});
						refresh_server_recovery_roots(RefreshRecoveryRootsInput {
							server_state,
							client_state,
							manifest_file,
							config,
							dev_cfg,
							layout,
							watcher,
							snapshot,
						})
						.await?;
						return Ok(PipelineOutcome::Failed);
					}
				}
			}
			Err(err) => {
				eprintln!("[vorma dev] cargo build failed: {err}");
				let _ = event_tx.send(DevEvent::Error {
					msg: err.to_string(),
				});
				refresh_server_recovery_roots(RefreshRecoveryRootsInput {
					server_state,
					client_state,
					manifest_file,
					config,
					dev_cfg,
					layout,
					watcher,
					snapshot,
				})
				.await?;
				return Ok(PipelineOutcome::Failed);
			}
		}
	}

	if shutdown_token.is_cancelled() {
		return Ok(PipelineOutcome::Cancelled);
	}

	let mut css_link_replacements: Option<Vec<(String, String)>> = None;
	let mut client_rebuilt = false;
	if pending.contains(&DevBuildStep::BuildClient) {
		let ServerBuildState::Built { contract, .. } = server_state else {
			return Ok(PipelineOutcome::Failed);
		};
		let metadata_reuse = match (&*client_state, preserve_plain_css_build_id) {
			(ClientBuildState::Built(pass), true) => {
				DevMetadataReuse::PreserveIfPlainCssOnly(&pass.metadata)
			}
			_ => DevMetadataReuse::NewBuildId,
		};
		match run_build_into_dir(BuildPassInput {
			config,
			layout,
			contract,
			mode: RuntimeMode::Dev,
			target_build_dir: &layout.build_dir,
			dev_extras: dev_extras.clone(),
			metadata_reuse,
			started: Instant::now(),
		})
		.await
		{
			Ok(mut new_pass) => {
				eprintln!(
					"[vorma dev] rebuilt client ({}, {} ms)",
					new_pass.summary.client_build_id, new_pass.summary.duration_millis
				);
				css_link_replacements = new_pass.css_link_replacements.take();
				client_rebuilt = true;
				*client_state = ClientBuildState::Built(Box::new(new_pass));
				pending.remove(&DevBuildStep::BuildClient);
			}
			Err(err) => {
				eprintln!("[vorma dev] client rebuild failed: {err}");
				let _ = event_tx.send(DevEvent::Error {
					msg: err.to_string(),
				});
				watcher.reconcile_post_build(
					snapshot,
					config,
					layout,
					&current_watch_sets(server_state, client_state),
				)?;
				return Ok(PipelineOutcome::Failed);
			}
		}
	}

	if shutdown_token.is_cancelled() {
		return Ok(PipelineOutcome::Cancelled);
	}

	let mut just_announced = false;
	if pending.contains(&DevBuildStep::RestartServer) {
		let (ServerBuildState::Built { executable, .. }, ClientBuildState::Built(build_pass)) =
			(&*server_state, &*client_state)
		else {
			return Ok(PipelineOutcome::Failed);
		};
		let selection = match *announced_port {
			AnnouncedPort::Unannounced { preferred } => ServerPort::Preferred(preferred),
			AnnouncedPort::Announced { port } => ServerPort::Fixed(port),
		};
		match start_and_await_server(
			process_state,
			StartServerInput {
				executable,
				dev_cfg,
				layout,
				selection,
				app_port,
				expected_build: &build_pass.metadata.client_build_id,
				cancel: shutdown_token,
			},
		)
		.await
		{
			Ok(port) => {
				pending.remove(&DevBuildStep::RestartServer);
				if matches!(*announced_port, AnnouncedPort::Unannounced { .. }) {
					*announced_port = AnnouncedPort::Announced { port };
					just_announced = true;
					println!("{DEV_READY_STDOUT_PREFIX}http://127.0.0.1:{port}");
					eprintln!(
						"[vorma dev] ready at http://127.0.0.1:{port} (build {}, {} views, {} ms)",
						build_pass.summary.client_build_id,
						build_pass.summary.view_count,
						build_pass.summary.duration_millis,
					);
				} else {
					eprintln!("[vorma dev] server restarted on http://127.0.0.1:{port}");
				}
			}
			Err(err) => {
				if shutdown_token.is_cancelled() {
					return Ok(PipelineOutcome::Cancelled);
				}
				eprintln!("[vorma dev] server startup failed: {err}");
				let _ = event_tx.send(DevEvent::Error {
					msg: err.to_string(),
				});
				watcher.reconcile_post_build(
					snapshot,
					config,
					layout,
					&current_watch_sets(server_state, client_state),
				)?;
				return Ok(PipelineOutcome::Failed);
			}
		}
	}

	// Reconcile changed dependency lists without consuming edits made during the build.
	watcher.reconcile_post_build(
		snapshot,
		config,
		layout,
		&current_watch_sets(server_state, client_state),
	)?;

	Ok(PipelineOutcome::Completed {
		css_link_replacements,
		client_rebuilt,
		just_announced,
	})
}

struct RefreshRecoveryRootsInput<'a> {
	server_state: &'a mut ServerBuildState,
	client_state: &'a ClientBuildState,
	manifest_file: &'a Path,
	config: &'a VormaBuildConfig,
	dev_cfg: &'a DevConfig,
	layout: &'a ResolvedLayout,
	watcher: &'a mut DevWatcher,
	snapshot: &'a mut BTreeMap<PathBuf, watch::FileStamp>,
}

async fn refresh_server_recovery_roots(
	input: RefreshRecoveryRootsInput<'_>,
) -> Result<(), BuildError> {
	let RefreshRecoveryRootsInput {
		server_state,
		client_state,
		manifest_file,
		config,
		dev_cfg,
		layout,
		watcher,
		snapshot,
	} = input;
	let refreshed = discover_fallback_server_watch_roots(
		manifest_file,
		&dev_cfg.server.cargo_args,
		&layout.root_dir,
	)
	.await;
	match server_state {
		ServerBuildState::Unbuilt { fallback_roots } => *fallback_roots = refreshed,
		ServerBuildState::Built { recovery_roots, .. } => *recovery_roots = refreshed,
	}
	watcher.reconcile_post_build(
		snapshot,
		config,
		layout,
		&current_watch_sets(server_state, client_state),
	)
}

fn select_post_build_dev_event(
	recovering: bool,
	classification: &ChangeClassification,
	css_link_replacements: Option<Vec<(String, String)>>,
) -> DevEvent {
	if let Some(replacements) = css_link_replacements {
		if !replacements.is_empty() {
			return DevEvent::CssLinks { replacements };
		}
		// Plain CSS compiled to identical output with the previous build ID preserved.
		if recovering
			|| classification.reload_browser
			|| classification.rebuild_server
			|| classification.restart_server
		{
			return DevEvent::Reload;
		}
		if classification.revalidate_client {
			return DevEvent::Revalidate;
		}
		return DevEvent::Ready;
	}
	if recovering
		|| classification.reload_browser
		|| classification.needs_client_build()
		|| classification.rebuild_server
		|| classification.restart_server
	{
		DevEvent::Reload
	} else if classification.revalidate_client {
		DevEvent::Revalidate
	} else {
		DevEvent::Ready
	}
}

fn build_export_contract_command(
	executable: &Path,
	export_contract_args: &[String],
) -> Vec<String> {
	let mut cmd = Vec::with_capacity(1 + export_contract_args.len());
	cmd.push(executable.to_string_lossy().into_owned());
	cmd.extend(export_contract_args.iter().cloned());
	cmd
}

async fn read_contract_from_executable(
	executable: &Path,
	export_contract_args: &[String],
	cwd: &Path,
	extra_env: &BTreeMap<String, String>,
) -> Result<DeclarationContractFile, BuildError> {
	let cmd = build_export_contract_command(executable, export_contract_args);
	let raw = read_contract_via_command(&cmd, cwd, extra_env).await?;
	parse_contract_json(&raw)
}

/// The runner can choose a new port until it announces the application URL.
#[derive(Clone, Copy)]
enum ServerPort {
	Preferred(u16),
	Fixed(u16),
}

struct StartServerInput<'a> {
	executable: &'a Path,
	dev_cfg: &'a DevConfig,
	layout: &'a ResolvedLayout,
	selection: ServerPort,
	app_port: &'a AtomicU16,
	expected_build: &'a str,
	cancel: &'a CancellationToken,
}

async fn start_and_await_server(
	state: &mut DevProcessState,
	input: StartServerInput<'_>,
) -> Result<u16, BuildError> {
	let StartServerInput {
		executable,
		dev_cfg,
		layout,
		selection,
		app_port,
		expected_build,
		cancel,
	} = input;
	state.stop().await?;
	let mut cmd = Vec::with_capacity(1 + dev_cfg.server.bin_args.len());
	cmd.push(executable.to_string_lossy().into_owned());
	cmd.extend(dev_cfg.server.bin_args.iter().cloned());

	let mut env = dev_cfg.server.env.clone();
	env.insert(
		DEV_DIST_DIR_ENV_VAR.to_owned(),
		layout.dist_dir.to_string_lossy().into_owned(),
	);
	let mut port = match selection {
		ServerPort::Preferred(preferred) => select_free_port(preferred)?,
		ServerPort::Fixed(port) => port,
	};
	let deadline = Instant::now() + HEALTH_TIMEOUT;
	loop {
		let Some(timeout) = deadline
			.checked_duration_since(Instant::now())
			.filter(|duration| !duration.is_zero())
		else {
			if matches!(selection, ServerPort::Preferred(_)) {
				app_port.store(0, Ordering::Release);
			}
			return Err(BuildError::Dev(format!(
				"server startup on port {port} exceeded {HEALTH_TIMEOUT:?}"
			)));
		};
		env.insert(DEV_SERVER_PORT_ENV_VAR.to_owned(), port.to_string());
		// Publish the candidate port before spawning the child so browser tabs
		// connecting to the SSE stream as soon as the server binds never get a
		// fatal 403 Forbidden response.
		app_port.store(port, Ordering::Release);

		let probe = LoopbackHttpProbe::new(([127, 0, 0, 1], port).into(), DEV_READINESS_PATH)
			.map_err(|err| BuildError::Dev(err.to_string()))?;
		let last_probe: Mutex<Option<(u16, Option<String>)>> = Mutex::new(None);
		let child = spawn_in_process_group(&cmd, &layout.root_dir, &env, false)?;
		let ready = wait_for_readiness(
			&child,
			ReadinessOptions {
				timeout,
				poll_interval: HEALTH_POLL_INTERVAL,
				probe_timeout: Duration::from_secs(1),
			},
			cancel,
			|| {
				probe.probe_with(|status, headers| {
					let observed_id = headers
						.get(CLIENT_BUILD_ID_HEADER_NAME)
						.and_then(|value| value.to_str().ok())
						.map(str::to_owned);
					if let Ok(mut guard) = last_probe.lock() {
						*guard = Some((status.as_u16(), observed_id.clone()));
					}
					status.as_u16() == 200 && observed_id.as_deref() == Some(expected_build)
				})
			},
		)
		.await;
		if let Err(err) = ready {
			child
				.terminate()
				.await
				.map_err(|err| BuildError::Dev(err.to_string()))?;
			if matches!(selection, ServerPort::Preferred(_))
				&& matches!(err, ReadinessError::ProcessExited(_))
				&& !cancel.is_cancelled()
				&& Instant::now() < deadline
				&& StdTcpListener::bind(("127.0.0.1", port))
					.is_err_and(|bind_err| bind_err.kind() == std::io::ErrorKind::AddrInUse)
			{
				let next = select_free_port(port)?;
				eprintln!(
					"[vorma dev] port {port} was occupied during startup; retrying on {next}"
				);
				port = next;
				continue;
			}
			if matches!(selection, ServerPort::Preferred(_)) {
				app_port.store(0, Ordering::Release);
			}
			let probe_detail = last_probe
				.lock()
				.ok()
				.and_then(|guard| guard.clone())
				.map(|(status, observed_id)| {
					format!(
						" (last probe returned HTTP {status}, {CLIENT_BUILD_ID_HEADER_NAME}: {observed_id:?})"
					)
				})
				.unwrap_or_default();
			return Err(BuildError::Dev(format!(
				"waiting for build {expected_build} on 127.0.0.1:{port}{DEV_READINESS_PATH}: {err}{probe_detail}"
			)));
		}
		*state = DevProcessState::Ready { child };
		return Ok(port);
	}
}

fn select_free_port(preferred: u16) -> Result<u16, BuildError> {
	let start = if preferred == 0 {
		DEFAULT_DEV_PORT
	} else {
		preferred
	};
	for offset in 0..100u16 {
		let Some(candidate) = start.checked_add(offset) else {
			break;
		};
		if StdTcpListener::bind(("127.0.0.1", candidate)).is_ok() {
			return Ok(candidate);
		}
	}
	let listener = StdTcpListener::bind(("127.0.0.1", 0))
		.map_err(|err| BuildError::Dev(format!("could not allocate local port: {err}")))?;
	let port = listener
		.local_addr()
		.map_err(|err| BuildError::Dev(format!("could not read local port: {err}")))?
		.port();
	Ok(port)
}

/// Starts a loopback HTTP Server-Sent Events (SSE) server delivering live dev updates.
async fn start_dev_events_server(
	app_port: Arc<AtomicU16>,
) -> Result<(String, broadcast::Sender<DevEvent>, AbortOnDropHandle<()>), BuildError> {
	let (sender, _) = broadcast::channel::<DevEvent>(64);
	let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
		.await
		.map_err(|err| BuildError::Dev(format!("failed to bind dev events server: {err}")))?;
	let addr: SocketAddr = listener
		.local_addr()
		.map_err(|err| BuildError::Dev(format!("failed to read dev events address: {err}")))?;
	let sse_port = addr.port();
	let origin = format!("http://127.0.0.1:{sse_port}");
	let accept_tx = sender.clone();
	let handle = tokio::spawn(async move {
		let mut connections = tokio::task::JoinSet::new();
		loop {
			tokio::select! {
				accepted = listener.accept() => {
					let Ok((mut stream, _)) = accepted else { break; };
					while connections.try_join_next().is_some() {}
					if connections.len() >= crate::contract::MAX_DEV_SSE_CONNECTIONS {
						let _ = stream
							.write_all(
								b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
							)
							.await;
						continue;
					}
					let port = Arc::clone(&app_port);
					connections.spawn(handle_dev_sse_connection(
						stream,
						accept_tx.subscribe(),
						port,
						sse_port,
					));
				}
				_ = connections.join_next(), if !connections.is_empty() => {}
			}
		}
	});
	Ok((origin, sender, AbortOnDropHandle::new(handle)))
}

fn is_allowed_loopback_host(host: &str, expected_port: u16) -> bool {
	if expected_port == 0 {
		return false;
	}
	let Some((name, port_str)) = host.rsplit_once(':') else {
		return false;
	};
	(name == "127.0.0.1" || name == "[::1]" || name.eq_ignore_ascii_case("localhost"))
		&& port_str == expected_port.to_string()
}

fn is_allowed_loopback_origin(origin: &str, allowed_port: u16) -> bool {
	if allowed_port == 0 {
		return false;
	}
	let Some(rest) = origin.strip_prefix("http://") else {
		return false;
	};
	is_allowed_loopback_host(rest, allowed_port)
}

async fn handle_dev_sse_connection(
	mut stream: TcpStream,
	mut rx: broadcast::Receiver<DevEvent>,
	app_port: Arc<AtomicU16>,
	sse_port: u16,
) -> std::io::Result<()> {
	let mut req_buf = Vec::with_capacity(512);
	let mut chunk = [0u8; 512];
	let mut header_end = None;
	while req_buf.len() < MAX_SSE_REQUEST_HEADER_BYTES {
		let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await??;
		if read == 0 {
			return Ok(());
		}
		req_buf.extend_from_slice(&chunk[..read]);
		if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
			header_end = Some(pos);
			break;
		}
	}
	let Some(header_end) = header_end else {
		let _ = stream
			.write_all(
				b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
			)
			.await;
		return Ok(());
	};
	let head = String::from_utf8_lossy(&req_buf[..header_end]);
	let mut lines = head.split("\r\n");
	let Some(request_line) = lines.next() else {
		let _ = stream
			.write_all(
				b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
			)
			.await;
		return Ok(());
	};
	let mut parts = request_line.split_whitespace();
	let (Some(method), Some(path)) = (parts.next(), parts.next()) else {
		let _ = stream
			.write_all(
				b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
			)
			.await;
		return Ok(());
	};
	if method != "GET" {
		let _ = stream
			.write_all(
				b"HTTP/1.1 405 Method Not Allowed\r\nAllow: GET\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
			)
			.await;
		return Ok(());
	}
	if path != DEV_EVENTS_PATH {
		let _ = stream
			.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
			.await;
		return Ok(());
	}

	let mut host_header: Option<&str> = None;
	let mut origin_header: Option<&str> = None;
	for line in lines {
		let Some((name, value)) = line.split_once(':') else {
			let _ = stream
				.write_all(
					b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
				)
				.await;
			return Ok(());
		};
		let trimmed = value.trim();
		if name.eq_ignore_ascii_case("host") {
			if host_header.replace(trimmed).is_some() {
				let _ = stream
					.write_all(
						b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
					)
					.await;
				return Ok(());
			}
		} else if name.eq_ignore_ascii_case("origin") && origin_header.replace(trimmed).is_some() {
			let _ = stream
				.write_all(
					b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
				)
				.await;
			return Ok(());
		}
	}
	let Some(host) = host_header else {
		let _ = stream
			.write_all(
				b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
			)
			.await;
		return Ok(());
	};
	if !is_allowed_loopback_host(host, sse_port) {
		stream
			.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
			.await?;
		return Ok(());
	}
	let allowed_port = app_port.load(Ordering::Acquire);
	let Some(origin) =
		origin_header.filter(|origin| is_allowed_loopback_origin(origin, allowed_port))
	else {
		stream
			.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
			.await?;
		return Ok(());
	};
	let cors = format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n");
	stream
		.write_all(
			format!(
				"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-cache, no-transform\r\nConnection: keep-alive\r\n{cors}\r\n: connected\n\n"
			)
			.as_bytes(),
		)
		.await?;

	let mut keepalive = tokio::time::interval(Duration::from_secs(20));
	keepalive.tick().await;
	loop {
		tokio::select! {
			received = rx.recv() => {
				match received {
					Ok(ev) => {
						let json = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".to_owned());
						stream.write_all(format!("data: {json}\n\n").as_bytes()).await?;
					}
					Err(broadcast::error::RecvError::Lagged(_)) => {
						let json = serde_json::to_string(&DevEvent::Reload)
							.expect("reload event serializes");
						stream.write_all(format!("data: {json}\n\n").as_bytes()).await?;
					}
					Err(broadcast::error::RecvError::Closed) => break,
				}
			}
			_ = keepalive.tick() => {
				stream.write_all(b": keepalive\n\n").await?;
			}
		}
	}
	Ok(())
}

fn build_dev_metadata_extras(events_origin: &str) -> DevMetadataExtras {
	let events_url = format!("{events_origin}{DEV_EVENTS_PATH}");
	DevMetadataExtras {
		dev_head_html: Some(browser::head_html()),
		dev_body_html: Some(browser::body_html(&events_url)),
		dev_csp: Some(DevCspMetadata {
			events_origin: events_origin.to_owned(),
		}),
	}
}

fn rebuild_critical_css_only(
	layout: &ResolvedLayout,
	metadata: &mut ServerBuildMetadata,
) -> Result<BTreeSet<PathBuf>, BuildError> {
	layout.verify_critical_css_exists()?;
	let (css, sources) = bundle_critical_css(
		layout.critical_css_file.as_deref(),
		false,
		&metadata.static_public_asset_urls,
	)?;
	let previous = std::mem::replace(&mut metadata.critical_css, css);
	if let Err(err) = write_metadata_atomically(&layout.metadata_path, &layout.public_dir, metadata)
	{
		metadata.critical_css = previous;
		return Err(err);
	}
	Ok(sources)
}

/// A failed stage and its dependent stages remain pending until they succeed.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DevBuildStep {
	RunHooks,
	BuildServer,
	BuildClient,
	RestartServer,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ClientRebuildKind {
	#[default]
	None,
	CriticalCssOnly,
	PlainCssOnly,
	Full,
}

impl ClientRebuildKind {
	fn merge(&mut self, next: Self) {
		*self = match (*self, next) {
			(Self::None, other) | (other, Self::None) => other,
			(Self::CriticalCssOnly, Self::CriticalCssOnly) => Self::CriticalCssOnly,
			(Self::PlainCssOnly, Self::PlainCssOnly) => Self::PlainCssOnly,
			_ => Self::Full,
		};
	}

	fn requires_client_build(self) -> bool {
		!matches!(self, Self::None)
	}
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ChangeClassification {
	run_hooks: bool,
	rebuild_server: bool,
	restart_server: bool,
	client_rebuild: ClientRebuildKind,
	reload_browser: bool,
	revalidate_client: bool,
}

impl ChangeClassification {
	fn has_work(&self) -> bool {
		self.run_hooks
			|| self.rebuild_server
			|| self.restart_server
			|| self.client_rebuild.requires_client_build()
			|| self.reload_browser
			|| self.revalidate_client
	}

	fn no_other_actions(&self) -> bool {
		!self.run_hooks
			&& !self.rebuild_server
			&& !self.restart_server
			&& !self.reload_browser
			&& !self.revalidate_client
	}

	fn only_critical_css(&self) -> bool {
		self.client_rebuild == ClientRebuildKind::CriticalCssOnly && self.no_other_actions()
	}

	fn only_plain_css(&self) -> bool {
		self.client_rebuild == ClientRebuildKind::PlainCssOnly && self.no_other_actions()
	}

	fn only_revalidate(&self) -> bool {
		self.revalidate_client
			&& !self.run_hooks
			&& !self.rebuild_server
			&& !self.restart_server
			&& !self.client_rebuild.requires_client_build()
			&& !self.reload_browser
	}

	fn needs_client_build(&self) -> bool {
		self.client_rebuild.requires_client_build()
	}
}

fn quiet_window_for_change(
	classification: &ChangeClassification,
	css_hot_swap_eligible: bool,
) -> Duration {
	if css_hot_swap_eligible
		&& (classification.only_critical_css() || classification.only_plain_css())
	{
		WATCH_CSS_QUIET_WINDOW
	} else {
		WATCH_REBUILD_QUIET_WINDOW
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DebounceSnapshotOutcome {
	Idle,
	UnchangedDeadline,
	ExtendedDeadline,
}

/// Explicit state machine for trailing quiet-window debouncing of watched file edits.
enum WatchDebounceState {
	/// No actionable tracked-file edits are waiting for a quiet window.
	Idle,
	/// At least one actionable tracked-file edit has been observed; waiting until
	/// `deadline` with no further actionable tracked-file edits.
	Debouncing {
		latest_snapshot: BTreeMap<PathBuf, watch::FileStamp>,
		classification: ChangeClassification,
		deadline: tokio::time::Instant,
	},
}

impl WatchDebounceState {
	fn deadline(&self) -> Option<tokio::time::Instant> {
		match self {
			Self::Idle => None,
			Self::Debouncing { deadline, .. } => Some(*deadline),
		}
	}

	/// Incorporates a newly read filesystem snapshot into the debounce state.
	///
	/// Only actionable tracked-file edits relative to the last observed snapshot
	/// start or extend the quiet-window timer, so unrelated filesystem activity in
	/// a watched parent directory cannot delay a pending rebuild.
	fn on_snapshot<F>(
		&mut self,
		baseline: &mut BTreeMap<PathBuf, watch::FileStamp>,
		next_snapshot: BTreeMap<PathBuf, watch::FileStamp>,
		now: tokio::time::Instant,
		css_hot_swap_eligible: bool,
		mut classify_fn: F,
	) -> DebounceSnapshotOutcome
	where
		F: FnMut(&[PathBuf]) -> ChangeClassification,
	{
		let all_changed = watch::diff_snapshots(baseline, &next_snapshot);
		if all_changed.is_empty() {
			*self = Self::Idle;
			return DebounceSnapshotOutcome::Idle;
		}
		match self {
			Self::Idle => {
				let classification = classify_fn(&all_changed);
				if !classification.has_work() {
					*baseline = next_snapshot;
					return DebounceSnapshotOutcome::Idle;
				}
				let window = quiet_window_for_change(&classification, css_hot_swap_eligible);
				*self = Self::Debouncing {
					latest_snapshot: next_snapshot,
					classification,
					deadline: now + window,
				};
				DebounceSnapshotOutcome::ExtendedDeadline
			}
			Self::Debouncing {
				latest_snapshot,
				classification,
				deadline,
			} => {
				let incremental_changed = watch::diff_snapshots(latest_snapshot, &next_snapshot);
				if incremental_changed.is_empty() {
					return DebounceSnapshotOutcome::UnchangedDeadline;
				}
				let incremental_classification = classify_fn(&incremental_changed);
				if !incremental_classification.has_work() {
					*latest_snapshot = next_snapshot;
					return DebounceSnapshotOutcome::UnchangedDeadline;
				}
				let combined_classification = classify_fn(&all_changed);
				if !combined_classification.has_work() {
					*baseline = next_snapshot;
					*self = Self::Idle;
					return DebounceSnapshotOutcome::Idle;
				}
				let window =
					quiet_window_for_change(&combined_classification, css_hot_swap_eligible);
				*latest_snapshot = next_snapshot;
				*classification = combined_classification;
				*deadline = now + window;
				DebounceSnapshotOutcome::ExtendedDeadline
			}
		}
	}

	/// Finalizes a quiet window once its deadline elapses.
	///
	/// If `final_snapshot` contains a new actionable edit relative to the last
	/// observed snapshot, the quiet window extends and this returns `None`.
	/// Otherwise this advances `baseline`, resets the machine to [`Self::Idle`],
	/// and returns the coalesced [`ChangeClassification`] to execute.
	fn on_deadline_snapshot<F>(
		&mut self,
		baseline: &mut BTreeMap<PathBuf, watch::FileStamp>,
		final_snapshot: BTreeMap<PathBuf, watch::FileStamp>,
		now: tokio::time::Instant,
		css_hot_swap_eligible: bool,
		classify_fn: F,
	) -> Option<ChangeClassification>
	where
		F: FnMut(&[PathBuf]) -> ChangeClassification,
	{
		if matches!(self, Self::Idle) {
			return None;
		}
		match self.on_snapshot(
			baseline,
			final_snapshot,
			now,
			css_hot_swap_eligible,
			classify_fn,
		) {
			DebounceSnapshotOutcome::Idle | DebounceSnapshotOutcome::ExtendedDeadline => None,
			DebounceSnapshotOutcome::UnchangedDeadline => {
				let Self::Debouncing {
					latest_snapshot,
					classification,
					..
				} = std::mem::replace(self, Self::Idle)
				else {
					unreachable!("UnchangedDeadline is only returned while Debouncing");
				};
				*baseline = latest_snapshot;
				Some(classification)
			}
		}
	}
}

enum DevWatchOutcome {
	Shutdown,
	ServerExited(std::process::ExitStatus),
	ChangesReady(ChangeClassification),
}

struct WaitForChangeInput<'a> {
	watcher: &'a mut DevWatcher,
	snapshot: &'a mut BTreeMap<PathBuf, watch::FileStamp>,
	debounce: &'a mut WatchDebounceState,
	config: &'a VormaBuildConfig,
	dev_cfg: &'a DevConfig,
	layout: &'a ResolvedLayout,
	server_state: &'a ServerBuildState,
	client_state: &'a ClientBuildState,
	process_state: &'a DevProcessState,
	pending: &'a BTreeSet<DevBuildStep>,
	critical_css_failed: bool,
	shutdown_token: &'a CancellationToken,
}

async fn wait_for_next_dev_event(
	input: WaitForChangeInput<'_>,
) -> Result<DevWatchOutcome, BuildError> {
	let WaitForChangeInput {
		watcher,
		snapshot,
		debounce,
		config,
		dev_cfg,
		layout,
		server_state,
		client_state,
		process_state,
		pending,
		critical_css_failed,
		shutdown_token,
	} = input;

	let css_hot_swap_eligible = pending.is_empty()
		&& matches!(process_state, DevProcessState::Ready { .. })
		&& matches!(client_state, ClientBuildState::Built(_));
	let client_dir_fallback = matches!(client_state, ClientBuildState::Unbuilt)
		|| pending.contains(&DevBuildStep::BuildClient);
	let watch_sets = current_watch_sets(server_state, client_state);

	enum LoopWake {
		Shutdown,
		ServerExited(std::process::ExitStatus),
		DebounceElapsed,
		WatcherChanged,
	}

	loop {
		let wake = tokio::select! {
			biased;
			_ = shutdown_token.cancelled() => LoopWake::Shutdown,
			exit = async {
				match process_state {
					DevProcessState::Ready { child } => child.wait_for_completion().await,
					DevProcessState::Idle => std::future::pending().await,
				}
			} => LoopWake::ServerExited(exit.map_err(|err| BuildError::Dev(err.to_string()))?),
			_ = async {
				match debounce.deadline() {
					Some(deadline) => tokio::time::sleep_until(deadline).await,
					None => std::future::pending().await,
				}
			} => LoopWake::DebounceElapsed,
			changed = watcher.changed() => {
				changed?;
				LoopWake::WatcherChanged
			}
		};

		match wake {
			LoopWake::Shutdown => return Ok(DevWatchOutcome::Shutdown),
			LoopWake::ServerExited(status) => return Ok(DevWatchOutcome::ServerExited(status)),
			LoopWake::WatcherChanged => {
				let next_snapshot = watcher.snapshot(config, layout, &watch_sets)?;
				debounce.on_snapshot(
					snapshot,
					next_snapshot,
					tokio::time::Instant::now(),
					css_hot_swap_eligible,
					|paths| {
						classify_changes(
							paths,
							config,
							dev_cfg,
							layout,
							&watch_sets,
							client_dir_fallback,
							critical_css_failed,
						)
					},
				);
			}
			LoopWake::DebounceElapsed => {
				// Record the notification sequence before reading disk state so that
				// edits arriving during the snapshot remain unseen for the next pass.
				watcher.mark_seen();
				let final_snapshot = watcher.snapshot(config, layout, &watch_sets)?;
				if let Some(classification) = debounce.on_deadline_snapshot(
					snapshot,
					final_snapshot,
					tokio::time::Instant::now(),
					css_hot_swap_eligible,
					|paths| {
						classify_changes(
							paths,
							config,
							dev_cfg,
							layout,
							&watch_sets,
							client_dir_fallback,
							critical_css_failed,
						)
					},
				) {
					return Ok(DevWatchOutcome::ChangesReady(classification));
				}
			}
		}
	}
}

fn is_plain_css_file(path: &Path) -> bool {
	path.file_name()
		.and_then(|name| name.to_str())
		.is_some_and(|name| {
			name.ends_with(CSS_FILE_SUFFIX) && !name.ends_with(CSS_MODULE_FILE_SUFFIX)
		})
}

fn classify_changes(
	changed_paths: &[PathBuf],
	config: &VormaBuildConfig,
	dev_cfg: &DevConfig,
	layout: &ResolvedLayout,
	sets: &WatchSets<'_>,
	client_dir_fallback: bool,
	critical_css_failed: bool,
) -> ChangeClassification {
	let mut out = ChangeClassification::default();
	for path in changed_paths {
		for hook in &config.pre_build_hooks {
			if hook.watch_paths.iter().any(|watch| {
				let resolved = resolve_path(&layout.root_dir, watch);
				path == &resolved || path.starts_with(&resolved)
			}) {
				out.run_hooks = true;
				out.client_rebuild.merge(ClientRebuildKind::Full);
			}
		}

		let is_fallback_server = sets
			.fallback_server_roots
			.iter()
			.any(|root| path == root || path.starts_with(root));
		if sets.server_sources.contains(path) || is_fallback_server {
			out.rebuild_server = true;
		}

		let is_critical_source = layout.critical_css_file.as_ref() == Some(path)
			|| sets.critical_css_sources.contains(path);
		let is_static_asset = layout
			.static_public_assets_src_dir
			.as_ref()
			.is_some_and(|dir| path.starts_with(dir));
		let in_client_dir = layout
			.entry_file
			.parent()
			.is_some_and(|dir| path.starts_with(dir));
		let is_critical_recovery_css = critical_css_failed
			&& in_client_dir
			&& is_plain_css_file(path)
			&& !sets.client_watched.contains(path)
			&& !is_static_asset;
		let is_client_file = is_static_asset
			|| sets.client_watched.contains(path)
			|| (client_dir_fallback && in_client_dir);
		if (is_critical_source || is_critical_recovery_css) && !sets.client_watched.contains(path) {
			out.client_rebuild.merge(ClientRebuildKind::CriticalCssOnly);
		} else if is_client_file || is_critical_source {
			if !is_critical_source && is_plain_css_file(path) && !is_static_asset {
				out.client_rebuild.merge(ClientRebuildKind::PlainCssOnly);
			} else {
				out.client_rebuild.merge(ClientRebuildKind::Full);
			}
		}

		for rule in &dev_cfg.on_change {
			if matches_on_change_rule(rule, &layout.root_dir, path) {
				for action in &rule.actions {
					match action {
						DevAction::RevalidateClientData => out.revalidate_client = true,
						DevAction::HardBrowserReload => out.reload_browser = true,
						DevAction::RestartServer => out.restart_server = true,
					}
				}
			}
		}
	}
	out
}

fn matches_on_change_rule(rule: &DevOnChangeRule, root_dir: &Path, path: &Path) -> bool {
	let Ok(rel) = path.strip_prefix(root_dir) else {
		return false;
	};
	let rel_posix = rel.to_string_lossy().replace('\\', "/");
	let mut matched = false;
	for trigger in &rule.triggers {
		if let Some(negated) = trigger.strip_prefix('!') {
			if glob_matches(negated, &rel_posix) {
				matched = false;
			}
		} else if glob_matches(trigger, &rel_posix) {
			matched = true;
		}
	}
	matched
}

fn glob_matches(pattern: &str, rel_posix: &str) -> bool {
	let normalized = pattern.trim_start_matches("./");
	if normalized.is_empty() {
		return true;
	}
	fast_glob::glob_match(normalized, rel_posix)
}
