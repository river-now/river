//! HTTP and JSON wire payload structs shared between the Vorma server runtime,
//! tests, and Rust clients. Property names match Vorma's camelCase JSON wire
//! format.

use primitives_rs::path_matcher::Segment;
use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use serde_json::value::RawValue;

use crate::contract::TransitionMode;
use crate::search::SearchShape;

/// Ordered string pairs serialized as one JSON object.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OrderedObject<'a>(pub Vec<(&'a str, &'a str)>);

impl OrderedObject<'_> {
	/// Reports whether this object contains no entries.
	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}
}

impl Serialize for OrderedObject<'_> {
	fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		let mut map = serializer.serialize_map(Some(self.0.len()))?;
		for (name, value) in &self.0 {
			map.serialize_entry(name, value)?;
		}
		map.end()
	}
}

/// Wire encoding of one route's compiled nested path matcher pattern.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CompiledPatternWire<'a> {
	/// Present when matcher encoding changed the authored pattern spelling.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub pattern: Option<&'a str>,
	/// Compiled path matcher segments in route order.
	pub segments: &'a [Segment],
}

/// Assets for the component that handles a failure at one route position.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorViewWire<'a> {
	/// The route selects one definition when multiple routes share a module.
	pub pattern: &'a str,
	/// The module URL for the error component.
	pub import_url: &'a str,
	/// The styles that apply while the error component renders.
	#[serde(skip_serializing_if = "<[String]>::is_empty")]
	pub css_bundles: &'a [String],
}

impl<'a> ErrorViewWire<'a> {
	/// Describes the route's independently loadable error component.
	pub fn new(pattern: &'a str, module: &'a crate::contract::ClientModuleMetadata) -> Self {
		Self {
			pattern,
			import_url: &module.import_url,
			css_bundles: &module.css_bundle_urls,
		}
	}
}

/// Conditional reuse settings for this page.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoherenceWire {
	/// The origin-relative path for the client's live subscription.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub live_path: Option<&'static str>,
}

/// Proof of the successful output of a reusable data loader.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteProofWire {
	/// Opaque proof for this exact data and its dependencies.
	pub coherence_token: String,
	/// When true, use the value paired with this same submitted token.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub unchanged: bool,
}

/// One matched route position on the wire. Only successful positions have records.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteRecordWire<'a> {
	/// The browser must check with the server before it reuses this position.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub requires_server_read: bool,
	/// Present only for confirmed reusable data.
	#[serde(flatten, skip_serializing_if = "Option::is_none")]
	pub proof: Option<RouteProofWire>,
	/// Optional error component for this position.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub error_view: Option<ErrorViewWire<'a>>,
	/// Static styles in this view's cascade order.
	#[serde(skip_serializing_if = "<[String]>::is_empty")]
	pub css_bundles: &'a [String],
	/// Declared route pattern or reserved not-found pattern identifier.
	pub pattern: &'a str,
	/// Decoded dynamic path parameters in pattern order.
	#[serde(skip_serializing_if = "OrderedObject::is_empty")]
	pub params: OrderedObject<'a>,
	/// Decoded splat path segments when the pattern ends with `*`.
	#[serde(skip_serializing_if = "<[String]>::is_empty")]
	pub splat_values: &'a [String],
	/// Server-owned URL search parameter shape when this position parses search input.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub search_shape: Option<&'a SearchShape>,
	/// Parsed URL search input produced by the server for this position.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub search_input: Option<&'a serde_json::Value>,
	/// Client-owned URL search parameter shape when declared on this position.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub client_only_search_shape: Option<&'a SearchShape>,
	/// Published browser view module URL, or `None` (serialized as `null`) for
	/// a view without a client definition.
	pub import_url: Option<&'a str>,
	/// Navigation transition mode declared for this route position; omitted when `"blocking"`.
	#[serde(skip_serializing_if = "TransitionMode::is_blocking")]
	pub transition_mode: TransitionMode,
	/// Present on pages with conditional reuse and on `"immediate"` routes.
	/// True for server loaders including those with `()` output.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub has_server_loader: Option<bool>,
	/// Omitted for client-only positions, `()` outputs, and confirmed reuse.
	/// Present as `null` when a fresh output is JSON `null`.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub server_output: Option<&'a RawValue>,
}

