//! Internal protocol, wire, schema, header, format, and record constants
//! shared across `primitives-rs` modules and verification suites.

/// Version of the canonical dependency key encoding, independent of an
/// application's version of its dependency declarations.
#[cfg(feature = "coherence")]
pub const DEPENDENCY_KEY_ENCODING_VERSION: u8 = 1;

/// A zero-length namespace separates storage-provider keys from application keys.
#[cfg(feature = "coherence")]
pub const NATIVE_DEPENDENCY_NAMESPACE_LENGTH: u8 = 0;

/// JSON state envelope. Field order is part of the writer's byte representation.
#[cfg(feature = "versioned-state")]
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StateDocumentWire<'a, T> {
	#[serde(borrow)]
	pub(crate) schema: std::borrow::Cow<'a, str>,
	pub(crate) version: u32,
	pub(crate) state: T,
}

/// Key suffix that `TsGen` appends to serialize-phase definitions.
#[cfg(feature = "tsgen")]
pub const TSGEN_SERIALIZE_PHASE_KEY_SUFFIX: &str = "::serialize";

/// Key suffix that `TsGen` appends to deserialize-phase definitions.
#[cfg(feature = "tsgen")]
pub const TSGEN_DESERIALIZE_PHASE_KEY_SUFFIX: &str = "::deserialize";

/// Starts a generic specialization's list of one-based optional argument positions.
#[cfg(feature = "tsgen")]
pub const TSGEN_OPTIONAL_ARGUMENTS_SUFFIX: &str = "_Optional";

/// TypeScript's global namespace identifier.
#[cfg(feature = "tsgen")]
pub const TSGEN_GLOBAL_THIS: &str = "globalThis";

/// TypeScript's global type for arrays.
#[cfg(feature = "tsgen")]
pub const TSGEN_ARRAY_TYPE_NAME: &str = "Array";

/// TypeScript's global type for records.
#[cfg(feature = "tsgen")]
pub const TSGEN_RECORD_TYPE_NAME: &str = "Record";

/// The platform `FormData` type name in generated TypeScript.
#[cfg(feature = "tsgen")]
pub const TSGEN_FORM_DATA_TYPE_NAME: &str = "FormData";

/// The platform `Blob` type name in generated TypeScript.
#[cfg(feature = "tsgen")]
pub const TSGEN_BLOB_TYPE_NAME: &str = "Blob";

/// Fixed diagnostic header written at the start of a local process lock file.
#[cfg(feature = "process-lock")]
pub const PROCESS_LOCK_RECORD_PREFIX: &[u8] = b"primitives-process-lock-v1\npid=";

/// Windows directory data stream that all directory lock holders open.
#[cfg(all(feature = "process-lock", windows))]
pub(crate) const DIR_LOCK_STREAM_SUFFIX: &str = ":primitives-rs-dir-lock";

/// Temporary directory settings that process lock tests override in a child.
#[cfg(feature = "process-lock")]
pub const TEMP_DIR_ENV_VARS: [&str; 3] = ["TMPDIR", "TMP", "TEMP"];

/// Prefix of temporary files staged during atomic filesystem publication.
#[cfg(all(feature = "fs", any(unix, windows)))]
pub const ATOMIC_WRITE_TEMP_FILE_PREFIX: &str = ".primitives-";

/// Suffix of temporary files staged during atomic filesystem publication.
#[cfg(all(feature = "fs", any(unix, windows)))]
pub const ATOMIC_WRITE_TEMP_FILE_SUFFIX: &str = ".tmp";

/// Prefix of temporary directories staged during SQLite backup and recovery.
#[cfg(feature = "sqlite-backup")]
pub const SQLITE_BACKUP_TEMP_DIR_PREFIX: &str = ".primitives-sqlite-backup-";

/// Eight-byte SQLite rollback journal header magic.
#[cfg(feature = "sqlite-backup")]
pub const SQLITE_HOT_JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

/// Sixteen-byte SQLite 3 database header string.
#[cfg(feature = "sqlite-backup")]
pub const SQLITE_FORMAT_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// Metadata table name owned by the SQLite record store.
#[cfg(feature = "sqlite-records")]
pub const SQLITE_RECORD_STORE_TABLE: &str = "primitives_record_store";

