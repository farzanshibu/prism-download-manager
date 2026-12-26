# Prism with its web interface. Build from the repository's root:
#   docker build -f server/Dockerfile -t prism-server .

FROM node:24-trixie-slim AS ui
WORKDIR /src/app
COPY app/package.json app/package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY app ./
RUN npm run build && find dist -type f \( -name '*.js' -o -name '*.css' -o -name '*.html' \) -exec gzip -9k {} +

FROM rust:1-slim-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends g++ make cmake pkg-config && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY vendor vendor
COPY server server
# Prism's own versions of everything; cargo adds what only the server needs.
RUN cp Cargo.lock server/ && cd server && cargo build --release

FROM debian:trixie-slim
RUN apt-get update \
  && apt-get install -y --no-install-recommends ca-certificates tini tzdata \
  && rm -rf /var/lib/apt/lists/* \
  && mkdir /data /downloads && chown 1000:1000 /data /downloads
COPY --from=ui /src/app/dist /usr/share/prism/ui
COPY --from=build /src/server/target/release/prism-server /usr/local/bin/
COPY server/entrypoint.sh /usr/local/bin/
COPY LICENSE THIRD_PARTY.md /usr/share/doc/prism/
# The same program: `docker exec prism prism add https://…`
RUN ln -s prism-server /usr/local/bin/prism

ENV HOME=/data PRISM_DATA_DIR=/data PRISM_DOWNLOAD_DIR=/downloads PRISM_LISTEN=0.0.0.0:8080
VOLUME ["/data", "/downloads"]
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=6s --start-period=20s CMD ["prism-server", "health"]
ENTRYPOINT ["tini", "--", "entrypoint.sh"]
