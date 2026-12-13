---
sidebar_position: 11
title: SPIFFE mTLS and OAuth/DPoP identity
description: Authenticate workloads and end users end-to-end with SPIFFE X.509-SVID mTLS, RFC 8693 Token Exchange, and RFC 9449 DPoP sender-constrained tokens—with zero LLM SDK changes.
---

By default, `synapse-gateway` trusts caller-supplied [`x-synapse-*` headers](tenant-attribution.md)
for tenant and user attribution. When untrusted sandboxes, multi-tenant agent pods, or external
clients share a gateway, header trust alone is not enough: a compromised container or misconfigured
caller could forge `x-synapse-tenant` or replay a stolen bearer token from another workload.

Synapse solves this with **SPIFFE X.509-SVID mutual TLS (mTLS)**, a built-in **RFC 8693 OAuth 2.0
Security Token Service (STS)**, **RFC 9449 Demonstrating Proof-of-Possession (DPoP)**, and **OIDC
JWKS verification**—giving every request cryptographic proof of **three distinct principals**
without modifying a single line of application or SDK code.

## Overview and architecture {#overview-and-architecture}

### Why off-the-shelf LLM SDKs need a local identity proxy {#why-sdks-need-a-proxy}

Standard LLM SDKs (`openai`, `@google/genai`) and coding harnesses (`claude-code`, `codex`, `pi`)
speak plain `Authorization: Bearer <api_key>` over HTTP. They cannot natively:

1. **Rotate short-lived SPIFFE X.509-SVID client certificates** pushed to `tmpfs` by Kubernetes CSI
   drivers or SPIRE agents without dropping connections or restarting the process.
2. **Execute RFC 8693 OAuth 2.0 Token Exchanges** (`POST /oauth/token`) scoped to the active tenant
   and end user.
3. **Sign single-use RFC 9449 DPoP proofs** (`htm`, `htu`, `iat`, `jti`, `ath`) with an asymmetric
   `ES256` private key on every HTTP request and retry attempt.

Pairing [`synapse-proxy`](../synapse-family/proxy/overview.md) (as a localhost sidecar or sandbox
egress gateway) with `synapse-gateway` keeps your SDKs completely unchanged while enforcing
zero-trust **three-identity separation** on the wire:

- **End user (`sub` → `RequestCtx.user`)**: Verified from an OIDC JWT (`subject_token` or direct
  `Bearer` token) or asserted by an allowlisted sidecar.
- **Organisation / tenant (`tenant` → `RequestCtx.tenant`)**: Cryptographically bound into the
  signed access token so workloads cannot spoof `x-synapse-tenant`.
- **Workload agent (`PeerSpiffeId` & `act.sub` → `RequestCtx.agent_id`)**: Proven at the transport
  layer by the X.509-SVID URI SAN (for example `spiffe://acme.internal/ns/agents/sa/codex`) and
  locked into the token's RFC 8693 `act.sub` claim so a token minted for one agent pod is rejected
  (`403 Forbidden`) if presented over another workload's mTLS connection.

### End-to-end request flow {#end-to-end-request-flow}

```mermaid
sequenceDiagram
    autonumber
    participant SDK as Sandbox / LLM SDK<br/>(openai, @google/genai, codex)
    participant Proxy as synapse-proxy<br/>(127.0.0.1:8787)
    participant GW as synapse-gateway<br/>(:8443 SPIFFE mTLS + STS)

    SDK->>Proxy: POST http://127.0.0.1:8787/v1/chat/completions<br/>(plain HTTP, dummy api_key)
    Note over Proxy: Resolve ContextStore (tenant, user, optional subject_token)<br/>Strip caller Authorization & DPoP headers
    opt Cache miss or <30s remaining TTL for (tenant, user, sha256(subject_token))
        Proxy->>GW: SPIFFE X.509-SVID mTLS handshake<br/>(PeerSpiffeId = spiffe://acme.internal/ns/agents/sa/codex)
        Proxy->>GW: POST /oauth/token + DPoP proof (htm=POST, htu, jti, pub JWK)
        Note over GW: Verify PeerSpiffeId, trusted_agents / OIDC subject_token,<br/>and DPoP proof; bind cnf.jkt + act.sub into ES256 at+jwt
        GW-->>Proxy: 200 OK {access_token, token_type: "DPoP", expires_in: 300}
    end
    Note over Proxy: Sign fresh single-use ES256 DPoP proof<br/>(htm=POST, htu, iat, jti, ath=sha256(access_token))
    Proxy->>GW: POST /v1/chat/completions over SPIFFE mTLS<br/>Authorization: DPoP <access_token> + DPoP: <proof>
    Note over GW: Verify JWT sig, cnf.jkt == proof JWK, (jkt, jti) replay cache,<br/>ath, htm/htu, and PeerSpiffeId == act.sub
    GW-->>Proxy: 200 OK (buffered JSON or SSE stream)
    Proxy-->>SDK: 200 OK (unchanged OpenAI / Gemini response)
```

