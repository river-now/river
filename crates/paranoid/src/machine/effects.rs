//! The committed request survives every uncertain dispatch. Local timers
//! can only withdraw authority. PostgreSQL checks the capability and time
//! again under the row lock before either renewal or settlement.
use super::actions::check_expiry;
use super::codec::{Binding, Payload};
use super::managed::StepControl;
use super::worker::{Execution, Locked, SelectedStep};
use super::*;
use crate::db::Tx;
use crate::db::audited_sql::PgClockMicrosSql;
use crate::fleet::throttler::{ProviderAdmission, ProviderPermit};
use crate::fleet::{
	ClaimContext, ClaimDuration, ClaimRelease, ClaimStatus, FencingToken, ThrottlerTaskResult,
};
use crate::{TaskClaimRelease, TaskError};
use primitives_rs::coherence::LocalDeadline;
use primitives_rs::secret_bytes::SecretToken32;
use primitives_rs::state_machine::{AttemptId, EffectAttempt, Event, OperationId, Recovery};
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

/// Public context for one provider invocation. None of these values grants
/// authority to settle or renew the claim.
#[derive(Clone, Debug)]
pub struct ExternalClaim {
	/// The instance that requested this effect.
	pub instance: MachineInstance,
	/// Whether this callback can send a request or only inspect it.
	pub action: ExternalAction,
	permit: Option<Arc<ClaimContext>>,
	/// Behavior that owns this request.
	pub behavior_version: BehaviorVersion,
	/// Use the logical operation ID as the provider's idempotency key.
	/// The attempt ID identifies this invocation or lookup. It does not
	/// identify which request reached the provider.
	pub attempt: EffectAttempt,
	/// Increasing within this installation's machine effects. An external
	/// service can use this to reject requests from stale owners.
	pub fencing_token: FencingToken,
}

impl ExternalClaim {
	/// Also observe this independent loss signal during I/O when gated.
	/// A renewable circuit probe on this worker's runtime can renew through
	/// shutdown grace. A permit on a different runtime follows that runtime's
	/// shutdown. The fixed concurrency hold can expire during normal work or
	/// shutdown. The provider must tolerate overlap after loss.
	pub fn permit(&self) -> Option<&ClaimContext> {
		self.permit.as_deref()
	}
}

/// Report only a confirmed outcome as settled.
pub enum ExternalResult<O> {
	/// The provider confirmed the logical operation's result, which can
	/// include a domain failure. Include any provider evidence about an
	/// individual attempt in the result. A reply to a retry or lookup
	/// can describe an effect of a different attempt.
	Settled(O),
	/// The request may have taken effect. Recover under the declared policy.
	Unknown,
}

/// Admission and release evidence from a requested provider gate.
#[must_use]
#[derive(Debug)]
pub enum GatedEffect {
	/// The provider callback ran. Inspect the task and settlement separately.
	Ran(ThrottlerTaskResult<(), ()>),
	/// The provider was unavailable. The request remains pending, with no
	/// new evidence of delivery. The worker is free for other instances.
	Busy {
		/// Throttling or circuit decision.
		denial: crate::fleet::ThrottlerDenial,
		/// Database-clock retry delay.
		retry_after: std::time::Duration,
	},
	/// The machine or gate stopped, or the machine lost authority while waiting.
	/// An in-flight permit attempt can still commit and require background cleanup.
	Stopped,
	/// The gate did not confirm acquisition. The provider callback never ran.
	/// An in-flight permit attempt can still have committed.
	AcquisitionFailed(crate::ParanoidErrorKind),
	/// Single-step shutdown interrupted the provider callback. Delivery
	/// remains possible and tracked permit cleanup runs independently.
	Interrupted,
	/// The gate granted admission, but the invocation never started.
	NotStarted {
		/// Whether PostgreSQL confirmed release. Unconfirmed includes
		/// cleanup still in progress after a lost machine commit reply.
		release: ClaimRelease,
	},
}

pub(super) enum GateCompletion {
	Report {
		report_fn: Arc<dyn Fn(GatedEffect) + Send + Sync>,
		outcome: GatedEffect,
	},
	ReleaseUnused {
		permit: ProviderPermit,
		report_fn: Arc<dyn Fn(GatedEffect) + Send + Sync>,
	},
}

