//! Each operation requires public access or a typed [`AccessPolicy`].
//! A policy checks current credentials on the server. It runs before the
//! operation and before Vorma can reuse an earlier result. A grant applies
//! to one operation. Enforce mutable preconditions in the same transaction
//! as the protected read or write. A grant cannot authorize a later job.
//!
//! Compose prerequisites with [`AccessPolicy::then`] and [`AccessPolicy::and`].
//! Clones share one check per request, including denials. Each new policy
//! depends only on policies that already exist, so the graph cannot contain
//! a missing prerequisite or a cycle. Layout nesting grants no access.

use crate::ctx::RequestFacts;
use crate::memoized_tasks::{TaskCtx, TaskScope};
use crate::outcome::{HandlerLabel, Outcome};
use futures_util::future::{BoxFuture, Either, FutureExt, Shared, select};
use http::StatusCode;
use primitives_rs::coherence::{
	Coherence, LocalDeadline, ReadCollector, ReadSet, SourceExpiration,
};
use std::any::{Any, type_name};
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, Location};
use std::sync::{Arc, Mutex, Weak};
use tokio::time::Instant;

/// Permit every caller to run this operation. Use this declaration for
/// client-only views and for public operations that can return different
/// results to different callers. Vorma prohibits storage of server responses
/// by default. If access depends on the caller, use an [`AccessPolicy`].
#[derive(Clone, Copy, Debug)]
pub struct Public;

/// Permit public access and response reuse. Use this declaration only when
/// every matching caller may receive the same result, including concurrent
/// callers and callers with different cookies, accounts or permissions.
/// The guarantee covers all response headers, failures and redirect targets
/// throughout the HTTP and client cache lifetimes that the application allows.
/// A client can share work before the server returns any headers.
///
/// Only queries and server view loaders may declare response reuse.
/// Use [`Public`] when everyone may run the operation but callers cannot
/// share the response. Use an [`AccessPolicy`] for protected operations.
#[derive(Clone, Copy, Debug)]
pub struct PublicWithResponseReuse;

mod public_access {
	pub trait Sealed {
		const CACHE: crate::ResponseCachePolicy;
	}
}

/// A public event stream accepts [`Public`] or [`PublicWithResponseReuse`].
/// A protected stream requires [`crate::ApiEndpoint::protected_projection`].
pub trait PublicAccess: public_access::Sealed {}

impl public_access::Sealed for Public {
	const CACHE: crate::ResponseCachePolicy = crate::ResponseCachePolicy::NoStore;
}

impl public_access::Sealed for PublicWithResponseReuse {
	const CACHE: crate::ResponseCachePolicy = crate::ResponseCachePolicy::PublicReuse;
}

impl PublicAccess for Public {}
impl PublicAccess for PublicWithResponseReuse {}

pub use vorma_contract::contract::AccessFailure;

pub(crate) fn policy_panicked(_: Box<dyn Any + Send>) -> AccessFailure {
	// Panic payloads can include private request data or credentials.
	tracing::error!("Vorma access policy panicked");
	AccessFailure::Unavailable
}

/// Use the handler's isolation and tracing contract when a policy must
/// run before the handler phase or after that phase has ended.
pub(crate) async fn check_in_task<T: Send + 'static>(
	label: &HandlerLabel,
	check: impl Future<Output = Result<T, AccessFailure>> + Send + 'static,
) -> Result<T, AccessFailure> {
	crate::execution::run_isolated(label, check)
		.await
		.map_err(|_| {
			tracing::error!(
				handler = label.span_name(),
				pattern = label.pattern(),
				"Vorma access check task failed"
			);
			AccessFailure::Unavailable
		})?
}

pub(crate) fn failure_status(failure: AccessFailure) -> StatusCode {
	match failure {
		AccessFailure::Unauthenticated => StatusCode::UNAUTHORIZED,
		AccessFailure::Denied => StatusCode::FORBIDDEN,
		AccessFailure::NotFound => StatusCode::NOT_FOUND,
		AccessFailure::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
	}
}

impl From<AccessFailure> for Outcome {
	fn from(failure: AccessFailure) -> Self {
		Outcome::failure_without_payload(failure_status(failure))
	}
}

