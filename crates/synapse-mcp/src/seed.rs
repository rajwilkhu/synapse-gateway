//! Boot-time static seed of `McpRegistry` from `mcp.toml` with `${ENV_VAR}`
//! outbound header credential expansion.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::registry::{
    is_valid_server_name, normalize_policy, validate_outbound_headers, validate_upstream_url,
    McpRegistration, McpRegistry, RedactedHeaders,
};

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct McpSeedFile {
    #[serde(default)]
    pub mcp_servers: Vec<McpSeedServer>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct McpSeedServer {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::registry::deserialize_policy"
    )]
    pub policy: Option<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub headers: HashMap<String, String>,
}

impl std::fmt::Debug for McpSeedServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpSeedServer")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("ttl_seconds", &self.ttl_seconds)
            .field("policy", &self.policy)
            .field("headers", &RedactedHeaders(&self.headers))
            .finish()
    }
}

/// Parse `mcp.toml` content, validating server names, upstream URLs, and
/// outbound headers after expanding `${VAR_NAME}` placeholders against `env`.
pub fn parse_seed_toml_with_env(
    raw: &str,
    env: &HashMap<String, String>,
) -> anyhow::Result<McpSeedFile> {
    let mut file: McpSeedFile = toml::from_str(raw).map_err(|err| {
        anyhow::anyhow!("parsing mcp seed TOML: {}", sanitize_toml_error(raw, &err))
    })?;
    let mut seen_names = HashSet::with_capacity(file.mcp_servers.len());

    for server in &mut file.mcp_servers {
        if !is_valid_server_name(&server.name) {
            anyhow::bail!("invalid mcp seed server name {:?}", server.name);
        }
        if !seen_names.insert(server.name.clone()) {
            anyhow::bail!("duplicate mcp seed server name {:?}", server.name);
        }
        server.url = validate_upstream_url(&server.url)
            .with_context(|| format!("invalid url for mcp seed server '{}'", server.name))?;
        server.policy = normalize_policy(server.policy.take());
        server.headers = expand_headers_with_env(&server.headers, env, &server.name)?;
    }

    Ok(file)
}

/// Expand `${ENV_VAR}` placeholders (`$${LITERAL}` escape) across outbound headers
/// for `server_name` and validate all resulting header names and values.
pub fn expand_headers_with_env(
    raw: &HashMap<String, String>,
    env: &HashMap<String, String>,
    server_name: &str,
) -> anyhow::Result<HashMap<String, String>> {
    let mut keys: Vec<&String> = raw.keys().collect();
    keys.sort_unstable();
    let mut expanded = HashMap::with_capacity(raw.len());
    for key in keys {
        if let Some(raw_val) = raw.get(key) {
            let val = expand_header_value(server_name, key, raw_val, env)?;
            expanded.insert(key.clone(), val);
        }
    }
    validate_outbound_headers(&expanded)
        .with_context(|| format!("invalid headers for mcp seed server '{server_name}'"))?;
    Ok(expanded)
}

/// Parse `mcp.toml` content using [`std::env::vars`] for `${VAR_NAME}` header
/// expansion.
pub fn parse_seed_toml(raw: &str) -> anyhow::Result<McpSeedFile> {
    let env: HashMap<String, String> = std::env::vars().collect();
    parse_seed_toml_with_env(raw, &env)
}

/// Build validated [`McpRegistration`] entries from seed servers, skipping
/// invalid or duplicate entries with a warning without mutating [`McpRegistry`].
pub fn build_seed_registrations(servers: &[McpSeedServer]) -> Vec<McpRegistration> {
    let mut out = Vec::with_capacity(servers.len());
    let mut seen_names = HashSet::with_capacity(servers.len());

    for server in servers {
        if !is_valid_server_name(&server.name) {
            warn!(
                name = ?server.name,
                "skipping mcp seed server: invalid server name"
            );
            continue;
        }
        if !seen_names.insert(server.name.clone()) {
            warn!(
                name = ?server.name,
                "skipping mcp seed server: duplicate server name"
            );
            continue;
        }
        let normalized_url = match validate_upstream_url(&server.url) {
            Ok(url) => url,
            Err(error) => {
                warn!(
                    name = ?server.name,
                    error = %error,
                    "skipping mcp seed server: invalid upstream url"
                );
                continue;
            }
        };
        if let Err(error) = validate_outbound_headers(&server.headers) {
            warn!(
                name = ?server.name,
                error = %error,
                "skipping mcp seed server: invalid outbound headers"
            );
            continue;
        }
        out.push(McpRegistration {
            name: server.name.clone(),
            url: normalized_url,
            ttl: server.ttl_seconds.map(Duration::from_secs),
            policy: normalize_policy(server.policy.clone()),
            headers: server.headers.clone(),
        });
    }
    out
}