/// Data table name owned by the SQLite record store.
#[cfg(feature = "sqlite-records")]
pub const SQLITE_RECORDS_TABLE: &str = "primitives_records";

/// Physical format identifier stored in the SQLite record store metadata row.
#[cfg(feature = "sqlite-records")]
pub const SQLITE_RECORDS_FORMAT_MAGIC: &[u8] = b"primitives.sqlite.records";

/// Versioned prefix for encoded OS credential-store records.
#[cfg(feature = "credential-store")]
pub const CREDENTIAL_STORE_RECORD_PREFIX: &str = "primitives-rs:credential:v1:";

/// Secret Service attribute key naming the credential service.
#[cfg(all(feature = "credential-store-secret-service", target_os = "linux"))]
pub const SECRET_SERVICE_ATTR_SERVICE: &str = "service";

/// Secret Service attribute key naming the credential account.
#[cfg(all(feature = "credential-store-secret-service", target_os = "linux"))]
pub const SECRET_SERVICE_ATTR_USERNAME: &str = "username";

/// Secret Service content type for stored credential records.
#[cfg(all(feature = "credential-store-secret-service", target_os = "linux"))]
pub const SECRET_SERVICE_CONTENT_TYPE: &str = "text/plain";

/// Prefix for human-readable labels created in the Secret Service keyring.
#[cfg(all(feature = "credential-store-secret-service", target_os = "linux"))]
pub const SECRET_SERVICE_LABEL_PREFIX: &str = "keyring:";

/// Environment variable listing XDG system configuration search directories.
#[cfg(feature = "app-dirs")]
pub const XDG_CONFIG_DIRS_ENV_VAR: &str = "XDG_CONFIG_DIRS";

/// Environment variable listing XDG system data search directories.
#[cfg(feature = "app-dirs")]
pub const XDG_DATA_DIRS_ENV_VAR: &str = "XDG_DATA_DIRS";

/// Default XDG system configuration search directory list.
#[cfg(feature = "app-dirs")]
pub const XDG_DEFAULT_CONFIG_DIRS: &str = "/etc/xdg";

/// Default XDG system data search directory list.
#[cfg(feature = "app-dirs")]
pub const XDG_DEFAULT_DATA_DIRS: &str = "/usr/local/share:/usr/share";

/// BLAKE3 domain-separation prefix for the Primitives mnemonic checksum.
#[cfg(feature = "mnemonic")]
pub const MNEMONIC_CHECKSUM_DOMAIN: &[u8] = b"mnemonic-codec/v1/checksum";

/// Standard host-locked cookie name prefix over HTTPS.
#[cfg(feature = "cookie-headers")]
pub const COOKIE_PREFIX_HOST: &str = "__Host-";

/// Standard secure cookie name prefix over HTTPS.
#[cfg(feature = "cookie-headers")]
pub const COOKIE_PREFIX_SECURE: &str = "__Secure-";

/// Loopback HTTP development cookie name prefix paired with `COOKIE_PREFIX_HOST`.
#[cfg(feature = "cookies")]
pub const COOKIE_PREFIX_DEV: &str = "__Dev-";

/// Associated-data domain label binding an encrypted cookie value to its scope.
#[cfg(feature = "cookies")]
pub const COOKIE_SCOPE_AD_DOMAIN: &[u8] = b"primitives-rs/cookies/v1/scope";

/// Child keyset purpose derived for encrypted cookies.
#[cfg(feature = "cookies")]
pub const COOKIE_ENCRYPTED_PURPOSE: &str = "primitives-rs.cookies.encrypted.v1";

/// The standard CSRF token cookie name before the transport prefix.
#[cfg(feature = "csrf")]
pub const CSRF_COOKIE_NAME: &str = "csrf_token";

/// The standard header for submitting a CSRF token.
#[cfg(feature = "csrf")]
pub const CSRF_HEADER_NAME: http::HeaderName = http::HeaderName::from_static("x-csrf-token");

/// Cache-Control header value attached to responses that set CSRF token cookies.
#[cfg(feature = "csrf")]
pub const CSRF_TOKEN_CACHE_CONTROL: &str = "private, no-store";

