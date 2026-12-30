use chrono::{DateTime, NaiveDate, Utc};
use std::collections::HashMap;

/// The latest instant a fixed-width textual encoding of
/// [`ScopedRegistration::expires_at`] can represent:
/// `9999-12-31T23:59:59.999999999Z`.
///
/// Both in-tree durable backends persist `expires_at` as RFC3339 text
/// (`synapse::registry::to_text`, built on
/// `DateTime::to_rfc3339_opts`). That output is fixed-width and zero-padded
/// only for years `0000..=9999`; above or below that range it gains a `+`
/// or `-` sign and a variable number of year digits — `+11533-08-12T…` —
/// which `DateTime::parse_from_rfc3339`, strictly four-digit-year, then
/// refuses to read back. Two guarantees rest on that fixed width:
///
/// - reading is **total** over everything the encoder wrote, so one row can
///   never make `RegistrationStore::list_all` (and with it every replica's
///   boot-time `synapse_mcp::registry::McpRegistry::hydrate`) fail; and
/// - `RegistrationStore::delete_expired`'s comparison of `expires_at`
///   **as text** agrees with chronological ordering — `'+'` is `0x2B` and
///   sorts below every digit, so a `+11533-…` row would compare as older
///   than a present-day `now` and be swept as though it had expired.
///
/// [`clamp_expiry`] is what holds that invariant up; before it existed
/// nothing did, and the invariant was merely asserted in a comment.
pub fn max_representable_expiry() -> DateTime<Utc> {
    NaiveDate::from_ymd_opt(9999, 12, 31)
        .and_then(|d| d.and_hms_nano_opt(23, 59, 59, 999_999_999))
        .map(|dt| dt.and_utc())
        .expect("9999-12-31T23:59:59.999999999Z is a valid instant")
}

/// The earliest instant that same encoding can represent:
/// `0000-01-01T00:00:00Z`. See [`max_representable_expiry`] for why the
/// bound exists; a year below `0000` acquires a `-` sign and breaks the
/// identical way a year above `9999` does.
///
/// Nothing in-tree can reach this bound — every `expires_at` the gateway
/// computes is `now` plus a non-negative TTL — but [`clamp_expiry`] covers
/// it anyway so that the encoder is total for *any* `DateTime<Utc>` a
/// third-party caller of the trait hands it, rather than only for the
/// inputs the in-tree callers happen to produce.
pub fn min_representable_expiry() -> DateTime<Utc> {
    NaiveDate::from_ymd_opt(0, 1, 1)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|dt| dt.and_utc())
        .expect("0000-01-01T00:00:00Z is a valid instant")
}

/// Clamp `ts` into the inclusive range [`min_representable_expiry`] ..=
/// [`max_representable_expiry`].
///
/// Called at both ends of the write path — where an `expires_at` is
/// *computed* from a caller's TTL (`synapse_mcp::registry`'s
/// `expiry_from_ttl` and the self-service route's `expiry_from_ttl_secs`)
/// and again where it is *encoded* for storage (`synapse::registry::to_text`)
/// — so that a value outside the representable range can neither enter the
/// system nor reach a backend from a caller that bypassed the first.
///
/// Clamping rather than rejecting is deliberate: a caller asking for a TTL
/// of 300 billion seconds means "effectively never", and answering it with
/// "expires at the maximum representable instant" is a better answer than
/// either a `400` or an unreadable row.
pub fn clamp_expiry(ts: DateTime<Utc>) -> DateTime<Utc> {
    ts.clamp(min_representable_expiry(), max_representable_expiry())
}

