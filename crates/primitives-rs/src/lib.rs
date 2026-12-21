//! Focused software primitives enabled by independent Cargo features.
//!
//! Modules identify responsibilities. Equivalent TypeScript facilities in
//! `primitives-ts` use the same domain names, with slashes and kebab-case.
//!
//! | Domain | Facilities | Cargo features |
//! | --- | --- | --- |
//! | `encoding` | Canonical decimal integer text, binary-to-text encodings, and mnemonic byte encodings | unconditional (`decimal`), `byte-encoding`, `mnemonic` |
//! | `text::unicode` | Versioned normalization, full case folding, caseless keys, and character properties | `unicode` |
//! | `email` | Parsed mailboxes, hashed email identities, and application-selected normalization policies | `email` |
//! | `bytes` | Length-prefixed byte framing, lexicographic prefix bounds, and deterministic content-defined chunks | unconditional (framing), `byte-prefix-range`, `fastcdc` |
//! | `time` | Ceiling duration conversions, clamped float-second conversions, monotonic deadlines, and full-duration sleeps | unconditional, `tokio-time` (sleeps) |
//! | `future` | Panic-catching polling wrapper for `Unpin` futures | unconditional |
//! | `coherence` | Bounded dependency tracking and invalidation | `coherence` |
//! | `state_machine` | Pure typed transitions, effect recovery and deterministic execution | `state-machine` |
//! | `db::sqlite` | Owned synchronous SQLite transactions | `sqlite-transactions` |
//! | `db::sqlite::backup` | Consistent database snapshots and offline recovery with atomic file publication | `sqlite-backup` |
//! | `db::sqlite::records` | Transactional byte records and bounded ordered pages | `sqlite-records` |
//! | `db::records` | Byte identities and key ranges for namespaced records | `record-identity`, `record-key-range` |
//! | `id` | Random text, random words, and time-sortable IDs | `id` |
//! | `random` | Secure entropy, unit float sampling, and symmetric duration jitter | `random` |
//! | `secret_bytes` | Owned variable-length and fixed-length zeroizing secret buffers | `secret-bytes` |
//! | `crypto` | Hedged protocols and individually named algorithms | `crypto`, `crypto-json`, `password-derivation`, `signatures` |
//! | `crypto::totp` | RFC 6238 HMAC-SHA512 codes, bounded time windows, and enrollment URIs | `totp` |
//! | `rate_limit` | Token buckets and bounded per-key concurrency admission | `rate-limit` |
//! | `http` | Form data, cookies, CSRF, CSP hashes, conditional responses, and security headers | `form-data`, `form-data-multipart`, `cookie-headers`, `cookies`, `csrf`, `csp`, `conditional-responses`, `security-headers` |
//! | `http::media_types` | Media type parsing and the media type of a file name's extension | `media-types`, `media-types-by-extension` |
//! | `http::range_requests`, `http::file_bodies` | Byte range requests and response bodies that read a file's byte range | `range-requests`, `file-bodies` |
//! | `http::cross_origin_protection` | Cross-origin request checks | `cross-origin-protection` |
//! | `http::sse` | Bounded framing, incremental decoding, and owned server streams | `sse` |
//! | `serialization::json` | Bounded JSON encoding, decoding, and type-guided object-position validation | `json`, `json-secret`, `tsgen` |
//! | `serialization::versioned_state` | Explicit versioned codecs and JSON state documents | `versioned-state` |
//! | `io::bounded_reads` | Bounded synchronous and async reads | `io`, `io-async` |
//! | `io::cooperative` | Synchronous I/O cancellation and byte progress | `io` |
//! | `fs` | Directory-relative files, atomic writes, copies, moves, and exchanges | `fs`, `fs-json`, `fs-secret` |
//! | `os::credential_store` | Bounded byte secrets in explicit OS credential backends | `credential-store-secret-service`, `credential-store-macos-keychain` |
//! | `os::app_dirs` | Native user/application locations and ordered XDG config/data search paths | `app-dirs` |
//! | `processes` | Child processes, local locks, and shutdown signals | `child-process`, `process-lock`, `shutdown-signals` |
//! | `async_work::memoized_tasks` | Input-keyed async tasks and bounded passive observation | `tasks` |
//! | `html` | HTML construction, context-specific escaping, and name syntax | `html` |
//! | `path_matcher` | Flat and nested path matching | `path-matcher` |
//! | `tsgen` | Serde-aware TypeScript declarations | `tsgen` |
//!
//! The `crypto-json` feature enables both `crypto` and `json-secret`.
//! Features enable only their documented dependency closure. Native Rust UTF-8,
//! Result, and comparison facilities remain appropriate without library wrappers.
#![deny(missing_docs)]
#![forbid(unsafe_code)]

