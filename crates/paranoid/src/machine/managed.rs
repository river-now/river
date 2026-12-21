//! A fixed number of independently progressing passes. A pass owns only a
//! cursor between steps. All durable work remains in the checkpoint.
use super::*;
use crate::fleet::{
	ClaimContext, ClaimDuration, PgAcquireRetryInterval, generate_jittered_acquire_retry_delay,
};
use crate::installation::supervision::{RuntimeCancellationSignal, WorkerHandle, WorkerTasks};
use crate::{ParanoidErrorKind, TaskError};
use futures_util::FutureExt;
use std::{
	num::NonZeroU16, ops::ControlFlow, panic::AssertUnwindSafe, sync::Mutex, time::Duration,
};
use tokio::sync::{mpsc, watch};

/// Own this handle until graceful shutdown or drop it to request stop.
pub type MachineWorkerHandle = WorkerHandle<MachineWorkerSummary>;

/// Capacity, provider lease, polling and shutdown bounds for a managed runner.
pub struct MachineWorkerConfig {
	/// Each lane can hold one database step or one external invocation.
	pub parallelism: NonZeroU16,
	/// Renewable PostgreSQL lease for an external attempt.
	pub claim_duration: ClaimDuration,
	/// Jittered delay between empty passes and after transient poll failures.
	/// Coherence changes can wake one idle lane early to check registered waits.
	pub idle_interval: PgAcquireRetryInterval,
	/// Stop new work immediately. At expiry abort and join undrained callbacks.
	/// Database control and tracked cleanup still run to completion.
	pub shutdown_grace: Duration,
	/// Optional bounded diagnostic stream. Never blocks work.
	pub issues: Option<mpsc::Sender<MachineWorkerIssue>>,
}

impl MachineWorkerConfig {
	/// Limit concurrent steps and set the idle and drain timings. External
	/// leases renew for 30 seconds by default. This affects how quickly a
	/// replacement observes abandonment, never permission to repeat work.
	pub fn new(
		parallelism: NonZeroU16,
		idle_interval: PgAcquireRetryInterval,
		shutdown_grace: Duration,
	) -> Self {
		Self {
			parallelism,
			idle_interval,
			shutdown_grace,
			claim_duration: Self::default_claim_duration(),
			issues: None,
		}
	}

	/// Ordinary renewable provider lease shared with single-step execution.
	pub fn default_claim_duration() -> ClaimDuration {
		ClaimDuration::new(Duration::from_secs(30)).expect("valid 30 second provider lease")
	}
}

/// Last observed stage of a worker step.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MachinePhase {
	/// Optional acceleration of a blocked wait.
	Wake,
	/// Looking for the next due instance.
	#[default]
	Selection,
	/// Computing or waiting for the next poll delay.
	Idle,
	/// Decoding or evaluating a selected checkpoint.
	Evaluation,
	/// Checking application permission.
	Permission,
	/// Transaction-local work.
	Atomic,
	/// Recording provider request and attempt ownership.
	Reserve,
	/// Waiting for a provider resource.
	Permit,
	/// Committing final permission before the provider call.
	Admission,
	/// Provider dispatch or reconciliation.
	Provider,
	/// Settling the independent provider resource.
	PermitSettlement,
	/// The observer of provider permit settlement panicked independently of the step.
	GateReport,
	/// Committing a checkpoint or returning an uncertain attempt to ready.
	Checkpoint,
	/// The worker confirmed that it returned the claim without starting a provider call.
	Withdrawn,
}

/// Evidence of possible delivery, independent of the current failure.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MachineDelivery {
	/// No known outstanding dispatch.
	#[default]
	None,
	/// An attempt exists, but the worker could not inspect its evidence.
	Outstanding,
	/// Durable identity of the first and latest possible delivery.
	Possible(DispatchHistory),
}

