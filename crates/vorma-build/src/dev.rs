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

use crate::build::{
	BuildPassInput, BuildPassOutput, DevMetadataReuse, LiveUpdate, run_build_into_dir,
};
use crate::config::{
	DevAction, DevConfig, DevOnChangeRule, ResolvedLayout, VormaBuildConfig, resolve_path,
};
use crate::contract::{
	CLIENT_BUILD_ID_HEADER_NAME, CSS_FILE_SUFFIX, CSS_MODULE_FILE_SUFFIX, DEFAULT_DEV_PORT,
	DEV_DIST_DIR_ENV_VAR, DEV_EVENTS_PATH, DEV_LOCK_FILE_NAME, DEV_READINESS_PATH,
	DEV_READY_STDOUT_PREFIX, DEV_SERVER_PORT_ENV_VAR, DEV_SNAPSHOT_EVENT, DevCspMetadata,
	RuntimeMode,
};
use crate::css::bundle_critical_css;
use crate::declaration_contract::{
	DeclarationContractFile, parse_contract_json, read_contract_via_command_until_cancelled,
};
use crate::error::BuildError;
use crate::metadata::{DevMetadataExtras, ServerBuildMetadata, write_metadata_atomically};
use crate::process::{
	CommandOutcome, ProcessStreamCapture, ServerExecutable, cargo_build_binary,
	discover_fallback_server_watch_roots, read_server_source_files,
	run_pre_build_hooks_until_cancelled, spawn_in_process_group, terminate_child,
};
use crate::publication::{hash_staged_public_files, lock_output, publish_build};
use primitives_rs::processes::local_locks::ProcessLock;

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
	Ready {
		child: ChildProcess,
		_executable: Arc<ServerExecutable>,
	},
}

