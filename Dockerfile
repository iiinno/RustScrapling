FROM rust:1.85-bookworm AS builder
WORKDIR /src
COPY . .
RUN cargo build --release -p rustscrapling-cli

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libxml2 && rm -rf /var/lib/apt/lists/*
COPY --from=builder /src/target/release/rustscrapling /usr/local/bin/rustscrapling
ENTRYPOINT ["rustscrapling"]
