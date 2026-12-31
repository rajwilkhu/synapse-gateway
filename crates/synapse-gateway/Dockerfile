# ---- build stage ----
FROM rust:1-bookworm AS build
WORKDIR /app
# Build deps for the cloud-ledger feature trees (aws-lc-sys needs cmake; tonic/prost
# generated code needs no protoc, but install it defensively).
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake protobuf-compiler \
 && rm -rf /var/lib/apt/lists/*
COPY . .
# Every durable backend, so one image serves any SYNAPSE_LEDGER_BACKENDS *and*
# any SYNAPSE_REGISTRY_BACKEND value. (--features is additive over the
# defaults: server + ledger-sqlite + registrations-sqlite.)
#
# The three `ledger-*` features and `registrations-postgres` are not the same
# axis, which is the mistake this comment previously encoded: the ledger and
# the registration store have separate backends and separate features, and
# naming all three ledger backends says nothing about the registration store.
# Until v3.0.1 this list carried only the ledger's, so the published image
# could serve SYNAPSE_REGISTRY_BACKEND=sqlite (from the default feature) and
# failed at boot on =postgres with "not compiled with the
# registrations-postgres feature". It failed closed and named the missing
# feature, so it was loud rather than silent — but a Postgres registration
# store was simply not deployable from a released image.
#
# `registrations-sqlite` stays in via the defaults and is deliberately not
# removed: it is the right backend for a single-process deployment. It is the
# wrong one for a replicated one, where it writes to each pod's own
# filesystem — so a multi-replica deployment wants =postgres, which is what
# this line now makes possible.
RUN cargo build --release --locked -p synapse-gateway --bin synapse-gateway \
      --features "ledger-postgres ledger-pubsub ledger-sns registrations-postgres"

# ---- runtime stage ----
FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --gid 1001 synapse \
 && useradd --uid 1001 --gid synapse --shell /usr/sbin/nologin --no-create-home synapse
WORKDIR /app
COPY --from=build /app/target/release/synapse-gateway /usr/local/bin/synapse-gateway
COPY crates/synapse-gateway/config/ /app/config/
COPY crates/synapse-gateway/migrations/ /app/migrations/
# /app must be writable by the non-root user for the default SQLite path
# (sqlite://synapse.db?mode=rwc) when no external ledger is configured.
RUN chown -R synapse:synapse /app
USER synapse
EXPOSE 8080 9090
ENTRYPOINT ["synapse-gateway"]
