FROM rust:1-bookworm

RUN apt-get update \
    && apt-get install -y --no-install-recommends gdb \
    && rm -rf /var/lib/apt/lists/* \
    && rustup component add clippy rustfmt rust-analyzer