---

## Where every signing key comes from (the three-key model) {#three-key-model}

A common operational question when rolling out mTLS + OAuth/DPoP is *which keys operators must
provision versus which keys are automatic*. Synapse uses three distinct cryptographic keys, each
with a strict single responsibility:

| Key | Algorithm & format | Who generates & rotates it | Stored on disk? | Used for |
|---|---|---|---|---|
| **1. SPIFFE Workload Key** | X.509v3 SVID (`URI:spiffe://...` SAN) + EC/RSA private key + CA bundle | **GKE Managed Workload Identity** or **SPIRE Agent** automatically | `tmpfs` memory volume only; hot-reloaded every `30s` | Mutual TLS transport authentication between `synapse-proxy` and `synapse-gateway` |
| **2. DPoP Proof Key** | `ES256` (ECDSA NIST P-256) | **`synapse-proxy`** automatically at startup (`aws-lc-rs`) | **Never** (ephemeral in process RAM) | Signing single-use RFC 9449 `DPoP` proofs and sender-constraining tokens via `cnf.jkt` |
| **3. OAuth / STS Signing Key** | `ES256` PKCS#8 PEM (built-in STS) or `ES256` / `RS256` JWKS (external IdP) | **Platform secret** (`openssl` / Secret Manager), `SYNAPSE_STS_EPHEMERAL_KEY=true`, or **External OIDC IdP** | Secret volume on `synapse-gateway` (or IdP KMS) | Signing and verifying `at+jwt` / OIDC access tokens |

### 1. SPIFFE workload key (`X.509-SVID`) {#spiffe-workload-key}

Each workload receives an X.509-SVID whose Subject Alternative Name (SAN) contains **exactly one
URI SAN** (`spiffe://<trust-domain>/<workload-path>`). You never commit these certificates to Git
or store them in static Kubernetes `Secret` objects:

- **GKE Managed Workload Identity** mounts `certificates.pem`, `private_key.pem`, and
  `ca_certificates.pem` into a read-only `tmpfs` projected volume (typically
  `/var/run/secrets/workload-spiffe-credentials`).
- **SPIRE Agent** writes `svid.pem`, `key.pem`, and `bundle.pem` into the workload bundle directory.

Both `synapse-gateway` (`SYNAPSE_SPIFFE_DIR`) and `synapse-proxy` (`[identity.spiffe].dir`)
auto-detect either directory layout at startup, re-read all three PEM files atomically in the
background every **30 seconds** (retaining the active material with a warning if a mid-rotation read
ever fails), and disable TLS session resumption (`NoServerSessionStorage` / `Resumption::disabled()`)
so rotated client SVIDs and trust bundles take effect immediately on every new connection.

### 2. DPoP proof key (`ES256` P-256, RFC 9449) {#dpop-proof-key}

When `[identity.dpop]` is configured in `synapse-proxy.toml`, `DpopTokenManager` generates a fresh
NIST P-256 keypair **ephemerally in RAM** at process startup using `aws-lc-rs`. There are **zero
setup steps, zero files on disk, and zero KMS dependencies**:

1. During `POST /oauth/token`, `synapse-proxy` signs a DPoP proof embedding its public EC JWK in the
   JOSE header.
2. `synapse-gateway` verifies the proof, computes the **RFC 7638 SHA-256 JWK thumbprint (`jkt`)** of
   that public key, and embeds `"cnf": { "jkt": "<thumbprint>" }` inside the minted access token.
3. On every subsequent upstream request (and every retry attempt), `synapse-proxy` signs a new proof
   with a fresh UUIDv4 `jti`, the HTTP method (`htm`), the canonical target URL without query or
   fragment (`htu`), and the SHA-256 hash of the access token (`ath`).
4. When a proxy pod restarts, it generates a new in-RAM keypair and cleanly exchanges a new token
   bound to its new `jkt`. Even if an access token were ever logged or exfiltrated from memory, an
   attacker cannot use it without the in-RAM P-256 private key.

### 3. OAuth / STS token signing key (`ES256` / `RS256`) {#oauth-sts-signing-key}

`synapse-gateway` supports two token issuers—used individually or side by side:

- **Built-in Synapse STS (`ES256`)**:
  - **Multi-replica production (`SYNAPSE_STS_SIGNING_KEY_PATH`)**: Generate a PKCS#8 EC P-256
    private key once and mount it into all `synapse-gateway` replicas from Kubernetes Secret /
    Cloud Secret Manager so any replica can verify tokens minted by any sibling replica:
    ```bash
    openssl ecparam -name prime256v1 -genkey -noout \
      | openssl pkcs8 -topk8 -nocrypt -out sts-signing-key.pem
    ```
  - **Local dev / single-node (`SYNAPSE_STS_EPHEMERAL_KEY=true`)**: `synapse-gateway` generates an
    in-memory P-256 signing key at startup with zero files to manage.
  - In both modes, `synapse-gateway` derives a deterministic RFC 7638 `kid` and publishes the public
    key set at `GET /.well-known/jwks.json`.
