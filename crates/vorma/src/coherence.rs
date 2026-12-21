//! Opt-in conditional reuse for data-only loaders and selective
//! invalidation of active views and queries. The runtime supplies one
//! invalidation source. Local sources keep proof references in this
//! service only. A provider can additionally verify portable checkpoints.
//!
//! The binding identifies callers who may share a batch. Each protected
//! result also requires a fresh grant for its resource. Record permission
//! dependencies in the policy so that revocation invalidates the result.
//! A proof never authorizes a read.

use crate::access::{
	Access, AccessFailure, AccessInfo, Authorization, CheckInput, CheckedReads, Conditions,
	ReadDeadline, Rule, check_in_task, policy_panicked,
};
use crate::ctx::RequestFacts;
use crate::outcome::HandlerLabel;
use crate::pattern::DecodedMatch;
use crate::plan::ServingPlan;
use crate::search::ParsedSearch;
use futures_util::future::{BoxFuture, FutureExt};
use http::{HeaderMap, HeaderValue};
use primitives_rs::async_work::memoized_tasks::{
	TaskBinding, TaskBindingDomain, TaskCtx, TaskScope,
};
pub use primitives_rs::coherence::{
	CheckpointRead, Coherence, DependencyKey, DependencyKeyError, Freshness, Invalidation,
	LocalDeadline, ReadCollector, ReadSet, RefreshCoherence, SourceExpiration, WriteCollector,
};
use primitives_rs::crypto::encryption::{self, DecryptInput, EncryptInput};
pub use primitives_rs::crypto::{
	Key32,
	keysets::{Keyset, KeysetError, derive_keyset_from_latest_first_keys},
};
use primitives_rs::encoding::binary_to_text::{ByteEncoding, DecodeOptions};
use primitives_rs::random::secure_bytes::{RandomError, generate_random_byte_array};
use primitives_rs::secret_bytes::SecretBytes;
use serde::{Serialize, de::DeserializeOwned};
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::num::NonZeroU64;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;
use tokio::time::Instant;
use vorma_contract::contract::{
	COHERENCE_HEADER, COHERENCE_PATH, COHERENCE_PROOF_PURPOSE, COHERENCE_PROOF_VERSION,
	CoherenceAccess, CoherenceProof, CoherenceTarget, MAX_COHERENCE_HEADER_BYTES,
	MAX_COHERENCE_HEADER_TOKENS, MAX_COHERENCE_LIVE_TOKENS, MAX_COHERENCE_TOKEN_BYTES,
	PROTOCOL_VERSION,
};
use vorma_contract::wire::{CoherenceWire, RouteProofWire};

/// Inputs of [`crate::View::reusable`] and [`crate::ApiEndpoint::tracked_query`].
/// Use the task context for tracked reads. A reusable view returns only data.
/// Use the access policy for authentication. Keep request-dependent effects
/// in middleware or an ordinary handler.
pub struct DataLoaderCtx<State, Params, Input, G = ()> {
	/// The grant from the current access check. Public operations receive `()`.
	pub grant: G,
	/// Decoded dynamic parameters of this position.
	pub params: Params,
	/// Decoded view search input or endpoint input.
	pub input: Input,
	/// Records the loader's dependencies and shares this request's task results.
	pub task_ctx: TaskCtx<State>,
}

#[derive(Clone)]
pub(crate) struct Binding {
	pub(crate) tasks: TaskBinding,
	encoded: Arc<SecretBytes>,
}

impl Binding {
	fn for_scopes(&self, resource: &[u8], visibility: &[Vec<u8>]) -> Option<Arc<SecretBytes>> {
		let mut bytes = Vec::new();
		for value in [self.encoded.expose_secret(), resource]
			.into_iter()
			.chain(visibility.iter().map(Vec::as_slice))
		{
			bytes.extend_from_slice(&u32::try_from(value.len()).ok()?.to_be_bytes());
			bytes.extend_from_slice(value);
		}
		Some(Arc::new(SecretBytes::from_vec(bytes)))
	}

	pub(crate) fn for_grant<S, G>(
		&self,
		rule: &Rule<S>,
		grant: &Authorization<G>,
	) -> Option<TaskBinding> {
		let identity = self.for_scopes(
			grant.resource.as_deref()?,
			grant.conditions.as_ref()?.visibility.as_deref()?,
		)?;
		rule.task_domain.bind(identity)
	}
}

type BindRequest =
	dyn Fn(&http::request::Parts, &http::Extensions) -> Result<Option<Binding>, ()> + Send + Sync;

