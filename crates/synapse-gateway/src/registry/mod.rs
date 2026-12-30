//! MCP registration-store backends.
//!
//! `SqliteRegistrationStore` (feature `registrations-sqlite`) and
//! `PostgresRegistrationStore` (feature `registrations-postgres`) both
//! implement `synapse_registration_store::RegistrationStore` against the
//! schema described by `migrations/0003_mcp_registrations.sql` —
//! `postgres.rs`'s module docs explain why that backend loads the same
//! migration file rather than re-implementing it inline, unlike
//! `tasks::postgres`. Neither feature is default-on, and this module
//! declares no unconditional dependency beyond
//! `synapse-registration-store`'s trait and types, so `cargo build -p
//! synapse-gateway --no-default-features` still succeeds with this module
//! compiled in (empty).
//!
//! `SqliteRegistrationStore` is meant to be proven correct by running the
//! shared conformance suite from `synapse_registration_store::conformance`
//! against it — see `tests/registration_store_conformance.rs`, which also
//! pins that `list_for_scope`'s query plan is an index range scan on
//! `(tenant, workspace, name)` with no separate sort pass, served by the
//! primary key's own index (see the migration file for why there is no
//! secondary index). `PostgresRegistrationStore`'s conformance run is
//! `#[ignore]`-gated on `SYNAPSE_TEST_POSTGRES_DSN`, matching
//! `tasks-postgres`'s precedent, since CI provides no Postgres service.
//! `synapse_registration_store::memory::MemoryRegistrationStore` (behind
//! that crate's `conformance` feature) is the reference implementation both
//! backends follow in structure and naming, exactly as
//! `tasks::sqlite::SqliteTaskStore`/`tasks::postgres::PostgresTaskStore`
//! follow `MemoryTaskStore`.
//!
//! [`connect_store`] mirrors `tasks::connect_backend`'s backend-selection
//! shape (match on a backend enum, fail naming the missing feature when the
//! match arm is compiled out), scoped down to what this task actually
//! wires: there is no fleet-wide "disabled" mode for registrations the way
//! `TasksMode` has one for tasks — a registration store, once a caller asks
//! `connect_store` for one, is not optional the way a task store can be.
//!
//! Task 7 (`main.rs`) is this module's first real startup call site:
//! `SYNAPSE_REGISTRY_BACKEND`/`SYNAPSE_REGISTRY_DSN` are read directly from
//! the process environment there, not through `crate::config::Config` — a
//! full `RegistryStoreConfig`-shaped field on `Config` (mirroring
//! `TasksMode`/`TaskBackend`) is left to whichever later task actually needs
//! this configurable through the same declarative/overlay machinery
//! `config.rs` serves everything else through; `config.rs` is not among
//! this task's files either, and nothing here reads from it.
//!
//! **Shared backend helpers.** `scope_part_to_col`/`col_to_scope_part`,
//! `to_text`/`parse_ts`, `headers_to_column`/`headers_from_column`,
//! `visibility_to_str`/`visibility_from_str`,
//! `sweepable_visibilities`, `source_to_str`/`source_from_str`, and
//! `db_err` live here, not duplicated in `sqlite.rs` and `postgres.rs`
//! the way they were before
//! Task 7 — `tasks/mod.rs` hoists its own two backends' shared helpers the
//! same way. This is more than ordinary deduplication: the decision to load
//! *one* migration file into both backends (see `postgres.rs`'s module doc)
//! is justified by `to_text`/`parse_ts` behaving identically across them,
//! and two independently-maintained copies would let that guarantee drift
//! unnoticed. `headers_to_column`/`headers_from_column` are the same shape
//! of seam for the one credential-bearing column: a backend that encrypted
//! and a backend that did not would write a table neither could fully read.
//! Gated behind `any(registrations-sqlite, registrations-postgres)`
//! since `db_err`'s `sqlx::Error` parameter only exists when at least one of
//! those features pulls in the (otherwise fully optional) `sqlx` dependency,
//! and `aes-gcm` is pulled in by exactly those two features too.

#[cfg(feature = "registrations-postgres")]
pub mod postgres;
#[cfg(feature = "registrations-sqlite")]
pub mod sqlite;

use std::sync::Arc;

use synapse_registration_store::RegistrationStore;

#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
use std::collections::HashMap;
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
use std::sync::OnceLock;

#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
use aes_gcm::aead::generic_array::typenum::Unsigned;
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng};
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
use aes_gcm::{Aes256Gcm, Key, Nonce};
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
use chrono::{DateTime, SecondsFormat, Utc};
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
use synapse_registration_store::{
    clamp_expiry, RegistrationSource, RegistrationStoreError, ScopedRegistration, Visibility,
};
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
use zeroize::Zeroizing;

/// Most rows [`RegistrationStore::list_all`] will return from either durable
/// backend before it stops and warns.
///
/// `list_all` is an unscoped `SELECT` read in full by **every replica at
/// every boot** — and, where `SYNAPSE_REGISTRY_RESYNC_SECS` is set, on
/// every re-sync tick as well (`spawn_registration_resync`) — and the
/// rows behind it are tenant-driven: self-service
/// registration is not rate-limited or capped per scope, and every
/// `DELETE` leaves a permanent `Shadowed` tombstone behind (see
/// `docs/.../mcp/registration.md`'s roadmap note). Without a cap, one
/// tenant's `POST`/`DELETE` loop decides how much memory every replica
/// allocates at startup and how long it takes to become ready. A cap plus a
/// loud warning is not the quota design that problem eventually needs — it
/// is the bound that keeps the failure legible in the meantime, since
/// hydrating a truncated registry degrades *resolution* (some rows resolve
/// fleet-ward) rather than killing the process.
///
/// 50_000 is chosen to sit far above any plausible legitimate fleet while
/// still bounding a single boot's allocation; the warning, not the number,
/// is the part an operator acts on — and it is no longer the only signal:
/// every truncating read bumps [`LIST_ALL_TRUNCATIONS`], which
/// `synapse_registry_list_all_truncated_total` exports whether the read was
/// boot hydration's or a re-sync tick's.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) const MAX_LIST_ALL_ROWS: i64 = 50_000;

#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn db_err(e: sqlx::Error) -> RegistrationStoreError {
    RegistrationStoreError::Backend(e.to_string())
}

/// Encode `ts` as the fixed-width RFC3339 text both durable backends store.
///
/// [`clamp_expiry`] first, always: `to_rfc3339_opts` is only fixed-width and
/// zero-padded for years `0000..=9999`, and outside that range it emits a
/// signed, variable-width year that [`parse_ts`] cannot read back. See
/// `synapse_registration_store::max_representable_expiry` for the two
/// guarantees that breaks — boot-time hydration, and `delete_expired`'s
/// text comparison — and why clamping is preferred to rejecting. Clamping
/// here rather than only at the two TTL-computation sites makes the encoder
/// total for any `DateTime<Utc>` a caller of the trait supplies, including
/// one that never went through those sites at all.
///
/// A present-day `now` (the only value `delete_expired` passes through
/// here) is unaffected: the clamp is a no-op everywhere inside the range.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn to_text(ts: DateTime<Utc>) -> String {
    clamp_expiry(ts).to_rfc3339_opts(SecondsFormat::Nanos, true)
}

#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn parse_ts(s: &str) -> Result<DateTime<Utc>, RegistrationStoreError> {
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| RegistrationStoreError::Backend(format!("invalid timestamp {s:?}: {e}")))
}

/// The environment variable carrying the AES-256-GCM key that
/// [`headers_to_column`] encrypts with: 32 raw bytes, standard base64 with
/// canonical padding (`openssl rand -base64 32`). Unset or empty means no
/// encryption — see [`headers_to_column`].
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) const HEADER_KEY_ENV: &str = "SYNAPSE_REGISTRY_ENCRYPTION_KEY";

/// Raw key length AES-256 requires, in bytes.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
const HEADER_KEY_LEN: usize = 32;

/// The form marker an encrypted `headers` column carries. A plaintext
/// column is the bare JSON object it has always been, and the two can never
/// be confused: `serde_json::to_string` of a map always begins with `{`.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
const HEADER_FORM_V1: &str = "v1:";

/// Nonce width for [`Aes256Gcm`], taken from the cipher's own associated
/// type rather than written out as `12`, so it cannot drift from whatever
/// `generate_nonce` actually produces.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
const NONCE_LEN: usize = <<Aes256Gcm as AeadCore>::NonceSize as Unsigned>::USIZE;

/// The AES-256-GCM key [`HEADER_KEY_ENV`] carries.
///
/// No `derive(Debug)`: this is key material, and the hand-written impl
/// below is what keeps it out of a `{:?}` of anything that ever comes to
/// hold one — the same rule `ScopedRegistration`'s redacting `Debug` follows
/// for the credentials this key protects.
///
/// **Zeroized on drop**, so the bytes do not linger in freed memory or in a
/// core dump. What that actually buys is narrow and worth stating rather
/// than implying: the key [`configured_header_key`] caches lives in a
/// `OnceLock` for the life of the process and is never dropped, deliberately
/// — it has to be there for every read and write. The copies this reclaims
/// are the transient ones: the key [`check_header_encryption`] parses at
/// boot purely to validate it and immediately drops, and every key a test
/// builds. The `Vec` base64 decodes into is covered separately, in
/// [`parse_header_key`], and AES's own expanded round-key schedule by
/// `aes`'s `zeroize` feature (see this crate's `Cargo.toml`) — three
/// different places the same 32 bytes would otherwise be left behind.
///
/// **Derived, not hand-written**, and the difference is not stylistic. A
/// bare `impl zeroize::ZeroizeOnDrop for HeaderKey {}` has no supertrait to
/// satisfy and no body: it compiles whatever this type's fields are and
/// generates no `Drop` at all, so it states the guarantee without providing
/// it — a trait bound asserted against it passes just the same. That is what
/// this first shipped as, and the mutation that should have caught it (field
/// unwrapped back to a bare array) passed. The derive expands to the `Drop`
/// that does the wiping, so the bound in this module's tests now means what
/// it reads as: remove the derive and the impl is gone and the test stops
/// compiling.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
#[derive(zeroize::ZeroizeOnDrop)]
pub(crate) struct HeaderKey([u8; HEADER_KEY_LEN]);

#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
impl std::fmt::Debug for HeaderKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HeaderKey([REDACTED])")
    }
}