impl MachinePoll {
	pub(super) async fn complete_step<E, R>(
		&mut self,
		control: &StepControl,
		result: Result<MachineRun, TaskError<E>>,
		gate: Option<GateCompletion>,
		record_step_fn: impl FnOnce(Result<MachineRun, TaskError<E>>) -> R,
	) -> R {
		let unknown_machine_commit = result
			.as_ref()
			.is_err_and(TaskError::commit_outcome_is_unknown);
		// Freeze the step's outcome once. Neither a stalled release nor a
		// shutdown requested by the gate observer can change what happened.
		let recorded = record_step_fn(result);
		match gate {
			None => {}
			Some(GateCompletion::Report { report_fn, outcome }) => {
				self.report_gate(control, report_fn, outcome)
			}
			Some(GateCompletion::ReleaseUnused { permit, report_fn }) => {
				// Do not delay returning an ambiguous commit to a single-step
				// caller on an unrelated permit lock. Its guard owns cleanup.
				let release = if unknown_machine_commit {
					drop(permit);
					ClaimRelease::Unconfirmed
				} else {
					control.phase(MachinePhase::PermitSettlement);
					permit.release().await
				};
				self.report_gate(control, report_fn, GatedEffect::NotStarted { release });
			}
		};
		recorded
	}
}

struct Authority {
	ctx: Arc<RuntimeContext>,
	storage: Arc<Storage>,
	instance: MachineInstance,
	attempt_id: AttemptId,
	possible_deliveries: DispatchHistory,
	token: SecretToken32,
	duration: ClaimDuration,
}

/// The invocation and its renewal task each own a guard. Either ending
/// revokes every retained context, even if the other task is still running.
#[derive(Clone)]
struct LocalClaimGuard(watch::Sender<ClaimStatus>);

impl LocalClaimGuard {
	fn renew_until(&self, next: Instant) -> bool {
		// Serialize renewal with revocation and local expiry. Neither can
		// be undone by a delayed database response.
		self.0.send_if_modified(|observed| {
			let ClaimStatus::Held {
				usable_until: Some(local_deadline),
			} = *observed
			else {
				return false;
			};
			if Instant::now() >= local_deadline.min(next) {
				return false;
			}
			*observed = ClaimStatus::Held {
				usable_until: Some(next),
			};
			true
		})
	}
}

impl Drop for LocalClaimGuard {
	fn drop(&mut self) {
		self.0.send_replace(ClaimStatus::Lost);
	}
}

pub(super) struct Dispatch<E> {
	authority: Arc<Authority>,
	claim: ExternalClaim,
	request: E,
	local_deadline: Instant,
}

impl Authority {
	fn verifier(&self) -> [u8; 32] {
		crate::capability::verifier(self.token.expose_secret(), c::MACHINE_CAPABILITY)
	}

	async fn renew(&self) -> Result<Option<Instant>, ParanoidError> {
		let label = c::MACHINE_RENEW_LABEL;
		self.ctx
			.write(&self.ctx.background_pool, label, async |tx| {
				self.storage.check_protocol(tx).await?;
				// Read the verifier in a fresh statement after acquiring the
				// checkpoint. A concurrent recovery may have replaced the attempt.
				let sql = audited_sql!(
					"SELECT 1 FROM {machines} WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 AND generation OPERATOR(pg_catalog.=) $3 FOR UPDATE",
					machines = &self.storage.machines
				);
				if tx
					.fetch_optional_as::<(i32,)>(
						label,
						owned_portable_query(sql)
							.bind_validated(self.instance.kind.as_bytes())
							.bind_validated(self.instance.id.as_bytes().as_slice())
							.bind_validated(self.instance.generation.as_bytes().as_slice()),
					)
					.await?
					.is_none()
				{
					return Ok(None);
				}
				let sql = audited_sql!(
					"WITH observation AS MATERIALIZED (SELECT {clock} AS now_micros) \
				 UPDATE {machines} AS m SET due_at=now_micros OPERATOR(pg_catalog.+) $4 FROM observation, {attempts} a \
				 WHERE m.kind OPERATOR(pg_catalog.=) $1 AND m.id OPERATOR(pg_catalog.=) $2 \
				 AND a.kind OPERATOR(pg_catalog.=) m.kind AND a.id OPERATOR(pg_catalog.=) m.id \
				 AND a.verifier OPERATOR(pg_catalog.=) $3 AND m.attempt_id OPERATOR(pg_catalog.=) $5 \
				 AND NOT m.ready AND m.due_at OPERATOR(pg_catalog.>) now_micros",
					machines = &self.storage.machines,
					attempts = &self.storage.attempts,
					clock = &PgClockMicrosSql,
				);
				let local_deadline = self.duration.deadline()?;
				let result = tx
					.exec(
						label,
						owned_portable_query(sql)
							.bind_validated(self.instance.kind.as_bytes())
							.bind_validated(self.instance.id.as_bytes().as_slice())
							.bind_validated(self.verifier().as_slice())
							.bind_validated(self.duration.positive_micros())
							.bind_validated(self.attempt_id.0.as_slice()),
					)
					.await?;
				Ok((result.rows_affected() == 1).then_some(local_deadline))
			})
			.await
	}

