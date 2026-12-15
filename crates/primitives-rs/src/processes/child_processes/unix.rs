use super::TerminationScope;
use rustix::process::{
	Pid, Signal, WaitId, WaitIdOptions, kill_process, kill_process_group, waitid,
};
use std::{
	io,
	os::unix::process::{CommandExt, ExitStatusExt},
	process::{Child, Command, ExitStatus},
	sync::mpsc,
};
use tokio::{
	process::{ChildStderr, ChildStdin, ChildStdout},
	sync::oneshot,
};

type Spawned = (
	Backend,
	Option<ChildStdin>,
	Option<ChildStdout>,
	Option<ChildStderr>,
);

pub(super) struct Backend {
	ownership: ChildOwnership,
	id: Pid,
	termination_scope: TerminationScope,
}

/// Commands executed sequentially by one child's dedicated reaper thread.
enum ReaperCommand {
	/// Waits for direct-child exit without reaping so that the PID cannot be
	/// reused before group cleanup ends.
	ObserveExit {
		pid: Pid,
		result: oneshot::Sender<io::Result<ExitStatus>>,
	},
	/// Reaps the direct child after final termination signals have been sent.
	Reap {
		child: Child,
		result: oneshot::Sender<io::Result<ExitStatus>>,
	},
}

/// Exit-observation state for an owned Unix child.
enum ExitObservation {
	NotStarted,
	Waiting(oneshot::Receiver<io::Result<ExitStatus>>),
	Observed,
}

