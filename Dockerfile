FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY .cargo/config.toml .cargo/
COPY tests/Cargo.toml tests/Cargo.toml
COPY tests/src/main.rs tests/src/main.rs
COPY docs/routes.tsv docs/enums.tsv docs/
COPY src/ src/
RUN cargo build --locked --release --package jelly

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates ffmpeg \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/jelly /usr/local/bin/jelly
ENV JFRS_BIND=0.0.0.0:8096 JFRS_MEDIA=/media JFRS_DB=/state/jelly.db JELLY_REPORT_DIR=/state/reports HOME=/state
RUN install -d -m 0700 -o 65532 -g 65532 /state /state/reports
WORKDIR /state
USER 65532:65532
EXPOSE 8096
ENTRYPOINT ["/usr/local/bin/jelly"]