/// Last committed SSE cursor supplied on a resumed request.
#[cfg(feature = "sse")]
pub const HTTP_HEADER_LAST_EVENT_ID: &str = "last-event-id";

/// MIME media type for Server-Sent Events responses.
#[cfg(feature = "sse")]
pub const SSE_MEDIA_TYPE: &str = "text/event-stream";

/// Cache-Control header value attached to Server-Sent Events responses.
#[cfg(feature = "sse")]
pub const SSE_CACHE_CONTROL: &str = "no-cache";

/// Default SSE event type when a frame specifies no `event` field.
#[cfg(feature = "sse")]
pub const SSE_DEFAULT_EVENT_TYPE: &str = "message";

/// SSE wire field name for event payload lines.
#[cfg(feature = "sse")]
pub const SSE_FIELD_DATA: &str = "data";

/// SSE wire field name for custom event types.
#[cfg(feature = "sse")]
pub const SSE_FIELD_EVENT: &str = "event";

/// SSE wire field name for the stream cursor.
#[cfg(feature = "sse")]
pub const SSE_FIELD_ID: &str = "id";

/// SSE wire field name for reconnect delay overrides.
#[cfg(feature = "sse")]
pub const SSE_FIELD_RETRY: &str = "retry";

/// Encoded SSE comment frame emitted for idle keepalive intervals.
#[cfg(feature = "sse")]
pub const SSE_KEEPALIVE_FRAME: &[u8] = b":\n\n";

/// Canonical lowercase RFC 4648 Base32 alphabet.
#[cfg(any(feature = "byte-encoding", feature = "id"))]
pub const BASE32_LOWER_ALPHABET: &str = "abcdefghijklmnopqrstuvwxyz234567";

/// Canonical uppercase Crockford Base32 alphabet.
#[cfg(feature = "byte-encoding")]
pub const CROCKFORD_BASE32_ALPHABET: &str = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Stable identity for the FastCDC 2020 boundary algorithm.
#[cfg(feature = "fastcdc")]
pub const FASTCDC_ALGORITHM_ID: &str = "primitives-rs/fastcdc2020/v1";

/// Supported Unicode data version string.
#[cfg(feature = "unicode")]
pub const UNICODE_VERSION_18_0_0: &str = "18.0.0";

/// Media type for HTML `<script>` JSON-LD blocks.
#[cfg(feature = "html")]
pub const HTML_JSON_LD_MEDIA_TYPE: &str = "application/ld+json";

#[cfg(feature = "html")]
pub(crate) mod html {
	pub(crate) const VOID_ELEMENTS: &[&str] = &[
		"area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source",
		"track", "wbr",
		// Legacy parser rules also pop these immediately. In HTML, image
		// is processed as img. In SVG the foreign-content rules apply.
		"basefont", "bgsound", "frame", "image", "keygen", "param",
	];

	/// Attributes with a value that is one URL. Composite grammars, such as `srcset`
	/// and `ping`, are not URLs.
	pub(crate) const URL_ATTRS: &[&str] = &[
		"action",
		"background",
		"cite",
		"codebase",
		"data",
		"formaction",
		"href",
		"longdesc",
		"manifest",
		"poster",
		"profile",
		"src",
		"xlink:href",
	];

	/// SVG animation elements, in lowercase, with an `attributeName` attribute that
	/// selects the attribute set by their `to`, `from`, and `values` text.
	pub(crate) const SVG_ANIMATION_ELEMENTS: &[&str] =
		&["set", "animate", "animatemotion", "animatetransform"];

	pub(crate) const TEXT_URL_SCHEMES: &[&str] = &["http", "https", "mailto", "tel"];
}

/// Environment variable selecting the user XDG configuration directory.
#[cfg(feature = "app-dirs")]
pub const XDG_CONFIG_HOME_ENV_VAR: &str = "XDG_CONFIG_HOME";

/// Environment variable selecting the user XDG data directory.
#[cfg(feature = "app-dirs")]
pub const XDG_DATA_HOME_ENV_VAR: &str = "XDG_DATA_HOME";

