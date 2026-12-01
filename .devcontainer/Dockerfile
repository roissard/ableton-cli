FROM rust:1-bookworm

RUN apt-get update \
    && apt-get install -y --no-install-recommends gdb mingw-w64 \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-pc-windows-gnu \
    && rustup component add clippy rustfmt rust-analyzer
