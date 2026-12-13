---
sidebar_position: 11
title: Identidad SPIFFE mTLS y OAuth/DPoP
description: Autentica cargas de trabajo y usuarios finales de extremo a extremo con SPIFFE X.509-SVID mTLS, RFC 8693 Token Exchange y tokens restringidos al emisor mediante RFC 9449 DPoP, sin cambios en los SDK de LLM.
---

Por defecto, `synapse-gateway` confía en los [encabezados `x-synapse-*`](tenant-attribution.md)
enviados por quien llama para atribuir el tenant y el usuario. Cuando sandboxes no confiables, pods
de agentes multitenant o clientes externos comparten un mismo gateway, confiar únicamente en los
encabezados no basta: un contenedor comprometido o un cliente mal configurado podría falsificar
`x-synapse-tenant` o reutilizar un token portador (`Bearer`) robado desde otra carga de trabajo.

Synapse resuelve esto mediante **TLS mutuo (mTLS) con SPIFFE X.509-SVID**, un **Security Token
Service (STS) OAuth 2.0 integrado conforme a RFC 8693**, **Demonstrating Proof-of-Possession (DPoP)
conforme a RFC 9449** y **verificación OIDC mediante JWKS**, aportando a cada petición una prueba
criptográfica de **tres identidades distintas** sin modificar una sola línea del código de la
aplicación ni de los SDK.

## Visión general y arquitectura {#overview-and-architecture}

### Por qué los SDK de LLM estándar necesitan un proxy de identidad local {#why-sdks-need-a-proxy}

Los SDK de LLM estándar (`openai`, `@google/genai`) y los arneses de programación (`claude-code`,
`codex`, `pi`) hablan `Authorization: Bearer <api_key>` plano sobre HTTP. De forma nativa no pueden:

1. **Rotar certificados cliente SPIFFE X.509-SVID de vida corta** inyectados en `tmpfs` por drivers
   CSI de Kubernetes o agentes SPIRE sin cortar conexiones ni reiniciar el proceso.
2. **Ejecutar intercambios de tokens OAuth 2.0 conforme a RFC 8693** (`POST /oauth/token`) acotados
   al tenant y al usuario final activos.
3. **Firmar pruebas DPoP RFC 9449 de un solo uso** (`htm`, `htu`, `iat`, `jti`, `ath`) con una clave
   privada asimétrica `ES256` en cada petición HTTP y en cada reintento.

Combinar [`synapse-proxy`](../synapse-family/proxy/overview.md) (como sidecar en `localhost` o
gateway de salida del sandbox) con `synapse-gateway` mantiene tus SDK completamente intactos mientras
aplica una **separación zero-trust de tres identidades** en la red:

- **Usuario final (`sub` → `RequestCtx.user`)**: Verificado a partir de un JWT OIDC (`subject_token`
  o token `Bearer` directo) o declarado por un sidecar autorizado.
- **Organización / tenant (`tenant` → `RequestCtx.tenant`)**: Vinculado criptográficamente dentro
  del token de acceso firmado para que ninguna carga de trabajo pueda falsificar `x-synapse-tenant`.
- **Agente / carga de trabajo (`PeerSpiffeId` y `act.sub` → `RequestCtx.agent_id`)**: Demostrado en
  la capa de transporte por el URI SAN del X.509-SVID (por ejemplo,
  `spiffe://acme.internal/ns/agents/sa/codex`) y sellado en el claim `act.sub` (RFC 8693) del token,
  de modo que un token emitido para un pod de agente sea rechazado (`403 Forbidden`) si se presenta
  sobre la conexión mTLS de otra carga de trabajo.

### Flujo de petición de extremo a extremo {#end-to-end-request-flow}

