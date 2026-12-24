ARG JELLYFIN_VERSION=12.4

FROM rust:1-slim-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends cmake make gcc g++ && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
# Compila as dependências numa camada própria, reaproveitada quando só o código muda.
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release --locked && rm -rf src
COPY src ./src
RUN touch src/main.rs && cargo build --release --locked

# O conversor usa o ffmpeg da própria imagem do Jellyfin, que o servidor já tem baixada.
FROM jellyfin/jellyfin:${JELLYFIN_VERSION} AS converter
COPY --from=build /src/target/release/autoflix-api /usr/local/bin/
ENTRYPOINT []
HEALTHCHECK --interval=15s --timeout=6s --start-period=10s CMD ["autoflix-api", "health", "http://127.0.0.1:8098/health"]
CMD ["autoflix-api", "converter"]

FROM debian:trixie-slim AS api
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/autoflix-api /usr/local/bin/
HEALTHCHECK --interval=15s --timeout=6s --start-period=10s CMD ["autoflix-api", "health", "http://127.0.0.1:8097/autoflix/health"]
CMD ["autoflix-api"]
