//! On-demand, TTL-scoped registry of upstream MCP servers.
//!
//! Mirrors the `ContextStore` pattern in `synapse-context`: a sync
//! lock guards a plain map, expiry is tracked via wall-clock `DateTime<Utc>`, and a
//! `resolve_at(now)` / `get_at(now)` / `list_at(now)` seam makes TTL expiry
//! deterministically testable. The `servers` lock itself is never held
//! across an `.await`: every write-through path below does its store I/O
//! first, entirely outside the lock, and only ever acquires the lock for a
//! plain synchronous map mutation once that I/O has already succeeded.
//!
//! **Optional durable backing (Task 7).** `McpRegistry` holds an
//! `Option<Arc<dyn RegistrationStore>>`. [`McpRegistry::new`] keeps it
//! `None`, so every existing caller — including `synapse-mcp`'s standalone
//! loopback router — is unaffected: this registry still runs entirely
//! in-memory with zero behavioural change. [`McpRegistry::with_store`]
//! attaches a store, after which [`McpRegistry::register_scoped`] and
//! [`McpRegistry::deregister_scoped`] write through to it **before**
//! mutating memory — write-through, not write-behind, so a failed store
//! write can never leave memory ahead of the store — and
//! [`McpRegistry::hydrate`] loads every row the store already holds back
//! into memory, which is how a freshly booted process (or a second
//! replica over the same store) recovers registrations made before it
//! started. `McpScope::validate()` is still checked here independently of
//! whatever a backend's own `upsert` checks: a storeless registry has only
//! this guard, and it must not regress just because a store now usually
//! sits in front.
//!
//! The legacy, fleet-only API ([`McpRegistry::register`],
//! [`McpRegistry::register_with_options`], [`McpRegistry::deregister`]) is
//! implemented *in terms of* [`McpRegistry::register_scoped`]/
//! [`McpRegistry::deregister_scoped`] at [`McpScope::fleet`], so it gets the
//! same write-through behaviour for free — this matters in practice, not
//! just in theory: `synapse-mcp`'s own admin router
//! (`POST /internal/mcp/servers` → `register_with_options`,
//! `DELETE /internal/mcp/servers/{name}` → `deregister`) is a live mutation
//! path, and a store attached to the registry those routes share must see
//! every write they make, or a row they delete would come back on the next
//! `hydrate`. [`McpRegistry::reconcile_declarative`] is the one exception,
//! deliberately: it is driven by GitOps config (a CRD or `config/mcp.toml`,
//! re-read and re-applied on every boot and every reload), which is already
//! its own durable source of truth — persisting its output into the
//! registration store would just be a second, redundant copy that could
//! drift from the first. See [`McpRegistry::reconcile_declarative`]'s own
//! doc for how boot ordering (`hydrate` before the first
//! `reconcile_declarative`) keeps a declarative row deterministically
//! winning over a stale persisted one, rather than flip-flopping between
//! them.
//!
//! **Converging a running replica.** [`McpRegistry::resync`] re-reads the
//! store into memory *while the process runs*, which is what lets a
//! registration made on replica B reach replica A without A restarting;
//! `synapse-gateway`'s `spawn_registration_resync`
//! (`SYNAPSE_REGISTRY_RESYNC_SECS`) is the periodic caller. It is not a
//! second `hydrate`: hydration owns an empty map and may insert
//! unconditionally, whereas a re-sync merges into a live one and must
//! therefore leave alone any entry stamped after it sampled the local-write
//! counter — a write this replica made while the re-sync's own read was
//! already in flight, and a declarative row
//! [`McpRegistry::reconcile_declarative`] placed (which stamps `u64::MAX`
//! for exactly that purpose, rather than being recognised by the `source`
//! column a store round trip can carry back). See that method's doc.
//!
//! **A known cross-replica gap, narrowed but not closed.**
//! [`McpRegistry::deregister_scoped`]
//! decides whether there is anything to tombstone by reading **this
//! replica's own memory**, not the store. If replica B writes a row that
//! replica A has not yet read, and an operator then deregisters that
//! `(scope, name)` through replica A, A finds nothing in its memory, no-ops,
//! and reports [`DeregisterOutcome::NotRegistered`] — while the store still
//! holds B's `Visible` row, which A's (or a third replica's) next read of
//! the store resurrects. The outcome enum narrows the symptom (A no longer
//! claims to have tombstoned anything) without fixing the cause: A still
//! answers "nothing registered here" about a row that is registered and
//! live. [`McpRegistry::resync`] bounds *how long* A can be wrong about
//! that — one re-sync interval, rather than until A restarts — but does
//! not make the deregistration itself store-exact, and bounds nothing at
//! all where the periodic re-sync is disabled. Closing it
//! needs either a design decision to make `deregister_scoped` store-exact
//! (an extra read per call) or some other cross-replica invalidation
//! mechanism; it is out of this task's scope.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use http::{HeaderName, HeaderValue};
use serde::{Deserialize, Deserializer};

pub use synapse_registration_store::RegistrationSource;
use synapse_registration_store::{
    McpScope, RegistrationStore, RegistrationStoreError, ScopedRegistration, Visibility,
};

/// Returns `true` when `name` is a safe, non-empty MCP server identifier
/// (`1..=128` ASCII `[A-Za-z0-9._-]` bytes, excluding `.` and `..`).
pub fn is_valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validate an upstream MCP server URL (`http` or `https`, non-empty host,
/// no userinfo, fragment, control/whitespace characters, or backslashes).
pub fn validate_upstream_url(raw: &str) -> anyhow::Result<String> {
    anyhow::ensure!(
        !raw.chars().any(|c| c.is_control() && c != '\t'),
        "upstream url must not contain control characters"
    );
    let raw = raw.trim();
    anyhow::ensure!(!raw.is_empty(), "upstream url must not be empty");
    anyhow::ensure!(
        !raw.chars().any(|c| c.is_whitespace() || c.is_control()),
        "upstream url must not contain whitespace or control characters"
    );
    anyhow::ensure!(
        !raw.contains(['#', '\\']),
        "upstream url must not contain fragment or backslash"
    );

    let (canonical_scheme, after_scheme) =
        if raw.len() >= 8 && raw.as_bytes()[..8].eq_ignore_ascii_case(b"https://") {
            ("https://", raw.get(8..).unwrap_or_default())
        } else if raw.len() >= 7 && raw.as_bytes()[..7].eq_ignore_ascii_case(b"http://") {
            ("http://", raw.get(7..).unwrap_or_default())
        } else {
            anyhow::bail!("upstream url must use http:// or https:// scheme");
        };

    anyhow::ensure!(
        !after_scheme.is_empty() && !after_scheme.starts_with(['/', '?', '#']),
        "upstream url must have a non-empty host"
    );
    let authority_part = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    anyhow::ensure!(
        !authority_part.contains('@'),
        "upstream url must not contain userinfo"
    );

    let parsed = url::Url::parse(raw).map_err(|e| anyhow::anyhow!("invalid upstream url: {e}"))?;
    anyhow::ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "upstream url must use http or https scheme"
    );
    anyhow::ensure!(
        parsed.host_str().is_some_and(|h| !h.is_empty()),
        "upstream url must have a non-empty host"
    );
    anyhow::ensure!(
        parsed.username().is_empty() && parsed.password().is_none(),
        "upstream url must not contain userinfo"
    );
    anyhow::ensure!(
        parsed.fragment().is_none(),
        "upstream url must not contain fragment"
    );

    Ok(format!("{canonical_scheme}{after_scheme}"))
}

/// Validate outbound HTTP headers configured for an upstream MCP server.
///
/// Header values may hold credentials, so error messages report only the
/// offending header name and never include raw header values.
pub fn validate_outbound_headers(headers: &HashMap<String, String>) -> anyhow::Result<()> {
    for (name, value) in headers {
        anyhow::ensure!(
            !name.is_empty() && !name.contains(['\r', '\n']),
            "invalid outbound header name {name:?}"
        );
        HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| anyhow::anyhow!("invalid outbound header name {name:?}: {e}"))?;
        anyhow::ensure!(
            !value.contains(['\r', '\n']),
            "invalid outbound header value for {name:?}: contains CR/LF"
        );
        HeaderValue::from_str(value)
            .map_err(|e| anyhow::anyhow!("invalid outbound header value for {name:?}: {e}"))?;
    }
    Ok(())
}

/// Normalize an optional guardrail policy name: trims surrounding whitespace
/// and collapses empty/whitespace-only strings to `None`.
pub(crate) fn normalize_policy(policy: Option<String>) -> Option<String> {
    policy.and_then(|raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
}

pub(crate) fn deserialize_policy<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(normalize_policy)
}

pub(crate) struct RedactedHeaders<'a>(pub(crate) &'a HashMap<String, String>);

impl std::fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut keys: Vec<&str> = self.0.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut map = f.debug_map();
        for key in keys {
            map.entry(&key, &"[REDACTED]");
        }
        map.finish()
    }
}

/// A single registered upstream MCP server.
#[derive(Clone)]
pub struct RegisteredUpstream {
    pub name: String,
    pub url: String,
    pub policy: Option<String>,
    /// The owning tenant's read-only declaration, carried through from
    /// [`ScopedRegistration::read_only`] so the one surface that reports it
    /// can read it off a resolution result instead of taking a second
    /// lookup.
    ///
    /// **Nothing in this crate reads this field to decide anything**, and
    /// `synapse-gateway`'s proxy path ignores it just as deliberately. A
    /// gateway cannot know whether the turn it is serving is read-only —
    /// only the caller running that turn knows — so a gateway that acted on
    /// this flag would either block work the caller intended or wave through
    /// work it did not. It travels so that the caller can decide; see
    /// [`ScopedRegistration::read_only`] for the full reasoning.
    pub read_only: bool,
    pub headers: HashMap<String, String>,
    pub source: RegistrationSource,
    expires_at: Option<DateTime<Utc>>,
}

impl std::fmt::Debug for RegisteredUpstream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisteredUpstream")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("policy", &self.policy)
            .field("read_only", &self.read_only)
            .field("headers", &RedactedHeaders(&self.headers))
            .field("source", &self.source)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Fields required to register an upstream MCP server with governance metadata.
#[derive(Clone)]
pub struct McpRegistration {
    pub name: String,
    pub url: String,
    pub ttl: Option<Duration>,
    pub policy: Option<String>,
    pub headers: HashMap<String, String>,
}

impl std::fmt::Debug for McpRegistration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpRegistration")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("ttl", &self.ttl)
            .field("policy", &self.policy)
            .field("headers", &RedactedHeaders(&self.headers))
            .finish()
    }
}

/// Internal map key for a scoped registration: `(tenant, workspace, name)`.
/// A plain tuple is used (rather than `McpScope` itself) so the map key is
/// `Hash`-able without extending `McpScope` in the registration-store crate.
type ScopeKey = (Option<String>, Option<String>, String);

fn scope_key(scope: &McpScope, name: &str) -> ScopeKey {
    (
        scope.tenant.clone(),
        scope.workspace.clone(),
        name.to_string(),
    )
}

/// The ancestor chain, most specific first, that resolution walks for
/// `scope`: workspace → tenant → fleet. Returns `None` for the invalid scope
/// (`tenant: None, workspace: Some(_)`) so that an invalid scope can never
/// enter resolution and never rank against valid scopes — see
/// [`McpScope::specificity`].
fn ancestor_chain(scope: &McpScope) -> Option<Vec<McpScope>> {
    match (&scope.tenant, &scope.workspace) {
        (None, None) => Some(vec![McpScope::fleet()]),
        (Some(tenant), None) => Some(vec![McpScope::tenant(tenant), McpScope::fleet()]),
        (Some(tenant), Some(workspace)) => Some(vec![
            McpScope::workspace(tenant, workspace),
            McpScope::tenant(tenant),
            McpScope::fleet(),
        ]),
        (None, Some(_)) => None,
    }
}

/// A resolved registration plus the scope level it was actually found at.
///
/// `origin` is a level of the ancestor chain that
/// [`McpRegistry::resolve_scoped_detailed_at`] walked — equal to the
/// caller's own scope when the caller registered the entry itself, and an
/// ancestor of it (its tenant, or the fleet) when the entry is inherited.
/// `Debug` delegates to [`RegisteredUpstream`]'s, which redacts header
/// values.
#[derive(Clone, Debug)]
pub struct ResolvedRegistration {
    pub origin: McpScope,
    pub upstream: RegisteredUpstream,
}

/// What [`McpRegistry::deregister_scoped`] actually did.
///
/// Three states, not a `bool`, because a caller answering a client has to
/// tell two different "no tombstone in memory" cases apart:
/// [`DeregisterOutcome::NotRegistered`] is an ordinary, expected answer —
/// nothing was ever registered at that exact scope — while
/// [`DeregisterOutcome::StoreUnavailable`] means the row is still live and
/// still routing traffic. Reporting the second as the first would tell a
/// tenant's automation the registration is gone while it demonstrably is
/// not.
///
/// Only `deregister_scoped` itself can make this distinction: a caller
/// inferring it from a `resolve_scoped_at` before and after the call sees
/// the name still resolving in both cases, and also in the unrelated case
/// of a name owned by an ancestor scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeregisterOutcome {
    /// The row at exactly this `(scope, name)` is now a
    /// `Visibility::Shadowed` tombstone: persisted first when a store is
    /// attached, then applied to memory. Resolution for this scope now
    /// stops here rather than falling through to a parent scope.
    Tombstoned,
    /// No row existed at exactly this `(scope, name)`, so there was nothing
    /// to convert into a tombstone and nothing was written — including when
    /// the name resolves for this scope only because an **ancestor** scope
    /// registered it (see [`McpRegistry::resolve_scoped_at`]). Blocking
    /// inheritance of a name this scope never owned is a different
    /// operation: `register_scoped(.., Visibility::Shadowed)`.
    NotRegistered,
    /// A row existed, but the attached store's tombstone `upsert` failed,
    /// so memory was deliberately left unchanged (write-through, not
    /// write-behind). Nothing was deregistered and the registration is
    /// still live. Never returned by a storeless registry
    /// ([`McpRegistry::new`]), whose memory-only mutation cannot fail.
    StoreUnavailable,
}

