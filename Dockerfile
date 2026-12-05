FROM rust:1.83-alpine AS build
WORKDIR /src/server-rs
# One VERSION file at the repository root; `include_str!("../../VERSION")` reads it at compile time.
COPY VERSION /src/VERSION
COPY server-rs/Cargo.toml server-rs/Cargo.lock ./
COPY server-rs/src ./src
RUN apk add --no-cache musl-dev \
    && cargo build --release --locked \
    && cp target/release/nodrive-server /nodrive-server

FROM alpine:3.20
RUN addgroup -S nodrive && adduser -S -G nodrive nodrive \
    && apk add --no-cache wget
WORKDIR /app
COPY --from=build /nodrive-server /app/nodrive-server
COPY web /app/web
RUN mkdir /app/data /app/state && chown -R nodrive:nodrive /app
USER nodrive
ENV LISTEN_ADDR=0.0.0.0:1325 DATA_DIR=/app/data STATE_DIR=/app/state WEB_DIR=/app/web
EXPOSE 1325
VOLUME ["/app/data", "/app/state"]
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD wget -q -T 4 -O /dev/null http://127.0.0.1:1325/api/config || exit 1
ENTRYPOINT ["/app/nodrive-server"]