```mermaid
sequenceDiagram
    autonumber
    participant SDK as Sandbox / SDK de LLM<br/>(openai, @google/genai, codex)
    participant Proxy as synapse-proxy<br/>(127.0.0.1:8787)
    participant GW as synapse-gateway<br/>(:8443 SPIFFE mTLS + STS)

    SDK->>Proxy: POST http://127.0.0.1:8787/v1/chat/completions<br/>(HTTP plano, api_key ficticia)
    Note over Proxy: Resuelve ContextStore (tenant, user, subject_token opcional)<br/>Elimina encabezados Authorization y DPoP del cliente
    opt Fallo de caché o <30s de TTL restante para (tenant, user, sha256(subject_token))
        Proxy->>GW: Handshake mTLS SPIFFE X.509-SVID<br/>(PeerSpiffeId = spiffe://acme.internal/ns/agents/sa/codex)
        Proxy->>GW: POST /oauth/token + prueba DPoP (htm=POST, htu, jti, JWK pública)
        Note over GW: Verifica PeerSpiffeId, trusted_agents / subject_token OIDC<br/>y prueba DPoP; vincula cnf.jkt + act.sub en at+jwt ES256
        GW-->>Proxy: 200 OK {access_token, token_type: "DPoP", expires_in: 300}
    end
    Note over Proxy: Firma nueva prueba DPoP ES256 de un solo uso<br/>(htm=POST, htu, iat, jti, ath=sha256(access_token))
    Proxy->>GW: POST /v1/chat/completions sobre SPIFFE mTLS<br/>Authorization: DPoP <access_token> + DPoP: <proof>
    Note over GW: Verifica firma JWT, cnf.jkt == JWK de la prueba, caché antireplay (jkt, jti),<br/>ath, htm/htu y PeerSpiffeId == act.sub
    GW-->>Proxy: 200 OK (JSON en búfer o flujo SSE)
    Proxy-->>SDK: 200 OK (respuesta OpenAI / Gemini sin cambios)
```

---

## De dónde procede cada clave de firma (el modelo de tres claves) {#three-key-model}

Una pregunta operativa habitual al desplegar mTLS + OAuth/DPoP es *qué claves debe aprovisionar el
operador frente a cuáles son automáticas*. Synapse utiliza tres claves criptográficas distintas,
cada una con una única responsabilidad estricta:

| Clave | Algoritmo y formato | Quién la genera y rota | ¿Se guarda en disco? | Uso |
|---|---|---|---|---|
| **1. Clave de carga de trabajo SPIFFE** | X.509v3 SVID (SAN `URI:spiffe://...`) + clave privada EC/RSA + bundle de CA | **GKE Managed Workload Identity** o **SPIRE Agent** automáticamente | Solo en volumen `tmpfs` en memoria; recarga en caliente cada `30s` | Autenticación mutua TLS de transporte entre `synapse-proxy` y `synapse-gateway` |
| **2. Clave de prueba DPoP** | `ES256` (ECDSA NIST P-256) | **`synapse-proxy`** automáticamente al arrancar (`aws-lc-rs`) | **Nunca** (efímera en la RAM del proceso) | Firma de pruebas `DPoP` RFC 9449 de un solo uso y vinculación del token mediante `cnf.jkt` |
| **3. Clave de firma OAuth / STS** | PEM PKCS#8 `ES256` (STS integrado) o JWKS `ES256` / `RS256` (IdP externo) | **Secreto de plataforma** (`openssl` / Secret Manager), `SYNAPSE_STS_EPHEMERAL_KEY=true` o **IdP OIDC externo** | Volumen Secret en `synapse-gateway` (o KMS del IdP) | Firma y verificación de tokens de acceso `at+jwt` / OIDC |

### 1. Clave de carga de trabajo SPIFFE (`X.509-SVID`) {#spiffe-workload-key}

Cada carga de trabajo recibe un X.509-SVID cuyo Subject Alternative Name (SAN) contiene
**exactamente un URI SAN** (`spiffe://<trust-domain>/<workload-path>`). Nunca guardas estos
certificados en Git ni en objetos `Secret` estáticos de Kubernetes:

- **GKE Managed Workload Identity** monta `certificates.pem`, `private_key.pem` y
  `ca_certificates.pem` en un volumen proyectado `tmpfs` de solo lectura (habitualmente
  `/var/run/secrets/workload-spiffe-credentials`).
- **SPIRE Agent** escribe `svid.pem`, `key.pem` y `bundle.pem` en el directorio del bundle de la
  carga de trabajo.

Tanto `synapse-gateway` (`SYNAPSE_SPIFFE_DIR`) como `synapse-proxy` (`[identity.spiffe].dir`)
detectan automáticamente cualquiera de los dos esquemas de directorio al arrancar, releen los tres
archivos PEM de forma atómica en segundo plano cada **30 segundos** (conservando el material activo
con una advertencia si falla una lectura en mitad de una rotación) y desactivan la reanudación de
sesiones TLS (`NoServerSessionStorage` / `Resumption::disabled()`) para que los SVID de cliente
rotados y los bundles de confianza entren en vigor de inmediato en cada nueva conexión.