/// Server inputs for a fresh check. Verify the request credentials. Neither a
/// header nor an extension establishes permission on its own. Use the reader
/// to track membership, session state and every other mutable dependency.
/// Vorma refuses a grant if a tracked read is pending, invalidated or
/// unprovable. Verify external credentials directly on each check. If the
/// application cannot track changes, omit the grant's visibility scope.
pub struct AccessCtx<State> {
	/// Original request metadata.
	pub request_parts: Arc<http::request::Parts>,
	/// Contributions from successful request middleware.
	pub middleware_extensions: Arc<http::Extensions>,
	/// Read dependencies of this check. Task sharing stays within the check.
	pub task_ctx: TaskCtx<State>,
}

/// A successful check supplies the handler with a typed value. Include the
/// earliest known expiry. By default Vorma requires a new result on every
/// request, even when the handler supports conditional reuse.
pub struct Grant<Value> {
	value: Value,
	expires_at: Option<Instant>,
	visibility: Option<Vec<u8>>,
}

impl<Value> Grant<Value> {
	/// Permit this operation without authorizing reuse.
	pub fn new(value: Value) -> Self {
		Self {
			value,
			expires_at: None,
			visibility: None,
		}
	}

	/// Limit access to instants strictly before this deadline.
	pub fn expires_at(mut self, deadline: Instant) -> Self {
		self.expires_at = Some(self.expires_at.map_or(deadline, |at| at.min(deadline)));
		self
	}

	/// Permit verified result reuse and task sharing within this scope.
	/// The request binding must independently permit sharing. Include all
	/// policy variation that can change visible data. Omit credentials.
	/// Each prerequisite must permit reuse within its own scope as well.
	pub fn with_visibility(mut self, scope: Vec<u8>) -> Result<Self, AccessFailure> {
		if scope.is_empty() || scope.len() > MAX_ACCESS_BYTES || self.visibility.is_some() {
			return Err(AccessFailure::Unavailable);
		}
		self.visibility = Some(scope);
		Ok(self)
	}
}

const MAX_ACCESS_BYTES: usize = 4096;

/// Access requirements for a route in the active server plan. Each operation
/// lists its own policy. A page can run several independent operations.
#[derive(Clone, Debug)]
pub enum OperationAccess {
	/// An individual view, including a client-only position.
	View {
		/// The declared route pattern.
		pattern: &'static str,
		/// Requirements for this position.
		access: AccessInfo,
	},
	/// The dedicated in-layout not-found view.
	NotFound {
		/// Requirements for the not-found position.
		access: AccessInfo,
	},
	/// All accepted contracts for one endpoint, including stream endpoints.
	Endpoint {
		/// The declared method. HEAD uses the GET declaration.
		method: http::Method,
		/// The declared route pattern.
		pattern: &'static str,
		/// Version that Vorma uses to generate the client.
		primary_version: String,
		/// Additional versions that the server accepts.
		additional_versions: Vec<String>,
		/// Requirements that every version must satisfy.
		access: AccessInfo,
	},
}

/// Resolved server access requirements for one operation.
#[derive(Clone, Debug)]
pub enum AccessInfo {
	/// The operation accepts all callers.
	Public,
	/// Vorma requires this check and all its prerequisites.
	Protected(Arc<PolicyInfo>),
}

/// One node of the server's access graph. Policy identities are local to the
/// declaration. Vorma does not expose the graph to browsers.
#[derive(Debug)]
pub struct PolicyInfo {
	/// Where the application declared the check.
	pub location: &'static Location<'static>,
	/// The Rust type of the value that the check supplies.
	pub grant_type: &'static str,
	/// Direct dependencies. Shared nodes identify shared prerequisites.
	pub prerequisites: Vec<Arc<PolicyInfo>>,
}

impl PolicyInfo {
	#[track_caller]
	fn new<T>(prerequisites: Vec<Arc<Self>>) -> Arc<Self> {
		Arc::new(Self {
			location: Location::caller(),
			grant_type: type_name::<T>(),
			prerequisites,
		})
	}
}

impl AccessInfo {
	pub(crate) fn protected(&self) -> bool {
		matches!(self, Self::Protected(_))
	}

