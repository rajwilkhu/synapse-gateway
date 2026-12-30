//! Tenant-facing self-service MCP registration (`POST /mcp/servers`,
//! `GET`/`PUT`/`DELETE /mcp/servers/{name}`).
//!
//! The write counterpart to `mcp_gateway`'s scope-aware read path. Every
//! registration this module creates is owned by the **caller's resolved
//! scope**, derived once by [`crate::mcp_gateway::scope_from_ctx`] — the
//! same single construction site the read path uses, deliberately shared
//! rather than re-derived here, so that what a write creates is exactly
//! what a later read can find (see that function's own doc for why a second
//! construction site is the defect it exists to prevent). A `tenant` field
//! in a request body is inert: it is not even deserialized.
//!
//! **How much of a boundary a scope is depends entirely on
//! `SYNAPSE_AUTH_MODE`, and the default is the weakest setting.** This
//! module is what first makes the tenant identity a *write-authorization
//! and disclosure* boundary rather than an attribution label, so the
//! distinction has to be stated plainly rather than left to
//! "verified":
//!
//! - `strict` (with a tenant-bearing token) is the only mode in which
//!   tenant scoping is an **isolation boundary**. `verified_request_ctx`
//!   takes the tenant from the token's own claim and ignores
//!   `x-synapse-tenant` entirely, and an unauthenticated request never
//!   reaches these routes at all. `mcp_self_service.rs`'s
//!   `under_strict_auth_the_tokens_tenant_claim_beats_the_tenant_header`
//!   pins that precedence.
//! - `disabled` — **the default** when `SYNAPSE_AUTH_MODE` is unset — runs
//!   every request through [`crate::auth::legacy_request_ctx`], which reads
//!   `x-synapse-tenant` straight off the wire. The owning scope is then
//!   purely **caller-asserted**: any caller can register at another
//!   tenant's scope, tombstone that tenant's registrations, and read back
//!   its upstream URLs in full, simply by setting a header.
//! - `permissive` is the same as `strict` while a token carries a tenant
//!   claim, and falls back to the raw header when it does not.
//!
//! A tenant string is also taken byte-for-byte, with no trimming: a
//! whitespace-only `x-synapse-tenant` of `" "` is non-empty, so
//! `scope_from_ctx` resolves it to `McpScope::tenant(" ")` — its own
//! namespace, distinct from both the fleet and from any trimmed spelling.
//! Deliberate (see the migration file on why identities are not normalised),
//! and worth knowing before treating a tenant header as sanitised.
//!
//! **Writes additionally require a resolved, non-fleet tenant.**
//! `scope_from_ctx` is a
//! read-path function: a caller with no `x-synapse-tenant` — or an empty
//! one, which `auth::header_string` does not filter on the
//! `GatewayAuth::disabled()` path — resolves to [`McpScope::fleet`]. That is
//! the right conservative answer for a read and a privilege escalation for a
//! write: a fleet row is inherited by every tenant, and a fleet tombstone
//! blinds every tenant at once. So `POST`, `PUT` and `DELETE` reject a
//! fleet-scoped result with `403` and write nothing — fleet rows stay
//! operator-seeded via config and `reload.rs`, and are never self-service.
//! `GET` carries no such guard: resolving fleet-ward is exactly what the
//! ancestor chain is for. What it *discloses* is scoped instead — a row
//! owned by the caller's own tenant comes back in full, an operator's
//! fleet row comes back as a name and nothing else (see
//! [`discloses_full_detail`]). `GET` additionally reports a row the caller
//! has **paused** at its own scope, which resolution cannot see at all
//! (see [`paused_at_own_scope`]); without that, `PUT`'s `enabled: false`
//! would be a state a customer could set and never observe or undo.
//!
//! Validation is `synapse_mcp::registry`'s — `is_valid_server_name`,
//! `validate_upstream_url`, `validate_outbound_headers` — never a second
//! implementation that could drift laxer than the one `register_scoped`
//! itself applies.
//!
//! On top of those, and **only on this surface**, a tenant-facing host
//! policy ([`tenant_facing_host_policy`]) requires `https` and a publicly
//! routable DNS name. That is strictly *stricter* than the shared
//! validators, never laxer, so the invariant above still holds: everything
//! `register_scoped` would refuse is still refused here, plus more. It
//! cannot live in `validate_upstream_url` itself because every operator
//! path shares that function and fleet seeds legitimately name
//! `http://erp-mcp.internal:8080/mcp`. See that function's doc for why an
//! unrestricted tenant-supplied host is an SSRF against the gateway's own
//! network position.
//!
//! **No `ExtensionSurface::Mcp` evaluation here, deliberately.**
//! `list_mcp_servers` runs one and then re-derives its tenant from the
//! `RequestCtx` the extension hands back (`ExtensionVerdict::Allow(updated_ctx)`).
//! Doing that on a *write* path would make an external extension a second
//! input to the owning scope of a registration — precisely what
//! `scope_from_ctx`'s single-construction-site invariant forbids, since a
//! row created under an extension-rewritten tenant would be unfindable by
//! the same caller's reads. Letting an extension gate these routes without
//! letting it influence their scope is a coherent design, but it is a
//! decision to be taken deliberately rather than inherited by copying the
//! catalog's handler. Quota leases and `mcp_call` ledger rows are omitted
//! on the same grounds: not oversights, deferred choices.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;
use synapse_mcp::{
    is_registration_expired, is_valid_server_name, validate_outbound_headers,
    validate_upstream_url, DeregisterOutcome, McpRegistry, RegisterOutcome, ResolvedRegistration,
};
use synapse_registration_store::{McpScope, RegistrationSource, ScopedRegistration, Visibility};

use crate::gateway::{Gateway, RequestCtx};
use crate::mcp_gateway::scope_from_ctx;
use crate::server::stamped_ctx_from_extensions;

#[derive(Clone)]
struct SelfServiceState {
    gateway: Arc<Gateway>,
    registry: Arc<McpRegistry>,
}

/// Body of `POST /mcp/servers`. Mirrors `synapse_mcp::admin`'s
/// `RegisterServerRequest` minus anything scope-shaped: there is no
/// `tenant`/`workspace`/`scope` field to deserialize, so a body claiming
/// another tenant's scope cannot be read, let alone honoured. Unknown
/// fields are ignored by serde, which is what makes such a claim inert
/// rather than a `400` that would tell a prober the field is recognised.
///
/// No `#[derive(Debug)]`: `headers` carries outbound upstream credentials.
/// The hand-written impl below redacts every value.
#[derive(Clone, Deserialize)]
struct RegisterRequest {
    name: String,
    url: String,
    #[serde(default)]
    ttl_seconds: Option<u64>,
    #[serde(default)]
    policy: Option<String>,
    /// The caller's read-only declaration for this server. A plain `bool`
    /// with a `false` default rather than an `Option`, because `POST` writes
    /// a whole row and so has no stored value to keep — contrast
    /// [`UpdateRequest::read_only`], where absent must mean keep.
    ///
    /// Synapse does not act on this; see
    /// [`synapse_registration_store::ScopedRegistration::read_only`].
    #[serde(default)]
    read_only: bool,
    #[serde(default)]
    headers: HashMap<String, String>,
}

/// Header names only, every value replaced by `[REDACTED]`.
struct RedactedHeaders<'a>(&'a HashMap<String, String>);

impl std::fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut keys: Vec<&str> = self.0.keys().map(String::as_str).collect();
        keys.sort_unstable();
        keys.iter()
            .fold(f.debug_map(), |mut map, key| {
                map.entry(key, &"[REDACTED]");
                map
            })
            .finish()
    }
}

/// Body of `PUT /mcp/servers/{name}`. Scope-shaped fields are absent for
/// the same reason [`RegisterRequest`] has none, and so is `name`: the
/// target comes from the path, so a body cannot rename a row or reach a
/// second one.
///
/// `enabled` is `Option<bool>`, **not** a `bool` defaulting to `true`, and
/// the distinction is the point of the field:
///
/// - absent → the row keeps whatever visibility it already has. Rotating a
///   credential on a *paused* integration is a real sequence, and an update
///   that silently re-enabled it would turn a maintenance action into a
///   live dial.
/// - `false` → [`Visibility::Disabled`], a reversible pause that keeps the
///   credential this body supplies.
/// - `true` → [`Visibility::Visible`].
///
/// **`headers` and `policy` are absent-means-keep**, and that is the only
/// coherent reading of `PUT` here rather than a concession to `PATCH`:
///
/// > `headers` is **write-only**. `GET` never returns it — deliberately,
/// > since it is an upstream credential and no caller of that route has any
/// > business reading it back, not even the row's owner. **A replace
/// > semantic for a field the caller cannot read is unusable by
/// > construction**: there is no request a client can build that preserves
/// > a value it is not allowed to see.
///
/// So absent (`None`) keeps whatever the row already holds, and present
/// replaces it — `Some({})` for `headers`, or an explicit `"policy": null`,
/// being how a caller clears one deliberately. Taking absent as "replace
/// with nothing" is what the first cut did, and it meant the obvious way to
/// pause a server, `{"url": "…", "enabled": false}`, destroyed the very
/// credential [`Visibility::Disabled`] exists to preserve; the identical
/// hazard sat on a plain URL rotation that omitted the key. Do not "fix"
/// this back to a plain `HashMap`/`String` with `#[serde(default)]`: the
/// test `an_update_without_headers_keeps_the_stored_credential` fails
/// first, and this paragraph is why.
///
/// `policy` takes the same shape for consistency within one body — a caller
/// cannot be asked to reason about absent-keeps for one field and
/// absent-clears for its neighbour — and because silently dropping a
/// governance policy on a credential rotation is its own quiet weakening,
/// even though `GET` does return `policy` and so the write-only argument
/// above does not apply to it.
///
/// There is no `ttl_seconds`: an update carries the row's `expires_at`
/// forward untouched, **except on a pause, which clears it** (see
/// [`updated_registration`]). An update is not a renewal, and letting one
/// silently extend (or clear) a lease would make a credential rotation
/// change the row's lifetime as a side effect.
///
/// No `#[derive(Debug)]`, for the same reason [`RegisterRequest`] has none:
/// `headers` carries outbound upstream credentials.
#[derive(Clone, Deserialize)]
struct UpdateRequest {
    url: String,
    #[serde(default, deserialize_with = "present_even_if_null")]
    policy: Option<Option<String>>,
    /// The caller's read-only declaration — **absent keeps** whatever the
    /// row already holds.
    ///
    /// Unlike `headers`, this field *is* readable through `GET`, so a
    /// replace semantic would at least be constructible here; the
    /// write-only argument above does not apply. It is still absent-keeps,
    /// for the two reasons that already govern `policy`: a caller must not
    /// be asked to reason about absent-keeps for one field and
    /// absent-clears for its neighbour in one body, and a credential
    /// rotation that silently un-declared a server read-only is the same
    /// class of quiet weakening as one that silently dropped its governance
    /// policy. The test
    /// `an_update_without_read_only_keeps_the_stored_flag` fails first if
    /// this is ever "simplified" to `#[serde(default)] bool`.
    #[serde(default)]
    read_only: Option<bool>,
    #[serde(default)]
    headers: Option<HashMap<String, String>>,
    #[serde(default)]
    enabled: Option<bool>,
}

/// Deserialize a field so that **absent and `null` stay distinguishable**:
/// with `#[serde(default)]` beside it, a missing field never reaches this
/// function and yields `None`, while a present one — `null` included —
/// comes back as `Some(_)`.
///
/// Serde's own `Option<Option<T>>` handling collapses both to `None`, which
/// is exactly the distinction [`UpdateRequest`] needs: absent keeps the
/// stored value, explicit `null` clears it.
fn present_even_if_null<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer).map(Some)
}

impl std::fmt::Debug for UpdateRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateRequest")
            .field("url", &self.url)
            .field("policy", &self.policy)
            .field("read_only", &self.read_only)
            .field("headers", &self.headers.as_ref().map(RedactedHeaders))
            .field("enabled", &self.enabled)
            .finish()
    }
}

impl std::fmt::Debug for RegisterRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisterRequest")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("ttl_seconds", &self.ttl_seconds)
            .field("policy", &self.policy)
            .field("read_only", &self.read_only)
            .field("headers", &RedactedHeaders(&self.headers))
            .finish()
    }
}

/// Build the tenant-facing self-service router. Callers wrap this router in
/// `auth_middleware`, exactly as they do `mcp_public_and_proxy_router` —
/// without it there is no `AuthenticatedCtx` and every write would resolve
/// at fleet scope and be refused.
pub fn mcp_self_service_router(gateway: Arc<Gateway>, registry: Arc<McpRegistry>) -> Router {
    Router::new()
        .route("/mcp/servers", post(register_mcp_server))
        .route(
            "/mcp/servers/{name}",
            get(get_mcp_server)
                .put(update_mcp_server)
                .delete(deregister_mcp_server),
        )
        .with_state(SelfServiceState { gateway, registry })
}

/// The scope a **write** is permitted to create or mutate: whatever
/// [`scope_from_ctx`] derives, unless that is [`McpScope::fleet`] — the
/// value it returns for a caller with no verified, non-empty tenant. See
/// this module's own doc for why a fleet write is refused rather than
/// substituted with `default_tenant` (which would create a row the same
/// caller's reads, still resolving at fleet, could never find again).
fn writable_scope(ctx: &RequestCtx) -> Option<McpScope> {
    Some(scope_from_ctx(ctx)).filter(|scope| scope != &McpScope::fleet())
}

/// The tenant *attribution* label for RBAC evaluation — deliberately not
/// the scope: `list_mcp_servers` computes the same
/// `ctx.tenant … unwrap_or(default_tenant)` idiom, and `scope_from_ctx`'s
/// doc explains at length why an attribution label must not be made to
/// agree with a resolution scope.
fn rbac_tenant(ctx: &RequestCtx, default_tenant: &str) -> String {
    ctx.tenant
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(default_tenant)
        .to_string()
}