### 2. Clave de prueba DPoP (`ES256` P-256, RFC 9449) {#dpop-proof-key}

Cuando se configura `[identity.dpop]` en `synapse-proxy.toml`, `DpopTokenManager` genera un par de
claves NIST P-256 nuevo **de forma efímera en RAM** al iniciar el proceso usando `aws-lc-rs`. Hay
**cero pasos de configuración manual, cero archivos en disco y cero dependencias de KMS**:

1. Durante `POST /oauth/token`, `synapse-proxy` firma una prueba DPoP que incrusta su JWK pública EC
   en el encabezado JOSE.
2. `synapse-gateway` verifica la prueba, calcula la **huella SHA-256 JWK conforme a RFC 7638
   (`jkt`)** de esa clave pública e incrusta `"cnf": { "jkt": "<thumbprint>" }` dentro del token de
   acceso emitido.
3. En cada petición posterior al upstream (y en cada intento de reintento), `synapse-proxy` firma una
   prueba nueva con un `jti` UUIDv4 único, el método HTTP (`htm`), la URL canónica de destino sin
   query ni fragmento (`htu`) y el hash SHA-256 del token de acceso (`ath`).
4. Cuando un pod del proxy se reinicia, genera un nuevo par de claves en RAM e intercambia
   limpiamente un token nuevo vinculado a su nuevo `jkt`. Incluso si un token de acceso llegara a
   filtrarse en registros o de la memoria, un atacante no puede utilizarlo sin la clave privada P-256
   residente en RAM.

### 3. Clave de firma de tokens OAuth / STS (`ES256` / `RS256`) {#oauth-sts-signing-key}

`synapse-gateway` admite dos emisores de tokens, que pueden usarse por separado o simultáneamente:

- **STS integrado de Synapse (`ES256`)**:
  - **Producción multirréplica (`SYNAPSE_STS_SIGNING_KEY_PATH`)**: Genera una vez una clave privada
    EC P-256 en formato PKCS#8 y móntala en todas las réplicas de `synapse-gateway` desde un
    Kubernetes Secret o Cloud Secret Manager para que cualquier réplica pueda verificar los tokens
    emitidos por cualquier otra réplica:
    ```bash
    openssl ecparam -name prime256v1 -genkey -noout \
      | openssl pkcs8 -topk8 -nocrypt -out sts-signing-key.pem
    ```
  - **Desarrollo local / nodo único (`SYNAPSE_STS_EPHEMERAL_KEY=true`)**: `synapse-gateway` genera
    una clave de firma P-256 en memoria al arrancar sin gestionar archivos.
  - En ambos modos, `synapse-gateway` deriva un `kid` determinista conforme a RFC 7638 y publica el
    conjunto de claves públicas en `GET /.well-known/jwks.json`.
- **Proveedor de identidad (IdP) OIDC / OAuth 2.0 externo (`ES256` o `RS256`)**:
  - Gestionado por Keycloak, Okta, Auth0, Microsoft Entra ID, Dex o Google Cloud IAM.
  - `synapse-gateway` nunca posee la clave privada de firma; descarga y almacena en caché las claves
    públicas desde `SYNAPSE_OIDC_JWKS_URL` (TTL de caché de 5 minutos, intervalo mínimo de refresco
    de 60 segundos ante rotación de `kid`) y valida `iss` (`SYNAPSE_OIDC_ISSUER`) y opcionalmente
    `aud` (`SYNAPSE_OIDC_AUDIENCE`).

---

## Guías paso a paso de configuración {#setup-walkthroughs}

### Configuración A: Recorrido local de extremo a extremo (CA SPIFFE de prueba con `openssl` + modo `strict`) {#setup-a-local-walkthrough}

Puedes ejecutar toda la pila zero-trust mTLS + STS + DPoP localmente en macOS o Linux en cinco
minutos utilizando `openssl` para simular una CA SPIFFE.

#### 1. Emitir una CA raíz SPIFFE local, el SVID del gateway y el SVID del proxy {#setup-a-step-1}

Según la especificación SPIFFE X.509-SVID, cada SVID hoja debe incluir `basicConstraints = CA:FALSE`,
`keyUsage = digitalSignature`, `extendedKeyUsage = serverAuth, clientAuth` y **exclusivamente un
único SAN `URI:spiffe://...`** (no se necesitan SAN de DNS ni de IP: Synapse verifica directamente el
dominio de confianza SPIFFE y el URI SAN del par):