/// Environment variable selecting the user XDG cache directory.
#[cfg(feature = "app-dirs")]
pub const XDG_CACHE_HOME_ENV_VAR: &str = "XDG_CACHE_HOME";

/// Environment variable selecting the user XDG state directory.
#[cfg(feature = "app-dirs")]
pub const XDG_STATE_HOME_ENV_VAR: &str = "XDG_STATE_HOME";

/// Environment variable selecting the user XDG runtime directory.
#[cfg(feature = "app-dirs")]
pub const XDG_RUNTIME_DIR_ENV_VAR: &str = "XDG_RUNTIME_DIR";

/// SQLite special path name for an in-memory database.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_IN_MEMORY_PATH: &str = ":memory:";

/// SQLite journal mode name for write-ahead logging.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_JOURNAL_MODE_WAL: &str = "wal";

/// SQLite journal mode name for rollback journal deletion.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_JOURNAL_MODE_DELETE: &str = "delete";

/// Default SQLite primary attached schema name.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_MAIN_SCHEMA: &str = "main";

/// SQLite integrity-check result value for an intact database.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_CHECK_OK: &str = "ok";

/// SQLite pragma name controlling macOS fullfsync durability.
#[cfg(all(feature = "sqlite-transactions", target_vendor = "apple"))]
pub const SQLITE_PRAGMA_FULLFSYNC: &str = "fullfsync";

/// SQLite pragma name controlling synchronous durability mode.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_PRAGMA_SYNCHRONOUS: &str = "synchronous";

/// SQLite synchronous setting value selecting EXTRA durability.
#[cfg(feature = "sqlite-backup")]
pub const SQLITE_SYNCHRONOUS_EXTRA: &str = "EXTRA";

/// SQLite pragma name controlling auto-vacuum mode.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_PRAGMA_AUTO_VACUUM: &str = "auto_vacuum";

/// SQLite pragma name controlling journal mode.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_PRAGMA_JOURNAL_MODE: &str = "journal_mode";

/// SQLite pragma name controlling foreign-key enforcement.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_PRAGMA_FOREIGN_KEYS: &str = "foreign_keys";

/// SQLite pragma name toggling read-only query mode.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_PRAGMA_QUERY_ONLY: &str = "query_only";

/// SQLite pragma name reporting total database pages.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_PRAGMA_PAGE_COUNT: &str = "page_count";

/// SQLite pragma name reporting free database pages.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_PRAGMA_FREELIST_COUNT: &str = "freelist_count";

/// SQLite pragma name reporting database page size.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_PRAGMA_PAGE_SIZE: &str = "page_size";

/// SQLite pragma name reading or writing the user schema version.
#[cfg(feature = "sqlite-backup")]
pub const SQLITE_PRAGMA_USER_VERSION: &str = "user_version";

/// SQLite pragma name running a full database integrity check.
#[cfg(feature = "sqlite-backup")]
pub const SQLITE_PRAGMA_INTEGRITY_CHECK: &str = "integrity_check";

/// SQLite pragma name running SQLite's read-only quick check.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_PRAGMA_QUICK_CHECK: &str = "quick_check";

/// SQLite statement that starts an immediate write transaction.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_SQL_BEGIN_IMMEDIATE: &str = "BEGIN IMMEDIATE";

/// SQLite statement that starts a deferred read transaction.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_SQL_BEGIN_DEFERRED: &str = "BEGIN DEFERRED";

/// SQLite statement that commits the active transaction.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_SQL_COMMIT: &str = "COMMIT";

/// SQLite statement that rolls back the active transaction.
#[cfg(feature = "sqlite-transactions")]
pub const SQLITE_SQL_ROLLBACK: &str = "ROLLBACK";

/// Companion file suffix for a SQLite rollback journal.
#[cfg(feature = "sqlite-backup")]
pub const SQLITE_JOURNAL_SUFFIX: &str = "-journal";

/// Companion file suffix for a SQLite write-ahead log.
#[cfg(feature = "sqlite-backup")]
pub const SQLITE_WAL_SUFFIX: &str = "-wal";

/// Companion file suffix for a SQLite WAL shared-memory index.
#[cfg(feature = "sqlite-backup")]
pub const SQLITE_SHM_SUFFIX: &str = "-shm";