/// Settings for [`crate::LoadedApp::service_with_coherence`].
pub struct CoherenceConfig<State> {
	keyset: Keyset,
	policy_version: NonZeroU64,
	bind_request_fn: Box<BindRequest>,
	instance: String,
	local: Mutex<ProofCache>,
	live: Option<Live<State>>,
}

type CheckLive<S> = dyn Fn(CheckInput<S>) -> BoxFuture<'static, Result<Option<CheckedReads>, AccessFailure>>
	+ Send
	+ Sync;

struct Live<S> {
	path: &'static str,
	rule: Arc<Rule<S>>,
	check: Arc<CheckLive<S>>,
}

impl<S: Send + Sync + 'static> Live<S> {
	fn new<G: Send + Sync + 'static>(path: &'static str, access: Access<S, (), (), G>) -> Self {
		let access = Arc::new(access);
		Self {
			path,
			rule: access.rule.clone(),
			check: Arc::new(move |input| {
				let access = access.clone();
				async move {
					let checked = access.prepare(input).await?.authorize(&(), &()).await?;
					Ok(checked.conditions.map(|conditions| conditions.reads))
				}
				.boxed()
			}),
		}
	}
}

/// The service could not configure its proof keys, identity, or live path.
#[derive(Debug)]
pub enum CoherenceConfigError {
	/// A live endpoint path must be canonical and end in the protocol's reserved suffix.
	InvalidLivePath,
	/// Purpose derivation failed.
	Keyset(KeysetError),
	/// Randomness was unavailable for the instance identity.
	Random(RandomError),
}

impl fmt::Display for CoherenceConfigError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::InvalidLivePath => formatter.write_str("invalid live subscription path"),
			Self::Keyset(error) => error.fmt(formatter),
			Self::Random(error) => error.fmt(formatter),
		}
	}
}

impl std::error::Error for CoherenceConfigError {}

const ENCODING: ByteEncoding = ByteEncoding::Base64UrlUnpadded;
const MAX_LOCAL_PROOFS: usize = 1024;
const MAX_LIFETIME: Duration = Duration::from_secs(120);

