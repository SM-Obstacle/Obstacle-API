# ShootMania Obstacle API

[![](https://img.shields.io/badge/records_lib-blue?style=flat&logo=rust&label=Doc&labelColor=gray)](https://sm-obstacle.github.io/Obstacle-API)

This repository contains the source code of the server that holds the ShootMania Obstacle API, with other services. It manages records saving, authentication, players and maps registering and all the stuff it goes with.

The API is splitted into different workspace members in the [`crates/`](crates/) folder.

The server handles a REST and GraphQL API. The REST API is mainly used by the Obstacle mode, and the GraphQL API is used by the website.

## Services

The Obstacle Records API uses 2 databases to manage the records. MySQL (more specifically MariaDB) contains all the persistent data transmitted by the API (information about a player, a record, etc), while Redis stores all the volatile data, that have to be accessed quickly, especially the leaderboards of the maps.

The API also includes a cache manager (the [`socc`](crates/socc/) package).

## Administration server

The [`admin-server`](crates/admin-server/) package is a separate server exposing business routes to administrate the API (create an event, set the maps of an edition, ...), for a graphical client. The routes, and the types they take and return, are listed in [`admin-proto`](crates/admin-proto/src/routes.rs), which the server and its clients share.

- **Login**: each user has an Ed25519 key pair. The server only knows the public key; the private key is in a key file given to the client, which signs a one-time challenge of the server to open a session (a bearer token).
- **Permissions**: each user has a role (`admin` or `organizer`), which grants permissions; each route requires a permission.
- **Operations**: every change happens entirely or not at all. Its SQL changes run in a transaction, and its Redis changes are staged in temporary keys, swapped in at the end. It can be cancelled (`POST /operations/{id}/cancel`, with the ID the client put in the `Obstacle-Operation-Id` header) until it starts committing. A failure or a cancellation leaves the databases as they were.

The users and their sessions are in a database of its own, set with `ADMIN_DATABASE_URL` (a path to a file containing the URL in release builds, like `DATABASE_URL`), and migrated when the server starts. It also needs the databases of the API (`DATABASE_URL`, `REDIS_URL`). The first admin is created from the command line, which writes their key file:

```sh
admin-server user create alice --role admin --out alice.json
admin-server user list
admin-server serve   # the default; listens on ADMIN_SERVER_PORT (3100)
```

The tests need the same MariaDB, Redis and `.env` as the other tests: `cargo test -p admin-server -F mysql`.

## Documentation

You can find the crates documentation [here](https://sm-obstacle.github.io/Obstacle-API).

## Load benchmarks

The [`load`](crates/game_api/benches/load.rs) benchmark measures `/overview` and `/player/finished` under concurrency: for every scenario (same map with different players, same player on different maps, both, and the two endpoints at once), it reports the mean response time, a few percentiles, and the share of failed requests, grouped by cause. It needs the same MariaDB, Redis and `.env` as the tests:

```sh
cargo bench -p game-api -F mysql --bench load              # every scenario
cargo bench -p game-api -F mysql --bench load -- overview  # scenarios whose name contains "overview"
```

Its options (`--scale`, `--concurrency`, `--json`, or the `BENCH_SCALE`, `BENCH_CONCURRENCY` and `BENCH_JSON` environment variables) adjust the request counts, cap the requests in flight, and save the results; run it with `-- --help` to list them. Each scenario has thresholds (no failed request, and a maximum mean response time), and the benchmark exits with an error when one is exceeded. The time thresholds were measured on one machine: the CI runs the benchmark with `--no-time-thresholds`, so that only failed requests fail the job, and reports the times in the job summary.