/// Parse [`HEADER_KEY_ENV`] out of `env` — the pure half, taking the
/// environment as a plain map so both the "configured" and "absent"
/// branches are testable without mutating the real process environment,
/// exactly as `tasks::lease::replica_id_from` splits from `replica_id`.
///
/// `Ok(None)` is "no key configured" (unset, empty, or whitespace), the
/// zero-change default. `Err` is "a key was configured and this build
/// cannot use it", which must fail rather than degrade to `None`: an
/// operator who sets a malformed key has asked for encryption, and quietly
/// writing cleartext instead would be the one outcome they were trying to
/// avoid.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn header_key_from(
    env: &HashMap<String, String>,
) -> Result<Option<HeaderKey>, RegistrationStoreError> {
    env.get(HEADER_KEY_ENV)
        .map(|raw| raw.trim())
        .filter(|raw| !raw.is_empty())
        .map(parse_header_key)
        .transpose()
}

/// Decode one non-empty [`HEADER_KEY_ENV`] value.
///
/// Neither error arm quotes the value: a key that decoded to the wrong
/// length is still key material, and base64's own `DecodeError` names the
/// offending symbol, which is a byte of the configured value. The decoded
/// length is reported because it is the one fact an operator needs and
/// cannot infer, and because a wrong length is already not a usable key.
///
/// The decode lands in a [`Zeroizing`] `Vec`, not a bare one: base64 writes
/// the raw key into a heap allocation that outlives the copy into
/// [`HeaderKey`], and a plain `Vec<u8>` would return those bytes to the
/// allocator intact. That holds on the *failure* paths too, where the
/// allocation is dropped without a key ever being built.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
fn parse_header_key(raw: &str) -> Result<HeaderKey, RegistrationStoreError> {
    B64.decode(raw)
        .map(Zeroizing::new)
        .map_err(|_| {
            RegistrationStoreError::Backend(format!(
                "{HEADER_KEY_ENV} is not standard base64 with canonical padding (generate one \
                 with `openssl rand -base64 32`)"
            ))
        })
        .and_then(|bytes| {
            <[u8; HEADER_KEY_LEN]>::try_from(bytes.as_slice()).map_err(|_| {
                RegistrationStoreError::Backend(format!(
                    "{HEADER_KEY_ENV} decoded to {} bytes; AES-256-GCM needs exactly \
                     {HEADER_KEY_LEN}",
                    bytes.len()
                ))
            })
        })
        .map(HeaderKey)
}

/// The key this process is configured with, parsed once.
///
/// Reads the real process environment, so it is the authority at runtime;
/// [`check_header_encryption`] parses the same variable out of the map
/// `main.rs` hands `connect_store_from_env` purely so a malformed key fails
/// *boot* instead of first write. The two agree because that map is
/// `std::env::vars().collect()`.
///
/// The parse result — not just the key — is cached, so a malformed key is
/// reported on every call rather than only the first.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
fn configured_header_key() -> Result<Option<&'static HeaderKey>, RegistrationStoreError> {
    static HEADER_KEY: OnceLock<Result<Option<HeaderKey>, String>> = OnceLock::new();
    HEADER_KEY
        .get_or_init(|| {
            header_key_from(&std::env::vars().collect()).map_err(|error| error.to_string())
        })
        .as_ref()
        .map(Option::as_ref)
        .map_err(|error| RegistrationStoreError::Backend(error.clone()))
}

/// Encode a registration's outbound `headers` for storage — the single
/// write-side seam **both** durable backends go through, for the same
/// reason [`to_text`] is: one migration file feeds two backends, and that
/// is only sound while the two encode identically, which two copies of this
/// would not guarantee.
///
/// **What this protects, and since when.** `headers` exists to carry a
/// customer's own `Authorization: Bearer …` to their own MCP server, and
/// until this function it was `serde_json::to_string`'d straight into the
/// column. That is not a gap BYO-MCP is about to open: it has been open
/// since the store shipped, and `deregister_scoped` widens it on every
/// delete, copying `url`, `policy` **and `headers`** forward into a
/// `Visibility::Shadowed` tombstone with `expires_at: None` — a row the
/// expiry sweep's allow-list deliberately never removes (see
/// [`sweepable_visibilities`]). Every deregistration has therefore left a
/// live credential at rest, permanently. `Visibility::Disabled` rows keep
/// theirs too, by design, so a resume can dial the server again.
///
/// **Opt-in, not mandatory.** With [`HEADER_KEY_ENV`] unset this writes
/// exactly the bytes it wrote before — the bare JSON object — and the only
/// difference an existing deployment sees in normal operation is one
/// warning at boot from [`check_header_encryption`]. (The one other
/// difference is on a path no healthy deployment takes: a column that fails
/// to *decode* now names its row, see [`error_for_row`].)
/// Requiring the key would break every
/// deployment on upgrade, which is worse than the exposure it closes;
/// setting the key is a configuration change with no migration, because
/// [`headers_from_column`] reads both forms.
///
/// With a key set: AES-256-GCM, a fresh nonce per write, stored as
/// `v1:<base64(nonce ‖ ciphertext ‖ tag)>`. The nonce is per-write and not
/// derived from the row, so re-upserting the same headers at the same
/// `(scope, name)` produces a different column each time — two rows with
/// equal credentials are not equal ciphertext.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn headers_to_column(
    headers: &HashMap<String, String>,
) -> Result<String, RegistrationStoreError> {
    headers_to_column_with(configured_header_key()?, headers)
}

/// [`headers_to_column`]'s body with the key passed in — see
/// [`header_key_from`] for why the env-reading half is split off.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn headers_to_column_with(
    key: Option<&HeaderKey>,
    headers: &HashMap<String, String>,
) -> Result<String, RegistrationStoreError> {
    serde_json::to_string(headers)
        .map_err(|e| RegistrationStoreError::Backend(format!("serialize headers: {e}")))
        .and_then(|json| match key {
            None => Ok(json),
            Some(key) => encrypt_headers(key, &json),
        })
}

/// AES-256-GCM `json` under `key`, as
/// `v1:<base64(nonce ‖ ciphertext ‖ tag)>` — `aead`'s `encrypt` appends the
/// authentication tag to the ciphertext it returns, so the two are framed
/// together and `decrypt` splits them back apart itself.
///
/// The error names nothing: an encrypt failure here is a cipher-level fault
/// with no detail an operator could act on, and the only values in scope
/// are the plaintext and the key.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
fn encrypt_headers(key: &HeaderKey, json: &str) -> Result<String, RegistrationStoreError> {
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key.0))
        .encrypt(&nonce, json.as_bytes())
        .map_err(|_| {
            RegistrationStoreError::Backend("encrypting registration headers failed".to_string())
        })
        .map(|ciphertext| {
            let framed: Vec<u8> = nonce.iter().copied().chain(ciphertext).collect();
            format!("{HEADER_FORM_V1}{}", B64.encode(framed))
        })
}

/// Decode a stored `headers` column, in either form — the read-side twin of
/// [`headers_to_column`], and likewise the only such decoder either backend
/// has.
///
/// A value carrying the `v1:` marker is decrypted; anything else is the bare
/// JSON object this store wrote before encryption existed and is parsed as
/// it always was. That is the whole of the backward-compatibility
/// guarantee: rows written before this function keep reading, with or
/// without a key configured.
///
/// Every row class reaches here, not just live ones — a `Shadowed`
/// tombstone and a `Disabled` pause both retain their headers (see
/// [`headers_to_column`]), so both must round-trip.
///
/// **A `v1:` row with no key, or the wrong key, is an `Err` here — but no
/// backend calls this directly.** Both go through
/// [`decode_fallible_columns`], whose [`retain_if_masking`] turns that `Err`
/// into a retained, masking row when the row's visibility is what protects
/// the scope, and leaves it an `Err` otherwise. This function stays a pure decoder with no
/// opinion about visibility so that the policy lives in exactly one place
/// and is readable on its own; see it for the rule and the reasoning.
///
/// **What losing the key actually costs, stated precisely**, because the
/// obvious summaries are both wrong. Unsetting it does *not* destroy
/// anything by itself: the ciphertext is still in the column and restoring
/// the same key recovers it. Rotating to a different key does destroy it,
/// since the old one is gone. And in between there is a third case that
/// retention created — **any write to that `(scope, name)` re-encodes the
/// column from whatever header map is in memory, which for a row
/// [`retain_if_masking`] retained is the empty one it
/// substituted.** Retaining the row is what makes such a write reachable at
/// all: the row now hydrates, so `registration_at_scope` finds it, so a
/// `PUT` or a `DELETE` gets past the 404 that used to answer both, and
/// either one overwrites the stored ciphertext with an encoded empty map. A
/// `Disabled` pause resumed in that state comes back with no credential, and
/// restoring the key afterwards recovers nothing.
///
/// That is a deliberate trade — a loud data loss that needs a second
/// operator action is better than a silent dial at a parent scope's
/// differently-credentialed upstream — but it is not a free one, and nothing
/// in this module may tell an operator the credential is "still on disk"
/// without saying "until the next write to this row".
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn headers_from_column(
    column: &str,
) -> Result<HashMap<String, String>, RegistrationStoreError> {
    headers_from_column_with(configured_header_key()?, column)
}

/// [`headers_from_column`]'s body with the key passed in — see
/// [`header_key_from`].
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn headers_from_column_with(
    key: Option<&HeaderKey>,
    column: &str,
) -> Result<HashMap<String, String>, RegistrationStoreError> {
    match column.strip_prefix(HEADER_FORM_V1) {
        // `strip_prefix`, never a `contains`: the marker is a property of
        // how the *column* was written, and a header value that happens to
        // read `v1:…` is ordinary data inside a JSON object that still
        // begins with `{`.
        None => serde_json::from_str(column)
            .map_err(|e| RegistrationStoreError::Backend(format!("parse headers: {e}"))),
        Some(encoded) => key
            .ok_or_else(|| {
                RegistrationStoreError::Backend(format!(
                    "registration headers are encrypted but {HEADER_KEY_ENV} is unset"
                ))
            })
            .and_then(|key| decrypt_headers(key, encoded)),
    }
}