impl<State: Send + Sync + 'static> CoherenceConfig<State> {
	/// Derive proof keys from `keyset`. Services that verify one another's
	/// proofs must share keys and a policy version. Change `policy_version`
	/// when resource formats, visibility rules, data or dependency semantics change. Overlapping
	/// writers must cover both definitions while old readers are active.
	///
	/// After successful middleware, `bind_request_fn` receives request parts
	/// and the middleware's extensions. Return an unambiguous nonempty binding
	/// for the authenticated principal, session and any variation shared by
	/// the batch. A result's access policy must provide its own visibility.
	/// Returning `None` disables proof use, live access and task sharing across requests.
	/// Equal bindings allow public handlers to share tasks under this
	/// configuration. Protected handlers also need the same declaration,
	/// resource and visibility. Each task input must still include
	/// every other fact that affects access, execution or results.
	/// The loader can still run without a binding.
	/// Only deliberately public data may share a constant binding. The value must
	/// round-trip through finite JSON within 4096 bytes. A failed projection
	/// fails this request without exposing an anonymous result. Proofs
	/// expire within two minutes. Services maintain at most 1024 local proofs.
	pub fn new<Principal: Serialize + DeserializeOwned + PartialEq + Send + Sync + 'static>(
		keyset: &Keyset,
		policy_version: NonZeroU64,
		bind_request_fn: impl Fn(&http::request::Parts, &http::Extensions) -> Option<Principal>
		+ Send
		+ Sync
		+ 'static,
	) -> Result<Self, CoherenceConfigError> {
		let instance = generate_random_byte_array::<32>().map_err(CoherenceConfigError::Random)?;
		let task_bindings = TaskBindingDomain::default();
		Ok(Self {
			keyset: keyset
				.derive_child_keyset(COHERENCE_PROOF_PURPOSE)
				.map_err(CoherenceConfigError::Keyset)?,
			policy_version,
			bind_request_fn: Box::new(move |parts, extensions| {
				let Some(principal) = bind_request_fn(parts, extensions) else {
					return Ok(None);
				};
				let bytes = serde_json::to_vec(&primitives_rs::serialization::json::FiniteFloats(
					&principal,
				))
				.map_err(|_| ())?;
				let encoded = Arc::new(SecretBytes::from_vec(bytes));
				if encoded.len() > MAX_COHERENCE_TOKEN_BYTES {
					return Err(());
				}
				let projection: Principal =
					serde_json::from_slice(encoded.expose_secret()).map_err(|_| ())?;
				if projection != principal {
					return Err(());
				}
				Ok(Some(Binding {
					tasks: task_bindings.bind(encoded.clone()).ok_or(())?,
					encoded,
				}))
			}),
			instance: ENCODING.encode(&instance),
			local: Mutex::default(),
			live: None,
		})
	}

	/// Check the subscription policy before reading the request body.
	/// After the upload, verify that the grant is still current and check
	/// each result's access policy. The binding identifies the caller. Each policy must
	/// independently verify the credentials on the subscription request.
	/// A denied subscription requires a fresh read. Service failures can retry.
	pub fn enable_live_updates<G: Send + Sync + 'static>(
		mut self,
		access: impl Into<Access<State, (), (), G>>,
	) -> Self {
		self.live = Some(Live::new(COHERENCE_PATH, access.into()));
		self
	}

	/// Enable [live updates](Self::enable_live_updates) under a deployment
	/// prefix. Use the full path, for example `/app/.vorma/coherence`. The host must
	/// deliver this same path to Vorma, including the prefix. The server checks
	/// the subscription policy after middleware for that path succeeds.
	pub fn enable_live_updates_at<G: Send + Sync + 'static>(
		mut self,
		access: impl Into<Access<State, (), (), G>>,
		path: &'static str,
	) -> Result<Self, CoherenceConfigError> {
		if !path.ends_with(COHERENCE_PATH)
			|| vorma_contract::canonicalize_request_path(path).as_deref() != Ok(path)
			|| path.split('/').skip(1).any(|segment| {
				vorma_contract::decode_path_segment(segment).map_or(true, |value| {
					value.contains(['/', '\\']) || value.chars().any(char::is_control)
				})
			}) {
			return Err(CoherenceConfigError::InvalidLivePath);
		}
		self.live = Some(Live::new(path, access.into()));
		Ok(self)
	}

	pub(crate) fn binding(&self, facts: &RequestFacts) -> Result<Option<Binding>, ()> {
		(self.bind_request_fn)(&facts.request_parts, &facts.middleware_extensions)
	}

	/// The access requirement for the configured subscription.
	pub fn live_access(&self) -> Option<&AccessInfo> {
		self.live.as_ref().map(|live| &live.rule.info)
	}

	/// The subscription path, if this service offers live updates.
	pub fn live_path(&self) -> Option<&'static str> {
		self.live.as_ref().map(|live| live.path)
	}
}

#[derive(Clone)]
struct CachedProof {
	expires: Instant,
	reads: ReadSet,
}

#[derive(Default)]
struct ProofCache {
	order: VecDeque<Arc<str>>,
	entries: HashMap<Arc<str>, CachedProof>,
}

impl ProofCache {
	fn remember(&mut self, token: Arc<str>, expires: Instant, reads: ReadSet) {
		while let Some(oldest) = self.order.front() {
			if self.order.len() < MAX_LOCAL_PROOFS && self.entries[oldest].expires > Instant::now()
			{
				break;
			}
			self.entries.remove(oldest);
			self.order.pop_front();
		}
		self.entries
			.insert(token.clone(), CachedProof { expires, reads });
		self.order.push_back(token);
	}
}

// A clock read can span a scheduling delay. Use the end of the sample to
// measure remaining local time and the start to reconstruct a local limit.
struct ProofClock {
	started: Instant,
	unix_time: Duration,
	finished: Instant,
}

impl ProofClock {
	fn sample() -> Option<Self> {
		let started = Instant::now();
		let unix_time = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
		Some(Self {
			started,
			unix_time,
			finished: Instant::now(),
		})
	}

	fn expiration_micros(&self, deadline: Instant) -> Option<u64> {
		let remaining = deadline.checked_duration_since(self.finished)?;
		self.unix_time
			.checked_add(remaining)?
			.as_micros()
			.try_into()
			.ok()
	}

	fn local_limit(&self, expires_micros: u64) -> Option<Instant> {
		// Rounding the sample down could extend this exclusive deadline.
		let remaining = Duration::from_micros(expires_micros).saturating_sub(self.unix_time);
		self.started.checked_add(remaining)
	}
}

fn decode(text: &str) -> Option<Vec<u8>> {
	ENCODING
		.decode(
			text,
			DecodeOptions {
				max_decoded_size: MAX_COHERENCE_TOKEN_BYTES,
			},
		)
		.ok()
}

pub(crate) struct ProofVersions<'a> {
	pub(crate) contract_version: &'a HeaderValue,
	pub(crate) live_version: &'a HeaderValue,
}