/// Callback data and private requests are deliberately excluded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MachineWorkerFailure {
	/// Includes ambiguous commits and provider claim loss.
	Error(ParanoidErrorKind),
	/// A callback panicked. The worker continues past this instance.
	Panic,
	/// A provider did not establish a definitive result.
	OutcomeUnknown,
	/// The grace period elapsed before this step drained. Its transaction
	/// may have committed even if this worker did not observe the result.
	GraceExpired,
}

/// Bounded report for one failed poll, selected instance or unfinished step.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MachineWorkerIssue {
	/// Exact instance if selected.
	pub instance: Option<MachineInstance>,
	/// Stage reached before failure.
	pub phase: MachinePhase,
	/// What failed.
	pub failure: MachineWorkerFailure,
	/// What may already have happened.
	pub delivery: MachineDelivery,
}

impl MachineWorkerIssue {
	/// A late commit is possible after losing a reply or interrupting
	/// transaction control during shutdown. Read the durable result before
	/// deciding what to do next.
	pub fn commit_outcome_is_unknown(&self) -> bool {
		match self.failure {
			MachineWorkerFailure::Error(ParanoidErrorKind::CommitOutcomeUnknown) => true,
			MachineWorkerFailure::GraceExpired => matches!(
				self.phase,
				MachinePhase::Admission | MachinePhase::Reserve | MachinePhase::Checkpoint
			),
			_ => false,
		}
	}
}

/// Saturating counts, the latest issue and every forced shutdown. Use
/// the configured channel to observe individual issues during execution.
#[derive(Clone, Debug, Default)]
pub struct MachineWorkerSummary {
	/// Checkpoints advanced.
	pub advanced: u64,
	/// Waits registered or rescheduled.
	pub blocked: u64,
	/// Invocations withheld by policy.
	pub deferred: u64,
	/// Poll, recovery, callback and shutdown issues, including unknown outcomes.
	pub issues: u64,
	/// Reports a configured channel could not accept.
	pub undelivered_reports: u64,
	/// Most recent issue, even without an observer.
	pub latest: Option<MachineWorkerIssue>,
	/// Every lane that failed or exceeded its grace period. These reports
	/// survive an absent or full channel. Configured parallelism bounds the count.
	pub interrupted: Vec<MachineWorkerIssue>,
}

#[derive(Clone, Default)]
struct Progress {
	phase: MachinePhase,
	instance: Option<MachineInstance>,
	delivery: MachineDelivery,
}

#[derive(Clone)]
pub(super) struct StepControl {
	pub(super) stop: RuntimeCancellationSignal,
	owner: StepOwner,
	// Stop *admission* as soon as requested. Already admitted managed
	// work owns its lease through grace. Single-step callers relinquish
	// their lease on runtime shutdown.
	pub(super) lease_stop: watch::Receiver<bool>,
	progress: Arc<Mutex<Progress>>,
}

#[derive(Clone)]
enum StepOwner {
	Single,
	Managed(Arc<Reports>),
}