/// Visibility state of a scoped registration.
///
/// Two of the three states mask their parent scope; see
/// [`Visibility::masks_parent_scope`] for what that means and why the
/// distinction between the two masking states is about the *credential*,
/// not about resolution.
#[derive(Clone, PartialEq, Debug)]
pub enum Visibility {
    /// A live registration: resolution returns it (subject to
    /// `expires_at`), and its `url`/`headers` are dialled.
    Visible,
    /// A tombstone. The row exists only so that resolution stops here
    /// instead of walking on to a parent scope, and its `url`/`headers` are
    /// never read back **by resolution** — which is also why
    /// `synapse_mcp::registry::McpRegistry::register_scoped` lets a caller
    /// registering one directly leave them empty and unvalidated.
    ///
    /// Never read back is not the same as never stored, and the difference
    /// matters for credentials. A tombstone created the ordinary way, by
    /// `synapse_mcp::registry::McpRegistry::deregister_scoped`, **copies the
    /// replaced entry's `url`, `policy` and `headers` forward verbatim** and
    /// sets `expires_at: None`, so the credential of the registration it
    /// replaced is persisted and, because the sweep deliberately never
    /// touches a masking row, persisted indefinitely. That predates
    /// [`Visibility::Disabled`]; a disabled row is not the first visibility
    /// to hold a credential at rest, only the first whose credential is
    /// meant to be read back out again.
    ///
    /// One-way: there is no operation that removes a tombstone and restores
    /// inheritance from the parent.
    Shadowed,
    /// A **reversible** pause that keeps its credential. Like `Shadowed` it
    /// masks the parent scope and never resolves.
    ///
    /// The difference from `Shadowed` is not that a tombstone discards the
    /// credential — one made by `deregister_scoped` copies it forward too
    /// (see that variant's own doc) — but that a disabled row's `url`,
    /// `policy` and `headers` are *live data with a reader*: a later
    /// `upsert` back to `Visible` restores a working server without the
    /// customer re-supplying the key, which is the entire point of the
    /// state. On a tombstone those same fields are inert; nothing will ever
    /// read them again.
    ///
    /// Because those fields are read back out — the moment the row is
    /// re-enabled, they go on the wire — a `Disabled` registration is
    /// validated exactly as a `Visible` one is, and does **not** take the
    /// tombstone's URL/header validation short-circuit in
    /// `synapse_mcp::registry::McpRegistry::register_scoped_detailed`.
    /// Accepting a malformed URL or a CRLF-bearing header on a dormant row
    /// would bank a defect that only surfaces when the row goes live again,
    /// with no error at the point the mistake was made.
    Disabled,
}

impl Visibility {
    /// Every variant, in declaration order.
    ///
    /// Exists so that nothing downstream has to hand-write the variant list
    /// a second time: `types.rs`'s own
    /// `masking_visibilities_are_exactly_the_expiry_exempt_ones` iterates
    /// it, and [`Visibility::EXPIRY_EXEMPT_COUNT`] is computed from it,
    /// which is in turn what sizes the array both durable backends bind
    /// into their sweep predicate.
    ///
    /// **What this does and does not enforce — and it is less than it was.**
    /// Stable Rust cannot prove an array lists every variant of an enum
    /// (there is no `variant_count`-style guarantee without a derive
    /// macro), so adding a variant and forgetting this constant does not
    /// fail *here*. It fails immediately next door:
    /// `synapse::registry::visibility_to_str` and
    /// `McpRegistry::register_scoped_detailed` both match exhaustively, so
    /// a new variant cannot reach a store or a registration without being
    /// named in both — and whoever is already editing those is one line
    /// from this list.
    ///
    /// Downstream, the compile-time gate now fires for exactly one of the
    /// two kinds of new variant, which is the correct half rather than both:
    ///
    /// - A new **sweepable** (non-masking) variant changes
    ///   [`Visibility::SWEEPABLE_COUNT`] and so breaks both backends'
    ///   `let [..] = sweepable_visibilities()` destructuring, forcing their
    ///   `visibility IN (...)` placeholder lists to grow with it. Without
    ///   that, a new live state's rows would never be swept and expired
    ///   registrations would accumulate forever.
    /// - A new **masking** variant changes `EXPIRY_EXEMPT_COUNT` but not
    ///   `SWEEPABLE_COUNT`, so it compiles with **no** SQL change — and
    ///   that is the point of the allow-list, not a gap in it: a value the
    ///   sweep does not name is a value the sweep does not delete, so a new
    ///   masking state is exempt the moment it exists, including in replicas
    ///   whose SQL predates it. The earlier deny-list shape gated this case
    ///   at the cost of failing *unsafely* for any value it had not been
    ///   taught.
    ///
    /// So: do not read this list as a guarantee that the SQL is protected
    /// from a new masking state. Nothing gates that, by design, because
    /// nothing needs to.
    pub const ALL: [Visibility; 3] = [
        Visibility::Visible,
        Visibility::Shadowed,
        Visibility::Disabled,
    ];

