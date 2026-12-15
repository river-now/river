use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Why a non-waiting [`PgThrottler::try_run_task`](crate::fleet::PgThrottler::try_run_task) call
/// denied admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThrottlerDenial {
	/// The rate or concurrency limit denied the run.
	Throttled {
		/// Suggested wait before retrying when the rate limit denied the run.
		retry_after: Option<Duration>,
	},
	/// The circuit breaker is open, so the run did not execute.
	CircuitOpen,
}

/// Result of recording a task outcome and releasing its permits. A failed or
/// uncertain settlement never changes whether the caller's task ran.
#[derive(Debug)]
pub enum ThrottlerSettlement {
	/// No circuit was configured. See the separate permit release report.
	NoCircuit,
	/// The circuit accepted the task outcome, even if the slot was lost.
	Recorded,
	/// The circuit that admitted this task no longer accepted its outcome.
	Superseded,
	/// Settlement failed before commit. A separate cleanup can still release the permits.
	Failed(crate::ParanoidError),
	/// The settlement transaction may have committed. Repeating the task could duplicate work.
	CommitUnknown(crate::ParanoidError),
}

/// A completed throttled task and its independent settlement report.
#[derive(Debug)]
#[non_exhaustive]
pub struct ThrottlerTaskResult<T, E> {
	/// The caller's result, preserved even if settlement failed.
	pub task: Result<T, E>,
	/// Whether a loss of authority was detected.
	pub hold: crate::fleet::ClaimHold,
	/// Whether release of the complete claim was confirmed.
	pub release: crate::fleet::ClaimRelease,
	/// Whether the task outcome was accepted or settlement failed.
	pub settlement: ThrottlerSettlement,
}

/// Task outcome to apply when releasing a Fleet throttler permit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ThrottlerTaskOutcome {
	/// The protected task did not execute.
	NotExecuted,
	/// The protected task executed successfully.
	Succeeded,
	/// The protected task executed and should count as a circuit-breaker failure.
	Failed,
}

/// State of a Fleet circuit breaker.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum CircuitState {
	/// The circuit is closed and permits normal executions.
	Closed,
	/// The circuit is open and rejects executions until recovery allows a single probe.
	Open,
	/// A single recovery probe is currently in flight while the circuit is half-open.
	HalfOpen,
}

/// Current diagnostic snapshot of a Fleet throttler.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ThrottlerStatus {
	pub(super) available_tokens: f64,
	pub(super) available_whole_tokens: u64,
	pub(super) rate_capacity: f64,
	pub(super) current_concurrency: u32,
	pub(super) concurrency_capacity: u32,
	pub(super) circuit_state: CircuitState,
	pub(super) consecutive_failures: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedThrottlerRateLimit {
	pub(super) capacity: u32,
	pub(super) tokens_per_interval: u32,
	pub(super) interval_micros: i64,
}

impl ThrottlerStatus {
	/// Returns available rate-limit tokens (exact whole tokens plus fractional progress).
	pub fn available_tokens(&self) -> f64 {
		self.available_tokens
	}

	/// Returns the exact integer number of whole rate-limit tokens currently available.
	pub fn available_whole_tokens(&self) -> u64 {
		self.available_whole_tokens
	}

	/// Returns maximum rate-limit tokens.
	pub fn rate_capacity(&self) -> f64 {
		self.rate_capacity
	}

	/// Returns the current number of live concurrency slots.
	pub fn current_concurrency(&self) -> u32 {
		self.current_concurrency
	}

	/// Returns the maximum configured concurrency.
	pub fn concurrency_capacity(&self) -> u32 {
		self.concurrency_capacity
	}

	/// Returns the circuit state.
	pub fn circuit_state(&self) -> CircuitState {
		self.circuit_state
	}

	/// Returns the current consecutive failure count.
	pub fn consecutive_failures(&self) -> u32 {
		self.consecutive_failures
	}
}

impl ResolvedThrottlerRateLimit {
	pub(crate) fn capacity(self) -> u32 {
		self.capacity
	}

	pub(crate) fn tokens_per_interval(self) -> u32 {
		self.tokens_per_interval
	}

	pub(crate) fn interval_micros(self) -> i64 {
		self.interval_micros
	}
}
