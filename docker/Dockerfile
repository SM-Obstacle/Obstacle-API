# One image per service, selected with --target:
#   docker build -f docker/Dockerfile --target backend -t obstacle-api/backend .

FROM rust:1.98.1-bookworm AS chef
RUN cargo install cargo-chef --version 0.1.78 --locked
WORKDIR /code

# The recipe only describes the dependencies: it stays the same as long as
# Cargo.toml/Cargo.lock files don't change, which keeps the `cook` layer cached.
FROM chef AS planner
COPY ./Cargo.toml ./Cargo.lock ./
COPY ./crates ./crates
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
ARG DB_BACKEND=mysql
COPY --from=planner /code/recipe.json recipe.json
# Only the services: the graphical client (admin-gui) and its dependencies are never built here.
RUN cargo chef cook --release --no-default-features --features $DB_BACKEND,game-api/request_filter \
	-p game-api -p admin -p admin-server -p socc -p migration --recipe-path recipe.json
COPY ./Cargo.toml ./Cargo.lock ./
COPY ./crates ./crates
RUN cargo build --release --no-default-features -F $DB_BACKEND,game-api/request_filter \
	-p game-api -p admin -p admin-server -p socc -p migration

FROM debian:bookworm-slim AS runtime
RUN apt-get update -y \
	&& apt-get install -y --no-install-recommends ca-certificates curl \
	&& rm -rf /var/lib/apt/lists/*

FROM runtime AS backend
# On failure, stop the API gracefully so the restart policy brings it back up.
HEALTHCHECK --interval=10m --timeout=40s \
	CMD curl -fsS --max-time 30 -o /dev/null "http://localhost:${RECORDS_API_PORT:-3000}/info" || { kill -s TERM 1; exit 1; }
COPY --from=builder /code/target/release/game-api /game-api
CMD ["/game-api"]

FROM runtime AS admin
COPY --from=builder /code/target/release/admin /admin
ENTRYPOINT ["/admin"]

# The administration server. Its graphical client is never built here: it runs on the
# machines of the users.
FROM runtime AS admin-server
HEALTHCHECK --interval=10m --timeout=40s \
	CMD curl -fsS --max-time 30 -o /dev/null "http://localhost:${ADMIN_SERVER_PORT:-3100}/health" || exit 1
COPY --from=builder /code/target/release/admin-server /admin-server
EXPOSE 3100
ENTRYPOINT ["/admin-server"]
CMD ["serve"]

FROM runtime AS socc
COPY --from=builder /code/target/release/socc /socc
CMD ["/socc"]

FROM runtime AS migrator
COPY ./docker/migrator-entrypoint.sh /entrypoint.sh
COPY --from=builder /code/target/release/migration /bin/migration
ENTRYPOINT ["/entrypoint.sh"]
CMD ["up"]
