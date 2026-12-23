FROM rust:1.89-bookworm AS builder

WORKDIR /app
COPY . .
RUN cargo build --release --locked

FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY --from=builder /app/target/release/hkgeotiles-server /usr/local/bin/hkgeotiles-server

ENV HOST=0.0.0.0 \
    MBTILES_DIR=/data/mbtiles \
    GEOJSON_DIR=/data/geojson \
    DB_PATH=/data/hkgeotiles.db \
    TRUST_PROXY=1

RUN mkdir -p /data

EXPOSE 3000
CMD ["hkgeotiles-server", "serve"]