    /// How many of [`Visibility::ALL`] are exempt from the expiry sweep,
    /// computed rather than written down.
    ///
    /// Its complement, [`Visibility::SWEEPABLE_COUNT`], is derived from it
    /// and is what sizes the array both durable backends destructure out of
    /// `synapse::registry::sweepable_visibilities()`. So a visibility that
    /// stops being masking — gaining a sweepable state — breaks the build
    /// at both `let [..] =` sites and forces the `IN` placeholder list to
    /// grow with it. A visibility that *becomes* masking changes this
    /// constant and leaves `SWEEPABLE_COUNT` alone, which compiles
    /// unchanged on purpose: see [`Visibility::ALL`] for why an allow-list
    /// needs no gate in that direction, and why the deny-list it replaced
    /// had one only by being unsafe for values it had not been taught.
    ///
    /// The `while`/`mut` shape below is not a style lapse: a `const` block
    /// cannot use iterator combinators, and `filter().count()` is not
    /// const-evaluable. The runtime code this feeds stays combinator-based.
    pub const EXPIRY_EXEMPT_COUNT: usize = {
        let mut count = 0;
        let mut index = 0;
        while index < Visibility::ALL.len() {
            if Visibility::ALL[index].is_expiry_exempt() {
                count += 1;
            }
            index += 1;
        }
        count
    };

    /// How many of [`Visibility::ALL`] the expiry sweep may delete — the
    /// complement of [`Visibility::EXPIRY_EXEMPT_COUNT`], and derived from
    /// it rather than counted again.
    ///
    /// This is what sizes the array both durable backends bind into their
    /// sweep, and the array is an **allow-list** of sweepable spellings
    /// (`visibility IN (...)`), not a deny-list of exempt ones. The
    /// difference only shows for a value neither this build nor its SQL has
    /// ever heard of — a row written by a newer replica over the same store:
    /// a deny-list sweeps it (it is not among the values named, so it is
    /// deleted) and un-masks its parent scope, while an allow-list retains
    /// it (it is not among the values named, so it is kept). A deny-list
    /// structurally cannot fail safe for values that do not exist yet; this
    /// is `synapse::registry::visibility_from_str`'s fail-closed decode
    /// applied to the other column that can drop a mask.
    pub const SWEEPABLE_COUNT: usize = Visibility::ALL.len() - Visibility::EXPIRY_EXEMPT_COUNT;

    /// Whether a row with this visibility **terminates** an ancestor-chain
    /// walk with "nothing resolves" rather than letting the walk continue
    /// to a parent scope.
    ///
    /// True for both `Shadowed` and `Disabled`, and for the same reason:
    /// the parent scope's row of the same name is, in general,
    /// differently credentialed, and typically the *operator's* fleet-wide
    /// seed. A tenant that deleted or paused its own row must get "no such
    /// server", never a silent re-point at someone else's upstream with
    /// someone else's key — for a paused row this is the worse of the two
    /// failures, because the tenant has been told the server is off.
    ///
    /// Read by `synapse_mcp::registry::McpRegistry::lookup_scope_level`,
    /// which checks this **before** it checks `expires_at`: a masking row's
    /// expiry has no consumer, and letting it be lazily pruned would
    /// un-mask the parent on a timer.
    pub const fn masks_parent_scope(&self) -> bool {
        matches!(self, Visibility::Shadowed | Visibility::Disabled)
    }