/// Little-endian SQLite WAL header magic number.
#[cfg(feature = "sqlite-backup")]
pub const SQLITE_WAL_MAGIC_LE: u32 = 0x377f_0682;

/// Big-endian SQLite WAL header magic number.
#[cfg(feature = "sqlite-backup")]
pub const SQLITE_WAL_MAGIC_BE: u32 = 0x377f_0683;

/// Staged file name used inside temporary directories during online SQLite backup.
#[cfg(feature = "sqlite-backup")]
pub const SQLITE_STAGED_BACKUP_FILE_NAME: &str = "backup.db";

/// Staged file name used inside temporary directories during offline SQLite recovery.
#[cfg(feature = "sqlite-backup")]
pub const SQLITE_STAGED_RECOVERED_FILE_NAME: &str = "recovered.db";

/// Four-byte magic prefix opening every hedged encrypted envelope.
#[cfg(feature = "crypto")]
pub const CRYPTO_ENVELOPE_MAGIC: &[u8; 4] = b"ENVL";

/// Derivation purpose label for the envelope v3 XChaCha20-Poly1305 layer.
#[cfg(feature = "crypto")]
pub const CRYPTO_ENVELOPE_V3_XCHACHA_PURPOSE: &[u8] =
	b"primitives-rs/envelope/v3/xchacha20-poly1305";

/// Derivation purpose label for the envelope v3 AES-256-GCM-SIV layer.
#[cfg(feature = "crypto")]
pub const CRYPTO_ENVELOPE_V3_AES_GCM_SIV_PURPOSE: &[u8] =
	b"primitives-rs/envelope/v3/aes256-gcm-siv";

/// Derivation purpose label for the envelope v3 outer hedged MAC.
#[cfg(feature = "crypto")]
pub const CRYPTO_ENVELOPE_V3_OUTER_MAC_PURPOSE: &[u8] = b"primitives-rs/envelope/v3/outer-mac";

/// Domain label for version 1 hedged byte-stream hashing.
#[cfg(feature = "crypto")]
pub const CRYPTO_HASH_V1_BYTES_DOMAIN: &[u8] = b"primitives-rs/hash/v1/bytes";

/// Domain label for version 1 hedged structured-field hashing.
#[cfg(feature = "crypto")]
pub const CRYPTO_HASH_V1_FIELDS_DOMAIN: &[u8] = b"primitives-rs/hash/v1/fields";

/// Domain label for version 1 hedged key derivation.
#[cfg(feature = "crypto")]
pub const CRYPTO_KEY_DERIVATION_V1_DOMAIN: &[u8] = b"primitives-rs/key-derivation/v1";

/// Framing label separating ordered field lists in hedged key derivation and MAC transcripts.
#[cfg(feature = "crypto")]
pub const CRYPTO_FRAMED_FIELDS_LABEL: &[u8] = b"fields";

/// Derivation purpose label for version 1 keyed content addresses.
#[cfg(feature = "crypto")]
pub const CRYPTO_KEYED_CONTENT_ADDRESS_V1_PURPOSE: &[u8] =
	b"primitives-rs/keyed-content-address/v1";

/// Derivation purpose label for version 1 child keyset derivation.
#[cfg(feature = "crypto")]
pub const CRYPTO_KEYSET_V1_CHILD_PURPOSE: &[u8] = b"primitives-rs/keyset/v1/child";

/// Derivation purpose label for version 1 keyset purpose binding.
#[cfg(feature = "crypto")]
pub const CRYPTO_KEYSET_V1_PURPOSE_DOMAIN: &[u8] = b"primitives-rs/keyset/v1/purpose";

/// Customization domain label for version 1 hedged KMAC256 authentication.
#[cfg(feature = "crypto")]
pub const CRYPTO_MAC_V1_DOMAIN: &[u8] = b"primitives-rs/mac/v1";

/// Transcript domain label for version 1 hedged byte-stream MACs.
#[cfg(feature = "crypto")]
pub const CRYPTO_MAC_V1_BYTES_DOMAIN: &[u8] = b"primitives-rs/mac/v1/bytes";