pub(crate) struct RequestCoherence<State> {
	plan: Arc<ServingPlan<State>>,
	config: Arc<CoherenceConfig<State>>,
	source: Coherence,
	associated_data: SecretBytes,
	middleware: CheckedReads,
	prior_routes: Option<Vec<Verified>>,
}

/// Only an authorized request may proceed to the upload. Its grant must
/// remain current until the subscription starts.
pub(crate) struct AuthorizedSubscription<'request, State> {
	request: &'request RequestCoherence<State>,
	input: CheckInput<State>,
	path: &'static str,
	grants: BatchGrants,
}

// Each policy starts reading at its own revision. A dependency can change
// before a later check reads it without invalidating an earlier grant.
struct BatchGrants {
	checks: Vec<CheckedReads>,
}

impl BatchGrants {
	fn new(middleware: &CheckedReads) -> Self {
		Self {
			checks: vec![middleware.clone()],
		}
	}

	fn snapshot(&self, source: &Coherence) -> Result<CheckedReads, AccessFailure> {
		// Inheritance checks each original revision. The final snapshot
		// also detects changes that occur while we combine the grants.
		CheckedReads::collect(source, &source.collect(), &self.checks)
			.map_err(|_| AccessFailure::Denied)
	}
}

struct CheckedBatch {
	entries: Vec<Verified>,
	grants: BatchGrants,
}

struct RemoteProof {
	index: usize,
	checkpoint: Vec<u8>,
}

#[derive(Clone)]
struct Verified {
	access: CoherenceAccess,
	barrier: ReadCollector,
	token: String,
	target: CoherenceTarget,
	keys: Vec<DependencyKey>,
	expiry: ReadDeadline,
	valid: bool,
}

#[derive(Clone, Copy)]
enum ProofUse {
	Header,
	Subscription,
}