/// `now + ttl_seconds`, clamped to the latest instant a registration store
/// can represent — `synapse_mcp::registry`'s `expiry_from_ttl` does the
/// same at the fleet-facing computation site, for the reasons
/// [`synapse_registration_store::clamp_expiry`] documents: `ttl_seconds` is
/// an unbounded `u64` off the wire, and a value above roughly 2.5e11
/// produces a year past 9999 that a durable backend can write but not read
/// back.
///
/// Two boundaries are worth stating because callers can reach both:
/// `ttl_seconds: 0` yields a `201` for a row that is already expired (it is
/// never resolved, and the next sweep removes it), and a very large
/// `ttl_seconds` means "expires at the maximum representable instant",
/// `9999-12-31T23:59:59.999999999Z`, rather than overflowing.
fn expiry_from_ttl_secs(ttl_seconds: Option<u64>) -> Option<DateTime<Utc>> {
    ttl_seconds
        .map(Duration::from_secs)
        .and_then(|d| chrono::Duration::from_std(d).ok())
        .and_then(|d| Utc::now().checked_add_signed(d))
        .map(synapse_registration_store::clamp_expiry)
}

/// Server names this router cannot serve, however valid
/// `is_valid_server_name` finds them.
///
/// `servers` collides with this module's own `/mcp/servers` route: axum
/// prefers a static segment over a parameter, so `ANY /mcp/{server}` — the
/// governed proxy, and the whole point of registering an upstream — would
/// never match a server by that name. Registering it would hand a tenant a
/// row it could read and delete but never actually call, so it is refused
/// at the one place that creates rows on this surface rather than left as a
/// silent dead end.
fn is_reserved_server_name(name: &str) -> bool {
    name == "servers"
}

/// The **stable, machine-readable code** a refusal on this surface carries
/// in `error.code`, beside the human-readable `error.message`.
///
/// **The code is the contract; the prose is not.** A client maps a refusal
/// to a sentence of its own — the marketplace's registration sheet, which
/// has ten validation literals of its own, is the first — and with prose
/// alone it would have to string-match English to tell "that name is taken
/// by a route" from "that host is not publicly routable". A code is what
/// makes the prose safe to reword. So these strings are append-only:
/// renaming one is a breaking API change, while every `message` beside them
/// stays free to change.
///
/// **What this set is, exactly:** every code a refusal rendered through
/// [`refused`] can carry. That is now every refusal on the surface *except*
/// its three **fixed-body** responses, which stay outside deliberately
/// because each has exactly one byte-identical body and nothing to narrow:
/// [`not_found`] (`not_found`, whose byte identity is itself a disclosure
/// guard), [`fleet_write_forbidden`] (`forbidden`) and
/// [`store_unavailable`] (`registration_store_unavailable`).
///
/// The fourth class used to be outside it and now is not: a request whose
/// **body never got as far as a handler** is refused by axum's `Json`
/// extractor, and axum renders those as bare `text/plain` with no envelope
/// and no code at all — `422` for a missing or mistyped field, `400` for
/// malformed JSON or an unreadable one, `415` for the wrong content type,
/// `413` for a body over `DefaultBodyLimit`. A missing required field is
/// the likeliest refusal a new client meets, so leaving the one contract
/// this task exists to provide absent at exactly that point would be a
/// contract that fails where it is most used. [`JsonBody`] is the extractor
/// that gives them this envelope, and [`json_body_refusal`] carries what
/// went wrong twice while adding it.
///
/// Within the validation codes, the set is the **complete** one and is
/// deliberately *not* padded out to the marketplace's ten literals. Those
/// are that client's user-facing vocabulary; a code synapse never emits
/// would read to the next person as a contract and would be dead the day it
/// was written. The converse also binds, and cost one review finding: a
/// branch that *does* refuse with a message of its own earns its own code,
/// or the code is less informative than the prose it exists to replace —
/// which is how [`RefusalCode::UpstreamHostNotDnsName`] came to be split
/// out of [`RefusalCode::UpstreamHostNotPublic`].
///
/// **No code — and nothing in the message beside it — may carry a
/// credential or any part of one.** The property is inherited rather than
/// re-established here, and a new variant must not break it:
/// `validate_outbound_headers` reports the offending header *name* only and
/// never its value — even its two value-shaped failures contribute only the
/// name plus a fixed string, since `http` 1.4.2's `InvalidHeaderValue`
/// renders as "failed to parse header value" — and `validate_upstream_url`
/// refuses a URL carrying userinfo before any message on this surface
/// quotes a host. The deserialization codes above are where that rule bites
/// hardest, and why their messages are fixed strings rather than axum's:
/// see [`json_body_refusal`].
///
/// Carried in `error.code` rather than in a new top-level field because
/// that is already where this surface's stable codes live —
/// `registration_lease_elapsed` among them — and where `error.rs` puts the
/// code on every `GatewayError`. A second channel would leave `error.code`
/// saying `invalid_request` on exactly the refusals a client needs to tell
/// apart. `error.type` stays the broad class, as it already does on this
/// surface's `409` (`conflict`); `code` is what narrows within it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefusalCode {
    /// `is_valid_server_name` refused the name.
    InvalidServerName,
    /// [`is_reserved_server_name`]: well-formed, but it would shadow one of
    /// this router's own static segments.
    ReservedServerName,
    /// `validate_upstream_url` refused the URL for a reason **other than
    /// its scheme** — userinfo, fragment, backslash, whitespace, control
    /// characters, an empty host, or an unparseable remainder. All one code
    /// because what a caller can do about any of them is the same: send a
    /// different URL.
    ///
    /// A scheme failure is deliberately *not* here: see
    /// [`RefusalCode::UpstreamNotHttps`].
    ///
    /// Also the code for the two *malformed-URL* arms of
    /// [`tenant_facing_host_policy`], so that one condition answers one code
    /// whichever validator happens to catch it first. Both are unreachable
    /// today — the shared validator parses the URL and rejects an empty host
    /// before the policy ever runs — and both are kept as a defence rather
    /// than an assertion that they cannot happen.
    InvalidUpstreamUrl,
    /// The URL does not use `https`, whichever validator noticed.
    ///
    /// Two arms answer it, and they must: [`tenant_facing_host_policy`]
    /// refuses a well-formed `http://` URL, and `validate_upstream_url`
    /// refuses a scheme it does not recognise at all (`ftp://`, or no
    /// scheme). Routing only the first one here would mean
    /// `http://crm.example.com/mcp` answered "use https" while
    /// `ftp://crm.example.com/mcp` answered the generic URL code, so a
    /// client mapping `upstream_not_https` to "use an https:// URL" would
    /// miss the case that needs the sentence most. [`upstream_url_code`] is
    /// where that is decided.
    UpstreamNotHttps,
    /// [`tenant_facing_host_policy`]: the host is an **IP literal** rather
    /// than a DNS name — of any range, public ones included, because the
    /// rule is "name a DNS host" and an IP literal is refused outright
    /// rather than range-checked (see that function for why).
    ///
    /// Split out from [`RefusalCode::UpstreamHostNotPublic`] rather than
    /// folded into it: the two arms already carry distinct messages, so one
    /// code for both would have made the code **less informative than the
    /// prose it exists to replace**, and would have had a client tell the
    /// truth-averse story that `https://8.8.8.8/mcp` is "not publicly
    /// routable".
    UpstreamHostNotDnsName,
    /// [`tenant_facing_host_policy`]: the host is a DNS name, but not a
    /// publicly routable one — `localhost`, or one of
    /// [`NON_PUBLIC_HOST_SUFFIXES`].
    UpstreamHostNotPublic,
    /// `validate_outbound_headers` refused a header **name**, or a value it
    /// described without quoting.
    InvalidOutboundHeaders,
    /// The request body did not deserialize because a required field is
    /// missing or a field has the wrong type — axum's
    /// `JsonRejection::JsonDataError`, a `422`. See [`json_body_refusal`].
    InvalidRequestBody,
    /// The request body is not valid JSON at all — axum's
    /// `JsonRejection::JsonSyntaxError`, a `400`, and the catch-all for any
    /// future rejection variant. See [`json_body_refusal`].
    MalformedRequestBody,
    /// The request did not declare `Content-Type: application/json` — axum's
    /// `JsonRejection::MissingJsonContentType`, a `415`. See
    /// [`json_body_refusal`].
    UnsupportedMediaType,
    /// The body exceeded the maximum axum will buffer — `DefaultBodyLimit`,
    /// 2 MB unless a route overrides it, and this router does not. A `413`.
    ///
    /// Its own code because the remedy is *send less*, and nothing else here
    /// says that: a body over the limit is often perfectly valid JSON, so
    /// reporting it as malformed sends a client to debug a payload that was
    /// never the problem. See [`json_body_refusal`] for how it is told apart
    /// from the read failure below, which shares one axum variant with it.
    RequestBodyTooLarge,
    /// The body could not be read to completion for a reason that is not the
    /// limit — a client that went away mid-body, a transport fault. A `400`,
    /// as axum answers it.
    ///
    /// Also the code for any **future** `JsonRejection` variant: see
    /// [`json_body_refusal`]'s catch-all.
    RequestBodyUnreadable,
    /// `register_scoped_detailed` refused the registration after this
    /// surface's own validators accepted it — the drift detector described
    /// in the comment at [`register_mcp_server`]'s call site;
    /// [`update_in_scope`] maps the same outcome identically.
    ///
    /// **Unreachable today**, and deliberately kept: `register_scoped_detailed`
    /// checks `scope.validate()`, `is_valid_server_name`,
    /// `validate_upstream_url` and `validate_outbound_headers`, and this
    /// surface establishes all four before calling it — a non-fleet scope
    /// from [`writable_scope`] (whose components `scope_from_ctx` never
    /// leaves empty), and the other three through [`validated_upstream_url`],
    /// which hands back the canonical URL that is what gets written. It
    /// exists for the *first rule the registry grows that this surface does
    /// not mirror*, which is the whole reason the call site reads the
    /// outcome enum instead of a `bool`.
    ///
    /// **The one code here that is deliberately not specific**, and the
    /// reason it keeps the generic `invalid_request` string it has always
    /// returned: the outcome enum says the registry refused the row, not
    /// which rule it applied, so synapse cannot narrow it honestly. A client
    /// cannot map this one to a sentence and must fall back to the prose.
    /// It is listed here all the same, so that the set above is the whole
    /// set rather than the whole set minus one literal somewhere else.
    InvalidRegistration,
    /// [`lease_elapsed`]: a resume whose lease elapsed while the row was
    /// not serving — a pause, or any other masking state a lease outlived.
    /// The one refusal made on the row's account rather than the body's,
    /// and so the one that is a `409` rather than a `400`.
    RegistrationLeaseElapsed,
}

impl RefusalCode {
    /// The wire string. Stable — see this type's own doc.
    fn code(self) -> &'static str {
        match self {
            Self::InvalidServerName => "invalid_server_name",
            Self::ReservedServerName => "reserved_server_name",
            Self::InvalidUpstreamUrl => "invalid_upstream_url",
            Self::UpstreamNotHttps => "upstream_not_https",
            Self::UpstreamHostNotDnsName => "upstream_host_not_dns_name",
            Self::UpstreamHostNotPublic => "upstream_host_not_public",
            Self::InvalidOutboundHeaders => "invalid_outbound_headers",
            Self::InvalidRequestBody => "invalid_request_body",
            Self::MalformedRequestBody => "malformed_request_body",
            Self::UnsupportedMediaType => "unsupported_media_type",
            Self::RequestBodyTooLarge => "request_body_too_large",
            Self::RequestBodyUnreadable => "request_body_unreadable",
            Self::InvalidRegistration => "invalid_request",
            Self::RegistrationLeaseElapsed => "registration_lease_elapsed",
        }
    }

    /// The status the code is rendered with.
    ///
    /// Most refusals blame the request body and are a `400`. Four are not,
    /// and **each answers the status that refusal answered before it had a
    /// code** — the envelope was this task's job, deciding afresh what
    /// status any of them deserves was not:
    ///
    /// - `409` — the lease blames the **row**, not the body.
    /// - `422` — axum's, for a body that is syntactically valid JSON but
    ///   semantically wrong.
    /// - `415` — axum's, for a body sent without
    ///   `Content-Type: application/json`.
    /// - `413` — axum's, for a body over `DefaultBodyLimit`.
    ///
    /// That claim was **false for one release of this code**, and the way it
    /// went false is worth keeping: enveloping the body rejections routed
    /// the `413` through a catch-all arm, silently downgrading it to a `400`
    /// that told the caller to fix its JSON. A claim of the form "nothing
    /// changed" has to be checked against each case it quantifies over, and
    /// this one was not. See [`json_body_refusal`].
    ///
    /// Exhaustive on purpose — no `_` arm — so that a new variant must
    /// state its status rather than silently inherit `400`.
    fn status(self) -> StatusCode {
        match self {
            Self::InvalidServerName
            | Self::ReservedServerName
            | Self::InvalidUpstreamUrl
            | Self::UpstreamNotHttps
            | Self::UpstreamHostNotDnsName
            | Self::UpstreamHostNotPublic
            | Self::InvalidOutboundHeaders
            | Self::MalformedRequestBody
            | Self::RequestBodyUnreadable
            | Self::InvalidRegistration => StatusCode::BAD_REQUEST,
            Self::InvalidRequestBody => StatusCode::UNPROCESSABLE_ENTITY,
            Self::UnsupportedMediaType => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::RequestBodyTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::RegistrationLeaseElapsed => StatusCode::CONFLICT,
        }
    }

    /// The broad class, which is what `error.type` has always carried on
    /// this surface; [`RefusalCode::code`] is what narrows within it.
    /// Exhaustive for the same reason [`RefusalCode::status`] is.
    fn error_type(self) -> &'static str {
        match self {
            Self::InvalidServerName
            | Self::ReservedServerName
            | Self::InvalidUpstreamUrl
            | Self::UpstreamNotHttps
            | Self::UpstreamHostNotDnsName
            | Self::UpstreamHostNotPublic
            | Self::InvalidOutboundHeaders
            | Self::MalformedRequestBody
            | Self::RequestBodyUnreadable
            | Self::InvalidRegistration => "invalid_request",
            Self::InvalidRequestBody => "unprocessable_entity",
            Self::UnsupportedMediaType => "unsupported_media_type",
            Self::RequestBodyTooLarge => "payload_too_large",
            Self::RegistrationLeaseElapsed => "conflict",
        }
    }

    /// The next variant in declaration order, or `None` at the end.
    ///
    /// Exists only so the tests can walk **every** variant without a
    /// hand-written array: `rustc` requires an arm here for each one, so a
    /// code added to this enum cannot slip past the suite unnoticed — which
    /// a bare `[RefusalCode; N]` allowed, the same gap a review found in
    /// `Visibility::ALL`. Honest about its limit: the compiler forces an
    /// *arm*, and a new arm written as a second `None` terminator would
    /// still leave its variant off the walk. Nothing short of a derive macro
    /// closes that, and being sent here to write the arm is the point.
    ///
    /// `#[cfg(test)]` because nothing in the module needs it — so the tie
    /// binds under `cargo test` and `clippy --all-targets`, which is where
    /// it has to bind, and does not leave dead code in a release build.
    #[cfg(test)]
    fn next(self) -> Option<Self> {
        match self {
            Self::InvalidServerName => Some(Self::ReservedServerName),
            Self::ReservedServerName => Some(Self::InvalidUpstreamUrl),
            Self::InvalidUpstreamUrl => Some(Self::UpstreamNotHttps),
            Self::UpstreamNotHttps => Some(Self::UpstreamHostNotDnsName),
            Self::UpstreamHostNotDnsName => Some(Self::UpstreamHostNotPublic),
            Self::UpstreamHostNotPublic => Some(Self::InvalidOutboundHeaders),
            Self::InvalidOutboundHeaders => Some(Self::InvalidRequestBody),
            Self::InvalidRequestBody => Some(Self::MalformedRequestBody),
            Self::MalformedRequestBody => Some(Self::UnsupportedMediaType),
            Self::UnsupportedMediaType => Some(Self::RequestBodyTooLarge),
            Self::RequestBodyTooLarge => Some(Self::RequestBodyUnreadable),
            Self::RequestBodyUnreadable => Some(Self::InvalidRegistration),
            Self::InvalidRegistration => Some(Self::RegistrationLeaseElapsed),
            Self::RegistrationLeaseElapsed => None,
        }
    }

    /// Every variant, in declaration order, walked through
    /// [`RefusalCode::next`].
    #[cfg(test)]
    fn all() -> impl Iterator<Item = Self> {
        std::iter::successors(Some(Self::InvalidServerName), |code| code.next())
    }
}

