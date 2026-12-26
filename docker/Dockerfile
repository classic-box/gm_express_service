FROM rust:1.96.1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --locked --release --jobs 2

FROM debian:bookworm-slim
RUN install -d -o 10001 -g 10001 -m 0700 /data
COPY --from=build /src/target/release/gm-express-service /usr/local/bin/
ENV API_PORT=8000 GM_EXPRESS_DATA_DIR=/data MALLOC_ARENA_MAX=2
USER 10001:10001
EXPOSE 8000
ENTRYPOINT ["/usr/local/bin/gm-express-service"]