```bash
mkdir -p /tmp/synapse-spiffe/{gateway,proxy}

# 1. CA raíz para el dominio de confianza acme.internal
openssl ecparam -name prime256v1 -genkey -noout \
  | openssl pkcs8 -topk8 -nocrypt -out /tmp/synapse-spiffe/ca-key.pem
openssl req -x509 -new -key /tmp/synapse-spiffe/ca-key.pem -days 365 \
  -subj "/O=ACME/CN=acme.internal-root-ca" \
  -addext "basicConstraints=critical,CA:TRUE" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" \
  -out /tmp/synapse-spiffe/bundle.pem

# 2. SVID servidor del gateway (spiffe://acme.internal/ns/synapse/sa/gateway)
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

# 3. SVID cliente del proxy (spiffe://acme.internal/ns/agents/sa/codex)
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

#### 2. Arrancar `synapse-gateway` en modo `strict` {#setup-a-step-2}

Crea archivos mínimos `/tmp/synapse-spiffe/routes.toml` y `/tmp/synapse-spiffe/pricing.toml` (para
que este bloque funcione directamente desde la raíz del repositorio) e inicia `synapse-gateway` en
`:8443` con SPIFFE mTLS, una clave de firma STS efímera y una lista de permitidos que restringe las
declaraciones de tenant/usuario a `spiffe://acme.internal/ns/agents/sa/codex`:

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

#### 3. Configurar y arrancar `synapse-proxy` {#setup-a-step-3}

Escribe `/tmp/synapse-spiffe/synapse-proxy.toml` para que `synapse-proxy` escuche en HTTP plano
`127.0.0.1:8787`, vincule `tenant` y `user` desde su `ContextStore`, presente su SVID SPIFFE sobre
mTLS y adjunte automáticamente los tokens y pruebas DPoP:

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

Inicia el proxy:

```bash
SYNAPSE_PROXY_CONFIG_PATH=/tmp/synapse-spiffe/synapse-proxy.toml \
  cargo run --bin synapse-proxy
```

#### 4. Llamar al proxy con el SDK `openai` de Python sin modificaciones {#setup-a-step-4}

Apunta el cliente estándar `openai` a `http://127.0.0.1:8787/v1` con cualquier marcador de posición
en `api_key`:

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

En segundo plano, `synapse-proxy` elimina `Authorization: Bearer unused-local-placeholder`, realiza
una sola vez el intercambio mTLS + RFC 8693, guarda en caché el token vinculado a DPoP en memoria y
firma una nueva prueba DPoP `ES256` para `POST https://127.0.0.1:8443/v1/chat/completions`.

---

### Configuración B: GKE Managed Workload Identity y SPIRE en Kubernetes {#setup-b-kubernetes}

En Kubernetes, monta los X.509-SVID mediante el driver CSI de **GKE Managed Workload Identity**
(`workloadcertificates.security.cloud.google.com`) o el **driver CSI de SPIRE** (`csi.spiffe.io`), y
comparte una única clave de firma STS PKCS#8 entre todos los pods de `synapse-gateway`.

#### Extracto de Deployment de `synapse-gateway` (GKE Managed Workload Identity) {#setup-b-gateway-deployment}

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
            # URL externa canónica vista por los clientes (necesaria detrás de balanceadores L7 /
            # ingress o nombres de servicio personalizados para que `htu` de DPoP coincida).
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
            # Opcional: verificar JWT OIDC de usuarios finales pasados como `subject_token` OBO o Bearer directo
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

:::tip Esquema de directorio de SPIRE
Si ejecutas SPIRE en lugar de GKE Managed Workload Identity, monta el volumen CSI de SPIRE en
cualquier ruta (por ejemplo `/run/spire/sockets` o `/var/run/secrets/spiffe.io`) que contenga
`svid.pem`, `key.pem` y `bundle.pem`, y apunta `SYNAPSE_SPIFFE_DIR` (gateway) y
`[identity.spiffe].dir` (proxy) a ese directorio. No hace falta configurar nombres de archivo.
:::

#### Sidecar de pod de agente (`synapse-proxy.toml`) con delegación On-Behalf-Of (OBO) {#setup-b-proxy-sidecar}