impl StepControl {
	fn managed(
		stop: RuntimeCancellationSignal,
		lease_stop: watch::Receiver<bool>,
		reports: Arc<Reports>,
	) -> Self {
		Self {
			stop,
			owner: StepOwner::Managed(reports),
			lease_stop,
			progress: Arc::default(),
		}
	}
	pub(super) fn single(ctx: &RuntimeContext) -> Self {
		Self {
			stop: RuntimeCancellationSignal::worker(&ctx.lifecycle),
			owner: StepOwner::Single,
			lease_stop: ctx.lifecycle.subscribe_shutdown(),
			progress: Arc::default(),
		}
	}
	pub(super) fn begin(&self) {
		*self.progress.lock().unwrap() = Progress::default();
	}
	// Emit independent diagnostics when observed. The rest of the step
	// can still block and be interrupted without returning a result.
	pub(super) fn wake_failed(&self, error: ParanoidErrorKind) {
		if let StepOwner::Managed(reports) = &self.owner {
			reports.issue(
				Progress {
					phase: MachinePhase::Wake,
					..Progress::default()
				},
				MachineWorkerFailure::Error(error),
			);
		}
	}
	pub(super) fn gate_report_failed(&self) {
		if let StepOwner::Managed(reports) = &self.owner {
			let mut progress = self.progress.lock().unwrap().clone();
			progress.phase = MachinePhase::GateReport;
			reports.issue(progress, MachineWorkerFailure::Panic);
		}
	}
	pub(super) fn selected(&self, instance: &MachineInstance, outstanding: bool) {
		let mut progress = self.progress.lock().unwrap();
		progress.phase = MachinePhase::Evaluation;
		progress.instance = Some(instance.clone());
		if outstanding {
			progress.delivery = MachineDelivery::Outstanding;
		}
	}
	pub(super) fn evidence(&self, history: Option<DispatchHistory>) {
		self.progress.lock().unwrap().delivery =
			history.map_or(MachineDelivery::None, MachineDelivery::Possible);
	}
	pub(super) fn phase(&self, phase: MachinePhase) {
		self.progress.lock().unwrap().phase = phase;
	}
	pub(super) fn checking_permission(&self) -> bool {
		self.progress.lock().unwrap().phase == MachinePhase::Permission
	}
	pub(super) fn begin_settlement<E>(&self, authority: &ClaimContext) -> Result<(), TaskError<E>> {
		// Permit settlement (if any) has ended. Losing the provider claim
		// here interrupts the invocation before any checkpoint can commit.
		if authority.is_lost() {
			self.phase(MachinePhase::Provider);
			return Err(TaskError::ClaimLost);
		}
		self.phase(MachinePhase::Checkpoint);
		Ok(())
	}
	pub(super) fn admit(&self, phase: MachinePhase) -> Result<(), ParanoidError> {
		if self.stop.is_cancellation_requested() {
			return Err(ParanoidError::runtime_stopped());
		}
		self.phase(phase);
		Ok(())
	}
	pub(super) async fn stop_before_admission(&self) {
		self.stop.wait_until_cancellation_requested().await;
		let phase = self.progress.lock().unwrap().phase;
		// Once admitted, only the supervisor may interrupt a managed step.
		// A lease revocation cannot turn it into a single-step invocation.
		if matches!(
			phase,
			MachinePhase::Admission | MachinePhase::Checkpoint | MachinePhase::Reserve
		) || (matches!(phase, MachinePhase::Atomic | MachinePhase::Provider)
			&& matches!(self.owner, StepOwner::Managed(_)))
		{
			std::future::pending::<()>().await;
		}
	}
}

struct Reports {
	sink: Option<mpsc::Sender<MachineWorkerIssue>>,
	summary: Mutex<MachineWorkerSummary>,
}

impl Reports {
	fn issue(&self, progress: Progress, failure: MachineWorkerFailure) -> MachineWorkerIssue {
		let issue = MachineWorkerIssue {
			instance: progress.instance,
			phase: progress.phase,
			delivery: progress.delivery,
			failure,
		};
		let mut summary = self.summary.lock().unwrap();
		summary.issues = summary.issues.saturating_add(1);
		if let Some(sink) = &self.sink
			&& sink.try_send(issue.clone()).is_err()
		{
			summary.undelivered_reports = summary.undelivered_reports.saturating_add(1);
		}
		summary.latest = Some(issue.clone());
		issue
	}

	fn finish_lane(
		&self,
		progress: Progress,
		joined: Result<Result<LaneExit, ParanoidError>, tokio::task::JoinError>,
	) {
		let failure = match joined {
			Ok(Ok(LaneExit::Drained)) => return,
			Ok(Ok(LaneExit::GraceExpired)) => MachineWorkerFailure::GraceExpired,
			Ok(Err(error)) => MachineWorkerFailure::Error(error.kind()),
			Err(error) if error.is_cancelled() => MachineWorkerFailure::GraceExpired,
			Err(_) => MachineWorkerFailure::Panic,
		};
		let issue = self.issue(progress, failure);
		self.summary.lock().unwrap().interrupted.push(issue);
	}