	pub(crate) fn same_policy(&self, other: &Self) -> bool {
		match (self, other) {
			(Self::Public, Self::Public) => true,
			(Self::Protected(left), Self::Protected(right)) => Arc::ptr_eq(left, right),
			_ => false,
		}
	}
}

// A node owns its check and the concrete type of its result. A request retains
// its serving plan, so the allocation cannot be reused by a different node.
type SharedCheck = Shared<BoxFuture<'static, Result<Arc<dyn Any + Send + Sync>, AccessFailure>>>;

#[derive(Default)]
pub(crate) struct Checks(Mutex<HashMap<usize, SharedCheck>>);

pub(crate) struct CheckInput<State, Owner = Arc<Checks>> {
	pub(crate) request_parts: Arc<http::request::Parts>,
	pub(crate) middleware_extensions: Arc<http::Extensions>,
	pub(crate) tasks: TaskScope<State>,
	pub(crate) checks: Owner,
}

impl<State, Owner: Clone> Clone for CheckInput<State, Owner> {
	fn clone(&self) -> Self {
		Self {
			request_parts: self.request_parts.clone(),
			middleware_extensions: self.middleware_extensions.clone(),
			tasks: self.tasks.clone(),
			checks: self.checks.clone(),
		}
	}
}

impl<State, Owner> CheckInput<State, Owner> {
	fn ctx(&self, reads: &TaskScope<State>) -> AccessCtx<State> {
		AccessCtx {
			request_parts: self.request_parts.clone(),
			middleware_extensions: self.middleware_extensions.clone(),
			task_ctx: reads.clone().into_reader(),
		}
	}
}

#[derive(Clone)]
pub(crate) struct Conditions {
	pub(crate) visibility: Option<Vec<Vec<u8>>>,
	pub(crate) reads: CheckedReads,
}

// Retain the local limit even if a later source check would extend it.
// A faster source clock can shorten both active reads and idle waits.
#[derive(Clone)]
pub(crate) enum ReadDeadline {
	Local(Instant),
	Source(SourceExpiration),
}

impl ReadDeadline {
	#[cfg(feature = "coherence")]
	pub(crate) fn for_proof(
		source: &Coherence,
		limit: Instant,
		expiry_micros: Option<i64>,
	) -> Self {
		match expiry_micros {
			Some(expiry) => Self::Source(source.track_source_expiration(expiry, Some(limit))),
			None => Self::Local(limit),
		}
	}

	pub(crate) fn limit(&self) -> LocalDeadline {
		match self {
			Self::Local(at) => LocalDeadline::At(*at),
			Self::Source(clock) => clock
				.deadline()
				.unwrap_or_else(|| LocalDeadline::At(Instant::now())),
		}
	}

	fn limit_to(&mut self, limit: Instant) {
		match self {
			Self::Local(at) => *at = limit.min(*at),
			Self::Source(clock) => clock.limit_to(limit),
		}
	}

	pub(crate) fn expires_at_source_micros(&self) -> Option<i64> {
		match self {
			Self::Local(_) => None,
			Self::Source(clock) => Some(clock.unix_micros()),
		}
	}

	// On the same source, every future checkpoint will put the earlier
	// source expiry first. Keep its live registration, and independently
	// preserve both local limits, including estimates seen before the join.
	pub(crate) fn earliest(mut self, other: Self) -> Self {
		let limit = self.limit().min(other.limit());
		if let Some(other_expiry) = other.expires_at_source_micros()
			&& self
				.expires_at_source_micros()
				.is_none_or(|expiry| other_expiry < expiry)
		{
			self = other;
		}
		if let LocalDeadline::At(at) = limit {
			self.limit_to(at);
		}
		self
	}

	pub(crate) fn current(&self) -> bool {
		!self.limit().has_elapsed()
	}

	pub(crate) async fn run<T>(&self, operation: impl Future<Output = T>) -> Option<T> {
		let wait = async {
			match self {
				Self::Local(at) if *at <= Instant::now() => {}
				Self::Local(at) => match LocalDeadline::At(*at).timer_instant() {
					Some(timer) => tokio::time::sleep_until(timer).await,
					None => std::future::pending().await,
				},
				Self::Source(clock) => clock.clone().wait().await,
			}
		};
		match select(std::pin::pin!(wait), std::pin::pin!(operation)).await {
			Either::Left(_) => None,
			Either::Right((result, _)) => self.current().then_some(result),
		}
	}
}

