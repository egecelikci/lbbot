FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY migrations migrations
# Fonts for the iceberg picture are compiled into the binary (include_bytes!).
COPY assets assets
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked && cp /src/target/release/lbbot /src/lbbot

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates fonts-dejavu-core fonts-wqy-zenhei && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/lbbot /usr/local/bin/lbbot
USER nobody
CMD ["lbbot"]