/// Transcript domain label for version 1 hedged field-list MACs.
#[cfg(feature = "crypto")]
pub const CRYPTO_MAC_V1_FIELDS_DOMAIN: &[u8] = b"primitives-rs/mac/v1/fields";

/// Subkey derivation purpose label for the version 1 HMAC-SHA512 MAC branch.
#[cfg(feature = "crypto")]
pub const CRYPTO_MAC_V1_HMAC_SHA512_PURPOSE: &[u8] = b"primitives-rs/mac/v1/hmac-sha512";

/// Subkey derivation purpose label for the version 1 KMAC256 MAC branch.
#[cfg(feature = "crypto")]
pub const CRYPTO_MAC_V1_KMAC256_PURPOSE: &[u8] = b"primitives-rs/mac/v1/kmac256";

/// Derivation purpose label for version 2 secret verifiers.
#[cfg(feature = "crypto")]
pub const CRYPTO_SECRET_VERIFIER_V2_PURPOSE: &[u8] = b"primitives-rs/secret-verifier/v2";

/// Domain label for version 1 hedged proof-of-work digests.
#[cfg(feature = "crypto")]
pub const CRYPTO_HEDGED_WORK_V1_DOMAIN: &[u8] = b"primitives-rs/hedged-work/v1";

/// Domain label for version 1 hedged email-identity digests.
#[cfg(feature = "email")]
pub const EMAIL_IDENTITY_V1_DOMAIN: &[u8] = b"primitives-rs/email-identity/v1";

/// Domain label for version 1 Balloon(SHA3-512) password hashing.
#[cfg(feature = "password-derivation")]
pub const CRYPTO_BALLOON_SHA3_512_V1_DOMAIN: &[u8] = b"primitives-rs/balloon-sha3-512/v1";

/// Header prefix for version 2 hedged password-derivation parameters.
#[cfg(feature = "password-derivation")]
pub const CRYPTO_PASSWORD_DERIVATION_V2_PREFIX: &[u8; 5] = b"PWDK\x02";

/// Derivation purpose label binding the Argon2id branch and encoded parameters into the root key.
#[cfg(feature = "password-derivation")]
pub const CRYPTO_PASSWORD_DERIVATION_V2_ARGON2ID_PURPOSE: &[u8] =
	b"primitives-rs/password-derivation/v2/argon2id";

/// Derivation purpose label binding the Balloon(SHA3-512) branch and encoded parameters into the root key.
#[cfg(feature = "password-derivation")]
pub const CRYPTO_PASSWORD_DERIVATION_V2_BALLOON_PURPOSE: &[u8] =
	b"primitives-rs/password-derivation/v2/balloon-sha3-512";

/// Header prefix for version 3 password-sealed key records.
#[cfg(feature = "password-derivation")]
pub const CRYPTO_PASSWORD_SEALED_KEY_V3_PREFIX: &[u8; 5] = b"PSKY\x03";

/// Keyset purpose string for version 3 password-sealed key records.
#[cfg(feature = "password-derivation")]
pub const CRYPTO_PASSWORD_SEALED_KEY_V3_KEY_PURPOSE: &str = "primitives-rs.password-sealed-key.v3";

/// Associated-data context purpose label for version 3 password-sealed key records.
#[cfg(feature = "password-derivation")]
pub const CRYPTO_PASSWORD_SEALED_KEY_V3_CONTEXT_PURPOSE: &[u8] =
	b"primitives-rs/password-sealed-key/v3";

/// Header prefix for version 3 password-encrypted value records.
#[cfg(feature = "password-derivation")]
pub const CRYPTO_PASSWORD_ENCRYPTED_VALUE_V3_PREFIX: &[u8; 5] = b"PSVL\x03";

/// Keyset purpose string for version 3 password-encrypted value records.
#[cfg(feature = "password-derivation")]
pub const CRYPTO_PASSWORD_ENCRYPTED_VALUE_V3_KEY_PURPOSE: &str =
	"primitives-rs.password-encrypted-value.v3";

/// Associated-data context purpose label for version 3 password-encrypted value records.
#[cfg(feature = "password-derivation")]
pub const CRYPTO_PASSWORD_ENCRYPTED_VALUE_V3_CONTEXT_PURPOSE: &[u8] =
	b"primitives-rs/password-encrypted-value/v3";