pub(crate) mod contract;

/// Reports whether a dot-separated host's final non-empty label is purely decimal
/// or hexadecimal (`0x`/`0X`), which WHATWG URL parsing treats as an IPv4 address.
#[cfg(any(
	feature = "cross-origin-protection",
	feature = "cookies",
	feature = "email"
))]
pub(crate) fn has_numeric_final_label(host: &str) -> bool {
	host.rsplit('.').next().is_some_and(|label| {
		!label.is_empty()
			&& (label.bytes().all(|byte| byte.is_ascii_digit())
				|| label
					.strip_prefix("0x")
					.or_else(|| label.strip_prefix("0X"))
					.is_some_and(|hex| hex.bytes().all(|byte| byte.is_ascii_hexdigit())))
	})
}

#[doc(hidden)]
#[allow(missing_docs)]
pub mod __internal {
	#[cfg(feature = "tasks")]
	pub fn observe_task_reads(
		reads: &crate::coherence::ReadCollector,
	) -> impl Fn() -> Option<crate::coherence::ReadSet> + use<> {
		reads.observe_snapshot()
	}

	#[cfg(feature = "tsgen")]
	pub mod tsgen {
		pub use crate::tsgen::recursive_aliases::strongly_connected_components_in_dependency_order;
		pub use crate::tsgen::type_module::render_resolved_module;
	}

	#[allow(unused_imports)]
	pub mod contract {
		pub use crate::contract::*;
	}

	#[cfg(all(feature = "process-lock", unix))]
	pub mod local_locks {
		pub use crate::processes::local_locks::internal_hooks::{
			open_lock_file_in_parent, validate_lock_path,
		};
	}

	#[cfg(feature = "crypto")]
	pub mod crypto_envelope {
		pub use crate::crypto::encryption::envelope::{
			AES_GCM_SIV_NONCE_OFFSET, BASE_HEADER_LEN, CASCADE_TAG_OVERHEAD_LEN, HEADER_LEN,
			LayerAssociatedDataInput, MAGIC, MAX_PADDED_PAYLOAD_LEN, MIN_PADDED_PAYLOAD_LEN,
			OUTER_MAC_LEN, SALT_LEN, SALT_OFFSET, SUITE_V3, TRUE_LENGTH_FIELD_LEN, VERSION,
			XCHACHA_NONCE_OFFSET, build_base_header, build_header, build_layer_associated_data,
			encrypt_with_key_and_fill, padded_payload_len_for_plaintext_len,
		};

		pub fn keyset_latest_key(keyset: &crate::crypto::keysets::Keyset) -> &crate::crypto::Key32 {
			keyset.latest_key()
		}
	}
}

#[cfg(feature = "email")]
pub mod email;

#[cfg(feature = "unicode")]
pub mod text;

#[cfg(feature = "rate-limit")]
pub mod rate_limit;

pub mod bytes;
pub mod encoding;
pub mod future;
pub mod time;

#[cfg(any(feature = "sqlite-transactions", feature = "record-identity"))]
pub mod db;

#[cfg(any(feature = "credential-store", feature = "app-dirs"))]
pub mod os;

#[cfg(feature = "random")]
pub mod random;

#[cfg(feature = "secret-bytes")]
pub mod secret_bytes;

#[cfg(feature = "io")]
pub mod io;

#[cfg(any(feature = "json", feature = "versioned-state"))]
pub mod serialization;

#[cfg(feature = "crypto")]
pub mod crypto;

#[cfg(feature = "id")]
pub mod id;

#[cfg(feature = "tasks")]
pub mod async_work;

#[cfg(feature = "coherence")]
pub mod coherence;

#[cfg(feature = "state-machine")]
pub mod state_machine;

#[cfg(feature = "path-matcher")]
pub mod path_matcher;

// The TsGen derive macro resolves its generated trait paths through this crate name.
#[cfg(feature = "tsgen")]
extern crate self as primitives_rs;

#[cfg(feature = "tsgen")]
pub mod tsgen;

#[cfg(feature = "html")]
pub mod html;

#[cfg(all(feature = "fs", any(unix, windows)))]
pub mod fs;

#[cfg(any(
	feature = "sse",
	feature = "cookie-headers",
	feature = "cookies",
	feature = "cross-origin-protection",
	feature = "csrf",
	feature = "csp",
	feature = "conditional-responses",
	feature = "security-headers",
	feature = "form-data",
	feature = "media-types",
	feature = "range-requests",
	feature = "file-bodies"
))]
pub mod http;

#[cfg(any(
	feature = "process-lock",
	feature = "child-process",
	feature = "shutdown-signals"
))]
pub mod processes;