impl<State: Send + Sync + 'static> RequestCoherence<State> {
	pub(crate) async fn bind(
		config: &Arc<CoherenceConfig<State>>,
		plan: &Arc<ServingPlan<State>>,
		ctx: &TaskScope<State>,
		facts: &RequestFacts,
		versions: ProofVersions<'_>,
	) -> Option<Self> {
		let identity = &facts.middleware_extensions.get::<Binding>()?.encoded;
		if identity.is_empty() || identity.len() > MAX_COHERENCE_TOKEN_BYTES {
			return None;
		}
		let associated_data = SecretBytes::from_vec(
			serde_json::to_vec(&(
				PROTOCOL_VERSION,
				config.policy_version,
				&facts.latest_known_client_build_id,
				versions.contract_version.as_bytes(),
				versions.live_version.as_bytes(),
				identity.expose_secret(),
			))
			.ok()?,
		);
		let mut request = Self {
			plan: plan.clone(),
			config: Arc::clone(config),
			source: ctx.coherence().clone(),
			associated_data,
			middleware: CheckedReads::collect(ctx.coherence(), ctx.reads(), []).ok()?,
			prior_routes: None,
		};
		if matches!(
			&facts.kind,
			crate::ctx::RequestKind::Page {
				mode: crate::PageRequestMode::Render(crate::PageRenderMode::NavPayload(_)),
				..
			}
		) && let Some(header) = proof_header(&facts.request_parts.headers)
		{
			request.prior_routes = request.verify(header, ProofUse::Header).await;
		}
		Some(request)
	}

	pub(crate) fn wire(&self) -> CoherenceWire {
		CoherenceWire {
			live_path: self.config.live_path(),
		}
	}

	fn seal(
		&self,
		target: CoherenceTarget,
		approval: &Approval,
		reads: &ReadCollector,
	) -> Option<String> {
		// Middleware alone cannot stand in for the loader declaring its reads.
		if reads.snapshot()?.keys().is_empty() {
			return None;
		}
		if let Some(policy) = &approval.policy {
			reads.inherit(&policy.set);
		}
		reads.inherit(&self.middleware.set);
		let reads = reads.snapshot()?;
		let clock = ProofClock::sample()?;
		let limit = clock.started.checked_add(MAX_LIFETIME)?;
		let deadline = reads.expires_at().map_or(limit, |at| at.min(limit));
		let expires_micros = clock.expiration_micros(deadline)?;
		// A local monotonic deadline cannot be translated to another host's
		// clock. Source-clock deadlines can be checked by the shared provider.
		let checkpoint = reads.checkpoint().map(|bytes| ENCODING.encode(bytes));
		let proof = CoherenceProof {
			version: COHERENCE_PROOF_VERSION,
			access: approval.access.clone(),
			instance: self.config.instance.clone(),
			target,
			issued_micros: clock.unix_time.as_micros().try_into().ok()?,
			expires_micros,
			source_expiry_micros: reads.expires_at_source_micros(),
			keys: reads
				.keys()
				.iter()
				.map(|key| ENCODING.encode(key.as_bytes()))
				.collect(),
			checkpoint,
		};
		let payload = SecretBytes::from_vec(serde_json::to_vec(&proof).ok()?);
		if payload.len() > MAX_COHERENCE_TOKEN_BYTES {
			return None;
		}
		let envelope = encryption::encrypt(
			&self.config.keyset,
			EncryptInput {
				plaintext: payload.expose_secret(),
				associated_data: self.associated_data.expose_secret(),
			},
		)
		.ok()?;
		let token = ENCODING.encode(&envelope);
		if token.len() > MAX_COHERENCE_TOKEN_BYTES
			|| deadline <= Instant::now()
			|| !self.source.is_current(&reads)
			|| self.middleware.current().is_err()
			|| approval
				.policy
				.as_ref()
				.is_some_and(|policy| policy.current().is_err())
		{
			return None;
		}
		self.config
			.local
			.lock()
			.ok()?
			.remember(Arc::from(token.as_str()), deadline, reads);
		Some(token)
	}

	async fn verify(&self, encoded: &[u8], purpose: ProofUse) -> Option<Vec<Verified>> {
		let tokens: Vec<String> = serde_json::from_slice(encoded).ok()?;
		let max_count = match purpose {
			ProofUse::Header => MAX_COHERENCE_HEADER_TOKENS,
			ProofUse::Subscription => MAX_COHERENCE_LIVE_TOKENS,
		};
		if tokens.is_empty() || tokens.len() > max_count {
			return None;
		}
		let mut prior = Vec::with_capacity(tokens.len());
		let mut remote = Vec::new();
		for token in tokens {
			if token.len() > MAX_COHERENCE_TOKEN_BYTES {
				return None;
			}
			let envelope = decode(&token)?;
			let bytes = encryption::decrypt(
				&self.config.keyset,
				DecryptInput {
					envelope: &envelope,
					associated_data: self.associated_data.expose_secret(),
				},
			)
			.ok()?;
			let proof: CoherenceProof = serde_json::from_slice(bytes.expose_secret()).ok()?;
			let clock = ProofClock::sample()?;
			if proof.version != COHERENCE_PROOF_VERSION || proof.keys.is_empty() {
				return None;
			}
			// Server-only variants can retire without a new browser build.
			// An authenticated proof still needs its selected implementation.
			let retired = Self::rule(&self.plan, &proof.target).is_none();
			let mut local_limit =
				if retired || clock.unix_time < Duration::from_micros(proof.issued_micros) {
					clock.started
				} else {
					clock.local_limit(proof.expires_micros)?
				};
			let keys = proof
				.keys
				.iter()
				.map(|key| DependencyKey::from_bytes(&decode(key)?).ok())
				.collect::<Option<Vec<_>>>()?;
			let local = proof.instance == self.config.instance;
			let cached = if local {
				self.config
					.local
					.lock()
					.ok()?
					.entries
					.get(token.as_str())
					.cloned()
			} else {
				None
			};
			if let Some(cached) = &cached {
				local_limit = local_limit.min(cached.expires);
			}
			// Start tracking before validation. Access checks and remote proof
			// validation can both suspend before the server uses this result.
			let expiry =
				ReadDeadline::for_proof(&self.source, local_limit, proof.source_expiry_micros);
			let barrier = self.source.collect();
			let valid = if let Some(cached) = cached {
				barrier.inherit(&cached.reads);
				expiry.current() && barrier.snapshot().is_some()
			} else {
				for key in &keys {
					barrier.record(key.clone());
				}
				if let Some(expiry_micros) = proof.source_expiry_micros {
					barrier.expire_at_source_micros(expiry_micros);
				}
				// A cache eviction leaves the authenticated checkpoint usable.
				// A foreign local-only proof is a miss for this entry. A live
				// watch must reject it to avoid a cross-server reload loop.
				if expiry.current() {
					if let Some(checkpoint) = proof.checkpoint.as_deref() {
						remote.push(RemoteProof {
							index: prior.len(),
							checkpoint: decode(checkpoint)?,
						});
					} else if !local && matches!(purpose, ProofUse::Subscription) {
						return None;
					}
				}
				false
			};
			prior.push(Verified {
				access: proof.access,
				barrier,
				token,
				target: proof.target,
				keys,
				expiry,
				valid,
			});
		}
		if !remote.is_empty() {
			let batch: Vec<_> = remote
				.iter()
				.map(|proof| CheckpointRead {
					checkpoint: &proof.checkpoint,
					keys: &prior[proof.index].keys,
					expires_at_source_micros: prior[proof.index].expiry.expires_at_source_micros(),
				})
				.collect();
			let validity = self.source.validate_checkpoints(&batch).await;
			for (proof, valid) in remote.into_iter().zip(validity) {
				prior[proof.index].valid = valid;
			}
		}
		Some(prior)
	}

	fn rule<'a>(plan: &'a ServingPlan<State>, target: &CoherenceTarget) -> Option<&'a Rule<State>> {
		match target {
			CoherenceTarget::View { pattern, .. } => {
				let loader = &plan
					.find_exact_view_node(pattern)?
					.kind
					.server_loader()?
					.server;
				loader.reusable.then_some(loader.rule.as_ref())
			}
			CoherenceTarget::Query { version, .. } => plan
				.query_rules
				.get(&HeaderValue::try_from(version.as_str()).ok()?)
				.map(AsRef::as_ref),
		}
	}

	pub(crate) fn route(
		&self,
		pattern: &str,
		params: &DecodedMatch,
		search: Option<&ParsedSearch>,
		reads: ReadCollector,
	) -> Evidence {
		let target = CoherenceTarget::View {
			pattern: pattern.to_owned(),
			params: params.params.clone(),
			splat: params.splat_values.clone(),
			search: search.map(|parsed| {
				parsed
					.raw_json
					.clone()
					.unwrap_or_else(|| parsed.value.to_string())
			}),
		};
		let prior = self
			.prior_routes
			.as_ref()
			.and_then(|entries| {
				entries
					.iter()
					.find(|entry| entry.target == target && entry.covers(&self.middleware))
			})
			.cloned();
		Evidence::collect(target, reads, prior)
	}

	pub(crate) fn query(
		version: &HeaderValue,
		uri: &http::Uri,
		input: &crate::declarations::ApiEndpointInputSource,
		reads: ReadCollector,
	) -> Evidence {
		use crate::declarations::ApiEndpointInputSource as Source;
		let Ok(version) = version.to_str() else {
			return Evidence::default();
		};
		let body: &[u8] = match input {
			Source::Json(body) => body,
			Source::FormData { .. } => return Evidence::default(),
			Source::None | Source::Search { .. } => &[],
		};
		let mut hash = blake3::Hasher::new();
		let uri = uri.to_string();
		hash.update(&(uri.len() as u64).to_be_bytes());
		hash.update(uri.as_bytes());
		hash.update(body);
		Evidence::collect(
			CoherenceTarget::Query {
				version: version.to_owned(),
				representation: ENCODING.encode(hash.finalize().as_bytes()),
			},
			reads,
			None,
		)
	}

	async fn recheck(
		rule: &Rule<State>,
		entry: &Verified,
		input: &CheckInput<State>,
		grants: &mut BatchGrants,
	) -> Result<(), AccessFailure> {
		match (&entry.access, &rule.recheck) {
			(CoherenceAccess::Public, None) => Ok(()),
			(
				CoherenceAccess::Protected {
					resource,
					visibility,
				},
				Some(check),
			) => {
				rule.prepare(input.clone()).await?;
				let resource = decode(resource).ok_or(AccessFailure::Denied)?;
				let conditions = AssertUnwindSafe(async { check(input.clone(), resource).await })
					.catch_unwind()
					.await
					.map_err(policy_panicked)??;
				conditions.reads.current()?;
				if encode_visibility(&conditions).as_ref() != Some(visibility) {
					return Err(AccessFailure::Denied);
				}
				let reads = &conditions.reads.set;
				if !reads.keys().iter().all(|key| entry.keys.contains(key)) {
					return Err(AccessFailure::Denied);
				}
				grants.checks.push(conditions.reads);
				Ok(())
			}
			_ => Err(AccessFailure::Denied),
		}
	}

	// The requesting endpoint owns this batch. All protected results share
	// its fresh request prerequisites, even across different proof targets.
	async fn recheck_batch(
		&self,
		pattern: &'static str,
		entries: Vec<Verified>,
		input: CheckInput<State>,
		mut grants: BatchGrants,
	) -> Result<CheckedBatch, AccessFailure> {
		let plan = Arc::clone(&self.plan);
		check_in_task(&HandlerLabel::ApiEndpoint(pattern), async move {
			for entry in &entries {
				// A retired declaration already invalidated this proof.
				if let Some(rule) = Self::rule(&plan, &entry.target) {
					Self::recheck(rule, entry, &input, &mut grants).await?;
				}
			}
			Ok(CheckedBatch { entries, grants })
		})
		.await
	}

	pub(crate) async fn invalidated(
		&self,
		pattern: &'static str,
		headers: &HeaderMap,
		writes: &[DependencyKey],
		input: CheckInput<State>,
	) -> Option<HeaderValue> {
		let header = proof_header(headers)?;
		let grants = BatchGrants::new(&self.middleware);
		// A duplicate request can wait for the original commit and then
		// report an empty write set. Check proofs after the handler returns.
		if !input
			.tasks
			.prepare_reads(self.source.authoritative_freshness())
			.await
		{
			return None;
		}
		let prior = self.verify(header, ProofUse::Header).await?;
		let batch = self
			.recheck_batch(pattern, prior, input, grants)
			.await
			.ok()?;
		let stale: Vec<_> = batch
			.entries
			.iter()
			.enumerate()
			.filter_map(|(index, item)| {
				(!item.current() || item.keys.iter().any(|key| writes.contains(key)))
					.then_some(index)
			})
			.collect();
		let header = serde_json::to_string(&stale).ok()?.parse().ok()?;
		batch.grants.snapshot(&self.source).ok()?;
		Some(header)
	}

	pub(crate) async fn authorize_subscription(
		&self,
		input: CheckInput<State>,
	) -> Result<AuthorizedSubscription<'_, State>, AccessFailure> {
		let live = self.config.live.as_ref().ok_or(AccessFailure::Denied)?;
		let check = live.check.clone();
		let request = input.clone();
		let mut grants = BatchGrants::new(&self.middleware);
		let opening = check_in_task(&HandlerLabel::ApiEndpoint(live.path), async move {
			check(request).await
		})
		.await?;
		if let Some(reads) = opening {
			grants.checks.push(reads);
		}
		grants.snapshot(&self.source)?;
		Ok(AuthorizedSubscription {
			request: self,
			input,
			path: live.path,
			grants,
		})
	}
}

