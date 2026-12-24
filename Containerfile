# syntax=docker/dockerfile:1
# Headless speakerss transcription server for Podman / OCI runtimes.
# Build backends:
#   BACKEND=cpu     (default, works anywhere)
#   BACKEND=vulkan  (GPU acceleration for AMD, Intel, and NVIDIA via Vulkan)

ARG BACKEND=cpu

FROM docker.io/library/rust:1-trixie AS builder
ARG BACKEND

RUN apt-get update && apt-get install -y --no-install-recommends \
        cmake \
        g++ \
        pkg-config \
        $(if [ "$BACKEND" = "vulkan" ]; then echo "libvulkan-dev glslc spirv-headers"; fi) \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY Cargo.toml Cargo.lock build.rs catalog.json ./
COPY src ./src

RUN if [ "$BACKEND" = "vulkan" ]; then \
        cargo build --release --locked --features vulkan; \
    else \
        cargo build --release --locked; \
    fi

FROM docker.io/library/debian:trixie-slim AS runtime
ARG BACKEND

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        $(if [ "$BACKEND" = "vulkan" ]; then echo "libvulkan1 mesa-vulkan-drivers"; fi) \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /data

COPY --from=builder /src/target/release/speakerss /usr/local/bin/speakerss

ENV SPEAKERSS_HOME=/data \
    SPEAKERSS_HOST=0.0.0.0 \
    SPEAKERSS_PORT=47810

VOLUME ["/data"]
EXPOSE 47810/tcp 47809/udp

HEALTHCHECK --interval=30s --timeout=5s --start-period=120s --retries=3 \
    CMD ["speakerss", "healthcheck"]

ENTRYPOINT ["speakerss", "serve"]