/// A refusal: its stable [`RefusalCode`] and the prose that accompanies it.
///
/// Carries the message as an owned `String` because several of them are
/// formatted with the offending name or host. Deriving `Debug` is safe
/// here, unlike on [`RegisterRequest`] and [`UpdateRequest`] — which carry
/// outbound header values and so have hand-written redacting impls
/// instead: a `Refusal` holds no header value at all, by the rule stated on
/// [`RefusalCode`].
#[derive(Clone, Debug, PartialEq, Eq)]
struct Refusal {
    code: RefusalCode,
    message: String,
}

impl Refusal {
    fn new(code: RefusalCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Host suffixes a tenant-registered upstream may never name, matched
/// against the lowercased host. `localhost` is checked separately, as a
/// whole host rather than a suffix.
const NON_PUBLIC_HOST_SUFFIXES: [&str; 4] = [".local", ".internal", ".svc", ".localhost"];

/// The tenant-facing URL policy, applied **on top of**
/// `validate_upstream_url` and **only** on this surface.
///
/// `validate_upstream_url` deliberately accepts `http://` and any host,
/// because operator fleet seeds and CRDs legitimately point at
/// `http://erp-mcp.internal:8080/mcp` inside the cluster — and every
/// operator path shares that validator. A tenant-supplied URL is a
/// different thing: the gateway dials it from the gateway's own network
/// position with the gateway's identity headers injected, so an
/// unrestricted host lets a tenant reach cloud metadata
/// (`http://169.254.169.254/…`) or in-cluster services
/// (`*.svc.cluster.local`) that the tenant could never reach itself. The
/// restriction therefore lives here, at the one route that accepts a
/// tenant's URL, rather than in the shared validator.
///
/// Two rules, matching the policy the marketplace's own `validateMcpServer`
/// has enforced since BYO-MCP shipped:
///
/// - **`https` only.** A customer MCP server is on the public internet;
///   plaintext would put its credential on the wire.
/// - **A DNS name, not an IP literal, and not a non-public suffix.** An IP
///   literal is refused outright rather than range-checked: the ranges worth
///   blocking (loopback, link-local, RFC1918, CGNAT, IPv6 ULA and
///   IPv4-mapped forms) are numerous and easy to get subtly wrong, while a
///   legitimate customer server has a name.
///
/// **Known residual risk, deliberately not closed here:** this is a
/// parse-time check, so a public DNS name that resolves to a private address
/// still passes (DNS rebinding). Closing that needs enforcement at
/// resolution time in the dialler, which is not this route's code. The
/// marketplace's equivalent check has the same gap, so this is parity, not a
/// regression.
fn tenant_facing_host_policy(canonical_url: &str) -> Result<(), Refusal> {
    url::Url::parse(canonical_url)
        .map_err(|e| {
            Refusal::new(
                RefusalCode::InvalidUpstreamUrl,
                format!("invalid upstream url: {e}"),
            )
        })
        .and_then(|parsed| match parsed.scheme() {
            "https" => match parsed.host() {
                Some(url::Host::Domain(domain)) => Ok(domain.to_ascii_lowercase()),
                Some(_) => Err(Refusal::new(
                    RefusalCode::UpstreamHostNotDnsName,
                    "upstream url must name a DNS host, not an IP address",
                )),
                None => Err(Refusal::new(
                    RefusalCode::InvalidUpstreamUrl,
                    "upstream url must have a non-empty host",
                )),
            },
            _ => Err(Refusal::new(
                RefusalCode::UpstreamNotHttps,
                "upstream url must use https on a tenant-registered server",
            )),
        })
        .and_then(|host| {
            match host == "localhost"
                || NON_PUBLIC_HOST_SUFFIXES
                    .iter()
                    .any(|suffix| host.ends_with(suffix))
            {
                true => Err(Refusal::new(
                    RefusalCode::UpstreamHostNotPublic,
                    format!("upstream host {host:?} is not publicly routable"),
                )),
                false => Ok(()),
            }
        })
}

/// Which code a `validate_upstream_url` rejection answers: the scheme is
/// the one class of failure that has its own remedy, so a URL that is not
/// `https://` answers [`RefusalCode::UpstreamNotHttps`] and everything else
/// answers [`RefusalCode::InvalidUpstreamUrl`].
///
/// **Decided from the raw URL, never from the message.** The validator
/// reports its failures as one `anyhow` chain, so which `ensure!` fired is
/// not recoverable downstream — and string-matching a message to pick a
/// code would reintroduce the exact coupling the codes exist to remove.
/// Testing the scheme here instead is independent of the prose.
///
/// `trim()` because `validate_upstream_url` trims before it inspects
/// anything, so `" https://crm.example.com/mcp"` is a URL it accepts and
/// this must not call it schemeless.
///
/// **`UpstreamNotHttps` is claimed only when the scheme is the rule that
/// actually fired**, and `InvalidUpstreamUrl` covers everything else — the
/// conservative direction, because the scheme code is the one that makes a
/// client say something specific ("use an https:// address") and therefore
/// the one that can be specifically wrong.
///
/// Getting that boundary right took three passes and each failure had the
/// same shape — a code naming a different rule from the message beside it:
///
/// - `""`, and any whitespace-only spelling, is **absent**, not plaintext.
///   The message is "upstream url must not be empty"; "use an https://
///   address" would be said to a caller who sent no address.
/// - `"\u{1}https://crm.example.com/mcp"` **is** https. The message is
///   "must not contain control characters", and the junk in front only
///   fools a prefix test.
/// - `"ftp://crm.example.com/m cp"` is refused for its **whitespace**, not
///   its scheme — the validator's whitespace guard runs first. A previous
///   round of this function asserted `upstream_not_https` here and defended
///   it as "the scheme is the first thing that caller has to fix"; that was
///   simply wrong about which guard fires, and is the reason this is now
///   expressed as "did the scheme check even run" rather than as a list of
///   exceptions to it.
///
/// So: the scheme code requires both that `validate_upstream_url` reached
/// its scheme check ([`reaches_scheme_check`]) and that the URL presents
/// neither recognised scheme — which is exactly that check's own condition,
/// so the code and the message now name one rule between them.
///
/// A plain `http://` URL never arrives here at all: `validate_upstream_url`
/// accepts it and [`tenant_facing_host_policy`] is what refuses it, with
/// this same code. An `http://` URL that fails *some other* guard
/// (`http://user:pass@…`) is reported for that guard, and its caller meets
/// the scheme refusal on the next attempt — two steps, each one honest.
fn upstream_url_code(raw: &str) -> RefusalCode {
    let trimmed = raw.trim().as_bytes();
    let presents_a_recognised_scheme = |prefix: &[u8]| {
        trimmed.len() >= prefix.len() && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix)
    };
    match reaches_scheme_check(raw)
        && !presents_a_recognised_scheme(b"https://")
        && !presents_a_recognised_scheme(b"http://")
    {
        true => RefusalCode::UpstreamNotHttps,
        false => RefusalCode::InvalidUpstreamUrl,
    }
}

/// Whether `validate_upstream_url` got as far as inspecting the scheme:
/// the four guards it applies first, in its order — control characters
/// (tab excepted), emptiness after trimming, whitespace or control
/// anywhere, then a fragment or backslash.
///
/// **`synapse_mcp::registry`'s `validate_upstream_url` is the source of
/// truth and this is a second reading of the same rules** — normally the
/// defect this module's doc warns about. It is tolerable here, and only
/// here, because this function never accepts or rejects anything: it runs
/// exclusively on URLs the real validator has already refused, and the
/// worst a drift can do is pick the less apt of two refusal codes. It can
/// never make the gate laxer. Each guard has its own case in
/// `the_scheme_code_is_claimed_only_when_the_scheme_is_the_reported_problem`,
/// so a reordering there fails a test here rather than shipping a code that
/// contradicts its own message.
fn reaches_scheme_check(raw: &str) -> bool {
    let trimmed = raw.trim();
    !raw.chars().any(|c| c.is_control() && c != '\t')
        && !trimmed.is_empty()
        && !trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        && !trimmed.contains(['#', '\\'])
}

/// Validate a registration's `name`/`url`/`headers` with
/// `synapse_mcp::registry`'s own validators plus this surface's
/// [`tenant_facing_host_policy`], and return the canonical upstream URL
/// `validate_upstream_url` produced. The error is a [`Refusal`]: a stable
/// [`RefusalCode`] a client can map, plus a human-readable reason safe to
/// return to the caller — these validators report offending header *names*
/// and parse failures only, never a raw header value (see
/// `validate_outbound_headers`' own doc).
///
/// **The codes are assigned here, one per arm, rather than derived from the
/// messages.** Each arm of this chain is one of the marketplace's own
/// validation categories, and which arm refused is knowable here and
/// nowhere downstream.
///
/// Takes the three fields rather than a request struct so that `POST` and
/// `PUT` — whose bodies differ in everything else — are validated by one
/// function and cannot drift. A URL `PUT` accepted but `POST` would not is
/// an SSRF reachable through the second route only; a *code* `PUT` answered
/// and `POST` did not would send the client back to string-matching prose
/// on one of the two routes.
fn validated_upstream_url(
    name: &str,
    url: &str,
    headers: &HashMap<String, String>,
) -> Result<String, Refusal> {
    is_valid_server_name(name)
        .then_some(())
        .ok_or_else(|| Refusal::new(RefusalCode::InvalidServerName, "invalid mcp server name"))
        .and_then(|()| {
            is_reserved_server_name(name)
                .then(|| {
                    Refusal::new(
                        RefusalCode::ReservedServerName,
                        format!("mcp server name {name:?} is reserved"),
                    )
                })
                .map_or(Ok(()), Err)
        })
        .and_then(|()| {
            validate_upstream_url(url)
                .map_err(|e| Refusal::new(upstream_url_code(url), e.to_string()))
        })
        .and_then(|url| tenant_facing_host_policy(&url).map(|()| url))
        .and_then(|url| {
            validate_outbound_headers(headers)
                .map(|()| url)
                .map_err(|e| Refusal::new(RefusalCode::InvalidOutboundHeaders, e.to_string()))
        })
}

fn scoped_registration(scope: &McpScope, url: String, req: RegisterRequest) -> ScopedRegistration {
    ScopedRegistration {
        scope: scope.clone(),
        name: req.name,
        url,
        // Left unnormalized on purpose: `register_scoped` runs
        // `normalize_policy` itself, and duplicating it here is one more
        // place for the two to drift.
        policy: req.policy,
        // Taken from the body, never inherited. A `POST` over a name whose
        // previous row was deregistered finds a `Shadowed` tombstone that
        // *did* retain the old flag, and this row replaces it outright — a
        // re-registration is a fresh declaration, not an amendment to the
        // one the tenant deleted.
        read_only: req.read_only,
        headers: req.headers,
        visibility: Visibility::Visible,
        source: RegistrationSource::Runtime,
        expires_at: expiry_from_ttl_secs(req.ttl_seconds),
    }
}

/// `POST /mcp/servers` — register an upstream under the caller's verified
/// scope.
async fn register_mcp_server(
    State(state): State<SelfServiceState>,
    headers: HeaderMap,
    extensions: Extensions,
    JsonBody(req): JsonBody<RegisterRequest>,
) -> Response {
    let (ctx, _request_id) =
        stamped_ctx_from_extensions(&extensions, &headers, &state.gateway.default_tenant);
    match writable_scope(&ctx) {
        None => fleet_write_forbidden(),
        Some(scope) => match validated_upstream_url(&req.name, &req.url, &req.headers) {
            Err(refusal) => refused(&refusal),
            Ok(url) => {
                let name = req.name.clone();
                // `register_scoped_detailed`, not `register_scoped`: the
                // `bool` conflates a rejected input with a store outage, and
                // the only way to tell them apart from out here was to argue
                // that every caller-controlled rejection had already been
                // pre-checked above. The argument was true when written and
                // that is not good enough — it is the same arrangement that
                // produced three shipped status-misattribution bugs on this
                // branch, and the first validation rule `register_scoped`
                // grows that this handler does not mirror turns a bad
                // payload into a `503` claiming the database is down. Asking
                // the registration itself cannot drift. Memory is unchanged
                // on either failure (write-through, not write-behind), so
                // neither may answer success. Same three-way mapping as the
                // fleet-facing `POST /internal/mcp/servers`.
                match state
                    .registry
                    .register_scoped_detailed(scoped_registration(&scope, url.clone(), req))
                    .await
                {
                    RegisterOutcome::Registered => registered(&scope, &name, &url),
                    RegisterOutcome::Invalid => invalid_registration(),
                    RegisterOutcome::StoreUnavailable => store_unavailable(),
                }
            }
        },
    }
}

/// `GET /mcp/servers/{name}` — resolve one registration through the
/// caller's scope, walking the ancestor chain (workspace → tenant → fleet)
/// exactly as the governed data plane does.
///
/// Gated by `AccessPolicy::allows_mcp_server` as well as scope, so this
/// route cannot become a way around the RBAC filter `list_mcp_servers`
/// applies to the catalog. An RBAC denial returns the *same*
/// [`not_found`] body an unregistered name does: a distinct `403` would
/// confirm that the name exists somewhere the caller may not see.
///
/// What the `200` body contains depends on whether the entry resolved at
/// the caller's own scope or at an ancestor's — see [`found`]. Outbound
/// `headers` are never included either way: they are upstream credentials,
/// and this surface has no reason to read them back out.
///
/// **A second lookup runs when the chain walk finds nothing**, and only
/// then: a row the caller has **paused** at its own exact scope comes back
/// as a `200` with `enabled: false` (see [`paused_at_own_scope`]). Without
/// it, `Visibility::Disabled` would be a write-only state — `PUT` can set
/// it, and nothing could observe it, because a masking row terminates the
/// ancestor walk with `None` and so is invisible to every resolving read.
/// A customer could then neither see nor un-pause what it could not see.
///
/// A `Shadowed` tombstone keeps answering `404`. A deletion is not a pause,
/// and that distinction is the whole reason the two states are separate:
/// reporting a deleted server as one that merely exists-but-is-off would
/// make `DELETE` look reversible through this route.
async fn get_mcp_server(
    State(state): State<SelfServiceState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    extensions: Extensions,
) -> Response {
    let (ctx, _request_id) =
        stamped_ctx_from_extensions(&extensions, &headers, &state.gateway.default_tenant);
    let tenant = rbac_tenant(&ctx, &state.gateway.default_tenant);
    let scope = scope_from_ctx(&ctx);
    let now = Utc::now();
    // Evaluated at most once, on whichever of the two lookups finds a row:
    // an RBAC denial must answer exactly the `not_found` an unregistered
    // name does, on both paths, or a paused row would be the one place on
    // this surface where the filter could be told apart from absence.
    let rbac_allows = || {
        state
            .gateway
            .snapshot()
            .access_policy
            .allows_mcp_server(&ctx, &tenant, &name)
    };
    let valid_name = is_valid_server_name(&name);
    let resolved = valid_name
        .then(|| {
            state
                .registry
                .resolve_scoped_detailed_at(&scope, &name, now)
        })
        .flatten()
        .filter(|_| rbac_allows());
    match resolved {
        Some(resolved) => found(&name, &resolved, &scope),
        None => match valid_name
            .then(|| paused_at_own_scope(&state.registry, &scope, &name, now))
            .flatten()
            .filter(|_| rbac_allows())
        {
            Some(row) => paused(&name, &row),
            None => not_found(),
        },
    }
}

/// The caller's **own** paused row, or `None`.
///
/// Three parts, each doing something a reader should not have to infer:
///
/// - **Which scopes count as the caller's own** ([`own_tenant_chain`]): the
///   caller's exact scope first, then its tenant scope. A workspace caller
///   must be able to see a row paused at its own tenant, because the live
///   read discloses across the whole tenant for a reason that applies here
///   unchanged — `x-synapse-workspace` is never verified, so a
///   workspace-exact boundary is bypassed by dropping a header (see
///   [`discloses_full_detail`]). A fleet-resolving caller has **no** own
///   scopes at all, which is the disclosure guard: `GET` carries no fleet
///   guard, deliberately, so an unidentified caller does reach this code,
///   and without that emptiness it would read an operator's paused fleet
///   row in full, `url` and all.
/// - **Only the first row the chain finds** is considered, which is what
///   keeps masking intact: a workspace tombstone over a paused tenant row
///   must stay a `404`, not report the tenant's pause, exactly as
///   resolution would stop at the tombstone.
/// - **`Visibility::Disabled` specifically**, not
///   [`Visibility::masks_parent_scope`]: a `Shadowed` tombstone masks too
///   and must keep answering `404` (see [`get_mcp_server`]). This is the
///   one place on this surface where the two masking states are
///   deliberately not treated alike, so the predicate every other reader
///   was told to share is the wrong tool here.
///
/// **Ownership is established by the lookup, not by a comparison.**
/// `McpRegistry::registration_at_scope` returns only rows at the scope it
/// was asked for, and stamps that same scope onto what it returns, so a
/// `discloses_full_detail(&row.scope, scope)` here would compare a value
/// with itself and reduce to `scope.tenant.is_some()` — correct, but a
/// tautology wearing an ownership comparison's clothes, which is how this
/// first shipped. [`own_tenant_chain`] states the surviving half directly.
/// If that method ever returns the *stored* scope instead, or the registry
/// grows key normalisation, a real comparison has to come back — and
/// `the_own_tenant_chain_is_exactly_what_full_detail_would_disclose` is the
/// test that ties the two together so the change is not silent.
fn paused_at_own_scope(
    registry: &McpRegistry,
    scope: &McpScope,
    name: &str,
    now: DateTime<Utc>,
) -> Option<ScopedRegistration> {
    own_tenant_chain(scope)
        .iter()
        .find_map(|level| registry.registration_at_scope(level, name, now))
        .filter(|row| row.visibility == Visibility::Disabled)
}

/// The scopes whose rows are the caller's **own**, most specific first:
/// `scope` itself, then its tenant scope when `scope` names a workspace.
///
/// Empty for a fleet-resolving caller — a caller with no verified tenant
/// owns nothing, and an operator's fleet row is never its own. That
/// emptiness is load-bearing on this surface's disclosure rule rather than
/// a degenerate case: see [`paused_at_own_scope`].
///
/// Deliberately **not** `McpRegistry`'s ancestor chain, which ends at the
/// fleet: inheriting an operator's row is what that chain is for, and
/// owning one is what this is for.
fn own_tenant_chain(scope: &McpScope) -> Vec<McpScope> {
    match (&scope.tenant, &scope.workspace) {
        (None, _) => Vec::new(),
        (Some(_), None) => vec![scope.clone()],
        (Some(tenant), Some(_)) => vec![scope.clone(), McpScope::tenant(tenant)],
    }
}

/// `PUT /mcp/servers/{name}` — update the `url`, and optionally the
/// `policy` and `headers`, of a row the caller owns **at its own exact
/// scope**, without destroying it.
///
/// The route a credential rotation goes through, and the only one that can
/// pause a server. Four properties, in the order the handler establishes
/// them:
///
/// - **A fleet-resolving caller is refused** with the same `403` `POST` and
///   `DELETE` give, before the name is inspected, for the reason this
///   module's doc gives at length.
/// - **The row must exist at the caller's exact scope.** Checked *before*
///   the body is validated, so that a caller who does not own the name
///   learns nothing from the shape of the refusal — an inherited fleet
///   seed, another tenant's row, a malformed name and a name nobody ever
///   registered all answer the one [`not_found`] body. An update that fell
///   back to the ancestor chain would let a tenant convert an inherited
///   operator seed into a row of its own by `PUT`ting over it, which is a
///   creation and not an update.
/// - **The body is validated exactly as `POST`'s is**, through the shared
///   [`validated_upstream_url`] — `tenant_facing_host_policy` included, or
///   this route would be an SSRF the `POST` guard does not cover.
/// - **What the body does not supply is carried forward**: the row's
///   `visibility` unless `enabled` says otherwise, its `headers`/`policy`
///   unless the body contains them, its `source` always, and its
///   `expires_at` **except on a pause, which clears it** — see
///   [`updated_registration`] for why a non-serving row may not keep a
///   lease. See [`UpdateRequest`] for why `enabled` is optional rather
///   than defaulting to `true`, and why a write-only `headers` cannot have
///   a replace semantic.
///
/// **Every transition this route writes leaves the row either serving or
/// masking.** A row that is neither — a `Visible` row whose lease has
/// already elapsed — does not merely fail to work: resolution walks *past*
/// it to the parent scope, so the tenant is dialled at the operator's
/// upstream with the operator's credentials, and the next sweep deletes the
/// row and its retained credential. Two things hold the invariant up, at
/// the source and at the boundary: a row written as `Disabled` carries no
/// `expires_at` at all ([`updated_registration`]), and a resume that would
/// nonetheless produce an expired `Visible` row is refused with
/// [`lease_elapsed`] ([`serves_or_masks`]).
///
/// `204`/`400`/`503` come from [`RegisterOutcome`], mapped exactly as
/// `register_mcp_server` maps them, plus the `409` above; `204` rather than
/// `POST`'s `201` because nothing was created and the caller already knows
/// the name it addressed.
///
/// **Read-then-write, deliberately.** The row is re-written whole by
/// `register_scoped_detailed` rather than having its visibility flipped in
/// place — no such operation exists on `McpRegistry`, and none is being
/// added — so a concurrent write to the same `(scope, name)` is
/// last-writer-wins. That is this whole surface's documented behaviour
/// (`register_scoped` is an upsert, and the conformance suite's 16-racer
/// case asserts it as correct), not an accident to be repaired here with
/// optimistic concurrency.
async fn update_mcp_server(
    State(state): State<SelfServiceState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    extensions: Extensions,
    JsonBody(req): JsonBody<UpdateRequest>,
) -> Response {
    let (ctx, _request_id) =
        stamped_ctx_from_extensions(&extensions, &headers, &state.gateway.default_tenant);
    match writable_scope(&ctx) {
        None => fleet_write_forbidden(),
        Some(scope) => update_in_scope(&state.registry, &scope, &name, req).await,
    }
}

/// [`update_mcp_server`]'s body once the caller's writable scope is known.
///
/// `registration_at_scope` rather than `resolve_scoped_detailed_at`: the
/// latter walks the ancestor chain, and — more to the point here — cannot
/// see a masking row at all, so a paused registration, the very row this
/// route exists to rotate a credential on, would be reported absent. See
/// that method's own doc.
async fn update_in_scope(
    registry: &McpRegistry,
    scope: &McpScope,
    name: &str,
    req: UpdateRequest,
) -> Response {
    let now = Utc::now();
    match registry.registration_at_scope(scope, name, now) {
        None => not_found(),
        // Validation runs over the **effective** row — the one about to be
        // written, carried-forward `headers` included — rather than over
        // the request body, because an absent `headers` means "keep" and it
        // is what gets stored that has to be valid. Re-validating a value
        // this surface already validated on the way in costs nothing and
        // refuses to carry forward one that some other writer left
        // malformed.
        //
        // **Known gap, both halves of it, and why neither is closed here.**
        // With `SYNAPSE_REGISTRY_ENCRYPTION_KEY` lost, a masking row is
        // retained with an *empty* header map (`registry`'s
        // `retain_if_masking`). A `PUT {"enabled": true}` then validates
        // that empty map — an empty map is valid — and writes a `Visible`
        // row that dials the tenant's own upstream unauthenticated while
        // answering `204`; a `PUT`/`DELETE` of any shape also re-encodes the
        // column from that empty map and destroys the recoverable
        // ciphertext. Refusing a write whose effective headers are empty
        // when the body supplied none would close the first half — except
        // that an empty header map is also an ordinary, supported
        // registration (`RegisterRequest::headers` is `#[serde(default)]`,
        // so `POST` with no credential at all is legitimate), and nothing
        // in a hydrated row distinguishes "never had headers" from "had
        // headers this process could not read". Such a rule therefore
        // refuses legitimate traffic: pausing a header-less server, rotating
        // its URL, and resuming it all stop working, which
        // `a_tenant_can_read_back_a_server_it_has_paused`,
        // `a_tombstoned_row_stays_invisible_to_get_while_a_paused_one_does_not`
        // and `an_update_of_a_tombstoned_row_leaves_it_tombstoned` all
        // demonstrate when it is applied. Closing either half needs the
        // "headers exist but could not be decoded" marker carried on the
        // row; until that exists, the retained log line's "restore the key
        // BEFORE any further write" is the whole mitigation. Do not weaken
        // the retention rule instead — retention is correct, and resolution
        // never reads a masking row's headers.
        //
        // **The marker-free alternative, and why it is worse rather than
        // merely insufficient.** Two independent readers of this gap have
        // reached for the same idea: skip the marker and smuggle a sentinel
        // entry into the substituted header map, so the row carries its own
        // "could not be decoded" flag with no new field anywhere. Do not.
        // `McpRegistry::deregister_scoped` copies `entry.upstream.headers`
        // into the tombstone it builds and upserts that, so the sentinel is
        // *persisted*, and persisted readable: in the clear with the key
        // unset, and under the current key if one was rotated in. (A `PUT`
        // writes the same map by the same route.) One `DELETE` therefore
        // converts a row
        // whose credential was unreadable-but-recoverable into one holding
        // permanently readable garbage, and the next reader of that column
        // has no way to tell the sentinel from a header a tenant chose. That
        // is a worse outcome than the gap, reached by a plausible fix, which
        // is why it is written down next to the gap rather than left to be
        // re-derived. The marker has to live outside the header map, on a
        // field that reading populates and writing never persists.
        //
        // (The weaker objection — that a resumed row would dial upstream
        // carrying a junk header — is true but secondary: it is one bad
        // request, where the above is irreversible data corruption.)
        Some(existing) => {
            let candidate = updated_registration(existing, req);
            match validated_upstream_url(name, &candidate.url, &candidate.headers) {
                Err(refusal) => refused(&refusal),
                // Never write a row that neither serves nor masks — see
                // [`serves_or_masks`] and [`updated_registration`]'s doc.
                Ok(_) if !serves_or_masks(&candidate, now) => lease_elapsed(),
                Ok(url) => match registry
                    .register_scoped_detailed(ScopedRegistration { url, ..candidate })
                    .await
                {
                    RegisterOutcome::Registered => StatusCode::NO_CONTENT.into_response(),
                    RegisterOutcome::Invalid => invalid_registration(),
                    RegisterOutcome::StoreUnavailable => store_unavailable(),
                },
            }
        }
    }
}

/// The visibility an update writes: the row's current one when the body
/// says nothing, and the requested one when it does.
///
/// A `None` that meant "enable" would make every credential rotation a
/// silent re-enable of a paused server — the one failure
/// [`UpdateRequest`]'s optional `enabled` exists to prevent — so the absent
/// case carries the current state forward *whatever it is*, a `Shadowed`
/// tombstone included. A tenant that deleted a server and then updates it
/// keeps a deleted server; re-creating one is `POST`'s job, which has
/// always been able to upsert over a tombstone at the caller's own scope.
fn requested_visibility(enabled: Option<bool>, current: Visibility) -> Visibility {
    match enabled {
        None => current,
        Some(true) => Visibility::Visible,
        Some(false) => Visibility::Disabled,
    }
}

/// `existing` with the update's `url` substituted, its `policy`/`headers`
/// substituted **only where the body supplied them** (see
/// [`UpdateRequest`]), the visibility [`requested_visibility`] settles, and
/// scope, name and `source` carried forward.
///
/// **A row written as [`Visibility::Disabled`] carries no `expires_at`**,
/// whatever the row being paused carried — the one field that is *not*
/// carried forward, and the exact decision
/// `McpRegistry::deregister_scoped` makes when it creates a tombstone from
/// a live entry. The reasoning is the same in both places and is worth
/// stating rather than inheriting:
///
/// - A non-serving row's lease has no consumer. Resolution stops at a
///   masking row before it ever looks at expiry
///   ([`Visibility::masks_parent_scope`] is checked first), so the TTL
///   measures nothing while the row is paused.
/// - Keeping it manufactures a row that neither serves nor masks. A pause
///   whose lease elapses, then `enabled: true`, would write an **expired
///   `Visible`** row: the resolver prunes it and walks on to the parent
///   scope, so the tenant is dialled at the operator's upstream with the
///   operator's credentials — while a `204` says the server was resumed —
///   and the next sweep deletes the row outright, taking the retained
///   credential with it.
/// - A replica whose build predates Task 1's sweep exemption deletes any
///   expired masking row regardless of what this build exempts, so a live
///   TTL on a pause is a mask with a timer on it across a rolling deploy.
///
/// Clearing it here rather than guarding the resume is what makes the
/// invariant [`update_mcp_server`] states hold at the source: **every
/// transition this route writes leaves the row either serving or masking.**
/// `update_in_scope` additionally refuses a resume of a row that is
/// *already* expired, which covers rows written before this rule existed.
///
/// The `url` here is the one straight off the wire;
/// [`update_in_scope`] replaces it with `validate_upstream_url`'s canonical
/// form before the row is written, having validated this whole value.
///
/// `policy` is left unnormalized for the same reason
/// [`scoped_registration`] leaves it so: `register_scoped` runs
/// `normalize_policy` itself.
fn updated_registration(existing: ScopedRegistration, req: UpdateRequest) -> ScopedRegistration {
    let visibility = requested_visibility(req.enabled, existing.visibility);
    let expires_at = match &visibility {
        Visibility::Disabled => None,
        _ => existing.expires_at,
    };
    ScopedRegistration {
        url: req.url,
        policy: req.policy.unwrap_or(existing.policy),
        read_only: req.read_only.unwrap_or(existing.read_only),
        headers: req.headers.unwrap_or(existing.headers),
        visibility,
        expires_at,
        ..existing
    }
}

/// Whether the row an update is about to write would be left **neither
/// serving nor masking**: a non-masking visibility whose lease has already
/// elapsed.
///
/// Only reachable for a row that was paused *before*
/// [`updated_registration`] started clearing `expires_at` on a pause (or
/// paused by some other writer that does not), and only on a resume — a
/// `Visible` row that was already expired is reported absent by
/// `registration_at_scope` and so answers `404` long before this. Refusing
/// is the honest answer: the lease elapsed while the server was not
/// serving, no value in the body can change that, and writing it anyway is
/// the re-pointing failure [`updated_registration`]'s doc describes.
/// `is_registration_expired` is `synapse_mcp`'s own boundary rather than a
/// second `now >= expires_at` written here, so this cannot drift from what
/// the resolver will conclude about the same row.
fn serves_or_masks(candidate: &ScopedRegistration, now: DateTime<Utc>) -> bool {
    candidate.visibility.masks_parent_scope() || !is_registration_expired(candidate, now)
}

/// `DELETE /mcp/servers/{name}` — tombstone a registration the caller's own
/// scope owns.
///
/// The status comes straight from [`DeregisterOutcome`], which is the only
/// place that can tell the three cases apart:
///
/// - `Tombstoned` → `204`.
/// - `NotRegistered` → the byte-identical `404`. This deliberately covers
///   both "nobody ever registered that name" and "the name resolves for you
///   only because an **ancestor** scope registered it": a distinct status
///   for the latter would tell a tenant that a scope above it holds that
///   name. Masking an inherited registration is a different capability
///   (`register_scoped(.., Shadowed)`) and is not offered here.
/// - `StoreUnavailable` → `503`, matching `POST`. The row is still live and
///   still routing traffic, so a `404` here would tell a tenant's
///   automation the registration is gone while it demonstrably is not.
///
/// Idempotent for the caller's own row: a second `DELETE` re-upserts the
/// tombstone and answers `204` again, rather than `404`.
async fn deregister_mcp_server(
    State(state): State<SelfServiceState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    extensions: Extensions,
) -> Response {
    let (ctx, _request_id) =
        stamped_ctx_from_extensions(&extensions, &headers, &state.gateway.default_tenant);
    // The fleet guard runs before the name is even inspected: an
    // unidentified caller must learn nothing from this route, not even
    // whether a name is well-formed.
    match writable_scope(&ctx) {
        None => fleet_write_forbidden(),
        Some(scope) => tombstone_in_scope(&state.registry, &scope, &name).await,
    }
}

/// The body of [`deregister_mcp_server`] once the caller's writable scope is
/// known.
///
/// **A malformed name is rejected before the registry is touched, and the
/// lookup's answer is *not* a foregone conclusion.** The tempting claim —
/// that such a name could never have been registered because
/// `register_scoped` applies the same check — is false, and the `PUT` side
/// of this surface proves it: `McpRegistry::hydrate` goes through
/// `insert_from_store`, and `apply_resync` through `entry_from`, and
/// neither runs `is_valid_server_name`, so a row named `x bad` loads
/// straight into memory from a store some other build wrote. That is what
/// `a_hydrated_row_whose_name_was_never_validated_is_refused_with_the_name_code`
/// pins for `PUT`, and the periodic re-sync makes it slightly worse: such a
/// row is re-inserted on every tick, so it cannot be cleared by waiting for
/// a restart.
///
/// The consequence here, stated plainly rather than implied: a hydrated
/// malformed-name row **cannot be deleted through this surface** — the
/// `404` below is what a tenant gets, whatever the registry holds. Whether
/// `DELETE` should instead be allowed to tombstone it is a separate
/// decision and is deliberately not taken here; `PUT`'s answer (refuse with
/// `invalid_server_name`) is not obviously the right one for a route whose
/// job is to make a row stop resolving.
async fn tombstone_in_scope(registry: &McpRegistry, scope: &McpScope, name: &str) -> Response {
    match is_valid_server_name(name) {
        false => not_found(),
        true => match registry.deregister_scoped(scope, name).await {
            DeregisterOutcome::Tombstoned => StatusCode::NO_CONTENT.into_response(),
            DeregisterOutcome::NotRegistered => not_found(),
            DeregisterOutcome::StoreUnavailable => store_unavailable(),
        },
    }
}

fn scope_json(scope: &McpScope) -> serde_json::Value {
    json!({ "tenant": scope.tenant, "workspace": scope.workspace })
}

fn registered(scope: &McpScope, name: &str, url: &str) -> Response {
    (
        StatusCode::CREATED,
        Json(json!({
            "name": name,
            "url": url,
            "scope": scope_json(scope),
        })),
    )
        .into_response()
}

/// Whether the caller may see a resolved row's full detail: **only when the
/// row is owned by the caller's own verified tenant** — the tenant scope
/// itself, or any workspace scope beneath it.
///
/// The boundary is the tenant, not the caller's exact scope, because
/// `ctx.workspace` is **never verified**: both `RequestCtx` construction
/// paths read it straight from `x-synapse-workspace`
/// (`auth.rs`'s `verified_request_ctx` as well as `legacy_request_ctx`), in
/// every auth mode. A workspace caller denied its own tenant's row could
/// therefore read that row by simply dropping the header and resolving as a
/// tenant caller, so a workspace-exact boundary buys no isolation and costs
/// real usability. Pinned by
/// `a_workspace_caller_and_the_same_caller_without_the_header_see_the_same_row`.
///
/// A `(None, _)` or `(_, None)` tenant pairing is always `false`, which
/// covers two distinct cases on purpose: a **fleet-owned row** is
/// operator-authored and never fully disclosed to anyone through this
/// route, and a **caller with no verified tenant** owns nothing it could be
/// shown. Matching `None == None` would have disclosed an operator's fleet
/// seed to a caller sending no `x-synapse-tenant` at all — `GET` carries no
/// fleet guard (deliberately, see this module's doc), so that pairing is
/// reachable.
fn discloses_full_detail(origin: &McpScope, caller_scope: &McpScope) -> bool {
    match (&origin.tenant, &caller_scope.tenant) {
        (Some(owner), Some(caller)) => owner == caller,
        _ => false,
    }
}

/// The `200` body, which depends on **who owns** the entry that resolved.
///
/// A row owned by the caller's own tenant comes back in full: its URL is the
/// tenant's own and returning it is the route's whole purpose. A row
/// inherited from outside the tenant — an operator's fleet seed — comes back
/// as its `name` and nothing more: `url`, `policy` and `source` all describe
/// a registration the operator made, and an upstream hostname in particular
/// is operator-private. The catalog on this same surface has always taken
/// that position, rewriting every entry to `{gateway}/mcp/{name}` and
/// returning no upstream URL, policy or source at all (`mcp_gateway.rs`'s
/// `list_mcp_servers`); two shapes on one API must not disagree about
/// whether upstreams are tenant-visible.
///
/// `inherited` means "owned outside your tenant", which is what the
/// disclosure turns on — so a workspace caller reading its own tenant's row
/// sees `inherited: false`, since nothing is being withheld from it. It is
/// reported explicitly rather than left to be inferred from a missing field,
/// so a client can tell "this is the operator's row" from "this field
/// happened to be null".
///
/// Outbound `headers` are omitted in **both** cases — they are upstream
/// credentials, and no caller of this route has any business reading them
/// back, not even the registration's owner.
///
/// `read_only` follows `url`/`policy`/`source`, not `headers`: it is in the
/// own-row body and absent from the inherited one. A fleet row's flag is
/// always `false` and an operator has no way to set it otherwise (see
/// `fleet_registration`), so reporting it on an inherited row would state a
/// property of the operator's registration that the operator never chose —
/// a field that looks like a declaration while carrying no decision. The
/// agent-facing catalog does report it for every entry, inherited rows
/// included, because that surface exists to be filtered on; this one exists
/// to show a tenant what it itself registered.
fn found(name: &str, resolved: &ResolvedRegistration, caller_scope: &McpScope) -> Response {
    let upstream = &resolved.upstream;
    match discloses_full_detail(&resolved.origin, caller_scope) {
        true => Json(json!({
            "name": name,
            "url": upstream.url,
            "policy": upstream.policy,
            "read_only": upstream.read_only,
            "source": source_json(&upstream.source),
            "inherited": false,
            // Always `true` on this path: resolution returns live rows only,
            // and a masking row terminates the walk with `None`. Reported
            // explicitly all the same, so that a client reading its **own**
            // row gets the answer in a field rather than inferring it from
            // the absence of the paused body's — see [`paused`], and the
            // `inherited: true` arm below for where that does not hold.
            "enabled": true,
        })),
        // No `enabled` here, deliberately: the inherited body carries a
        // name and nothing else, and adding a field that describes the
        // *operator's* row would widen it for no gain — an inherited row
        // that resolved at all is live by construction, so the field would
        // say only what the `200` already says. The consequence is that
        // "read one field" is a guarantee about a caller's **own** row;
        // a client that must distinguish inherited-and-live from
        // inherited-and-paused cannot, and must not be told it can.
        false => Json(json!({
            "name": name,
            "inherited": true,
        })),
    }
    .into_response()
}

fn source_json(source: &RegistrationSource) -> &'static str {
    match source {
        RegistrationSource::Runtime => "runtime",
        RegistrationSource::Declarative => "declarative",
    }
}

