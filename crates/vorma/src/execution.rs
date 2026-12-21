//! Phase execution. Task middleware completes before the endpoint or view
//! phase starts. Each phase runs every handler concurrently and commits
//! contributions in declaration order. A redirect or a failure eagerly stops
//! only later positions; earlier positions keep contributing. A handler that
//! panics fails at its own position with status 500.

use std::any::Any;
use std::collections::HashMap;

use futures_util::future::{self, BoxFuture, FutureExt};
use http::StatusCode;
use serde_json::value::RawValue;
use tokio::sync::oneshot;
use tokio::task::{AbortHandle, JoinError, JoinSet};
use tracing::Instrument;
use vorma_contract::contract::{SPAN_API_ENDPOINT, SPAN_SERVER_VIEW_LOADER, SPAN_TASK_MIDDLEWARE};

use crate::access::CheckedReads;
use crate::outcome::{
	Contribution, HandlerLabel, Outcome, PublicError, Redirection, invalid_input_outcome,
};

/// One handler's work in a phase.
pub(crate) struct PhaseInvocation<Output = Outcome> {
	pub(crate) future: BoxFuture<'static, Output>,
	pub(crate) label: HandlerLabel,
}

/// Decoding and authorization produce a continuation that owns the typed
/// input and grant. Preflight never calls the loader or repeats a check.
pub(crate) enum ViewPreparation {
	ClientOnly,
	Authorized {
		validity: Option<CheckedReads>,
		loader: BoxFuture<'static, Outcome>,
	},
	InvalidInput,
	Rejected(StatusCode),
}

impl From<crate::AccessFailure> for ViewPreparation {
	fn from(failure: crate::AccessFailure) -> Self {
		Self::Rejected(crate::access::failure_status(failure))
	}
}

impl ViewPreparation {
	pub(crate) fn invalid_server_result(label: &HandlerLabel, problem: &str) -> Self {
		crate::outcome::report_invalid_server_result(label, problem);
		Self::Rejected(StatusCode::INTERNAL_SERVER_ERROR)
	}

	async fn run(self, gate: Option<StrictGate>) -> Outcome {
		let (validity, loader) = match self {
			Self::Authorized { validity, loader } => (validity, Some(loader)),
			Self::ClientOnly => (None, None),
			Self::InvalidInput => {
				if let Some(gate) = gate {
					gate.report(SuffixOutcome::Terminal);
				}
				return invalid_input_outcome();
			}
			Self::Rejected(status) => {
				if let Some(gate) = gate {
					gate.report(SuffixOutcome::Terminal);
				}
				return Outcome::failure_without_payload(status);
			}
		};
		if let Some(gate) = gate {
			match gate.permit(validity.as_ref()).await {
				Err(failure) => return failure.into(),
				Ok(LoadDecision::RejectUnknownKeys) => return invalid_input_outcome(),
				Ok(LoadDecision::Skip) => return Outcome::skipped_loader(),
				Ok(LoadDecision::Run) => {}
			}
		}
		match loader {
			Some(loader) => loader.await,
			None => Outcome::skipped_loader(),
		}
	}
}

/// A request or stream can end while a callback is suspended. Dropping
/// the owning future must cancel the callback even outside a full phase.
pub(crate) async fn run_isolated<T: Send + 'static>(
	label: &HandlerLabel,
	future: impl Future<Output = T> + Send + 'static,
) -> Result<T, JoinError> {
	let mut tasks = JoinSet::new();
	tasks.spawn(future.instrument(create_span(label)));
	tasks.join_next().await.expect("one isolated task")
}

impl PhaseInvocation<ViewPreparation> {
	/// Check access without running a loader. The caller already has an input
	/// rejection. Only an access or server failure can supersede it. Drop any
	/// grant inside the isolated task and cancel the check with its request.
	pub(crate) async fn check_access(self) -> Option<StatusCode> {
		let Self { future, label } = self;
		let check = future.map(|prepared| match prepared {
			ViewPreparation::ClientOnly
			| ViewPreparation::Authorized { .. }
			| ViewPreparation::InvalidInput => None,
			ViewPreparation::Rejected(status) => Some(status),
		});
		match run_isolated(&label, check).await {
			Ok(status) => status,
			Err(error) => {
				report_panic(&label, &*error.into_panic());
				Some(StatusCode::INTERNAL_SERVER_ERROR)
			}
		}
	}
}

pub(crate) struct StrictSearch {
	pub(crate) first: usize,
	pub(crate) label: HandlerLabel,
	pub(crate) keys: SearchKeys,
}

#[derive(Clone, Copy)]
pub(crate) enum SearchKeys {
	Known,
	Unknown,
}

#[derive(Clone, Copy)]
enum SuffixOutcome {
	Clear,
	Terminal,
}

enum LoadDecision {
	Run,
	Skip,
	RejectUnknownKeys,
}

/// All checks start concurrently. Invalid typed input and access failures
/// finish immediately and cancel later tasks. An authorized position waits
/// for the descendant outcome before applying strict search, with the
/// same timing for known and unknown keys. No request task owns both ends.
struct StrictGate {
	ancestor: Option<oneshot::Sender<SuffixOutcome>>,
	descendant: Option<oneshot::Receiver<SuffixOutcome>>,
	keys: SearchKeys,
}

