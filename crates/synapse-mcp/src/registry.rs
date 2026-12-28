//! On-demand, TTL-scoped registry of upstream MCP servers.
//!
//! Mirrors the `ContextStore` pattern in `synapse-context`: a sync
//! lock guards a plain map, expiry is tracked via wall-clock `DateTime<Utc>`, and a
//! `resolve_at(now)` / `get_at(now)` / `list_at(now)` seam makes TTL expiry
//! deterministically testable. No lock is ever held across an `.await` — all
//! operations here are synchronous by construction.

use std::collections::{HashMap, HashSet};
use std::sync::{PoisonError, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use http::{HeaderName, HeaderValue};
use serde::{Deserialize, Deserializer};

pub use synapse_registration_store::RegistrationSource;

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

/// Registry of upstream MCP servers, keyed by name. Registering a name that
/// already exists replaces the prior entry (hot-swap) rather than erroring
/// or duplicating.
pub struct McpRegistry {
    servers: RwLock<HashMap<String, RegisteredUpstream>>,
}

impl McpRegistry {
    pub fn new() -> Self {
        Self {
            servers: RwLock::new(HashMap::new()),
        }
    }

    /// Register (or hot-swap replace) an upstream. `ttl` of `None` means no
    /// expiry.
    pub fn register(&self, name: String, url: String, ttl: Option<Duration>) {
        let entry = RegisteredUpstream {
            name: name.clone(),
            url,
            policy: None,
            headers: HashMap::new(),
            source: RegistrationSource::Runtime,
            expires_at: expiry_from_ttl(ttl),
        };
        self.servers
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name, entry);
    }

    /// Register (or hot-swap replace) an upstream with optional guardrail
    /// `policy` and outbound `headers`. Returns `false` without inserting when
    /// `reg.name`, `reg.url`, or `reg.headers` fail validation.
    pub fn register_with_options(&self, reg: McpRegistration) -> bool {
        if !is_valid_server_name(&reg.name) {
            return false;
        }
        let Ok(normalized_url) = validate_upstream_url(&reg.url) else {
            return false;
        };
        if validate_outbound_headers(&reg.headers).is_err() {
            return false;
        }
        let key = reg.name.clone();
        let entry = RegisteredUpstream {
            name: reg.name,
            url: normalized_url,
            policy: normalize_policy(reg.policy),
            headers: reg.headers,
            source: RegistrationSource::Runtime,
            expires_at: expiry_from_ttl(reg.ttl),
        };
        self.servers
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, entry);
        true
    }

    /// Reconcile declarative MCP registrations atomically under a single write lock:
    /// - Filters `desired` to valid names (`is_valid_server_name`), URLs, and outbound headers.
    /// - Removes any existing `Declarative` entry whose name is absent from `desired`.
    /// - Inserts or replaces every entry in `desired` with `RegistrationSource::Declarative`.
    /// - Leaves all other `RegistrationSource::Runtime` entries untouched.
    pub fn reconcile_declarative(&self, desired: Vec<McpRegistration>) {
        let valid: Vec<(String, RegisteredUpstream)> = desired
            .into_iter()
            .filter_map(|reg| {
                if !is_valid_server_name(&reg.name) {
                    return None;
                }
                let normalized_url = validate_upstream_url(&reg.url).ok()?;
                validate_outbound_headers(&reg.headers).ok()?;
                let key = reg.name.clone();
                Some((
                    key,
                    RegisteredUpstream {
                        name: reg.name,
                        url: normalized_url,
                        policy: normalize_policy(reg.policy),
                        headers: reg.headers,
                        source: RegistrationSource::Declarative,
                        expires_at: expiry_from_ttl(reg.ttl),
                    },
                ))
            })
            .collect();
        let desired_names: HashSet<&str> = valid.iter().map(|(name, _)| name.as_str()).collect();
        let mut guard = self.servers.write().unwrap_or_else(PoisonError::into_inner);
        guard.retain(|name, entry| {
            entry.source != RegistrationSource::Declarative || desired_names.contains(name.as_str())
        });
        for (key, entry) in valid {
            guard.insert(key, entry);
        }
    }

    /// Remove an upstream by name. No-op if absent.
    pub fn deregister(&self, name: &str) {
        self.servers
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(name);
    }

    /// Resolve the URL for `name` if present and unexpired. An expired entry
    /// is lazily dropped from the registry.
    pub fn resolve(&self, name: &str) -> Option<String> {
        self.resolve_at(name, Utc::now())
    }

    /// Test seam: resolve as of `now` instead of `Utc::now()`.
    pub fn resolve_at(&self, name: &str, now: DateTime<Utc>) -> Option<String> {
        self.get_at(name, now).map(|entry| entry.url)
    }

    /// Look up the full [`RegisteredUpstream`] entry for `name` if present and
    /// unexpired. Expired entries are lazily dropped.
    pub fn get(&self, name: &str) -> Option<RegisteredUpstream> {
        self.get_at(name, Utc::now())
    }

    /// Test seam: get as of `now` instead of `Utc::now()`.
    pub fn get_at(&self, name: &str, now: DateTime<Utc>) -> Option<RegisteredUpstream> {
        let mut guard = self.servers.write().unwrap_or_else(PoisonError::into_inner);
        match guard.get(name) {
            Some(entry) if is_expired(entry, now) => {
                guard.remove(name);
                None
            }
            Some(entry) => Some(entry.clone()),
            None => None,
        }
    }

    /// List all unexpired [`RegisteredUpstream`] entries sorted by `name`.
    /// Expired entries are lazily dropped.
    pub fn list(&self) -> Vec<RegisteredUpstream> {
        self.list_at(Utc::now())
    }

    /// Test seam: list as of `now` instead of `Utc::now()`.
    pub fn list_at(&self, now: DateTime<Utc>) -> Vec<RegisteredUpstream> {
        let mut guard = self.servers.write().unwrap_or_else(PoisonError::into_inner);
        guard.retain(|_, entry| !is_expired(entry, now));
        let mut entries: Vec<RegisteredUpstream> = guard.values().cloned().collect();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        entries
    }
}