/// What [`McpRegistry::register_with_options_detailed`] actually did.
///
/// The registration counterpart of [`DeregisterOutcome`], and it exists for
/// the same reason. The `bool` the plain registration methods return had one
/// meaning before this crate grew a durable store — "your input failed
/// validation" — and now has two, because a write-through store failure also
/// returns `false`. Those are opposite answers to give a caller: one is the
/// caller's fault, the other the deployment's. This crate's own admin route
/// mapped `false` to `400 Bad Request`, which was correct while `false` meant
/// only validation and became a misattribution once it also meant an outage —
/// sending an operator to debug a payload that was fine.
///
/// Only the registration call itself can make this distinction. A caller that
/// re-validates its own input beforehand and infers "so `false` must be the
/// store" is reasoning about this function's body rather than reading an
/// answer from it, and that inference stops holding the moment a validation
/// rule is added in one place and not the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterOutcome {
    /// The row is registered: persisted first when a store is attached, then
    /// applied to memory.
    Registered,
    /// Nothing was written, because the scope, name, URL, or outbound headers
    /// failed validation — see [`McpRegistry::register_scoped`] for exactly
    /// which are checked, and for the `Visibility::Shadowed` exemption.
    Invalid,
    /// The input was fine, but the attached store's `upsert` failed, so memory
    /// was deliberately left unchanged (write-through, not write-behind).
    /// Nothing was registered. Never returned by a storeless registry
    /// ([`McpRegistry::new`]), whose memory-only mutation cannot fail.
    StoreUnavailable,
}

/// A scoped registry row: the resolved upstream plus its tombstone state.
#[derive(Clone)]
struct ScopedEntry {
    upstream: RegisteredUpstream,
    visibility: Visibility,
    /// When this entry was written, in local-write order:
    ///
    /// - the value [`McpRegistry::next_local_write`] returned, for a write
    ///   **this replica's own mutator** made;
    /// - `0` for an entry read back out of the store
    ///   ([`McpRegistry::hydrate`], [`McpRegistry::resync`]), which is
    ///   therefore freely replaceable by a later re-sync;
    /// - `u64::MAX` for one [`McpRegistry::reconcile_declarative`] placed —
    ///   above every value the counter can reach, so no re-sync overwrites
    ///   it, and the reconcile itself remains the only thing that prunes or
    ///   replaces it.
    ///
    /// Exists for exactly one comparison, in [`McpRegistry::apply_resync`]:
    /// a re-sync captures the counter before its read and skips any key
    /// stamped above that value, which is how a write that landed *during*
    /// the read is not rolled back by the snapshot that predates it.
    /// A wall-clock instant would not do: `expires_at` is already the only
    /// time this type compares, and two writes inside one clock tick would
    /// be indistinguishable.
    ///
    /// Being in-memory state set by the writer, it is also the reason that
    /// comparison cannot be fooled by the stored `source` column — see
    /// [`McpRegistry::resync`] on marking provenance rather than inferring
    /// it.
    local_write_seq: u64,
}

/// Build the map entry for `reg`, stamped with `local_write_seq` (see
/// [`ScopedEntry::local_write_seq`]).
///
/// A free function, not a method, so [`McpRegistry::apply_resync`] and
/// [`McpRegistry::reconcile_declarative`] can build entries while already
/// holding the write lock, instead of each repeating the field mapping.
fn entry_from(reg: ScopedRegistration, local_write_seq: u64) -> (ScopeKey, ScopedEntry) {
    let key = scope_key(&reg.scope, &reg.name);
    let entry = ScopedEntry {
        upstream: RegisteredUpstream {
            name: reg.name,
            url: reg.url,
            policy: reg.policy,
            read_only: reg.read_only,
            headers: reg.headers,
            source: reg.source,
            expires_at: reg.expires_at,
        },
        visibility: reg.visibility,
        local_write_seq,
    };
    (key, entry)
}

/// Registry of upstream MCP servers, keyed by `(scope, name)`. Registering a
/// `(scope, name)` pair that already exists replaces the prior entry
/// (hot-swap) rather than erroring or duplicating. The unscoped
/// `register`/`resolve`/`get`/`list`/`deregister` API operates entirely
/// within the fleet scope.
pub struct McpRegistry {
    servers: RwLock<HashMap<ScopeKey, ScopedEntry>>,
    store: Option<Arc<dyn RegistrationStore>>,
    /// Monotonic count of writes **this replica's own mutators** have
    /// applied to `servers`, stamped onto each entry they write. Read
    /// before a re-sync's store read and compared against those stamps
    /// afterwards — see [`ScopedEntry::local_write_seq`] and
    /// [`McpRegistry::apply_resync`]. Never reset, and meaningless across
    /// processes.
    local_writes: AtomicU64,
}

impl McpRegistry {
    /// A storeless registry: every registration lives only in this
    /// process's memory, exactly as before Task 7. The standalone loopback
    /// router in `synapse-mcp` and every pre-existing test use this
    /// constructor, so it must keep working unchanged forever.
    pub fn new() -> Self {
        Self {
            servers: RwLock::new(HashMap::new()),
            store: None,
            local_writes: AtomicU64::new(0),
        }
    }

    /// A registry backed by `store`: `register_scoped`/`deregister_scoped`
    /// write through to it before mutating memory, and `hydrate` loads
    /// every row it already holds. Starts with an empty in-memory map —
    /// call [`McpRegistry::hydrate`] once at boot to populate it from
    /// `store`, and [`McpRegistry::resync`] afterwards (periodically, if
    /// anything) to pick up what other replicas have written since.
    pub fn with_store(store: Arc<dyn RegistrationStore>) -> Self {
        Self {
            servers: RwLock::new(HashMap::new()),
            store: Some(store),
            local_writes: AtomicU64::new(0),
        }
    }

    /// Register (or hot-swap replace) a fleet-scoped upstream. `ttl` of
    /// `None` means no expiry. A thin wrapper over
    /// [`McpRegistry::register_scoped`] at [`McpScope::fleet`] — see this
    /// module's own doc for why the legacy fleet API is implemented this
    /// way rather than bypassing write-through. Any validation failure
    /// (only reachable here via an already-invalid `url`, since `name` and
    /// `headers` are caller-controlled defaults) is silently dropped,
    /// matching this method's original no-return-value contract; use
    /// [`McpRegistry::register_with_options`] when the caller needs to know
    /// whether the registration actually took.
    ///
    /// **Since this type grew a durable store, the discarded outcome also
    /// covers a store-write failure**, which means a consumer calling this
    /// method on a store-backed registry gets silent data loss: the write
    /// is not applied to memory either (write-through, not write-behind), so
    /// nothing is registered and nothing is reported. The registry logs the
    /// store failure (`tracing::warn!`), and that log is the only signal.
    /// This is stated here because it is published API and the behaviour
    /// changed under existing callers — `McpRegistry::deregister`'s doc
    /// already names its own discarded outcome, and this one did not.
    pub async fn register(&self, name: String, url: String, ttl: Option<Duration>) {
        let _ = self
            .register_scoped(ScopedRegistration {
                scope: McpScope::fleet(),
                name,
                url,
                policy: None,
                read_only: false,
                headers: HashMap::new(),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: expiry_from_ttl(ttl),
            })
            .await;
    }

    /// Register (or hot-swap replace) a fleet-scoped upstream with optional
    /// guardrail `policy` and outbound `headers`. Returns `false` without
    /// inserting (or writing through) when `reg.name`, `reg.url`, or
    /// `reg.headers` fail validation, or when a store is attached and its
    /// write fails. A thin wrapper over [`McpRegistry::register_scoped`] at
    /// [`McpScope::fleet`] — see this module's own doc.
    ///
    /// The `bool` conflates those two cases; use
    /// [`McpRegistry::register_with_options_detailed`] when the caller has to
    /// tell a rejected input from a store outage. This signature is kept as
    /// it is because it is published API.
    pub async fn register_with_options(&self, reg: McpRegistration) -> bool {
        self.register_with_options_detailed(reg).await == RegisterOutcome::Registered
    }

    /// Like [`McpRegistry::register_with_options`], but reports **which of the
    /// two things** that method's `false` conflates actually happened: see
    /// [`RegisterOutcome`], whose own doc explains why a caller answering a
    /// client needs the distinction and why only this call can make it.
    ///
    /// Added rather than changing `register_with_options`'s return type
    /// because that signature is published on `main`; this mirrors
    /// [`McpRegistry::deregister_scoped`]'s [`DeregisterOutcome`] and
    /// [`McpRegistry::resolve_scoped_detailed_at`], which took the same
    /// shape for the same reason.
    pub async fn register_with_options_detailed(&self, reg: McpRegistration) -> RegisterOutcome {
        self.register_scoped_detailed(fleet_registration(reg)).await
    }

    /// Register (or hot-swap replace) a scoped upstream. Returns `false`
    /// without inserting when `reg.scope` is invalid (see
    /// [`McpScope::validate`] — a workspace without a tenant, or an
    /// empty-string tenant/workspace component), when `reg.name` fails
    /// validation, or — when a store is attached (see
    /// [`McpRegistry::with_store`]) — when the store write fails. An
    /// invalid scope is rejected here — at the single point of entry into
    /// the map — so it can never be present for a resolver to rank.
    ///
    /// This guard matters even where a durable `RegistrationStore` sits in
    /// front of this registry with write-through semantics (store write
    /// first, memory mutated only on success): `McpRegistry` also runs
    /// storeless, as the standalone loopback router's in-process registry,
    /// with nothing else to reject an empty-string tenant/workspace before
    /// it reaches the map.
    ///
    /// A `Visibility::Shadowed` registration (a tombstone, including one
    /// used to pre-emptively block inheritance of a name this scope never
    /// owned) skips `reg.url`/`reg.headers` validation: a tombstone's URL
    /// and headers are never read back out by resolution, so there is no
    /// reason to force the caller to invent a well-formed URL for a row
    /// whose only purpose is to stop at this scope and go no further. A
    /// `Visibility::Visible` registration still validates `reg.url` and
    /// `reg.headers`, returning `false` without inserting (or writing
    /// through) on failure.
    ///
    /// **A `Visibility::Disabled` registration is validated exactly as a
    /// `Visible` one, not as a tombstone.** The exemption above rests
    /// entirely on a tombstone's `url`/`headers` never being read back out;
    /// a disabled row's are, since its whole purpose is to be returned to
    /// `Visible` by a later `upsert`, at which point those fields go on the
    /// wire. Skipping validation for it would accept an invalid URL or a
    /// malformed header that lies dormant and becomes live the moment
    /// visibility flips back — a deferred defect reported nowhere near the
    /// mistake that caused it.
    ///
    /// **Write-through, not write-behind.** When a store is attached, it is
    /// written to *before* memory is mutated; a failing store write returns
    /// `false` and leaves memory exactly as it was, so memory can never run
    /// ahead of the store. With no store attached, this behaves exactly as
    /// it always has: an in-memory-only insert that cannot fail.
    /// The `bool` conflates a rejected input with a store outage; this
    /// method's body lives in [`McpRegistry::register_scoped_detailed`],
    /// which keeps them apart. This signature is unchanged because it is
    /// published API.
    pub async fn register_scoped(&self, reg: ScopedRegistration) -> bool {
        self.register_scoped_detailed(reg).await == RegisterOutcome::Registered
    }

    /// [`McpRegistry::register_scoped`]'s body, reporting a
    /// [`RegisterOutcome`] instead of collapsing it to a `bool`.
    ///
    /// `pub` because a scope-keyed caller now needs it: the tenant-facing
    /// `POST /mcp/servers` route maps all three outcomes directly, rather
    /// than inferring a store outage from `register_scoped`'s `false` on the
    /// argument that every caller-controlled rejection was already
    /// pre-checked beside the call. That argument held when it was written,
    /// and holding was never the point — it is the same arrangement that
    /// produced three shipped bugs on this branch, and it breaks silently
    /// the moment this method grows a validation rule the handler does not
    /// mirror, reporting a bad payload as a `503` infrastructure outage. A
    /// route that asks the registration itself what happened cannot drift
    /// that way.
    pub async fn register_scoped_detailed(&self, reg: ScopedRegistration) -> RegisterOutcome {
        match (
            reg.scope.validate().is_ok(),
            is_valid_server_name(&reg.name),
        ) {
            (true, true) => match reg.visibility {
                Visibility::Shadowed => {
                    let reg = ScopedRegistration {
                        policy: normalize_policy(reg.policy),
                        ..reg
                    };
                    self.write_through_outcome(reg).await
                }
                // `Disabled` is validated exactly as `Visible` is, and
                // deliberately does *not* join the arm above. A tombstone's
                // url/headers are never read back out by anything; a paused
                // row's are, the moment it is upserted back to `Visible`.
                // Short-circuiting here would let a malformed URL or a
                // CRLF-bearing header sit dormant and go live later, with no
                // error at the point the mistake was made.
                Visibility::Visible | Visibility::Disabled => match (
                    validate_upstream_url(&reg.url),
                    validate_outbound_headers(&reg.headers),
                ) {
                    (Ok(normalized_url), Ok(())) => {
                        let reg = ScopedRegistration {
                            url: normalized_url,
                            policy: normalize_policy(reg.policy),
                            ..reg
                        };
                        self.write_through_outcome(reg).await
                    }
                    _ => RegisterOutcome::Invalid,
                },
            },
            _ => RegisterOutcome::Invalid,
        }
    }