impl<State: Send + Sync + 'static> AuthorizedSubscription<'_, State> {
	pub(crate) async fn subscribe(self, body: &[u8]) -> Result<Subscription, AccessFailure> {
		let Self {
			request,
			input,
			path,
			grants,
		} = self;
		if !input
			.tasks
			.prepare_reads(request.source.authoritative_freshness())
			.await
		{
			return Err(AccessFailure::Unavailable);
		}
		// Start after upload and catch-up, before validating any proofs.
		// Retain dependencies from before the upload across both checks.
		let changes = request.source.subscribe();
		grants.snapshot(&request.source)?;
		let entries = request
			.verify(body, ProofUse::Subscription)
			.await
			.ok_or(AccessFailure::Denied)?;
		let CheckedBatch { entries, grants } =
			request.recheck_batch(path, entries, input, grants).await?;
		let authorization = grants.snapshot(&request.source)?;
		let deadline = entries
			.iter()
			.map(|item| item.expiry.clone())
			.chain(authorization.deadline.clone())
			.reduce(ReadDeadline::earliest)
			.ok_or(AccessFailure::Denied)?;
		Ok(Subscription {
			entries,
			deadline,
			authorization,
			changes,
		})
	}
}

impl Verified {
	fn current(&self) -> bool {
		self.valid && self.expiry.current() && self.barrier.snapshot().is_some()
	}