// The read set can be portable. The deadline also accounts for local
// observations since each grant was issued and stays on this server.
#[derive(Clone)]
pub(crate) struct CheckedReads {
	source: Coherence,
	pub(crate) set: ReadSet,
	pub(crate) deadline: Option<ReadDeadline>,
}

impl CheckedReads {
	pub(crate) fn collect<'a>(
		source: &Coherence,
		collector: &ReadCollector,
		parents: impl IntoIterator<Item = &'a Self>,
	) -> Result<Self, AccessFailure> {
		let mut deadline: Option<ReadDeadline> = None;
		for parent in parents {
			parent.current()?;
			collector.inherit(&parent.set);
			if let Some(prior) = parent.deadline.clone() {
				deadline = Some(match deadline {
					Some(limit) => limit.earliest(prior),
					None => prior,
				});
			}
		}
		let set = collector.snapshot().ok_or(AccessFailure::Unavailable)?;
		if let Some(expiry) = set.expires_at_source_micros()
			&& deadline
				.as_ref()
				.and_then(ReadDeadline::expires_at_source_micros)
				!= Some(expiry)
		{
			let clock = source.track_source_expiration(expiry, set.expires_at());
			clock.deadline().ok_or(AccessFailure::Unavailable)?;
			let own = ReadDeadline::Source(clock);
			deadline = Some(match deadline {
				Some(limit) => limit.earliest(own),
				None => own,
			});
		}
		let mut checked = Self {
			source: source.clone(),
			set,
			deadline,
		};
		if let Some(limit) = checked.set.expires_at() {
			checked.limit_to(limit);
		}
		checked.current()?;
		Ok(checked)
	}

	pub(crate) fn limit_to(&mut self, limit: Instant) -> &ReadDeadline {
		let deadline = self.deadline.get_or_insert(ReadDeadline::Local(limit));
		deadline.limit_to(limit);
		deadline
	}

	pub(crate) fn current(&self) -> Result<(), AccessFailure> {
		if self.deadline.as_ref().is_some_and(|at| !at.current()) {
			return Err(AccessFailure::Denied);
		}
		if !self.source.is_current(&self.set) {
			return Err(AccessFailure::Unavailable);
		}
		Ok(())
	}
}

impl Conditions {
	fn collect<S>(
		scope: &TaskScope<S>,
		parents: &[&Conditions],
		own_visibility: Option<Vec<Vec<u8>>>,
	) -> Result<Self, AccessFailure> {
		let reads = CheckedReads::collect(
			scope.coherence(),
			scope.reads(),
			parents.iter().map(|parent| &parent.reads),
		)?;
		let visibility = own_visibility.and_then(|initial| {
			parents.iter().try_fold(initial, |mut scopes, parent| {
				scopes.extend_from_slice(parent.visibility.as_deref()?);
				Some(scopes)
			})
		});
		let visibility = visibility.filter(|scopes| {
			scopes.iter().map(|scope| scope.len() + 4).sum::<usize>() <= MAX_ACCESS_BYTES
		});
		Ok(Self { reads, visibility })
	}
}

struct Checked<G> {
	grant: G,
	conditions: Conditions,
}

fn finish_check<State, G>(
	scope: &TaskScope<State>,
	grant: Grant<G>,
	parents: &[&Conditions],
) -> Result<Checked<Arc<G>>, AccessFailure> {
	if let Some(expiry) = grant.expires_at {
		if expiry <= Instant::now() {
			return Err(AccessFailure::Denied);
		}
		scope.reads().expire_at(expiry);
	}
	let conditions =
		Conditions::collect(scope, parents, grant.visibility.map(|scope| vec![scope]))?;
	Ok(Checked {
		grant: Arc::new(grant.value),
		conditions,
	})
}

type CheckResult<G> = Result<Checked<Arc<G>>, AccessFailure>;
// A request owns even a suspended check if one of its consumers goes away.
// The check must never retain its owner through a pending prerequisite.
type PrerequisiteInput<S> = CheckInput<S, Weak<Checks>>;
type CheckFn<S, G> =
	dyn Fn(PrerequisiteInput<S>) -> BoxFuture<'static, CheckResult<G>> + Send + Sync;