    /// [`McpRegistry::write_through_scoped`] as a [`RegisterOutcome`]. The
    /// mapping is exact in both directions: that method returns `false` only
    /// when an attached store's `upsert` failed — every validation rejection
    /// happens before it is ever called, and a storeless registry's insert
    /// cannot fail.
    async fn write_through_outcome(&self, reg: ScopedRegistration) -> RegisterOutcome {
        match self.write_through_scoped(reg).await {
            true => RegisterOutcome::Registered,
            false => RegisterOutcome::StoreUnavailable,
        }
    }

    /// Write `reg` through to `self.store` (if attached) before mutating
    /// memory; with no store attached, mutates memory unconditionally. The
    /// store call happens entirely before any lock on `self.servers` is
    /// taken, so that lock is never held across the `.await`.
    ///
    /// A store failure is logged (`tracing::warn!`) before returning
    /// `false`: without this, an operator sees the same `false` a merely
    /// malformed URL produces, with nothing in the logs to tell a database
    /// outage apart from a bad request.
    async fn write_through_scoped(&self, reg: ScopedRegistration) -> bool {
        match &self.store {
            Some(store) => match store.upsert(&reg).await {
                Ok(()) => {
                    self.insert_scoped(reg);
                    true
                }
                Err(error) => {
                    tracing::warn!(
                        scope = ?reg.scope,
                        name = %reg.name,
                        %error,
                        "registration store write failed; registration not applied"
                    );
                    false
                }
            },
            None => {
                self.insert_scoped(reg);
                true
            }
        }
    }