/// The `200` body for a row the caller has **paused** at its own scope,
/// which resolution cannot see — see [`get_mcp_server`] for why this second
/// lookup exists at all.
///
/// Identical in shape to [`found`]'s own-row body, with `enabled: false`,
/// because it *is* the caller's own row and the same disclosure rule
/// applies: the `url` and `policy` are the tenant's own, and showing them
/// is what makes a paused server something a customer can inspect and
/// un-pause rather than a state it can only write. `headers` is omitted
/// here exactly as it is everywhere else on this surface — the credential a
/// pause retains is retained for the *upstream*, never for a reader.
///
/// `inherited: false` is not merely copied: [`paused_at_own_scope`] has
/// already established the row is owned by the caller's own tenant, so
/// nothing is being withheld.
fn paused(name: &str, row: &ScopedRegistration) -> Response {
    Json(json!({
        "name": name,
        "url": row.url,
        "policy": row.policy,
        "read_only": row.read_only,
        "source": source_json(&row.source),
        "inherited": false,
        "enabled": false,
    }))
    .into_response()
}

/// The one not-found body on this surface, shared by every reason a name
/// cannot be served: unregistered, registered only in another tenant's
/// scope, RBAC-denied, malformed, or inherited rather than owned. Byte
/// identity is the point — anything that varied by reason would let a
/// prober map another tenant's registrations.
fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": {
            "type": "not_found",
            "code": "not_found",
            "message": "mcp server not found",
        }})),
    )
        .into_response()
}