	async fn monitor(
		self: Arc<Self>,
		mut local_deadline: Instant,
		claim: LocalClaimGuard,
		mut observed: watch::Receiver<ClaimStatus>,
		mut shutdown: watch::Receiver<bool>,
	) {
		let interval = self.duration.as_duration() / 3;
		let renewal_at = |expiry: Instant| {
			expiry
				.checked_sub(self.duration.as_duration() - interval)
				.unwrap_or_else(Instant::now)
		};
		let mut heartbeat = renewal_at(local_deadline);
		loop {
			let renewal = async {
				sleep_until(heartbeat).await;
				self.renew().await
			};
			tokio::select! {
				biased;
				_ = observed.wait_for(|status| status.is_lost()) => break,
				_ = shutdown.wait_for(|stopping| *stopping) => break,
				() = sleep_until(local_deadline) => break,
				result = renewal => {
					let next = match result {
						Ok(Some(next)) => next,
						Err(error) if error.permits_worker_retry() => {
							// The same verifier can renew again even if the previous
							// COMMIT reply was lost. Only a confirmed renewal extends
							// local authority. The prior deadline still bounds the retry.
							heartbeat = Instant::now().checked_add(interval).unwrap_or(local_deadline);
							continue;
						}
						Ok(None) | Err(_) => break,
					};
					if !claim.renew_until(next) {
						break;
					}
					local_deadline = next;
					heartbeat = renewal_at(local_deadline);
				}
			}
		}
	}
}

