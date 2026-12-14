# syntax=docker/dockerfile:1
# Dedicated Velon /v1 B2B control plane image (authorization-api serve).
# Build from the repository root: docker build -f runtime/Dockerfile .
FROM ubuntu:24.04 AS build

RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential ca-certificates curl pkg-config \
  && rm -rf /var/lib/apt/lists/*

RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.97.1
ENV PATH=/root/.cargo/bin:$PATH
ENV CARGO_INCREMENTAL=0

WORKDIR /src
COPY rust-toolchain.toml ./
COPY arm ./arm
COPY sdk ./sdk
COPY runtime ./runtime
COPY kernel/artifacts ./kernel/artifacts

RUN cd runtime \
  && cargo build --release --locked --bin authorization-api \
  && install -D target/release/authorization-api /usr/local/bin/authorization-api

FROM ubuntu:24.04

RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
  && rm -rf /var/lib/apt/lists/* \
  && mkdir -p /var/lib/velon

COPY --from=build /usr/local/bin/authorization-api /usr/local/bin/authorization-api

ENV DATABASE_URL=sqlite:///var/lib/velon/journal.db
ENV PORT=8080
ENV RUST_LOG=info

EXPOSE 8080

CMD ["sh", "-c", "mkdir -p /var/lib/velon && exec /usr/local/bin/authorization-api serve \"0.0.0.0:${PORT:-8080}\""]