    /// Unconditionally insert `reg` into the in-memory map as a write
    /// **this replica made**, replacing any prior entry at the same
    /// `(scope, name)` (hot-swap) and stamping it so a concurrent re-sync
    /// cannot roll it back (see [`ScopedEntry::local_write_seq`]). No
    /// validation, no store I/O — `register_scoped` is responsible for
    /// both. Rows coming *from* the store go through
    /// [`McpRegistry::insert_from_store`] instead, which is the whole
    /// reason these are two methods.
    fn insert_scoped(&self, reg: ScopedRegistration) {
        let (key, entry) = entry_from(reg, self.next_local_write());
        self.servers
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, entry);
    }

    /// Insert a row read back **out of the store** — not a local write, so
    /// it is stamped `0` and a later re-sync may freely replace it with
    /// whatever the store then holds. Used by [`McpRegistry::hydrate`];
    /// [`McpRegistry::apply_resync`] stamps the same way but inserts under
    /// its own already-held lock.
    fn insert_from_store(&self, reg: ScopedRegistration) {
        let (key, entry) = entry_from(reg, 0);
        self.servers
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, entry);
    }

    /// The next local-write stamp. `fetch_add` returns the prior value, so
    /// the first local write is stamped `1` and never `0` — `0` is
    /// reserved for store-sourced entries.
    fn next_local_write(&self) -> u64 {
        self.local_writes.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Load every row [`McpRegistry::with_store`]'s store already holds
    /// into the in-memory map — call once at boot, after constructing a
    /// store-backed registry, so a freshly started process (or a second
    /// replica over the same store) sees every registration a prior
    /// process wrote, not just the ones made since this process started.
    /// [`McpRegistry::resync`] is the same read applied to a map that is
    /// already in use; the differences between them are listed there.
    ///
    /// A row already past its `expires_at` as of now is skipped rather than
    /// hydrated and immediately re-expired on the next read — **except** a
    /// row that masks its parent scope (a `Visibility::Shadowed` tombstone
    /// or a `Visibility::Disabled` pause, exactly the set
    /// [`Visibility::is_expiry_exempt`] names), which is always hydrated
    /// regardless of its `expires_at`. A masking row is never read back out
    /// by resolution (see [`McpRegistry::deregister_scoped`]'s own doc), so
    /// its `expires_at` has no consumer and must never be treated as a
    /// reason to drop it — doing so would let a restart (or a later
    /// replica's hydrate) see no row at all where the mask used to be and
    /// fall through to the parent scope, exactly what the mask exists to
    /// prevent.
    ///
    /// **Why the exemption still earns its keep for a `Disabled` row, now
    /// that the route which pauses one clears its `expires_at`.** The
    /// tenant-facing `PUT /mcp/servers/{name}` writes every pause with
    /// `expires_at: None` — the same thing
    /// [`McpRegistry::deregister_scoped`] does for a tombstone, and for the
    /// same reasons — so a paused row with an elapsed TTL is no longer the
    /// ordinary shape this doc once called it. It remains a *reachable*
    /// one, which is the whole point of keeping the filter:
    ///
    /// - rows paused by a build that predates that rule are still in
    ///   durable stores, and nothing migrates them;
    /// - [`McpRegistry::register_scoped`] takes a caller's
    ///   `ScopedRegistration` verbatim, so any direct caller — a test, a
    ///   future route, a third-party embedder — can still persist a
    ///   `Disabled` row carrying a live or elapsed lease.
    ///
    /// A filter that trusted the writer instead would drop exactly those
    /// masks at the next boot. `now` is sampled once up front so this
    /// method's own pass over the result cannot race against itself.
    ///
    /// Returns `Ok(0)` without touching the store when `self` was built via
    /// [`McpRegistry::new`] (no store attached) — hydrating a storeless
    /// registry is a no-op, not an error.
    ///
    /// **A single unreadable row does not fail this call.** The error it
    /// returns is a store-level one — a connection or query failure — and
    /// `ReloadCoordinator::bootstrap_with_tracer` deliberately treats that
    /// as fatal to boot. A row the backend could not *decode* is a
    /// different matter: `RegistrationStore::list_all` logs it, naming its
    /// tenant/workspace/name, and omits it from the result, so this method
    /// hydrates everything else and the process starts. Failing boot
    /// instead would mean one tenant having once sent a large
    /// `ttl_seconds` could stop an entire fleet of replicas from ever
    /// starting again. See
    /// `synapse_registration_store::max_representable_expiry` for the
    /// encoding boundary that produced such rows before it was clamped.
    pub async fn hydrate(&self) -> Result<usize, RegistrationStoreError> {
        match &self.store {
            None => Ok(0),
            Some(store) => {
                let now = Utc::now();
                let rows = store.list_all().await?;
                Ok(rows
                    .into_iter()
                    .filter(|reg| is_current_as_of(reg, now))
                    .fold(0usize, |hydrated, reg| {
                        self.insert_from_store(reg);
                        hydrated + 1
                    }))
            }
        }
    }

    /// Re-read the store into the in-memory map **while the process runs**,
    /// returning how many rows were applied. This is what makes a
    /// registration (or a pause, or a tombstone) written on one replica
    /// reach the others without restarting them;
    /// `synapse-gateway`'s `spawn_registration_resync`
    /// (`SYNAPSE_REGISTRY_RESYNC_SECS`) is the periodic caller, and a
    /// storeless registry answers `Ok(0)` without reading anything, exactly
    /// as [`McpRegistry::hydrate`] does.
    ///
    /// The read is identical to hydration's — `list_all`, filtered by the
    /// same expiry rule, which **exempts a masking row whatever its
    /// `expires_at`** ([`Visibility::is_expiry_exempt`]; see
    /// [`is_current_as_of`], the one predicate both share). Dropping an
    /// elapsed mask here would be the same defect as dropping it at boot,
    /// arriving on a timer instead of at a restart: the scope falls through
    /// to its parent's differently-credentialed upstream while the tenant
    /// believes the server is paused or gone.
    ///
    /// **One entry is deliberately left alone**, and it is the whole
    /// difference between this and a second `hydrate` — which owns an empty
    /// map and may therefore insert unconditionally: an entry whose
    /// [`ScopedEntry::local_write_seq`] is above the counter value sampled
    /// *before* the read. Two cases produce one, and the single comparison
    /// covers both:
    ///
    /// 1. *A write this replica made during the read.* `list_all` is a
    ///    snapshot, and a `register_scoped` (or a `deregister_scoped`
    ///    tombstone) that lands after it was taken leaves memory
    ///    legitimately ahead of those rows. Applying them would roll back a
    ///    write the caller was already told had succeeded. The stamp is
    ///    what distinguishes such a write from one that completed *before*
    ///    the snapshot and is therefore already in it.
    /// 2. *A declarative fleet row.* `ReloadCoordinator` hydrates, then
    ///    calls [`McpRegistry::reconcile_declarative`], and never
    ///    re-hydrates — which is precisely what makes a `config/mcp.toml`
    ///    or CRD entry beat a persisted `Runtime` row of the same name.
    ///    Re-reading that row would resurrect exactly what the reconcile
    ///    overrode, silently, on every tick. So the reconcile stamps every
    ///    entry it places `u64::MAX`, which no sampled counter can reach,
    ///    and this method needs no rule of its own for it.
    ///
    /// **Provenance is marked, never inferred from the stored `source`
    /// column**, and that distinction is load-bearing rather than stylistic.
    /// `RegistrationSource::Declarative` describes where a row *came from*,
    /// and the store can hold such a row at the fleet scope without any
    /// reconcile having placed it — `deregister_scoped` carries
    /// `source` forward into the tombstone it writes, so an admin `DELETE`
    /// of a `config/mcp.toml` entry persists exactly that. A rule keyed on
    /// the column would pin that persisted row in memory permanently: no
    /// later re-sync could update it, so the key the re-sync exists to
    /// converge would be the one key it froze, silently and with no metric.
    /// The stamp is set by the one caller that knows, and nothing a store
    /// round trip can forge.
    ///
    /// **It never removes anything**, which is the other deliberate
    /// difference. A row absent from `list_all` is not evidence it is gone:
    /// the read is capped (`MAX_LIST_ALL_ROWS` in the gateway's backends,
    /// 50_000) and skips
    /// individual rows it cannot decode. Pruning on that basis would delete
    /// live registrations — and live *masks* — from memory because the
    /// table grew or one column went unreadable. Nothing is lost by this:
    /// a deregistration is stored as a `Shadowed` row rather than a
    /// deletion, so revocation propagates as an upsert that this method
    /// does apply, and the only true deletions are `delete_expired`'s,
    /// whose rows the expiry filter would drop anyway.
    ///
    /// **Convergence is eventual, not immediate**, and the race above is
    /// why: where two replicas write the same `(scope, name)` inside one
    /// re-sync window, memory here can disagree with the store until the
    /// next tick, whose snapshot postdates both writes. That is the same
    /// last-writer-wins contract `register_scoped` already documents, not a
    /// new concurrency model.
    ///
    /// **Two orderings this does not enforce**, stated because the stamp
    /// looks like it covers more than it does and neither is reachable
    /// from in-tree callers:
    ///
    /// - *Overlapping re-syncs.* Rows applied by a re-sync are stamped `0`,
    ///   so nothing stops an older snapshot's rows from landing after a
    ///   newer snapshot's. The one in-tree caller is a single-tick timer
    ///   that awaits each call, so two never overlap; a caller that
    ///   spawned them concurrently would need its own serialization.
    /// - *A non-linearizable store read.* "Completed before the snapshot
    ///   and therefore already in it" assumes `list_all` observes this
    ///   replica's own committed `upsert`s — read-your-writes. Against a
    ///   Postgres read replica, or any backend with read-after-write lag,
    ///   a write whose `upsert` returned *before* `base` was sampled can
    ///   still be missing from the rows that come back, and this method
    ///   will then roll it back. Point the DSN at a primary.
    pub async fn resync(&self) -> Result<usize, RegistrationStoreError> {
        match &self.store {
            None => Ok(0),
            Some(store) => {
                // Sampled *before* the read, so any local write racing it
                // is stamped above this value. Reversing these two lines is
                // the bug this ordering exists to prevent.
                let base = self.local_writes.load(Ordering::SeqCst);
                let now = Utc::now();
                let rows = store.list_all().await?;
                Ok(self.apply_resync(rows, base, now))
            }
        }
    }

    /// [`McpRegistry::resync`]'s merge, under one write lock so that no
    /// read observes the map half-applied. `base` is the local-write
    /// counter as of before the store read; `now` is sampled once by the
    /// caller so this pass cannot race against itself.
    fn apply_resync(&self, rows: Vec<ScopedRegistration>, base: u64, now: DateTime<Utc>) -> usize {
        let mut guard = self.servers.write().unwrap_or_else(PoisonError::into_inner);
        rows.into_iter()
            .filter(|reg| is_current_as_of(reg, now))
            .fold(0usize, |applied, reg| {
                let (key, entry) = entry_from(reg, 0);
                // The whole merge rule: memory wins only where it was
                // stamped after `base` — a local write racing this read, or
                // a declarative row stamped `u64::MAX`. See `resync`.
                match guard
                    .get(&key)
                    .is_some_and(|existing| existing.local_write_seq > base)
                {
                    true => applied,
                    false => {
                        guard.insert(key, entry);
                        applied + 1
                    }
                }
            })
    }

    /// Reconcile declarative MCP registrations atomically under a single write lock,
    /// within the fleet scope only:
    /// - Filters `desired` to valid names (`is_valid_server_name`), URLs, and outbound headers.
    /// - Removes any existing fleet-scoped `Declarative` entry whose name is absent from `desired`.
    /// - Inserts or replaces every entry in `desired` with `RegistrationSource::Declarative`.
    /// - Leaves all other `RegistrationSource::Runtime` entries, and every tenant- or
    ///   workspace-scoped entry, untouched — a CRD reconcile cannot delete a tenant's
    ///   registrations.
    ///
    /// **Deliberately memory-only — never writes through to a store.** Unlike every
    /// other mutator on this type, this one's input (`desired`) is re-derived from
    /// GitOps config on every boot and every reload; that config *is* the durable
    /// source of truth already, so persisting its output a second time into the
    /// registration store would just be a second copy that could drift from the
    /// first. The caller (`ReloadCoordinator::bootstrap_with_tracer`) is responsible
    /// for calling [`McpRegistry::hydrate`] **before** the first call to this method,
    /// not after: hydrating first and reconciling declaratives second means a
    /// declarative fleet row deterministically overrides whatever a prior process
    /// (or another replica) persisted for the same name, every time, rather than the
    /// two flip-flopping depending on call order.
    pub fn reconcile_declarative(&self, desired: Vec<McpRegistration>) {
        let valid: Vec<(ScopeKey, ScopedEntry)> = desired
            .into_iter()
            .filter_map(|reg| {
                if !is_valid_server_name(&reg.name) {
                    return None;
                }
                let normalized_url = validate_upstream_url(&reg.url).ok()?;
                validate_outbound_headers(&reg.headers).ok()?;
                // Stamped `u64::MAX`: this is the *marker* that a reconcile
                // placed the entry, and `apply_resync`'s single
                // `> base` comparison therefore preserves it without
                // needing a rule of its own. The alternative — inferring it
                // from `RegistrationSource::Declarative` at a fleet key —
                // reads a column a store round trip can carry back
                // (`deregister_scoped` copies `source` into its tombstone),
                // which would pin a *persisted* row in memory forever. See
                // `McpRegistry::resync`. The reconcile's own `retain`
                // below still prunes these, and a later `register_scoped`
                // at the same key re-stamps it normally.
                Some(entry_from(
                    ScopedRegistration {
                        scope: McpScope::fleet(),
                        name: reg.name,
                        url: normalized_url,
                        policy: normalize_policy(reg.policy),
                        read_only: false,
                        headers: reg.headers,
                        visibility: Visibility::Visible,
                        source: RegistrationSource::Declarative,
                        expires_at: expiry_from_ttl(reg.ttl),
                    },
                    u64::MAX,
                ))
            })
            .collect();
        let desired_names: HashSet<&str> = valid.iter().map(|(key, _)| key.2.as_str()).collect();
        let mut guard = self.servers.write().unwrap_or_else(PoisonError::into_inner);
        guard.retain(|key, entry| {
            let is_fleet_scope = key.0.is_none() && key.1.is_none();
            !is_fleet_scope
                || entry.upstream.source != RegistrationSource::Declarative
                || desired_names.contains(key.2.as_str())
        });
        for (key, entry) in valid {
            guard.insert(key, entry);
        }
    }

    /// Remove a fleet-scoped upstream by name. No-op if absent. A thin
    /// wrapper over [`McpRegistry::deregister_scoped`] at
    /// [`McpScope::fleet`] — see this module's own doc for why. Note that
    /// this tombstones rather than truly erases the row (same as
    /// `deregister_scoped`); since the fleet scope has no parent to fall
    /// through to, a tombstoned fleet row is indistinguishable from an
    /// absent one through every read method on this type.
    ///
    /// The [`DeregisterOutcome`] is discarded, matching this method's
    /// original no-return-value contract; use
    /// [`McpRegistry::deregister_scoped`] directly when the caller needs to
    /// tell "nothing was registered" apart from "the store write failed".
    pub async fn deregister(&self, name: &str) {
        let _ = self.deregister_scoped(&McpScope::fleet(), name).await;
    }

    /// Remove a scoped registration by turning it into a tombstone
    /// (`Visibility::Shadowed`) rather than deleting the row outright. This
    /// is the isolation-critical difference from [`McpRegistry::deregister`]:
    /// a tenant or workspace that deregisters its own entry must not
    /// silently fall back to a differently credentialed parent scope's
    /// registration of the same name — falling through to the parent is
    /// exactly what hiding that registration was meant to prevent.
    ///
    /// This is a **one-way** change: the tombstone persists and blocks
    /// inheritance permanently. `register_scoped(.., Visibility::Visible)`
    /// replaces the tombstone with a fresh entry of your own, but there is
    /// no operation that removes the tombstone and restores inheritance
    /// from the parent scope.
    ///
    /// Returns which of the three things happened — see
    /// [`DeregisterOutcome`]. The distinction matters to any caller that
    /// answers a client: "nothing was registered at your scope" and "the
    /// durable write failed" are the same absence of a tombstone in memory
    /// but opposite answers to give a caller, and only this method can tell
    /// them apart. A caller re-deriving the outcome from a `resolve_scoped_at`
    /// before and after cannot: both leave the name still resolving, so a
    /// store outage would be indistinguishable from a name owned by an
    /// ancestor scope.
    ///
    /// [`DeregisterOutcome::NotRegistered`] if there is no existing row at
    /// this exact `(scope, name)` — there is nothing to convert into a
    /// tombstone, and nothing is written. To pre-emptively block
    /// inheritance of a name you never registered yourself (for example, a
    /// fleet seed this scope must never pick up), call
    /// [`McpRegistry::register_scoped`] directly with
    /// `Visibility::Shadowed` instead.
    ///
    /// **Write-through, not write-behind.** When a store is attached (see
    /// [`McpRegistry::with_store`]), the tombstoned row is `upsert`ed to
    /// the store — never `delete`d — *before* memory is updated: a `delete`
    /// would drop the row entirely, and a subsequent `hydrate` (on this
    /// process restarting, or a second replica) would then see no row at
    /// all and fall through to the parent scope, exactly the permanent
    /// block this method exists to prevent. If the store write fails,
    /// memory is left unchanged — the tombstone is not applied, and the
    /// failure is both logged (`tracing::warn!`) and reported as
    /// [`DeregisterOutcome::StoreUnavailable`] — so memory can never run
    /// ahead of the store, and a database outage is distinguishable from
    /// "nothing to deregister" in the return value, not only in the logs.
    ///
    /// **Memory is written by inserting the tombstone value this method just
    /// persisted, not by patching the live entry**, so the two cannot
    /// disagree about any field — see the comment at the insert for the two
    /// failures that patching produced.
    ///
    /// The persisted tombstone's `expires_at` is always `None`, regardless
    /// of whatever `expires_at` the entry being replaced carried — **not**
    /// copied forward the way the entry's `url`/`policy`/`headers`/`source`
    /// are. A tombstone is never read back out by resolution (its only
    /// effect is to make [`McpRegistry::lookup_scope_level`] stop and
    /// return `None` before it ever inspects expiry), so an `expires_at` on
    /// one has no consumer in memory.
    ///
    /// Clearing it here is nonetheless the *primary* guard, not a
    /// redundant one, and it is worth being precise about why. Both expiry
    /// paths downstream — `RegistrationStore::delete_expired` and
    /// [`McpRegistry::hydrate`]'s own filter — do now exempt a row whose
    /// visibility masks its parent scope, `Shadowed` and `Disabled` alike
    /// (see [`Visibility::is_expiry_exempt`] and each method's doc). They
    /// did not when this guard was written, and the ordering still matters:
    /// clearing `expires_at` at the one place a tombstone is created from a
    /// live entry keeps the failure unreachable even for a store this
    /// process shares with a replica running an older build, whose sweep
    /// would delete the row and leave a restart falling through to a
    /// differently-credentialed parent scope — silently undoing the very
    /// isolation this method exists to guarantee.
    pub async fn deregister_scoped(&self, scope: &McpScope, name: &str) -> DeregisterOutcome {
        let key = scope_key(scope, name);
        let existing = self
            .servers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .cloned();

        match existing {
            None => DeregisterOutcome::NotRegistered,
            Some(entry) => {
                let tombstone = ScopedRegistration {
                    scope: scope.clone(),
                    name: name.to_string(),
                    url: entry.upstream.url,
                    policy: entry.upstream.policy,
                    // Carried forward with `url`, `policy` and `headers`,
                    // and for the same reason: this tombstone *is* the row
                    // a later reader sees, and `hydrate` loads it as the
                    // truth after a restart. Resetting the flag here would
                    // describe a server the tenant never registered.
                    read_only: entry.upstream.read_only,
                    headers: entry.upstream.headers,
                    visibility: Visibility::Shadowed,
                    source: entry.upstream.source,
                    // Never carried forward from `entry` — see the doc above.
                    expires_at: None,
                };
                let persisted = match &self.store {
                    Some(store) => match store.upsert(&tombstone).await {
                        Ok(()) => true,
                        Err(error) => {
                            tracing::warn!(
                                ?scope,
                                %name,
                                %error,
                                "registration store tombstone write failed; deregistration not applied"
                            );
                            false
                        }
                    },
                    None => true,
                };
                match persisted {
                    true => {
                        // Stamped like any other local write, so a re-sync
                        // whose read predates this tombstone cannot
                        // un-mask it — the one direction of rollback that
                        // would re-expose a parent scope's upstream.
                        let stamp = self.next_local_write();
                        // **An insert of the value just persisted, not an
                        // `and_modify` of the live entry**, so memory holds
                        // byte for byte what the store holds. Two things go
                        // wrong when only `visibility` and the stamp are
                        // touched:
                        //
                        // - `expires_at` keeps whatever the replaced entry
                        //   carried, while the store holds `None`. The two
                        //   then disagree about the field this surface made
                        //   load-bearing: `mcp_self_service`'s
                        //   `serves_or_masks` reads it, so a
                        //   `PUT {"enabled": true}` after the lease elapses
                        //   answers `409` on this replica and `204` on every
                        //   other, and inside the window it persists a TTL
                        //   the tenant never asked for onto a resurrected
                        //   row.
                        // - The read lock above is released before the store
                        //   `upsert` is awaited, so a concurrent lazy prune
                        //   (`lookup_scope_level`, which takes the write
                        //   lock and removes an expired entry) can leave an
                        //   `and_modify` matching nothing at all: the caller
                        //   is told `204 Tombstoned`, the store holds the
                        //   mask, and memory holds no row until restart —
                        //   which is the un-masking this method exists to
                        //   prevent. An insert cannot miss.
                        let (key, entry) = entry_from(tombstone, stamp);
                        self.servers
                            .write()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(key, entry);
                        DeregisterOutcome::Tombstoned
                    }
                    false => DeregisterOutcome::StoreUnavailable,
                }
            }
        }
    }

    /// Resolve the URL for the fleet-scoped `name` if present and unexpired.
    /// An expired entry is lazily dropped from the registry.
    pub fn resolve(&self, name: &str) -> Option<String> {
        self.resolve_at(name, Utc::now())
    }

    /// Test seam: resolve as of `now` instead of `Utc::now()`.
    pub fn resolve_at(&self, name: &str, now: DateTime<Utc>) -> Option<String> {
        self.get_at(name, now).map(|entry| entry.url)
    }

    /// Look up the full [`RegisteredUpstream`] entry for the fleet-scoped
    /// `name` if present and unexpired. Expired entries are lazily dropped.
    pub fn get(&self, name: &str) -> Option<RegisteredUpstream> {
        self.get_at(name, Utc::now())
    }

    /// Test seam: get as of `now` instead of `Utc::now()`.
    pub fn get_at(&self, name: &str, now: DateTime<Utc>) -> Option<RegisteredUpstream> {
        self.resolve_scoped_at(&McpScope::fleet(), name, now)
    }

    /// List all unexpired fleet-scoped [`RegisteredUpstream`] entries sorted
    /// by `name`. Expired entries are lazily dropped.
    pub fn list(&self) -> Vec<RegisteredUpstream> {
        self.list_at(Utc::now())
    }

    /// Test seam: list as of `now` instead of `Utc::now()`.
    pub fn list_at(&self, now: DateTime<Utc>) -> Vec<RegisteredUpstream> {
        self.list_scoped_at(&McpScope::fleet(), now)
    }

    /// Resolve `name` for `scope` as of `now`, walking the ancestor chain
    /// most-specific first (workspace → tenant → fleet). The first entry
    /// found at any level terminates the walk: an entry that masks its
    /// parent scope (a `Visibility::Shadowed` tombstone or a
    /// `Visibility::Disabled` pause) terminates it with `None` rather than
    /// continuing on to the parent scope. Returns `None` immediately,
    /// without walking anything, when `scope` itself is invalid.
    ///
    /// Discards which level of the chain actually matched; use
    /// [`McpRegistry::resolve_scoped_detailed_at`] when the caller has to
    /// treat its own registration differently from one it merely inherits.
    pub fn resolve_scoped_at(
        &self,
        scope: &McpScope,
        name: &str,
        now: DateTime<Utc>,
    ) -> Option<RegisteredUpstream> {
        self.resolve_scoped_detailed_at(scope, name, now)
            .map(|resolved| resolved.upstream)
    }

    /// Like [`McpRegistry::resolve_scoped_at`], but also reports **which
    /// scope in the ancestor chain the entry was found at**
    /// ([`ResolvedRegistration::origin`]).
    ///
    /// The walk already knows this — it is the level it stopped at — so
    /// reporting it here costs nothing, whereas a caller re-deriving it
    /// afterwards cannot: a second lookup at a single level is not
    /// expressible through this type's public API, and one that compared
    /// resolved URLs instead would be wrong the moment two scopes register
    /// the same upstream. This mirrors
    /// [`McpRegistry::deregister_scoped`]'s [`DeregisterOutcome`]: the one
    /// place that knows what happened is the one place that should say so.
    ///
    /// Callers that answer a tenant need this because "a row at my own
    /// scope" and "a row I inherit from an ancestor" carry different
    /// disclosure rules — a tenant's own registration is its own business,
    /// while a fleet seed's upstream URL is operator-private. Comparing
    /// `origin` against the caller's own scope is the supported way to tell
    /// them apart.
    pub fn resolve_scoped_detailed_at(
        &self,
        scope: &McpScope,
        name: &str,
        now: DateTime<Utc>,
    ) -> Option<ResolvedRegistration> {
        let chain = ancestor_chain(scope)?;
        chain
            .iter()
            .find_map(|level| {
                self.lookup_scope_level(level, name, now)
                    .map(|found| found.map(|upstream| (level.clone(), upstream)))
            })
            .flatten()
            .map(|(origin, upstream)| ResolvedRegistration { origin, upstream })
    }

    /// List the resolved set of upstreams visible to `scope` as of `now`:
    /// every distinct name registered anywhere in `scope`'s ancestor chain,
    /// each resolved via [`McpRegistry::resolve_scoped_at`] so the most
    /// specific, non-tombstoned entry wins and no name appears twice.
    /// Sorted by name. Returns an empty list when `scope` itself is invalid.
    pub fn list_scoped_at(&self, scope: &McpScope, now: DateTime<Utc>) -> Vec<RegisteredUpstream> {
        let Some(chain) = ancestor_chain(scope) else {
            return Vec::new();
        };
        let candidate_names: HashSet<String> = {
            let guard = self.servers.read().unwrap_or_else(PoisonError::into_inner);
            guard
                .keys()
                .filter(|(tenant, workspace, _)| {
                    chain
                        .iter()
                        .any(|level| &level.tenant == tenant && &level.workspace == workspace)
                })
                .map(|(_, _, name)| name.clone())
                .collect()
        };
        let mut resolved: Vec<RegisteredUpstream> = candidate_names
            .iter()
            .filter_map(|candidate| self.resolve_scoped_at(scope, candidate, now))
            .collect();
        resolved.sort_by(|a, b| a.name.cmp(&b.name));
        resolved
    }

    /// The row registered at **exactly** `scope` as of `now`, masking rows
    /// included — the read a caller needs before *rewriting* a row it owns,
    /// as opposed to resolving one it may merely inherit.
    ///
    /// Two differences from [`McpRegistry::resolve_scoped_detailed_at`], and
    /// both are the reason this exists rather than that being reused:
    ///
    /// - **No ancestor-chain walk.** Resolution answers "what would this
    ///   scope dial", which may be an ancestor's row. A caller asking what
    ///   it owns must never be handed its parent's registration, or an
    ///   update of an inherited fleet seed would silently create a tenant
    ///   row (or, worse, be allowed to rewrite the operator's).
    /// - **Masking rows are returned, not hidden.** `Shadowed` and
    ///   `Disabled` both terminate resolution with `None`
    ///   ([`Visibility::masks_parent_scope`]), so a *paused* row is
    ///   invisible to every resolving read by design. It is exactly the row
    ///   a credential rotation on a paused integration has to find, and its
    ///   `visibility` is exactly what such an update must carry forward.
    ///
    /// Expiry is applied as [`McpRegistry::lookup_scope_level`] applies it,
    /// masking check first: a masking row is returned whatever its
    /// `expires_at` (nothing reads a mask's expiry — see
    /// [`Visibility::is_expiry_exempt`]), while an expired `Visible` row is
    /// reported absent, so this agrees with what a resolving read of the
    /// same name would conclude. Unlike `lookup_scope_level` it takes only a
    /// read lock and prunes nothing: a read that answers a question must not
    /// also mutate the map.
    ///
    /// **This reads memory, not the store** — the same source of truth
    /// resolution uses, so a read-then-write through this method cannot
    /// disagree with what a later resolve does in this process. It can be
    /// stale with respect to another replica, which makes any such sequence
    /// last-writer-wins; that is the documented behaviour of this whole
    /// surface (`register_scoped` is an upsert) and not something a caller
    /// should try to repair with optimistic concurrency.
    pub fn registration_at_scope(
        &self,
        scope: &McpScope,
        name: &str,
        now: DateTime<Utc>,
    ) -> Option<ScopedRegistration> {
        self.servers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&scope_key(scope, name))
            .filter(|entry| {
                entry.visibility.masks_parent_scope() || !is_expired(&entry.upstream, now)
            })
            .map(|entry| ScopedRegistration {
                scope: scope.clone(),
                name: name.to_string(),
                url: entry.upstream.url.clone(),
                policy: entry.upstream.policy.clone(),
                read_only: entry.upstream.read_only,
                headers: entry.upstream.headers.clone(),
                visibility: entry.visibility.clone(),
                source: entry.upstream.source,
                expires_at: entry.upstream.expires_at,
            })
    }

    /// Look up `name` at exactly one scope level (no chain-walking). Returns
    /// `None` when absent at this level (the walk should continue to the
    /// parent), `Some(None)` when the entry here masks its parent scope — a
    /// `Visibility::Shadowed` tombstone or a `Visibility::Disabled` pause,
    /// exactly the set [`Visibility::masks_parent_scope`] names — so the
    /// walk must stop, resolving to nothing, and `Some(Some(upstream))`
    /// when a live, visible, unexpired entry is found. A visible entry that
    /// has expired is lazily dropped and treated as absent.
    ///
    /// The masking check runs **before** the expiry check: a masking row's
    /// own `expires_at` (inherited from the registration it replaced or
    /// paused, or set directly via `register_scoped`) must never cause it to
    /// be lazily pruned and the walk to fall through to the parent scope. A
    /// mask that could expire would let a tenant's deregistered or paused,
    /// TTL'd entry silently unmask a differently-credentialed fleet
    /// registration once its clock ran out — exactly the failure this
    /// resolver exists to prevent, and the sharper of the two for a paused
    /// row, since the tenant has been told that server is off.
    fn lookup_scope_level(
        &self,
        level: &McpScope,
        name: &str,
        now: DateTime<Utc>,
    ) -> Option<Option<RegisteredUpstream>> {
        let key = scope_key(level, name);
        let mut guard = self.servers.write().unwrap_or_else(PoisonError::into_inner);
        match guard.get(&key) {
            Some(entry) if entry.visibility.masks_parent_scope() => Some(None),
            Some(entry) if is_expired(&entry.upstream, now) => {
                guard.remove(&key);
                None
            }
            Some(entry) => Some(Some(entry.upstream.clone())),
            None => None,
        }
    }
}