fn fleet_write_forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": {
            "type": "forbidden",
            "code": "forbidden",
            "message": "mcp self-service registration requires a verified tenant",
        }})),
    )
        .into_response()
}

/// The one body every refusal on this surface that carries a
/// [`RefusalCode`] is rendered through — the `400`s and the `409` alike, so
/// that a single `code` channel cannot grow a second one beside it.
///
/// Status and `type` both come from the code rather than the call site: a
/// code is the narrow thing, and a call site free to pair it with any
/// status is a call site free to pair it with the wrong one.
fn refused(refusal: &Refusal) -> Response {
    (
        refusal.code.status(),
        Json(json!({ "error": {
            "type": refusal.code.error_type(),
            "code": refusal.code.code(),
            "message": refusal.message,
        }})),
    )
        .into_response()
}

/// The [`Refusal`] an axum `Json` rejection becomes.
///
/// **The messages are fixed strings, deliberately, and not the rejection's
/// own text.** `JsonDataError` renders serde's error, and serde's
/// `invalid_type` quotes the offending value — so a body that sent
/// `"headers": "Bearer hunter2"` would have had axum reply
/// `invalid type: string "Bearer hunter2", expected a map`, putting a
/// credential in a `422` body. That is exactly the rule
/// [`RefusalCode`] states, and it is the reason these three messages say
/// what was wrong with the body's *shape* and nothing about its contents.
/// The field name is withheld with it: serde names the first field it
/// tripped on, and narrowing which field is missing is not worth reopening
/// the question of what else the rejection string might carry.
///
/// **Read this before adding an arm.** `JsonRejection` is a
/// `#[non_exhaustive]` foreign enum, which makes the catch-all load-bearing
/// rather than defensive — and *enumerating a foreign enum's variants is
/// not the same as enumerating its semantics*. This function has now been
/// wrong in both of the ways that distinction produces:
///
/// 1. A variant's **payload** carried something the envelope must not
///    repeat. `JsonDataError` renders serde's error, and serde's
///    `invalid_type` quotes the offending value, so echoing the rejection's
///    own text would have put a credential in a `422` the moment a caller
///    sent `"headers": "Bearer …"`. Hence fixed messages describing the
///    body's *shape*, never its contents, with the field name withheld too:
///    narrowing which field is missing is not worth reopening what else the
///    rejection string might carry.
/// 2. A variant carried a **different status and meaning** from the ones
///    enumerated beside it. `BytesRejection` was listed in this doc as
///    covered by the catch-all — so the variant was known — but it is two
///    refusals wearing one name: `LengthLimitError` is a `413` and
///    `UnknownBodyError` a `400`. Routing both through "request body is not
///    valid json" downgraded the `413` and told a caller whose body was
///    perfectly valid JSON to go and fix its JSON.
///
/// So the `BytesRejection` arm asks **axum** which of the two it holds
/// rather than reading its sub-variants here: `status()` recurses to the
/// leaf that defines it, and taking the semantics from where they are
/// stated is the whole point of the lesson above. Its sub-enums are
/// `#[non_exhaustive]` as well, so matching them structurally would need
/// nested catch-alls of its own and would be the same mistake one layer
/// down.
///
/// The final catch-all is for a variant that does not exist yet. It answers
/// [`RefusalCode::RequestBodyUnreadable`] at `400` — deliberately the
/// vaguest code here, because a variant nobody has read is a variant whose
/// meaning is unknown, and a specific code would be a specific claim. When
/// axum adds one, give it an arm.
fn json_body_refusal(rejection: &JsonRejection) -> Refusal {
    match rejection {
        JsonRejection::JsonDataError(_) => Refusal::new(
            RefusalCode::InvalidRequestBody,
            "request body is missing a required field, or has one of the wrong type",
        ),
        JsonRejection::JsonSyntaxError(_) => Refusal::new(
            RefusalCode::MalformedRequestBody,
            "request body is not valid json",
        ),
        JsonRejection::MissingJsonContentType(_) => Refusal::new(
            RefusalCode::UnsupportedMediaType,
            "request body must be sent with content-type: application/json",
        ),
        JsonRejection::BytesRejection(bytes) => match bytes.status() {
            StatusCode::PAYLOAD_TOO_LARGE => Refusal::new(
                RefusalCode::RequestBodyTooLarge,
                "request body is larger than this route accepts",
            ),
            _ => Refusal::new(
                RefusalCode::RequestBodyUnreadable,
                "request body could not be read",
            ),
        },
        _ => Refusal::new(
            RefusalCode::RequestBodyUnreadable,
            "request body could not be read",
        ),
    }
}