	fn record<E>(
		&self,
		control: &StepControl,
		result: std::thread::Result<Result<MachineRun, TaskError<E>>>,
	) -> ControlFlow<LaneExit, Delay> {
		let progress = control.progress.lock().unwrap().clone();
		let failure = match result {
			Ok(Ok(MachineRun::Idle)) => return ControlFlow::Continue(Delay::Idle),
			Ok(Ok(MachineRun::OutcomeUnknown(_))) => MachineWorkerFailure::OutcomeUnknown,
			Ok(Ok(outcome)) => {
				let mut summary = self.summary.lock().unwrap();
				let count = match outcome {
					MachineRun::Advanced(_) => &mut summary.advanced,
					MachineRun::Blocked(_) => &mut summary.blocked,
					MachineRun::Deferred(_) => &mut summary.deferred,
					MachineRun::Idle | MachineRun::OutcomeUnknown(_) => unreachable!(),
				};
				*count = count.saturating_add(1);
				// A blocked attempt can schedule immediate validation beyond
				// the pass cutoff. Run a new pass before sleeping.
				return ControlFlow::Continue(
					if matches!(outcome, MachineRun::Advanced(_) | MachineRun::Blocked(_)) {
						Delay::Progress
					} else {
						Delay::Continue
					},
				);
			}
			Ok(Err(error)) => {
				// A poll on another thread can finish synchronously after abort.
				// Only an interrupted callback belongs to the grace failure.
				// A checkpoint result, including a failed commit, stands on its own.
				if matches!(
					progress.phase,
					MachinePhase::Atomic | MachinePhase::Provider
				) && matches!(
					error.kind(),
					ParanoidErrorKind::ClaimLost | ParanoidErrorKind::RuntimeStopped
				) && error.rollback_error().is_none()
					&& *control.lease_stop.borrow()
				{
					return ControlFlow::Break(LaneExit::GraceExpired);
				}
				if error.kind() == ParanoidErrorKind::RuntimeStopped
					&& error.rollback_error().is_none()
					&& control.stop.is_cancellation_requested()
					&& matches!(
						progress.phase,
						MachinePhase::Selection
							| MachinePhase::Evaluation
							| MachinePhase::Permission
							| MachinePhase::Withdrawn
					) {
					return ControlFlow::Continue(Delay::Continue);
				}
				MachineWorkerFailure::Error(error.kind())
			}
			Err(_) => MachineWorkerFailure::Panic,
		};
		let delay = if progress.instance.is_none() {
			Delay::PollFailure
		} else {
			Delay::Continue
		};
		self.issue(progress, failure);
		ControlFlow::Continue(delay)
	}
}

enum Delay {
	Progress,
	Continue,
	Idle,
	PollFailure,
}

enum LaneExit {
	Drained,
	GraceExpired,
}

async fn supervise_lanes(
	mut lanes: WorkerTasks<Result<LaneExit, ParanoidError>, StepControl>,
	stop: RuntimeCancellationSignal,
	expire_leases: watch::Sender<bool>,
	shutdown_grace: Duration,
	reports: Arc<Reports>,
) -> MachineWorkerSummary {
	// A lane failure initiates shutdown. Every lane still contributes
	// its own result, including those interrupted during the drain.
	tokio::select! {
		biased;
		() = stop.wait_until_cancellation_requested() => {},
		joined = lanes.join_next() => {
			if let Some((control, result)) = joined {
				reports.finish_lane(control.progress.lock().unwrap().clone(), result);
			}
			stop.request_cancellation();
		}
	}
	let grace = tokio::time::sleep(shutdown_grace);
	tokio::pin!(grace);
	let mut aborting = false;
	while lanes.len() > 0 {
		tokio::select! {
			() = &mut grace, if !aborting => {
				// Revoke the lanes before signalling lease loss. A blocked
				// callback must be reported as interrupted by shutdown.
				lanes.abort_all();
				expire_leases.send_replace(true);
				aborting = true;
			}
			Some((control, joined)) = lanes.join_next() => {
				reports.finish_lane(control.progress.lock().unwrap().clone(), joined);
			}
		}
	}
	std::mem::take(&mut *reports.summary.lock().unwrap())
}

