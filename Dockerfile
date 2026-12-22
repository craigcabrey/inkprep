FROM rust:1-trixie AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        pkg-config \
        libheif-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

# Pre-build dependencies in a cached layer before copying app source/assets.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
    && echo "fn main() {}" > src/main.rs \
    && echo "" > src/lib.rs \
    && cargo build --release --locked --features heif \
    && rm -rf src

COPY src ./src
COPY static ./static
RUN touch src/main.rs src/lib.rs \
    && cargo build --release --locked --features heif

FROM debian:trixie-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        libheif1 \
        libde265-0 \
        libheif-plugin-libde265 \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/inkprep /usr/local/bin/inkprep

USER 65532:65532
EXPOSE 8080 8081

ENTRYPOINT ["/usr/local/bin/inkprep"]