/// `Json`, but a rejection is rendered through [`refused`] instead of
/// axum's bare `text/plain`.
///
/// Without it the three refusals a body can earn before any handler runs —
/// a missing or mistyped field, malformed JSON, a missing content type —
/// are the only ones on this surface with no `error` envelope and no code,
/// and a missing required field is the likeliest refusal a new client
/// meets. A contract that is absent at its most-used point is not much of a
/// contract.
///
/// The inner value is reached by destructuring (`JsonBody(req)`), so a
/// handler reads exactly as it did with `Json`.
struct JsonBody<T>(T);

impl<S, T> FromRequest<S> for JsonBody<T>
where
    Json<T>: FromRequest<S, Rejection = JsonRejection>,
    S: Send + Sync,
{
    /// A `Response`, not a typed rejection: the whole point is that it is
    /// already rendered by [`refused`], so no caller can render it a second
    /// way.
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        Json::<T>::from_request(req, state)
            .await
            .map(|Json(value)| Self(value))
            .map_err(|rejection| refused(&json_body_refusal(&rejection)))
    }
}

/// `400` for the registration `register_scoped_detailed` itself refused —
/// the drift detector at [`register_mcp_server`]'s call site, reached only
/// when the registry applies a rule this surface's own validators do not
/// mirror. See [`RefusalCode::InvalidRegistration`] for why this is the one
/// refusal whose code stays generic.
fn invalid_registration() -> Response {
    refused(&Refusal::new(
        RefusalCode::InvalidRegistration,
        "invalid mcp registration",
    ))
}

/// `409` for the one update this route refuses on the row's account rather
/// than the body's: resuming a registration whose lease elapsed while the
/// row was not serving.
///
/// **"Not serving", not "disabled"**, and the wording is load-bearing in
/// both directions. A `Disabled` pause is the common case, but it is not
/// the only masking state a lease can elapse under: a `Shadowed` tombstone
/// written by a build that does not clear `expires_at`, or any masking row
/// an older build wrote with a live lease, reaches exactly this refusal
/// while never having been "disabled". Naming the pause would send such a
/// caller looking for a pause that never happened.
///
/// Not a `400`, which would blame a payload that is fine, and not a `503`,
/// which would blame the store. The remedy is a `POST` to register the
/// server again with a fresh TTL, and the message says so — this is the one
/// state on this surface a caller cannot talk its way out of by editing the
/// request. See [`updated_registration`] for why writing the row anyway
/// would be worse than refusing it.
fn lease_elapsed() -> Response {
    refused(&Refusal::new(
        RefusalCode::RegistrationLeaseElapsed,
        "this registration's ttl elapsed while it was not serving; register it again to resume it",
    ))
}

