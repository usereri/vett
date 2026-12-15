# Vett scout: one binary that discovers and vets new Solana pools, runs the Telegram bot,
# and serves the track-record page, its JSON API and Blinks on $VETT_HTTP_ADDR.

FROM rust:1-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends cmake clang && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
# Cargo trusts file timestamps, and the cached target dir may hold a newer build from another
# checkout: always recompile Vett's own crates (dependencies stay cached).
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    touch crates/vett/src/main.rs crates/vett-core/src/lib.rs && \
    cargo build --release --locked -p vett && cp target/release/vett /usr/local/bin/vett

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/vett /usr/local/bin/vett
ENV VETT_DB=/data/vett.db \
    VETT_HTTP_ADDR=0.0.0.0:8080 \
    RUST_LOG=vett=info,vett_core=warn
EXPOSE 8080
CMD ["vett", "scout"]