- **External OIDC / OAuth 2.0 Identity Provider (`ES256` or `RS256`)**:
  - Owned by Keycloak, Okta, Auth0, Microsoft Entra ID, Dex, or Google Cloud IAM.
  - `synapse-gateway` never holds the signing private key; it fetches and caches public keys from
    `SYNAPSE_OIDC_JWKS_URL` (5-minute cache TTL, 60-second minimum refresh gate on `kid` rotation)
    and validates `iss` (`SYNAPSE_OIDC_ISSUER`) and optional `aud` (`SYNAPSE_OIDC_AUDIENCE`).

---

## Step-by-step setup walkthroughs {#setup-walkthroughs}

### Setup A: Local end-to-end walkthrough (`openssl` test SPIFFE CA + `strict` mode) {#setup-a-local-walkthrough}

You can run the full zero-trust mTLS + STS + DPoP stack locally on macOS or Linux in five minutes
using `openssl` to simulate a SPIFFE CA.

#### 1. Mint a local SPIFFE root CA, gateway SVID, and proxy SVID {#setup-a-step-1}

Per the SPIFFE X.509-SVID specification, each leaf SVID must carry `basicConstraints = CA:FALSE`,
`keyUsage = digitalSignature`, `extendedKeyUsage = serverAuth, clientAuth`, and **exclusively a
single `URI:spiffe://...` SAN** (no DNS or IP SANs are needed—Synapse verifies the peer's SPIFFE
trust domain and URI SAN directly):

```bash
mkdir -p /tmp/synapse-spiffe/{gateway,proxy}

# 1. Root CA for trust domain acme.internal
openssl ecparam -name prime256v1 -genkey -noout \
  | openssl pkcs8 -topk8 -nocrypt -out /tmp/synapse-spiffe/ca-key.pem
openssl req -x509 -new -key /tmp/synapse-spiffe/ca-key.pem -days 365 \
  -subj "/O=ACME/CN=acme.internal-root-ca" \
  -addext "basicConstraints=critical,CA:TRUE" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" \
  -out /tmp/synapse-spiffe/bundle.pem

# 2. Gateway server SVID (spiffe://acme.internal/ns/synapse/sa/gateway)
openssl ecparam -name prime256v1 -genkey -noout \
  | openssl pkcs8 -topk8 -nocrypt -out /tmp/synapse-spiffe/gateway/key.pem
openssl req -new -key /tmp/synapse-spiffe/gateway/key.pem \
  -subj "/O=ACME" -out /tmp/synapse-spiffe/gateway/svid.csr
cat > /tmp/synapse-spiffe/gateway-ext.cnf <<'EOF'
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature
extendedKeyUsage = serverAuth, clientAuth
subjectAltName = URI:spiffe://acme.internal/ns/synapse/sa/gateway
EOF
openssl x509 -req -in /tmp/synapse-spiffe/gateway/svid.csr \
  -CA /tmp/synapse-spiffe/bundle.pem -CAkey /tmp/synapse-spiffe/ca-key.pem \
  -CAcreateserial -days 7 -extfile /tmp/synapse-spiffe/gateway-ext.cnf \
  -out /tmp/synapse-spiffe/gateway/svid.pem
cp /tmp/synapse-spiffe/bundle.pem /tmp/synapse-spiffe/gateway/bundle.pem

# 3. Proxy client SVID (spiffe://acme.internal/ns/agents/sa/codex)
openssl ecparam -name prime256v1 -genkey -noout \
  | openssl pkcs8 -topk8 -nocrypt -out /tmp/synapse-spiffe/proxy/key.pem
openssl req -new -key /tmp/synapse-spiffe/proxy/key.pem \
  -subj "/O=ACME" -out /tmp/synapse-spiffe/proxy/svid.csr
cat > /tmp/synapse-spiffe/proxy-ext.cnf <<'EOF'
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature
extendedKeyUsage = serverAuth, clientAuth
subjectAltName = URI:spiffe://acme.internal/ns/agents/sa/codex
EOF
openssl x509 -req -in /tmp/synapse-spiffe/proxy/svid.csr \
  -CA /tmp/synapse-spiffe/bundle.pem -CAkey /tmp/synapse-spiffe/ca-key.pem \
  -CAcreateserial -days 7 -extfile /tmp/synapse-spiffe/proxy-ext.cnf \
  -out /tmp/synapse-spiffe/proxy/svid.pem
cp /tmp/synapse-spiffe/bundle.pem /tmp/synapse-spiffe/proxy/bundle.pem
```