impl Authority {
	/// Acquire the checkpoint before consulting the attempt. A single
	/// snapshot across both rows could see a superseded verifier.
	async fn lock<M: Machine, C: Error + Send + Sync + 'static>(
		&self,
		machine: &PgMachine<M, C>,
		tx: &mut Tx<'_, Write>,
	) -> Result<(Locked<M::State>, i64), TaskError<M::Error>> {
		let label = c::MACHINE_SETTLE_LABEL;
		let kind = self.instance.kind.as_bytes();
		let id = self.instance.id;
		let sql = audited_sql!(
			"SELECT revision,behavior,state_version,checkpoint,due_at FROM {machines} \
			 WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 AND generation OPERATOR(pg_catalog.=) $3 \
			 AND attempt_id OPERATOR(pg_catalog.=) $4 AND NOT ready FOR UPDATE",
			machines = &self.storage.machines,
		);
		let Some((revision, behavior, version, Bytea(bytes), deadline_micros)) = tx
			.fetch_optional_as::<(Bytea, i64, i32, Bytea, i64)>(
				label,
				owned_portable_query(sql)
					.bind_validated(kind)
					.bind_validated(id.as_bytes().as_slice())
					.bind_validated(self.instance.generation.as_bytes().as_slice())
					.bind_validated(self.attempt_id.0.as_slice()),
			)
			.await?
		else {
			return Err(TaskError::ClaimLost);
		};
		let sql = audited_sql!(
			"SELECT 1 FROM {attempts} WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 \
			 AND verifier OPERATOR(pg_catalog.=) $3 AND $4 OPERATOR(pg_catalog.>) {clock}",
			attempts = &self.storage.attempts,
			clock = &PgClockMicrosSql
		);
		if tx
			.fetch_optional_as::<(i32,)>(
				label,
				owned_portable_query(sql)
					.bind_validated(kind)
					.bind_validated(id.as_bytes().as_slice())
					.bind_validated(self.verifier().as_slice())
					.bind_validated(deadline_micros),
			)
			.await?
			.is_none()
		{
			return Err(TaskError::ClaimLost);
		}
		let snapshot = machine.decode_snapshot(
			id,
			MachineRevision::from_stored(revision)?,
			behavior,
			version,
			&bytes,
		)?;
		Ok((
			Locked {
				id,
				generation: self.instance.generation,
				snapshot,
				wait_generation: None,
				max_checkpoint_bytes: None,
				outstanding_attempt_id: Some(self.attempt_id),
			},
			deadline_micros,
		))
	}

	/// Called only after lock(). The fresh clock check fences all work
	/// including application callbacks executed under the checkpoint lock.
	async fn record(
		&self,
		tx: &mut Tx<'_, Write>,
		deadline_micros: i64,
		history: Option<DispatchHistory>,
	) -> Result<(), ParanoidError> {
		let sql = audited_sql!(
			"UPDATE {attempts} SET first_dispatch=$5,last_dispatch=$6 \
			 WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 \
			 AND verifier OPERATOR(pg_catalog.=) $3 AND $4 OPERATOR(pg_catalog.>) {clock}",
			attempts = &self.storage.attempts,
			clock = &PgClockMicrosSql
		);
		let updated = tx
			.exec(
				c::MACHINE_DISPATCH_LABEL,
				owned_portable_query(sql)
					.bind_validated(self.instance.kind.as_bytes())
					.bind_validated(self.instance.id.as_bytes().as_slice())
					.bind_validated(self.verifier().as_slice())
					.bind_validated(deadline_micros)
					.bind_validated(history.as_ref().map(|e| e.first_attempt_id.0.as_slice()))
					.bind_validated(history.as_ref().map(|e| e.latest_attempt_id.0.as_slice())),
			)
			.await?;
		if updated.rows_affected() != 1 {
			return Err(ParanoidError::claim_lost(
				"machine dispatch authority expired",
			));
		}
		Ok(())
	}

	/// Revoke ownership at the same instant as returning the request to
	/// the scheduler. A delayed retry is a timer, never a renewable lease.
	async fn release(
		&self,
		tx: &mut Tx<'_, Write>,
		retry_after: Option<std::time::Duration>,
	) -> Result<(), ParanoidError> {
		let delay_micros = retry_after
			.filter(|delay| !delay.is_zero())
			.map(|delay| {
				if delay > c::MAX_DATABASE_DELAY {
					return Err(ParanoidError::invalid_input(
						"retry_interval",
						"provider retry interval exceeds PostgreSQL's clock domain",
					));
				}
				primitives_rs::time::duration_to_ceil_micros_i64(delay).map_err(|_| {
					ParanoidError::invalid_input(
						"retry_interval",
						"provider retry interval exceeds PostgreSQL's clock domain",
					)
				})
			})
			.transpose()?;
		let sql = audited_sql!(
			"WITH observation AS MATERIALIZED (SELECT {clock} AS now_micros), \
			 retired AS (UPDATE {attempts} SET verifier=NULL WHERE kind OPERATOR(pg_catalog.=) $1 \
			 AND id OPERATOR(pg_catalog.=) $2 AND verifier OPERATOR(pg_catalog.=) $3 RETURNING kind,id) \
			 UPDATE {machines} AS m SET ready=($5::pg_catalog.int8 IS NULL), \
			 due_at=now_micros OPERATOR(pg_catalog.+) COALESCE($5::pg_catalog.int8,0) FROM retired,observation \
			 WHERE m.kind OPERATOR(pg_catalog.=) retired.kind AND m.id OPERATOR(pg_catalog.=) retired.id \
			 AND m.attempt_id OPERATOR(pg_catalog.=) $4 AND NOT m.ready AND m.due_at OPERATOR(pg_catalog.>) now_micros",
			machines = &self.storage.machines,
			attempts = &self.storage.attempts,
			clock = &PgClockMicrosSql,
		);
		let released = tx
			.exec(
				c::MACHINE_SETTLE_LABEL,
				owned_portable_query(sql)
					.bind_validated(self.instance.kind.as_bytes())
					.bind_validated(self.instance.id.as_bytes().as_slice())
					.bind_validated(self.verifier().as_slice())
					.bind_validated(self.attempt_id.0.as_slice())
					.bind_validated(delay_micros),
			)
			.await?;
		if released.rows_affected() != 1 {
			return Err(ParanoidError::claim_lost(
				"machine release authority expired",
			));
		}
		Ok(())
	}

	async fn finish(
		&self,
		tx: &mut Tx<'_, Write>,
		deadline_micros: i64,
	) -> Result<(), ParanoidError> {
		tx.finalize_writes().await?;
		let sql = audited_sql!(
			"DELETE FROM {attempts} WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 \
			 AND verifier OPERATOR(pg_catalog.=) $3 AND $4 OPERATOR(pg_catalog.>) {clock}",
			attempts = &self.storage.attempts,
			clock = &PgClockMicrosSql
		);
		let deleted = tx
			.exec(
				c::MACHINE_SETTLE_LABEL,
				owned_portable_query(sql)
					.bind_validated(self.instance.kind.as_bytes())
					.bind_validated(self.instance.id.as_bytes().as_slice())
					.bind_validated(self.verifier().as_slice())
					.bind_validated(deadline_micros),
			)
			.await?;
		if deleted.rows_affected() != 1 {
			return Err(ParanoidError::claim_lost(
				"machine settlement authority expired",
			));
		}
		Ok(())
	}
}