impl Default for McpRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// `now + ttl`, clamped to the latest instant a registration store can
/// represent.
///
/// The clamp is load-bearing, not defensive tidying. `ttl` comes from a
/// caller-supplied `ttl_seconds: u64` with no upper bound, and for a TTL
/// of roughly 2.5e11 seconds or more `checked_add_signed` happily succeeds
/// with a year above 9999 — which a durable store then writes as a
/// `+`-prefixed, variable-width RFC3339 string that its own reader rejects,
/// stopping every replica from booting and, until then, being swept as
/// already-expired by a text comparison in which `'+'` sorts below every
/// digit. See [`synapse_registration_store::clamp_expiry`] for the whole
/// chain and for why an absurd TTL is clamped to "effectively never" rather
/// than rejected.
///
/// A `ttl` that overflows `chrono::Duration` itself (beyond roughly 8.3e12
/// seconds) still yields `None` — no expiry — which is the same
/// "effectively never" answer by a different route.
fn expiry_from_ttl(ttl: Option<Duration>) -> Option<DateTime<Utc>> {
    ttl.and_then(|d| {
        chrono::Duration::from_std(d)
            .ok()
            .and_then(|cd| Utc::now().checked_add_signed(cd))
            .map(synapse_registration_store::clamp_expiry)
    })
}

/// The fleet-scoped [`ScopedRegistration`] a legacy [`McpRegistration`]
/// denotes. Shared by [`McpRegistry::register_with_options`] and its
/// `_detailed` sibling so the two cannot drift in what they build.
fn fleet_registration(reg: McpRegistration) -> ScopedRegistration {
    ScopedRegistration {
        scope: McpScope::fleet(),
        name: reg.name,
        url: reg.url,
        policy: reg.policy,
        // Always `false`, and deliberately not configurable. [`McpRegistration`]
        // is the operator-facing shape — the declarative `config/mcp.toml`
        // seed, the k8s CRD overlay and the admin register route all build
        // one — and giving it a `read_only` would mean changing the seed
        // TOML schema, the CRD and two documentation surfaces as well. That
        // was scoped out rather than overlooked, and the consequence is
        // documented: a caller that dials only `read_only` servers on a
        // read-only turn reaches no fleet-seeded server at all. `false`
        // reproduces the behaviour in force before this field existed.
        read_only: false,
        headers: reg.headers,
        visibility: Visibility::Visible,
        source: RegistrationSource::Runtime,
        expires_at: expiry_from_ttl(reg.ttl),
    }
}

/// The one expiry boundary (`now >= expires_at`) [`is_expired`] and
/// [`is_registration_expired`] both defer to, so the two can never drift
/// apart — `hydrate`'s skip-if-expired check and `lookup_scope_level`'s
/// lazy-prune check must agree on exactly the same boundary, or a row
/// hydrate kept could be one a live lookup would have pruned, or vice versa.
fn is_expiry_past(expires_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    expires_at.is_some_and(|e| now >= e)
}

fn is_expired(entry: &RegisteredUpstream, now: DateTime<Utc>) -> bool {
    is_expiry_past(entry.expires_at, now)
}

/// Whether `reg`'s lease has elapsed as of `now`, on the **one** boundary
/// (`now >= expires_at`) every expiry decision in this crate shares — used
/// by [`McpRegistry::hydrate`] to skip a persisted row that is already past
/// its expiry rather than loading it only to re-expire it immediately.
///
/// `pub` because a caller that writes a row has to be able to ask the same
/// question the resolver will ask of it. The tenant-facing update route
/// needs exactly this: an `enabled: true` on a row whose lease elapsed
/// while it was paused would write a `Visible` row that neither serves (the
/// resolver prunes it) nor masks (it is not a masking visibility), and
/// resolution would walk straight past it to a differently-credentialed
/// parent scope. Answering that with a second, locally-written `now >=
/// expires_at` in the gateway would be a copy of this boundary that could
/// drift from it, which is the thing [`is_expiry_past`]'s own doc exists to
/// prevent.
pub fn is_registration_expired(reg: &ScopedRegistration, now: DateTime<Utc>) -> bool {
    is_expiry_past(reg.expires_at, now)
}

