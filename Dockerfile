FROM rust:1.86-bookworm AS builder
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends libxml2-dev pkg-config clang cmake && rm -rf /var/lib/apt/lists/*
COPY . .
RUN cargo build --release -p rustscrapling-cli

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libxml2 && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/rustscrapling /usr/local/bin/rustscrapling
ENTRYPOINT ["rustscrapling"]