#### 2. Start `synapse-gateway` in `strict` mode {#setup-a-step-2}

Create minimal `/tmp/synapse-spiffe/routes.toml` and `/tmp/synapse-spiffe/pricing.toml` files (so
this snippet runs directly from the repository root) and start `synapse-gateway` on `:8443` with
SPIFFE mTLS, an ephemeral STS signing key, and an allowlist restricting tenant/user assertions to
`spiffe://acme.internal/ns/agents/sa/codex`:

```bash
cat > /tmp/synapse-spiffe/routes.toml <<'EOF'
[routes."chat"]
legs = [{ provider = "openai", model = "gpt-4o-mini" }]
EOF

cat > /tmp/synapse-spiffe/pricing.toml <<'EOF'
["openai:gpt-4o-mini"]
input = 0.15
output = 0.60
EOF

export OPENAI_API_KEY="sk-..."
export SYNAPSE_ADDR="127.0.0.1:8443"
export SYNAPSE_PUBLIC_URL="https://127.0.0.1:8443"
export SYNAPSE_ROUTES_PATH="/tmp/synapse-spiffe/routes.toml"
export SYNAPSE_PRICING_PATH="/tmp/synapse-spiffe/pricing.toml"
export SYNAPSE_GUARDRAILS="optional"
export SYNAPSE_AUTH_MODE="strict"
export SYNAPSE_SPIFFE_DIR="/tmp/synapse-spiffe/gateway"
export SYNAPSE_SPIFFE_TRUST_DOMAINS="acme.internal"
export SYNAPSE_STS_EPHEMERAL_KEY="true"
export SYNAPSE_STS_TRUSTED_AGENTS="spiffe://acme.internal/ns/agents/sa/codex"

cargo run --bin synapse-gateway
```

#### 3. Configure and start `synapse-proxy` {#setup-a-step-3}

Write `/tmp/synapse-spiffe/synapse-proxy.toml` so `synapse-proxy` listens on plain HTTP
`127.0.0.1:8787`, binds `tenant` and `user` from its `ContextStore`, presents its SPIFFE SVID over
mTLS, and automatically attaches DPoP tokens and proofs:

```toml title="synapse-proxy.toml"
addr = "127.0.0.1:8787"
admin_addr = "127.0.0.1:8788"
metrics_addr = "127.0.0.1:9091"

[context]
static = { tenant = "acme", workspace = "local-dev", user = "alice" }

[identity.spiffe]
dir = "/tmp/synapse-spiffe/proxy"
server_trust_domains = ["acme.internal"]
refresh_secs = 30

[identity.dpop]
token_url = "https://127.0.0.1:8443/oauth/token"
audience = "synapse-gateway"
scope = "llm:chat"
tenant_context_key = "tenant"
user_context_key = "user"

[[routes]]
name = "llm-gateway"
path_prefix = "/v1"
upstream = "https://127.0.0.1:8443"
auth = "dpop"
require_context = ["tenant"]
request_steps = [
  { inject = { header = "x-synapse-workspace", from_context = "workspace" } },
]
```

Start the proxy:

```bash
SYNAPSE_PROXY_CONFIG_PATH=/tmp/synapse-spiffe/synapse-proxy.toml \
  cargo run --bin synapse-proxy
```

#### 4. Call the proxy with the unmodified Python `openai` SDK {#setup-a-step-4}

Point the standard `openai` client at `http://127.0.0.1:8787/v1` with any placeholder `api_key`:

```python
from openai import OpenAI

client = OpenAI(
    base_url="http://127.0.0.1:8787/v1",
    api_key="unused-local-placeholder",
)

resp = client.chat.completions.create(
    model="chat",
    messages=[{"role": "user", "content": "Hello over SPIFFE mTLS and DPoP!"}],
)
print(resp.choices[0].message.content)
```

Behind the scenes, `synapse-proxy` strips `Authorization: Bearer unused-local-placeholder`, performs
the mTLS + RFC 8693 exchange once, caches the DPoP-bound token in memory, and signs a fresh `ES256`
DPoP proof for `POST https://127.0.0.1:8443/v1/chat/completions`.

---

### Setup B: GKE Managed Workload Identity and SPIRE in Kubernetes {#setup-b-kubernetes}

In Kubernetes, mount X.509-SVIDs via the **GKE Managed Workload Identity** CSI driver
(`workloadcertificates.security.cloud.google.com`) or the **SPIRE CSI driver** (`csi.spiffe.io`),
and share a single PKCS#8 STS signing key across all `synapse-gateway` pods.

#### `synapse-gateway` Deployment excerpt (GKE Managed Workload Identity) {#setup-b-gateway-deployment}