/// A typed request prerequisite. Clone a policy to require the same check on
/// multiple operations. Separate declarations always run separate checks.
///
/// In this example, the application supplies a policy that authenticates
/// the current account. The server checks the requested account before
/// invoking the loader. An account ID in the URL cannot grant access.
///
/// ```
/// use std::sync::Arc;
/// use vorma::{AccessFailure, AccessPolicy, Grant, NoDeclaredError, Render,
///     ServerViewLoaderCtx, TerminalOutcome, View};
///
/// vorma::view_pattern!(struct Account = "/accounts/:id");
///
/// fn account_view(authenticate: AccessPolicy<(), String>) -> View<()> {
///     let own_account = authenticate.resource(|_, caller, id: String| async move {
///         if *caller != id {
///             return Err(AccessFailure::NotFound);
///         }
///         Ok(Grant::new(id))
///     });
///     View::new(
///         own_account.select(|params: &Account, _: &()| params.id.clone()),
///         |ctx: ServerViewLoaderCtx<(), Account, (), Arc<String>>| async move {
///             Ok::<_, TerminalOutcome<NoDeclaredError>>(Render::new((*ctx.grant).clone()))
///         },
///     )
/// }
/// ```
pub struct AccessPolicy<State, Value> {
	info: Arc<PolicyInfo>,
	check: Arc<CheckFn<State, Value>>,
}

impl<S, G> Clone for AccessPolicy<S, G> {
	fn clone(&self) -> Self {
		Self {
			info: self.info.clone(),
			check: self.check.clone(),
		}
	}
}

impl<S: Send + Sync + 'static, G: Send + Sync + 'static> AccessPolicy<S, G> {
	/// Check current access using the request and the application's reader.
	#[track_caller]
	pub fn new<F, Fut>(check_fn: F) -> Self
	where
		F: Fn(AccessCtx<S>) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = Result<Grant<G>, AccessFailure>> + Send + 'static,
	{
		Self {
			info: PolicyInfo::new::<G>(vec![]),
			check: Arc::new(move |input| {
				let scope = input.tasks.fork_reads().request_only();
				let check = check_fn(input.ctx(&scope));
				async move { finish_check(&scope, check.await?, &[]) }.boxed()
			}),
		}
	}

	async fn evaluate(&self, input: CheckInput<S>) -> Result<Arc<Checked<Arc<G>>>, AccessFailure> {
		self.evaluate_shared(CheckInput {
			request_parts: input.request_parts,
			middleware_extensions: input.middleware_extensions,
			tasks: input.tasks,
			checks: Arc::downgrade(&input.checks),
		})
		.await
	}

	async fn evaluate_shared(
		&self,
		input: PrerequisiteInput<S>,
	) -> Result<Arc<Checked<Arc<G>>>, AccessFailure> {
		let key = Arc::as_ptr(&self.info) as usize;
		let future = {
			let owner = input.checks.upgrade().ok_or(AccessFailure::Unavailable)?;
			let mut checks = owner.0.lock().expect("policy checks");
			checks
				.entry(key)
				.or_insert_with(|| {
					let check = self.check.clone();
					async move {
						let checked = AssertUnwindSafe(async { check(input).await })
							.catch_unwind()
							.await
							.map_err(policy_panicked)??;
						Ok(Arc::new(checked) as Arc<dyn Any + Send + Sync>)
					}
					.boxed()
					.shared()
				})
				.clone()
		};
		let result = future
			.await?
			.downcast::<Checked<Arc<G>>>()
			.expect("a policy has one grant type");
		result.conditions.reads.current()?;
		Ok(result)
	}