    /// Whether a row with this visibility must survive
    /// [`crate::RegistrationStore::delete_expired`],
    /// `synapse_mcp::registry::McpRegistry::hydrate`'s expiry filter, and
    /// `synapse_mcp::registry::McpRegistry::resync`'s — the periodic
    /// re-read applies the same predicate to the rows it brings back, so a
    /// mask dropped there would be un-masked on a timer rather than only at
    /// a restart — regardless of its own `expires_at`.
    ///
    /// Deliberately *defined as* [`Visibility::masks_parent_scope`] rather
    /// than listing the variants a second time: the two questions have one
    /// answer because they are the same question. A masking row's effect is
    /// its mere presence — nothing reads its expiry — so removing it for
    /// being expired does not clean up a stale row, it deletes a mask and
    /// lets the next `hydrate` (a restart, or a second replica) fall
    /// through to the parent scope. Any future visibility that masks must
    /// therefore also be exempt, and tying the two together here is what
    /// stops the second half from being forgotten.
    ///
    /// The two durable backends cannot call this from SQL and bind the
    /// exempt values literally instead; the conformance suite's
    /// `delete_expired_removes_only_rows_past_now` is what holds them to it.
    pub const fn is_expiry_exempt(&self) -> bool {
        self.masks_parent_scope()
    }
}

/// Origin of an upstream MCP server registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationSource {
    Runtime,
    Declarative,
}

/// Scope of an MCP server registration: fleet-wide, tenant-scoped, or workspace-scoped.
#[derive(Clone, PartialEq, Eq)]
pub struct McpScope {
    pub tenant: Option<String>,
    pub workspace: Option<String>,
}

impl McpScope {
    /// Create a fleet-wide scope (no tenant, no workspace).
    pub fn fleet() -> Self {
        Self {
            tenant: None,
            workspace: None,
        }
    }

    /// Create a tenant-scoped registration.
    pub fn tenant(tenant: &str) -> Self {
        Self {
            tenant: Some(tenant.to_string()),
            workspace: None,
        }
    }

    /// Create a workspace-scoped registration within a tenant.
    pub fn workspace(tenant: &str, workspace: &str) -> Self {
        Self {
            tenant: Some(tenant.to_string()),
            workspace: Some(workspace.to_string()),
        }
    }

    /// Return specificity for ordering: `Some(0)` for fleet, `Some(1)` for tenant,
    /// `Some(2)` for workspace. Returns `None` for invalid scope (workspace without
    /// tenant), which may occur if the struct is constructed directly with public
    /// fields (e.g., from persisted data).
    ///
    /// `None` is returned instead of a numeric sentinel (like 0 or 255) to force
    /// explicit handling in resolvers. With `max_by_key`, any numeric value wins in
    /// comparisons; a sentinel that ties with fleet (0) can still win arbitrarily,
    /// and one larger than workspace (255) silently shadows all legitimate
    /// registrations. `None` cannot participate in numeric ordering, forcing the
    /// caller to handle corruption explicitly.
    pub fn specificity(&self) -> Option<u8> {
        match (&self.tenant, &self.workspace) {
            (None, None) => Some(0),
            (Some(_), None) => Some(1),
            (Some(_), Some(_)) => Some(2),
            (None, Some(_)) => None,
        }
    }