/// Decrypt the base64 payload of a `v1:` column.
///
/// **Every failure arm collapses to one message that quotes nothing.** The
/// inputs in scope are ciphertext, key and — on the last arm — recovered
/// plaintext, and none of the three may appear in an error: not base64's
/// `DecodeError` (it names the offending symbol, a byte of the column), not
/// AEAD's (it carries no detail anyway), and not `serde_json`'s on the
/// decrypted bytes (its `invalid type`/`expected` messages can echo a
/// fragment of the value). Which arm failed is not a distinction an operator
/// can act on differently; the row identity, which they can, is attached by
/// [`error_for_row`] at each backend's call site.
///
/// The last arm is unreachable for anything this build wrote: GCM
/// authenticates, so a verifying tag means the plaintext is byte-for-byte
/// the `serde_json::to_string` of a `HashMap<String, String>`. It exists
/// for a `v1:` payload some *other* build framed differently, which the tag
/// would not catch if it also held the key.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
fn decrypt_headers(
    key: &HeaderKey,
    encoded: &str,
) -> Result<HashMap<String, String>, RegistrationStoreError> {
    let opaque = || {
        RegistrationStoreError::Backend(format!(
            "decrypting registration headers failed: the stored value was written under a \
             different {HEADER_KEY_ENV}, or is not a v1 ciphertext this build produced"
        ))
    };
    B64.decode(encoded)
        .map_err(|_| opaque())
        .and_then(|framed| {
            // `>`, not `>=`: a payload of exactly a nonce carries no
            // ciphertext at all, and `split_at` would hand `decrypt` an
            // empty body rather than this build's own clearer refusal.
            (framed.len() > NONCE_LEN)
                .then_some(framed)
                .ok_or_else(opaque)
        })
        .and_then(|framed| {
            let (nonce, ciphertext) = framed.split_at(NONCE_LEN);
            Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key.0))
                .decrypt(Nonce::from_slice(nonce), ciphertext)
                .map_err(|_| opaque())
        })
        .and_then(|plaintext| serde_json::from_slice(&plaintext).map_err(|_| opaque()))
}

/// A stored column whose decode can fail, and the one place the per-column
/// advice for a failure lives.
///
/// **Why this is an enum rather than three conditions.** Three columns have
/// now been found one at a time with the same answer — `visibility` was made
/// total, `headers` got a retain-or-refuse rule, and `source` threw the
/// retained row away one struct field later — so the rule is a *shape* here
/// rather than a test repeated at each call site. A fourth fallible column
/// is a variant here plus a masking-safe fallback in
/// [`decode_fallible_columns`], and the compiler asks for both.
///
/// `visibility` is deliberately absent: its decode is total
/// ([`visibility_from_str`]) and it is the input this whole decision reads,
/// so it cannot be one of the columns the decision is made *about*.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FallibleColumn {
    Headers,
    Source,
    ExpiresAt,
}

#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
impl FallibleColumn {
    /// The column's name as the schema spells it, emitted as a log field so
    /// one query selects every row that failed on the same column.
    const fn name(self) -> &'static str {
        match self {
            Self::Headers => "headers",
            Self::Source => "source",
            Self::ExpiresAt => "expires_at",
        }
    }

    /// What is logged for a row that was **retained** as masking, with the
    /// remediation that applies to this column.
    ///
    /// Per column rather than one shared string because the *remediation*
    /// differs, and sharing one got it actively wrong once already: "DELETE
    /// the row by hand" is right for a refused row and is the un-masking
    /// incident itself for a retained one.
    const fn retained_message(self) -> &'static str {
        match self {
            Self::Headers => {
                "MCP registration headers could not be decoded; the row is RETAINED with an \
                 empty header map because its visibility masks its parent scope, and dropping \
                 it would un-mask that scope onto its parent's differently-credentialed \
                 registration. Remedy: restore SYNAPSE_REGISTRY_ENCRYPTION_KEY, or re-register \
                 the mask at this scope. Do NOT DELETE this row — deleting it is exactly the \
                 un-masking the retention prevents. Restore the key BEFORE any further write to \
                 this row: a write re-encodes the column from the empty map substituted here, \
                 after which the stored credential is gone for good"
            }
            Self::Source => {
                "MCP registration source could not be decoded; the row is RETAINED as \
                 'runtime' because its visibility masks its parent scope, and dropping it \
                 would un-mask that scope onto its parent's differently-credentialed \
                 registration. This is almost certainly a row a newer build wrote over the \
                 same store with a source this one has never heard of. 'runtime' is the \
                 masking-safe substitute: a declarative reconcile prunes only fleet rows it \
                 reads as 'declarative', so a mask retained this way is never pruned by one. \
                 Remedy: none needed for the mask itself — the newer build reads the column \
                 as written, and reading never rewrites it. Do NOT DELETE this row"
            }
            Self::ExpiresAt => {
                "MCP registration expires_at could not be decoded; the row is RETAINED with no \
                 lease because its visibility masks its parent scope, and dropping it would \
                 un-mask that scope onto its parent's differently-credentialed registration. \
                 No lease is the masking-safe substitute: resolution stops at a masking row \
                 before it inspects expiry, and such a row is exempt from the expiry sweep \
                 anyway, so a mask depends on nothing this field carries. Remedy: none needed \
                 for the mask itself. Do NOT DELETE this row"
            }
        }
    }

    /// What is logged for a row that was **refused** because its visibility
    /// masks nothing.
    const fn refused_message(self) -> &'static str {
        match self {
            Self::Headers => {
                "MCP registration headers could not be decoded and this row does not mask its \
                 parent scope, so it is REFUSED rather than served with no credential: a \
                 visible registration with an empty header map would dial its upstream \
                 unauthenticated. On an unscoped read — boot, or a periodic re-sync — the row \
                 is skipped and its scope resolves at its parent, for as long as the column \
                 stays unreadable. Remedy: restore SYNAPSE_REGISTRY_ENCRYPTION_KEY, re-register \
                 the row with its credential, or DELETE it by hand"
            }
            Self::Source => {
                "MCP registration source could not be decoded and this row does not mask its \
                 parent scope, so it is REFUSED rather than hydrated under a provenance this \
                 build cannot read: a row whose source decides whether a declarative \
                 reconcile owns it must not be guessed at while it is serving traffic. On an \
                 unscoped read the row is skipped and its scope resolves at its parent. \
                 Remedy: let the build that wrote this value read it, or rewrite the column \
                 to 'runtime' or 'declarative' by hand"
            }
            Self::ExpiresAt => {
                "MCP registration expires_at could not be decoded and this row does not mask \
                 its parent scope, so it is REFUSED rather than served with an unknown lease. \
                 On an unscoped read the row is skipped and its scope resolves at its parent. \
                 Such a value is one an older build wrote before to_text clamped the year; \
                 the expiry sweep deletes it by the same text comparison that makes it \
                 dangerous, unless SYNAPSE_REGISTRY_EXPIRY_SWEEP_SECS=0, in which case DELETE \
                 it by hand"
            }
        }
    }
}

/// Keep or refuse a row whose `column` failed to decode, **failing closed to
/// masking** rather than dropping a row whose visibility is the only thing
/// protecting a scope. The one decision point; the per-column decoders are
/// underneath it ([`headers_from_column`], [`source_from_str`],
/// [`parse_ts`]).
///
/// **The rule.** A row this process cannot decode a column of is:
///
/// - **retained, with a masking-safe substitute for that column, when its
///   visibility masks its parent scope** — a `Shadowed` tombstone or a
///   `Disabled` pause. Nothing in resolution reads such a row beyond the
///   visibility itself: `synapse_mcp::registry::McpRegistry::lookup_scope_level`
///   answers `Some(None)` for any entry whose `masks_parent_scope()` holds
///   and never reaches its `upstream`, so an unreadable credential, source
///   or lease costs that row nothing — while *dropping* it costs the mask,
///   and the scope then resolves at its parent's differently-credentialed
///   registration.
/// - **refused otherwise**, exactly as before. A `Visible` row served with
///   an empty header map would dial its upstream unauthenticated, which is
///   not a failure mode an unreadable credential may be converted into.
///   Unavailable fails closed; a credential-less dial does not.
///
/// This is the same inversion [`visibility_from_str`] makes for its own
/// column, and for the same reason: for most columns dropping a row is the
/// conservative choice, and for anything load-bearing on *masking* it is the
/// opposite. The membership test is
/// [`Visibility::masks_parent_scope`] itself rather than a fresh
/// `matches!(.., Shadowed | Disabled)`, so a visibility added later is
/// classified by the one definition every other site already shares.
///
/// **What retention costs, which is not nothing.** "An unreadable column
/// costs that row nothing" is true only of *reading* it. Retaining the row
/// also makes it reachable to writers that a dropped row answered `404` to —
/// `registration_at_scope` finds it, so `PUT` and `DELETE` both proceed —
/// and any write re-encodes `headers` from the empty map substituted here,
/// destroying the ciphertext an operator could otherwise have recovered by
/// restoring the key. See [`headers_from_column`] for the full statement.
/// The trade is deliberate (a loud data loss beats a silent wrong-credential
/// dial) and the retained log line says "restore the key BEFORE any further
/// write" for exactly this reason, but the cost belongs next to the rule.
///
/// `identity` is taken as a closure, not a `&str`, so neither backend pays
/// `row_identity`'s `format!` on the rows that decode — which is all of them
/// in a healthy process. It is `&impl Fn` rather than `impl FnOnce` only
/// because [`decode_fallible_columns`] consults it once per column.
///
/// `error`, not `warn`, on both branches: with a key configured this means a
/// row's credential is unreadable to this process, which is an operator
/// action item either way — and on the masking branch nothing else will say
/// so, since the row hydrates and the read succeeds. `retained_as_masking`
/// is on both so a log query can still select either branch, and `column`
/// so it can select the failing column.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
fn retain_if_masking<T>(
    identity: &impl Fn() -> String,
    visibility: &Visibility,
    column: FallibleColumn,
    masking_fallback: impl FnOnce() -> T,
    decoded: Result<T, RegistrationStoreError>,
) -> Result<T, RegistrationStoreError> {
    decoded.or_else(|error| match visibility.masks_parent_scope() {
        true => {
            tracing::error!(
                row = %identity(),
                column = column.name(),
                %error,
                retained_as_masking = true,
                "{}",
                column.retained_message()
            );
            Ok(masking_fallback())
        }
        false => {
            let identity = identity();
            tracing::error!(
                row = %identity,
                column = column.name(),
                %error,
                retained_as_masking = false,
                "{}",
                column.refused_message()
            );
            Err(error_for_row(&identity, error))
        }
    })
}

/// The three stored columns [`decode_fallible_columns`] decodes, as read off
/// the row.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) struct StoredColumns<'a> {
    pub headers: &'a str,
    pub source: &'a str,
    pub expires_at: Option<&'a str>,
}

/// Their decoded forms, for a row that is being returned rather than
/// refused.
///
/// No `Debug`: `headers` is the tenant's outbound credential.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) struct DecodedColumns {
    pub headers: HashMap<String, String>,
    pub source: RegistrationSource,
    pub expires_at: Option<DateTime<Utc>>,
}

