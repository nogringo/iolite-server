# syntax=docker/dockerfile:1

# The Alpine toolchain targets musl and links statically by default.
FROM rust:1.98-alpine AS build
RUN apk add --no-cache build-base cmake
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY migrations migrations
COPY src src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked \
    && mkdir -p /out/data \
    && cp target/release/iolite-server /out/

FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=build /out/iolite-server /usr/local/bin/iolite-server
COPY deploy/docker.toml /etc/iolite-server/config.toml
# Owned by the nonroot user, so a named volume mounted here starts writable.
COPY --from=build --chown=65532:65532 /out/data /data
VOLUME ["/data"]
EXPOSE 8080 3478/tcp 3478/udp 61000-61049/udp
ENTRYPOINT ["/usr/local/bin/iolite-server", "--config", "/etc/iolite-server/config.toml"]
CMD ["run"]
