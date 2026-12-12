FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY web web
RUN cargo build --release --locked

FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates && rm -rf /var/lib/apt/lists/* && useradd -u 65532 -M -d /data gateway
COPY scripts/install-agy.sh /tmp/install-agy.sh
RUN sh /tmp/install-agy.sh
ENV LISTEN=0.0.0.0:8317 DATA_DIR=/data HOME=/data
USER 65532:65532
EXPOSE 8317
HEALTHCHECK --interval=15s --timeout=4s CMD curl -fsS http://127.0.0.1:8317/healthz || exit 1
ENTRYPOINT ["antigravity-proxy"]

FROM runtime AS package
COPY --from=build /src/target/release/antigravity-proxy /usr/local/bin/