impl DevProcessState {
	async fn stop(&mut self) -> Result<(), BuildError> {
		if let Self::Ready { child, _executable } = std::mem::replace(self, Self::Idle) {
			terminate_child(&child).await?;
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
		executable: Arc<ServerExecutable>,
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
		live_update: Option<LiveUpdate>,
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
/// saves a fix. If the process supervisor cannot confirm a child process's
/// exit, the session stops and reports the error, including during shutdown.
pub async fn dev(config: &VormaBuildConfig) -> Result<(), BuildError> {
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

	dev_until_cancelled(config, shutdown_token).await
}

async fn dev_until_cancelled(
	config: &VormaBuildConfig,
	shutdown_token: CancellationToken,
) -> Result<(), BuildError> {
	let dev_config = config.dev.as_ref().ok_or_else(|| {
		BuildError::InvalidConfig("dev configuration is required to run vorma dev".to_owned())
	})?;
	let layout = config.resolve_layout(RuntimeMode::Dev)?;
	fs::create_dir_all(&layout.dist_dir).map_err(|err| BuildError::io(&layout.dist_dir, err))?;

	let mut output_lock = lock_output(&layout.dist_dir, DEV_LOCK_FILE_NAME)?;
	crate::publication::prepare_output_dir(&layout.dist_dir, &layout.public_dir)?;

	let mut process_state = DevProcessState::Idle;
	let result = run_dev_loop(
		config,
		dev_config,
		layout,
		shutdown_token,
		&mut output_lock,
		&mut process_state,
	)
	.await;
	finish_dev_session(result, process_state.stop().await)
}

fn finish_dev_session(
	result: Result<(), BuildError>,
	cleanup: Result<(), BuildError>,
) -> Result<(), BuildError> {
	match (result, cleanup) {
		(Err(cause), Err(cleanup)) => Err(BuildError::DevCleanup {
			cause: Box::new(cause),
			cleanup: Box::new(cleanup),
		}),
		(result, Ok(())) => result,
		(Ok(()), cleanup) => cleanup,
	}
}

async fn run_dev_loop(
	config: &VormaBuildConfig,
	dev_config: &DevConfig,
	mut layout: ResolvedLayout,
	shutdown_token: CancellationToken,
	output_lock: &mut ProcessLock,
	process_state: &mut DevProcessState,
) -> Result<(), BuildError> {
	let mut active_config = config.clone();
	let app_port = Arc::new(AtomicU16::new(0));
	let (events_origin, event_tx, _sse_task) =
		start_dev_events_server(Arc::clone(&app_port)).await?;
	let initial_revision = event_tx.allocate_revision();
	let dev_extras = build_dev_metadata_extras(&events_origin, initial_revision);

	let mut manifest_file = resolve_path(&layout.root_dir, &dev_config.server.cargo_manifest_file);
	let CommandOutcome::Completed(initial_fallback_roots) = discover_fallback_server_watch_roots(
		&manifest_file,
		&dev_config.server.cargo_args,
		&layout.root_dir,
		&shutdown_token,
	)
	.await?
	else {
		return Ok(());
	};
	let mut server_state = ServerBuildState::Unbuilt {
		fallback_roots: initial_fallback_roots,
	};
	let mut client_state = ClientBuildState::Unbuilt;
	let mut critical_css_failed = false;
	let mut announced_port = AnnouncedPort::Unannounced {
		preferred: dev_config.server.preferred_port,
	};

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
		output_lock,
		config,
		dev_config,
		layout: &layout,
		manifest_file: &manifest_file,
		dev_extras: &dev_extras,
		app_port: &app_port,
		shutdown_token: &shutdown_token,
		event_tx: &event_tx,
		live_update_candidate: ClientRebuildKind::None,
		watcher: &mut watcher,
		snapshot: &mut snapshot,
		pending: &mut pending,
		server_state: &mut server_state,
		client_state: &mut client_state,
		announced_port: &mut announced_port,
		process_state,
	})
	.await?;

	match initial_outcome {
		PipelineOutcome::Cancelled => Ok(()),
		PipelineOutcome::Completed { .. } | PipelineOutcome::Failed => {
			if matches!(initial_outcome, PipelineOutcome::Completed { .. }) {
				event_tx.publish(initial_revision, DevEvent::Ready);
			}
			let mut debounce = WatchDebounceState::Idle;
			let mut reload_pending = false;
			loop {
				let config = &active_config;
				let dev_config = config.dev.as_ref().expect("validated dev configuration");
				let mut classification = match wait_for_next_dev_event(WaitForChangeInput {
					watcher: &mut watcher,
					snapshot: &mut snapshot,
					debounce: &mut debounce,
					config,
					dev_config,
					layout: &layout,
					server_state: &server_state,
					client_state: &client_state,
					process_state,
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
						event_tx.send(DevEvent::Error { msg });
						*process_state = DevProcessState::Idle;
						pending.insert(DevBuildStep::RestartServer);
						continue;
					}
					DevWatchOutcome::ChangesReady(classification) => classification,
				};

				if let Some(file) = layout.dev_config_file.clone()
					&& (classification.reload_config || reload_pending)
				{
					let reload = (|| {
						let next = config.reload_dev_file(&file)?;
						let next_layout = next.resolve_layout(RuntimeMode::Dev)?;
						let next_dev = next.dev.as_ref().ok_or_else(|| {
							BuildError::InvalidConfig("missing dev configuration".into())
						})?;
						let next_manifest = resolve_path(
							&next_layout.root_dir,
							&next_dev.server.cargo_manifest_file,
						);
						let next_lock = if layout.dist_dir != next_layout.dist_dir {
							fs::create_dir_all(&next_layout.dist_dir)
								.map_err(|err| BuildError::io(&next_layout.dist_dir, err))?;
							Some(lock_output(&next_layout.dist_dir, DEV_LOCK_FILE_NAME)?)
						} else {
							None
						};
						Ok::<_, BuildError>((next, next_layout, next_manifest, next_lock))
					})();
					match reload {
						Ok((next, next_layout, next_manifest, next_lock)) => {
							if let Some(lock) = next_lock {
								process_state.stop().await?;
								*output_lock = lock;
							}
							layout = next_layout;
							manifest_file = next_manifest;
							// Keep the file version that triggered this reload. A save during
							// reconfiguration must still trigger another reload.
							let previous_config = snapshot.remove_entry(&file);
							active_config = next;
							reload_pending = false;
							classification.rebuild_server = true;
							classification.run_hooks = !active_config.pre_build_hooks.is_empty();
							classification.client_rebuild = ClientRebuildKind::Full;
							critical_css_failed = false;
							client_state = ClientBuildState::Unbuilt;
							server_state = ServerBuildState::Unbuilt {
								fallback_roots: BTreeSet::from([manifest_file.clone()]),
							};
							snapshot = watcher.snapshot(
								&active_config,
								&layout,
								&current_watch_sets(&server_state, &client_state),
							)?;
							if let Some((path, stamp)) = previous_config {
								snapshot.insert(path, stamp);
							}
						}
						Err(err) => {
							reload_pending = true;
							pending.insert(DevBuildStep::BuildClient);
							eprintln!("[vorma dev] configuration failed: {err}");
							event_tx.send(DevEvent::Error {
								msg: err.to_string(),
							});
							continue;
						}
					}
				}
				let config = &active_config;
				let dev_config = config.dev.as_ref().expect("validated dev configuration");
				if crate::publication::validate_output_lock(
					output_lock,
					&layout.dist_dir,
					DEV_LOCK_FILE_NAME,
				)
				.is_err()
				{
					fs::create_dir_all(&layout.dist_dir)
						.map_err(|err| BuildError::io(&layout.dist_dir, err))?;
					match lock_output(&layout.dist_dir, DEV_LOCK_FILE_NAME) {
						Ok(lock) => {
							*output_lock = lock;
							classification.client_rebuild = ClientRebuildKind::Full;
						}
						Err(err) => {
							event_tx.send(DevEvent::Error {
								msg: err.to_string(),
							});
							break Err(err);
						}
					}
				}

				let revision = event_tx.allocate_revision();
				let dev_extras = build_dev_metadata_extras(&events_origin, revision);

				// Fast path: only `critical.css` or its `@import`ed stylesheets changed.
				if classification.only_critical_css()
					&& pending.is_empty()
					&& matches!(process_state, DevProcessState::Ready { .. })
					&& let ClientBuildState::Built(build_pass) = &mut client_state
				{
					match rebuild_critical_css_only(
						output_lock,
						&layout,
						&mut build_pass.metadata,
						&dev_extras,
					) {
						Ok(sources) => {
							critical_css_failed = false;
							build_pass.critical_css_sources = sources;
							watcher.reconcile_post_build(
								&mut snapshot,
								config,
								&layout,
								&current_watch_sets(&server_state, &client_state),
							)?;
							event_tx.publish(revision, DevEvent::Css);
						}
						Err(err) => {
							critical_css_failed = true;
							eprintln!("[vorma dev] critical CSS rebuild failed: {err}");
							event_tx.send(DevEvent::Error {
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
					if let Err(err) =
						update_dev_revision(output_lock, &layout, &mut client_state, &dev_extras)
					{
						eprintln!("[vorma dev] failed to update development metadata: {err}");
						event_tx.send(DevEvent::Error {
							msg: err.to_string(),
						});
						pending.insert(DevBuildStep::BuildClient);
						watcher.rescan();
						continue;
					}
					event_tx.publish(revision, DevEvent::Revalidate);
					continue;
				}

				let recovering = !pending.is_empty();
				let plain_css_hot_swap = classification.only_plain_css()
					&& !recovering
					&& matches!(process_state, DevProcessState::Ready { .. })
					&& matches!(client_state, ClientBuildState::Built(_));
				if !plain_css_hot_swap {
					event_tx.send(DevEvent::Rebuilding);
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
					output_lock,
					config,
					dev_config,
					layout: &layout,
					manifest_file: &manifest_file,
					dev_extras: &dev_extras,
					app_port: &app_port,
					shutdown_token: &shutdown_token,
					event_tx: &event_tx,
					live_update_candidate: if plain_css_hot_swap {
						ClientRebuildKind::PlainCssOnly
					} else if dev_config.live_view_updates
						&& !recovering
						&& classification.no_other_actions()
						&& matches!(process_state, DevProcessState::Ready { .. })
					{
						classification.client_rebuild
					} else {
						ClientRebuildKind::None
					},
					watcher: &mut watcher,
					snapshot: &mut snapshot,
					pending: &mut pending,
					server_state: &mut server_state,
					client_state: &mut client_state,
					announced_port: &mut announced_port,
					process_state,
				})
				.await?
				{
					PipelineOutcome::Cancelled => break Ok(()),
					PipelineOutcome::Failed => continue,
					PipelineOutcome::Completed {
						live_update,
						client_rebuilt,
						just_announced,
					} => {
						if client_rebuilt {
							critical_css_failed = false;
						}
						let event = if just_announced {
							DevEvent::Ready
						} else {
							select_post_build_dev_event(recovering, &classification, live_update)
						};
						if !client_rebuilt
							&& let Err(err) = update_dev_revision(
								output_lock,
								&layout,
								&mut client_state,
								&dev_extras,
							) {
							eprintln!("[vorma dev] failed to update development metadata: {err}");
							event_tx.send(DevEvent::Error {
								msg: err.to_string(),
							});
							pending.insert(DevBuildStep::BuildClient);
							watcher.rescan();
							continue;
						}
						event_tx.publish(revision, event);
					}
				}
			}
		}
	}
}

struct ExecuteStepsInput<'a> {
	output_lock: &'a ProcessLock,
	config: &'a VormaBuildConfig,
	dev_config: &'a DevConfig,
	layout: &'a ResolvedLayout,
	manifest_file: &'a Path,
	dev_extras: &'a DevMetadataExtras,
	app_port: &'a AtomicU16,
	shutdown_token: &'a CancellationToken,
	event_tx: &'a DevEvents,
	live_update_candidate: ClientRebuildKind,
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
		output_lock,
		config,
		dev_config,
		layout,
		manifest_file,
		dev_extras,
		app_port,
		shutdown_token,
		event_tx,
		live_update_candidate,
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
		match run_pre_build_hooks_until_cancelled(
			&config.pre_build_hooks,
			&layout.root_dir,
			shutdown_token,
		)
		.await
		{
			Ok(CommandOutcome::Cancelled) => return Ok(PipelineOutcome::Cancelled),
			Ok(CommandOutcome::Completed(())) => {}
			Err(err @ BuildError::ProcessSupervision(_)) => return Err(err),
			Err(err) => {
				eprintln!("[vorma dev] pre-build hook failed: {err}");
				event_tx.send(DevEvent::Error {
					msg: err.to_string(),
				});
				return Ok(PipelineOutcome::Failed);
			}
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
		// A hook may have read an older input before an editor saved it.
		// Ignore rewrites with identical contents so a hook can safely
		// regenerate a file inside a watched directory.
		let mut edits = watch::diff_snapshots(snapshot, &post_hook_snapshot);
		edits.retain(|file| {
			!matches!((snapshot.get(file), post_hook_snapshot.get(file)),
				(Some(before), Some(after)) if before.content.is_ok() && before.content == after.content && before.canonical_path == after.canonical_path)
		});
		let changed = classify_changes(
			&edits,
			config,
			dev_config,
			layout,
			&current_watch_sets(server_state, client_state),
			false,
			false,
		);
		if changed.reload_config
			|| changed.run_hooks
			|| changed.restart_server
			|| changed.reload_browser
			|| changed.revalidate_client
		{
			watcher.rescan();
			return Ok(PipelineOutcome::Failed);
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
			&dev_config.server.cargo_bin,
			&dev_config.server.cargo_args,
			&layout.root_dir,
			shutdown_token,
		)
		.await
		{
			Ok(CommandOutcome::Cancelled) => return Ok(PipelineOutcome::Cancelled),
			Ok(CommandOutcome::Completed(new_exe)) => {
				let mut new_sources = match read_server_source_files(&new_exe.path, manifest_file) {
					Ok(sources) => sources,
					Err(err) => {
						eprintln!("[vorma dev] could not read server build inputs: {err}");
						event_tx.send(DevEvent::Error {
							msg: err.to_string(),
						});
						return Ok(PipelineOutcome::Failed);
					}
				};
				// Cargo's depfile lists source inputs but omits local package manifests.
				let CommandOutcome::Completed(fallback_roots) =
					discover_fallback_server_watch_roots(
						manifest_file,
						&dev_config.server.cargo_args,
						&layout.root_dir,
						shutdown_token,
					)
					.await?
				else {
					return Ok(PipelineOutcome::Cancelled);
				};
				for root in fallback_roots {
					if root.is_dir() {
						new_sources.insert(root.join("Cargo.toml"));
					} else {
						new_sources.insert(root);
					}
				}
				match read_contract_from_executable(
					&new_exe.path,
					&dev_config.server.export_contract_args,
					&layout.root_dir,
					&dev_config.server.env,
					shutdown_token,
				)
				.await
				{
					Ok(CommandOutcome::Cancelled) => return Ok(PipelineOutcome::Cancelled),
					Ok(CommandOutcome::Completed(new_contract)) => {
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
							executable: Arc::new(new_exe),
							server_sources: new_sources,
							contract: Box::new(new_contract),
							recovery_roots: BTreeSet::new(),
						};
						pending.remove(&DevBuildStep::BuildServer);
					}
					Err(err @ BuildError::ProcessSupervision(_)) => return Err(err),
					Err(err) => {
						eprintln!("[vorma dev] contract read failed: {err}");
						event_tx.send(DevEvent::Error {
							msg: err.to_string(),
						});
						if matches!(
							refresh_server_recovery_roots(RefreshRecoveryRootsInput {
								server_state,
								client_state,
								manifest_file,
								config,
								dev_config,
								layout,
								watcher,
								snapshot,
								cancel: shutdown_token,
							})
							.await?,
							CommandOutcome::Cancelled
						) {
							return Ok(PipelineOutcome::Cancelled);
						}
						return Ok(PipelineOutcome::Failed);
					}
				}
			}
			Err(err @ BuildError::ProcessSupervision(_)) => return Err(err),
			Err(err) => {
				eprintln!("[vorma dev] cargo build failed: {err}");
				event_tx.send(DevEvent::Error {
					msg: err.to_string(),
				});
				if matches!(
					refresh_server_recovery_roots(RefreshRecoveryRootsInput {
						server_state,
						client_state,
						manifest_file,
						config,
						dev_config,
						layout,
						watcher,
						snapshot,
						cancel: shutdown_token,
					})
					.await?,
					CommandOutcome::Cancelled
				) {
					return Ok(PipelineOutcome::Cancelled);
				}
				return Ok(PipelineOutcome::Failed);
			}
		}
	}

	if shutdown_token.is_cancelled() {
		return Ok(PipelineOutcome::Cancelled);
	}

	let mut live_update: Option<LiveUpdate> = None;
	let mut client_rebuilt = false;
	if pending.contains(&DevBuildStep::BuildClient) {
		let ServerBuildState::Built { contract, .. } = &*server_state else {
			return Ok(PipelineOutcome::Failed);
		};
		let metadata_reuse = match (&*client_state, live_update_candidate) {
			(ClientBuildState::Built(pass), ClientRebuildKind::Full) => {
				DevMetadataReuse::PreserveIfOnlyViewsChanged(&pass.metadata)
			}
			(ClientBuildState::Built(pass), ClientRebuildKind::PlainCssOnly) => {
				DevMetadataReuse::PreserveIfPlainCssOnly(&pass.metadata)
			}
			_ => DevMetadataReuse::NewBuildId,
		};
		enum StagedClientBuild {
			Published(Box<BuildPassOutput>),
			StaleInputs,
			Cancelled,
		}
		let staged = async {
			let stage = crate::publication::BuildStage::new(
				&layout.dist_dir,
				crate::contract::DEV_STAGING_DIR_PREFIX,
			)?;
			let mut pass = run_build_into_dir(BuildPassInput {
				config,
				layout,
				contract,
				mode: RuntimeMode::Dev,
				target_build_dir: stage.path(),
				dev_extras: dev_extras.clone(),
				metadata_reuse,
				started: Instant::now(),
			})
			.await?;
			let hashes = hash_staged_public_files(stage.path(), &pass.metadata)?;
			if shutdown_token.is_cancelled() {
				return Ok(StagedClientBuild::Cancelled);
			}
			if watcher.inputs_changed_during_build(
				snapshot,
				config,
				layout,
				&current_watch_sets(server_state, client_state),
				true,
			)? {
				return Ok(StagedClientBuild::StaleInputs);
			}
			publish_build(
				output_lock,
				stage.path(),
				&layout.build_dir,
				&pass.metadata,
				&hashes,
			)?;
			pass.summary.build_dir = layout.build_dir.clone();
			Ok::<_, BuildError>(StagedClientBuild::Published(Box::new(pass)))
		}
		.await;
		match staged {
			Ok(StagedClientBuild::Cancelled) => return Ok(PipelineOutcome::Cancelled),
			Ok(StagedClientBuild::StaleInputs) => return Ok(PipelineOutcome::Failed),
			Ok(StagedClientBuild::Published(mut new_pass)) => {
				eprintln!(
					"[vorma dev] rebuilt client ({}, {} ms)",
					new_pass.summary.client_build_id, new_pass.summary.duration_millis
				);
				live_update = new_pass.live_update.take();
				client_rebuilt = true;
				*client_state = ClientBuildState::Built(new_pass);
				pending.remove(&DevBuildStep::BuildClient);
			}
			Err(err) => {
				if shutdown_token.is_cancelled() {
					return Ok(PipelineOutcome::Cancelled);
				}
				eprintln!("[vorma dev] client rebuild failed: {err}");
				event_tx.send(DevEvent::Error {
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

	// Reconcile changed dependency lists without consuming edits made during the build.
	watcher.reconcile_post_build(
		snapshot,
		config,
		layout,
		&current_watch_sets(server_state, client_state),
	)?;

	let mut just_announced = false;
	if pending.contains(&DevBuildStep::RestartServer) {
		let (ServerBuildState::Built { executable, .. }, ClientBuildState::Built(build_pass)) =
			(&*server_state, &*client_state)
		else {
			return Ok(PipelineOutcome::Failed);
		};
		let sets = current_watch_sets(server_state, client_state);
		if watcher.inputs_changed_during_build(snapshot, config, layout, &sets, false)? {
			return Ok(PipelineOutcome::Failed);
		}
		let selection = match *announced_port {
			AnnouncedPort::Unannounced { preferred } => ServerPort::Preferred(preferred),
			AnnouncedPort::Announced { port } => ServerPort::Fixed(port),
		};
		let startup_cancel = shutdown_token.child_token();
		let (result, interrupted_by_edit) = {
			let startup = start_and_await_server(
				process_state,
				StartServerInput {
					executable,
					dev_config,
					layout,
					selection,
					app_port,
					expected_build: &build_pass.metadata.client_build_id,
					cancel: &startup_cancel,
				},
			);
			tokio::pin!(startup);
			let wait_for_edit = async {
				loop {
					let activity = watcher.changed().await?;
					if activity.source_changed
						&& watcher
							.inputs_changed_during_build(snapshot, config, layout, &sets, false)?
					{
						return Ok::<(), BuildError>(());
					}
				}
			};
			tokio::select! {
				result = &mut startup => (result, false),
				edit = wait_for_edit => {
					startup_cancel.cancel();
					let result = startup.await;
					if let Err(cause) = edit {
						return match result {
							Err(cleanup @ BuildError::ProcessSupervision(_)) => Err(BuildError::DevCleanup {
								cause: Box::new(cause),
								cleanup: Box::new(cleanup),
							}),
							_ => Err(cause),
						};
					}
					(result, true)
				}
			}
		};
		if let Err(error @ BuildError::ProcessSupervision(_)) = result {
			return Err(error);
		}
		if shutdown_token.is_cancelled() {
			return Ok(PipelineOutcome::Cancelled);
		}
		if interrupted_by_edit {
			if result.is_ok() {
				process_state.stop().await?;
				if matches!(*announced_port, AnnouncedPort::Unannounced { .. }) {
					app_port.store(0, Ordering::Release);
				}
			}
			return Ok(PipelineOutcome::Failed);
		}
		match result {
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
				event_tx.send(DevEvent::Error {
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

	Ok(PipelineOutcome::Completed {
		live_update,
		client_rebuilt,
		just_announced,
	})
}

struct RefreshRecoveryRootsInput<'a> {
	server_state: &'a mut ServerBuildState,
	client_state: &'a ClientBuildState,
	manifest_file: &'a Path,
	config: &'a VormaBuildConfig,
	dev_config: &'a DevConfig,
	layout: &'a ResolvedLayout,
	watcher: &'a mut DevWatcher,
	snapshot: &'a mut BTreeMap<PathBuf, watch::FileStamp>,
	cancel: &'a CancellationToken,
}

async fn refresh_server_recovery_roots(
	input: RefreshRecoveryRootsInput<'_>,
) -> Result<CommandOutcome<()>, BuildError> {
	let RefreshRecoveryRootsInput {
		server_state,
		client_state,
		manifest_file,
		config,
		dev_config,
		layout,
		watcher,
		snapshot,
		cancel,
	} = input;
	let CommandOutcome::Completed(refreshed) = discover_fallback_server_watch_roots(
		manifest_file,
		&dev_config.server.cargo_args,
		&layout.root_dir,
		cancel,
	)
	.await?
	else {
		return Ok(CommandOutcome::Cancelled);
	};
	match server_state {
		ServerBuildState::Unbuilt { fallback_roots } => *fallback_roots = refreshed,
		ServerBuildState::Built { recovery_roots, .. } => *recovery_roots = refreshed,
	}
	watcher.reconcile_post_build(
		snapshot,
		config,
		layout,
		&current_watch_sets(server_state, client_state),
	)?;
	Ok(CommandOutcome::Completed(()))
}

fn select_post_build_dev_event(
	recovering: bool,
	classification: &ChangeClassification,
	live_update: Option<LiveUpdate>,
) -> DevEvent {
	if let Some(LiveUpdate::Views) = live_update {
		return DevEvent::Revalidate;
	}
	if let Some(LiveUpdate::Styles(replacements)) = live_update {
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
	cancel: &CancellationToken,
) -> Result<CommandOutcome<DeclarationContractFile>, BuildError> {
	let cmd = build_export_contract_command(executable, export_contract_args);
	match read_contract_via_command_until_cancelled(&cmd, cwd, extra_env, cancel).await? {
		CommandOutcome::Cancelled => Ok(CommandOutcome::Cancelled),
		CommandOutcome::Completed(raw) => parse_contract_json(&raw).map(CommandOutcome::Completed),
	}
}

/// The runner can choose a new port until it announces the application URL.
#[derive(Clone, Copy)]
enum ServerPort {
	Preferred(u16),
	Fixed(u16),
}

struct StartServerInput<'a> {
	executable: &'a Arc<ServerExecutable>,
	dev_config: &'a DevConfig,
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
		dev_config,
		layout,
		selection,
		app_port,
		expected_build,
		cancel,
	} = input;
	state.stop().await?;
	let mut cmd = Vec::with_capacity(1 + dev_config.server.bin_args.len());
	cmd.push(executable.path.to_string_lossy().into_owned());
	cmd.extend(dev_config.server.bin_args.iter().cloned());

	let mut env = dev_config.server.env.clone();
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
		let child = spawn_in_process_group(
			&cmd,
			&layout.root_dir,
			&env,
			ProcessStreamCapture::InheritAll,
		)?;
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
			terminate_child(&child).await?;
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
		*state = DevProcessState::Ready {
			child,
			_executable: Arc::clone(executable),
		};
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

struct DevEventsState {
	next_revision: u64,
	current: Option<(u64, DevEvent)>,
}

/// Starts a loopback HTTP Server-Sent Events (SSE) server delivering live dev updates.
#[derive(Clone)]
struct DevEvents {
	tx: broadcast::Sender<(u64, DevEvent)>,
	state: Arc<Mutex<DevEventsState>>,
}

struct DevSubscription {
	snapshot: Option<(u64, DevEvent)>,
	rx: broadcast::Receiver<(u64, DevEvent)>,
}

impl DevEvents {
	fn new() -> Self {
		Self {
			tx: broadcast::channel(64).0,
			state: Arc::new(Mutex::new(DevEventsState {
				next_revision: 1,
				current: None,
			})),
		}
	}

	fn allocate_revision(&self) -> u64 {
		let mut state = self.state.lock().expect("event state");
		let revision = state.next_revision;
		state.next_revision = revision
			.checked_add(1)
			.expect("development revision counter exhausted");
		revision
	}

	fn publish(&self, revision: u64, event: DevEvent) {
		let mut state = self.state.lock().expect("event state");
		if state.next_revision <= revision {
			state.next_revision = revision
				.checked_add(1)
				.expect("development revision counter exhausted");
		}
		state.current = Some((revision, event.clone()));
		let _ = self.tx.send((revision, event));
	}

	fn send(&self, event: DevEvent) {
		let mut state = self.state.lock().expect("event state");
		let revision = state.current.as_ref().map_or(0, |(revision, _)| *revision);
		state.current = Some((revision, event.clone()));
		let _ = self.tx.send((revision, event));
	}

	fn subscribe(&self) -> DevSubscription {
		// Capture both under one lock. Every edit is either in the initial
		// state or queued on the connection.
		let state = self.state.lock().expect("event state");
		DevSubscription {
			snapshot: state.current.clone(),
			rx: self.tx.subscribe(),
		}
	}
}

async fn start_dev_events_server(
	app_port: Arc<AtomicU16>,
) -> Result<(String, DevEvents, AbortOnDropHandle<()>), BuildError> {
	let sender = DevEvents::new();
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
	subscription: DevSubscription,
	app_port: Arc<AtomicU16>,
	sse_port: u16,
) -> std::io::Result<()> {
	let mut request_header_bytes = Vec::with_capacity(512);
	let mut chunk = [0u8; 512];
	let mut header_end = None;
	let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
	while request_header_bytes.len() < MAX_SSE_REQUEST_HEADER_BYTES {
		let limit = chunk
			.len()
			.min(MAX_SSE_REQUEST_HEADER_BYTES - request_header_bytes.len());
		let read = tokio::time::timeout_at(deadline, stream.read(&mut chunk[..limit])).await??;
		if read == 0 {
			return Ok(());
		}
		request_header_bytes.extend_from_slice(&chunk[..read]);
		if let Some(pos) = request_header_bytes
			.windows(4)
			.position(|w| w == b"\r\n\r\n")
		{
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
	let head = String::from_utf8_lossy(&request_header_bytes[..header_end]);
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

	let DevSubscription { snapshot, mut rx } = subscription;
	if let Some((revision, status)) = snapshot {
		let data = serde_json::to_string(&status).expect("dev state serializes");
		stream
			.write_all(
				format!("event: {DEV_SNAPSHOT_EVENT}\nid: {revision}\ndata: {data}\n\n").as_bytes(),
			)
			.await?;
	}
	let mut keepalive = tokio::time::interval(Duration::from_secs(20));
	keepalive.tick().await;
	loop {
		tokio::select! {
			// EventSource sends no more requests on this connection. Release
			// the subscription when the tab closes, even between heartbeats.
			result = stream.read(&mut chunk) => {
				result?;
				break;
			}
			received = rx.recv() => {
				match received {
					Ok((revision,ev)) => {
						let json = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".to_owned());
						stream.write_all(format!("id: {revision}\ndata: {json}\n\n").as_bytes()).await?;
					}
					Err(broadcast::error::RecvError::Lagged(_)) => {
						let json = serde_json::to_string(&DevEvent::Reload)
							.expect("reload event serializes");
						// Reset the SSE id so the browser cannot mistake this reload
						// for an update that the current document already includes.
						stream.write_all(format!("id:\ndata: {json}\n\n").as_bytes()).await?;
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

fn build_dev_metadata_extras(events_origin: &str, revision: u64) -> DevMetadataExtras {
	let events_url = format!("{events_origin}{DEV_EVENTS_PATH}");
	DevMetadataExtras {
		dev_head_html: Some(browser::head_html()),
		dev_body_html: Some(browser::body_html(&events_url, revision)),
		dev_csp: Some(DevCspMetadata {
			events_origin: events_origin.to_owned(),
		}),
	}
}

fn publish_dev_metadata(
	lock: &ProcessLock,
	layout: &ResolvedLayout,
	metadata: &ServerBuildMetadata,
) -> Result<(), BuildError> {
	let publication =
		crate::publication::PublicationLock::acquire(lock, &layout.dist_dir, RuntimeMode::Dev)?;
	let dir = publication
		.parent
		.open_dir(
			&primitives_rs::fs::RelativePath::new(crate::contract::DEV_BUILD_DIR_NAME)
				.expect("development directory"),
		)
		.map_err(|err| BuildError::io(&layout.build_dir, err))?;
	publication.validate()?;
	write_metadata_atomically(&dir, metadata)
}

fn update_dev_revision(
	lock: &ProcessLock,
	layout: &ResolvedLayout,
	client: &mut ClientBuildState,
	extras: &DevMetadataExtras,
) -> Result<(), BuildError> {
	let ClientBuildState::Built(pass) = client else {
		return Err(BuildError::Dev("no published development build".into()));
	};
	let mut metadata = pass.metadata.clone();
	metadata.dev_body_html.clone_from(&extras.dev_body_html);
	publish_dev_metadata(lock, layout, &metadata)?;
	pass.metadata = metadata;
	Ok(())
}

fn rebuild_critical_css_only(
	lock: &ProcessLock,
	layout: &ResolvedLayout,
	metadata: &mut ServerBuildMetadata,
	extras: &DevMetadataExtras,
) -> Result<BTreeSet<PathBuf>, BuildError> {
	layout.verify_critical_css_exists()?;
	let (css, sources) = bundle_critical_css(
		layout.critical_css_file.as_deref(),
		false,
		&metadata.static_public_asset_urls,
	)?;
	let previous = std::mem::replace(&mut metadata.critical_css, css);
	let prior_body = std::mem::replace(&mut metadata.dev_body_html, extras.dev_body_html.clone());
	if let Err(err) = publish_dev_metadata(lock, layout, metadata) {
		metadata.critical_css = previous;
		metadata.dev_body_html = prior_body;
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
	reload_config: bool,
	run_hooks: bool,
	rebuild_server: bool,
	restart_server: bool,
	client_rebuild: ClientRebuildKind,
	reload_browser: bool,
	revalidate_client: bool,
}

impl ChangeClassification {
	fn has_work(&self) -> bool {
		self.reload_config
			|| self.run_hooks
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
	dev_config: &'a DevConfig,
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
		dev_config,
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
		WatcherChanged(watch::WatchActivity),
	}

	let needs_output_repair = || {
		if let ClientBuildState::Built(pass) = client_state {
			!layout.metadata_path.is_file()
				|| !pass.summary.client_module_out_file.is_file()
				|| !pass.summary.asset_module_out_file.is_file()
				|| !layout.dist_dir.join(DEV_LOCK_FILE_NAME).is_file()
				|| pass
					.metadata
					.static_public_asset_file_names
					.iter()
					.any(|name| !layout.public_dir.join(name).is_file())
		} else {
			false
		}
	};

	loop {
		// Server startup may consume notifications while checking source edits.
		// Generated files do not appear in source snapshots.
		if pending.is_empty()
			&& matches!(debounce, WatchDebounceState::Idle)
			&& needs_output_repair()
		{
			return Ok(DevWatchOutcome::ChangesReady(ChangeClassification {
				client_rebuild: ClientRebuildKind::Full,
				..Default::default()
			}));
		}
		let wake = tokio::select! {
			biased;
			_ = shutdown_token.cancelled() => LoopWake::Shutdown,
			exit = async {
				match process_state {
					DevProcessState::Ready { child, .. } => child.wait_for_completion().await,
					DevProcessState::Idle => std::future::pending().await,
				}
			} => LoopWake::ServerExited(exit?),
			_ = async {
				match debounce.deadline() {
					Some(deadline) => tokio::time::sleep_until(deadline).await,
					None => std::future::pending().await,
				}
			} => LoopWake::DebounceElapsed,
			changed = watcher.changed() => {
				LoopWake::WatcherChanged(changed?)
			}
		};

		match wake {
			LoopWake::Shutdown => return Ok(DevWatchOutcome::Shutdown),
			LoopWake::ServerExited(status) => return Ok(DevWatchOutcome::ServerExited(status)),
			LoopWake::WatcherChanged(activity) => {
				if !activity.source_changed {
					continue;
				}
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
							dev_config,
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
				if let Some(mut classification) = debounce.on_deadline_snapshot(
					snapshot,
					final_snapshot,
					tokio::time::Instant::now(),
					css_hot_swap_eligible,
					|paths| {
						classify_changes(
							paths,
							config,
							dev_config,
							layout,
							&watch_sets,
							client_dir_fallback,
							critical_css_failed,
						)
					},
				) {
					if !pending.contains(&DevBuildStep::BuildClient) && needs_output_repair() {
						classification.client_rebuild = ClientRebuildKind::Full;
					}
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
	dev_config: &DevConfig,
	layout: &ResolvedLayout,
	sets: &WatchSets<'_>,
	client_dir_fallback: bool,
	critical_css_failed: bool,
) -> ChangeClassification {
	let mut out = ChangeClassification::default();
	for path in changed_paths {
		if layout.dev_config_file.as_ref() == Some(path) {
			out.reload_config = true;
		}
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

		for rule in &dev_config.on_change {
			if matches_on_change_rule(rule, &layout.root_dir, path) {
				for action in &rule.actions {
					match action {
						DevAction::RevalidateClientData => out.revalidate_client = true,
						DevAction::HardBrowserReload => out.reload_browser = true,
						DevAction::RestartServer => out.restart_server = true,
						DevAction::RebuildServer => out.rebuild_server = true,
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