    /// Validates this scope for persistence through a `RegistrationStore`:
    /// `Err(RegistrationStoreError::InvalidScope)` for a workspace without a
    /// tenant (the same shape `specificity()` already flags with `None`),
    /// *or* for an empty-string `tenant`/`workspace` component — a case
    /// `specificity()` alone does not catch, since it only looks at which
    /// fields are `Some`/`None`, not their content.
    ///
    /// Why the empty-string case matters: an empty identity string denotes
    /// "no identity" everywhere else in this codebase (`auth.rs`'s header
    /// extraction, `mcp_gateway.rs`, `rbac.rs` all filter it out before it
    /// reaches anything scope-shaped), but as a `String` it is a distinct
    /// value from `None` — `Some(String::new())` and `None` are two
    /// different, both legal, in-memory values. Every durable backend's
    /// storage format must collapse one of those two values into the other
    /// to make a scope's components total, primary-key-able columns (see
    /// `synapse-gateway`'s `migrations/0003_mcp_registrations.sql` for the
    /// SQL case, which keeps `''` and reads it back as `None`). Whichever
    /// value a backend's encoding keeps, the other becomes indistinguishable
    /// from it — which means an empty-string tenant or workspace reaching
    /// `upsert` would silently alias a *different*, real scope: an empty
    /// `tenant` collapses into the fleet scope every tenant resolves
    /// through, and a present tenant with an empty `workspace` collapses
    /// into that tenant's own scope, inherited by every workspace under it.
    /// Rejecting `Some(String::new())` here, once, before any backend's
    /// encoding runs, is what stops that collapse from being a reachable
    /// cross-tenant write rather than a property every backend must
    /// independently remember to uphold.
    ///
    /// This is deliberately a separate method from `specificity()`, not a
    /// change to it: `specificity()` is also used as a pure ordering key
    /// (`McpRegistry`'s ancestor-chain resolution), and
    /// `(Some(String::new()), Some("finance"))` must keep reporting
    /// `specificity() == Some(2)` there — the point of this method is that
    /// `specificity()` being `Some(_)` is necessary but not sufficient for
    /// a scope to be valid to persist.
    pub fn validate(&self) -> Result<(), crate::RegistrationStoreError> {
        let is_empty_identity = |part: &Option<String>| matches!(part.as_deref(), Some(""));
        (self.specificity().is_some()
            && !is_empty_identity(&self.tenant)
            && !is_empty_identity(&self.workspace))
        .then_some(())
        .ok_or(crate::RegistrationStoreError::InvalidScope)
    }
}

impl std::fmt::Debug for McpScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.tenant, &self.workspace) {
            (None, None) => f.write_str("McpScope::fleet()"),
            (Some(t), None) => f.write_fmt(format_args!("McpScope::tenant({t:?})")),
            (Some(t), Some(w)) => f.write_fmt(format_args!("McpScope::workspace({t:?}, {w:?})")),
            (None, Some(_)) => f.write_str("McpScope(INVALID)"),
        }
    }
}

/// Redacted headers for Debug formatting, hiding sensitive credential values.
struct RedactedHeaders<'a>(&'a HashMap<String, String>);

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

/// A scoped MCP server registration with governance metadata.
#[derive(Clone)]
pub struct ScopedRegistration {
    pub scope: McpScope,
    pub name: String,
    pub url: String,
    pub policy: Option<String>,
    /// The owning tenant's declaration that this server is safe to call on a
    /// read-only turn — no tool it exposes is expected to mutate anything.
    ///
    /// **Synapse stores and reports this flag and never acts on it.** No
    /// resolution, dialling, catalog or policy path in this workspace reads
    /// it to permit or refuse anything, and none may start: whether a given
    /// turn is read-only is knowable only to the caller running that turn,
    /// and a gateway that guessed would either block work the caller
    /// intended or wave through work it did not. The caller decides which
    /// servers a read-only turn may dial; this field is how it finds out
    /// what the tenant declared.
    ///
    /// Defaults to `false` everywhere it is not explicitly set — the
    /// column's default, a `POST` body that omits it, a row written before
    /// the column existed, and every fleet-scoped registration (which has
    /// no way to declare otherwise; see `fleet_registration`).
    pub read_only: bool,
    pub headers: HashMap<String, String>,
    pub visibility: Visibility,
    pub source: RegistrationSource,
    pub expires_at: Option<DateTime<Utc>>,
}