impl<M, C> PgMachine<M, C>
where
	C: Error + Send + Sync + 'static,
	M: Machine + Send + Sync + 'static,
	M::State: PartialEq + Send + Sync,
	M::Effect: PartialEq + Send + Sync,
	M::Signal: Send + Sync,
	M::Atomic: Send + Sync,
	M::Waitable: Send + Sync,
	M::Outcome: Send + Sync,
	M::Error: Send,
{
	/// Start supervised execution on this installation's executor. Both
	/// stop and runtime shutdown close local admission. They cannot retract
	/// an outgoing provider request. Unresolved attempts remain recoverable
	/// even after a worker panic, timeout or lost commit reply.
	/// During grace, an admitted atomic or waitable callback can continue
	/// Paranoid work on its borrowed transaction and the same runtime.
	/// Runtime shutdown rejects new operations through pools or other transactions.
	/// Failure of a polling lane stops the worker. Inspect
	/// [`MachineWorkerSummary::interrupted`] for every incomplete lane.
	pub fn start_worker(
		&self,
		config: MachineWorkerConfig,
		policy: impl MachinePolicy<M> + Send + Sync + 'static,
		actions: impl MachineActions<M> + Send + Sync + 'static,
	) -> Result<MachineWorkerHandle, ParanoidError> {
		let guard = self.work()?;
		crate::invalid_input::local_deadline("shutdown_grace", config.shutdown_grace)?;
		config.claim_duration.deadline()?;
		let stop = RuntimeCancellationSignal::worker(&self.ctx.lifecycle);
		let machine = self.clone();
		Ok(WorkerHandle::start(guard, stop.clone(), async move {
			let reports = Arc::new(Reports {
				sink: config.issues,
				summary: Mutex::default(),
			});
			let mut lanes = WorkerTasks::new();
			let (expire_leases, lease_stop) = watch::channel(false);
			let policy = Arc::new(policy);
			let actions = Arc::new(actions);
			for _ in 0..config.parallelism.get() {
				if stop.is_cancellation_requested() {
					break;
				}
				let control =
					StepControl::managed(stop.clone(), lease_stop.clone(), reports.clone());
				let lane = machine.clone();
				let policy = policy.clone();
				let actions = actions.clone();
				let reports = reports.clone();
				lanes.spawn(&machine.ctx.lifecycle, control.clone(), async move {
					let mut poll = MachinePoll::default();
					let mut made_progress = false;
					while !control.stop.is_cancellation_requested() {
						let result = AssertUnwindSafe(lane.run_step(
							&mut poll,
							config.claim_duration,
							&*policy,
							&*actions,
							&control,
							|result| reports.record(&control, Ok(result)),
						))
						.catch_unwind()
						.await
						.unwrap_or_else(|panic| reports.record::<()>(&control, Err(panic)));
						// A wake can make work due beyond this pass's fixed cutoff.
						// Finish the pass fairly and rescan before sleeping.
						made_progress |= poll.advanced_waiters();
						let delay = match result {
							ControlFlow::Break(exit) => return Ok(exit),
							ControlFlow::Continue(delay) => delay,
						};
						match delay {
							Delay::Progress => {
								made_progress = true;
								continue;
							}
							Delay::Continue => continue,
							Delay::Idle if std::mem::take(&mut made_progress) => continue,
							Delay::Idle | Delay::PollFailure => {}
						}
						control.begin();
						control.phase(MachinePhase::Idle);
						let idle = generate_jittered_acquire_retry_delay(
							config.idle_interval.as_duration(),
							None,
						)?;
						tokio::select! {
							_ = control.stop.wait_for_delay(idle) => {},
							() = lane.storage.wake_cursor.wait_for_wakeup(), if matches!(delay, Delay::Idle) && poll.wake_failure().is_none() => {},
						}
					}
					Ok::<_, ParanoidError>(LaneExit::Drained)
				});
			}
			Ok(supervise_lanes(lanes, stop, expire_leases, config.shutdown_grace, reports).await)
		}))
	}
}