/// Decode every fallible column of one row under [`retain_if_masking`]'s
/// rule — the function both backends call, and the reason no column whose
/// *decode* can fail per-row is `?`-ed inside a `ScopedRegistration` struct
/// literal any more.
///
/// Be exact about the claim: `name`, `url` and `policy` are still
/// `row.try_get(..)?` inside both literals. Those are driver-level
/// extractions against `NOT NULL` `TEXT` columns — they can only fail
/// table-wide (a schema or connection fault), in which case the three
/// `try_get`s above the literal have already failed, so no masking row
/// reaches the literal and survives to be dropped by one. The class this
/// removes is the *value-decode* one, where a column's content is
/// per-row-undecodable and the row's visibility is the thing at stake.
///
/// **That literal is what this exists to remove.** Rust evaluates
/// struct-literal fields in source order, so `headers`'s retain-or-refuse
/// rule sat one line above `source`'s `?` and was simply undone by it: a
/// masking row kept by the rule was thrown away by the next field, the
/// mask with it, and the scope resolved at the operator's fleet row with
/// the operator's credentials. The hazard was never specific to `source`.
/// It belongs to any column decoded with `?` next to a column that is not,
/// which is why the columns are decoded here, together, and handed back as
/// values a struct literal cannot fail on.
///
/// **The masking-safe fallbacks, and why each is safe for a row nothing
/// resolves:**
///
/// - `headers` → the empty map. Resolution never reads a masking row's
///   headers (see [`retain_if_masking`]).
/// - `source` → `RegistrationSource::Runtime`. `source` has exactly one
///   consumer, `McpRegistry::reconcile_declarative`, which prunes a
///   fleet-scoped row only when it reads as `Declarative` and GitOps no
///   longer names it; `Runtime` therefore means "no reconcile will prune
///   this", which keeps the mask. `Declarative` would be the unsafe
///   substitute — it hands the mask to a reconcile that has never heard of
///   it. Expected to be reached by an *older* replica reading a *newer*
///   build's store: `RegistrationSource` is a two-variant enum a newer
///   build would plausibly extend (an `Imported` or `Migrated` source for a
///   marketplace cutover), and before this every older replica over that
///   store dropped every row carrying it, masks included.
/// - `expires_at` → `None`. A masking row's lease has no consumer **while
///   the row masks**: `lookup_scope_level` checks `masks_parent_scope()`
///   *before* expiry and [`Visibility::is_expiry_exempt`] keeps the sweep
///   off it, so nothing the mask depends on reads this field. **It is not
///   unobservable, and the claim that it is was wrong.** A resume is the
///   one path that reads it: `mcp_self_service`'s `serves_or_masks`
///   inspects the candidate row's `expires_at`, so a pause whose lease this
///   build could not read answers `204` where a readable, elapsed one
///   answers `409`. The substitution is still the right trade — a
///   resumable pause beats a dropped mask — but it is a changed answer, not
///   an invisible one.
///
///   It carries `headers`' sibling clobber too, and for the same reason: a
///   `PUT` or `DELETE` persists the substituted `None`, destroying the
///   stored lease exactly as it destroys the ciphertext (see
///   [`retain_if_masking`] and [`headers_from_column`]). Restore the
///   writing build, or the key, *before* any further write to such a row.
///
///   (`to_text`'s clamp means no in-tree writer produces an unparseable
///   value, so this arm is the least likely of the three — it is closed
///   here because the series has to end somewhere, and the cost of closing
///   it is one fallback.)
///
/// A non-masking row still fails exactly as it did before, column for
/// column; what changed is only what happens to a row whose visibility is
/// doing the protecting.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn decode_fallible_columns(
    identity: impl Fn() -> String,
    visibility: &Visibility,
    columns: StoredColumns<'_>,
) -> Result<DecodedColumns, RegistrationStoreError> {
    Ok(DecodedColumns {
        headers: retain_if_masking(
            &identity,
            visibility,
            FallibleColumn::Headers,
            HashMap::new,
            headers_from_column(columns.headers),
        )?,
        source: retain_if_masking(
            &identity,
            visibility,
            FallibleColumn::Source,
            || RegistrationSource::Runtime,
            source_from_str(columns.source),
        )?,
        expires_at: retain_if_masking(
            &identity,
            visibility,
            FallibleColumn::ExpiresAt,
            || None,
            columns.expires_at.map(parse_ts).transpose(),
        )?,
    })
}

/// Name the row a column's decode failed on, without naming anything the
/// column held.
///
/// Every per-column decoder ([`headers_from_column`], [`source_from_str`],
/// [`parse_ts`]) is deliberately pure and sees only a column, so the
/// identity comes from each backend's own `row_identity` — the same
/// `tenant`/`workspace`/`name` triple [`skip_undecodable_row`] logs. Shared
/// here, rather than formatted at each call site, so the two backends cannot
/// disagree about what a decode failure looks like.
///
/// Reached only for a row [`retain_if_masking`] decided to refuse, which is
/// to say a non-masking one; a masking row never produces an error to attach
/// an identity to.
///
/// `InvalidScope` passes through untouched: it is not a per-row decode
/// failure and has no identity to attach.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn error_for_row(
    identity: &str,
    error: RegistrationStoreError,
) -> RegistrationStoreError {
    match error {
        RegistrationStoreError::Backend(message) => {
            RegistrationStoreError::Backend(format!("{message} (row {identity})"))
        }
        RegistrationStoreError::InvalidScope => RegistrationStoreError::InvalidScope,
    }
}

/// Log and drop a row that failed to decode during an **unscoped** read
/// (`list_all`) instead of failing the whole read.
///
/// `list_all` is the boot path:
/// `synapse_mcp::registry::McpRegistry::hydrate` calls it and
/// `ReloadCoordinator::bootstrap_with_tracer` propagates its error, so a
/// single undecodable row returned as `Err` stops **every replica over that
/// store from starting** — not degraded, dead. A process that starts having
/// skipped one unreadable row, naming it in a warning, is a strictly better
/// outcome than a process that never starts.
///
/// It is no longer *only* the boot path: `McpRegistry::resync` calls the
/// same read on a timer (`spawn_registration_resync`), where an `Err`
/// costs one tick rather than the process. That does not change the
/// decision above — the boot caller is still the one that cannot survive an
/// `Err` — but it does mean a row skipped here is skipped repeatedly, and
/// the warning below recurs until the row is fixed rather than appearing
/// once per restart.
///
/// The distinction this keeps is deliberate and narrow:
///
/// - a *query or connection* failure still comes back as `Err` from
///   `fetch_all` and is still fatal to boot, exactly as before — a replica
///   that claims a durable registry but silently started with a cold cache
///   is worse than one that never starts;
/// - a *row-level decode* failure is recoverable, because the rest of the
///   table is still good.
///
/// **No masking row reaches here any more, by construction.** Every column
/// whose decode can fail goes through [`decode_fallible_columns`] first, and
/// [`retain_if_masking`] keeps a `Shadowed` tombstone or a `Disabled` pause
/// with a masking-safe substitute for the column it could not read rather
/// than letting it arrive here and be dropped. So what this function skips
/// is a **non-masking** row, always, and skipping one costs a withheld
/// registration rather than a removed mask — which is the only reason
/// dropping it is the conservative answer at all. The three ways a row can
/// still get here, and the advice each wants:
///
/// 1. *A bad `expires_at`.* `to_text`'s clamp means nothing this build
///    writes can land here; what can is a row an *older* build persisted
///    before the clamp existed. Such a row is usually not the operator's
///    problem for long, because the background expiry sweep deletes it by
///    the very comparison that makes it dangerous: `'+'` sorts below every
///    digit, so `expires_at <= <now>` matches it. With
///    `SYNAPSE_REGISTRY_EXPIRY_SWEEP_SECS=0` that sweep never runs and only
///    a hand-written `DELETE` removes it.
/// 2. *An unreadable `headers` column* — new with at-rest encryption, and
///    the reason the warning below no longer promises the sweep will tidy
///    up. A `v1:` column read with no key, or with a rotated one, fails
///    [`headers_from_column`]. The row that arrives is a `Visible` one,
///    refused because serving it with no credential would dial its upstream
///    unauthenticated; skipping it resolves that scope at its parent, which
///    is the lesser of the two. The sweep will not clear it: `expires_at`
///    is whatever it was, usually `None`. The fix is to restore the key.
/// 3. *An unrecognised `source`* — the version-skew case, an older replica
///    reading a value a newer build wrote. Refused for a serving row
///    because a reconcile's ownership turns on that column; the fix is to
///    let the build that wrote it read it.
///
/// In every case the replica boots and `identity` (tenant, workspace, name,
/// all plain `TEXT` that decodes even when the other columns do not) is
/// what lets an operator find the row. The warning below still names a lost
/// mask as a possibility for one reason only: a *future* fallible column
/// added without a fallback in `decode_fallible_columns` would reintroduce
/// it, and the warning is the thing that would say so.
///
/// Scope-**exact** reads (`get`, `list_for_scope`) are deliberately left
/// strict: there the caller asked about one row by name, and silently
/// answering "no such row" would be a worse report than the error.
///
/// **One column never reaches this function at all: `visibility`.** Its
/// decode is total ([`visibility_from_str`]) and an unrecognised value
/// resolves to a masking row rather than an `Err`, because dropping *that*
/// row does not conservatively withhold a registration — it removes a mask
/// and re-points the scope at its parent's differently-credentialed one.
/// See that function for the version-skew sequence that makes the general
/// leniency here the wrong default for exactly that one column — and
/// [`decode_fallible_columns`] for the generalisation of the same argument
/// to every column that *can* fail, which is what empties this function of
/// masking rows.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn skip_undecodable_row(
    identity: &str,
    decoded: Result<ScopedRegistration, RegistrationStoreError>,
) -> Option<ScopedRegistration> {
    decoded
        .map_err(|error| {
            tracing::warn!(
                row = %identity,
                %error,
                "skipping an undecodable MCP registration row; it will not be hydrated, so its \
                 scope resolves at its parent for as long as the column stays unreadable. This \
                 row does NOT mask its parent scope: every fallible column retains a masking \
                 row with a masking-safe substitute instead of dropping it, so a lost mask is \
                 not among this warning's outcomes — see registry::decode_fallible_columns. An \
                 expired row with an unreadable timestamp is swept automatically unless \
                 SYNAPSE_REGISTRY_EXPIRY_SWEEP_SECS=0; an unreadable headers column is not — \
                 restore SYNAPSE_REGISTRY_ENCRYPTION_KEY, or DELETE the row by hand"
            );
        })
        .ok()
}

/// Whether an unscoped read that asked for `limit + 1` rows and got
/// `fetched` of them actually had to truncate.
///
/// Strictly `>`, and the extra row is what makes that answerable at all.
/// Asking for exactly `limit` and warning at `fetched >= limit` cannot tell
/// a table holding precisely `limit` rows — nothing lost — from one holding
/// a million, so it cried wolf on the first and told the truth only by
/// coincidence on the second. Fetching one row beyond the cap and reporting
/// `fetched > limit` distinguishes them, at the cost of one row's decode
/// being discarded in the truncating case.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn is_list_all_truncated(fetched: usize, limit: i64) -> bool {
    fetched > limit.max(0) as usize
}

