# syntax=docker/dockerfile:1.7
# Targets: server (default) and cli. `make docker-build` builds the server image, `make docker-build-cli` the CLI.

# Literal FROM lines so Dependabot's docker ecosystem can bump the digests
FROM rust:1.100.1-bookworm@sha256:ee8a3230f0354f37138a93947f3e75893448215e160623e125340aa2da114b1d AS build
ARG REVISION=
WORKDIR /src
COPY . .
# --locked and a fixed path prefix keep the binaries independent of the build host
ENV PYN_REVISION=${REVISION}
ENV RUSTFLAGS="--remap-path-prefix=/src=/pyn --remap-path-prefix=/usr/local/cargo=/cargo"
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --locked --release -p pyn-server -p pyn-cli \
    && install -D target/release/pyn-server /out/pyn-server \
    && install -D target/release/pyn /out/pyn

FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c AS runtime-base
ARG SOURCE_DATE_EPOCH=0
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 pyn \
    && useradd --system --uid 10001 --gid pyn --no-create-home --shell /usr/sbin/nologin pyn

FROM runtime-base AS cli
COPY --from=build /out/pyn /usr/local/bin/pyn
USER pyn
ENV PYN_CONFIG_DIR=/tmp/pyn-config
ENTRYPOINT ["pyn"]

FROM runtime-base AS server
ARG VERSION=dev
ARG REVISION=unknown
LABEL org.opencontainers.image.title="pyn-core" \
      org.opencontainers.image.description="Releases are tagged vX.Y.Z; tags ending -dev are developer builds, not for use" \
      org.opencontainers.image.source="https://github.com/avalon-initiative/pyn" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}"
COPY --from=build /out/pyn-server /usr/local/bin/pyn-server
# /data is the only writable path besides /tmp; mount a volume there
RUN mkdir /data && chown pyn:pyn /data
VOLUME /data
ENV PYN_ADDR=0.0.0.0:7878 PYN_DATA_DIR=/data
EXPOSE 7878
USER pyn
HEALTHCHECK --interval=15s --timeout=3s --start-period=20s --retries=3 \
    CMD curl --fail --silent --show-error http://127.0.0.1:7878/healthz || exit 1
ENTRYPOINT ["pyn-server"]
