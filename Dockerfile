# The daemon alone. Engines reach it through the folder of its socket, /run/kv-cache-lru: share that volume with their containers.
#   docker build -t kv-cache-lru .
FROM rust:1.98-slim-trixie AS build
WORKDIR /kv-cache-lru
COPY Cargo.toml Cargo.lock ./
COPY migrations migrations
COPY src src
RUN cargo build --release --locked

FROM debian:trixie-slim
# (the certificates are for S3; a new volume takes the owner of its folder here)
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 kv-cache-lru \
    && install -d -o kv-cache-lru -g kv-cache-lru -m 750 /run/kv-cache-lru /var/lib/kv-cache-lru
COPY --from=build /kv-cache-lru/target/release/kv-cache-lru /usr/local/bin/
USER kv-cache-lru
VOLUME ["/run/kv-cache-lru", "/var/lib/kv-cache-lru"]
EXPOSE 8888
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s CMD ["kv-cache-lru", "stats"]
ENTRYPOINT ["kv-cache-lru"]
CMD ["serve"]