/// How many times an unscoped read has truncated in this process.
///
/// A process-global counter rather than a return value because the place
/// that *knows* (a backend's `list_all`, deep inside a trait method whose
/// signature is shared with every third-party implementation) and the place
/// that can *report* (`spawn_registration_resync`, which holds the
/// metrics handle) cannot be connected any other way without widening that
/// trait. Monotonic, never reset: callers compare two readings rather than
/// trusting an absolute value, so a boot-time truncation is reported on the
/// first tick after it instead of being lost.
///
/// Gated on the union of its reader's and its writer's features, not on
/// either alone: `spawn_registration_resync` reads it under `server` and
/// only the `registrations-*` backends ever increment it, so a
/// `server`-only build observes a counter that never moves, and
/// `--no-default-features` compiles neither it nor its reader (where a
/// narrower gate would leave dead code behind).
#[cfg(any(
    feature = "server",
    feature = "registrations-sqlite",
    feature = "registrations-postgres"
))]
static LIST_ALL_TRUNCATIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many unscoped reads have truncated in this process so far — the
/// current reading of the private `LIST_ALL_TRUNCATIONS` counter.
///
/// Both private items named below are referred to in plain backticks, not
/// intra-doc links: this item is `pub`, and rustdoc's
/// `private_intra_doc_links` lint rejects a public doc linking a private
/// one.
///
/// `pub` because `main.rs` is a separate binary crate and reads it once
/// after boot hydration (see [`spawn_registration_resync`] for why boot is
/// reported there rather than waiting for a tick). Both production readers
/// compare two samples and report the difference, which is why this exposes
/// the running total rather than a "did it truncate" flag — the flag is
/// `warn_if_list_all_truncated`'s return value, for callers that have the
/// read in hand.
#[cfg(any(
    feature = "server",
    feature = "registrations-sqlite",
    feature = "registrations-postgres"
))]
pub fn list_all_truncations() -> u64 {
    LIST_ALL_TRUNCATIONS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Warn when an unscoped read had to truncate, so a partial hydration is
/// never silent, and bump [`LIST_ALL_TRUNCATIONS`] so the warning is not
/// the *only* signal — a log line is not something a dashboard alerts on,
/// and a replica missing some registrations otherwise looks healthy. See
/// [`MAX_LIST_ALL_ROWS`] and [`is_list_all_truncated`].
///
/// Returns whether it truncated. The two backend call sites discard that
/// (they have nowhere to put it: `RegistrationStore::list_all` yields rows,
/// not a report, and threading a flag through the trait to reach a counter
/// would be a worse trade than the atomic). It exists so a test can assert
/// on *this call's* answer instead of on the process-global counter, which
/// every other test in the binary shares and bumps from another thread.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn warn_if_list_all_truncated(fetched: usize, limit: i64) -> bool {
    // `bool::then` over a `match` on the predicate: clippy's
    // `match_like_matches_macro` rejects the two-arm form for a boolean, and
    // this keeps the whole thing one expression whose value *is* the answer,
    // rather than an early `return` beside a trailing `false`.
    is_list_all_truncated(fetched, limit)
        .then(|| {
            LIST_ALL_TRUNCATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::warn!(
                limit,
                "MCP registration store holds more rows than an unscoped read will fetch; \
                 registrations beyond this cap were NOT hydrated and will resolve at an ancestor \
                 scope or not at all"
            );
        })
        .is_some()
}

/// The cap plus the one probe row an unscoped read fetches to tell a full
/// table from a truncated one. Saturating so a caller-supplied
/// `i64::MAX` cap cannot overflow into a negative `LIMIT`, which SQLite
/// reads as unbounded.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn list_all_fetch_limit(limit: i64) -> i64 {
    limit.saturating_add(1)
}

/// Maps an absent scope component (`None`) to the `''` sentinel the shared
/// schema stores, and a present one to its own borrowed content. See
/// `migrations/0003_mcp_registrations.sql`'s comment for why `''`, not SQL
/// `NULL`.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn scope_part_to_col(part: &Option<String>) -> &str {
    part.as_deref().unwrap_or("")
}

/// The inverse of [`scope_part_to_col`]: collapses the stored `''` sentinel
/// back to `None`. `Some(String::new())` and `None` are therefore
/// indistinguishable after a round trip through either backend — a decision
/// documented in the migration file, not an oversight.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn col_to_scope_part(col: String) -> Option<String> {
    Some(col).filter(|c| !c.is_empty())
}

#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn visibility_to_str(visibility: &Visibility) -> &'static str {
    match visibility {
        Visibility::Visible => "visible",
        Visibility::Shadowed => "shadowed",
        Visibility::Disabled => "disabled",
    }
}

/// Decode a stored `visibility` value — **total**, because for this one
/// column the direction of the failure matters more than the failure being
/// reported.
///
/// An unrecognised value is not an error and is not dropped: the row is
/// kept, with a visibility that **masks its parent scope**. That inverts
/// [`skip_undecodable_row`]'s general leniency, deliberately and only here.
///
/// The hazard is version skew, not corruption. A replica running an older
/// build reads a store a newer one writes, hits a `visibility` string it has
/// never heard of, and — were this a `Result` — hands
/// `skip_undecodable_row` an `Err` on the boot path, which logs it and
/// omits the row from hydration entirely. The replica then holds **no row
/// at all** at that scope, resolution falls through to the operator's
/// fleet row, and the tenant is dialled at the operator's upstream with the
/// operator's credentials while believing its server is off. For a bad
/// timestamp or malformed header JSON, dropping the row is conservative;
/// for `visibility` it is the opposite, because dropping the row **removes
/// a mask**.
///
/// `Shadowed` is the substituted state rather than `Disabled` because all
/// that can be known about an unparseable value is that this build cannot
/// act on it: masking is the conservative half of the answer, and claiming
/// the row is a *reversible pause whose credential may be read back out* is
/// a claim about a state this build has never seen.
///
/// **What is preserved is the row's masking effect, not the literal in the
/// column.** Reading never rewrites it — but a *write* to the same
/// `(scope, name)` does, and one is now reachable: the tenant-facing
/// `PUT /mcp/servers/{name}` carries the decoded visibility forward, so a
/// credential rotation over a row this build read as `'some-future-state'`
/// persists this build's `'shadowed'`, and an explicit `enabled: true`
/// persists `'visible'`. Both are the honest outcome of a tenant acting on
/// the row through an API that cannot represent a state it has never heard
/// of, and neither un-masks anything it should not: the rotation leaves the
/// row masking, and the resume is the owner's own instruction to serve.
/// What a newer build loses is any richer meaning it attached to the
/// original value. Refusing such a write instead would mean threading
/// "this did not decode" through the store, the registry and the handler to
/// hold a row hostage to a state nothing in this build can describe — a
/// worse trade, but a deliberate one rather than an oversight.
///
/// The residual this once carried is now closed, and not here: a row that
/// is undecodable for some *other* reason as well — an unreadable
/// `expires_at`, `headers` or `source` — used to be skipped by
/// `skip_undecodable_row`, mask and all. [`decode_fallible_columns`]
/// generalises this function's inversion to every column whose decode can
/// fail, substituting a masking-safe value rather than dropping the row, so
/// a masking row no longer reaches `skip_undecodable_row` by any route.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn visibility_from_str(s: &str) -> Visibility {
    match s {
        "visible" => Visibility::Visible,
        "shadowed" => Visibility::Shadowed,
        "disabled" => Visibility::Disabled,
        other => {
            tracing::warn!(
                visibility = %other,
                "unrecognised MCP registration visibility; the row is retained and treated as \
                 masking its parent scope. This is almost certainly a row written by a newer \
                 build over the same store — dropping it instead would remove a mask and \
                 resolve that scope at its parent's differently-credentialed registration"
            );
            Visibility::Shadowed
        }
    }
}

/// The stored `visibility` values whose rows
/// [`RegistrationStore::delete_expired`] is allowed to remove once their
/// `expires_at` has elapsed — the SQL-side spelling of
/// `!Visibility::is_expiry_exempt`, which neither backend can call from
/// inside a query.
///
/// **An allow-list (`visibility IN (...)`), deliberately, rather than the
/// deny-list of exempt values this used to be.** Both read the same
/// predicate and agree on every value either build knows; they differ
/// exactly on a value *neither this build nor its SQL has ever heard of* —
/// a row a newer replica wrote over the same store. A deny-list deletes
/// that row (it is not among the values excluded) and so un-masks its
/// parent scope the moment some inherited `expires_at` elapses; an
/// allow-list keeps it (it is not among the values permitted). Only the
/// allow-list fails safe for values that do not exist yet, which is the
/// same reason [`visibility_from_str`] retains a row it cannot decode
/// rather than dropping it — two columns, one hazard: a lost mask resolves
/// the scope at its parent's differently-credentialed registration.
///
/// Both backends bind these rather than each listing the values itself, so
/// the two cannot drift from each other, and the spellings come from
/// [`visibility_to_str`] rather than being written out again, so they
/// cannot drift from what `upsert` actually wrote either.
///
/// **Nothing here is hand-counted.** The membership test is
/// `Visibility::is_expiry_exempt` itself, applied over `Visibility::ALL`,
/// and the length is `Visibility::SWEEPABLE_COUNT`, derived from
/// `EXPIRY_EXEMPT_COUNT` and that same array.
///
/// **Which direction that gates, precisely** — because the allow-list
/// inversion changed it, and the obvious reading is now the wrong one:
///
/// - A visibility that is or becomes **sweepable** is in this array, so it
///   changes `SWEEPABLE_COUNT` and the array's type, which is a compile
///   error at both backends' `let [..] =` destructuring and forces their
///   `IN` placeholder lists to grow with it. Without that, a new live
///   state's rows would never be swept and expired registrations would
///   accumulate forever.
/// - A visibility that is or becomes **masking** is *absent* from this
///   array, changes `EXPIRY_EXEMPT_COUNT` only, and compiles here with **no
///   change at all** — including none to the SQL. That is the allow-list
///   working, not a hole in it: a value the sweep does not name is a value
///   the sweep does not delete, so a new masking state is exempt the moment
///   it exists, in every replica, including ones whose SQL predates it. The
///   deny-list this replaced gated that case only by being unsafe for every
///   value it had not been taught, which is the version-skew hazard
///   described above.
///
/// So do not read the destructuring as a guard on *masking* states. It is a
/// guard on sweepable ones, and masking states need none. See
/// [`Visibility::ALL`]'s own doc, which says the same thing from the other
/// side. The conformance suite's
/// `delete_expired_removes_only_rows_past_now` is the runtime half,
/// asserted against every backend.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn sweepable_visibilities() -> [&'static str; Visibility::SWEEPABLE_COUNT] {
    let mut sweepable = Visibility::ALL
        .iter()
        .filter(|visibility| !visibility.is_expiry_exempt())
        .map(visibility_to_str);
    // `from_fn` fills slot 0 upwards, so this consumes the filtered
    // iterator in order; the `expect` is unreachable by construction, since
    // `SWEEPABLE_COUNT` counts exactly the elements this filter yields.
    std::array::from_fn(|_| {
        sweepable
            .next()
            .expect("SWEEPABLE_COUNT counts the sweepable values this filter yields")
    })
}