Cuando un pod de agente actúa en nombre de un usuario humano autenticado, tu plano de control inyecta
el `org`, el `workspace` y el `user_jwt` OIDC del usuario en el `ContextStore` del sidecar mediante
`POST http://127.0.0.1:8788/internal/bind`. Al definir `subject_token_context_key = "user_jwt"`,
`synapse-proxy` reenvía ese JWT como `subject_token` RFC 8693 a `POST /oauth/token`:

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

Durante el intercambio OBO, `synapse-gateway` verifica criptográficamente `subject_token` contra
`SYNAPSE_OIDC_JWKS_URL`, comprueba que cualquier `scope` solicitado sea un subconjunto de los scopes
del token del usuario (impidiendo la escalada de privilegios), rechaza valores `tenant` o `subject`
en conflicto y emite un token vinculado a DPoP que transporta el `sub` del usuario humano, el
`tenant` verificado y el SPIFFE ID del sidecar en `act.sub`.

---

### Configuración C: OIDC `Bearer` directo de usuario final (`Client-to-Agent`) {#setup-c-direct-oidc-bearer}

Los frontends web, aplicaciones de escritorio o CLI de desarrollador que llaman directamente a
`synapse-gateway` (por ejemplo a través de un ingress HTTPS sin un sidecar `synapse-proxy` local)
pueden autenticarse con JWT OIDC estándar (`ES256` o `RS256` de 2048–8192 bits):

```bash
export SYNAPSE_AUTH_MODE="strict"
export SYNAPSE_PUBLIC_URL="https://llm.acme.com"
export SYNAPSE_OIDC_JWKS_URL="https://idp.acme.com/.well-known/jwks.json"
export SYNAPSE_OIDC_ISSUER="https://idp.acme.com"
export SYNAPSE_OIDC_AUDIENCE="synapse-gateway"
```

Quienes llaman envían directamente su token de acceso o ID token OIDC:

```bash
curl -s https://llm.acme.com/v1/chat/completions \
  -H "Authorization: Bearer ${OIDC_JWT}" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "chat",
    "messages": [{"role": "user", "content": "Summarise Q3 pipeline changes."}]
  }'
```

:::warning Protección contra degradación a Bearer (RFC 9449 §7.1)
Habilitar `Bearer` para clientes OIDC directos **nunca** debilita los tokens DPoP de las cargas de
trabajo. Si un token contiene un claim de confirmación `cnf.jkt` (como todos los tokens emitidos por
`POST /oauth/token`), `synapse-gateway` rechaza aceptarlo bajo `Authorization: Bearer` con
`401 Unauthorized` (`WWW-Authenticate: DPoP error="invalid_request", algs="ES256"`, resultado de
métrica `dpop_required`).
:::

---

## Referencia de configuración {#configuration-reference}

### Variables de entorno de `synapse-gateway` {#gateway-environment-variables}