fn store_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({ "error": {
            "type": "registration_store_unavailable",
            "code": "registration_store_unavailable",
            "message": "registration store write failed",
        }})),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_with(tenant: Option<&str>, workspace: Option<&str>) -> RequestCtx {
        RequestCtx {
            tenant: tenant.map(str::to_string),
            workspace: workspace.map(str::to_string),
            ..RequestCtx::default()
        }
    }

    #[test]
    fn writable_scope_refuses_every_caller_that_resolves_to_fleet() {
        assert_eq!(writable_scope(&ctx_with(None, None)), None);
        assert_eq!(writable_scope(&ctx_with(Some(""), None)), None);
        // A workspace can never stand in for a missing tenant: without a
        // verified tenant this is still a fleet write.
        assert_eq!(writable_scope(&ctx_with(None, Some("finance"))), None);
        assert_eq!(writable_scope(&ctx_with(Some(""), Some("finance"))), None);
    }

    #[test]
    fn writable_scope_mirrors_scope_from_ctx_for_an_identified_caller() {
        assert_eq!(
            writable_scope(&ctx_with(Some("acme"), None)),
            Some(McpScope::tenant("acme"))
        );
        assert_eq!(
            writable_scope(&ctx_with(Some("acme"), Some("finance"))),
            Some(McpScope::workspace("acme", "finance"))
        );
        // An empty workspace degrades to the tenant scope, never to an
        // empty-string workspace component no store may persist.
        assert_eq!(
            writable_scope(&ctx_with(Some("acme"), Some(""))),
            Some(McpScope::tenant("acme"))
        );
    }

    #[test]
    fn register_request_debug_redacts_header_values() {
        let req = RegisterRequest {
            name: "crm".to_string(),
            url: "https://crm.example.com/mcp".to_string(),
            ttl_seconds: None,
            policy: None,
            read_only: true,
            headers: HashMap::from([("authorization".to_string(), "Bearer hunter2".to_string())]),
        };
        let dbg = format!("{req:?}");
        assert!(!dbg.contains("hunter2"), "{dbg}");
        assert!(dbg.contains("authorization"), "{dbg}");
        assert!(dbg.contains("[REDACTED]"), "{dbg}");
    }

    #[test]
    fn a_body_cannot_name_its_own_scope() {
        // Not merely ignored at the handler — `tenant` is not a field of
        // `RegisterRequest` at all, so there is nothing to ignore.
        let req: RegisterRequest = serde_json::from_value(json!({
            "name": "crm",
            "url": "https://crm.example.com/mcp",
            "tenant": "other",
            "scope": { "tenant": "other" },
        }))
        .unwrap();
        assert_eq!(req.name, "crm");
    }

    #[test]
    fn validation_is_delegated_to_the_registry_validators() {
        let no_headers = HashMap::new();
        assert_eq!(
            validated_upstream_url("crm", "https://crm.example.com/mcp", &no_headers),
            Ok("https://crm.example.com/mcp".to_string())
        );
        // Each arm of the chain, paired with the stable code it must answer
        // — the mapping the marketplace's sheet consumes, and the thing a
        // reordering or a copy-pasted arm would silently change.
        let code = |name: &str, url: &str, headers: &HashMap<String, String>| {
            validated_upstream_url(name, url, headers).map_err(|refusal| refusal.code)
        };
        assert_eq!(
            code("..", "https://crm.example.com/mcp", &no_headers),
            Err(RefusalCode::InvalidServerName)
        );
        // `ftp://` is a *scheme* failure, so it answers the scheme code and
        // not the generic URL one — see `upstream_url_code`.
        assert_eq!(
            code("crm", "ftp://crm.example.com/mcp", &no_headers),
            Err(RefusalCode::UpstreamNotHttps)
        );
        assert_eq!(
            code("crm", "https://user:pass@crm.example.com/mcp", &no_headers),
            Err(RefusalCode::InvalidUpstreamUrl)
        );
        assert_eq!(
            code(
                "crm",
                "https://crm.example.com/mcp",
                &HashMap::from([("x-evil\r\nx".to_string(), "1".to_string())])
            ),
            Err(RefusalCode::InvalidOutboundHeaders)
        );
        // Reserved, despite `is_valid_server_name` accepting it — see
        // `is_reserved_server_name`. It therefore has its own code rather
        // than sharing `invalid_server_name`: "pick another name" and "that
        // name is taken by a route" are different sentences.
        assert!(is_valid_server_name("servers"));
        assert_eq!(
            code("servers", "https://crm.example.com/mcp", &no_headers),
            Err(RefusalCode::ReservedServerName)
        );
    }

    /// The visibility rule `PUT` turns on, stated per transition. An absent
    /// `enabled` is the rotation case and must preserve **whatever** the
    /// row is, not just `Disabled`.
    #[test]
    fn an_absent_enabled_preserves_the_rows_visibility_and_a_present_one_sets_it() {
        Visibility::ALL.iter().for_each(|current| {
            assert_eq!(
                requested_visibility(None, current.clone()),
                current.clone(),
                "an update that says nothing about `enabled` must leave {current:?} alone — a \
                 default of `true` would make every credential rotation a silent re-enable"
            );
            assert_eq!(
                requested_visibility(Some(false), current.clone()),
                Visibility::Disabled
            );
            assert_eq!(
                requested_visibility(Some(true), current.clone()),
                Visibility::Visible
            );
        });
    }

    /// A row to update, with a value in every field so that nothing a test
    /// asserts about carrying forward can pass by coincidence.
    fn existing_row() -> ScopedRegistration {
        ScopedRegistration {
            scope: McpScope::tenant("acme"),
            name: "crm".to_string(),
            url: "https://old.example.com/mcp".to_string(),
            policy: Some("lenient".to_string()),
            // `true`, not `false`: this fixture's whole purpose is that no
            // carry-forward assertion can pass by coincidence, and a `false`
            // here would be indistinguishable from a handler that dropped
            // the field and rebuilt it from the type's default.
            read_only: true,
            headers: HashMap::from([("authorization".to_string(), "Bearer old".to_string())]),
            visibility: Visibility::Disabled,
            source: RegistrationSource::Declarative,
            expires_at: Some(Utc::now() + chrono::Duration::seconds(600)),
        }
    }

    /// An update carries the row's scope, name, `source` and `expires_at`
    /// forward untouched, and replaces what the body actually supplied. The
    /// expiry in particular: an update is not a renewal, and a rotation must
    /// not change the row's lifetime.
    #[test]
    fn an_update_replaces_what_the_body_supplies_and_carries_the_rest_of_the_row_forward() {
        let existing = ScopedRegistration {
            // A *live* row, so this case is about carrying a lease forward;
            // `existing_row()`'s own `Disabled` state is the one case where
            // the lease is deliberately dropped instead, pinned by
            // `a_pause_is_written_without_a_lease_and_every_other_transition_keeps_it`.
            visibility: Visibility::Visible,
            ..existing_row()
        };
        let expires_at = existing.expires_at;
        let updated = updated_registration(
            existing,
            UpdateRequest {
                url: "https://new.example.com/mcp".to_string(),
                policy: Some(Some("strict-tools".to_string())),
                read_only: Some(false),
                headers: Some(HashMap::from([(
                    "authorization".to_string(),
                    "Bearer new".to_string(),
                )])),
                enabled: None,
            },
        );

        assert_eq!(updated.scope, McpScope::tenant("acme"));
        assert_eq!(updated.name, "crm");
        assert_eq!(updated.url, "https://new.example.com/mcp");
        assert_eq!(updated.policy.as_deref(), Some("strict-tools"));
        // `existing_row()` holds `true`, the body supplies `false`: asserted
        // here because this case's name claims it covers what the body
        // supplied, and an unasserted input in a test making that claim is
        // how a field quietly stops being covered.
        assert!(!updated.read_only);
        assert_eq!(
            updated.headers.get("authorization").map(String::as_str),
            Some("Bearer new")
        );
        assert_eq!(
            updated.visibility,
            Visibility::Visible,
            "an absent `enabled` carries the row's own visibility forward, whatever it is"
        );
        assert_eq!(updated.source, RegistrationSource::Declarative);
        assert_eq!(
            updated.expires_at, expires_at,
            "an update is not a renewal: the row's lease is carried forward, neither extended \
             nor cleared"
        );
    }

    /// Absent keeps, explicit replaces — including explicitly emptying.
    /// `headers` is write-only on this surface (`GET` never returns it), so
    /// a replace semantic for an absent field would be unsatisfiable by any
    /// caller: there is no body that preserves a value you may not read.
    #[test]
    fn an_absent_headers_or_policy_keeps_the_stored_one_and_an_explicit_one_replaces_it() {
        let kept = updated_registration(
            existing_row(),
            UpdateRequest {
                url: "https://new.example.com/mcp".to_string(),
                policy: None,
                read_only: None,
                headers: None,
                enabled: None,
            },
        );
        assert_eq!(
            kept.headers.get("authorization").map(String::as_str),
            Some("Bearer old"),
            "an absent `headers` must keep the credential the row already holds"
        );
        assert_eq!(
            kept.policy.as_deref(),
            Some("lenient"),
            "and an absent `policy` must not silently drop a governance policy"
        );
        assert!(
            kept.read_only,
            "nor an absent `read_only` silently un-declare a server read-only"
        );

        let cleared = updated_registration(
            existing_row(),
            UpdateRequest {
                url: "https://new.example.com/mcp".to_string(),
                policy: Some(None),
                read_only: Some(false),
                headers: Some(HashMap::new()),
                enabled: None,
            },
        );
        assert!(
            cleared.headers.is_empty(),
            "an explicit empty map is how a caller clears the credential deliberately"
        );
        assert_eq!(cleared.policy, None, "and an explicit null clears a policy");
        assert!(
            !cleared.read_only,
            "and an explicit `false` un-declares a read-only server, so absent-keeps does not \
             make the flag unsettable"
        );
    }

    /// The deserializer's half of the same rule: a missing field and an
    /// explicit `null` must stay distinguishable, which serde's own
    /// `Option<Option<T>>` handling collapses.
    #[test]
    fn an_absent_field_and_an_explicit_null_deserialize_differently() {
        let absent: UpdateRequest =
            serde_json::from_value(json!({ "url": "https://crm.example.com/mcp" })).unwrap();
        assert_eq!(absent.policy, None, "absent means keep");
        assert_eq!(absent.headers, None, "absent means keep");

        let explicit: UpdateRequest = serde_json::from_value(json!({
            "url": "https://crm.example.com/mcp",
            "policy": null,
            "headers": {},
        }))
        .unwrap();
        assert_eq!(explicit.policy, Some(None), "explicit null means clear");
        assert_eq!(
            explicit.headers,
            Some(HashMap::new()),
            "an explicit empty map means clear"
        );
    }

    /// The tie the reviewer found missing: `own_tenant_chain`'s answer and
    /// what [`discloses_full_detail`] would disclose for a row pinned to the
    /// caller's own scope must agree, scope shape by scope shape.
    ///
    /// `paused_at_own_scope` cannot use the predicate directly — the row it
    /// filters carries the very scope it was looked up at, so the
    /// comparison would be a value against itself. This asserts the
    /// equivalence instead, so that if `registration_at_scope` ever returns
    /// the stored scope (making a real comparison possible again), or the
    /// disclosure rule changes, the two cannot drift apart silently.
    #[test]
    fn the_own_tenant_chain_is_exactly_what_full_detail_would_disclose() {
        [
            McpScope::fleet(),
            McpScope::tenant("acme"),
            McpScope::workspace("acme", "finance"),
        ]
        .iter()
        .for_each(|scope| {
            assert_eq!(
                !own_tenant_chain(scope).is_empty(),
                discloses_full_detail(scope, scope),
                "a scope owns rows exactly when a row at that scope would be disclosed to a \
                 caller resolving there: {scope:?}"
            );
        });
    }

    /// The chain itself: most specific first, the tenant scope behind a
    /// workspace, and **empty** for a fleet-resolving caller — the last
    /// being the disclosure guard, not a degenerate case.
    #[test]
    fn the_own_tenant_chain_covers_the_tenant_behind_a_workspace_and_never_the_fleet() {
        assert_eq!(own_tenant_chain(&McpScope::fleet()), Vec::new());
        assert_eq!(
            own_tenant_chain(&McpScope::tenant("acme")),
            vec![McpScope::tenant("acme")]
        );
        assert_eq!(
            own_tenant_chain(&McpScope::workspace("acme", "finance")),
            vec![
                McpScope::workspace("acme", "finance"),
                McpScope::tenant("acme")
            ],
            "a workspace caller's own scopes are its own and its tenant's, in that order — the \
             order is what lets a workspace tombstone mask a paused tenant row"
        );
        // Never the fleet, at any depth: inheriting an operator's row is the
        // ancestor chain's job, owning one is not possible.
        assert!(own_tenant_chain(&McpScope::workspace("acme", "finance"))
            .iter()
            .all(|scope| scope.tenant.is_some()));
    }

    /// The invariant `PUT` holds: a written row either serves or masks.
    #[test]
    fn a_row_that_neither_serves_nor_masks_is_refused() {
        let now = Utc::now();
        let row = |visibility: Visibility, expires_at: Option<DateTime<Utc>>| ScopedRegistration {
            expires_at,
            visibility,
            ..existing_row()
        };

        assert!(serves_or_masks(&row(Visibility::Visible, None), now));
        assert!(serves_or_masks(
            &row(
                Visibility::Visible,
                Some(now + chrono::Duration::seconds(30))
            ),
            now
        ));
        assert!(
            !serves_or_masks(
                &row(
                    Visibility::Visible,
                    Some(now - chrono::Duration::seconds(1))
                ),
                now
            ),
            "an expired Visible row is the one state that neither serves nor masks: resolution \
             walks past it to a differently-credentialed parent scope"
        );
        // A masking row is unaffected by its own expiry, exactly as
        // `lookup_scope_level` and the sweep treat it.
        Visibility::ALL
            .iter()
            .filter(|visibility| visibility.masks_parent_scope())
            .for_each(|visibility| {
                assert!(serves_or_masks(
                    &row(visibility.clone(), Some(now - chrono::Duration::seconds(1))),
                    now
                ));
            });
    }

    /// Pausing clears the lease; nothing else does. Asserted here as well as
    /// over HTTP because this is the function that decides it.
    #[test]
    fn a_pause_is_written_without_a_lease_and_every_other_transition_keeps_it() {
        // One instance, so the two legs compare the *same* instant rather
        // than two `Utc::now()`-derived ones a few microseconds apart.
        let existing = existing_row();
        let expires_at = existing.expires_at;
        assert!(expires_at.is_some(), "precondition: the row has a lease");

        let paused = updated_registration(
            ScopedRegistration {
                visibility: Visibility::Visible,
                ..existing.clone()
            },
            UpdateRequest {
                url: "https://new.example.com/mcp".to_string(),
                policy: None,
                read_only: None,
                headers: None,
                enabled: Some(false),
            },
        );
        assert_eq!(paused.visibility, Visibility::Disabled);
        assert_eq!(
            paused.expires_at, None,
            "a row written as Disabled carries no lease — the same decision \
             `deregister_scoped` makes for a tombstone, for the same reason"
        );
        // The lease is the *only* thing a pause drops. `existing_row()`
        // holds `read_only: true`, and this is the actual pause transition —
        // the one place a pause could silently reset the declaration.
        assert!(
            paused.read_only,
            "pausing must keep the read-only declaration: a pause exists to be reversed, and a \
             resumed server that differed from the one the tenant paused would differ in a field \
             the tenant set deliberately"
        );

        let resumed = updated_registration(
            existing,
            UpdateRequest {
                url: "https://new.example.com/mcp".to_string(),
                policy: None,
                read_only: None,
                headers: None,
                enabled: Some(true),
            },
        );
        assert_eq!(
            resumed.expires_at, expires_at,
            "a resume is not a renewal either: it carries the lease it finds, and \
             `serves_or_masks` is what refuses one that has already elapsed"
        );
        assert!(
            resumed.read_only,
            "and resuming must restore the declaration intact, not reset it"
        );
    }

    #[test]
    fn update_request_debug_redacts_header_values() {
        let req = UpdateRequest {
            url: "https://crm.example.com/mcp".to_string(),
            policy: None,
            read_only: Some(true),
            headers: Some(HashMap::from([(
                "authorization".to_string(),
                "Bearer hunter2".to_string(),
            )])),
            enabled: Some(false),
        };
        let dbg = format!("{req:?}");
        assert!(!dbg.contains("hunter2"), "{dbg}");
        assert!(dbg.contains("authorization"), "{dbg}");
        assert!(dbg.contains("[REDACTED]"), "{dbg}");
    }

    /// Neither the scope nor the name can be named by an update body: the
    /// scope for [`RegisterRequest`]'s reason, and the name because the
    /// path is the only thing that addresses a row. A body claiming either
    /// deserializes with the claim dropped rather than rejected, so a
    /// prober learns nothing from trying.
    #[test]
    fn an_update_body_cannot_name_its_own_scope_or_a_second_row() {
        let req: UpdateRequest = serde_json::from_value(json!({
            "url": "https://crm.example.com/mcp",
            "name": "other-server",
            "tenant": "other",
            "scope": { "tenant": "other" },
        }))
        .unwrap();
        assert_eq!(req.url, "https://crm.example.com/mcp");
        assert_eq!(req.enabled, None, "an absent `enabled` must stay absent");
    }

    /// The tenant-facing host policy, exercised with the literal strings an
    /// SSRF attempt would use. `validate_upstream_url` accepts every one of
    /// these — deliberately, for operator seeds — so each assertion here is
    /// load-bearing on `tenant_facing_host_policy` alone, and each is
    /// paired with the registry validator's acceptance to prove the two
    /// disagree exactly where they are meant to.
    #[test]
    fn the_tenant_facing_policy_refuses_ssrf_shaped_upstreams() {
        // Paired with the stable code each shape must answer, because the
        // code is the half a client reads: a plaintext URL and an
        // in-cluster name are both refusals, and a client that cannot tell
        // them apart cannot say which one to fix.
        let refused = [
            // Cloud instance metadata, the sharpest edge: reachable from the
            // gateway's network position and from nowhere a tenant sits.
            (
                "http://169.254.169.254/latest/meta-data/",
                RefusalCode::UpstreamNotHttps,
            ),
            (
                "https://169.254.169.254/mcp",
                RefusalCode::UpstreamHostNotDnsName,
            ),
            // Loopback and private ranges, as IP literals. All
            // `upstream_host_not_dns_name` and **not**
            // `upstream_host_not_public`: an IP literal is refused for being
            // an IP literal, not for the range it falls in, so the code says
            // that rather than claiming an address was proven private.
            ("https://127.0.0.1/mcp", RefusalCode::UpstreamHostNotDnsName),
            ("https://10.0.0.5/mcp", RefusalCode::UpstreamHostNotDnsName),
            (
                "https://192.168.1.10/mcp",
                RefusalCode::UpstreamHostNotDnsName,
            ),
            ("https://[::1]/mcp", RefusalCode::UpstreamHostNotDnsName),
            // The case that forced the split: a perfectly public address,
            // refused for not being a name. `upstream_host_not_public` here
            // would have a client render a sentence that is simply false.
            ("https://8.8.8.8/mcp", RefusalCode::UpstreamHostNotDnsName),
            // In-cluster service discovery by name.
            (
                "https://kubernetes.default.svc/mcp",
                RefusalCode::UpstreamHostNotPublic,
            ),
            (
                "https://erp-mcp.internal/mcp",
                RefusalCode::UpstreamHostNotPublic,
            ),
            ("https://db.local/mcp", RefusalCode::UpstreamHostNotPublic),
            ("https://localhost/mcp", RefusalCode::UpstreamHostNotPublic),
            (
                "https://api.localhost/mcp",
                RefusalCode::UpstreamHostNotPublic,
            ),
            // Plaintext to an otherwise fine public host: the credential
            // would travel in the clear. The scheme is checked before the
            // host, so this is `upstream_not_https` and not the host code.
            ("http://mcp.example.com/mcp", RefusalCode::UpstreamNotHttps),
        ];

        refused.iter().for_each(|(url, code)| {
            assert!(
                validate_upstream_url(url).is_ok(),
                "precondition: the shared validator is expected to accept {url:?}, \
                 so this case only proves anything if it does"
            );
            assert_eq!(
                tenant_facing_host_policy(url).map_err(|refusal| refusal.code),
                Err(*code),
                "tenant-facing policy must refuse {url:?} with the code a client maps"
            );
        });

        // Case-insensitivity: the suffix check lowercases first, so an
        // uppercased host cannot slip past it.
        assert_eq!(
            tenant_facing_host_policy("https://ERP-MCP.INTERNAL/mcp").map_err(|r| r.code),
            Err(RefusalCode::UpstreamHostNotPublic)
        );

        // What a real customer server looks like, including a port and a
        // host that merely *contains* a blocked suffix without ending in it.
        [
            "https://mcp.example.com/mcp",
            "https://mcp.example.com:8443/mcp",
            "https://internal.example.com/mcp",
            "https://svc.example.com/mcp",
        ]
        .iter()
        .for_each(|url| {
            assert_eq!(
                tenant_facing_host_policy(url),
                Ok(()),
                "tenant-facing policy must accept {url:?}"
            );
        });
    }

    #[test]
    fn full_detail_is_disclosed_exactly_within_the_callers_own_tenant() {
        let tenant_a = McpScope::tenant("acme");
        let workspace_a = McpScope::workspace("acme", "finance");
        let other_workspace_a = McpScope::workspace("acme", "legal");

        // The caller's own tenant, read at either level.
        assert!(discloses_full_detail(&tenant_a, &tenant_a));
        assert!(discloses_full_detail(&workspace_a, &workspace_a));
        // A workspace caller reading its own tenant's row: disclosed,
        // because dropping the unverified `x-synapse-workspace` header
        // would make it a tenant caller and disclose it anyway.
        assert!(discloses_full_detail(&tenant_a, &workspace_a));
        // Two workspaces of one tenant: also disclosed, for the same reason
        // — a workspace label is caller-supplied, so a boundary between
        // sibling workspaces would be unenforceable. Resolution never
        // produces this pairing anyway (no ancestor chain crosses
        // sideways), so it is the predicate's consistency being pinned, not
        // a reachable disclosure.
        assert!(discloses_full_detail(&workspace_a, &other_workspace_a));
    }

    #[test]
    fn a_fleet_row_is_never_fully_disclosed_and_an_unidentified_caller_sees_nothing() {
        let fleet = McpScope::fleet();
        // An operator's row, to any tenant or workspace caller.
        assert!(!discloses_full_detail(&fleet, &McpScope::tenant("acme")));
        assert!(!discloses_full_detail(
            &fleet,
            &McpScope::workspace("acme", "finance")
        ));
        // And to a caller with no verified tenant at all — `GET` has no
        // fleet guard, so this pairing is reachable, and a `None == None`
        // comparison would have disclosed the operator's upstream to an
        // unidentified caller.
        assert!(!discloses_full_detail(&fleet, &fleet));
    }

    #[test]
    fn another_tenants_row_is_never_fully_disclosed() {
        // Unreachable through resolution (no chain crosses tenants), but the
        // predicate must not depend on that for its answer.
        assert!(!discloses_full_detail(
            &McpScope::tenant("globex"),
            &McpScope::tenant("acme")
        ));
        assert!(!discloses_full_detail(
            &McpScope::workspace("globex", "finance"),
            &McpScope::workspace("acme", "finance")
        ));
    }

    /// Two variants sharing a wire string would make the pair
    /// indistinguishable to the client the codes exist for, and a
    /// copy-pasted arm in [`RefusalCode::code`] is exactly how that happens.
    /// Asserted over the whole set rather than per case, because the HTTP
    /// suite's per-case assertions would catch a collapse only for the arms
    /// it happens to cover.
    ///
    /// Enumerated through [`RefusalCode::all`] — a `match`-driven walk — and
    /// not a hand-written array, so that adding a variant without coming
    /// here is a compile error rather than a silent gap. The count below is
    /// asserted for the same reason: it is the one thing the walk cannot
    /// prove about itself.
    #[test]
    fn every_refusal_code_is_a_distinct_snake_case_string() {
        let codes: Vec<&str> = RefusalCode::all().map(RefusalCode::code).collect();
        assert_eq!(
            codes.len(),
            14,
            "a code was added or removed; check it is also covered by a test that sends a real \
             request: {codes:?}"
        );
        let distinct: std::collections::BTreeSet<&str> = codes.iter().copied().collect();
        assert_eq!(
            distinct.len(),
            codes.len(),
            "two refusals sharing a code are one refusal to a client that maps them: {codes:?}"
        );
        assert!(
            codes.iter().all(|code| {
                !code.is_empty()
                    && code
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b == b'_' || b.is_ascii_digit())
            }),
            "codes are snake_case identifiers a client switches on, not prose: {codes:?}"
        );
    }

    /// The status and `type` a code is rendered with come from the code, so
    /// this is where the pairing is pinned. Four codes are not `400`, and
    /// each answers the status its refusal answered before it had a code:
    /// the lease blames the **row** (`409`), and axum's three body
    /// rejections stay at `422`, `415` and `413` — see
    /// [`RefusalCode::status`], including why that sentence was false for
    /// one release. The surface's `404` and `503` are fixed-body responses
    /// outside this enum.
    #[test]
    fn every_code_keeps_the_status_and_class_its_refusal_already_answered_with() {
        RefusalCode::all().for_each(|code| {
            // Exhaustive, with no `_` arm, for the same reason
            // `RefusalCode::status` has none: a `_` here would let a new
            // variant default to `400` and *pass*, so the guarantee would be
            // weaker in the test than in the code it guards — and a silently
            // downgraded status is precisely the defect this round fixed.
            let (expected_status, expected_type) = match code {
                RefusalCode::InvalidServerName
                | RefusalCode::ReservedServerName
                | RefusalCode::InvalidUpstreamUrl
                | RefusalCode::UpstreamNotHttps
                | RefusalCode::UpstreamHostNotDnsName
                | RefusalCode::UpstreamHostNotPublic
                | RefusalCode::InvalidOutboundHeaders
                | RefusalCode::MalformedRequestBody
                | RefusalCode::RequestBodyUnreadable
                | RefusalCode::InvalidRegistration => (StatusCode::BAD_REQUEST, "invalid_request"),
                RefusalCode::InvalidRequestBody => {
                    (StatusCode::UNPROCESSABLE_ENTITY, "unprocessable_entity")
                }
                RefusalCode::UnsupportedMediaType => {
                    (StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type")
                }
                RefusalCode::RequestBodyTooLarge => {
                    (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
                }
                RefusalCode::RegistrationLeaseElapsed => (StatusCode::CONFLICT, "conflict"),
            };
            assert_eq!(code.status(), expected_status, "{code:?}");
            assert_eq!(
                code.error_type(),
                expected_type,
                "`type` stays the broad class while `code` narrows: {code:?}"
            );
        });
    }

    /// One rule: `upstream_not_https` is claimed **only when the scheme is
    /// the rule `validate_upstream_url` actually reported**, because it is
    /// the code that makes a client say something specific ("use an https://
    /// address") and therefore the one that can be specifically wrong.
    ///
    /// The second group is a guard per pre-scheme rule in that validator, in
    /// its order, so a reordering there fails here rather than shipping a
    /// code that contradicts its own message — the drift risk
    /// [`reaches_scheme_check`] takes on by reading those rules a second
    /// time.
    #[test]
    fn the_scheme_code_is_claimed_only_when_the_scheme_is_the_reported_problem() {
        // Reached the scheme check and presents neither recognised scheme,
        // which is that check's own condition — so the message is the scheme
        // message and the code agrees with it.
        [
            "ftp://crm.example.com/mcp",
            "crm.example.com/mcp",
            "gopher://crm.example.com/mcp",
        ]
        .iter()
        .for_each(|url| {
            assert_eq!(
                upstream_url_code(url),
                RefusalCode::UpstreamNotHttps,
                "{url:?}"
            );
        });

        [
            // Guard 1, control characters (tab excepted): this URL *is*
            // https, and the junk in front only fools a prefix test. The
            // message says control characters, so the code must not say
            // scheme.
            "\u{1}https://crm.example.com/mcp",
            "https://crm.example.com/mcp\u{1}",
            // Guard 2, empty after trimming: absent, not plaintext. Every
            // whitespace-only spelling trims to the same thing, `"\t"`
            // included — it survives guard 1's tab exemption and then trims
            // away.
            "",
            "   ",
            "\t",
            // Guard 3, whitespace anywhere. The previous round asserted
            // `upstream_not_https` for this one and defended it as "the
            // scheme is the first thing to fix"; the validator's whitespace
            // guard runs *before* its scheme check, so the message says
            // whitespace and that defence was wrong about which rule fired.
            "ftp://crm.example.com/m cp",
            "https://crm.example.com/m cp",
            // Guard 4, fragment or backslash.
            "ftp://crm.example.com/mcp#frag",
            "ftp://crm.example.com\\mcp",
            // Past the scheme check *with* a recognised scheme, refused by
            // something later: the later rule is what the message names.
            // `http://` included — a plain one never reaches this function
            // (the host policy refuses it, with the scheme code), but one
            // that also carries userinfo is reported for the userinfo, and
            // meets the scheme refusal on the caller's next attempt.
            "https://user:pass@crm.example.com/mcp",
            "http://user:pass@crm.example.com/mcp",
            "https:///mcp",
            // Case-insensitive, and leading whitespace is trimmed first, so
            // neither of these is called schemeless.
            "HTTPS://crm.example.com/mcp",
            " https://crm.example.com/mcp",
        ]
        .iter()
        .for_each(|url| {
            assert_eq!(
                upstream_url_code(url),
                RefusalCode::InvalidUpstreamUrl,
                "{url:?}"
            );
        });
    }

    /// The premise [`json_body_refusal`] rests on: **serde quotes the
    /// offending value**, so rendering axum's `JsonDataError` text would put
    /// whatever a caller sent into a `422` body — a credential included, the
    /// moment someone sends `"headers": "Bearer hunter2"` instead of a map.
    /// That is why those three messages are fixed strings describing the
    /// body's *shape* and nothing about its contents.
    ///
    /// Asserted here because it is a fact about serde, not about this
    /// surface; that the wire body really withholds it is asserted over a
    /// real request, by `mcp_self_service.rs`'s
    /// `a_body_that_never_deserialized_is_refused_with_the_same_envelope`.
    /// `JsonRejection`'s variants cannot be constructed from outside axum,
    /// so there is no unit-level way to drive `json_body_refusal` itself.
    #[test]
    fn serdes_type_error_quotes_the_value_which_is_why_the_body_codes_use_fixed_messages() {
        let data_error = serde_json::from_str::<RegisterRequest>(
            r#"{"name":"crm","url":"https://crm.example.com/mcp","headers":"Bearer hunter2"}"#,
        )
        .expect_err("a string where a map belongs must not deserialize");
        assert!(
            data_error.to_string().contains("hunter2"),
            "if serde ever stops quoting the value, `json_body_refusal`'s fixed messages are \
             still right, but for a weaker reason than the one documented: {data_error}"
        );
    }

    #[test]
    fn only_the_route_colliding_name_is_reserved() {
        assert!(is_reserved_server_name("servers"));
        // Neighbours that do not collide with a static segment of this
        // router stay registrable.
        assert!(!is_reserved_server_name("server"));
        assert!(!is_reserved_server_name("Servers"));
        assert!(!is_reserved_server_name("servers2"));
        assert!(!is_reserved_server_name("github"));
    }

    #[test]
    fn a_zero_ttl_expires_immediately_and_none_never_expires() {
        assert_eq!(expiry_from_ttl_secs(None), None);
        let now = Utc::now();
        assert!(expiry_from_ttl_secs(Some(0)).is_some_and(|e| e <= Utc::now()));
        assert!(expiry_from_ttl_secs(Some(600)).is_some_and(|e| e > now));
    }
}