#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn source_to_str(source: &RegistrationSource) -> &'static str {
    match source {
        RegistrationSource::Runtime => "runtime",
        RegistrationSource::Declarative => "declarative",
    }
}

#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn source_from_str(s: &str) -> Result<RegistrationSource, RegistrationStoreError> {
    match s {
        "runtime" => Ok(RegistrationSource::Runtime),
        "declarative" => Ok(RegistrationSource::Declarative),
        other => Err(RegistrationStoreError::Backend(format!(
            "unknown registration source {other:?}"
        ))),
    }
}

/// Apply one migration step unless its result is already present, and
/// forgive the race where another process got there first.
///
/// **Why this shape exists.** There is no migration runner and no version
/// table: each backend's `connect()` executes every migration file on
/// *every* start. That was free while `0001`-`0003` were all
/// `CREATE TABLE IF NOT EXISTS`, and `0004` is the first `ALTER TABLE` —
/// the first statement that is not naturally idempotent on re-run. Postgres
/// has `ADD COLUMN IF NOT EXISTS`; SQLite has no conditional DDL at all, and
/// both backends load the *same* file on purpose, so no shared SQL can be
/// idempotent on both. The decision, therefore: the SQL stays bare and the
/// idempotency lives here.
///
/// Each backend supplies the two dialect-specific halves — `is_applied`,
/// which asks its own catalog, and `apply`, which runs the file — and this
/// function owns the control flow they would otherwise duplicate
/// byte-for-byte, exactly as both modules' own docs argue conversion helpers
/// should.
///
/// **The re-check is the whole point, and it is not an unconditional
/// forgiveness.** Two processes can both see the step unapplied and both
/// run it; the loser gets a conflict, and treating that as fatal would mean
/// the second replica to start dies on a schema that is in fact correct. So
/// a failed `apply` is forgiven *only* when a second catalog read now
/// reports the step applied. A genuine failure — no permission to `ALTER`,
/// a lock timeout, or a same-named column of a type the backend cannot
/// read — still fails, and failing boot is right there: a gateway that
/// started anyway would accept writes to a column it cannot use.
///
/// **`CREATE TABLE IF NOT EXISTS` needs this too, which was not obvious.**
/// `IF NOT EXISTS` reads as self-guarding, and on a *sequential* re-run it
/// is. It is not atomic against a *concurrent* create: on PostgreSQL two
/// simultaneous `CREATE TABLE IF NOT EXISTS mcp_registrations` statements
/// race on the implicit composite type the table declares, and the loser
/// fails with `duplicate key value violates unique constraint
/// "pg_type_typname_nsp_index"` rather than quietly doing nothing. So two
/// replicas booting at once against a fresh database could fail boot — a
/// hazard that predates `read_only` entirely and was found by the
/// concurrent-connect test added for `0004`'s guard. Routing `0003` through
/// here as well closes it.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) async fn ensure_migration_step<IsApplied, IsAppliedFut, Apply, ApplyFut>(
    is_applied: IsApplied,
    apply: Apply,
) -> Result<(), RegistrationStoreError>
where
    IsApplied: Fn() -> IsAppliedFut,
    IsAppliedFut: std::future::Future<Output = Result<bool, RegistrationStoreError>>,
    Apply: FnOnce() -> ApplyFut,
    ApplyFut: std::future::Future<Output = Result<(), RegistrationStoreError>>,
{
    match is_applied().await? {
        true => Ok(()),
        false => match apply().await {
            Ok(()) => Ok(()),
            Err(apply_failed) => is_applied().await?.then_some(()).ok_or(apply_failed),
        },
    }
}

/// The registration-store backend named by [`RegistryStoreConfig::backend`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryBackend {
    Sqlite,
    Postgres,
}

impl RegistryBackend {
    /// Parses `SYNAPSE_REGISTRY_BACKEND` (`sqlite`|`postgres`, case
    /// insensitive). Unlike `tasks::TasksMode::from_env`, there is no
    /// "disabled" variant here: an absent or empty value is handled one
    /// level up, by [`connect_store_from_env`], which returns `Ok(None)`
    /// before this is ever called.
    fn from_env_value(raw: &str) -> anyhow::Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "sqlite" => Ok(Self::Sqlite),
            "postgres" => Ok(Self::Postgres),
            other => anyhow::bail!("unknown SYNAPSE_REGISTRY_BACKEND '{other}' (sqlite|postgres)"),
        }
    }
}

/// What [`connect_store`] needs in order to connect: which backend, and its
/// DSN.
#[derive(Debug, Clone)]
pub struct RegistryStoreConfig {
    pub backend: RegistryBackend,
    pub dsn: String,
}

/// Connects the registration-store backend named by `cfg.backend`, failing
/// with a message naming it when this binary was not compiled with the
/// matching `registrations-*` feature.
pub async fn connect_store(
    cfg: &RegistryStoreConfig,
) -> anyhow::Result<Arc<dyn RegistrationStore>> {
    match cfg.backend {
        #[cfg(feature = "registrations-sqlite")]
        RegistryBackend::Sqlite => Ok(Arc::new(
            sqlite::SqliteRegistrationStore::connect(&cfg.dsn)
                .await
                .map_err(|e| anyhow::anyhow!("connecting registry backend sqlite: {e}"))?,
        )),
        #[cfg(not(feature = "registrations-sqlite"))]
        RegistryBackend::Sqlite => anyhow::bail!(
            "registry backend sqlite requested but this binary was not compiled with the \
             registrations-sqlite feature"
        ),
        #[cfg(feature = "registrations-postgres")]
        RegistryBackend::Postgres => Ok(Arc::new(
            postgres::PostgresRegistrationStore::connect(&cfg.dsn)
                .await
                .map_err(|e| anyhow::anyhow!("connecting registry backend postgres: {e}"))?,
        )),
        #[cfg(not(feature = "registrations-postgres"))]
        RegistryBackend::Postgres => anyhow::bail!(
            "registry backend postgres requested but this binary was not compiled with the \
             registrations-postgres feature"
        ),
    }
}

/// Boot-time half of header encryption: fails when
/// [`HEADER_KEY_ENV`] is set to something this build cannot use, and warns
/// — once, here, naming the exposure — when it is not set at all.
///
/// Called from [`connect_store_from_env`] only after a backend has actually
/// been named, because a process with no durable registration store has
/// nothing at rest to encrypt and would be warned about nothing.
///
/// The parse is deliberately eager and duplicated with
/// [`configured_header_key`]'s lazy one. Without it a malformed key would
/// first surface on whichever request happened to write a registration,
/// long after the operator who set it stopped watching; with it, the
/// process refuses to start. [`configured_header_key`] remains the runtime
/// authority — see its doc for why the two cannot disagree in a real
/// process.
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
fn check_header_encryption(env: &HashMap<String, String>) -> anyhow::Result<()> {
    match header_key_from(env).map_err(|error| anyhow::anyhow!("{error}"))? {
        Some(_) => Ok(()),
        None => {
            tracing::warn!(
                "{HEADER_KEY_ENV} is not set: MCP registration headers — the outbound \
                 Authorization a tenant's own MCP server is dialled with — are stored as \
                 cleartext JSON. Deregistration keeps them too, in a tombstone the expiry \
                 sweep never removes. Set it to 32 base64 bytes (`openssl rand -base64 32`) \
                 to encrypt rows written from then on; rows already written stay readable \
                 either way"
            );
            Ok(())
        }
    }
}

/// No registration backend is compiled in, so [`connect_store`] will refuse
/// the configuration a moment later regardless — there is no store, nothing
/// at rest, and nothing to warn about.
#[cfg(not(any(feature = "registrations-sqlite", feature = "registrations-postgres")))]
fn check_header_encryption(_env: &std::collections::HashMap<String, String>) -> anyhow::Result<()> {
    Ok(())
}

/// Reads `SYNAPSE_REGISTRY_BACKEND`/`SYNAPSE_REGISTRY_DSN` directly from the
/// process environment and connects the named backend — `main.rs`'s call
/// site, added by Task 7 (see this module's own doc for why this reads raw
/// env rather than a `crate::config::Config` field). Returns `Ok(None)` when
/// `SYNAPSE_REGISTRY_BACKEND` is unset or empty: the zero-change default,
/// mirroring `tasks::TasksMode::Disabled`'s own "nothing is read, nothing is
/// connected" guarantee — an `McpRegistry` built with no store continues to
/// behave exactly as it always has. A backend named with no non-empty
/// `SYNAPSE_REGISTRY_DSN` alongside it is a misconfiguration, not a silent
/// no-op, and fails boot rather than quietly running storeless.
pub async fn connect_store_from_env(
    env: &std::collections::HashMap<String, String>,
) -> anyhow::Result<Option<Arc<dyn RegistrationStore>>> {
    let non_empty = |key: &str| env.get(key).map(|s| s.trim()).filter(|s| !s.is_empty());
    match non_empty("SYNAPSE_REGISTRY_BACKEND") {
        None => Ok(None),
        Some(backend_raw) => {
            let backend = RegistryBackend::from_env_value(backend_raw)?;
            check_header_encryption(env)?;
            let dsn = non_empty("SYNAPSE_REGISTRY_DSN")
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "SYNAPSE_REGISTRY_BACKEND is set but SYNAPSE_REGISTRY_DSN is unset or \
                         empty"
                    )
                })?
                .to_string();
            connect_store(&RegistryStoreConfig { backend, dsn })
                .await
                .map(Some)
        }
    }
}

/// Periodically calls [`RegistrationStore::delete_expired`] against
/// `store` — giving that trait method the real, running caller it had
/// nowhere in this binary before Task 7 (see this crate's task-7 report for
/// why an uncalled trait method was treated as a defect, not just
/// unreachable code). Ticks every `interval`; a `delete_expired` failure is
/// logged *and* recorded on `metrics` (`registry_expiry_sweep("ok"|"error")`,
/// mirroring [`crate::telemetry::GatewayMetrics::quota_sync`] exactly — a
/// store outage must be visible in metrics, not just discoverable by
/// grepping logs), and the sweep continues on the next tick rather than
/// aborting. Stops as soon as `shutdown_rx` reports `true`, mirroring
/// [`crate::quotas::spawn_quota_sync`]'s own shutdown shape exactly.
pub fn spawn_expiry_sweep(
    store: Arc<dyn RegistrationStore>,
    interval: std::time::Duration,
    metrics: Arc<crate::telemetry::GatewayMetrics>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if interval.is_zero() || *shutdown_rx.borrow_and_update() {
            return;
        }
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                biased;
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow_and_update() {
                        break;
                    }
                }
                _ = ticker.tick() => {
                    match store.delete_expired(chrono::Utc::now()).await {
                        Ok(0) => metrics.registry_expiry_sweep("ok"),
                        Ok(removed) => {
                            metrics.registry_expiry_sweep("ok");
                            tracing::info!(removed, "evicted expired MCP registrations");
                        }
                        Err(error) => {
                            metrics.registry_expiry_sweep("error");
                            tracing::warn!(%error, "MCP registration expiry sweep failed");
                        }
                    }
                }
            }
        }
    })
}