impl StrictGate {
	fn report(self, decision: SuffixOutcome) {
		if let Some(ancestor) = self.ancestor {
			let _ = ancestor.send(decision);
		}
	}

	async fn permit(
		mut self,
		validity: Option<&CheckedReads>,
	) -> Result<LoadDecision, crate::AccessFailure> {
		let decision = self.wait_for_suffix(validity).await;
		let first = self.ancestor.is_none();
		let keys = self.keys;
		self.report(decision.unwrap_or(SuffixOutcome::Terminal));
		Ok(match (keys, decision?) {
			(SearchKeys::Unknown, SuffixOutcome::Clear) if first => LoadDecision::RejectUnknownKeys,
			(SearchKeys::Unknown, SuffixOutcome::Clear) => LoadDecision::Skip,
			_ => LoadDecision::Run,
		})
	}

	async fn wait_for_suffix(
		&mut self,
		validity: Option<&CheckedReads>,
	) -> Result<SuffixOutcome, crate::AccessFailure> {
		let decision = if let Some(descendant) = self.descendant.take() {
			let deadline = validity.and_then(|reads| reads.deadline.as_ref());
			let result = match deadline {
				Some(deadline) => deadline
					.run(descendant)
					.await
					.ok_or(crate::AccessFailure::Denied)?,
				None => descendant.await,
			};
			// A panicking task drops its sender and fails at its own position.
			result.unwrap_or(SuffixOutcome::Terminal)
		} else {
			SuffixOutcome::Clear
		};
		if let Some(reads) = validity {
			reads.current()?;
		}
		Ok(decision)
	}
}

/// Each server loader in the strict suffix, including a not-found loader,
/// reports a terminal outcome to the preceding one. A client-only strict layout
/// also needs a position to own its rejection.
pub(crate) fn prepare_view_phase(
	positions: Vec<Option<PhaseInvocation<ViewPreparation>>>,
	strict: Option<StrictSearch>,
) -> Vec<Option<PhaseInvocation>> {
	let mut phase = Vec::with_capacity(positions.len());
	let mut descendant = None;
	for (index, mut invocation) in positions.into_iter().enumerate().rev() {
		let mut gate = None;
		if let Some(strict) = &strict
			&& index >= strict.first
		{
			if invocation.is_none() && index == strict.first {
				invocation = Some(PhaseInvocation {
					label: strict.label.clone(),
					future: future::ready(ViewPreparation::ClientOnly).boxed(),
				});
			}
			if invocation.is_some() {
				let next = descendant.take();
				let ancestor = (index > strict.first).then(|| {
					let (sender, receiver) = oneshot::channel();
					descendant = Some(receiver);
					sender
				});
				gate = Some(StrictGate {
					ancestor,
					descendant: next,
					keys: strict.keys,
				});
			}
		}
		phase.push(invocation.map(|invocation| {
			PhaseInvocation {
				future: invocation
					.future
					.then(move |prepared| prepared.run(gate))
					.boxed(),
				label: invocation.label,
			}
		}));
	}
	phase.reverse();
	phase
}

/// A committed position.
pub(crate) enum Committed {
	/// The handler succeeded with or without output.
	Completed { output: Option<Box<RawValue>> },
	/// An endpoint produced a deferred stream.
	EventStream {
		pending: Box<crate::event_stream::PendingEventStream>,
	},
	/// The endpoint answered 304 without a body.
	NotModified,
	/// The position has no handler.
	NoHandler,
}

/// The first failed position of a phase.
pub(crate) struct FailedPosition {
	pub(crate) index: usize,
	pub(crate) status: StatusCode,
	pub(crate) public_error: Option<PublicError>,
}

pub(crate) enum PhaseResult {
	Completed {
		contribution: Contribution,
		positions: Vec<Committed>,
	},
	Redirect {
		contribution: Contribution,
		redirection: Redirection,
	},
	/// The failure's status, headers, and cookies are merged into the
	/// contribution. Later positions are stopped.
	Failed {
		contribution: Contribution,
		before: Vec<Committed>,
		failed: FailedPosition,
	},
}

fn create_span(label: &HandlerLabel) -> tracing::Span {
	let pattern = label.pattern();
	match label {
		HandlerLabel::TaskMiddleware(_) => {
			tracing::info_span!(SPAN_TASK_MIDDLEWARE, vorma.pattern = pattern)
		}
		HandlerLabel::ServerViewLoader(_) => {
			tracing::info_span!(SPAN_SERVER_VIEW_LOADER, vorma.pattern = pattern)
		}
		HandlerLabel::ApiEndpoint(_) => {
			tracing::info_span!(SPAN_API_ENDPOINT, vorma.pattern = pattern)
		}
	}
}

fn describe_panic(payload: &(dyn Any + Send)) -> &str {
	payload
		.downcast_ref::<&str>()
		.copied()
		.or_else(|| payload.downcast_ref::<String>().map(String::as_str))
		.unwrap_or("a non-text panic payload")
}