impl Default for McpRegistry {
    fn default() -> Self {
        Self::new()
    }
}

fn expiry_from_ttl(ttl: Option<Duration>) -> Option<DateTime<Utc>> {
    ttl.and_then(|d| {
        chrono::Duration::from_std(d)
            .ok()
            .and_then(|cd| Utc::now().checked_add_signed(cd))
    })
}

fn is_expired(entry: &RegisteredUpstream, now: DateTime<Utc>) -> bool {
    entry.expires_at.is_some_and(|e| now >= e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_then_resolve_returns_url() {
        let r = McpRegistry::new();
        r.register("alpha".to_string(), "http://alpha.local".to_string(), None);
        assert_eq!(r.resolve("alpha"), Some("http://alpha.local".to_string()));
    }

    #[test]
    fn re_register_same_name_replaces_url_hot_swap() {
        let r = McpRegistry::new();
        r.register("alpha".to_string(), "http://old.local".to_string(), None);
        r.register("alpha".to_string(), "http://new.local".to_string(), None);
        assert_eq!(r.resolve("alpha"), Some("http://new.local".to_string()));
        // still only one entry under the name — hot-swap, not a duplicate.
        assert_eq!(r.servers.read().unwrap().len(), 1);
    }

    #[test]
    fn deregister_then_resolve_returns_none() {
        let r = McpRegistry::new();
        r.register("alpha".to_string(), "http://alpha.local".to_string(), None);
        r.deregister("alpha");
        assert_eq!(r.resolve("alpha"), None);
    }

    #[test]
    fn resolve_unknown_name_returns_none() {
        let r = McpRegistry::new();
        assert_eq!(r.resolve("missing"), None);
    }

    #[test]
    fn ttl_expiry_via_resolve_at() {
        let r = McpRegistry::new();
        let now = Utc::now();
        r.register(
            "alpha".to_string(),
            "http://alpha.local".to_string(),
            Some(Duration::from_secs(10)),
        );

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
        assert!(!r.servers.read().unwrap().contains_key("alpha"));
    }

    #[test]
    fn server_name_validation_accepts_safe_names_and_rejects_unsafe() {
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

    #[test]
    fn validate_upstream_url_accepts_http_https_with_paths_and_queries() {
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

    #[test]
    fn validate_outbound_headers_checks_names_and_values() {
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

    #[test]
    fn register_with_options_normalizes_policy_redacts_debug_and_supports_get_and_list() {
        let r = McpRegistry::new();
        let now = Utc::now();

        assert!(!r.register_with_options(McpRegistration {
            name: "../bad".to_string(),
            url: "http://bad.local/mcp".to_string(),
            ttl: None,
            policy: None,
            headers: HashMap::new(),
        }));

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

        assert!(r.register_with_options(reg));
        assert!(r.register_with_options(McpRegistration {
            name: "alpha".to_string(),
            url: "https://alpha.internal/mcp".to_string(),
            ttl: None,
            policy: Some("   \t  ".to_string()),
            headers: HashMap::new(),
        }));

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
        assert!(r.register_with_options(McpRegistration {
            name: "alpha".to_string(),
            url: "https://alpha-v2.internal/mcp".to_string(),
            ttl: None,
            policy: Some("audit-only".to_string()),
            headers: HashMap::new(),
        }));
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

    #[test]
    fn register_with_options_rejects_bad_url_or_headers_and_handles_max_ttl_without_panic() {
        let r = McpRegistry::new();

        // Invalid URL is rejected without inserting.
        assert!(!r.register_with_options(McpRegistration {
            name: "bad-url".to_string(),
            url: "ftp://bad.local/mcp".to_string(),
            ttl: None,
            policy: None,
            headers: HashMap::new(),
        }));

        // Invalid outbound header is rejected without inserting.
        assert!(!r.register_with_options(McpRegistration {
            name: "bad-hdr".to_string(),
            url: "https://good.local/mcp".to_string(),
            ttl: None,
            policy: None,
            headers: HashMap::from([(
                "Authorization".to_string(),
                "Bearer bad\r\ninjected: 1".to_string(),
            )]),
        }));
        assert!(r.list().is_empty());

        // Huge TTL saturates safely to no-expiry without panicking, and URL is normalized.
        assert!(r.register_with_options(McpRegistration {
            name: "max-ttl".to_string(),
            url: "  HTTPS://good.local/mcp  ".to_string(),
            ttl: Some(Duration::from_secs(u64::MAX)),
            policy: None,
            headers: HashMap::new(),
        }));
        let entry = r.get("max-ttl").unwrap();
        assert_eq!(entry.url, "https://good.local/mcp");
    }

    #[test]
    fn reconcile_declarative_preserves_runtime_replaces_declared_and_prunes_stale() {
        let r = McpRegistry::new();
        r.register(
            "runtime-keep".into(),
            "http://runtime.local/mcp".into(),
            None,
        );
        r.register(
            "shared-srv".into(),
            "http://runtime-old.local/mcp".into(),
            None,
        );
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

    #[test]
    fn a_ttl_is_honoured_from_a_wall_clock_instant_not_a_process_instant() {
        let r = McpRegistry::new();

        // Register with 60s TTL
        r.register(
            "test-server".to_string(),
            "http://test.local".to_string(),
            Some(Duration::from_secs(60)),
        );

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

    #[test]
    fn huge_ttl_in_problematic_range_does_not_panic_and_disables_expiry() {
        let r = McpRegistry::new();

        // 9e12 seconds (~285k years) is in the range where chrono::Duration::from_std
        // succeeds but checked_add_signed can overflow if unchecked `+` is used.
        // With checked_add_signed, overflow saturates to None (no expiry).
        let huge_ttl = Duration::from_secs(9_000_000_000_000u64);

        // This should not panic.
        let success = r.register_with_options(McpRegistration {
            name: "huge-ttl-server".to_string(),
            url: "https://huge.local/mcp".to_string(),
            ttl: Some(huge_ttl),
            policy: None,
            headers: HashMap::new(),
        });
        assert!(success);

        // Entry exists and has no expiry (overflow was caught and resulted in no-expiry).
        let entry = r.get("huge-ttl-server").unwrap();
        assert_eq!(entry.url, "https://huge.local/mcp");
        assert!(entry.expires_at.is_none());
    }
}
