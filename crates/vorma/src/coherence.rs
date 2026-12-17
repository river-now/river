//! Opt-in conditional reuse for data-only loaders and selective
//! invalidation of active views and queries. The runtime supplies one
//! invalidation source. Local sources keep proof references in this
//! service only. A provider can additionally verify portable checkpoints.
//!
//! Bind each response to the authorized session, principal, and any
//! request-dependent policy inputs. Every request still runs the applicable
//! middleware. Record permission dependencies there for live revocation.
//! Neither the proof nor its existence conveys authority to read data.

use crate::ctx::RequestFacts;
use crate::pattern::DecodedMatch;
use crate::search::ParsedSearch;
use http::{HeaderMap, HeaderValue};
use primitives_rs::async_work::memoized_tasks::TaskCtx;
pub use primitives_rs::coherence::{
	CheckpointRead, Coherence, DependencyKey, DependencyKeyError, Freshness, Invalidation,
	ReadCollector, ReadSet, RefreshCoherence, WriteCollector,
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
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;
use tokio::time::Instant;
use vorma_contract::contract::{
	COHERENCE_HEADER, COHERENCE_PATH, COHERENCE_PROOF_PURPOSE, COHERENCE_PROOF_VERSION,
	CoherenceProof, CoherenceTarget, MAX_COHERENCE_HEADER_BYTES, MAX_COHERENCE_HEADER_TOKENS,
	MAX_COHERENCE_LIVE_TOKENS, MAX_COHERENCE_TOKEN_BYTES, PROTOCOL_VERSION,
};
use vorma_contract::wire::{CoherenceWire, RouteProofWire};

/// Inputs of [`crate::View::reusable`]. A successful loader returns only its
/// output. Keep authentication, redirects based on request state, and other
/// HTTP or document effects in middleware or an ordinary view.
pub struct DataLoaderCtx<State, Params, Input> {
	pub(crate) binding: Option<Binding>,
	/// The application's shared runtime state.
	pub state: Arc<State>,
	/// Decoded dynamic parameters of this position.
	pub params: Params,
	/// Decoded server search input for this position.
	pub input: Input,
	/// Records the loader's dependencies and shares this request's task results.
	pub task_ctx: TaskCtx<State>,
}

impl<State, Params, Input> DataLoaderCtx<State, Params, Input> {
	/// Borrow the principal and policy inputs from [`CoherenceConfig::new`].
	/// For a callback returning `Option<Principal>`, call `binding::<Principal>()`.
	/// `None` means the service supplied no binding.
	/// A private loader must reject requests without an authorized principal.
	pub fn binding<Value: 'static>(&self) -> Result<Option<&Value>, BindingTypeError> {
		self.binding
			.as_ref()
			.map(|binding| binding.principal.downcast_ref().ok_or(BindingTypeError))
			.transpose()
	}
}

/// The loader requested a different type from the configured principal.
#[derive(Debug)]
pub struct BindingTypeError;

impl fmt::Display for BindingTypeError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str("requested binding type differs from the declared principal")
	}
}

impl std::error::Error for BindingTypeError {}

#[derive(Clone)]
pub(crate) struct Binding {
	encoded: Arc<SecretBytes>,
	principal: Arc<dyn std::any::Any + Send + Sync>,
}

type BindRequest =
	dyn Fn(&http::request::Parts, &http::Extensions) -> Result<Option<Binding>, ()> + Send + Sync;