/// The public part of a handler failure on the wire. The variant names the
/// failure's kind, and the serialized JSON field name follows the variant.
#[derive(Debug, Serialize)]
pub enum PublicError {
	/// The serialized form of a handler's declared error.
	#[serde(rename = "declaredError")]
	Declared(Box<RawValue>),
	/// The serialized form of a task middleware's rejection.
	#[serde(rename = "rejection")]
	Rejection(Box<RawValue>),
}

/// The HTTP status and optional public error in every failure response.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureWire<'a> {
	/// HTTP status code of the failure response.
	pub status: u16,
	/// Optional declared error or middleware rejection payload.
	#[serde(flatten)]
	pub public_error: Option<&'a PublicError>,
}

/// A page failure anchored at the first route position index that did not render.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageFailureWire<'a> {
	/// Optional error component for this position.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub error_view: Option<ErrorViewWire<'a>>,
	/// Zero-based index of the failing position in the matched route chain.
	pub index: usize,
	/// Failure status and optional public error payload.
	#[serde(flatten)]
	pub failure: FailureWire<'a>,
}

/// JSON error envelope returned by failed API endpoint responses.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EndpointErrorEnvelope<'a> {
	/// Endpoint failure details.
	pub failure: FailureWire<'a>,
}

/// Structured HTML head element on the navigation wire.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadElementWire<'a> {
	/// HTML element tag name.
	pub tag: &'a str,
	/// Ordered HTML attributes for the element.
	#[serde(skip_serializing_if = "OrderedObject::is_empty")]
	pub attrs: OrderedObject<'a>,
	/// Escaped inner HTML or text content of the element.
	#[serde(skip_serializing_if = "str::is_empty")]
	pub html: &'a str,
	/// Top-level rules for a structured style element, in cascade order.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub css_rules: Vec<&'a str>,
}

/// One managed document `<head>` item on the navigation wire.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum HeadItemWire<'a> {
	/// A structured HTML head element.
	Element(HeadElementWire<'a>),
	/// A raw HTML head fragment with its deduplication key.
	#[serde(rename_all = "camelCase")]
	RawHtml {
		/// Raw HTML markup injected between raw-HTML comment markers.
		raw_html: &'a str,
		/// 32-character lowercase hexadecimal deduplication key.
		key: String,
	},
}

/// Resolved attributes of `<html>`, `<head>`, and `<body>`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DocumentAttrsWire<'a> {
	/// Attributes applied to `<html>`.
	#[serde(skip_serializing_if = "OrderedObject::is_empty")]
	pub html: OrderedObject<'a>,
	/// Attributes applied to `<head>`.
	#[serde(skip_serializing_if = "OrderedObject::is_empty")]
	pub head: OrderedObject<'a>,
	/// Attributes applied to `<body>`.
	#[serde(skip_serializing_if = "OrderedObject::is_empty")]
	pub body: OrderedObject<'a>,
}

impl DocumentAttrsWire<'_> {
	/// Reports whether `html`, `head`, and `body` all have no attributes.
	pub fn is_empty(&self) -> bool {
		self.html.is_empty() && self.head.is_empty() && self.body.is_empty()
	}
}

/// Matched route records and optional failure shared by document and navigation payloads.
#[derive(Debug, Serialize)]
pub struct PageWire<'a> {
	/// Present only when the service enabled conditional reuse.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub coherence: Option<CoherenceWire>,
	/// Successful route position records in outermost-to-innermost order.
	pub routes: Vec<RouteRecordWire<'a>>,
	/// Number of leading positions common to all paths matching the leaf pattern.
	/// An absent field gives no guarantee for other paths.
	#[serde(
		rename = "guaranteedPrefixLength",
		skip_serializing_if = "Option::is_none"
	)]
	pub guaranteed_prefix_length: Option<std::num::NonZeroUsize>,
	/// Failure at the first position that did not render, if any.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub failure: Option<PageFailureWire<'a>>,
}

/// How the client can resolve a destination that matches a pack route.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PackResolution {
	/// The pack determines the winning route.
	Local,
	/// The pack determines the route, but the full chain must own every query key.
	StrictSearch,
	/// The server resolves this member when it wins the match.
	Server,
}

/// Fixed-width, conservative routing guard. Position zero tests the path
/// depth. Other positions test the length, first byte, and last byte of one
/// canonical segment against 32-bit occupancy masks. The final flag requires
/// a slash after that segment for flat trailing slash and subtree targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct PackPathGuard(pub usize, pub u32, pub u32, pub u32, pub bool);

/// The member's sorted position and its view and error stylesheet indices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct PackStyles(pub usize, pub Vec<usize>, pub Vec<usize>);

