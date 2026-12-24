# syntax=docker/dockerfile:1.7
# Build context is the repository root. No release artifact or credentials required.
FROM rust:1.99-bookworm AS build
# The image's own compiler, rather than whatever `stable` has become.
ENV RUSTUP_TOOLCHAIN=1.99.1
WORKDIR /src
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates cmake pkg-config clang libssl-dev \
    && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock rust-toolchain.toml clippy.toml ./
COPY .cargo .cargo
COPY packages packages
COPY plugins plugins
COPY catalog catalog
COPY workers workers
COPY xtask xtask
COPY examples examples
# Only what a broker serves. Add the plugin of any other model provider the gateway uses.
ARG BCODE_FEATURES=app,static-bundled-auth-broker-plugin,static-bundled-openai-compatible-provider-plugin
# Full optimization needs over 5 GB for one crate, and a broker mostly waits on the network.
ENV CARGO_PROFILE_RELEASE_OPT_LEVEL=1 CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
# Unset uses every core; a small builder may need fewer compilers than it has cores.
ARG CARGO_BUILD_JOBS
RUN CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-$(nproc)} \
    cargo build --locked --release -p bcode --features "$BCODE_FEATURES"

FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates libssl3 bash tini util-linux coreutils grep \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 broker \
    && useradd --uid 10001 --gid 10001 --no-create-home --home-dir /data broker \
    && mkdir -p /opt/broker /run/bcode /data
COPY --from=build /src/target/release/bcode /usr/local/bin/bcode
COPY deploy/auth-broker/supervise.sh deploy/auth-broker/relay.sh /opt/broker/
ENV HOME=/data BCODE_CONFIG=/data/broker.toml RUST_LOG=off
WORKDIR /opt/broker
EXPOSE 8080
# Root only stages the owner-only identity and volume directories. Children run as 10001.
ENTRYPOINT ["/usr/bin/tini", "--", "/bin/bash", "/opt/broker/supervise.sh"]
CMD ["serve"]
