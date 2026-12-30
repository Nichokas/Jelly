# The pages are the same for every platform, so the build machine makes them once.
FROM --platform=$BUILDPLATFORM node:24-bookworm-slim@sha256:57701ab7c5e907b8a28c043c4ae5dad66156fc2016bc05602f07d688cf2c0202 AS web
WORKDIR /web
# Jellyfin Web 12.4, unmodified. The full commit pins the source that its GPL asks us to name.
ADD https://github.com/jellyfin/jellyfin-web.git#0a580ce8df89282dfd120b6d5efb8e106da23bd5 .
# The bundled Noto fonts are almost half of the client. Browsers have their own.
ENV USE_SYSTEM_FONTS=1 JELLYFIN_VERSION=12.4
RUN npm ci --no-audit --no-fund && npm run build:production

FROM rust:1-bookworm@sha256:ee8a3230f0354f37138a93947f3e75893448215e160623e125340aa2da114b1d AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY .cargo/config.toml .cargo/
COPY tests/Cargo.toml tests/Cargo.toml
COPY tests/src/main.rs tests/src/main.rs
COPY plugins/intro-skipper/ plugins/intro-skipper/
COPY docs/routes.tsv docs/enums.tsv docs/
COPY src/ src/
ARG TARGETARCH TARGETVARIANT
# BuildKit excludes secret values from its cache key. Change this public revision on rotation.
ARG TMDB_BUILD_REVISION
RUN --mount=type=secret,id=tmdb,env=JELLY_PUBLIC_TMDB_TOKEN \
    if [ "$TARGETARCH/$TARGETVARIANT" = amd64/v2 ]; then \
        export RUSTFLAGS=-Ctarget-cpu=x86-64-v2 CFLAGS=-march=x86-64-v2 CXXFLAGS=-march=x86-64-v2; \
    fi; \
    cargo build --locked --release --package jelly

FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates ffmpeg \
    && rm -rf /var/lib/apt/lists/*
COPY LICENSE LICENSE-GPL-2.0 /usr/share/doc/jelly/
COPY --from=web /web/LICENSE /usr/share/doc/jellyfin-web/
COPY --from=web /web/dist /usr/share/jellyfin-web
COPY --from=build /src/target/release/jelly /usr/local/bin/jelly
ENV JFRS_BIND=0.0.0.0:8096 JFRS_MEDIA=/media JFRS_DB=/state/jelly.db JFRS_WEB=/usr/share/jellyfin-web \
    JELLY_REPORT_DIR=/state/reports HOME=/state
RUN install -d -m 0700 -o 65532 -g 65532 /state /state/reports
WORKDIR /state
USER 65532:65532
EXPOSE 8096
ENTRYPOINT ["/usr/local/bin/jelly"]