	/// Check another prerequisite only after this one succeeds.
	#[track_caller]
	pub fn then<T, F, Fut>(self, check_fn: F) -> AccessPolicy<S, T>
	where
		T: Send + Sync + 'static,
		F: Fn(AccessCtx<S>, Arc<G>) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = Result<Grant<T>, AccessFailure>> + Send + 'static,
	{
		let check_fn = Arc::new(check_fn);
		AccessPolicy {
			info: PolicyInfo::new::<T>(vec![self.info.clone()]),
			check: Arc::new(move |input| {
				let parent = self.clone();
				let check_fn = check_fn.clone();
				async move {
					let prior = parent.evaluate_shared(input.clone()).await?;
					let scope = input.tasks.fork_reads().request_only();
					let grant = check_fn(input.ctx(&scope), prior.grant.clone()).await?;
					finish_check(&scope, grant, &[&prior.conditions])
				}
				.boxed()
			}),
		}
	}

	/// Evaluate independent prerequisites concurrently and require both.
	#[track_caller]
	pub fn and<T: Send + Sync + 'static>(
		self,
		other: AccessPolicy<S, T>,
	) -> AccessPolicy<S, (Arc<G>, Arc<T>)> {
		AccessPolicy {
			info: PolicyInfo::new::<(Arc<G>, Arc<T>)>(vec![self.info.clone(), other.info.clone()]),
			check: Arc::new(move |input| {
				let left = self.clone();
				let right = other.clone();
				async move {
					let (first, second) = futures_util::future::try_join(
						left.evaluate_shared(input.clone()),
						right.evaluate_shared(input.clone()),
					)
					.await?;
					let scope = input.tasks.fork_reads();
					let conditions = Conditions::collect(
						&scope,
						&[&first.conditions, &second.conditions],
						Some(Vec::new()),
					)?;
					Ok(Checked {
						grant: Arc::new((first.grant.clone(), second.grant.clone())),
						conditions,
					})
				}
				.boxed()
			}),
		}
	}

	/// Apply a resource rule after this request prerequisite. Each endpoint
	/// revision maps its own decoded inputs to the same resource type.
	#[track_caller]
	pub fn resource<R, T, F, Fut>(self, check_fn: F) -> ResourcePolicy<S, R, T>
	where
		R: Send + 'static,
		T: Send + Sync + 'static,
		F: Fn(AccessCtx<S>, Arc<G>, R) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = Result<Grant<T>, AccessFailure>> + Send + 'static,
	{
		let parent = self.clone();
		let check_fn = Arc::new(check_fn);
		ResourcePolicy {
			info: PolicyInfo::new::<T>(vec![self.info.clone()]),
			prerequisite: self.prerequisite(),
			check: Arc::new(move |input, resource| {
				let parent = parent.clone();
				let check_fn = check_fn.clone();
				async move {
					let prior = parent.evaluate(input.clone()).await?;
					let scope = input.tasks.fork_reads().request_only();
					let grant = check_fn(input.ctx(&scope), prior.grant.clone(), resource).await?;
					finish_check(&scope, grant, &[&prior.conditions])
				}
				.boxed()
			}),
		}
	}

	fn prerequisite(self) -> Arc<Prerequisite<S>> {
		Arc::new(move |input| {
			let policy = self.clone();
			async move { policy.evaluate(input).await.map(|_| ()) }.boxed()
		})
	}
}

type Prerequisite<S> =
	dyn Fn(CheckInput<S>) -> BoxFuture<'static, Result<(), AccessFailure>> + Send + Sync;
type ResourceCheck<S, R, G> =
	dyn Fn(CheckInput<S>, R) -> BoxFuture<'static, CheckResult<G>> + Send + Sync;

/// The same resource policy can protect different wire contracts. Select a
/// stable application resource, including every input that affects access.
/// Vorma uses the selector only after the request prerequisite succeeds.
/// On a subscription or mutation, Vorma passes the original resource and
/// the new request credentials to the policy. Use the resource argument
/// for the target. The request URI describes the new operation.
pub struct ResourcePolicy<State, Resource, Value> {
	info: Arc<PolicyInfo>,
	prerequisite: Arc<Prerequisite<State>>,
	check: Arc<ResourceCheck<State, Resource, Value>>,
}

type OperationCheck<S, P, I, G> = dyn Fn(CheckInput<S>, &P, &I) -> BoxFuture<'static, Result<Authorization<G>, AccessFailure>>
	+ Send
	+ Sync;
#[cfg(feature = "coherence")]
type Recheck<S> = dyn Fn(CheckInput<S>, Vec<u8>) -> BoxFuture<'static, Result<Conditions, AccessFailure>>
	+ Send
	+ Sync;