```yaml title="gateway-deployment.yaml"
apiVersion: apps/v1
kind: Deployment
metadata:
  name: synapse-gateway
  namespace: synapse
spec:
  replicas: 3
  selector:
    matchLabels:
      app: synapse-gateway
  template:
    metadata:
      labels:
        app: synapse-gateway
    spec:
      serviceAccountName: synapse-gateway
      containers:
        - name: gateway
          image: sustentabilitas/synapse-gateway:latest
          env:
            - name: SYNAPSE_ADDR
              value: "0.0.0.0:8443"
            # Canonical external URL seen by clients (required behind L7 load balancers / ingress
            # or custom service hostnames so DPoP `htu` verification matches client proofs).
            - name: SYNAPSE_PUBLIC_URL
              value: "https://synapse-gateway.synapse.svc.cluster.local:8443"
            - name: SYNAPSE_AUTH_MODE
              value: "strict"
            - name: SYNAPSE_SPIFFE_DIR
              value: "/var/run/secrets/workload-spiffe-credentials"
            - name: SYNAPSE_SPIFFE_TRUST_DOMAINS
              value: "my-gcp-project.svc.id.goog"
            - name: SYNAPSE_STS_SIGNING_KEY_PATH
              value: "/var/run/secrets/synapse-sts/sts-signing-key.pem"
            - name: SYNAPSE_STS_TRUSTED_AGENTS
              value: "spiffe://my-gcp-project.svc.id.goog/*"
            # Optional: verify end-user OIDC JWTs passed as OBO `subject_token` or direct Bearer
            - name: SYNAPSE_OIDC_JWKS_URL
              value: "https://idp.acme.com/.well-known/jwks.json"
            - name: SYNAPSE_OIDC_ISSUER
              value: "https://idp.acme.com"
            - name: SYNAPSE_OIDC_AUDIENCE
              value: "synapse-gateway"
          volumeMounts:
            - name: spiffe-creds
              mountPath: /var/run/secrets/workload-spiffe-credentials
              readOnly: true
            - name: sts-signing-key
              mountPath: /var/run/secrets/synapse-sts
              readOnly: true
      volumes:
        - name: spiffe-creds
          csi:
            driver: workloadcertificates.security.cloud.google.com
            readOnly: true
        - name: sts-signing-key
          secret:
            secretName: synapse-sts-signing-key
```

:::tip SPIRE directory layout
If you run SPIRE instead of GKE Managed Workload Identity, mount the SPIRE CSI volume at any path
(for example `/run/spire/sockets` or `/var/run/secrets/spiffe.io`) containing `svid.pem`, `key.pem`,
and `bundle.pem`, and point `SYNAPSE_SPIFFE_DIR` (gateway) and `[identity.spiffe].dir` (proxy) to
that directory. No filename flags are needed.
:::

#### Agent pod sidecar (`synapse-proxy.toml`) with On-Behalf-Of (OBO) delegation {#setup-b-proxy-sidecar}

When an agent pod acts on behalf of an authenticated human user, your control plane pushes the
active `org`, `workspace`, and the user's OIDC `user_jwt` into the sidecar's `ContextStore` via
`POST http://127.0.0.1:8788/internal/bind`. Setting `subject_token_context_key = "user_jwt"` causes
`synapse-proxy` to forward that JWT as an RFC 8693 `subject_token` to `POST /oauth/token`:

```toml title="synapse-proxy.toml"
addr = "127.0.0.1:8787"
admin_addr = "127.0.0.1:8788"
metrics_addr = "0.0.0.0:9091"

[identity.spiffe]
dir = "/var/run/secrets/workload-spiffe-credentials"
server_trust_domains = ["my-gcp-project.svc.id.goog"]
refresh_secs = 30

[identity.dpop]
token_url = "https://synapse-gateway.synapse.svc.cluster.local:8443/oauth/token"
audience = "synapse-gateway"
scope = "llm:chat"
tenant_context_key = "org"
subject_token_context_key = "user_jwt"
subject_token_type = "urn:ietf:params:oauth:token-type:access_token"

[[routes]]
name = "llm-gateway"
path_prefix = "/v1"
upstream = "https://synapse-gateway.synapse.svc.cluster.local:8443"
auth = "dpop"
require_context = ["org", "user_jwt"]
request_steps = [
  { inject = { header = "x-synapse-workspace", from_context = "workspace" } },
]
```

During OBO exchange, `synapse-gateway` cryptographically verifies `subject_token` against
`SYNAPSE_OIDC_JWKS_URL`, checks that any requested `scope` is a subset of the user token's scopes
(preventing privilege escalation), rejects conflicting `tenant` or `subject` overrides, and mints a
DPoP-bound token carrying the human user's `sub`, the verified `tenant`, and the sidecar's SPIFFE ID
in `act.sub`.

---

### Setup C: Direct end-user OIDC `Bearer` (`Client-to-Agent`) {#setup-c-direct-oidc-bearer}