/// Ownership of the direct child. Each child has a dedicated reaper thread from
/// before the child starts until that thread reaps the child.
enum ChildOwnership {
	/// This backend owns the unreaped child, its exit-observation state, and
	/// the command channel to its reaper thread.
	Owned {
		child: Child,
		reaper: mpsc::Sender<ReaperCommand>,
		exit_observation: ExitObservation,
	},
	/// The reaper thread owns the child and reaps it.
	TransferredToReaper,
	/// Another waiter already reaped this child. Its PID is no longer ours.
	AlreadyReaped,
}
impl Backend {
	pub(super) fn spawn(
		mut cmd: Command,
		termination_scope: TerminationScope,
	) -> io::Result<Spawned> {
		let (reaper, receiver) = mpsc::channel::<ReaperCommand>();
		// Allocate the reaper before spawning so that thread allocation cannot orphan a child.
		std::thread::Builder::new()
			.name("process-reaper".into())
			.stack_size(128 * 1024)
			.spawn(move || {
				while let Ok(command) = receiver.recv() {
					match command {
						ReaperCommand::ObserveExit { pid, result } => {
							let _ = result.send(observe_exit_without_reaping(pid));
						}
						ReaperCommand::Reap { mut child, result } => {
							let _ = result.send(child.wait());
							break;
						}
					}
				}
			})?;
		if termination_scope == TerminationScope::ProcessGroup {
			cmd.process_group(0);
		}
		let mut child = cmd.spawn()?;
		let raw_id = i32::try_from(child.id())
			.map_err(|_| io::Error::other("spawned child process ID exceeds i32::MAX"))?;
		let id = Pid::from_raw(raw_id).expect("a spawned child has a positive process ID");
		// Take stdio handles before moving `child` into `backend`, then convert them
		// while `backend` is live so any conversion error still kills and reaps the child.
		let stdin = child.stdin.take();
		let stdout = child.stdout.take();
		let stderr = child.stderr.take();
		let backend = Self {
			ownership: ChildOwnership::Owned {
				child,
				reaper,
				exit_observation: ExitObservation::NotStarted,
			},
			id,
			termination_scope,
		};
		let stdin = stdin.map(ChildStdin::from_std).transpose()?;
		let stdout = stdout.map(ChildStdout::from_std).transpose()?;
		let stderr = stderr.map(ChildStderr::from_std).transpose()?;
		Ok((backend, stdin, stdout, stderr))
	}
	pub(super) fn id(&self) -> u32 {
		u32::try_from(self.id.as_raw_nonzero().get())
			.expect("a positive Unix process ID fits in u32")
	}
	pub(super) async fn wait_for_exit(&mut self) -> io::Result<ExitStatus> {
		let ChildOwnership::Owned {
			reaper,
			exit_observation,
			..
		} = &mut self.ownership
		else {
			unreachable!("exit observation precedes transfer to the reaper");
		};
		if matches!(exit_observation, ExitObservation::NotStarted) {
			let (result, receiver) = oneshot::channel();
			reaper
				.send(ReaperCommand::ObserveExit {
					pid: self.id,
					result,
				})
				.map_err(|_| io::Error::other("process reaper stopped"))?;
			*exit_observation = ExitObservation::Waiting(receiver);
		}
		let ExitObservation::Waiting(receiver) = exit_observation else {
			unreachable!("exit observation completes at most once");
		};
		let status = receiver
			.await
			.map_err(|_| io::Error::other("process reaper stopped"))?;
		if matches!(&status, Err(error) if error.raw_os_error() == Some(rustix::io::Errno::CHILD.raw_os_error()))
		{
			self.ownership = ChildOwnership::AlreadyReaped;
		} else {
			*exit_observation = ExitObservation::Observed;
		}
		status
	}
	fn send_signal(&self, signal: Signal) -> io::Result<()> {
		if !matches!(self.ownership, ChildOwnership::Owned { .. }) {
			return Ok(());
		}
		let result = match self.termination_scope {
			TerminationScope::ChildOnly => kill_process(self.id, signal),
			TerminationScope::ProcessGroup => kill_process_group(self.id, signal),
		};
		match result {
			Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
			Err(error) => Err(error.into()),
		}
	}
	fn send_to_scope_and_direct_child(&self, signal: Signal) -> io::Result<()> {
		let group_result = self.send_signal(signal);
		if matches!(self.ownership, ChildOwnership::Owned { .. })
			&& self.termination_scope == TerminationScope::ProcessGroup
		{
			// The direct child remains owned even if it changes its process group.
			match kill_process(self.id, signal) {
				Ok(()) | Err(rustix::io::Errno::SRCH) => {}
				Err(error) => return Err(error.into()),
			}
		}
		group_result
	}
	pub(super) fn request_termination(&mut self) -> io::Result<()> {
		self.send_to_scope_and_direct_child(Signal::TERM)
	}
	pub(super) fn force_termination(&mut self) -> io::Result<()> {
		self.send_to_scope_and_direct_child(Signal::KILL)
	}
	pub(super) async fn reap(&mut self) -> io::Result<ExitStatus> {
		let (result, reaped) = oneshot::channel();
		self.transfer_to_reaper(result);
		reaped
			.await
			.map_err(|_| io::Error::other("process reaper stopped"))?
	}
	fn transfer_to_reaper(&mut self, result: oneshot::Sender<io::Result<ExitStatus>>) {
		if let ChildOwnership::Owned { child, reaper, .. } =
			std::mem::replace(&mut self.ownership, ChildOwnership::TransferredToReaper)
		{
			reaper
				.send(ReaperCommand::Reap { child, result })
				.expect("the reaper waits until its sender closes or supplies a child");
		}
	}
}

fn observe_exit_without_reaping(pid: Pid) -> io::Result<ExitStatus> {
	loop {
		match waitid(
			WaitId::Pid(pid),
			WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
		) {
			Ok(Some(status)) => {
				if let Some(code) = status.exit_status() {
					return Ok(ExitStatus::from_raw(code << 8));
				}
				if let Some(sig) = status.terminating_signal() {
					return Ok(ExitStatus::from_raw(
						sig | if status.dumped() { 0x80 } else { 0 },
					));
				}
				return Err(io::Error::other(
					"waitid reported completion without an exit code or terminating signal",
				));
			}
			Ok(None) => {
				return Err(io::Error::other(
					"blocking waitid returned without a child status",
				));
			}
			Err(rustix::io::Errno::INTR) => continue,
			Err(error) => return Err(error.into()),
		}
	}
}

impl Drop for Backend {
	fn drop(&mut self) {
		if !matches!(self.ownership, ChildOwnership::Owned { .. }) {
			return;
		}
		// The child remains unreaped until this final signal, preventing process ID reuse.
		let _ = self.force_termination();
		// No caller waits for the reaping result after the backend drops.
		let (result, _) = oneshot::channel();
		self.transfer_to_reaper(result);
	}
}