/// Periodically calls [`synapse_mcp::McpRegistry::resync`] so a
/// registration made on one replica reaches this one **without restarting
/// it** — the gap `hydrate`-at-boot alone leaves open. Mirrors
/// [`spawn_expiry_sweep`] exactly in shape (`interval`, `metrics`,
/// `shutdown_rx` → `JoinHandle`), including the zero-interval guard that
/// returns before the first tick, so `SYNAPSE_REGISTRY_RESYNC_SECS=0`
/// disables the task rather than spinning. A failure is logged *and*
/// recorded (`registry_resync("ok"|"error")`) and the next tick tries
/// again; a re-sync is idempotent, so there is nothing to roll back.
///
/// Takes the registry rather than the store because the merge is a
/// registry-level decision — see `McpRegistry::resync` for what it must
/// not overwrite. `main.rs` only spawns this when a store is actually
/// attached; a storeless registry's `resync` is a no-op that would tick
/// forever reading nothing.
///
/// **Truncation is surfaced on its own counter**,
/// `synapse_registry_list_all_truncated_total`, not as a third
/// `registry_resync` label. An unscoped read stops at
/// `MAX_LIST_ALL_ROWS` (private, hence plain backticks from this `pub`
/// item) and otherwise says so only in a log line, which means a replica
/// that has silently failed to load some registrations looks healthy on
/// every dashboard.
///
/// Each tick reports what *its own* read truncated: it samples
/// [`list_all_truncations`] before the re-sync and reports the difference
/// after, since the backends bump that counter from inside
/// `RegistrationStore::list_all`, which hands back rows rather than a
/// report. Boot is reported by `main.rs` instead, straight after hydration
/// — a tick could not do it (the first tick's "before" sample already
/// includes whatever boot truncated, so the difference would be zero), and
/// with `SYNAPSE_REGISTRY_RESYNC_SECS` unset there is no tick at all, which
/// is precisely the configuration where hydration's read is the only
/// `list_all` the process ever does. Between the two, a truncation is
/// reported whether or not this task runs.
#[cfg(feature = "server")]
pub fn spawn_registration_resync(
    registry: Arc<synapse_mcp::McpRegistry>,
    interval: std::time::Duration,
    metrics: Arc<crate::telemetry::GatewayMetrics>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if interval.is_zero() || *shutdown_rx.borrow_and_update() {
            return;
        }
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                biased;
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow_and_update() {
                        break;
                    }
                }
                _ = ticker.tick() => {
                    let truncations_before = list_all_truncations();
                    match registry.resync().await {
                        Ok(0) => metrics.registry_resync("ok"),
                        Ok(applied) => {
                            metrics.registry_resync("ok");
                            tracing::info!(
                                applied,
                                "re-synced MCP registrations from the registration store"
                            );
                        }
                        Err(error) => {
                            metrics.registry_resync("error");
                            tracing::warn!(%error, "MCP registration re-sync failed");
                        }
                    }
                    match list_all_truncations().saturating_sub(truncations_before) {
                        0 => {}
                        truncated => metrics.registry_list_all_truncated(truncated),
                    }
                }
            }
        }
    })
}

#[cfg(all(test, feature = "registrations-sqlite"))]
mod tests {
    use super::*;

    /// The three spellings this build writes round-trip, and anything else
    /// decodes to a row that **masks its parent scope** rather than to an
    /// error that would get the row dropped from hydration.
    ///
    /// Asserted through `masks_parent_scope()` rather than against
    /// `Visibility::Shadowed` by name: which masking state stands in for an
    /// unknown value is an implementation choice, while *that it masks* is
    /// the guarantee — see [`visibility_from_str`] for why skipping the row
    /// instead would re-point the scope at its parent's upstream.
    #[test]
    fn an_unrecognised_visibility_decodes_to_a_masking_row() {
        Visibility::ALL.iter().for_each(|visibility| {
            assert_eq!(
                &visibility_from_str(visibility_to_str(visibility)),
                visibility,
                "every spelling this build writes must decode back to itself: {visibility:?}"
            );
        });

        ["something-from-the-future", "", "VISIBLE", "visible "]
            .iter()
            .for_each(|raw| {
                assert!(
                    visibility_from_str(raw).masks_parent_scope(),
                    "an unrecognised visibility {raw:?} must fail closed to masking"
                );
            });
    }

    /// A truncating unscoped read reports itself and a read that fits does
    /// not — the half of `synapse_registry_list_all_truncated_total` that
    /// is testable without a table of 50_001 rows.
    ///
    /// Asserted on [`warn_if_list_all_truncated`]'s **return value**, not on
    /// [`list_all_truncations`]. The counter is process-global and
    /// `sqlite::tests::an_unscoped_read_stops_at_its_row_cap` bumps it from
    /// another thread in this same binary (it reads three rows at a cap of
    /// two), so even a delta is racy: an interleaving between the sample
    /// and the first call breaks the "must not be counted" assertion with
    /// nothing wrong with the code. A return value removes the shared
    /// mutable state from the assertion rather than serializing the tests
    /// around it, which a `TEST_LOCK` would have done while leaving the
    /// coupling in place.
    #[test]
    fn a_truncating_unscoped_read_is_counted_and_a_full_one_is_not() {
        assert!(
            !warn_if_list_all_truncated(50_000, MAX_LIST_ALL_ROWS),
            "a table holding exactly the cap truncated nothing and must not be counted"
        );
        assert!(
            warn_if_list_all_truncated(50_001, MAX_LIST_ALL_ROWS),
            "the probe row coming back means registrations were left unloaded, which must be \
             visible in metrics and not only in a log line"
        );
    }

    /// A distinct 32-byte key per `byte`, built the way a deployment's is:
    /// through [`header_key_from`] over a constructed environment map, so
    /// every test below exercises the real base64 parse rather than a
    /// hand-assembled `HeaderKey` the production path never produces.
    fn key_of(byte: u8) -> HeaderKey {
        let env = HashMap::from([(
            HEADER_KEY_ENV.to_string(),
            B64.encode([byte; HEADER_KEY_LEN]),
        )]);
        header_key_from(&env)
            .expect("32 base64-encoded bytes must parse as a key")
            .expect("a non-empty value must yield a key")
    }

    /// The backward-compatibility guarantee that makes this shippable: a
    /// column written before encryption existed — the bare JSON object —
    /// still reads, **with a key configured**, and reads identically with
    /// none. A deployment adopts encryption by setting the key, with no
    /// migration.
    #[test]
    fn a_plaintext_column_written_before_encryption_still_reads() {
        let legacy = r#"{"authorization":"Bearer legacy-token"}"#;
        let expected = HashMap::from([(
            "authorization".to_string(),
            "Bearer legacy-token".to_string(),
        )]);

        assert_eq!(
            headers_from_column_with(Some(&key_of(0xA1)), legacy).expect(
                "a row written before encryption must keep reading once a key is configured"
            ),
            expected,
            "a plaintext column must decode to its own contents, key or no key"
        );
        assert_eq!(
            headers_from_column_with(None, legacy)
                .expect("and must read unchanged with no key at all"),
            expected
        );
    }

    /// An encrypted column round-trips, and the stored text gives up
    /// nothing: not a header name, not a value, and not even the shape of a
    /// JSON object. The per-write nonce is asserted too — two writes of the
    /// same map must not produce the same column, or equal credentials
    /// would be recognisable as equal ciphertext across rows.
    #[test]
    fn an_encrypted_column_round_trips_and_is_not_readable_as_plaintext() {
        let key = key_of(0xB2);
        let headers = HashMap::from([
            ("authorization".to_string(), "Bearer hunter2".to_string()),
            ("x-tenant-key".to_string(), "sekrit-value".to_string()),
        ]);

        let column = headers_to_column_with(Some(&key), &headers).expect("encrypting must succeed");

        assert!(
            column.starts_with(HEADER_FORM_V1),
            "an encrypted column must carry the form marker: {column}"
        );
        ["authorization", "hunter2", "x-tenant-key", "sekrit-value"]
            .iter()
            .for_each(|secret| {
                assert!(
                    !column.contains(secret),
                    "the stored column must not contain {secret:?}"
                );
            });
        assert!(
            serde_json::from_str::<HashMap<String, String>>(&column).is_err(),
            "an encrypted column must not parse as the plaintext JSON object it replaces"
        );
        assert_eq!(
            headers_from_column_with(Some(&key), &column).expect("decrypting must succeed"),
            headers,
            "the same key must recover exactly what was written"
        );
        assert_ne!(
            column,
            headers_to_column_with(Some(&key), &headers).expect("encrypting must succeed"),
            "the nonce is generated per write, so two writes of one map must differ"
        );
    }

    /// The form marker is decided by how the **column** was written, never
    /// by anything inside a header value — pinned here **with a key
    /// configured**, which is the configuration no conformance binary can
    /// pin.
    ///
    /// `a_header_map_with_awkward_names_and_values_round_trips` carries a
    /// `v1:`-looking header value for exactly this property, and it does
    /// catch a `contains`-instead-of-`strip_prefix` discriminator — but only
    /// while the backend under test is *unkeyed*. With a key set that value
    /// is inside the ciphertext and never reaches the discriminator at all,
    /// so the keyed conformance run passes that mutation. The whole
    /// guarantee would therefore rest on `registration_store_conformance`
    /// continuing to run with no key in its environment, which is not a
    /// thing a test should depend on. This holds it directly.
    #[test]
    fn a_header_value_that_reads_like_the_form_marker_is_still_plaintext_data() {
        let plaintext_column = r#"{"authorization":"Bearer v1:x"}"#;
        let expected = HashMap::from([("authorization".to_string(), "Bearer v1:x".to_string())]);

        assert_eq!(
            headers_from_column_with(Some(&key_of(0xC3)), plaintext_column)
                .expect("a plaintext column stays plaintext however its values read"),
            expected,
            "with a key configured, a bare JSON column must still be read as JSON: the marker \
             is a property of the column, not of a header value it happens to carry"
        );
        assert_eq!(
            headers_from_column_with(None, plaintext_column)
                .expect("and the same with no key configured"),
            expected
        );
    }