impl<M: Machine<State: PartialEq, Effect: PartialEq>, C: Error + Send + Sync + 'static>
	PgMachine<M, C>
{
	pub(super) async fn dispatch(
		&self,
		tx: &mut Tx<'_, Write>,
		selected: SelectedStep<'_, M::State>,
		effect: M::Effect,
		recovery: Recovery,
		policy: &impl MachinePolicy<M>,
	) -> Result<Execution<M::Effect>, TaskError<M::Error>> {
		let SelectedStep {
			active,
			locked,
			control,
			duration,
			..
		} = selected;
		let label = c::MACHINE_DISPATCH_LABEL;
		let id = locked.id;
		let instance = self.address(locked);
		let kind = self.kind.as_bytes();
		let behavior = locked.snapshot.behavior_version;
		let mut digest = blake3::Hasher::new_derive_key(c::MACHINE_OPERATION_ID);
		digest.update(self.ctx.installation_id.as_bytes());
		digest.update(kind);
		digest.update(id.as_bytes());
		digest.update(locked.generation.as_bytes());
		digest.update(locked.snapshot.revision.0.as_bytes());
		let operation_id =
			OperationId(stored_id(&digest.finalize().as_bytes()[..16])?.into_bytes());
		let binding = Binding {
			id,
			behavior,
			payload: Payload::Request(operation_id),
		};
		let sql = audited_sql!(
			"SELECT operation_id,idempotent,request,effect_version,first_dispatch,last_dispatch FROM {attempts} \
			 WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2",
			attempts = &self.storage.attempts
		);
		let prior = tx
			.fetch_optional_as::<(Bytea, bool, Bytea, i32, Option<Bytea>, Option<Bytea>)>(
				label,
				owned_portable_query(sql)
					.bind_validated(kind)
					.bind_validated(id.as_bytes().as_slice()),
			)
			.await?;
		let idempotent = recovery == Recovery::Idempotent;
		let (payload, version, request, history) = match (locked.outstanding_attempt_id, prior) {
			(None, None) => {
				let (payload, request) =
					self.encode(self.config.effect.codec()?, binding, active, &effect, None)?;
				(
					payload,
					active.effect.as_ref().ok_or_else(invalid_row)?.version,
					request,
					None,
				)
			}
			(Some(_), Some((Bytea(operation), can_repeat, Bytea(bytes), version, first, last))) => {
				if operation != operation_id.0 || can_repeat != idempotent {
					return Err(invalid_row().into());
				}
				let history = match (first, last) {
					(None, None) => None,
					(Some(Bytea(first)), Some(Bytea(last))) => Some(DispatchHistory {
						operation_id,
						first_attempt_id: AttemptId(stored_id(&first)?.into_bytes()),
						latest_attempt_id: AttemptId(stored_id(&last)?.into_bytes()),
					}),
					_ => return Err(invalid_row().into()),
				};
				control.evidence(history);
				let request = self.decode(self.config.effect.codec()?, binding, version, &bytes)?;
				if request != effect {
					return Err(ParanoidError::invalid_state(
						"pinned behavior changed an outstanding machine request",
					)
					.into());
				}
				(bytes, version, request, history)
			}
			_ => return Err(invalid_row().into()),
		};
		control.phase(MachinePhase::Permission);
		let action = ExternalAction::for_request(recovery, history, |evidence| {
			policy.recovery(&instance, &request, evidence)
		});
		let attempt = EffectAttempt {
			operation_id,
			attempt_id: AttemptId(new_id()?.into_bytes()),
		};
		let possible_deliveries = action
			.possible_deliveries(attempt)
			.map_err(|_| invalid_row())?;
		let permission = self
			.authorize(
				tx,
				locked,
				policy,
				AuthorizedAction::External {
					request: &request,
					attempt,
					action,
					check: ExternalCheck::Reserve,
				},
			)
			.await?;
		if matches!(permission, Authorization::Deferred)
			|| (history.is_some() && matches!(permission, Authorization::Denied(_)))
		{
			return Ok(Execution::Complete(MachineRun::Deferred(id)));
		}
		if locked.outstanding_attempt_id.is_some() {
			let sql = audited_sql!(
				"DELETE FROM {attempts} WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2",
				attempts = &self.storage.attempts
			);
			tx.exec(
				label,
				owned_portable_query(sql)
					.bind_validated(kind)
					.bind_validated(id.as_bytes().as_slice()),
			)
			.await?;
		}
		if let Authorization::Denied(outcome) = permission {
			control.phase(MachinePhase::Checkpoint);
			self.transition(tx, active, locked, Event::Denied(outcome))
				.await?;
			return Ok(Execution::Complete(MachineRun::Advanced(id)));
		}
		control.admit(MachinePhase::Reserve)?;
		let authority = Arc::new(Authority {
			ctx: self.ctx.clone(),
			storage: self.storage.clone(),
			instance: instance.clone(),
			attempt_id: attempt.attempt_id,
			possible_deliveries,
			duration,
			token: SecretToken32::generate().map_err(|error| {
				ParanoidError::internal_with_source("machine capability generation failed", error)
			})?,
		});
		let sql = audited_sql!(
			"WITH granted AS (INSERT INTO {attempts} (kind,id,operation_id,verifier,idempotent,request,effect_version,first_dispatch,last_dispatch) \
			 VALUES ($1,$2,$4,$5,$6,$7,$8,$10,$11) RETURNING fence) UPDATE {machines} SET attempt_id=$3,ready=FALSE,due_at={clock} OPERATOR(pg_catalog.+) $9 \
			 FROM granted WHERE kind OPERATOR(pg_catalog.=) $1 AND id OPERATOR(pg_catalog.=) $2 RETURNING granted.fence",
			attempts = &self.storage.attempts,
			machines = &self.storage.machines,
			clock = &PgClockMicrosSql
		);
		let local_deadline = duration.deadline()?;
		let fence: i64 = tx
			.fetch_one_scalar(
				label,
				owned_portable_query(sql)
					.bind_validated(kind)
					.bind_validated(id.as_bytes().as_slice())
					.bind_validated(attempt.attempt_id.0.as_slice())
					.bind_validated(operation_id.0.as_slice())
					.bind_validated(authority.verifier().as_slice())
					.bind_validated(idempotent)
					.bind_validated(payload.as_slice())
					.bind_validated(version)
					.bind_validated(duration.positive_micros())
					.bind_validated(history.as_ref().map(|e| e.first_attempt_id.0.as_slice()))
					.bind_validated(history.as_ref().map(|e| e.latest_attempt_id.0.as_slice())),
			)
			.await?;
		check_expiry(tx, permission.expiry_micros()).await?;
		let claim = ExternalClaim {
			instance,
			action,
			behavior_version: behavior,
			attempt,
			fencing_token: FencingToken::from_native(fence)?,
			permit: None,
		};
		Ok(Execution::Dispatch(Dispatch {
			authority,
			claim,
			request,
			local_deadline,
		}))
	}

	async fn preflight(
		&self,
		dispatch: &Dispatch<M::Effect>,
		policy: &impl MachinePolicy<M>,
		control: &StepControl,
	) -> Result<Admission, TaskError<M::Error>> {
		let Dispatch {
			authority,
			claim,
			request,
			..
		} = dispatch;
		let id = claim.instance.id;
		self.ctx
			.write(&self.ctx.app_pool, c::MACHINE_DISPATCH_LABEL, async |tx| {
				let active = self.admit(tx).await?;
				let (locked, deadline_micros) = authority.lock(self, tx).await?;
				let permission = self
					.authorize(
						tx,
						&locked,
						policy,
						AuthorizedAction::External {
							request,
							attempt: claim.attempt,
							action: claim.action,
							check: ExternalCheck::Invoke,
						},
					)
					.await?;
				let expiry_micros = permission.expiry_micros();
				let allowed = match permission {
					Authorization::Denied(outcome) if claim.action == ExternalAction::Dispatch => {
						control.phase(MachinePhase::Checkpoint);
						self.transition(tx, &active, &locked, Event::Denied(outcome))
							.await?;
						authority.finish(tx, deadline_micros).await?;
						return Ok(Admission::Withheld(MachineRun::Advanced(id)));
					}
					Authorization::Current | Authorization::Durable(_) => true,
					Authorization::Denied(_) | Authorization::Deferred => false,
				};
				if !allowed {
					control.phase(MachinePhase::Checkpoint);
					authority.release(tx, None).await?;
					return Ok(Admission::Withheld(MachineRun::Deferred(id)));
				}
				// Delivery becomes possible only after this transaction. A
				// crash at the commit boundary must preserve that possibility.
				control.admit(MachinePhase::Admission)?;
				authority
					.record(tx, deadline_micros, Some(authority.possible_deliveries))
					.await?;
				Ok(Admission::Granted(check_expiry(tx, expiry_micros).await?))
			})
			.await
	}

	async fn settle(
		&self,
		authority: &Authority,
		claim: &ExternalClaim,
		result: ExternalResult<M::Outcome>,
	) -> Result<MachineRun, TaskError<M::Error>> {
		let id = claim.instance.id;
		self.ctx
			.write(&self.ctx.app_pool, c::MACHINE_SETTLE_LABEL, async |tx| {
				let active = self.admit(tx).await?;
				let (locked, deadline_micros) = authority.lock(self, tx).await?;
				let ExternalResult::Settled(outcome) = result else {
					authority.release(tx, None).await?;
					return Ok(MachineRun::OutcomeUnknown(id));
				};
				self.transition(
					tx,
					&active,
					&locked,
					Event::Settled {
						possible_deliveries: authority.possible_deliveries,
						outcome,
					},
				)
				.await?;
				authority.finish(tx, deadline_micros).await?;
				Ok(MachineRun::Advanced(id))
			})
			.await
	}

	/// We know this process did not invoke provider code. Restore the
	/// earlier evidence only under this same claim. A lost fence must
	/// leave conservative evidence for the next owner.
	async fn withdraw(
		&self,
		dispatch: &Dispatch<M::Effect>,
		control: &StepControl,
		failure: TaskError<M::Error>,
	) -> TaskError<M::Error> {
		control.phase(MachinePhase::Checkpoint);
		let authority = &dispatch.authority;
		let withdrawal = self
			.ctx
			.write(&self.ctx.app_pool, c::MACHINE_SETTLE_LABEL, async |tx| {
				self.admit(tx).await?;
				let (_, deadline_micros) = authority.lock(self, tx).await?;
				authority
					.record(tx, deadline_micros, dispatch.claim.action.history())
					.await?;
				authority.release(tx, None).await?;
				Ok::<_, TaskError<M::Error>>(())
			})
			.await;
		let release = match withdrawal {
			Ok(()) => {
				control.phase(MachinePhase::Withdrawn);
				TaskClaimRelease::Released
			}
			Err(TaskError::ClaimLost) => TaskClaimRelease::NotHeld,
			Err(TaskError::Paranoid(error))
				if error.kind() == crate::ParanoidErrorKind::ClaimLost
					&& error.rollback_error().is_none() =>
			{
				TaskClaimRelease::NotHeld
			}
			Err(TaskError::Paranoid(error)) => TaskClaimRelease::Failed(error),
			Err(TaskError::Task { .. }) => unreachable!("withdrawal invokes no application action"),
		};
		match (failure, release) {
			(
				TaskError::Task {
					error,
					rollback_error,
					..
				},
				release,
			) => TaskError::Task {
				error,
				rollback_error,
				release: Some(release),
			},
			(failure, TaskClaimRelease::Released) => failure,
			(TaskError::Paranoid(primary), cleanup) => {
				let cleanup = match cleanup {
					TaskClaimRelease::Failed(error) => error,
					TaskClaimRelease::NotHeld => {
						ParanoidError::claim_lost("machine withdrawal lost authority")
					}
					TaskClaimRelease::Released => unreachable!(),
				};
				ParanoidError::multiple(
					"provider admission and withdrawal failed",
					vec![cleanup, primary],
				)
				.into()
			}
			(TaskError::ClaimLost, TaskClaimRelease::Failed(cleanup)) => cleanup.into(),
			(TaskError::ClaimLost, TaskClaimRelease::NotHeld) => TaskError::ClaimLost,
		}
	}

	pub(super) async fn invoke(
		&self,
		mut dispatch: Dispatch<M::Effect>,
		policy: &impl MachinePolicy<M>,
		actions: &impl MachineActions<M>,
		control: &StepControl,
		gate_completion: &mut Option<GateCompletion>,
	) -> Result<MachineRun, TaskError<M::Error>> {
		let (status, observed) = watch::channel(ClaimStatus::Held {
			usable_until: Some(dispatch.local_deadline),
		});
		let local_claim = LocalClaimGuard(status);
		let authority = ClaimContext::monitored((), observed.clone(), control.lease_stop.clone());
		if let Err(stopped) = control.admit(MachinePhase::Permit) {
			return Err(self.withdraw(&dispatch, control, stopped.into()).await);
		}
		if authority.is_lost() {
			if control.stop.is_cancellation_requested() {
				return Err(self
					.withdraw(&dispatch, control, ParanoidError::runtime_stopped().into())
					.await);
			}
			return Err(TaskError::ClaimLost);
		}
		// The reservation already owns a runtime guard. Supervise it through
		// withdrawal even if shutdown starts before the monitor can spawn.
		let monitor_guard = self
			.ctx
			.lifecycle
			.enter_cleanup()
			.ok_or_else(ParanoidError::runtime_stopped)?;
		// The runtime owns cleanup. A late renewal still needs the private
		// verifier, and never changes the result of a completed settlement.
		drop(monitor_guard.spawn(dispatch.authority.clone().monitor(
			dispatch.local_deadline,
			local_claim.clone(),
			observed.clone(),
			control.lease_stop.clone(),
		)));
		let permit = if let Some(gate) = policy.gate(&dispatch.claim, &dispatch.request) {
			let stop = async {
				tokio::select! {
					()=control.stop.wait_until_cancellation_requested()=>{},
					()=authority.wait_until_lost()=>{},
				}
			};
			let permit = match gate
				.throttler
				.acquire_provider_permit(
					gate.retry_interval,
					stop,
					&self.ctx.lifecycle,
					&control.lease_stop,
				)
				.await
			{
				Err(error) => {
					let report = if error.kind() == crate::ParanoidErrorKind::RuntimeStopped {
						GatedEffect::Stopped
					} else {
						GatedEffect::AcquisitionFailed(error.kind())
					};
					*gate_completion = Some(GateCompletion::Report {
						report_fn: gate.report_fn,
						outcome: report,
					});
					return Err(self.withdraw(&dispatch, control, error.into()).await);
				}
				Ok(ProviderAdmission::Acquired(permit)) => permit,
				Ok(ProviderAdmission::Stopped) => {
					*gate_completion = Some(GateCompletion::Report {
						report_fn: gate.report_fn,
						outcome: GatedEffect::Stopped,
					});
					if control.stop.is_cancellation_requested() {
						return Err(self
							.withdraw(&dispatch, control, ParanoidError::runtime_stopped().into())
							.await);
					}
					return Err(TaskError::ClaimLost);
				}
				Ok(ProviderAdmission::Busy {
					denial,
					retry_after,
				}) => {
					control.phase(MachinePhase::Checkpoint);
					let deferred = self
						.ctx
						.write(&self.ctx.app_pool, c::MACHINE_SETTLE_LABEL, async |tx| {
							self.admit(tx).await?;
							dispatch.authority.lock(self, tx).await?;
							dispatch.authority.release(tx, Some(retry_after)).await?;
							Ok::<_, TaskError<M::Error>>(MachineRun::Deferred(
								dispatch.claim.instance.id,
							))
						})
						.await;
					*gate_completion = Some(GateCompletion::Report {
						report_fn: gate.report_fn,
						outcome: GatedEffect::Busy {
							denial,
							retry_after,
						},
					});
					return deferred;
				}
			};
			match permit.context().await {
				Ok(context) => dispatch.claim.permit = Some(Arc::new(context)),
				Err(error) => {
					let failure = self.withdraw(&dispatch, control, error.into()).await;
					*gate_completion = Some(GateCompletion::ReleaseUnused {
						permit,
						report_fn: gate.report_fn,
					});
					return Err(failure);
				}
			}
			Some((gate, permit))
		} else {
			None
		};
		let claim = dispatch.claim.clone();
		let context =
			ClaimContext::monitored(claim.clone(), observed.clone(), control.lease_stop.clone());
		control.phase(MachinePhase::Permission);
		// Permission can wait while holding the same checkpoint lock that
		// renewal needs. Loss must unblock recovery. After a decision, allow
		// transaction control to finish and check both leases before dispatch.
		let permission_lost = async {
			if let Some(permit) = claim.permit() {
				tokio::select! {
					() = permit.wait_until_lost() => {},
					() = authority.wait_until_lost() => {},
				}
			} else {
				authority.wait_until_lost().await;
			}
			if !control.checking_permission() {
				std::future::pending::<()>().await;
			}
		};
		let admission = tokio::select! {
			biased;
			() = control.stop_before_admission() => Err(ParanoidError::runtime_stopped().into()),
			() = permission_lost => Err(TaskError::ClaimLost),
			result = self.preflight(&dispatch, policy, control) => result,
		};
		let recorded = matches!(admission, Ok(Admission::Granted(_)));
		let withheld = match admission {
			Err(error) => Some(Err(error)),
			Ok(Admission::Withheld(outcome)) => Some(Ok(outcome)),
			Ok(Admission::Granted(expiry)) => {
				// No await from the final checks to invoking the callback.
				let allowed = if context.is_lost()
					|| claim.permit().is_some_and(ClaimContext::is_lost)
					|| expiry.is_some_and(LocalDeadline::has_elapsed)
				{
					Err(TaskError::ClaimLost)
				} else {
					control
						.admit(MachinePhase::Provider)
						.map_err(TaskError::from)
				};
				allowed.err().map(Err)
			}
		};
		if let Some(outcome) = withheld {
			// A failed permission callback or a stopped invocation cannot
			// have delivered. Never erase evidence after a lost commit reply.
			let outcome = match outcome {
				Err(error)
					if !error.commit_outcome_is_unknown()
						&& (recorded
							|| !authority.is_lost()
							|| control.stop.is_cancellation_requested()) =>
				{
					Err(self.withdraw(&dispatch, control, error).await)
				}
				outcome => outcome,
			};
			*gate_completion = permit.map(|(gate, permit)| GateCompletion::ReleaseUnused {
				permit,
				report_fn: gate.report_fn,
			});
			return outcome;
		}
		control.evidence(Some(dispatch.authority.possible_deliveries));
		let callback = async {
			match claim.action {
				ExternalAction::Reconcile(_) => actions.reconcile(context, dispatch.request).await,
				ExternalAction::Dispatch | ExternalAction::Retry(_) => {
					actions.external(context, dispatch.request).await
				}
			}
		};
		let result = tokio::select! {
			biased;
			outcome = callback => outcome,
			() = control.stop_before_admission() => {
				if let Some((gate, permit)) = permit {
					drop(permit);
					*gate_completion = Some(GateCompletion::Report {
						report_fn: gate.report_fn,
						outcome: GatedEffect::Interrupted,
					});
				}
				return Err(TaskError::ClaimLost);
			}
		};
		if let Some((gate, permit)) = permit {
			control.phase(MachinePhase::PermitSettlement);
			let health = match (gate.classify_fn)(&result) {
				ProviderHealth::Succeeded => Ok(()),
				ProviderHealth::Failed => Err(()),
			};
			*gate_completion = Some(GateCompletion::Report {
				report_fn: gate.report_fn,
				outcome: GatedEffect::Ran(permit.finish(health).await),
			});
		}
		let settlement = match control.begin_settlement(&authority) {
			Ok(()) => self.settle(&dispatch.authority, &claim, result).await,
			Err(lost) => Err(lost),
		};
		// No cancellation point between observing settlement and reporting it.
		drop(local_claim);
		settlement
	}
}

enum Admission {
	Withheld(MachineRun),
	Granted(Option<LocalDeadline>),
}