Browser frontends, desktop apps, or developer CLIs that call `synapse-gateway` directly (for example
through an HTTPS ingress without a local `synapse-proxy` sidecar) can authenticate with standard OIDC
JWTs (`ES256` or 2048–8192-bit `RS256`):

```bash
export SYNAPSE_AUTH_MODE="strict"
export SYNAPSE_PUBLIC_URL="https://llm.acme.com"
export SYNAPSE_OIDC_JWKS_URL="https://idp.acme.com/.well-known/jwks.json"
export SYNAPSE_OIDC_ISSUER="https://idp.acme.com"
export SYNAPSE_OIDC_AUDIENCE="synapse-gateway"
```

Callers pass their OIDC access or ID token directly:

```bash
curl -s https://llm.acme.com/v1/chat/completions \
  -H "Authorization: Bearer ${OIDC_JWT}" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "chat",
    "messages": [{"role": "user", "content": "Summarise Q3 pipeline changes."}]
  }'
```

:::warning Anti-downgrade protection (RFC 9449 §7.1)
Enabling `Bearer` for direct OIDC callers **never** weakens DPoP workload tokens. If a token contains
a `cnf.jkt` confirmation claim (such as every token minted by `POST /oauth/token`), `synapse-gateway`
refuses to accept it over `Authorization: Bearer` with `401 Unauthorized`
(`WWW-Authenticate: DPoP error="invalid_request", algs="ES256"`, metric outcome `dpop_required`).
:::

---

## Configuration reference {#configuration-reference}

### `synapse-gateway` environment variables {#gateway-environment-variables}

| Variable | Default | Description |
|---|---|---|
| `SYNAPSE_AUTH_MODE` | `disabled` | Inbound authentication policy: `disabled`, `permissive`, or `strict`. Unknown values fail fast at startup. `strict` requires built-in STS or `SYNAPSE_OIDC_JWKS_URL`. |
| `SYNAPSE_PUBLIC_URL` | unset | Canonical external `http` or `https` base URL (no userinfo, query, or fragment) used to reconstruct expected DPoP `htu` URIs behind L7 load balancers or reverse proxies. When unset, `synapse-gateway` derives scheme and authority from the TLS listener and validated `Host` header. |
| `SYNAPSE_SPIFFE_DIR` | unset | Directory containing GKE Managed Workload Identity (`certificates.pem`, `private_key.pem`, `ca_certificates.pem`) or SPIRE (`svid.pem`, `key.pem`, `bundle.pem`) files; hot-reloaded every `30s`. |
| `SYNAPSE_TLS_CERT_PATH` | unset | Explicit PEM certificate chain path. Overrides the SVID cert inside `SYNAPSE_SPIFFE_DIR`, or enables plain HTTPS (no client mTLS) when paired with `SYNAPSE_TLS_KEY_PATH` alone. |
| `SYNAPSE_TLS_KEY_PATH` | unset | Explicit PEM private key path paired with `SYNAPSE_TLS_CERT_PATH`. |
| `SYNAPSE_SPIFFE_BUNDLE_PATH` | unset | Explicit PEM CA trust bundle path. Overrides the bundle inside `SYNAPSE_SPIFFE_DIR`, or enables SPIFFE mTLS when paired with `SYNAPSE_TLS_CERT_PATH` and `SYNAPSE_TLS_KEY_PATH`. |
| `SYNAPSE_SPIFFE_TRUST_DOMAINS` | unset | Comma-separated allowlist of accepted SPIFFE trust domains (for example `acme.internal, stage.acme.internal`). **Required** whenever SPIFFE mTLS (`SYNAPSE_SPIFFE_DIR` or `SYNAPSE_SPIFFE_BUNDLE_PATH`) is configured. |
| `SYNAPSE_STS_SIGNING_KEY_PATH` | unset | Path to a PKCS#8 EC P-256 (`PRIVATE KEY`) PEM file used by the built-in STS to sign `ES256` (`typ: "at+jwt"`) tokens and serve `GET /.well-known/jwks.json`. |
| `SYNAPSE_STS_EPHEMERAL_KEY` | `false` | Set to `true` or `1` to generate an in-RAM P-256 STS signing key at startup (for local dev or single-replica deployments) when `SYNAPSE_STS_SIGNING_KEY_PATH` is unset. |
| `SYNAPSE_STS_ISSUER` | `synapse-sts` | JWT `iss` claim minted into STS tokens and added to the gateway's local JWKS verifier allowlist. |
| `SYNAPSE_STS_TRUSTED_AGENTS` | `*` | Comma-separated rules (`*`, `<trust_domain>/*`, `spiffe://<trust_domain>/*`, or exact `spiffe://<trust_domain>/<path>`) allowed to assert `tenant` / `subject` at `/oauth/token` without an external `subject_token`. Set to `none` to require an OIDC `subject_token` for all tenant/user assertions. |
| `SYNAPSE_OIDC_JWKS_URL` | unset | `http` or `https` URL of an external OIDC / OAuth 2.0 JWKS document (`ES256` and `RS256` keys). Requires `SYNAPSE_OIDC_ISSUER`. |
| `SYNAPSE_OIDC_ISSUER` | unset | Allowed `iss` claim for external OIDC JWTs. Required when `SYNAPSE_OIDC_JWKS_URL` is set. |
| `SYNAPSE_OIDC_AUDIENCE` | unset | Optional required `aud` claim for inbound JWT verification and target `aud` minted by built-in STS (when unset, built-in STS mints `aud = "synapse-gateway"`). |

