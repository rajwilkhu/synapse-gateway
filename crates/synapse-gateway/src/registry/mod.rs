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
//! `to_text`/`parse_ts`, `visibility_to_str`/`visibility_from_str`,
//! `sweepable_visibilities`, `source_to_str`/`source_from_str`, and
//! `db_err` live here, not duplicated in `sqlite.rs` and `postgres.rs`
//! the way they were before
//! Task 7 — `tasks/mod.rs` hoists its own two backends' shared helpers the
//! same way. This is more than ordinary deduplication: the decision to load
//! *one* migration file into both backends (see `postgres.rs`'s module doc)
//! is justified by `to_text`/`parse_ts` behaving identically across them,
//! and two independently-maintained copies would let that guarantee drift
//! unnoticed. Gated behind `any(registrations-sqlite, registrations-postgres)`
//! since `db_err`'s `sqlx::Error` parameter only exists when at least one of
//! those features pulls in the (otherwise fully optional) `sqlx` dependency.

#[cfg(feature = "registrations-postgres")]
pub mod postgres;
#[cfg(feature = "registrations-sqlite")]
pub mod sqlite;

use std::sync::Arc;

use synapse_registration_store::RegistrationStore;

#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
use chrono::{DateTime, SecondsFormat, Utc};
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
use synapse_registration_store::{
    clamp_expiry, RegistrationSource, RegistrationStoreError, ScopedRegistration, Visibility,
};

/// Most rows [`RegistrationStore::list_all`] will return from either durable
/// backend before it stops and warns.
///
/// `list_all` is an unscoped `SELECT` read in full by **every replica at
/// every boot**, and the rows behind it are tenant-driven: self-service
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
/// is the part an operator acts on.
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
/// The distinction this keeps is deliberate and narrow:
///
/// - a *query or connection* failure still comes back as `Err` from
///   `fetch_all` and is still fatal to boot, exactly as before — a replica
///   that claims a durable registry but silently started with a cold cache
///   is worse than one that never starts;
/// - a *row-level decode* failure is recoverable, because the rest of the
///   table is still good.
///
/// `to_text`'s clamp means nothing this build writes can land here. What
/// can is a row an *older* build persisted before the clamp existed — which
/// is precisely the situation that needs a replica able to boot and an
/// operator able to find the row, and `identity` (tenant, workspace, name,
/// all plain `TEXT` that decodes even when `expires_at` does not) is what
/// lets them find it.
///
/// Such a legacy row is usually not the operator's problem for long: the
/// background expiry sweep deletes it by the very comparison that makes it
/// dangerous, since `'+'` sorts below every digit and so
/// `expires_at <= <now>` matches it. With
/// `SYNAPSE_REGISTRY_EXPIRY_SWEEP_SECS=0` that sweep never runs, and then
/// the row is permanent and only a hand-written `DELETE` removes it — which
/// is the case the warning below is really written for.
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
/// leniency here the wrong default for exactly that one column.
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
                "skipping an undecodable MCP registration row; it will not be hydrated. The \
                 expiry sweep normally removes such a row on its own; with \
                 SYNAPSE_REGISTRY_EXPIRY_SWEEP_SECS=0 it is permanent and must be DELETEd by hand"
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

/// Warn when an unscoped read had to truncate, so a partial hydration is
/// never silent. See [`MAX_LIST_ALL_ROWS`] and [`is_list_all_truncated`].
#[cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]
pub(crate) fn warn_if_list_all_truncated(fetched: usize, limit: i64) {
    // A plain guard rather than a `match` on the predicate: clippy's
    // `match_like_matches_macro` rejects the two-arm form for a boolean, and
    // there is no second outcome to express.
    if is_list_all_truncated(fetched, limit) {
        tracing::warn!(
            limit,
            "MCP registration store holds more rows than an unscoped read will fetch; \
             registrations beyond this cap were NOT hydrated and will resolve at an ancestor \
             scope or not at all"
        );
    }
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
/// Residual, and deliberately not closed here: a row that is undecodable
/// for some *other* reason as well (an unreadable `expires_at`, say) is
/// still skipped by `skip_undecodable_row`, mask and all. Only the
/// visibility-decode failure is covered.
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