pub(crate) struct Rule<S> {
	pub(crate) info: AccessInfo,
	pub(crate) cache: crate::ResponseCachePolicy,
	prerequisite: Option<Arc<Prerequisite<S>>>,
	#[cfg(feature = "coherence")]
	pub(crate) task_domain: crate::memoized_tasks::TaskBindingDomain,
	#[cfg(feature = "coherence")]
	pub(crate) recheck: Option<Arc<Recheck<S>>>,
}

impl<S> Rule<S> {
	fn public(cache: crate::ResponseCachePolicy) -> Arc<Self> {
		Arc::new(Self {
			info: AccessInfo::Public,
			cache,
			prerequisite: None,
			#[cfg(feature = "coherence")]
			task_domain: Default::default(),
			#[cfg(feature = "coherence")]
			recheck: None,
		})
	}

	pub(crate) async fn prepare(&self, input: CheckInput<S>) -> Result<(), AccessFailure> {
		if let Some(check) = &self.prerequisite {
			check(input).await?;
		}
		Ok(())
	}

	pub(crate) async fn check_prerequisite(
		&self,
		label: &HandlerLabel,
		input: CheckInput<S>,
	) -> Result<(), AccessFailure>
	where
		S: Send + Sync + 'static,
	{
		if let Some(check) = self.prerequisite.clone() {
			check_in_task(label, async move { check(input).await }).await?;
		}
		Ok(())
	}
}

/// Access requirements for a declaration. Pass [`Public`], [`PublicWithResponseReuse`], a shared
/// [`AccessPolicy`] or a [`ResourcePolicy::select`] projection.
pub struct Access<State, Params, Input, G> {
	pub(crate) rule: Arc<Rule<State>>,
	check: Arc<OperationCheck<State, Params, Input, G>>,
}

impl<S, P, I, G> Clone for Access<S, P, I, G> {
	fn clone(&self) -> Self {
		Self {
			rule: self.rule.clone(),
			check: self.check.clone(),
		}
	}
}

pub(crate) struct Authorization<G> {
	pub(crate) grant: G,
	pub(crate) conditions: Option<Conditions>,
	#[cfg(feature = "coherence")]
	pub(crate) resource: Option<Vec<u8>>,
}

impl<S, P, I, A: PublicAccess> From<A> for Access<S, P, I, ()> {
	fn from(_: A) -> Self {
		Self {
			rule: Rule::public(A::CACHE),
			check: Arc::new(|_, _, _| {
				async {
					Ok(Authorization {
						grant: (),
						conditions: None,
						#[cfg(feature = "coherence")]
						resource: None,
					})
				}
				.boxed()
			}),
		}
	}
}

impl<S: Send + Sync + 'static, P, I, G: Send + Sync + 'static> From<AccessPolicy<S, G>>
	for Access<S, P, I, Arc<G>>
{
	fn from(policy: AccessPolicy<S, G>) -> Self {
		#[cfg(feature = "coherence")]
		let recheck = policy.clone();
		Self {
			rule: Arc::new(Rule {
				cache: crate::ResponseCachePolicy::NoStore,
				info: AccessInfo::Protected(policy.info.clone()),
				prerequisite: Some(policy.clone().prerequisite()),
				#[cfg(feature = "coherence")]
				task_domain: Default::default(),
				#[cfg(feature = "coherence")]
				recheck: Some(Arc::new(move |input, bytes| {
					let recheck = recheck.clone();
					async move {
						if !bytes.is_empty() {
							return Err(AccessFailure::Denied);
						}
						Ok(recheck.evaluate(input).await?.conditions.clone())
					}
					.boxed()
				})),
			}),
			check: Arc::new(move |input, _, _| {
				let policy = policy.clone();
				async move {
					let checked = policy.evaluate(input).await?;
					Ok(Authorization {
						grant: checked.grant.clone(),
						conditions: Some(checked.conditions.clone()),
						#[cfg(feature = "coherence")]
						resource: Some(Vec::new()),
					})
				}
				.boxed()
			}),
		}
	}
}