### Built-in gateway identity endpoints and HTTP responses {#gateway-identity-endpoints}

| Endpoint | Auth required | Description |
|---|---|---|
| `GET /.well-known/jwks.json` | Public | Serves the built-in STS public `ES256` JWK set (`200 OK`), or `404 Not Found` when built-in STS is disabled. |
| `POST /oauth/token` | SPIFFE client SVID + `DPoP` header | RFC 8693 Token Exchange (`application/x-www-form-urlencoded` or `application/json`, max 64 KiB). Returns `{access_token, issued_token_type, token_type: "DPoP", expires_in: 300, scope?}` with `Cache-Control: no-store`. Returns `404` when STS is disabled, `401 invalid_client` without a peer SPIFFE SVID, `403 unauthorized_client` when disallowed by `SYNAPSE_STS_TRUSTED_AGENTS`, or `400` (`invalid_dpop_proof`, `invalid_grant`, `unsupported_grant_type`, `invalid_request`). |
| `/v1/*`, `/v1beta/*`, `/google/*`, `/typesafe/*`, A2A routes | Governed by `SYNAPSE_AUTH_MODE` | Returns `401 Unauthorized` (with RFC 9449 / RFC 6750 `WWW-Authenticate` challenge on the OpenAI surface, or Google `UNAUTHENTICATED` JSON on the Gemini passthrough) or `403 Forbidden` when `PeerSpiffeId != act.sub`. `GET /health` always remains unauthenticated for liveness probes. |

### `synapse-proxy.toml` identity keys {#proxy-configuration-keys}

| Key | Type | Default | Description |
|---|---|---|---|
| `[identity.spiffe].dir` | string | unset | Directory auto-detecting GKE (`certificates.pem`, `private_key.pem`, `ca_certificates.pem`) or SPIRE (`svid.pem`, `key.pem`, `bundle.pem`) client mTLS material. |
| `[identity.spiffe].cert_path` | string | unset | Explicit client SVID PEM path (overrides `dir` when set, or used alongside `key_path` and `bundle_path`). |
| `[identity.spiffe].key_path` | string | unset | Explicit client private key PEM path. |
| `[identity.spiffe].bundle_path` | string | unset | Explicit CA trust bundle PEM path used to verify upstream server X.509-SVIDs. |
| `[identity.spiffe].server_trust_domains` | array of strings | proxy SVID's own trust domain | Allowlist of SPIFFE trust domains accepted on upstream server X.509-SVIDs. |
| `[identity.spiffe].refresh_secs` | integer | `30` | Background SVID and CA bundle reload interval in seconds (must be `>= 1`). |
| `[identity.dpop].token_url` | string | **required** | RFC 8693 token endpoint URL (`http` or `https`, no userinfo or `#fragment`). |
| `[identity.dpop].audience` | string | unset | Optional `audience` form parameter sent on token exchange (for example `"synapse-gateway"`). |
| `[identity.dpop].scope` | string | unset | Optional space-delimited `scope` requested on token exchange. |
| `[identity.dpop].tenant_context_key` | string | unset | `ContextStore` key whose value is sent as the `tenant` exchange parameter and included in the per-tenant token cache key. |
| `[identity.dpop].user_context_key` | string | unset | `ContextStore` key whose value is sent as the `subject` exchange parameter and included in the token cache key. |
| `[identity.dpop].subject_token_context_key` | string | unset | `ContextStore` key holding an external OIDC JWT to forward as RFC 8693 `subject_token` (cached by `sha256(subject_token)`). |
| `[identity.dpop].subject_token_type` | string | `"urn:ietf:params:oauth:token-type:access_token"` | RFC 8693 URN sent as `subject_token_type` whenever `subject_token` is present (`access_token`, `id_token`, or `jwt`). |
| `[[routes]].auth` | `"none"` \| `"dpop"` | `"none"` | Setting `auth = "dpop"` requires `[identity.dpop]`, strips untrusted inbound `Authorization` and `DPoP` headers, exchanges/caches DPoP tokens (refreshing 30s before expiry, bounded to 1,024 entries with per-key miss coalescing), signs a fresh proof per attempt, and invalidates the cached token via compare-and-evict on upstream `401`. |

---

## Zero-downtime rollout (`disabled` → `permissive` → `strict`) {#zero-downtime-rollout}