/// One route entry inside a local immediate transition pack on the wire.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImmediatePackRouteWire<'a> {
	/// The browser must check with the server before it reuses this position.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub requires_server_read: bool,
	/// Optional error component for this position.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub error_view: Option<ErrorViewWire<'a>>,
	/// Public hints about competing routes. A mask can identify a short segment.
	#[serde(skip_serializing_if = "<[PackPathGuard]>::is_empty")]
	pub path_guards: &'a [PackPathGuard],
	/// The GET task middleware must run even without server loader data.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub server_check: bool,
	/// Resolution policy when this route is the destination.
	pub resolution: PackResolution,
	/// Declared route pattern.
	pub pattern: &'a str,
	/// Compiled path matcher segments for local pack matching.
	pub compiled_pattern: CompiledPatternWire<'a>,
	/// Whether this route executes a Rust server loader.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub has_server_loader: bool,
	/// Server-owned URL search parameter shape when declared.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub search_shape: Option<&'a SearchShape>,
	/// Client-owned URL search parameter shape when declared.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub client_only_search_shape: Option<&'a SearchShape>,
}

/// One layout-scoped immediate transition pack attached to a bootstrap or navigation payload.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImmediatePackWire<'a> {
	/// Unique pack identifier.
	pub id: &'a str,
	/// The layout that selects this pack.
	pub shell_pattern: &'a str,
	/// Published URL of the module that exports the pack’s views and local routes.
	pub import_url: &'a str,
	/// Published URL paths of static chunk dependencies to preload.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub dep_urls: Vec<&'a str>,
	/// Styles to prepare for this pack. Each route defines its own cascade order.
	#[serde(skip_serializing_if = "<[String]>::is_empty")]
	pub css_bundle_urls: &'a [String],
	/// Indices in the pack's stylesheet list. The script is independent of stylesheet hashes.
	#[serde(skip_serializing_if = "<[PackStyles]>::is_empty")]
	pub styles: &'a [PackStyles],
}

/// Browser navigation JSON payload returned for `?vorma-json` requests.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NavPayload<'a> {
	/// Matched routes and optional page failure.
	#[serde(flatten)]
	pub page: PageWire<'a>,
	/// Deduplicated managed `<head>` items.
	pub head: Vec<HeadItemWire<'a>>,
	/// Resolved attributes for `<html>`, `<head>`, and `<body>`.
	#[serde(skip_serializing_if = "DocumentAttrsWire::is_empty")]
	pub document_attrs: DocumentAttrsWire<'a>,
	/// Additional module preload URLs beyond the client entry's static dependencies.
	#[serde(skip_serializing_if = "<[String]>::is_empty")]
	pub deps: &'a [String],
	/// Immediate transition packs for layouts that matched and committed in this response.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub immediate_packs: Vec<ImmediatePackWire<'a>>,
}

/// A page's assets that an asset preload request discloses, beyond the client
/// entry's own.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetPreloadPayload<'a> {
	/// Module URLs to preload: each disclosed view module and its static
	/// dependencies, in order and without duplicates.
	pub modules: Vec<&'a str>,
	/// CSS bundle URLs of the disclosed views, in order and without
	/// duplicates.
	pub css_bundles: Vec<&'a str>,
}

/// Initial HTML document bootstrap payload embedded in `#vorma-data-json`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BootstrapPayload<'a> {
	/// The initial document may supply the active page only.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub prohibits_reuse: bool,
	/// Matched routes and optional page failure.
	#[serde(flatten)]
	pub page: PageWire<'a>,
	/// Deterministic identifier of the active client build.
	pub client_build_id: &'a str,
	/// Version of the Vorma wire encoding.
	pub protocol_version: &'static str,
	/// Immutable script graph that can execute with the document's entry.
	pub runtime_version: &'a str,
	/// Page data contract shared by browser and bundled clients.
	pub contract_version: &'a str,
	/// Reserved version for live invalidation subscriptions.
	pub live_version: &'a str,
	/// Canonical request destination (path and optional non-empty query without a lone trailing `?`).
	pub destination: &'a str,
	/// Resolved attributes for `<html>`, `<head>`, and `<body>`.
	#[serde(skip_serializing_if = "DocumentAttrsWire::is_empty")]
	pub document_attrs: DocumentAttrsWire<'a>,
	/// Present as `true` only for development builds.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub is_dev: bool,
	/// Immediate transition packs for layouts that matched and committed in this response.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub immediate_packs: Vec<ImmediatePackWire<'a>>,
}