    /// Decrypting under the wrong key is an error that names the
    /// configuration an operator can act on — and nothing else. Never a
    /// partial map, never an empty one, and never any part of the
    /// ciphertext, the plaintext or the key.
    ///
    /// The no-key case is here too: a `v1:` column read by a process that
    /// lost its key must say so, not fall through to parsing ciphertext as
    /// JSON.
    #[test]
    fn a_row_written_under_a_different_key_fails_clearly_rather_than_corrupting() {
        let headers = HashMap::from([(
            "authorization".to_string(),
            "Bearer only-under-key-a".to_string(),
        )]);
        let column = headers_to_column_with(Some(&key_of(0x01)), &headers)
            .expect("encrypting under key A must succeed");
        let payload = column
            .strip_prefix(HEADER_FORM_V1)
            .expect("an encrypted column carries the form marker");

        [
            headers_from_column_with(Some(&key_of(0x02)), &column)
                .expect_err("decrypting under key B must fail, not return a partial map"),
            headers_from_column_with(None, &column)
                .expect_err("a v1 column with no key configured must fail, not parse as JSON"),
        ]
        .iter()
        .for_each(|error| {
            let rendered = error.to_string();
            assert!(
                rendered.contains(HEADER_KEY_ENV),
                "the failure must name the variable an operator sets: {rendered}"
            );
            ["only-under-key-a", "authorization", payload]
                .iter()
                .for_each(|secret| {
                    assert!(
                        !rendered.contains(secret),
                        "a decrypt failure must not quote {secret:?}: {rendered}"
                    );
                });
        });
    }

    /// A configured key this build cannot use is an error, never a silent
    /// fall back to writing cleartext — an operator who set it asked for
    /// encryption. Unset, empty and whitespace stay the zero-change
    /// default. No arm quotes the configured value.
    #[test]
    fn a_malformed_encryption_key_is_rejected_rather_than_ignored() {
        [
            "not base64 at all!!".to_string(),
            B64.encode([7u8; 16]),
            B64.encode([7u8; 64]),
        ]
        .iter()
        .for_each(|raw| {
            let env = HashMap::from([(HEADER_KEY_ENV.to_string(), raw.clone())]);
            let rendered = header_key_from(&env)
                .map(|key| format!("{key:?}"))
                .expect_err("a key this build cannot use must not resolve to Ok")
                .to_string();
            assert!(
                rendered.contains(HEADER_KEY_ENV),
                "the failure must name the variable: {rendered}"
            );
            assert!(
                !rendered.contains(raw.as_str()),
                "the failure must not quote the configured key material: {rendered}"
            );
        });

        ["", "   "].iter().for_each(|blank| {
            let env = HashMap::from([(HEADER_KEY_ENV.to_string(), blank.to_string())]);
            assert!(
                header_key_from(&env)
                    .expect("a blank value is the unconfigured default, not an error")
                    .is_none(),
                "{blank:?} must mean no key, exactly as an absent variable does"
            );
        });
        assert!(header_key_from(&HashMap::new())
            .expect("an absent variable is the zero-change default")
            .is_none());
    }

    /// Both places the 32 key bytes would otherwise be left in freed memory
    /// are actually wired to zeroize, asserted as trait bounds because
    /// zeroization is not observable from safe Rust: reading the storage
    /// back after a drop to "see" the zeros is exactly the undefined
    /// behaviour this crate has no business adding to prove a point.
    ///
    /// What a bound *does* catch is one deletion in each case, and only
    /// because both impls are generated rather than written out:
    ///
    /// - `HeaderKey` — removal of its `#[derive(ZeroizeOnDrop)]`. A bound is
    ///   worthless against a *hand-written* marker impl, which satisfies it
    ///   while generating no `Drop`; see that type's own doc for the round
    ///   of this that shipped and the mutation that went green.
    /// - `aes::Aes256` — removal of the direct `aes` dependency from
    ///   `Cargo.toml`, which looks unused because no code names it. It is
    ///   there solely to turn on `aes/zeroize`, the only way to get
    ///   `Drop`/`ZeroizeOnDrop` onto AES's expanded round-key schedule given
    ///   that `aes-gcm` 0.10 exposes no such feature of its own.
    ///
    /// Not covered, and no cheap test covers it: removal of
    /// [`parse_header_key`]'s `Zeroizing::new`, which leaves a `Vec` whose
    /// type is still perfectly legal. Only review catches that one.
    #[test]
    fn the_key_and_its_round_key_schedule_are_both_zeroized_on_drop() {
        fn assert_zeroize_on_drop<T: zeroize::ZeroizeOnDrop>() {}
        assert_zeroize_on_drop::<HeaderKey>();
        assert_zeroize_on_drop::<aes::Aes256>();
    }

    /// `HeaderKey`'s hand-written `Debug` keeps key material out of any
    /// `{:?}`, the same rule `ScopedRegistration`'s redacting impl follows
    /// for the credentials this key protects.
    #[test]
    fn a_key_never_renders_its_bytes_in_debug() {
        let rendered = format!("{:?}", key_of(0x7F));
        assert_eq!(rendered, "HeaderKey([REDACTED])");
        assert!(
            !rendered.contains("127") && !rendered.contains("7f"),
            "no byte of the key may appear: {rendered}"
        );
    }

    /// Boot refuses a key it cannot use and merely warns about an absent
    /// one — the opt-in rule: requiring the key would break every existing
    /// deployment on upgrade.
    #[test]
    fn boot_rejects_a_malformed_key_and_accepts_an_absent_one() {
        let with = |raw: &str| HashMap::from([(HEADER_KEY_ENV.to_string(), raw.to_string())]);

        assert!(
            check_header_encryption(&with("not-a-key!")).is_err(),
            "a malformed key must fail boot rather than surface on a later write"
        );
        assert!(
            check_header_encryption(&with(&B64.encode([3u8; HEADER_KEY_LEN]))).is_ok(),
            "a usable key must boot"
        );
        assert!(
            check_header_encryption(&HashMap::new()).is_ok(),
            "an absent key must boot — it is the zero-change default, warned about, not refused"
        );
    }

    /// And that refusal is actually wired into the boot path, not merely
    /// available to it: `connect_store_from_env` must reject a malformed
    /// key for a configured backend before it ever connects.
    #[tokio::test]
    async fn connect_store_from_env_refuses_a_malformed_encryption_key() {
        let env = std::collections::HashMap::from([
            ("SYNAPSE_REGISTRY_BACKEND".to_string(), "sqlite".to_string()),
            (
                "SYNAPSE_REGISTRY_DSN".to_string(),
                "sqlite::memory:".to_string(),
            ),
            (HEADER_KEY_ENV.to_string(), "not-a-key!".to_string()),
        ]);
        assert!(
            connect_store_from_env(&env).await.is_err(),
            "a backend must not connect against a key this build cannot use"
        );
    }

    /// `connect_store` actually connects the sqlite arm end to end, not
    /// just that the match compiles — `connect_store_from_env` (`main.rs`'s
    /// own call site, Task 7) is the real caller now, but this still proves
    /// `connect_store` itself independently of environment parsing.
    #[tokio::test]
    async fn connect_store_connects_the_sqlite_backend() {
        let cfg = RegistryStoreConfig {
            backend: RegistryBackend::Sqlite,
            dsn: "sqlite::memory:".to_string(),
        };
        assert!(connect_store(&cfg).await.is_ok());
    }

    /// The zero-change default: an unset (or empty) `SYNAPSE_REGISTRY_BACKEND`
    /// connects nothing and reads no DSN, mirroring `TasksMode::Disabled`.
    #[tokio::test]
    async fn connect_store_from_env_returns_none_when_backend_is_unset_or_empty() {
        assert!(connect_store_from_env(&std::collections::HashMap::new())
            .await
            .unwrap()
            .is_none());

        let env = std::collections::HashMap::from([(
            "SYNAPSE_REGISTRY_BACKEND".to_string(),
            "   ".to_string(),
        )]);
        assert!(connect_store_from_env(&env).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn connect_store_from_env_connects_sqlite_when_configured() {
        let env = std::collections::HashMap::from([
            ("SYNAPSE_REGISTRY_BACKEND".to_string(), "SQLite".to_string()),
            (
                "SYNAPSE_REGISTRY_DSN".to_string(),
                "sqlite::memory:".to_string(),
            ),
        ]);
        assert!(connect_store_from_env(&env).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn connect_store_from_env_fails_closed_on_a_backend_with_no_dsn() {
        let env = std::collections::HashMap::from([(
            "SYNAPSE_REGISTRY_BACKEND".to_string(),
            "sqlite".to_string(),
        )]);
        assert!(connect_store_from_env(&env).await.is_err());
    }

    #[tokio::test]
    async fn connect_store_from_env_rejects_an_unknown_backend_name() {
        let env = std::collections::HashMap::from([(
            "SYNAPSE_REGISTRY_BACKEND".to_string(),
            "mongodb".to_string(),
        )]);
        assert!(connect_store_from_env(&env).await.is_err());
    }

    /// Proves `delete_expired` actually has a running caller now: a row
    /// already past its expiry is gone after the sweep ticks at least once,
    /// and the spawned task stops once `shutdown_rx` reports `true`.
    #[tokio::test]
    async fn spawn_expiry_sweep_evicts_expired_rows_and_stops_on_shutdown() {
        use synapse_registration_store::{
            McpScope, RegistrationSource, ScopedRegistration, Visibility,
        };

        let store: Arc<dyn RegistrationStore> = Arc::new(
            sqlite::SqliteRegistrationStore::connect("sqlite::memory:")
                .await
                .unwrap(),
        );
        store
            .upsert(&ScopedRegistration {
                scope: McpScope::fleet(),
                name: "expired".to_string(),
                url: "https://expired.internal/mcp".to_string(),
                policy: None,
                read_only: false,
                headers: std::collections::HashMap::new(),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: Some(chrono::Utc::now() - chrono::Duration::seconds(10)),
            })
            .await
            .unwrap();

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let handle = spawn_expiry_sweep(
            Arc::clone(&store),
            std::time::Duration::from_millis(10),
            crate::telemetry::GatewayMetrics::noop(),
            shutdown_rx,
        );

        for _ in 0..50 {
            if store
                .get(&McpScope::fleet(), "expired")
                .await
                .unwrap()
                .is_none()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            store
                .get(&McpScope::fleet(), "expired")
                .await
                .unwrap()
                .is_none(),
            "the expiry sweep must have evicted the already-expired row"
        );

        let _ = shutdown_tx.send(true);
        handle.await.unwrap();
    }
}