/// Transcript domain label for version 1 hedged post-quantum signatures.
#[cfg(feature = "signatures")]
pub const CRYPTO_SIGNATURE_V1_DOMAIN: &[u8] = b"primitives-rs/signature/v1";

/// Subkey derivation purpose label for the version 1 SLH-DSA-SHA2-256f branch.
#[cfg(feature = "signatures")]
pub const CRYPTO_SIGNATURE_V1_SLH_DOMAIN: &[u8] = b"primitives-rs/signature/v1/slh-dsa-sha2-256f";

/// Subkey derivation purpose label for the version 1 ML-DSA-87 branch.
#[cfg(feature = "signatures")]
pub const CRYPTO_SIGNATURE_V1_ML_DOMAIN: &[u8] = b"primitives-rs/signature/v1/ml-dsa-87";

/// Header prefix for version 1 combined public keys.
#[cfg(feature = "signatures")]
pub const CRYPTO_SIGNATURE_V1_KEY_HEADER: &[u8; 5] = b"SPKY\x01";

/// Header prefix for version 1 combined signatures.
#[cfg(feature = "signatures")]
pub const CRYPTO_SIGNATURE_V1_SIGNATURE_HEADER: &[u8; 5] = b"SIGN\x01";

/// Scheme and authority prefix for TOTP provisioning URIs.
#[cfg(feature = "totp")]
pub const TOTP_URI_PREFIX: &str = "otpauth://totp/";

/// Query prefix introducing the Base32 secret parameter in a TOTP provisioning URI.
#[cfg(feature = "totp")]
pub const TOTP_URI_SECRET_QUERY: &str = "?secret=";

/// Query parameter prefix introducing the issuer in a TOTP provisioning URI.
#[cfg(feature = "totp")]
pub const TOTP_URI_ISSUER_PARAM: &str = "&issuer=";

/// Query parameter prefix introducing a non-default period in a TOTP provisioning URI.
#[cfg(feature = "totp")]
pub const TOTP_URI_PERIOD_PARAM: &str = "&period=";

/// Query parameter selecting seven TOTP digits.
#[cfg(feature = "totp")]
pub const TOTP_URI_DIGITS_7_PARAM: &str = "&digits=7";

/// Query parameter selecting eight TOTP digits.
#[cfg(feature = "totp")]
pub const TOTP_URI_DIGITS_8_PARAM: &str = "&digits=8";

/// Query parameter selecting SHA-512 for TOTP.
#[cfg(feature = "totp")]
pub const TOTP_URI_ALGORITHM_SHA512_PARAM: &str = "&algorithm=SHA512";

/// BLAKE3 derive-key context for HTTP entity tag generation.
#[cfg(feature = "conditional-responses")]
pub const HTTP_ETAG_V1_DERIVE_CONTEXT: &str = "primitives-rs/http-etag/v1";

/// Legacy Content-MD5 representation header stripped on 304 Not Modified responses.
#[cfg(feature = "conditional-responses")]
pub const HTTP_HEADER_CONTENT_MD5: &str = "content-md5";

/// RFC 9530 Content-Digest representation header stripped on 304 Not Modified responses.
#[cfg(feature = "conditional-responses")]
pub const HTTP_HEADER_CONTENT_DIGEST: &str = "content-digest";

/// RFC 9530 Repr-Digest representation header stripped on 304 Not Modified responses.
#[cfg(feature = "conditional-responses")]
pub const HTTP_HEADER_REPR_DIGEST: &str = "repr-digest";

/// Legacy Digest representation header stripped on 304 Not Modified responses.
#[cfg(feature = "conditional-responses")]
pub const HTTP_HEADER_DIGEST: &str = "digest";

/// Fetch metadata request header naming the relationship between initiator and target origins.
#[cfg(feature = "cross-origin-protection")]
pub const HTTP_HEADER_SEC_FETCH_SITE: &str = "sec-fetch-site";

/// `Sec-Fetch-Site` value indicating a same-origin request.
#[cfg(feature = "cross-origin-protection")]
pub const SEC_FETCH_SITE_SAME_ORIGIN: &str = "same-origin";