/// Settings for [`crate::LoadedApp::service_with_coherence`].
pub struct CoherenceConfig {
	keyset: Keyset,
	policy_version: NonZeroU64,
	bind_request_fn: Box<BindRequest>,
	instance: String,
	local: Mutex<ProofCache>,
	live_path: Option<&'static str>,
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

impl CoherenceConfig {
	/// Derive proof keys from `keyset`. Services that verify one another's
	/// proofs must share keys and a policy version. Change `policy_version`
	/// when server-only data or dependency semantics change. Overlapping
	/// writers must cover both definitions while old readers are active.
	///
	/// After successful middleware, `bind_request_fn` receives request parts
	/// and the middleware's extensions. Return an unambiguous nonempty binding
	/// for the authenticated principal, session, and all policy variation.
	/// Returning `None` disables proof use and live access for this request.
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
					encoded,
					principal: Arc::new(projection),
				}))
			}),
			instance: ENCODING.encode(&instance),
			local: Mutex::default(),
			live_path: None,
		})
	}

	/// Offer a POST event stream for each active client. The binding callback
	/// must authorize the subscription request itself. Only indices or reset
	/// messages are sent. Refreshes use normal request paths.
	///
	/// If the middleware's reads cannot be verified, Vorma returns 403 and
	/// the client revalidates the page. A source refresh failure returns 503
	/// so that the client can retry the subscription.
	pub fn enable_live_updates(mut self) -> Self {
		self.live_path = Some(COHERENCE_PATH);
		self
	}

	/// Enable [live updates](Self::enable_live_updates) under a deployment
	/// prefix. Use the full path, for example `/app/.vorma/coherence`. The host must
	/// deliver this same path to Vorma, including the prefix. Middleware
	/// for that path authorizes the subscription.
	pub fn enable_live_updates_at(
		mut self,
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
		self.live_path = Some(path);
		Ok(self)
	}

	pub(crate) fn binding(&self, facts: &RequestFacts) -> Result<Option<Binding>, ()> {
		(self.bind_request_fn)(&facts.request_parts, &facts.middleware_extensions)
	}

	pub(crate) fn live_path(&self) -> Option<&'static str> {
		self.live_path
	}
}

#[derive(Default)]
struct ProofCache {
	order: VecDeque<Arc<str>>,
	entries: HashMap<Arc<str>, (Instant, ReadSet)>,
}

impl ProofCache {
	fn remember(&mut self, token: Arc<str>, expires: Instant, reads: ReadSet) {
		while let Some(oldest) = self.order.front() {
			if self.order.len() < MAX_LOCAL_PROOFS && self.entries[oldest].0 > Instant::now() {
				break;
			}
			self.entries.remove(oldest);
			self.order.pop_front();
		}
		self.entries.insert(token.clone(), (expires, reads));
		self.order.push_back(token);
	}
}

fn clock_micros() -> Option<u64> {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.ok()?
		.as_micros()
		.try_into()
		.ok()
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
	pub(crate) api_version: &'a HeaderValue,
}

pub(crate) struct RequestCoherence {
	config: Arc<CoherenceConfig>,
	source: Coherence,
	associated_data: SecretBytes,
	middleware: ReadSet,
	prior: Option<Vec<Verified>>,
}

struct Verified {
	token: String,
	target: CoherenceTarget,
	keys: Vec<DependencyKey>,
	expiry: Instant,
	valid: bool,
}

#[derive(Clone, Copy)]
enum ProofUse {
	Header,
	Subscription,
}