impl<S: Send + Sync + 'static, R: Send + 'static, G: Send + Sync + 'static>
	ResourcePolicy<S, R, G>
{
	/// Map typed inputs to the resource that this policy protects. For live
	/// updates Vorma seals this resource into a proof. Use a compact, lossless
	/// representation without credentials. If Vorma cannot reproduce the exact
	/// resource, the result requires a fresh read.
	pub fn select<P, I>(
		&self,
		select_fn: impl Fn(&P, &I) -> R + Send + Sync + 'static,
	) -> Access<S, P, I, Arc<G>>
	where
		R: serde::Serialize + serde::de::DeserializeOwned + PartialEq,
	{
		let check = self.check.clone();
		#[cfg(feature = "coherence")]
		let recheck = self.check.clone();
		Access {
			rule: Arc::new(Rule {
				cache: crate::ResponseCachePolicy::NoStore,
				info: AccessInfo::Protected(self.info.clone()),
				prerequisite: Some(self.prerequisite.clone()),
				#[cfg(feature = "coherence")]
				task_domain: Default::default(),
				#[cfg(feature = "coherence")]
				recheck: Some(Arc::new(move |input, bytes| {
					let recheck = recheck.clone();
					async move {
						let resource = serde_json::from_slice::<R>(&bytes)
							.map_err(|_| AccessFailure::Denied)?;
						Ok(recheck(input, resource).await?.conditions)
					}
					.boxed()
				})),
			}),
			check: Arc::new(move |input, params, body| {
				let resource = select_fn(params, body);
				let check = check.clone();
				async move {
					#[cfg(feature = "coherence")]
					let encoded = serde_json::to_vec(
						&primitives_rs::serialization::json::FiniteFloats(&resource),
					)
					.ok()
					.filter(|bytes| {
						bytes.len() <= MAX_ACCESS_BYTES
							&& serde_json::from_slice::<R>(bytes)
								.is_ok_and(|decoded| decoded == resource)
					});
					let checked = check(input, resource).await?;
					Ok(Authorization {
						grant: checked.grant,
						conditions: Some(checked.conditions),
						#[cfg(feature = "coherence")]
						resource: encoded,
					})
				}
				.boxed()
			}),
		}
	}
}

impl<G> Authorization<G> {
	pub(crate) fn handler_scope<S>(
		&self,
		rule: &Rule<S>,
		scope: TaskScope<S>,
		_facts: &RequestFacts,
	) -> TaskScope<S> {
		if !rule.info.protected() {
			return scope;
		}
		#[cfg(feature = "coherence")]
		if let Some(binding) = _facts
			.middleware_extensions
			.get::<crate::coherence::Binding>()
			&& let Some(tasks) = binding.for_grant(rule, self)
		{
			return scope.bound(tasks);
		}
		scope.request_only()
	}
}

// Only a prepared operation may select a resource from application input.
pub(crate) struct PreparedOperation<'a, S, P, I, G> {
	access: &'a Access<S, P, I, G>,
	input: CheckInput<S>,
}

impl<S, P, I, G> Access<S, P, I, G> {
	pub(crate) async fn prepare(
		&self,
		input: CheckInput<S>,
	) -> Result<PreparedOperation<'_, S, P, I, G>, AccessFailure> {
		self.rule.prepare(input.clone()).await?;
		Ok(PreparedOperation {
			access: self,
			input,
		})
	}
}

impl<S, P, I, G> PreparedOperation<'_, S, P, I, G> {
	pub(crate) fn authorize(
		self,
		params: &P,
		body: &I,
	) -> impl Future<Output = Result<Authorization<G>, AccessFailure>> + Send + use<S, P, I, G>
	where
		G: Send + 'static,
	{
		let Self { access, input } = self;
		let protected = access.rule.info.protected();
		let future =
			std::panic::catch_unwind(AssertUnwindSafe(|| (access.check)(input, params, body)));

		async move {
			let authorized = AssertUnwindSafe(future.map_err(policy_panicked)?)
				.catch_unwind()
				.await
				.map_err(policy_panicked)??;
			if protected {
				authorized
					.conditions
					.as_ref()
					.ok_or(AccessFailure::Unavailable)?
					.reads
					.current()?;
			}
			Ok(authorized)
		}
	}
}
