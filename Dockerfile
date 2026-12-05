# Self-contained release image (static libxml2, zero libxml2 runtime package).
# Uses Debian Bookworm (glibc 2.36) with rustc stable matching CI.
FROM rust:1-bookworm AS builder
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential pkg-config clang libclang-dev cmake nasm curl xz-utils ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY scripts/build_static_libxml2.sh scripts/build_static_libxml2.sh
RUN sh scripts/build_static_libxml2.sh /opt/libxml2-static
ENV LIBXML2_STATIC=1
ENV PKG_CONFIG_PATH=/opt/libxml2-static/lib/pkgconfig
COPY . .
RUN cargo build --release --locked -p rustscrapling-cli \
    && ! ldd target/release/rustscrapling | grep -Ei 'libxml2|libicu'

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/rustscrapling /usr/local/bin/rustscrapling
RUN useradd --create-home --uid 10001 rustscrapling
USER rustscrapling
WORKDIR /home/rustscrapling
ENTRYPOINT ["rustscrapling"]
