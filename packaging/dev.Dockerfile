# Development image: the Rust toolchain, and the same client programs as the real image.
FROM rust:1-alpine
RUN apk add --no-cache musl-dev cmake make perl shellcheck docker-cli \
        postgresql18-client mariadb-client mariadb-connector-c mongodb-tools openssh-client age zstd tar \
    && rustup component add clippy rustfmt
WORKDIR /src
ENV CARGO_TARGET_DIR=/target