| Variable | Por defecto | Descripción |
|---|---|---|
| `SYNAPSE_AUTH_MODE` | `disabled` | Política de autenticación entrante: `disabled`, `permissive` o `strict`. Los valores desconocidos detienen el arranque. `strict` requiere el STS integrado o `SYNAPSE_OIDC_JWKS_URL`. |
| `SYNAPSE_PUBLIC_URL` | sin definir | URL base externa canónica `http` o `https` (sin credenciales de usuario, query ni fragmento) empleada para reconstruir las URI `htu` de DPoP detrás de balanceadores L7 o proxies inversos. Si no se define, `synapse-gateway` deriva el esquema y la autoridad del listener TLS y del encabezado `Host` validado. |
| `SYNAPSE_SPIFFE_DIR` | sin definir | Directorio con archivos de GKE Managed Workload Identity (`certificates.pem`, `private_key.pem`, `ca_certificates.pem`) o SPIRE (`svid.pem`, `key.pem`, `bundle.pem`); recargado en caliente cada `30s`. |
| `SYNAPSE_TLS_CERT_PATH` | sin definir | Ruta explícita a la cadena de certificados PEM. Sustituye al certificado SVID dentro de `SYNAPSE_SPIFFE_DIR`, o habilita HTTPS simple (sin mTLS de cliente) cuando se combina únicamente con `SYNAPSE_TLS_KEY_PATH`. |
| `SYNAPSE_TLS_KEY_PATH` | sin definir | Ruta explícita a la clave privada PEM emparejada con `SYNAPSE_TLS_CERT_PATH`. |
| `SYNAPSE_SPIFFE_BUNDLE_PATH` | sin definir | Ruta explícita al bundle PEM de CA de confianza. Sustituye al bundle dentro de `SYNAPSE_SPIFFE_DIR`, o habilita SPIFFE mTLS junto con `SYNAPSE_TLS_CERT_PATH` y `SYNAPSE_TLS_KEY_PATH`. |
| `SYNAPSE_SPIFFE_TRUST_DOMAINS` | sin definir | Lista separada por comas de dominios de confianza SPIFFE aceptados (por ejemplo `acme.internal, stage.acme.internal`). **Obligatoria** siempre que se configure SPIFFE mTLS (`SYNAPSE_SPIFFE_DIR` o `SYNAPSE_SPIFFE_BUNDLE_PATH`). |
| `SYNAPSE_STS_SIGNING_KEY_PATH` | sin definir | Ruta a un archivo PEM PKCS#8 EC P-256 (`PRIVATE KEY`) usado por el STS integrado para firmar tokens `ES256` (`typ: "at+jwt"`) y servir `GET /.well-known/jwks.json`. |
| `SYNAPSE_STS_EPHEMERAL_KEY` | `false` | Establécelo en `true` o `1` para generar una clave de firma STS P-256 en RAM al arrancar (útil en desarrollo local o despliegues de una sola réplica) cuando `SYNAPSE_STS_SIGNING_KEY_PATH` no está definido. |
| `SYNAPSE_STS_ISSUER` | `synapse-sts` | Claim `iss` del JWT emitido en los tokens del STS e incluido en la lista local de emisores permitidos del verificador JWKS. |
| `SYNAPSE_STS_TRUSTED_AGENTS` | `*` | Reglas separadas por comas (`*`, `<trust_domain>/*`, `spiffe://<trust_domain>/*` o `spiffe://<trust_domain>/<path>` exacto) autorizadas a declarar `tenant` / `subject` en `/oauth/token` sin un `subject_token` externo. Usa `none` para exigir un `subject_token` OIDC en todas las declaraciones de tenant/usuario. |
| `SYNAPSE_OIDC_JWKS_URL` | sin definir | URL `http` o `https` de un documento JWKS OIDC / OAuth 2.0 externo (claves `ES256` y `RS256`). Requiere `SYNAPSE_OIDC_ISSUER`. |
| `SYNAPSE_OIDC_ISSUER` | sin definir | Claim `iss` permitido para los JWT OIDC externos. Obligatorio cuando se define `SYNAPSE_OIDC_JWKS_URL`. |
| `SYNAPSE_OIDC_AUDIENCE` | sin definir | Claim `aud` obligatorio opcional para la verificación de JWT entrantes y `aud` por defecto emitido por el STS integrado (si no se define, el STS integrado emite `aud = "synapse-gateway"`). |

### Endpoints de identidad integrados del gateway y respuestas HTTP {#gateway-identity-endpoints}

| Endpoint | Autenticación requerida | Descripción |
|---|---|---|
| `GET /.well-known/jwks.json` | Público | Sirve el conjunto público de claves JWK `ES256` del STS integrado (`200 OK`), o `404 Not Found` cuando el STS integrado está desactivado. |
| `POST /oauth/token` | SVID cliente SPIFFE + encabezado `DPoP` | Intercambio de tokens RFC 8693 (`application/x-www-form-urlencoded` o `application/json`, máx. 64 KiB). Devuelve `{access_token, issued_token_type, token_type: "DPoP", expires_in: 300, scope?}` con `Cache-Control: no-store`. Devuelve `404` si el STS está desactivado, `401 invalid_client` sin SVID SPIFFE del par, `403 unauthorized_client` si no está autorizado por `SYNAPSE_STS_TRUSTED_AGENTS`, o `400` (`invalid_dpop_proof`, `invalid_grant`, `unsupported_grant_type`, `invalid_request`). |
| `/v1/*`, `/v1beta/*`, `/google/*`, `/typesafe/*`, rutas A2A | Regido por `SYNAPSE_AUTH_MODE` | Devuelve `401 Unauthorized` (con desafío `WWW-Authenticate` RFC 9449 / RFC 6750 en la superficie OpenAI, o JSON `UNAUTHENTICATED` de Google en el passthrough de Gemini) o `403 Forbidden` cuando `PeerSpiffeId != act.sub`. `GET /health` permanece siempre sin autenticar para las sondas de liveness. |