/// Whether a row read back out of the store is still current as of `now`
/// and so belongs in the in-memory map — the single predicate
/// [`McpRegistry::hydrate`] and [`McpRegistry::resync`] share.
///
/// A masking row is current **whatever its `expires_at`**. That exemption
/// is [`Visibility::is_expiry_exempt`]'s, deliberately called rather than
/// re-spelled as a `matches!` on the masking variants: five readers across
/// three crates share that one definition precisely so a sixth cannot
/// narrow it by accident, and a mask dropped for being expired is not a
/// stale row tidied up — it is a mask removed, after which the scope
/// resolves at its parent's differently-credentialed upstream while the
/// tenant believes the server is paused or gone.
///
/// Extracted when `resync` became the second caller: two copies of this
/// disjunction, one per read path, is exactly how that exemption would
/// come back half-present.
fn is_current_as_of(reg: &ScopedRegistration, now: DateTime<Utc>) -> bool {
    reg.visibility.is_expiry_exempt() || !is_registration_expired(reg, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `register_scoped_detailed` reports [`RegisterOutcome::Invalid`] for an
    /// input the registration itself rejects, and persists nothing.
    ///
    /// This arm is unreachable from the two routes that map it — both
    /// validate `name`/`url`/`headers` with these same functions before
    /// calling, so a bad payload never gets this far — which is exactly why
    /// it had no assertion anywhere and appeared only inside two `match`
    /// arms. The method is public API returning an exhaustively-matchable
    /// enum, though, so a direct caller can reach it, and the variant's
    /// meaning is a promise to that caller rather than to the handlers. A
    /// name with spaces fails `is_valid_server_name`, which permits only
    /// ASCII alphanumerics, `.`, `_` and `-`.
    #[tokio::test]
    async fn register_scoped_detailed_reports_invalid_for_a_rejected_name() {
        let registry = McpRegistry::new();
        let scope = McpScope::tenant("acme");

        let outcome = registry
            .register_scoped_detailed(ScopedRegistration {
                scope: scope.clone(),
                name: "not a valid name".to_string(),
                url: "https://crm.acme.internal/mcp".to_string(),
                policy: None,
                read_only: false,
                headers: HashMap::new(),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: None,
            })
            .await;

        assert_eq!(
            outcome,
            RegisterOutcome::Invalid,
            "a name the registry's own validator rejects must report Invalid, never \
             StoreUnavailable — a storeless registry has no store to be unavailable"
        );
        assert!(
            registry
                .resolve_scoped_at(&scope, "not a valid name", Utc::now())
                .is_none(),
            "a rejected registration must not have been applied to memory either"
        );
    }

    #[tokio::test]
    async fn register_then_resolve_returns_url() {
        let r = McpRegistry::new();
        r.register("alpha".to_string(), "http://alpha.local".to_string(), None)
            .await;
        assert_eq!(r.resolve("alpha"), Some("http://alpha.local".to_string()));
    }

    #[tokio::test]
    async fn re_register_same_name_replaces_url_hot_swap() {
        let r = McpRegistry::new();
        r.register("alpha".to_string(), "http://old.local".to_string(), None)
            .await;
        r.register("alpha".to_string(), "http://new.local".to_string(), None)
            .await;
        assert_eq!(r.resolve("alpha"), Some("http://new.local".to_string()));
        // still only one entry under the name — hot-swap, not a duplicate.
        assert_eq!(r.servers.read().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn deregister_then_resolve_returns_none() {
        let r = McpRegistry::new();
        r.register("alpha".to_string(), "http://alpha.local".to_string(), None)
            .await;
        r.deregister("alpha").await;
        assert_eq!(r.resolve("alpha"), None);
    }

    #[tokio::test]
    async fn resolve_unknown_name_returns_none() {
        let r = McpRegistry::new();
        assert_eq!(r.resolve("missing"), None);
    }

    #[tokio::test]
    async fn ttl_expiry_via_resolve_at() {
        let r = McpRegistry::new();
        let now = Utc::now();
        r.register(
            "alpha".to_string(),
            "http://alpha.local".to_string(),
            Some(Duration::from_secs(10)),
        )
        .await;

        // Before expiry: resolves.
        assert_eq!(
            r.resolve_at("alpha", now + chrono::Duration::seconds(5)),
            Some("http://alpha.local".to_string())
        );

        // After expiry: None, and the entry is dropped from the map.
        assert_eq!(
            r.resolve_at("alpha", now + chrono::Duration::seconds(20)),
            None
        );
        assert!(!r
            .servers
            .read()
            .unwrap()
            .contains_key(&scope_key(&McpScope::fleet(), "alpha")));
    }

    #[tokio::test]
    async fn server_name_validation_accepts_safe_names_and_rejects_unsafe() {
        for good in ["github", "erp_v1.prod-2", "a", &"x".repeat(128)] {
            assert!(
                is_valid_server_name(good),
                "expected valid server name {good:?}"
            );
        }
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "../secret",
            "a?b",
            "a#b",
            "a b",
            "a:b",
            &"x".repeat(129),
        ] {
            assert!(
                !is_valid_server_name(bad),
                "expected invalid server name {bad:?}"
            );
        }
    }

    #[tokio::test]
    async fn validate_upstream_url_accepts_http_https_with_paths_and_queries() {
        assert_eq!(
            validate_upstream_url("  https://mcp.github.internal/mcp?version=1  ").unwrap(),
            "https://mcp.github.internal/mcp?version=1"
        );
        assert_eq!(
            validate_upstream_url("http://127.0.0.1:8080/mcp").unwrap(),
            "http://127.0.0.1:8080/mcp"
        );
        assert_eq!(
            validate_upstream_url("http://x.local").unwrap(),
            "http://x.local"
        );
        assert_eq!(
            validate_upstream_url("HTTPS://mcp.github.internal/mcp").unwrap(),
            "https://mcp.github.internal/mcp"
        );

        for bad in [
            "",
            "   ",
            "ftp://mcp.internal/mcp",
            "ws://mcp.internal/mcp",
            "http://",
            "https:///mcp",
            "http://user:pass@mcp.internal/mcp",
            "http://user@mcp.internal/mcp",
            "http://@mcp.internal/mcp",
            "http://mcp.internal/mcp#frag",
            "http://mcp.internal/mcp#",
            "http://mcp.internal\\evil",
            "http://mcp.internal/mcp with spaces",
            "http://mcp.internal/\r\n",
        ] {
            assert!(
                validate_upstream_url(bad).is_err(),
                "expected invalid upstream url {bad:?}"
            );
        }
    }

    #[tokio::test]
    async fn validate_outbound_headers_checks_names_and_values() {
        let valid = HashMap::from([
            (
                "Authorization".to_string(),
                "Bearer secret-token-123".to_string(),
            ),
            ("x-api-key".to_string(), "k_live_abc".to_string()),
        ]);
        assert!(validate_outbound_headers(&valid).is_ok());

        let bad_name = HashMap::from([("bad header name".to_string(), "val".to_string())]);
        assert!(validate_outbound_headers(&bad_name).is_err());

        let empty_name = HashMap::from([("".to_string(), "val".to_string())]);
        assert!(validate_outbound_headers(&empty_name).is_err());

        let crlf_val = HashMap::from([(
            "Authorization".to_string(),
            "Bearer secret\r\nx-injected: 1".to_string(),
        )]);
        let err = validate_outbound_headers(&crlf_val).unwrap_err();
        assert!(
            !err.to_string().contains("secret"),
            "error message must not leak raw header value: {err}"
        );
    }

    #[tokio::test]
    async fn register_with_options_normalizes_policy_redacts_debug_and_supports_get_and_list() {
        let r = McpRegistry::new();
        let now = Utc::now();

        assert!(
            !r.register_with_options(McpRegistration {
                name: "../bad".to_string(),
                url: "http://bad.local/mcp".to_string(),
                ttl: None,
                policy: None,
                headers: HashMap::new(),
            })
            .await
        );

        let secret = "super-secret-erp-bearer-token";
        let reg = McpRegistration {
            name: "zeta".to_string(),
            url: "https://zeta.internal/mcp".to_string(),
            ttl: Some(Duration::from_secs(10)),
            policy: Some("  strict-tools  ".to_string()),
            headers: HashMap::from([("Authorization".to_string(), format!("Bearer {secret}"))]),
        };
        let reg_debug = format!("{reg:?}");
        assert!(!reg_debug.contains(secret));
        assert!(reg_debug.contains("[REDACTED]"));

        assert!(r.register_with_options(reg).await);
        assert!(
            r.register_with_options(McpRegistration {
                name: "alpha".to_string(),
                url: "https://alpha.internal/mcp".to_string(),
                ttl: None,
                policy: Some("   \t  ".to_string()),
                headers: HashMap::new(),
            })
            .await
        );

        let zeta = r
            .get_at("zeta", now + chrono::Duration::seconds(5))
            .unwrap();
        assert_eq!(zeta.url, "https://zeta.internal/mcp");
        assert_eq!(zeta.policy.as_deref(), Some("strict-tools"));
        assert_eq!(
            zeta.headers.get("Authorization").map(String::as_str),
            Some("Bearer super-secret-erp-bearer-token")
        );
        let upstream_debug = format!("{zeta:?}");
        assert!(!upstream_debug.contains(secret));
        assert!(upstream_debug.contains("[REDACTED]"));

        let alpha = r.get("alpha").unwrap();
        assert_eq!(alpha.policy, None);

        // Deterministic sorted ordering by name ("alpha" before "zeta").
        let listed = r.list_at(now + chrono::Duration::seconds(5));
        assert_eq!(
            listed.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            vec!["alpha", "zeta"]
        );

        // Hot-swap replaces existing registration.
        assert!(
            r.register_with_options(McpRegistration {
                name: "alpha".to_string(),
                url: "https://alpha-v2.internal/mcp".to_string(),
                ttl: None,
                policy: Some("audit-only".to_string()),
                headers: HashMap::new(),
            })
            .await
        );
        assert_eq!(r.get("alpha").unwrap().url, "https://alpha-v2.internal/mcp");
        assert_eq!(
            r.get("alpha").and_then(|e| e.policy),
            Some("audit-only".to_string())
        );

        // Expiry drops "zeta" via list_at / get_at while keeping "alpha".
        let after_expiry = r.list_at(now + chrono::Duration::seconds(20));
        assert_eq!(
            after_expiry
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha"]
        );
        assert!(r
            .get_at("zeta", now + chrono::Duration::seconds(20))
            .is_none());
    }

    #[tokio::test]
    async fn register_with_options_rejects_bad_url_or_headers_and_handles_max_ttl_without_panic() {
        let r = McpRegistry::new();

        // Invalid URL is rejected without inserting.
        assert!(
            !r.register_with_options(McpRegistration {
                name: "bad-url".to_string(),
                url: "ftp://bad.local/mcp".to_string(),
                ttl: None,
                policy: None,
                headers: HashMap::new(),
            })
            .await
        );

        // Invalid outbound header is rejected without inserting.
        assert!(
            !r.register_with_options(McpRegistration {
                name: "bad-hdr".to_string(),
                url: "https://good.local/mcp".to_string(),
                ttl: None,
                policy: None,
                headers: HashMap::from([(
                    "Authorization".to_string(),
                    "Bearer bad\r\ninjected: 1".to_string(),
                )]),
            })
            .await
        );
        assert!(r.list().is_empty());

        // Huge TTL saturates safely to no-expiry without panicking, and URL is normalized.
        assert!(
            r.register_with_options(McpRegistration {
                name: "max-ttl".to_string(),
                url: "  HTTPS://good.local/mcp  ".to_string(),
                ttl: Some(Duration::from_secs(u64::MAX)),
                policy: None,
                headers: HashMap::new(),
            })
            .await
        );
        let entry = r.get("max-ttl").unwrap();
        assert_eq!(entry.url, "https://good.local/mcp");
    }

    #[tokio::test]
    async fn reconcile_declarative_preserves_runtime_replaces_declared_and_prunes_stale() {
        let r = McpRegistry::new();
        r.register(
            "runtime-keep".into(),
            "http://runtime.local/mcp".into(),
            None,
        )
        .await;
        r.register(
            "shared-srv".into(),
            "http://runtime-old.local/mcp".into(),
            None,
        )
        .await;
        assert_eq!(
            r.get("runtime-keep").unwrap().source,
            RegistrationSource::Runtime
        );

        r.reconcile_declarative(vec![
            McpRegistration {
                name: "shared-srv".into(),
                url: "https://decl-v1.local/mcp".into(),
                ttl: None,
                policy: Some("  strict  ".into()),
                headers: HashMap::new(),
            },
            McpRegistration {
                name: "decl-erp".into(),
                url: "https://erp-v1.local/mcp".into(),
                ttl: None,
                policy: None,
                headers: HashMap::new(),
            },
            McpRegistration {
                name: "../invalid".into(),
                url: "https://bad.local/mcp".into(),
                ttl: None,
                policy: None,
                headers: HashMap::new(),
            },
        ]);

        let rt = r.get("runtime-keep").unwrap();
        assert_eq!(rt.source, RegistrationSource::Runtime);
        assert_eq!(rt.url, "http://runtime.local/mcp");

        let shared = r.get("shared-srv").unwrap();
        assert_eq!(shared.source, RegistrationSource::Declarative);
        assert_eq!(shared.url, "https://decl-v1.local/mcp");
        assert_eq!(shared.policy.as_deref(), Some("strict"));
        assert!(r.get("../invalid").is_none());

        // Second reconcile removes `shared-srv` (was Declarative), updates `decl-erp`,
        // and leaves `runtime-keep` untouched.
        r.reconcile_declarative(vec![McpRegistration {
            name: "decl-erp".into(),
            url: "https://erp-v2.local/mcp".into(),
            ttl: None,
            policy: None,
            headers: HashMap::new(),
        }]);

        assert!(r.get("shared-srv").is_none());
        assert_eq!(r.get("decl-erp").unwrap().url, "https://erp-v2.local/mcp");
        assert_eq!(
            r.get("runtime-keep").unwrap().url,
            "http://runtime.local/mcp"
        );
    }

    #[tokio::test]
    async fn a_ttl_is_honoured_from_a_wall_clock_instant_not_a_process_instant() {
        let r = McpRegistry::new();

        // Register with 60s TTL
        r.register(
            "test-server".to_string(),
            "http://test.local".to_string(),
            Some(Duration::from_secs(60)),
        )
        .await;

        // Capture the actual expiry time from the registered entry
        let entry = r.get("test-server").unwrap();
        let expiry = entry.expires_at.unwrap();

        // Before expiry boundary: entry is present
        let entry_before = r.get_at("test-server", expiry - chrono::Duration::seconds(1));
        assert!(entry_before.is_some());
        assert_eq!(entry_before.unwrap().url, "http://test.local");

        // At exact expiry boundary: entry is expired (>= comparison)
        let entry_at_boundary = r.get_at("test-server", expiry);
        assert!(entry_at_boundary.is_none());

        // After expiry: entry is expired
        let entry_after = r.get_at("test-server", expiry + chrono::Duration::seconds(1));
        assert!(entry_after.is_none());
    }

    #[tokio::test]
    async fn huge_ttl_in_problematic_range_does_not_panic_and_disables_expiry() {
        let r = McpRegistry::new();

        // 9e12 seconds (~285k years) is in the range where chrono::Duration::from_std
        // succeeds but checked_add_signed can overflow if unchecked `+` is used.
        // With checked_add_signed, overflow saturates to None (no expiry).
        let huge_ttl = Duration::from_secs(9_000_000_000_000u64);

        // This should not panic.
        let success = r
            .register_with_options(McpRegistration {
                name: "huge-ttl-server".to_string(),
                url: "https://huge.local/mcp".to_string(),
                ttl: Some(huge_ttl),
                policy: None,
                headers: HashMap::new(),
            })
            .await;
        assert!(success);

        // Entry exists and has no expiry (overflow was caught and resulted in no-expiry).
        let entry = r.get("huge-ttl-server").unwrap();
        assert_eq!(entry.url, "https://huge.local/mcp");
        assert!(entry.expires_at.is_none());
    }

    /// Build a `ScopedRegistration` with sane defaults for the scoped-registry tests below.
    fn scoped(
        scope: McpScope,
        name: &str,
        url: &str,
        visibility: Visibility,
    ) -> ScopedRegistration {
        ScopedRegistration {
            scope,
            name: name.to_string(),
            url: url.to_string(),
            policy: None,
            read_only: false,
            headers: HashMap::new(),
            visibility,
            source: RegistrationSource::Runtime,
            expires_at: None,
        }
    }

    #[tokio::test]
    async fn a_workspace_registration_shadows_a_tenant_one_of_the_same_name() {
        let r = McpRegistry::new();
        let now = Utc::now();
        assert!(
            r.register_scoped(scoped(
                McpScope::tenant("acme"),
                "github",
                "https://tenant.internal/mcp",
                Visibility::Visible,
            ))
            .await
        );
        assert!(
            r.register_scoped(scoped(
                McpScope::workspace("acme", "finance"),
                "github",
                "https://workspace.internal/mcp",
                Visibility::Visible,
            ))
            .await
        );

        let resolved = r
            .resolve_scoped_at(&McpScope::workspace("acme", "finance"), "github", now)
            .unwrap();
        assert_eq!(resolved.url, "https://workspace.internal/mcp");
    }

    #[tokio::test]
    async fn a_tenant_registration_shadows_a_fleet_seed_of_the_same_name() {
        let r = McpRegistry::new();
        let now = Utc::now();
        r.register(
            "github".to_string(),
            "https://fleet.internal/mcp".to_string(),
            None,
        )
        .await;
        assert!(
            r.register_scoped(scoped(
                McpScope::tenant("acme"),
                "github",
                "https://tenant.internal/mcp",
                Visibility::Visible,
            ))
            .await
        );

        let resolved = r
            .resolve_scoped_at(&McpScope::tenant("acme"), "github", now)
            .unwrap();
        assert_eq!(resolved.url, "https://tenant.internal/mcp");
    }

    #[tokio::test]
    async fn a_tenant_never_resolves_another_tenants_registration() {
        let r = McpRegistry::new();
        let now = Utc::now();
        assert!(
            r.register_scoped(scoped(
                McpScope::tenant("a"),
                "github",
                "https://tenant-a.internal/mcp",
                Visibility::Visible,
            ))
            .await
        );

        // Positive control: tenant "a" resolves its own registration. Without
        // this, the negative assertion below would also pass if
        // `register_scoped` had stored nothing, or tenant-scope reads were
        // unwired entirely.
        assert_eq!(
            r.resolve_scoped_at(&McpScope::tenant("a"), "github", now)
                .unwrap()
                .url,
            "https://tenant-a.internal/mcp"
        );

        assert!(r
            .resolve_scoped_at(&McpScope::tenant("b"), "github", now)
            .is_none());
    }

    #[tokio::test]
    async fn an_explicit_tombstone_blocks_inheritance_rather_than_unmasking_the_parent() {
        let r = McpRegistry::new();
        let now = Utc::now();
        r.register(
            "github".to_string(),
            "https://fleet.internal/mcp".to_string(),
            None,
        )
        .await;
        assert!(
            r.register_scoped(scoped(
                McpScope::tenant("acme"),
                "github",
                "https://ignored.internal/mcp",
                Visibility::Shadowed,
            ))
            .await
        );

        assert!(r
            .resolve_scoped_at(&McpScope::tenant("acme"), "github", now)
            .is_none());
    }

    #[tokio::test]
    async fn deleting_a_scoped_registration_does_not_silently_expose_a_differently_credentialed_parent(
    ) {
        let r = McpRegistry::new();
        let now = Utc::now();
        r.register(
            "github".to_string(),
            "https://fleet.internal/mcp".to_string(),
            None,
        )
        .await;
        assert!(
            r.register_scoped(scoped(
                McpScope::tenant("acme"),
                "github",
                "https://tenant.internal/mcp",
                Visibility::Visible,
            ))
            .await
        );

        // Sanity: before deregistering, the tenant's own registration resolves.
        assert_eq!(
            r.resolve_scoped_at(&McpScope::tenant("acme"), "github", now)
                .unwrap()
                .url,
            "https://tenant.internal/mcp"
        );

        r.deregister_scoped(&McpScope::tenant("acme"), "github")
            .await;

        // After deregistering, resolution must not fall through to the fleet's
        // differently-credentialed registration of the same name.
        assert!(r
            .resolve_scoped_at(&McpScope::tenant("acme"), "github", now)
            .is_none());
    }

    #[tokio::test]
    async fn list_scoped_returns_only_the_resolved_set_for_that_scope() {
        let r = McpRegistry::new();
        let now = Utc::now();
        r.register(
            "github".to_string(),
            "https://fleet.internal/mcp".to_string(),
            None,
        )
        .await;
        r.register(
            "jira".to_string(),
            "https://fleet-jira.internal/mcp".to_string(),
            None,
        )
        .await;
        assert!(
            r.register_scoped(scoped(
                McpScope::tenant("acme"),
                "github",
                "https://tenant.internal/mcp",
                Visibility::Visible,
            ))
            .await
        );
        assert!(
            r.register_scoped(scoped(
                McpScope::workspace("acme", "finance"),
                "jira",
                "https://workspace.internal/mcp",
                Visibility::Visible,
            ))
            .await
        );
        // A different tenant's registration must never leak into "acme"'s list.
        assert!(
            r.register_scoped(scoped(
                McpScope::tenant("other"),
                "slack",
                "https://other-tenant.internal/mcp",
                Visibility::Visible,
            ))
            .await
        );

        let listed = r.list_scoped_at(&McpScope::workspace("acme", "finance"), now);
        let mut by_name: Vec<(&str, &str)> = listed
            .iter()
            .map(|e| (e.name.as_str(), e.url.as_str()))
            .collect();
        by_name.sort();

        assert_eq!(
            by_name,
            vec![
                ("github", "https://tenant.internal/mcp"),
                ("jira", "https://workspace.internal/mcp"),
            ]
        );
    }

    #[tokio::test]
    async fn a_tombstone_does_not_expire_and_unmask_the_parent() {
        let r = McpRegistry::new();
        let now = Utc::now();
        r.register(
            "github".to_string(),
            "https://fleet.internal/mcp".to_string(),
            None,
        )
        .await;
        // Registered with a TTL — but `deregister_scoped` must persist the
        // tombstone it creates with `expires_at: None` regardless (the
        // CRITICAL fix: a tombstone's `expires_at` has no consumer, and
        // carrying one forward would let `delete_expired`/`hydrate` treat
        // it as cleanup due once it crossed that boundary).
        assert!(
            r.register_scoped(ScopedRegistration {
                scope: McpScope::tenant("acme"),
                name: "github".to_string(),
                url: "https://tenant.internal/mcp".to_string(),
                policy: None,
                read_only: false,
                headers: HashMap::new(),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: Some(now + chrono::Duration::seconds(10)),
            })
            .await
        );

        r.deregister_scoped(&McpScope::tenant("acme"), "github")
            .await;

        // Blocks resolution immediately...
        assert!(r
            .resolve_scoped_at(
                &McpScope::tenant("acme"),
                "github",
                now + chrono::Duration::seconds(5)
            )
            .is_none());

        // ...and keeps blocking it arbitrarily far in the future — there is
        // no TTL left to expire, because `deregister_scoped` never carried
        // one forward onto the tombstone in the first place.
        assert!(r
            .resolve_scoped_at(
                &McpScope::tenant("acme"),
                "github",
                now + chrono::Duration::seconds(20)
            )
            .is_none());
    }

    /// Belt-and-braces half of the CRITICAL fix: even a tombstone that
    /// *does* carry a real, already-past `expires_at` — the shape an older
    /// build (pre-fix) or a third-party caller might still produce, since
    /// `register_scoped` itself stores whatever `expires_at` a `Shadowed`
    /// registration is given, unlike `deregister_scoped` — must still block
    /// inheritance rather than being lazily pruned by
    /// `lookup_scope_level`'s own expiry check, which runs *after* the
    /// `Shadowed` check, not before it.
    #[tokio::test]
    async fn a_tombstone_with_a_real_past_expiry_still_blocks_inheritance() {
        let r = McpRegistry::new();
        let now = Utc::now();
        r.register(
            "github".to_string(),
            "https://fleet.internal/mcp".to_string(),
            None,
        )
        .await;

        assert!(
            r.register_scoped(ScopedRegistration {
                scope: McpScope::tenant("acme"),
                name: "github".to_string(),
                url: String::new(),
                policy: None,
                read_only: false,
                headers: HashMap::new(),
                visibility: Visibility::Shadowed,
                source: RegistrationSource::Runtime,
                expires_at: Some(now - chrono::Duration::seconds(10)),
            })
            .await
        );

        assert!(
            r.resolve_scoped_at(&McpScope::tenant("acme"), "github", now)
                .is_none(),
            "a Shadowed tombstone must block inheritance even once its own \
             (otherwise meaningless) expires_at is already in the past"
        );
    }

    #[tokio::test]
    async fn reconcile_declarative_never_prunes_tenant_or_workspace_scoped_entries() {
        let r = McpRegistry::new();
        let now = Utc::now();
        assert!(
            r.register_scoped(scoped(
                McpScope::tenant("acme"),
                "github",
                "https://tenant.internal/mcp",
                Visibility::Visible,
            ))
            .await
        );
        assert!(
            r.register_scoped(scoped(
                McpScope::workspace("acme", "finance"),
                "jira",
                "https://workspace.internal/mcp",
                Visibility::Visible,
            ))
            .await
        );

        // A fleet-scope reconcile whose desired list omits both names
        // entirely must not prune either the tenant- or workspace-scoped
        // registration: only the fleet scope is reconcile_declarative's
        // domain.
        r.reconcile_declarative(vec![McpRegistration {
            name: "erp".into(),
            url: "https://erp.internal/mcp".into(),
            ttl: None,
            policy: None,
            headers: HashMap::new(),
        }]);

        assert_eq!(
            r.resolve_scoped_at(&McpScope::tenant("acme"), "github", now)
                .unwrap()
                .url,
            "https://tenant.internal/mcp"
        );
        assert_eq!(
            r.resolve_scoped_at(&McpScope::workspace("acme", "finance"), "jira", now)
                .unwrap()
                .url,
            "https://workspace.internal/mcp"
        );
    }

    #[tokio::test]
    async fn an_invalid_scope_is_rejected_at_registration_and_never_resolves_or_lists() {
        let r = McpRegistry::new();
        let now = Utc::now();
        // Constructible only via the public fields, per McpScope's own
        // doc comment and tests in synapse-registration-store.
        let invalid_scope = McpScope {
            tenant: None,
            workspace: Some("finance".to_string()),
        };

        assert!(
            !r.register_scoped(scoped(
                invalid_scope.clone(),
                "github",
                "https://invalid.internal/mcp",
                Visibility::Visible,
            ))
            .await
        );

        assert!(r.resolve_scoped_at(&invalid_scope, "github", now).is_none());
        assert!(r.list_scoped_at(&invalid_scope, now).is_empty());
    }

    #[tokio::test]
    async fn an_empty_string_tenant_or_workspace_is_rejected_at_registration_and_never_resolves_or_lists(
    ) {
        // `register_scoped` guards on `McpScope::validate()`, not the bare
        // `specificity()` check: specificity() alone would report Some(1)
        // for an empty-string tenant (and Some(2) for an empty-string
        // workspace with a present tenant), which looks like a valid
        // scope. Without this guard, an empty `x-synapse-tenant` or
        // `x-synapse-workspace` header — legal HTTP, not filtered on every
        // extraction path — would land here and alias a different, real
        // scope: the fleet scope every tenant resolves through, or a
        // tenant's own scope inherited by every workspace under it. This
        // matters even with a durable `RegistrationStore` wired in
        // write-through (the store's own `validate()` call would catch it
        // first there), because `McpRegistry` also runs storeless, as the
        // standalone loopback router's in-process registry, with nothing
        // else in front of it to reject this.
        let r = McpRegistry::new();
        let now = Utc::now();

        let empty_tenant = McpScope {
            tenant: Some(String::new()),
            workspace: None,
        };
        assert!(
            !r.register_scoped(scoped(
                empty_tenant.clone(),
                "github",
                "https://empty-tenant.internal/mcp",
                Visibility::Visible,
            ))
            .await
        );
        assert!(r.resolve_scoped_at(&empty_tenant, "github", now).is_none());
        assert!(r.list_scoped_at(&empty_tenant, now).is_empty());
        // Must not have landed at the fleet scope every tenant resolves through.
        assert!(r
            .resolve_scoped_at(&McpScope::fleet(), "github", now)
            .is_none());

        let empty_workspace = McpScope {
            tenant: Some("acme".to_string()),
            workspace: Some(String::new()),
        };
        assert!(
            !r.register_scoped(scoped(
                empty_workspace.clone(),
                "github",
                "https://empty-workspace.internal/mcp",
                Visibility::Visible,
            ))
            .await
        );
        assert!(r
            .resolve_scoped_at(&empty_workspace, "github", now)
            .is_none());
        assert!(r.list_scoped_at(&empty_workspace, now).is_empty());
        // Must not have landed at the parent tenant's own scope, inherited
        // by every workspace under it.
        assert!(r
            .resolve_scoped_at(&McpScope::tenant("acme"), "github", now)
            .is_none());
    }

    #[tokio::test]
    async fn a_tombstone_registration_skips_url_and_header_validation() {
        let r = McpRegistry::new();
        let now = Utc::now();

        // A tenant pre-emptively blocking inheritance of a fleet seed it
        // never owned should not have to invent a well-formed URL: the
        // tombstone's url/headers are never read back out by resolution.
        assert!(
            r.register_scoped(ScopedRegistration {
                scope: McpScope::tenant("acme"),
                name: "github".to_string(),
                url: String::new(),
                policy: None,
                read_only: false,
                headers: HashMap::new(),
                visibility: Visibility::Shadowed,
                source: RegistrationSource::Runtime,
                expires_at: None,
            })
            .await
        );

        r.register(
            "github".to_string(),
            "https://fleet.internal/mcp".to_string(),
            None,
        )
        .await;
        assert!(r
            .resolve_scoped_at(&McpScope::tenant("acme"), "github", now)
            .is_none());
    }

    /// A `Visibility::Disabled` row terminates the ancestor walk exactly as a
    /// `Shadowed` tombstone does.
    ///
    /// This is the whole isolation claim of the disabled state. If a disabled
    /// row fell through to the parent scope instead, a tenant that believes
    /// it has paused its own `github` server would silently be routed to the
    /// *operator's* fleet-scoped `github`, with the operator's credentials —
    /// strictly worse than the bug tombstones exist to prevent, because here
    /// the tenant has been told the server is off.
    ///
    /// The negative assertion maps to `url` rather than using `is_none()` so
    /// that a regression reports *which* upstream leaked, not merely that
    /// something resolved.
    #[tokio::test]
    async fn a_disabled_row_blocks_inheritance_rather_than_exposing_the_parent() {
        let r = McpRegistry::new();
        let now = Utc::now();
        r.register(
            "github".to_string(),
            "https://fleet.internal/mcp".to_string(),
            None,
        )
        .await;
        assert!(
            r.register_scoped(scoped(
                McpScope::tenant("acme"),
                "github",
                "https://tenant.internal/mcp",
                Visibility::Disabled,
            ))
            .await
        );

        assert_eq!(
            r.resolve_scoped_at(&McpScope::tenant("acme"), "github", now)
                .map(|upstream| upstream.url),
            None,
            "a Disabled row must terminate the walk at its own scope, not fall through to the \
             fleet's differently-credentialed registration of the same name"
        );

        // Positive control: the mask is scope-local. A second tenant with no
        // row of its own still inherits the fleet seed, so the assertion above
        // is pinning the disabled row's masking and not a registry in which
        // nothing resolves at all.
        assert_eq!(
            r.resolve_scoped_at(&McpScope::tenant("other"), "github", now)
                .expect("a tenant with no row of its own must still inherit the fleet seed")
                .url,
            "https://fleet.internal/mcp"
        );
    }

    /// The `Disabled` check, like the `Shadowed` one, runs **before**
    /// `lookup_scope_level`'s expiry check.
    ///
    /// A disabled row carrying an elapsed `expires_at` is not what the
    /// tenant-facing pause route produces any more — it clears the lease, as
    /// `deregister_scoped` does for a tombstone — but it is still a row this
    /// resolver can be handed: an older build wrote pauses with their
    /// leases intact, and `register_scoped` takes any caller's
    /// `ScopedRegistration` verbatim, as this test does. If the expiry check
    /// ran first, such a row would be lazily pruned and the walk would fall
    /// straight through to the parent: a paused server would quietly
    /// un-pause itself, pointed at someone else's upstream, the moment its
    /// old clock ran out. The ordering is what makes that unreachable
    /// regardless of which writer produced the row.
    #[tokio::test]
    async fn a_disabled_row_with_a_past_expiry_still_blocks_inheritance() {
        let r = McpRegistry::new();
        let now = Utc::now();
        r.register(
            "github".to_string(),
            "https://fleet.internal/mcp".to_string(),
            None,
        )
        .await;

        assert!(
            r.register_scoped(ScopedRegistration {
                scope: McpScope::tenant("acme"),
                name: "github".to_string(),
                url: "https://tenant.internal/mcp".to_string(),
                policy: None,
                read_only: false,
                headers: HashMap::new(),
                visibility: Visibility::Disabled,
                source: RegistrationSource::Runtime,
                expires_at: Some(now - chrono::Duration::seconds(10)),
            })
            .await
        );

        assert_eq!(
            r.resolve_scoped_at(&McpScope::tenant("acme"), "github", now)
                .map(|upstream| upstream.url),
            None,
            "a Disabled row must keep blocking inheritance once its inherited expires_at is in \
             the past, rather than being lazily pruned and un-masking the parent"
        );
    }

    /// `registration_at_scope` answers "what do I own *here*", which is a
    /// different question from "what would this scope dial" — and the
    /// difference is exactly what an update route needs.
    ///
    /// Three properties, none of which `resolve_scoped_detailed_at` has: a
    /// masking row is returned rather than hidden, an ancestor's row is not,
    /// and the full row (visibility, source, expiry, credential) comes back
    /// so a caller rewriting it can carry forward what it is not changing.
    #[tokio::test]
    async fn registration_at_scope_sees_a_masking_row_and_never_an_ancestors() {
        let r = McpRegistry::new();
        let now = Utc::now();
        let tenant = McpScope::tenant("acme");

        r.register(
            "github".to_string(),
            "https://fleet.internal/mcp".to_string(),
            None,
        )
        .await;

        // A tenant with no row of its own owns nothing here, however much it
        // *resolves* through the fleet seed above.
        assert!(
            r.registration_at_scope(&tenant, "github", now).is_none(),
            "an inherited fleet row must not be reported as the tenant's own — updating it \
             would create a tenant row, not update one"
        );
        assert!(r
            .resolve_scoped_at(&tenant, "github", now)
            .is_some_and(|upstream| upstream.url == "https://fleet.internal/mcp"));

        // Paused, with a credential and an already-elapsed inherited TTL: the
        // shape a rotation on a disabled integration actually meets.
        assert!(
            r.register_scoped(ScopedRegistration {
                headers: HashMap::from([(
                    "authorization".to_string(),
                    "Bearer tenant-key".to_string()
                )]),
                expires_at: Some(now - chrono::Duration::seconds(10)),
                ..scoped(
                    tenant.clone(),
                    "github",
                    "https://tenant.internal/mcp",
                    Visibility::Disabled,
                )
            })
            .await
        );

        let own = r
            .registration_at_scope(&tenant, "github", now)
            .expect("a paused row is still a row the tenant owns, and resolution cannot see it");
        assert_eq!(own.scope, tenant);
        assert_eq!(own.url, "https://tenant.internal/mcp");
        assert_eq!(own.visibility, Visibility::Disabled);
        assert_eq!(
            own.headers.get("authorization").map(String::as_str),
            Some("Bearer tenant-key"),
            "the retained credential is what makes the pause reversible"
        );
        assert_eq!(
            own.expires_at,
            Some(now - chrono::Duration::seconds(10)),
            "a masking row is returned whatever its expiry — nothing reads a mask's expiry, and \
             dropping it here would make a rotation on a paused row impossible"
        );

        // The fleet row is still reachable as the fleet's own, so the None
        // above is about ownership and not about an empty registry.
        assert!(r
            .registration_at_scope(&McpScope::fleet(), "github", now)
            .is_some());
    }

    /// An expired `Visible` row is reported absent, so this accessor agrees
    /// with what a resolving read of the same name concludes. It does not
    /// prune the row, though: a read that answers a question must not also
    /// mutate the map.
    #[tokio::test]
    async fn registration_at_scope_reports_an_expired_visible_row_absent_without_pruning_it() {
        let r = McpRegistry::new();
        let now = Utc::now();
        let tenant = McpScope::tenant("acme");

        assert!(
            r.register_scoped(ScopedRegistration {
                expires_at: Some(now - chrono::Duration::seconds(10)),
                ..scoped(
                    tenant.clone(),
                    "crm",
                    "https://crm.example.com/mcp",
                    Visibility::Visible,
                )
            })
            .await
        );

        assert!(
            r.registration_at_scope(&tenant, "crm", now).is_none(),
            "an expired live row is gone as far as every read is concerned"
        );
        // Unexpired as of a moment before it lapsed: still there, so the row
        // was filtered rather than removed by the call above.
        assert!(r
            .registration_at_scope(&tenant, "crm", now - chrono::Duration::seconds(20))
            .is_some());
    }

    /// A `Disabled` registration is validated exactly as a `Visible` one is
    /// — it does **not** take the tombstone's validation short-circuit.
    ///
    /// A tombstone is exempt because its `url`/`headers` are never read back
    /// out by anything. A disabled row's are: its entire purpose is to be
    /// returned to `Visible` later, at which point those very fields become
    /// live. Accepting a malformed URL or a CRLF-bearing header here would
    /// bank a defect that surfaces only when the row is switched back on,
    /// with no error at the point the mistake was actually made.
    #[tokio::test]
    async fn a_disabled_registration_still_validates_its_url_and_headers() {
        let r = McpRegistry::new();
        let now = Utc::now();

        // A fleet seed, so the "nothing was stored" assertion below has
        // something to fall through to: a rejected registration must leave no
        // mask behind.
        r.register(
            "github".to_string(),
            "https://fleet.internal/mcp".to_string(),
            None,
        )
        .await;

        let disabled_with = |url: &str, headers: HashMap<String, String>| ScopedRegistration {
            scope: McpScope::tenant("acme"),
            name: "github".to_string(),
            url: url.to_string(),
            policy: None,
            read_only: false,
            headers,
            visibility: Visibility::Disabled,
            source: RegistrationSource::Runtime,
            expires_at: None,
        };

        assert_eq!(
            r.register_scoped_detailed(disabled_with("not-a-url", HashMap::new()))
                .await,
            RegisterOutcome::Invalid,
            "a Disabled registration must not be exempted from url validation the way a \
             Shadowed tombstone is"
        );
        assert_eq!(
            r.register_scoped_detailed(disabled_with(
                "https://tenant.internal/mcp",
                HashMap::from([(
                    "Authorization".to_string(),
                    "Bearer injected\r\nx-evil: 1".to_string(),
                )]),
            ))
            .await,
            RegisterOutcome::Invalid,
            "a Disabled registration must not be exempted from outbound header validation \
             either — those headers go on the wire the moment it is re-enabled"
        );

        // Neither rejection may have been written: a rejected row that landed
        // anyway would mask the fleet seed while reporting Invalid.
        assert_eq!(
            r.resolve_scoped_at(&McpScope::tenant("acme"), "github", now)
                .expect("a rejected Disabled registration must not have been stored as a mask")
                .url,
            "https://fleet.internal/mcp"
        );

        // Positive control: a well-formed Disabled registration is accepted.
        assert_eq!(
            r.register_scoped_detailed(disabled_with(
                "https://tenant.internal/mcp",
                HashMap::from([("Authorization".to_string(), "Bearer kept".to_string())]),
            ))
            .await,
            RegisterOutcome::Registered,
        );
    }

    /// A read-only registration resolves with the flag intact, so the one
    /// surface that reports it to a tenant can read it off the resolution
    /// result rather than taking a second lookup.
    ///
    /// Nothing in this crate consults the flag to decide anything — see
    /// `RegisteredUpstream::read_only`. This test pins that it *arrives*,
    /// which is the whole of Synapse's contract here.
    #[tokio::test]
    async fn a_read_only_registration_resolves_with_the_flag_set() {
        let r = McpRegistry::new();
        let now = Utc::now();
        let scope = McpScope::tenant("acme");

        assert!(
            r.register_scoped(ScopedRegistration {
                scope: scope.clone(),
                name: "crm".to_string(),
                url: "https://crm.internal/mcp".to_string(),
                policy: None,
                read_only: true,
                headers: HashMap::new(),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: None,
            })
            .await
        );

        assert!(
            r.resolve_scoped_at(&scope, "crm", now)
                .expect("a visible row must resolve")
                .read_only,
            "resolution must carry read_only through to the resolved upstream"
        );

        // A second, non-read-only row at the same scope, so the assertion
        // above cannot be satisfied by a resolver that hardcodes `true`.
        assert!(
            r.register_scoped(ScopedRegistration {
                scope: scope.clone(),
                name: "erp".to_string(),
                url: "https://erp.internal/mcp".to_string(),
                policy: None,
                read_only: false,
                headers: HashMap::new(),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: None,
            })
            .await
        );
        assert!(
            !r.resolve_scoped_at(&scope, "erp", now)
                .expect("the second visible row must resolve")
                .read_only,
            "a row registered as not-read-only must not come back read-only"
        );
    }

    /// `deregister_scoped`'s tombstone carries `read_only` forward, alongside
    /// the `url`, `policy` and `headers` it already copies.
    ///
    /// Why it matters that this is copied rather than defaulted: the
    /// tombstone is the row a later reader sees, and `registration_at_scope`
    /// returns it to the tenant-facing surface. A tombstone that reset the
    /// flag would describe a server the tenant never registered — and on a
    /// restart, `hydrate` would load that reset value as the truth.
    #[tokio::test]
    async fn a_tombstone_retains_the_read_only_flag_of_the_row_it_replaced() {
        let r = McpRegistry::new();
        let now = Utc::now();
        let scope = McpScope::tenant("acme");

        assert!(
            r.register_scoped(ScopedRegistration {
                scope: scope.clone(),
                name: "crm".to_string(),
                url: "https://crm.internal/mcp".to_string(),
                policy: Some("strict-tools".to_string()),
                read_only: true,
                headers: HashMap::from([("Authorization".to_string(), "Bearer kept".to_string(),)]),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: None,
            })
            .await
        );

        assert_eq!(
            r.deregister_scoped(&scope, "crm").await,
            DeregisterOutcome::Tombstoned,
        );

        let tombstone = r
            .registration_at_scope(&scope, "crm", now)
            .expect("deregistration leaves a tombstone, not an absent row");
        assert_eq!(tombstone.visibility, Visibility::Shadowed);
        assert!(
            tombstone.read_only,
            "the tombstone must carry the replaced row's read_only forward, exactly as it \
             already carries url, policy and headers"
        );
    }

    /// `register_scoped` keeps `read_only` at `Disabled` visibility, and a
    /// row written back to `Visible` still reports it.
    ///
    /// Scoped deliberately to what this crate can observe. The pause/resume
    /// *transition* — the one place the flag could be silently reset — is
    /// `mcp_self_service::updated_registration`'s, in `synapse-gateway`, and
    /// is pinned there by
    /// `a_pause_is_written_without_a_lease_and_every_other_transition_keeps_it`.
    /// What this case covers is narrower and still worth having: a
    /// `Disabled` row is the one visibility that stores a full registration
    /// while not serving, so a mapping that dropped the flag for non-serving
    /// rows would show here.
    ///
    /// An earlier name — `pausing_and_resuming_preserves_read_only` —
    /// claimed the transition this body never enters: it writes three whole
    /// rows through `register_scoped` rather than updating one.
    #[tokio::test]
    async fn register_scoped_keeps_read_only_at_every_visibility() {
        let r = McpRegistry::new();
        let now = Utc::now();
        let scope = McpScope::tenant("acme");

        let row = |visibility: Visibility| ScopedRegistration {
            scope: scope.clone(),
            name: "crm".to_string(),
            url: "https://crm.internal/mcp".to_string(),
            policy: None,
            read_only: true,
            headers: HashMap::new(),
            visibility,
            source: RegistrationSource::Runtime,
            expires_at: None,
        };

        assert!(r.register_scoped(row(Visibility::Visible)).await);
        assert!(r.register_scoped(row(Visibility::Disabled)).await);

        assert!(
            r.registration_at_scope(&scope, "crm", now)
                .expect("a paused row is present, it just does not resolve")
                .read_only,
            "a paused row must still report the flag — the tenant-facing GET reads it from here"
        );

        assert!(r.register_scoped(row(Visibility::Visible)).await);
        assert!(
            r.resolve_scoped_at(&scope, "crm", now)
                .expect("a resumed row resolves again")
                .read_only,
            "resuming must not reset read_only"
        );
    }
}
