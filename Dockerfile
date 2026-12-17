# syntax=docker/dockerfile:1

FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY packaging/pulih.yaml packaging/pulih.yaml
COPY src src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked && cp target/release/pulih /pulih

# With the programs that the databases have for their own backups.
FROM alpine:3
RUN apk add --no-cache ca-certificates-bundle openssh-client-default \
        postgresql18-client mariadb-client mariadb-connector-c mongodb-tools \
    # Programs for other purposes, about 100 MB.
    && cd /usr/bin && rm bsondump mongoexport mongofiles mongoimport mongostat mongotop \
        mariadb-admin mariadb-check mariadb-import mariadb-show mariadb-waitpid myisam_ftdump \
    && adduser -D -u 1000 -h /home/pulih pulih \
    && install -d -o pulih -g pulih -m 700 /data /home/pulih/.ssh \
    && install -d -o pulih -g pulih /backups
COPY --from=build /pulih /usr/local/bin/pulih
COPY LICENSE /LICENSE
USER pulih
ENV PULIH_DATA_DIR=/data
VOLUME /data
HEALTHCHECK --interval=1m --start-period=30s CMD ["pulih", "health"]
ENTRYPOINT ["pulih"]
CMD ["watch"]