impl std::fmt::Debug for ScopedRegistration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScopedRegistration")
            .field("scope", &self.scope)
            .field("name", &self.name)
            .field("url", &self.url)
            .field("policy", &self.policy)
            // Printed plainly: a declaration about the server, not a secret.
            .field("read_only", &self.read_only)
            .field("headers", &RedactedHeaders(&self.headers))
            .field("visibility", &self.visibility)
            .field("source", &self.source)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specificity_orders_fleet_below_tenant_below_workspace() {
        let fleet = McpScope::fleet().specificity();
        let tenant = McpScope::tenant("acme").specificity();
        let workspace = McpScope::workspace("acme", "finance").specificity();

        // Unwrap to compare the Some values; all three should be Some for valid scopes.
        assert!(fleet.unwrap() < tenant.unwrap());
        assert!(tenant.unwrap() < workspace.unwrap());
    }

    #[test]
    fn a_workspace_scope_always_carries_its_tenant() {
        let scope = McpScope::workspace("acme", "finance");
        assert_eq!(scope.tenant, Some("acme".to_string()));
        assert_eq!(scope.workspace, Some("finance".to_string()));
    }

    #[test]
    fn debug_redacts_headers() {
        let mut headers = HashMap::new();
        headers.insert("authorization".to_string(), "Bearer hunter2".to_string());
        headers.insert("x-api-key".to_string(), "secret-key-value".to_string());

        let reg = ScopedRegistration {
            scope: McpScope::fleet(),
            name: "test-server".to_string(),
            url: "https://example.com".to_string(),
            policy: None,
            read_only: false,
            headers,
            visibility: Visibility::Visible,
            source: RegistrationSource::Runtime,
            expires_at: None,
        };

        let debug_str = format!("{:?}", reg);

        // Verify that the debug output does NOT contain the sensitive values
        assert!(!debug_str.contains("hunter2"));
        assert!(!debug_str.contains("secret-key-value"));

        // Verify that the debug output contains the header names and redaction marker
        assert!(debug_str.contains("authorization"));
        assert!(debug_str.contains("[REDACTED]"));
    }

    #[test]
    fn fleet_scope_has_zero_specificity() {
        assert_eq!(McpScope::fleet().specificity(), Some(0));
    }

    #[test]
    fn tenant_scope_has_one_specificity() {
        assert_eq!(McpScope::tenant("acme").specificity(), Some(1));
    }

    #[test]
    fn workspace_scope_has_two_specificity() {
        assert_eq!(
            McpScope::workspace("acme", "finance").specificity(),
            Some(2)
        );
    }

    #[test]
    fn visibility_derives_clone_and_partialeq() {
        let v1 = Visibility::Visible;
        let v2 = v1.clone();
        assert_eq!(v1, v2);

        assert_ne!(Visibility::Visible, Visibility::Shadowed);
        assert_ne!(Visibility::Visible, Visibility::Disabled);
        assert_ne!(
            Visibility::Shadowed,
            Visibility::Disabled,
            "a reversible pause and a tombstone are distinct states, not two spellings of one"
        );
    }

    /// Both masking states mask, `Visible` does not, and the exempt set is
    /// exactly the masking set.
    ///
    /// The per-variant assertions are the real content: `is_expiry_exempt`
    /// is *defined as* `masks_parent_scope`, so comparing the two over
    /// `Visibility::ALL` is a drift detector for that definition being
    /// unpicked, not an independent check. Naming each variant's expected
    /// answer is what would actually catch a wrong one. The loop iterates
    /// `ALL` rather than a hand-written list so it cannot fall behind the
    /// enum, and `EXPIRY_EXEMPT_COUNT` is asserted here too, since it is
    /// what sizes the array the durable backends bind into their sweep.
    #[test]
    fn masking_visibilities_are_exactly_the_expiry_exempt_ones() {
        assert!(!Visibility::Visible.masks_parent_scope());
        assert!(Visibility::Shadowed.masks_parent_scope());
        assert!(Visibility::Disabled.masks_parent_scope());

        assert!(!Visibility::Visible.is_expiry_exempt());
        assert!(Visibility::Shadowed.is_expiry_exempt());
        assert!(Visibility::Disabled.is_expiry_exempt());

        for visibility in Visibility::ALL {
            assert_eq!(
                visibility.is_expiry_exempt(),
                visibility.masks_parent_scope(),
                "a row that masks its parent must be exempt from expiry and vice versa: \
                 {visibility:?}"
            );
        }

        assert_eq!(
            Visibility::ALL
                .iter()
                .filter(|visibility| visibility.is_expiry_exempt())
                .count(),
            Visibility::EXPIRY_EXEMPT_COUNT,
            "EXPIRY_EXEMPT_COUNT must equal the number of exempt variants in ALL"
        );

        assert_eq!(
            Visibility::ALL
                .iter()
                .filter(|visibility| !visibility.is_expiry_exempt())
                .count(),
            Visibility::SWEEPABLE_COUNT,
            "SWEEPABLE_COUNT must equal the number of *non*-exempt variants in ALL — it sizes \
             the allow-list array both durable backends destructure to build their sweep \
             predicate"
        );
        assert_eq!(
            Visibility::SWEEPABLE_COUNT + Visibility::EXPIRY_EXEMPT_COUNT,
            Visibility::ALL.len(),
            "every variant is either sweepable or exempt, and exactly one of the two"
        );
    }

    #[test]
    fn registration_source_derives_clone_copy_partialeq_eq() {
        let rs1 = RegistrationSource::Runtime;
        let rs2 = rs1; // Copy
        assert_eq!(rs1, rs2);

        assert_ne!(RegistrationSource::Runtime, RegistrationSource::Declarative);
    }

    #[test]
    fn specificity_returns_none_on_invalid_scope() {
        // Even though the constructor methods prevent this state, public fields allow
        // struct-literal construction (needed for DB row mapping in later tasks).
        // specificity() returns None for invalid scope, not a numeric sentinel.
        //
        // Why None instead of 0 or 255? specificity() is a sort key (max_by_key).
        // A sentinel that ties with fleet (0) can still win arbitrarily; one larger
        // than workspace (255) silently shadows all legitimate registrations. None
        // cannot participate in numeric ordering, forcing the resolver to handle
        // the invalid state explicitly rather than letting it rank silently.
        let invalid = McpScope {
            tenant: None,
            workspace: Some("finance".to_string()),
        };
        assert_eq!(invalid.specificity(), None);
    }

    #[test]
    fn validate_accepts_fleet_tenant_and_workspace_scopes() {
        assert!(McpScope::fleet().validate().is_ok());
        assert!(McpScope::tenant("acme").validate().is_ok());
        assert!(McpScope::workspace("acme", "finance").validate().is_ok());
    }

    #[test]
    fn validate_rejects_a_workspace_without_a_tenant() {
        let invalid = McpScope {
            tenant: None,
            workspace: Some("finance".to_string()),
        };
        assert!(matches!(
            invalid.validate(),
            Err(crate::RegistrationStoreError::InvalidScope)
        ));
    }

    #[test]
    fn validate_rejects_an_empty_string_tenant() {
        let empty_tenant = McpScope {
            tenant: Some(String::new()),
            workspace: None,
        };
        assert!(matches!(
            empty_tenant.validate(),
            Err(crate::RegistrationStoreError::InvalidScope)
        ));
    }

    #[test]
    fn validate_rejects_an_empty_string_workspace() {
        let empty_workspace = McpScope {
            tenant: Some("acme".to_string()),
            workspace: Some(String::new()),
        };
        assert!(matches!(
            empty_workspace.validate(),
            Err(crate::RegistrationStoreError::InvalidScope)
        ));
    }

    #[test]
    fn validate_rejects_an_empty_tenant_even_when_specificity_reports_some_two() {
        // The exact laundering case found in review: an empty tenant with a
        // *present* workspace still reports specificity() == Some(2) (a
        // seemingly valid workspace scope), so a check of specificity()
        // alone would let it through. validate() must not.
        let laundered = McpScope {
            tenant: Some(String::new()),
            workspace: Some("finance".to_string()),
        };
        assert_eq!(laundered.specificity(), Some(2));
        assert!(matches!(
            laundered.validate(),
            Err(crate::RegistrationStoreError::InvalidScope)
        ));
    }
}
