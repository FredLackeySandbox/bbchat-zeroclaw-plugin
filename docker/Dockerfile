# Multi-stage common base image: ZeroClaw 0.9.1 + native Rust bbchat-zeroclaw bridge
# Zero Node.js, zero Python — pure Rust binaries (~15–25 MB RAM total).
FROM rust:1-bookworm AS builder

WORKDIR /build
COPY Cargo.toml ./
COPY src ./src
RUN cargo build --release

FROM ghcr.io/zeroclaw-labs/zeroclaw:debian

USER root
COPY --from=builder /build/target/release/bbchat-zeroclaw /usr/local/bin/bbchat-zeroclaw
COPY skills/ /opt/bbchat-zeroclaw-src/skills/
COPY docker/boot-with-bbchat.sh /usr/local/bin/boot-with-bbchat.sh
RUN chmod +x /usr/local/bin/bbchat-zeroclaw /usr/local/bin/boot-with-bbchat.sh

ENTRYPOINT ["/usr/local/bin/boot-with-bbchat.sh"]