Roll out cryptographic identity across an existing cluster without dropping a single in-flight
request by progressing through the three `SYNAPSE_AUTH_MODE` stages:

### Mode comparison and header precedence {#mode-comparison-and-header-precedence}

| Behaviour | `disabled` (default) | `permissive` | `strict` |
|---|---|---|---|
| **TLS client SVID** (when SPIFFE mTLS is enabled) | Optional at TLS handshake | Optional at TLS handshake | **Mandatory** at TLS handshake |
| **Request without `Authorization` header** | Allowed | Allowed (`scheme="none", outcome="ok"`) | **Rejected (`401 Unauthorized`)** |
| **Request with invalid `Authorization` or `DPoP` proof** | Not inspected | **Rejected (`401` / `403`)** — broken tokens never silently fall back | **Rejected (`401` / `403`)** |
| **Resolved `RequestCtx.user`** | `x-synapse-user` header | Verified `token.sub` when authenticated; else `x-synapse-user` | Verified `token.sub` only (`x-synapse-user` ignored) |
| **Resolved `RequestCtx.tenant`** | `x-synapse-tenant` header | Verified `token.tenant` (falls back to `x-synapse-tenant` if token omits `tenant`); else `x-synapse-tenant` | Verified `token.tenant` only (`x-synapse-tenant` ignored; ledger falls back to `SYNAPSE_DEFAULT_TENANT` if absent) |
| **Resolved `RequestCtx.agent_id`** | `PeerSpiffeId` (if mTLS) | `PeerSpiffeId`, else `token.act.sub` (enforces `PeerSpiffeId == act.sub` with `403 Forbidden` when both exist) | `PeerSpiffeId`, else `token.act.sub` (enforces `PeerSpiffeId == act.sub` with `403 Forbidden` when both exist) |

Non-identity correlation headers (`x-synapse-workspace`, `x-synapse-thread`, `x-synapse-message`,
`x-synapse-user-task-type`, `x-synapse-ai-task-type`) continue to work unchanged in all modes.

### Migration checklist and Prometheus metrics {#migration-checklist-and-metrics}

1. **Stage 1 — Deploy STS & SPIFFE in `permissive` mode**:
   Configure `SYNAPSE_SPIFFE_DIR`, `SYNAPSE_SPIFFE_TRUST_DOMAINS`, and `SYNAPSE_STS_SIGNING_KEY_PATH`
   (and/or `SYNAPSE_OIDC_JWKS_URL`) with `SYNAPSE_AUTH_MODE=permissive`. Legacy callers without
   tokens keep working, while migrated `synapse-proxy` sidecars begin exchanging DPoP tokens
   immediately.
2. **Stage 2 — Migrate callers and watch metrics**:
   Monitor `synapse_auth_requests_total` on `synapse-gateway` (`:9090/metrics`) and
   `synapse_proxy_token_exchanges_total_total` on `synapse-proxy` (Prometheus appends `_total` to
   the OpenTelemetry instrument name `synapse_proxy_token_exchanges_total`; see
   [Proxy metrics](../synapse-family/proxy/metrics.md)):

   | Prometheus metric | Labels | Values |
   |---|---|---|
   | `synapse_auth_requests_total` | `mode`, `scheme`, `outcome` | `mode`: `permissive` \| `strict`<br/>`scheme`: `dpop` \| `bearer` \| `none` \| `other`<br/>`outcome`: `ok` \| `missing_credentials` \| `invalid_token` \| `invalid_dpop` \| `replayed_jti` \| `dpop_required` \| `agent_mismatch` |
   | `synapse_proxy_token_exchanges_total_total`<br/>*(OTLP: `synapse_proxy_token_exchanges_total`)* | `outcome` | `outcome`: `ok` \| `error` |

   Verify with PromQL that legacy unauthenticated calls (`scheme="none"`) and authentication
   rejections have both dropped to zero over a full traffic cycle:

   ```promql
   # Remaining unauthenticated requests that would fail in strict mode
   sum(rate(synapse_auth_requests_total{mode="permissive", scheme="none"}[5m]))

   # Authentication or DPoP proof errors across migrated workloads
   sum by (scheme, outcome) (
     rate(synapse_auth_requests_total{outcome!="ok"}[5m])
   )

   # Failed RFC 8693 token exchanges on synapse-proxy sidecars
   sum(rate(synapse_proxy_token_exchanges_total_total{outcome="error"}[5m]))
   ```

3. **Stage 3 — Flip `SYNAPSE_AUTH_MODE=strict`**:
   Once `scheme="none"` reaches `0`, set `SYNAPSE_AUTH_MODE=strict`. Every unauthenticated connection
   is now rejected at the TLS handshake or HTTP auth layer, and `x-synapse-tenant` / `x-synapse-user`
   can no longer be spoofed by any client.