/// A panic is a defect: the position fails with status 500 and no payload.
fn report_panic(label: &HandlerLabel, payload: &(dyn Any + Send)) {
	tracing::error!(
		handler = label.span_name(),
		pattern = label.pattern(),
		panic = describe_panic(payload),
		"Vorma handler panicked",
	);
}

/// Positions commit in order, including positions without a handler.
/// The committed prefix therefore uses the same indices as the input.
enum PhasePosition {
	/// The position has no handler.
	NoHandler,
	/// The position's handler runs in a task.
	Running {
		label: HandlerLabel,
		abort: AbortHandle,
	},
	/// The position's handler finished and waits for the earlier positions
	/// to commit.
	Ready { outcome: Outcome },
	/// An earlier terminal outcome made this position irrelevant.
	Cancelled,
	/// The position's contribution is merged.
	Committed,
}

/// Runs one phase. `initial` holds the contributions committed before it.
pub(crate) async fn run_phase(
	positions: Vec<Option<PhaseInvocation>>,
	initial: Contribution,
) -> PhaseResult {
	let count = positions.len();
	let mut tasks = JoinSet::new();
	let mut task_indexes = HashMap::new();
	// Run even a single handler in a separate Tokio task so that the handler
	// cannot read the host's task-local values.
	let mut positions: Vec<_> = positions
		.into_iter()
		.enumerate()
		.map(|(index, invocation)| match invocation {
			None => PhasePosition::NoHandler,
			Some(invocation) => {
				let span = create_span(&invocation.label);
				let abort = tasks.spawn(invocation.future.instrument(span));
				task_indexes.insert(abort.id(), index);
				PhasePosition::Running {
					label: invocation.label,
					abort,
				}
			}
		})
		.collect();

	let mut contribution = initial;
	let mut committed = Vec::with_capacity(count);
	let mut next = 0;
	let mut relevant_end = count;
	loop {
		while next < count {
			if matches!(positions[next], PhasePosition::Running { .. }) {
				break;
			}
			let outcome = match std::mem::replace(&mut positions[next], PhasePosition::Committed) {
				PhasePosition::NoHandler => None,
				PhasePosition::Ready { outcome } => Some(outcome),
				PhasePosition::Running { .. } => unreachable!("a running position waits above"),
				PhasePosition::Cancelled => {
					unreachable!("a cancelled position follows an earlier terminal outcome")
				}
				PhasePosition::Committed => unreachable!("each position commits once"),
			};
			match outcome {
				None => committed.push(Committed::NoHandler),
				Some(Outcome::Continue {
					contribution: later,
					output,
				}) => {
					contribution.merge(later);
					committed.push(Committed::Completed { output });
				}
				Some(Outcome::EventStream {
					contribution: later,
					pending,
				}) => {
					contribution.merge(later);
					committed.push(Committed::EventStream { pending });
				}
				Some(Outcome::NotModified {
					contribution: later,
				}) => {
					contribution.merge(later);
					committed.push(Committed::NotModified);
				}
				Some(Outcome::Redirect {
					contribution: later,
					redirection,
				}) => {
					contribution.merge(later);
					return PhaseResult::Redirect {
						contribution,
						redirection: *redirection,
					};
				}
				Some(Outcome::Failure {
					contribution: mut later,
					status,
					public_error,
				}) => {
					later.status = Some(status);
					contribution.merge(later);
					return PhaseResult::Failed {
						contribution,
						before: committed,
						failed: FailedPosition {
							index: next,
							status,
							public_error,
						},
					};
				}
			}
			next += 1;
		}
		if next == count {
			return PhaseResult::Completed {
				contribution,
				positions: committed,
			};
		}
		let Some(joined) = tasks.join_next_with_id().await else {
			unreachable!("an uncommitted position with a handler has a running task");
		};
		let (id, outcome) = match joined {
			Ok((id, outcome)) => (id, Ok(outcome)),
			Err(error) => (error.id(), Err(error)),
		};
		let index = task_indexes
			.remove(&id)
			.expect("each joined task has a position");
		let label = match &positions[index] {
			PhasePosition::Cancelled => continue,
			PhasePosition::Running { label, .. } => label,
			PhasePosition::NoHandler | PhasePosition::Ready { .. } | PhasePosition::Committed => {
				unreachable!("each task completes its running position once")
			}
		};
		let outcome = match outcome {
			Ok(outcome) => outcome,
			Err(error) if error.is_cancelled() => {
				unreachable!("only positions after a terminal outcome are cancelled");
			}
			Err(error) => {
				report_panic(label, &*error.into_panic());
				Outcome::internal_server_error()
			}
		};
		if outcome.is_terminal() {
			// Drop buffered results as well as cancelling running handlers.
			// An earlier handler can still take arbitrarily long to finish.
			for position in &mut positions[index + 1..relevant_end] {
				if let PhasePosition::Running { abort, .. } = position {
					abort.abort();
				}
				*position = PhasePosition::Cancelled;
			}
			relevant_end = index + 1;
		}
		positions[index] = PhasePosition::Ready { outcome };
	}
}