### Claves de identidad en `synapse-proxy.toml` {#proxy-configuration-keys}

| Clave | Tipo | Por defecto | Descripción |
|---|---|---|---|
| `[identity.spiffe].dir` | cadena | sin definir | Directorio con autodetección de material cliente mTLS de GKE (`certificates.pem`, `private_key.pem`, `ca_certificates.pem`) o SPIRE (`svid.pem`, `key.pem`, `bundle.pem`). |
| `[identity.spiffe].cert_path` | cadena | sin definir | Ruta explícita al PEM del SVID cliente (sustituye a `dir` si se indica, o se usa junto con `key_path` y `bundle_path`). |
| `[identity.spiffe].key_path` | cadena | sin definir | Ruta explícita al PEM de la clave privada cliente. |
| `[identity.spiffe].bundle_path` | cadena | sin definir | Ruta explícita al PEM del bundle de CA usado para verificar los X.509-SVID del servidor upstream. |
| `[identity.spiffe].server_trust_domains` | lista de cadenas | dominio de confianza del propio SVID del proxy | Lista de dominios de confianza SPIFFE aceptados en los X.509-SVID del servidor upstream. |
| `[identity.spiffe].refresh_secs` | entero | `30` | Intervalo en segundos de recarga en segundo plano del SVID y del bundle de CA (debe ser `>= 1`). |
| `[identity.dpop].token_url` | cadena | **obligatorio** | URL del endpoint de tokens RFC 8693 (`http` o `https`, sin credenciales de usuario ni `#fragment`). |
| `[identity.dpop].audience` | cadena | sin definir | Parámetro de formulario `audience` opcional enviado en el intercambio de tokens (por ejemplo `"synapse-gateway"`). |
| `[identity.dpop].scope` | cadena | sin definir | `scope` opcional separado por espacios solicitado en el intercambio de tokens. |
| `[identity.dpop].tenant_context_key` | cadena | sin definir | Clave del `ContextStore` cuyo valor se envía como parámetro `tenant` en el intercambio y forma parte de la clave de caché por tenant. |
| `[identity.dpop].user_context_key` | cadena | sin definir | Clave del `ContextStore` cuyo valor se envía como parámetro `subject` en el intercambio y forma parte de la clave de caché. |
| `[identity.dpop].subject_token_context_key` | cadena | sin definir | Clave del `ContextStore` que contiene un JWT OIDC externo para reenviarlo como `subject_token` RFC 8693 (indexado en caché mediante `sha256(subject_token)`). |
| `[identity.dpop].subject_token_type` | cadena | `"urn:ietf:params:oauth:token-type:access_token"` | URN RFC 8693 enviado como `subject_token_type` siempre que `subject_token` está presente (`access_token`, `id_token` o `jwt`). |
| `[[routes]].auth` | `"none"` \| `"dpop"` | `"none"` | Definir `auth = "dpop"` exige `[identity.dpop]`, elimina encabezados `Authorization` y `DPoP` entrantes no confiables, intercambia y almacena en caché tokens DPoP (renovándolos 30s antes de expirar, acotado a 1.024 entradas con coalescencia de fallos por clave), firma una prueba nueva por intento e invalida el token en caché mediante compare-and-evict ante un `401` del upstream. |

---

## Despliegue sin tiempo de inactividad (`disabled` → `permissive` → `strict`) {#zero-downtime-rollout}

Despliega la identidad criptográfica en un clúster existente sin perder ni una sola petición en
curso avanzando por las tres etapas de `SYNAPSE_AUTH_MODE`:

### Comparación de modos y precedencia de encabezados {#mode-comparison-and-header-precedence}