/// `Sec-Fetch-Site` value indicating a user-initiated navigation.
#[cfg(feature = "cross-origin-protection")]
pub const SEC_FETCH_SITE_NONE: &str = "none";

/// `Sec-Fetch-Site` value indicating a cross-site request.
#[cfg(feature = "cross-origin-protection")]
pub const SEC_FETCH_SITE_CROSS_SITE: &str = "cross-site";

/// `Sec-Fetch-Site` value indicating a same-site, cross-origin request.
#[cfg(feature = "cross-origin-protection")]
pub const SEC_FETCH_SITE_SAME_SITE: &str = "same-site";

/// Serialized opaque origin header value.
#[cfg(feature = "cross-origin-protection")]
pub const HTTP_ORIGIN_NULL: &str = "null";

/// Response header controlling Adobe cross-domain policy files.
#[cfg(feature = "security-headers")]
pub const HTTP_HEADER_X_PERMITTED_CROSS_DOMAIN_POLICIES: &str = "x-permitted-cross-domain-policies";

/// Response header setting Cross-Origin-Opener-Policy.
#[cfg(feature = "security-headers")]
pub const HTTP_HEADER_CROSS_ORIGIN_OPENER_POLICY: &str = "cross-origin-opener-policy";

/// Response header setting Cross-Origin-Embedder-Policy.
#[cfg(feature = "security-headers")]
pub const HTTP_HEADER_CROSS_ORIGIN_EMBEDDER_POLICY: &str = "cross-origin-embedder-policy";

/// Response header setting Cross-Origin-Resource-Policy.
#[cfg(feature = "security-headers")]
pub const HTTP_HEADER_CROSS_ORIGIN_RESOURCE_POLICY: &str = "cross-origin-resource-policy";

/// Response header setting Permissions-Policy.
#[cfg(feature = "security-headers")]
pub const HTTP_HEADER_PERMISSIONS_POLICY: &str = "permissions-policy";

/// Response header removed to avoid advertising server frameworks.
#[cfg(feature = "security-headers")]
pub const HTTP_HEADER_X_POWERED_BY: &str = "x-powered-by";

/// `X-Content-Type-Options` value disabling MIME sniffing.
#[cfg(feature = "security-headers")]
pub const HTTP_X_CONTENT_TYPE_OPTIONS_NOSNIFF: &str = "nosniff";

/// `X-Permitted-Cross-Domain-Policies` value disallowing policy files.
#[cfg(feature = "security-headers")]
pub const HTTP_PERMITTED_CROSS_DOMAIN_POLICIES_NONE: &str = "none";

/// Media type essence for URL-encoded HTML form submissions.
#[cfg(feature = "form-data")]
pub const FORM_URLENCODED_MEDIA_TYPE: &str = "application/x-www-form-urlencoded";

/// Media type essence for multipart HTML form submissions.
#[cfg(feature = "form-data")]
pub const FORM_MULTIPART_MEDIA_TYPE: &str = "multipart/form-data";

/// Media type parameter name selecting the multipart boundary.
#[cfg(feature = "form-data")]
pub const FORM_MULTIPART_BOUNDARY_PARAM: &str = "boundary";

/// Media type parameter name selecting the multipart part character set.
#[cfg(feature = "form-data-multipart")]
pub const FORM_PART_CHARSET_PARAM: &str = "charset";

/// Content-Disposition type token required on multipart form parts.
#[cfg(feature = "form-data-multipart")]
pub const FORM_DISPOSITION_TYPE_FORM_DATA: &[u8] = b"form-data";

/// Content-Disposition parameter name identifying a form field.
#[cfg(feature = "form-data-multipart")]
pub const FORM_DISPOSITION_PARAM_NAME: &[u8] = b"name";

/// Content-Disposition parameter name carrying a file upload name.
#[cfg(feature = "form-data-multipart")]
pub const FORM_DISPOSITION_PARAM_FILENAME: &[u8] = b"filename";

/// Content-Disposition extended parameter name carrying an encoded file upload name.
#[cfg(feature = "form-data-multipart")]
pub const FORM_DISPOSITION_PARAM_FILENAME_EXT: &[u8] = b"filename*";