	fn covers(&self, grant: &CheckedReads) -> bool {
		let reads = &grant.set;
		self.current()
			&& grant.current().is_ok()
			&& reads.keys().iter().all(|key| self.keys.contains(key))
			&& reads
				.expires_at()
				.is_none_or(|at| self.expiry.limit() <= LocalDeadline::At(at))
			&& reads.expires_at_source_micros().is_none()
	}
}

fn encode_visibility(conditions: &Conditions) -> Option<Vec<String>> {
	Some(
		conditions
			.visibility
			.as_ref()?
			.iter()
			.map(|scope| ENCODING.encode(scope))
			.collect(),
	)
}

struct Approval {
	access: CoherenceAccess,
	policy: Option<Box<CheckedReads>>,
}

enum Decision {
	Reuse(String),
	Fresh(Approval),
}

#[derive(Clone, Default)]
pub(crate) struct Evidence(Option<Arc<ReadEvidence>>);

struct ReadEvidence {
	target: CoherenceTarget,
	reads: ReadCollector,
	prior: Option<Verified>,
	decision: std::sync::OnceLock<Decision>,
}

impl Evidence {
	fn collect(target: CoherenceTarget, reads: ReadCollector, prior: Option<Verified>) -> Self {
		Self(Some(Arc::new(ReadEvidence {
			target,
			reads,
			prior,
			decision: Default::default(),
		})))
	}