/// Register each [`McpSeedServer`] in `registry`, skipping invalid or
/// duplicate entries with a warning. Never logs header values.
pub fn seed_servers(registry: &McpRegistry, servers: &[McpSeedServer]) {
    let registrations = build_seed_registrations(servers);
    let seeded_count = registrations.len();
    registry.reconcile_declarative(registrations);
    info!(count = seeded_count, "seeded mcp servers");
}

/// Read `mcp.toml` from `path`, expand `${VAR_NAME}` placeholders against
/// `env`, and register the resulting servers in `registry`.
pub fn seed_from_path_with_env(
    registry: &McpRegistry,
    path: impl AsRef<Path>,
    env: &HashMap<String, String>,
) -> anyhow::Result<()> {
    let path = path.as_ref();
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading mcp seed file {}", path.display()))?;
    let file = parse_seed_toml_with_env(&raw, env)?;
    seed_servers(registry, &file.mcp_servers);
    Ok(())
}

/// Read `mcp.toml` from `path`, expand `${VAR_NAME}` placeholders from
/// [`std::env::vars`], and register the resulting servers in `registry`.
pub fn seed_from_path(registry: &McpRegistry, path: impl AsRef<Path>) -> anyhow::Result<()> {
    let env: HashMap<String, String> = std::env::vars().collect();
    seed_from_path_with_env(registry, path, &env)
}

fn sanitize_toml_error(raw: &str, err: &toml::de::Error) -> String {
    let msg = redact_serde_string_values(err.message());
    match err.span() {
        Some(span) => {
            let byte_idx = span.start.min(raw.len());
            let prefix = raw.get(..byte_idx).unwrap_or_default();
            let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
            let col = match prefix.rfind('\n') {
                Some(pos) => prefix.get(pos + 1..).unwrap_or_default().chars().count() + 1,
                None => prefix.chars().count() + 1,
            };
            format!("line {line}, column {col}: {msg}")
        }
        None => msg,
    }
}

fn redact_serde_string_values(msg: &str) -> String {
    const MARKER: &str = "string \"";
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    while let Some(idx) = rest.find(MARKER) {
        out.push_str(&rest[..idx]);
        out.push_str("string \"[REDACTED]\"");
        let after = &rest[idx + MARKER.len()..];
        let mut escaped = false;
        let mut end_offset = after.len();
        for (i, ch) in after.char_indices() {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                end_offset = i + 1;
                break;
            }
        }
        rest = &after[end_offset..];
    }
    out.push_str(rest);
    out
}

