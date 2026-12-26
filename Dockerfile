FROM rust:1.94-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY migrations migrations
RUN cargo test --locked --workspace --release && cargo build --locked --release -p context-server -p backup-worker

FROM debian:bookworm-slim AS context-server
COPY --from=build /src/target/release/context-server /usr/local/bin/
COPY --from=build /src/target/release/tcrs-admin /usr/local/bin/
USER 65534:65534
ENTRYPOINT ["context-server"]

FROM postgres:17-bookworm AS backup-worker
RUN apt-get update && apt-get install -y --no-install-recommends rclone ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/backup-worker /usr/local/bin/
USER 65534:65534
ENTRYPOINT ["backup-worker"]