	// Only the invocation that holds the typed grant can skip the data read.
	pub(crate) fn authorize<G>(&self, info: &AccessInfo, authorized: &Authorization<G>) -> bool {
		let Some(evidence) = &self.0 else {
			return false;
		};
		let approval = match info {
			AccessInfo::Public => Approval {
				access: CoherenceAccess::Public,
				policy: None,
			},
			AccessInfo::Protected(_) => {
				let Some(conditions) = &authorized.conditions else {
					return false;
				};
				let (Some(resource), Some(visibility)) =
					(&authorized.resource, encode_visibility(conditions))
				else {
					return false;
				};
				Approval {
					access: CoherenceAccess::Protected {
						resource: ENCODING.encode(resource),
						visibility,
					},
					policy: Some(Box::new(conditions.reads.clone())),
				}
			}
		};
		let decision = if let Some(prior) = &evidence.prior
			&& prior.access == approval.access
			&& prior.current()
			&& approval
				.policy
				.as_ref()
				.is_none_or(|reads| prior.covers(reads))
		{
			Decision::Reuse(prior.token.clone())
		} else {
			Decision::Fresh(approval)
		};
		let reuse = matches!(decision, Decision::Reuse(_));
		assert!(evidence.decision.set(decision).is_ok());
		reuse
	}

	pub(crate) fn wire<S: Send + Sync + 'static>(
		&self,
		request: &RequestCoherence<S>,
		has_output: bool,
	) -> Option<RouteProofWire> {
		let evidence = self.0.as_ref()?;
		match evidence.decision.get()? {
			Decision::Reuse(token) => Some(RouteProofWire {
				coherence_token: token.clone(),
				unchanged: true,
			}),
			Decision::Fresh(approval) if has_output => Some(RouteProofWire {
				coherence_token: request.seal(
					evidence.target.clone(),
					approval,
					&evidence.reads,
				)?,
				unchanged: false,
			}),
			_ => None,
		}
	}
}

fn proof_header(headers: &HeaderMap) -> Option<&[u8]> {
	let header = one_header(headers, COHERENCE_HEADER)?;
	(header.len() <= MAX_COHERENCE_HEADER_BYTES).then(|| header.as_bytes())
}

pub(crate) fn one_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a HeaderValue> {
	let mut values = headers.get_all(name).iter();
	let value = values.next()?;
	values.next().is_none().then_some(value)
}

pub(crate) struct Subscription {
	entries: Vec<Verified>,
	deadline: ReadDeadline,
	authorization: CheckedReads,
	changes: broadcast::Receiver<Invalidation>,
}

impl Subscription {
	// The first notification ends this watch. The browser revalidates and
	// reconnects with its new proofs. Reconnect validation covers the gap.
	pub(crate) async fn next(mut self) -> Option<Vec<usize>> {
		// An expired proof identifies stale data. An expired grant forbids
		// sending even the indices of those stale results.
		let authorized = || self.authorization.current().is_ok();
		if !authorized() {
			return None;
		}
		let entries = self.entries;
		let stale: Vec<_> = entries
			.iter()
			.enumerate()
			.filter_map(|(index, item)| (!item.current()).then_some(index))
			.collect();
		if !stale.is_empty() {
			return authorized().then_some(stale);
		}
		// Only the shared deadline and the keys remain necessary while idle.
		let dependencies: Vec<_> = entries.into_iter().map(|entry| entry.keys).collect();
		let wait = async {
			loop {
				let change = self.changes.recv().await.ok()?;
				let Invalidation::Keys(keys) = change else {
					return None;
				};
				let stale: Vec<_> = dependencies
					.iter()
					.enumerate()
					.filter_map(|(index, dependencies)| {
						dependencies
							.iter()
							.any(|key| keys.contains(key))
							.then_some(index)
					})
					.collect();
				if !self.deadline.current() || !authorized() {
					return None;
				}
				if !stale.is_empty() {
					return Some(stale);
				}
			}
		};
		self.deadline.run(wait).await.flatten()
	}
}