fn is_valid_env_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn expand_header_value(
    server_name: &str,
    header_key: &str,
    raw: &str,
    env: &HashMap<String, String>,
) -> anyhow::Result<String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(dollar_idx) = rest.find('$') {
        out.push_str(&rest[..dollar_idx]);
        let after_dollar = &rest[dollar_idx + 1..];
        if let Some(after_escaped) = after_dollar.strip_prefix("${") {
            out.push_str("${");
            rest = after_escaped;
        } else if let Some(after_open) = after_dollar.strip_prefix('{') {
            let Some(close_idx) = after_open.find('}') else {
                anyhow::bail!(
                    "mcp seed server '{}' header '{}' has unclosed '${{...}}' placeholder",
                    server_name,
                    header_key
                );
            };
            let var_name = &after_open[..close_idx];
            if var_name.is_empty() {
                anyhow::bail!(
                    "mcp seed server '{}' header '{}' has empty '${{}}' placeholder",
                    server_name,
                    header_key
                );
            }
            if !is_valid_env_var_name(var_name) {
                anyhow::bail!(
                    "mcp seed server '{}' header '{}' has invalid environment variable name '{}'",
                    server_name,
                    header_key,
                    var_name
                );
            }
            let val = match env.get(var_name) {
                Some(v) if !v.is_empty() => v,
                Some(_) => {
                    anyhow::bail!(
                        "mcp seed server '{}' header '{}' references empty environment variable '{}'",
                        server_name,
                        header_key,
                        var_name
                    );
                }
                None => {
                    anyhow::bail!(
                        "mcp seed server '{}' header '{}' references unset environment variable '{}'",
                        server_name,
                        header_key,
                        var_name
                    );
                }
            };
            out.push_str(val);
            rest = &after_open[close_idx + 1..];
        } else {
            out.push('$');
            rest = after_dollar;
        }
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_seed_toml_interpolates_env_escapes_literals_and_normalizes_policy() {
        let raw = r#"
[[mcp_servers]]
name = "github"
url = "https://mcp.github.internal/mcp"
policy = "  strict-tools  "
ttl_seconds = 86400
headers = { Authorization = "Bearer ${GITHUB_MCP_TOKEN}", X-Multi = "${TENANT_PREFIX}:${REGION_ID}", X-Literal = "$${NOT_EXPANDED}/$plain" }

[[mcp_servers]]
name = "erp"
url = "http://erp.internal:8080/mcp"
policy = "   "
"#;
        let env = HashMap::from([
            ("GITHUB_MCP_TOKEN".to_string(), "ghs_secret_123".to_string()),
            ("TENANT_PREFIX".to_string(), "acme".to_string()),
            ("REGION_ID".to_string(), "eu1".to_string()),
        ]);

        let parsed = parse_seed_toml_with_env(raw, &env).unwrap();
        assert_eq!(parsed.mcp_servers.len(), 2);

        let gh = &parsed.mcp_servers[0];
        assert_eq!(gh.name, "github");
        assert_eq!(gh.url, "https://mcp.github.internal/mcp");
        assert_eq!(gh.policy.as_deref(), Some("strict-tools"));
        assert_eq!(gh.ttl_seconds, Some(86400));
        assert_eq!(
            gh.headers.get("Authorization").map(String::as_str),
            Some("Bearer ghs_secret_123")
        );
        assert_eq!(
            gh.headers.get("X-Multi").map(String::as_str),
            Some("acme:eu1")
        );
        assert_eq!(
            gh.headers.get("X-Literal").map(String::as_str),
            Some("${NOT_EXPANDED}/$plain")
        );

        // Debug redacts header secrets on McpSeedServer too.
        let debug_str = format!("{gh:?}");
        assert!(!debug_str.contains("ghs_secret_123"));
        assert!(debug_str.contains("[REDACTED]"));

        let erp = &parsed.mcp_servers[1];
        assert_eq!(erp.policy, None);
    }

    #[test]
    fn parse_seed_toml_empty_or_comments_yields_empty_list() {
        let env = HashMap::new();
        assert!(parse_seed_toml_with_env("", &env)
            .unwrap()
            .mcp_servers
            .is_empty());
        assert!(parse_seed_toml_with_env("# comment only\n", &env)
            .unwrap()
            .mcp_servers
            .is_empty());
    }

    #[test]
    fn parse_seed_toml_fails_fast_on_missing_or_empty_or_malformed_env_var() {
        let missing_raw = r#"
[[mcp_servers]]
name = "github"
url = "https://mcp.github.internal/mcp"
headers = { Authorization = "Bearer ${MISSING_TOKEN}" }
"#;
        let err = parse_seed_toml_with_env(missing_raw, &HashMap::new()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("github"), "got: {msg}");
        assert!(msg.contains("Authorization"), "got: {msg}");
        assert!(msg.contains("MISSING_TOKEN"), "got: {msg}");

        let empty_env = HashMap::from([("MISSING_TOKEN".to_string(), String::new())]);
        let err = parse_seed_toml_with_env(missing_raw, &empty_env).unwrap_err();
        assert!(err.to_string().contains("MISSING_TOKEN"));

        for bad_placeholder in [
            "Bearer ${UNCLOSED",
            "Bearer ${}",
            "Bearer ${123BAD}",
            "Bearer ${BAD-NAME}",
        ] {
            let raw = format!(
                r#"
[[mcp_servers]]
name = "github"
url = "https://mcp.github.internal/mcp"
headers = {{ Authorization = {bad_placeholder:?} }}
"#
            );
            assert!(
                parse_seed_toml_with_env(&raw, &HashMap::new()).is_err(),
                "expected error for placeholder {bad_placeholder:?}"
            );
        }
    }

    #[test]
    fn parse_seed_toml_rejects_invalid_name_duplicate_name_invalid_url_and_crlf_headers() {
        let bad_name = r#"
[[mcp_servers]]
name = "../evil"
url = "https://mcp.github.internal/mcp"
"#;
        assert!(parse_seed_toml_with_env(bad_name, &HashMap::new()).is_err());

        let duplicate_name = r#"
[[mcp_servers]]
name = "github"
url = "https://mcp1.github.internal/mcp"

[[mcp_servers]]
name = "github"
url = "https://mcp2.github.internal/mcp"
"#;
        let dup_err = parse_seed_toml_with_env(duplicate_name, &HashMap::new()).unwrap_err();
        assert!(dup_err.to_string().contains("duplicate"));

        let bad_url = r#"
[[mcp_servers]]
name = "github"
url = "ftp://mcp.github.internal/mcp"
"#;
        assert!(parse_seed_toml_with_env(bad_url, &HashMap::new()).is_err());

        let crlf_from_env = r#"
[[mcp_servers]]
name = "github"
url = "https://mcp.github.internal/mcp"
headers = { Authorization = "Bearer ${BAD_SECRET}" }
"#;
        let env = HashMap::from([(
            "BAD_SECRET".to_string(),
            "secret\r\nX-Injected: 1".to_string(),
        )]);
        let err = parse_seed_toml_with_env(crlf_from_env, &env).unwrap_err();
        assert!(!err.to_string().contains("secret"));
    }

    #[test]
    fn seed_from_path_with_env_populates_registry() {
        let tmp_path = std::env::temp_dir().join(format!(
            "synapse-mcp-seed-test-{}-{}.toml",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(
            &tmp_path,
            r#"
[[mcp_servers]]
name = "erp"
url = "https://erp.internal/mcp"
policy = "strict-erp"
ttl_seconds = 3600
headers = { Authorization = "Bearer ${ERP_TOKEN}" }
"#,
        )
        .unwrap();

        let env = HashMap::from([("ERP_TOKEN".to_string(), "erp-live-token".to_string())]);
        let registry = McpRegistry::new();
        seed_from_path_with_env(&registry, &tmp_path, &env).unwrap();
        let _ = std::fs::remove_file(&tmp_path);

        let entry = registry.get("erp").expect("seeded erp server");
        assert_eq!(entry.url, "https://erp.internal/mcp");
        assert_eq!(entry.policy.as_deref(), Some("strict-erp"));
        assert_eq!(
            entry.headers.get("Authorization").map(String::as_str),
            Some("Bearer erp-live-token")
        );
    }

    #[test]
    fn seed_servers_skips_invalid_and_duplicate_entries() {
        let registry = McpRegistry::new();
        let servers = vec![
            McpSeedServer {
                name: "bad\nname".to_string(),
                url: "https://bad.internal/mcp".to_string(),
                ttl_seconds: None,
                policy: None,
                headers: HashMap::new(),
            },
            McpSeedServer {
                name: "bad-url".to_string(),
                url: "ftp://bad.internal/mcp".to_string(),
                ttl_seconds: None,
                policy: None,
                headers: HashMap::new(),
            },
            McpSeedServer {
                name: "bad-headers".to_string(),
                url: "https://bad.internal/mcp".to_string(),
                ttl_seconds: None,
                policy: None,
                headers: HashMap::from([(
                    "Authorization".to_string(),
                    "Bearer bad\r\ninjected: 1".to_string(),
                )]),
            },
            McpSeedServer {
                name: "erp".to_string(),
                url: "  HTTPS://erp-first.internal/mcp  ".to_string(),
                ttl_seconds: Some(u64::MAX),
                policy: Some("  strict-erp  ".to_string()),
                headers: HashMap::new(),
            },
            McpSeedServer {
                name: "erp".to_string(),
                url: "https://erp-duplicate.internal/mcp".to_string(),
                ttl_seconds: None,
                policy: None,
                headers: HashMap::new(),
            },
        ];

        seed_servers(&registry, &servers);

        let listed = registry.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "erp");
        assert_eq!(listed[0].url, "https://erp-first.internal/mcp");
        assert_eq!(listed[0].policy.as_deref(), Some("strict-erp"));
        assert_eq!(
            listed[0].source,
            crate::registry::RegistrationSource::Declarative
        );
    }

    #[test]
    fn expand_headers_with_env_interpolates_escapes_and_rejects_missing_or_crlf() {
        let raw = HashMap::from([
            ("Authorization".to_string(), "Bearer ${API_TOK}".to_string()),
            ("X-Lit".to_string(), "$${KEEP}".to_string()),
        ]);
        let env = HashMap::from([("API_TOK".to_string(), "tok_123".to_string())]);
        let expanded = expand_headers_with_env(&raw, &env, "k8s-mcp").unwrap();
        assert_eq!(expanded["Authorization"], "Bearer tok_123");
        assert_eq!(expanded["X-Lit"], "${KEEP}");

        assert!(expand_headers_with_env(&raw, &HashMap::new(), "k8s-mcp").is_err());
    }

    #[test]
    fn parse_seed_toml_error_never_echoes_secret_source_lines_or_values() {
        let secret = "sk-super-secret-xyz";
        let syntax_err_toml = format!(
            "[[mcp_servers]]\nname = \"erp\"\nurl = \"https://erp.internal/mcp\"\nheaders = {{ Authorization = \"Bearer {secret}\", broken = }}\n"
        );
        let err1 = format!(
            "{:#}",
            parse_seed_toml_with_env(&syntax_err_toml, &HashMap::new()).unwrap_err()
        );
        assert!(
            !err1.contains(secret),
            "syntax error leaked secret header line: {err1}"
        );
        assert!(err1.contains("line 4"), "expected line number in: {err1}");

        let wrong_type_toml = format!(
            "[[mcp_servers]]\nname = \"erp\"\nurl = \"https://erp.internal/mcp\"\nheaders = \"Bearer {secret}\"\n"
        );
        let err2 = format!(
            "{:#}",
            parse_seed_toml_with_env(&wrong_type_toml, &HashMap::new()).unwrap_err()
        );
        assert!(
            !err2.contains(secret),
            "type error leaked secret string value: {err2}"
        );
    }
}
