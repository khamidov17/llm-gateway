# syntax=docker/dockerfile:1
FROM rust:1-slim-bookworm AS build
WORKDIR /src
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config ca-certificates && rm -rf /var/lib/apt/lists/*
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --bin llm-gateway --bin mock-upstream && \
    mkdir /out /data && cp target/release/llm-gateway target/release/mock-upstream /out/

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /out/llm-gateway /out/mock-upstream /usr/local/bin/
COPY --from=build --chown=65532:65532 /data /data
COPY config /etc/llm-gateway
COPY dashboard /usr/share/llm-gateway/dashboard
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/llm-gateway"]