| Comportamiento | `disabled` (por defecto) | `permissive` | `strict` |
|---|---|---|---|
| **SVID cliente TLS** (cuando SPIFFE mTLS está activo) | Opcional en el handshake TLS | Opcional en el handshake TLS | **Obligatorio** en el handshake TLS |
| **Petición sin encabezado `Authorization`** | Permitida | Permitida (`scheme="none", outcome="ok"`) | **Rechazada (`401 Unauthorized`)** |
| **Petición con `Authorization` o prueba `DPoP` inválida** | No se inspecciona | **Rechazada (`401` / `403`)**: los tokens inválidos nunca degradan silenciosamente | **Rechazada (`401` / `403`)** |
| **`RequestCtx.user` resuelto** | Encabezado `x-synapse-user` | `token.sub` verificado si está autenticado; si no, `x-synapse-user` | Solo `token.sub` verificado (se ignora `x-synapse-user`) |
| **`RequestCtx.tenant` resuelto** | Encabezado `x-synapse-tenant` | `token.tenant` verificado (recurre a `x-synapse-tenant` si el token omite `tenant`); si no, `x-synapse-tenant` | Solo `token.tenant` verificado (se ignora `x-synapse-tenant`; el registro recurre a `SYNAPSE_DEFAULT_TENANT` si falta) |
| **`RequestCtx.agent_id` resuelto** | `PeerSpiffeId` (si hay mTLS) | `PeerSpiffeId`, o en su defecto `token.act.sub` (exige `PeerSpiffeId == act.sub` con `403 Forbidden` cuando ambos existen) | `PeerSpiffeId`, o en su defecto `token.act.sub` (exige `PeerSpiffeId == act.sub` con `403 Forbidden` cuando ambos existen) |

Los encabezados de correlación que no representan identidad (`x-synapse-workspace`,
`x-synapse-thread`, `x-synapse-message`, `x-synapse-user-task-type`, `x-synapse-ai-task-type`)
siguen funcionando sin cambios en todos los modos.

### Lista de comprobación de migración y métricas de Prometheus {#migration-checklist-and-metrics}

1. **Etapa 1 — Desplegar STS y SPIFFE en modo `permissive`**:
   Configura `SYNAPSE_SPIFFE_DIR`, `SYNAPSE_SPIFFE_TRUST_DOMAINS` y `SYNAPSE_STS_SIGNING_KEY_PATH`
   (y/o `SYNAPSE_OIDC_JWKS_URL`) con `SYNAPSE_AUTH_MODE=permissive`. Los clientes heredados sin
   token siguen funcionando, mientras que los sidecars `synapse-proxy` migrados comienzan a
   intercambiar tokens DPoP de inmediato.
2. **Etapa 2 — Migrar clientes y observar las métricas**:
   Monitoriza `synapse_auth_requests_total` en `synapse-gateway` (`:9090/metrics`) y
   `synapse_proxy_token_exchanges_total_total` en `synapse-proxy` (Prometheus añade `_total` al
   nombre del instrumento OpenTelemetry `synapse_proxy_token_exchanges_total`; consulta
   [Métricas del proxy](../synapse-family/proxy/metrics.md)):

   | Métrica en Prometheus | Etiquetas | Valores |
   |---|---|---|
   | `synapse_auth_requests_total` | `mode`, `scheme`, `outcome` | `mode`: `permissive` \| `strict`<br/>`scheme`: `dpop` \| `bearer` \| `none` \| `other`<br/>`outcome`: `ok` \| `missing_credentials` \| `invalid_token` \| `invalid_dpop` \| `replayed_jti` \| `dpop_required` \| `agent_mismatch` |
   | `synapse_proxy_token_exchanges_total_total`<br/>*(OTLP: `synapse_proxy_token_exchanges_total`)* | `outcome` | `outcome`: `ok` \| `error` |

   Comprueba con PromQL que tanto las llamadas heredadas sin autenticar (`scheme="none"`) como los
   rechazos de autenticación han caído a cero durante un ciclo completo de tráfico:

   ```promql
   # Peticiones restantes sin autenticar que fallarían en modo strict
   sum(rate(synapse_auth_requests_total{mode="permissive", scheme="none"}[5m]))

   # Errores de autenticación o de pruebas DPoP en las cargas migradas
   sum by (scheme, outcome) (
     rate(synapse_auth_requests_total{outcome!="ok"}[5m])
   )

   # Intercambios de tokens RFC 8693 fallidos en sidecars synapse-proxy
   sum(rate(synapse_proxy_token_exchanges_total_total{outcome="error"}[5m]))
   ```

3. **Etapa 3 — Activar `SYNAPSE_AUTH_MODE=strict`**:
   Una vez que `scheme="none"` llegue a `0`, establece `SYNAPSE_AUTH_MODE=strict`. Cualquier
   conexión no autenticada se rechaza ahora en el handshake TLS o en la capa HTTP de autenticación,
   y ningún cliente puede volver a falsificar `x-synapse-tenant` ni `x-synapse-user`.