impl RequestCoherence {
	pub(crate) async fn bind<State>(
		config: &Arc<CoherenceConfig>,
		ctx: &TaskCtx<State>,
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
				versions.api_version.as_bytes(),
				identity.expose_secret(),
			))
			.ok()?,
		);
		let mut request = Self {
			config: Arc::clone(config),
			source: ctx.coherence().clone(),
			associated_data,
			middleware: ctx.reads().snapshot()?,
			prior: None,
		};
		if matches!(
			&facts.kind,
			crate::ctx::RequestKind::Page {
				mode: crate::PageRequestMode::Render(crate::PageRenderMode::NavPayload(_)),
				..
			} | crate::ctx::RequestKind::ApiEndpoint {
				matched: crate::MatchedApiEndpoint {
					kind: crate::ApiEndpointKind::Mutation,
					..
				},
				..
			}
		) && let Some(header) = one_header(&facts.request_parts.headers, COHERENCE_HEADER)
			&& header.len() <= MAX_COHERENCE_HEADER_BYTES
		{
			request.prior = request.verify(header.as_bytes(), ProofUse::Header).await;
		}
		Some(request)
	}

	pub(crate) fn wire(&self) -> CoherenceWire {
		CoherenceWire {
			live_path: self.config.live_path,
		}
	}

	fn seal(&self, target: CoherenceTarget, reads: &ReadCollector) -> Option<String> {
		// Middleware alone cannot stand in for the loader declaring its reads.
		if reads.snapshot()?.keys().is_empty() {
			return None;
		}
		reads.inherit(&self.middleware);
		let reads = reads.snapshot()?;
		let now = Instant::now();
		let issued_micros = clock_micros()?;
		let deadline = reads
			.expires_at()
			.map_or(now + MAX_LIFETIME, |at| at.min(now + MAX_LIFETIME));
		let expires_micros = issued_micros.checked_add(
			deadline
				.checked_duration_since(now)?
				.as_micros()
				.try_into()
				.ok()?,
		)?;
		// A local monotonic deadline cannot be translated to another host's
		// clock. Source-clock deadlines can be checked by the shared provider.
		let checkpoint = reads.checkpoint().map(|bytes| ENCODING.encode(bytes));
		let proof = CoherenceProof {
			version: COHERENCE_PROOF_VERSION,
			instance: self.config.instance.clone(),
			target,
			issued_micros,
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
			let wall_now_micros = clock_micros()?;
			if proof.version != COHERENCE_PROOF_VERSION || proof.keys.is_empty() {
				return None;
			}
			let now = Instant::now();
			let mut expiry = if wall_now_micros < proof.issued_micros {
				now
			} else {
				now.checked_add(Duration::from_micros(
					proof.expires_micros.saturating_sub(wall_now_micros),
				))?
			};
			if let Some(expires_at_source_micros) = proof.source_expiry_micros {
				expiry = expiry.min(
					self.source
						.source_expiration(expires_at_source_micros)
						.unwrap_or(now),
				);
			}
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
			let valid = if let Some((local_expiry, reads)) = cached {
				expiry = expiry.min(local_expiry);
				expiry > now && self.source.is_current(&reads)
			} else {
				// A cache eviction leaves the authenticated checkpoint usable.
				// A foreign local-only proof is a miss for this entry. A live
				// watch must reject it to avoid a cross-server reload loop.
				if expiry > now {
					if let Some(checkpoint) = proof.checkpoint.as_deref() {
						remote.push((prior.len(), decode(checkpoint)?, proof.source_expiry_micros));
					} else if !local && matches!(purpose, ProofUse::Subscription) {
						return None;
					}
				}
				false
			};
			prior.push(Verified {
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
				.map(
					|(index, checkpoint, expires_at_source_micros)| CheckpointRead {
						checkpoint,
						keys: &prior[*index].keys,
						expires_at_source_micros: *expires_at_source_micros,
					},
				)
				.collect();
			let validity = self.source.validate_checkpoints(&batch).await;
			for ((index, _, _), valid) in remote.into_iter().zip(validity) {
				prior[index].valid = valid;
			}
		}
		Some(prior)
	}

	pub(crate) fn route(
		&self,
		pattern: &str,
		params: &DecodedMatch,
		search: Option<&ParsedSearch>,
		reads: ReadCollector,
	) -> RouteEvidence {
		let search = search.map(|parsed| {
			parsed
				.raw_json
				.clone()
				.unwrap_or_else(|| parsed.value.to_string())
		});
		let target = CoherenceTarget::View {
			pattern: pattern.to_owned(),
			params: params.params.clone(),
			splat: params.splat_values.clone(),
			search,
		};
		if let Some(prior) = self.prior.as_ref().and_then(|prior| {
			prior.iter().find(|proof| {
				proof.valid
					&& proof.expiry > Instant::now()
					&& proof.target == target
					&& self
						.middleware
						.keys()
						.iter()
						.all(|key| proof.keys.contains(key))
					&& self.middleware.expires_at().is_none()
					&& self.middleware.expires_at_source_micros().is_none()
			})
		}) {
			return RouteEvidence::Unchanged(prior.token.clone());
		}
		RouteEvidence::Collect { target, reads }
	}

	pub(crate) fn query_token(&self, reads: &ReadCollector) -> Option<HeaderValue> {
		self.seal(CoherenceTarget::Query, reads)?.parse().ok()
	}

	pub(crate) fn invalidated(&self, writes: &[DependencyKey]) -> Option<HeaderValue> {
		let prior = self.prior.as_ref()?;
		let stale: Vec<_> = prior
			.iter()
			.enumerate()
			.filter_map(|(index, item)| {
				(!item.valid
					|| item.expiry <= Instant::now()
					|| item.keys.iter().any(|key| writes.contains(key)))
				.then_some(index)
			})
			.collect();
		serde_json::to_string(&stale).ok()?.parse().ok()
	}

	pub(crate) async fn subscribe(&self, body: &[u8]) -> Option<Subscription> {
		// Refresh and read the body before opening the receiver. Subscribe
		// before checking proofs so that a concurrent change cannot go unnoticed.
		let changes = self.source.subscribe();
		let entries = self.verify(body, ProofUse::Subscription).await?;
		if !self.source.is_current(&self.middleware) {
			return None;
		}
		let mut deadline = entries.iter().map(|item| item.expiry).min()?;
		if let Some(expiry) = self.middleware.expires_at() {
			deadline = deadline.min(expiry);
		}
		if let Some(expires_at_source_micros) = self.middleware.expires_at_source_micros() {
			deadline = deadline.min(self.source.source_expiration(expires_at_source_micros)?);
		}
		Some(Subscription {
			entries,
			deadline,
			authorization: self.middleware.clone(),
			changes,
		})
	}
}

pub(crate) fn one_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a HeaderValue> {
	let mut values = headers.get_all(name).iter();
	let value = values.next()?;
	values.next().is_none().then_some(value)
}

pub(crate) enum RouteEvidence {
	Untracked,
	Collect {
		target: CoherenceTarget,
		reads: ReadCollector,
	},
	Unchanged(String),
}

impl RouteEvidence {
	pub(crate) fn wire(
		&self,
		request: &RequestCoherence,
		has_output: bool,
	) -> Option<RouteProofWire> {
		match self {
			Self::Unchanged(token) => Some(RouteProofWire {
				coherence_token: token.clone(),
				unchanged: true,
			}),
			Self::Collect { target, reads } if has_output => Some(RouteProofWire {
				coherence_token: request.seal(target.clone(), reads)?,
				unchanged: false,
			}),
			_ => None,
		}
	}
}

pub(crate) struct Subscription {
	entries: Vec<Verified>,
	deadline: Instant,
	authorization: ReadSet,
	changes: broadcast::Receiver<Invalidation>,
}

impl Subscription {
	// The first notification ends this watch. The browser revalidates and
	// reconnects with its new proofs. Reconnect validation covers the gap.
	pub(crate) async fn next(mut self) -> Option<Vec<usize>> {
		let entries = self.entries;
		let deadline = self.deadline;
		let now = Instant::now();
		let stale: Vec<_> = entries
			.iter()
			.enumerate()
			.filter_map(|(index, item)| (!item.valid || item.expiry <= now).then_some(index))
			.collect();
		if !stale.is_empty() {
			return Some(stale);
		}
		loop {
			let change = tokio::time::timeout_at(deadline, self.changes.recv())
				.await
				.ok()?
				.ok()?;
			let Invalidation::Keys(keys) = change else {
				return None;
			};
			if Instant::now() >= deadline
				|| self
					.authorization
					.keys()
					.iter()
					.any(|key| keys.contains(key))
			{
				return None;
			}
			let stale: Vec<_> = entries
				.iter()
				.enumerate()
				.filter_map(|(index, entry)| {
					entry
						.keys
						.iter()
						.any(|key| keys.contains(key))
						.then_some(index)
				})
				.collect();
			if !stale.is_empty() {
				return Some(stale);
			}
		}
	}
}
