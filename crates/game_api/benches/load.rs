//! Load benchmarks of the game API: `/overview` and `/player/finished` under concurrency.
//!
//! Each scenario gets its own fresh test database (see the `test-env` crate), seeded with
//! synthetic players, maps and records. A real actix HTTP server is then started on a random
//! local port, and a pool of client tasks fires the scenario's requests at it. For every endpoint
//! the benchmark reports the mean response time (plus a few percentiles), the throughput, and the
//! share of requests that failed, grouped by cause.
//!
//! Run it with:
//!
//! ```sh
//! cargo bench -p game-api -F mysql --bench load                 # every scenario
//! cargo bench -p game-api -F mysql --bench load -- overview     # scenarios whose name contains "overview"
//! cargo bench -p game-api -F mysql --bench load -- --list       # list the scenarios
//! cargo bench -p game-api -F mysql --bench load -- --help       # every option
//! ```
//!
//! The request counts, the number of requests in flight and the JSON output can be set with
//! options or environment variables (`BENCH_SCALE`, `BENCH_CONCURRENCY`, `BENCH_JSON`): see
//! [`Args`]. `RUST_LOG` sets the log filter, `error,tracing_actix_web=off` by default (failed
//! requests are reported by the benchmark itself).
//!
//! The process exits with a non-zero code when a scenario exceeds one of its [`Thresholds`].
//!
//! The client and the server share the machine, so absolute numbers depend on it: compare runs
//! made on the same host.

use std::{
    collections::HashMap,
    fmt,
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
    time::{Duration, Instant},
};

use actix_web::{App, HttpServer, middleware};
use anyhow::Context as _;
use clap::Parser;
use deadpool_redis::redis;
use entity::{maps, players, records};
use futures::future::join_all;
use rand::{RngExt as _, SeedableRng as _, rngs::StdRng, seq::SliceRandom as _};
use records_lib::{Database, records_notifier::RecordsNotifier, redis_key::map_key};
use sea_orm::{ActiveValue::Set, EntityTrait as _};
use tokio::sync::Semaphore;
use tracing_actix_web::TracingLogger;

use game_api_lib::configure;

// --- Seed ------------------------------------------------------------------------------------

/// Number of players in the seeded database.
const PLAYERS: usize = 2_000;
/// Number of maps in the seeded database, besides the hot map.
const MAPS: usize = 300;
/// Bounds of the number of players having a record on a regular map.
const RECORDS_PER_MAP: (usize, usize) = (50, 400);
/// Every player has a record on the hot map, so it holds the biggest leaderboard.
const HOT_MAP_RECORDS: usize = PLAYERS;
/// Number of checkpoints sent with every `/player/finished` request.
const CPS: i32 = 5;
/// Rows per insert statement while seeding.
const INSERT_CHUNK: usize = 2_000;

/// A user agent accepted by the in-game request filter, so requests aren't flagged.
const USER_AGENT: &str =
    "ManiaPlanet/3.3.0 (Win64; rv: 2019-11-19_18_50; context: none; distro: AGS)";

fn login(player: usize) -> String {
    format!("bench_player_{player}")
}

fn map_uid(map: usize) -> String {
    format!("bench_map_{map}")
}

/// What was seeded. Players and maps are identified by their index, so requests can be built from
/// them; index 0 is the hot map.
struct Seed {
    map_ids: Vec<u32>,
}

impl Seed {
    const HOT_MAP: usize = 0;

    fn maps(&self) -> usize {
        self.map_ids.len()
    }
}

async fn seed(db: &Database, rng: &mut StdRng) -> anyhow::Result<Seed> {
    let started = Instant::now();

    for chunk in (1..=PLAYERS).collect::<Vec<_>>().chunks(INSERT_CHUNK) {
        players::Entity::insert_many(chunk.iter().map(|&p| players::ActiveModel {
            id: Set(p as u32),
            login: Set(login(p)),
            name: Set(format!("Bench Player {p}")),
            role: Set(0),
            ..Default::default()
        }))
        .exec(&db.sql_conn)
        .await
        .context("couldn't insert players")?;
    }

    // Map IDs are random so the Redis leaderboards of concurrent runs can't collide.
    let base_id = rng.random_range(1..u32::MAX - MAPS as u32 - 1);
    let map_ids = (0..=MAPS).map(|m| base_id + m as u32).collect::<Vec<_>>();

    maps::Entity::insert_many(
        map_ids
            .iter()
            .enumerate()
            .map(|(m, &id)| maps::ActiveModel {
                id: Set(id),
                game_id: Set(map_uid(m)),
                name: Set(format!("Bench Map {m}")),
                player_id: Set(1),
                ..Default::default()
            }),
    )
    .exec(&db.sql_conn)
    .await
    .context("couldn't insert maps")?;

    let now = chrono::Utc::now().naive_utc();
    let mut rows = Vec::new();
    for (m, &map_id) in map_ids.iter().enumerate() {
        let count = if m == Seed::HOT_MAP {
            HOT_MAP_RECORDS
        } else {
            rng.random_range(RECORDS_PER_MAP.0..=RECORDS_PER_MAP.1)
        };
        for p in rand::seq::index::sample(rng, PLAYERS, count) {
            rows.push(records::ActiveModel {
                record_player_id: Set(p as u32 + 1),
                map_id: Set(map_id),
                time: Set(rng.random_range(10_000..120_000)),
                respawn_count: Set(rng.random_range(0..20)),
                flags: Set(682),
                record_date: Set(now - Duration::from_secs(rng.random_range(0..86_400 * 365))),
                ..Default::default()
            });
        }
    }

    let record_count = rows.len();
    let mut rows = rows.into_iter().peekable();
    while rows.peek().is_some() {
        records::Entity::insert_many(rows.by_ref().take(INSERT_CHUNK))
            .exec(&db.sql_conn)
            .await
            .context("couldn't insert records")?;
    }

    eprintln!(
        "  seeded {PLAYERS} players, {} maps, {record_count} records in {:.1?}",
        map_ids.len(),
        started.elapsed()
    );

    Ok(Seed { map_ids })
}

/// Removes the leaderboards the scenario created, so the benchmark doesn't leave keys in Redis.
async fn clear_leaderboards(db: &Database, seed: &Seed) -> anyhow::Result<()> {
    let mut conn = db.redis_pool.get().await?;
    let keys = seed
        .map_ids
        .iter()
        .map(|&id| map_key(id, Default::default()).to_string())
        .collect::<Vec<_>>();
    let _: () = redis::cmd("DEL").arg(&keys).query_async(&mut conn).await?;
    Ok(())
}

// --- Requests --------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
enum Endpoint {
    Overview,
    Finished,
}

impl Endpoint {
    fn path(self) -> &'static str {
        match self {
            Endpoint::Overview => "/overview",
            Endpoint::Finished => "/player/finished",
        }
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.path())
    }
}

#[derive(Clone, Copy)]
struct Req {
    endpoint: Endpoint,
    player: usize,
    map: usize,
}

fn overview(player: usize, map: usize) -> Req {
    Req {
        endpoint: Endpoint::Overview,
        player,
        map,
    }
}

fn finished(player: usize, map: usize) -> Req {
    Req {
        endpoint: Endpoint::Finished,
        player,
        map,
    }
}

/// A random player, from 1 to [`PLAYERS`].
fn any_player(rng: &mut StdRng) -> usize {
    rng.random_range(1..=PLAYERS)
}

/// `n` distinct players, from 1 to [`PLAYERS`] (players are reused when `n` exceeds it).
fn distinct_players(rng: &mut StdRng, n: usize) -> Vec<usize> {
    let mut players = (1..=PLAYERS).collect::<Vec<_>>();
    players.shuffle(rng);
    players.into_iter().cycle().take(n).collect()
}

/// `n` maps, cycling through all the maps but the hot one, in random order.
fn distinct_maps(rng: &mut StdRng, seed: &Seed, n: usize) -> Vec<usize> {
    let mut maps = (1..seed.maps()).collect::<Vec<_>>();
    maps.shuffle(rng);
    maps.into_iter().cycle().take(n).collect()
}

// --- Scenarios -------------------------------------------------------------------------------

/// The limits a scenario must respect for one endpoint. `None` means not checked.
#[derive(Clone, Copy, Default)]
struct Thresholds {
    /// Maximum mean response time, in milliseconds.
    max_mean_ms: Option<f64>,
    /// Maximum share of failed requests, in percent.
    max_error_pct: Option<f64>,
}

struct Scenario {
    name: &'static str,
    description: &'static str,
    /// Builds the requests, given the scale factor.
    requests: fn(&mut StdRng, &Seed, f64) -> Vec<Req>,
    thresholds: &'static [(Endpoint, Thresholds)],
}

fn scaled(n: usize, scale: f64) -> usize {
    ((n as f64 * scale).round() as usize).max(1)
}

/// The thresholds of an endpoint in a scenario: no failed request, and a mean response time of at
/// most `max_mean_ms`.
const fn limits(endpoint: Endpoint, max_mean_ms: f64) -> (Endpoint, Thresholds) {
    (
        endpoint,
        Thresholds {
            max_mean_ms: Some(max_mean_ms),
            max_error_pct: Some(0.),
        },
    )
}

const SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "overview/same_map",
        description: "2000 /overview on the hot map, each from a different player",
        requests: |rng, _, scale| {
            distinct_players(rng, scaled(2_000, scale))
                .into_iter()
                .map(|p| overview(p, Seed::HOT_MAP))
                .collect()
        },
        thresholds: &[limits(Endpoint::Overview, 9_200.)],
    },
    Scenario {
        name: "overview/same_player",
        description: "2000 /overview from one player, over different maps",
        requests: |rng, seed, scale| {
            let player = any_player(rng);
            distinct_maps(rng, seed, scaled(2_000, scale))
                .into_iter()
                .map(|m| overview(player, m))
                .collect()
        },
        thresholds: &[limits(Endpoint::Overview, 1_800.)],
    },
    Scenario {
        name: "overview/mixed",
        description: "2000 /overview, random players on random maps",
        requests: |rng, seed, scale| {
            (0..scaled(2_000, scale))
                .map(|_| overview(any_player(rng), rng.random_range(0..seed.maps())))
                .collect()
        },
        thresholds: &[limits(Endpoint::Overview, 1_700.)],
    },
    Scenario {
        name: "finished/same_map",
        description: "300 /player/finished on the hot map, each from a different player",
        requests: |rng, _, scale| {
            distinct_players(rng, scaled(300, scale))
                .into_iter()
                .map(|p| finished(p, Seed::HOT_MAP))
                .collect()
        },
        thresholds: &[limits(Endpoint::Finished, 2_300.)],
    },
    Scenario {
        name: "finished/same_player",
        description: "300 /player/finished from one player, on different maps",
        requests: |rng, seed, scale| {
            let player = any_player(rng);
            distinct_maps(rng, seed, scaled(300, scale))
                .into_iter()
                .map(|m| finished(player, m))
                .collect()
        },
        thresholds: &[limits(Endpoint::Finished, 700.)],
    },
    Scenario {
        name: "finished/mixed",
        description: "300 /player/finished, random players on random maps",
        requests: |rng, seed, scale| {
            (0..scaled(300, scale))
                .map(|_| finished(any_player(rng), rng.random_range(0..seed.maps())))
                .collect()
        },
        thresholds: &[limits(Endpoint::Finished, 700.)],
    },
    Scenario {
        name: "mixed/same_map",
        description: "2000 /overview and 300 /player/finished at once, all on the hot map",
        requests: |rng, _, scale| {
            let mut reqs = distinct_players(rng, scaled(2_000, scale))
                .into_iter()
                .map(|p| overview(p, Seed::HOT_MAP))
                .chain(
                    distinct_players(rng, scaled(300, scale))
                        .into_iter()
                        .map(|p| finished(p, Seed::HOT_MAP)),
                )
                .collect::<Vec<_>>();
            reqs.shuffle(rng);
            reqs
        },
        thresholds: &[
            limits(Endpoint::Overview, 8_400.),
            limits(Endpoint::Finished, 21_800.),
        ],
    },
    Scenario {
        name: "mixed/random",
        description: "2000 /overview and 300 /player/finished at once, random players and maps",
        requests: |rng, seed, scale| {
            let mut reqs = (0..scaled(2_000, scale))
                .map(|_| overview(any_player(rng), rng.random_range(0..seed.maps())))
                .collect::<Vec<_>>();
            reqs.extend(
                (0..scaled(300, scale))
                    .map(|_| finished(any_player(rng), rng.random_range(0..seed.maps()))),
            );
            reqs.shuffle(rng);
            reqs
        },
        thresholds: &[
            limits(Endpoint::Overview, 1_700.),
            limits(Endpoint::Finished, 3_300.),
        ],
    },
];

// --- Measures --------------------------------------------------------------------------------

/// Why a request failed.
#[derive(PartialEq, Eq, Hash, PartialOrd, Ord, Clone)]
enum Failure {
    /// The API answered with an error status.
    Status {
        status: u16,
        r#type: Option<i32>,
        message: String,
    },
    /// The API answered 200, but with an unexpected body.
    Body(String),
    /// The request didn't get an answer (connection error, timeout...).
    Transport(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Status {
                status,
                r#type: Some(t),
                message,
            } => write!(f, "HTTP {status}, type {t}: {message}"),
            Failure::Status {
                status, message, ..
            } => write!(f, "HTTP {status}: {message}"),
            Failure::Body(e) => write!(f, "invalid body: {e}"),
            Failure::Transport(e) => write!(f, "no response: {e}"),
        }
    }
}

struct Sample {
    endpoint: Endpoint,
    latency: Duration,
    failure: Option<Failure>,
}

#[derive(serde::Deserialize)]
struct ErrorBody {
    r#type: Option<i32>,
    message: String,
}

/// Keeps error messages short and free of per-request details, so that they can be grouped.
fn normalize(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut in_digits = false;
    for c in message.chars() {
        if c.is_ascii_digit() {
            if !in_digits {
                out.push('N');
            }
            in_digits = true;
        } else {
            in_digits = false;
            out.push(c);
        }
    }
    if out.chars().count() > 160 {
        out = out.chars().take(160).collect::<String>() + "…";
    }
    out
}

async fn send(client: &reqwest::Client, base: &str, req: Req, rng_time: i32) -> Option<Failure> {
    let request = match req.endpoint {
        Endpoint::Overview => {
            // Logins and map UIDs are made of URL-safe characters.
            client.get(format!(
                "{base}/overview?login={}&mapId={}",
                login(req.player),
                map_uid(req.map)
            ))
        }
        Endpoint::Finished => {
            let cp = rng_time / CPS;
            let mut cps = vec![cp; CPS as usize];
            cps[0] += rng_time - cp * CPS;
            client
                .post(format!("{base}/player/finished"))
                .header("PlayerLogin", login(req.player))
                .json(&serde_json::json!({
                    "map_uid": map_uid(req.map),
                    "time": rng_time,
                    "respawn_count": 0,
                    "flags": 682,
                    "cps": cps,
                }))
        }
    };

    let res = match request.send().await {
        Ok(res) => res,
        Err(e) => return Some(Failure::Transport(normalize(&e.to_string()))),
    };
    let status = res.status();
    let body = match res.text().await {
        Ok(body) => body,
        Err(e) => return Some(Failure::Transport(normalize(&e.to_string()))),
    };

    if !status.is_success() {
        let (r#type, message) = match serde_json::from_str::<ErrorBody>(&body) {
            Ok(err) => (err.r#type, err.message),
            Err(_) => (None, body),
        };
        return Some(Failure::Status {
            status: status.as_u16(),
            r#type,
            message: normalize(&message),
        });
    }

    let expected_key = match req.endpoint {
        Endpoint::Overview => "response",
        Endpoint::Finished => "current_rank",
    };
    match serde_json::from_str::<serde_json::Value>(&body) {
        Ok(json) if json.get(expected_key).is_some() => None,
        Ok(json) => Some(Failure::Body(normalize(&json.to_string()))),
        Err(e) => Some(Failure::Body(normalize(&e.to_string()))),
    }
}

struct Stats {
    endpoint: Endpoint,
    count: usize,
    failed: usize,
    mean_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
    failures: Vec<(Failure, usize)>,
}

impl Stats {
    fn error_pct(&self) -> f64 {
        self.failed as f64 * 100. / self.count as f64
    }

    fn from_samples(endpoint: Endpoint, samples: &[&Sample]) -> Self {
        let mut latencies = samples
            .iter()
            .map(|s| s.latency.as_secs_f64() * 1000.)
            .collect::<Vec<_>>();
        latencies.sort_by(f64::total_cmp);
        let percentile = |p: f64| {
            let idx = ((latencies.len() as f64 * p).ceil() as usize).clamp(1, latencies.len());
            latencies[idx - 1]
        };

        let mut failures = HashMap::<Failure, usize>::new();
        for failure in samples.iter().filter_map(|s| s.failure.clone()) {
            *failures.entry(failure).or_default() += 1;
        }
        let mut failures = failures.into_iter().collect::<Vec<_>>();
        failures.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        Self {
            endpoint,
            count: samples.len(),
            failed: failures.iter().map(|(_, n)| n).sum(),
            mean_ms: latencies.iter().sum::<f64>() / latencies.len() as f64,
            p50_ms: percentile(0.50),
            p95_ms: percentile(0.95),
            p99_ms: percentile(0.99),
            max_ms: latencies[latencies.len() - 1],
            failures,
        }
    }
}

struct ScenarioResult {
    name: &'static str,
    wall: Duration,
    concurrency: usize,
    stats: Vec<Stats>,
    /// The thresholds checked.
    thresholds: Vec<(Endpoint, Thresholds)>,
    /// Threshold violations, as messages.
    violations: Vec<String>,
}

impl ScenarioResult {
    fn thresholds_of(&self, endpoint: Endpoint) -> Thresholds {
        self.thresholds
            .iter()
            .find(|(e, _)| *e == endpoint)
            .map(|(_, t)| *t)
            .unwrap_or_default()
    }
}

// --- Runner ----------------------------------------------------------------------------------

struct Server {
    base: String,
    handle: actix_web::dev::ServerHandle,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

/// Starts the API on a random local port, with the same routes and pools as in production. The
/// middlewares that report errors to Discord webhooks are left out.
fn start_server(db: &Database) -> anyhow::Result<Server> {
    let db = db.clone();
    let records_notifier = RecordsNotifier::default();
    let shared_state = configure::shared_state(&db);

    let server = HttpServer::new(move || {
        App::new()
            .wrap(middleware::from_fn(configure::fit_request_id))
            .wrap(TracingLogger::<configure::RootSpanBuilder>::new())
            .configure(|cfg| {
                configure::configure(
                    cfg,
                    db.clone(),
                    records_notifier.clone(),
                    shared_state.clone(),
                )
            })
    })
    .backlog(4096)
    .max_connections(100_000)
    .keep_alive(Duration::from_secs(120))
    .disable_signals()
    .bind(("127.0.0.1", 0))?;

    let addr = server.addrs()[0];
    let server = server.run();
    let handle = server.handle();
    let task = tokio::spawn(server);

    Ok(Server {
        base: format!("http://{addr}"),
        handle,
        task,
    })
}

/// Opens `n` keep-alive connections, so that the measured requests don't include the TCP
/// handshakes, nor the drops of the listen backlog that a burst of connections causes.
async fn warm_up(client: &reqwest::Client, base: &str, n: usize) {
    let url = format!("{base}/__bench_warm_up");
    join_all((0..n).map(|_| client.get(&url).send())).await;
}

async fn run_scenario(
    scenario: &Scenario,
    thresholds: Vec<(Endpoint, Thresholds)>,
    scale: f64,
    max_concurrency: Option<usize>,
) -> anyhow::Result<ScenarioResult> {
    eprintln!("\n▶ {}: {}", scenario.name, scenario.description);

    test_env::wrap(async |db| {
        game_api_lib::init_env()?;
        let mut rng = StdRng::seed_from_u64(0x0b57ac1e);
        let seed = seed(&db, &mut rng).await?;

        let reqs = (scenario.requests)(&mut rng, &seed, scale);
        let concurrency = max_concurrency.unwrap_or(reqs.len()).min(reqs.len());
        let times = reqs
            .iter()
            .map(|_| rng.random_range(5_000..150_000))
            .collect::<Vec<_>>();

        let server = start_server(&db)?;
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .pool_max_idle_per_host(usize::MAX)
            .pool_idle_timeout(Duration::from_secs(120))
            .timeout(Duration::from_secs(120))
            .build()?;
        warm_up(&client, &server.base, concurrency).await;

        let permits = Arc::new(Semaphore::new(concurrency));
        let base = Arc::<str>::from(server.base.as_str());
        let started = Instant::now();
        let tasks = reqs.into_iter().zip(times).map(|(req, time)| {
            let (client, base, permits) = (client.clone(), base.clone(), permits.clone());
            tokio::spawn(async move {
                let _permit = permits.acquire_owned().await.unwrap();
                let start = Instant::now();
                let failure = send(&client, &base, req, time).await;
                Sample {
                    endpoint: req.endpoint,
                    latency: start.elapsed(),
                    failure,
                }
            })
        });
        let samples = join_all(tasks)
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?;
        let wall = started.elapsed();

        server.handle.stop(true).await;
        server.task.await??;
        clear_leaderboards(&db, &seed).await?;

        let mut by_endpoint = HashMap::<Endpoint, Vec<&Sample>>::new();
        for sample in &samples {
            by_endpoint.entry(sample.endpoint).or_default().push(sample);
        }
        let mut stats = by_endpoint
            .into_iter()
            .map(|(endpoint, samples)| Stats::from_samples(endpoint, &samples))
            .collect::<Vec<_>>();
        stats.sort_by_key(|s| s.endpoint);

        let mut violations = Vec::new();
        for (endpoint, thresholds) in &thresholds {
            let Some(stats) = stats.iter().find(|s| s.endpoint == *endpoint) else {
                continue;
            };
            if let Some(max) = thresholds.max_mean_ms
                && stats.mean_ms > max
            {
                violations.push(format!(
                    "{endpoint}: mean {:.1} ms > {max} ms",
                    stats.mean_ms
                ));
            }
            if let Some(max) = thresholds.max_error_pct
                && stats.error_pct() > max
            {
                violations.push(format!(
                    "{endpoint}: {:.2} % failed > {max} %",
                    stats.error_pct()
                ));
            }
        }

        anyhow::Ok(ScenarioResult {
            name: scenario.name,
            wall,
            concurrency,
            stats,
            thresholds,
            violations,
        })
    })
    .await
}

fn fmt_threshold(v: Option<f64>, unit: &str) -> String {
    match v {
        Some(v) => format!("{v}{unit}"),
        None => "-".to_owned(),
    }
}

fn print_result(result: &ScenarioResult) {
    let total = result.stats.iter().map(|s| s.count).sum::<usize>();
    eprintln!(
        "  {total} requests, {} in flight at most, in {:.2?} ({:.0} req/s)",
        result.concurrency,
        result.wall,
        total as f64 / result.wall.as_secs_f64()
    );
    eprintln!(
        "  {:<17} {:>6} {:>8} {:>9} {:>9} {:>9} {:>9} {:>9}  threshold (mean / failed)",
        "endpoint", "count", "failed", "mean", "p50", "p95", "p99", "max"
    );
    for s in &result.stats {
        let threshold = result.thresholds_of(s.endpoint);
        eprintln!(
            "  {:<17} {:>6} {:>7.2}% {:>7.1}ms {:>7.1}ms {:>7.1}ms {:>7.1}ms {:>7.1}ms  {} / {}",
            s.endpoint.path(),
            s.count,
            s.error_pct(),
            s.mean_ms,
            s.p50_ms,
            s.p95_ms,
            s.p99_ms,
            s.max_ms,
            fmt_threshold(threshold.max_mean_ms, "ms"),
            fmt_threshold(threshold.max_error_pct, "%"),
        );
        for (failure, n) in s.failures.iter().take(5) {
            eprintln!("      {n:>5} × {failure}");
        }
        if s.failures.len() > 5 {
            eprintln!(
                "      … and {} other kinds of failure",
                s.failures.len() - 5
            );
        }
    }
    for violation in &result.violations {
        eprintln!("  ✗ threshold exceeded: {violation}");
    }
}

/// A Markdown report of the results, for instance for the summary of a GitHub Actions job.
fn to_markdown(results: &[ScenarioResult]) -> String {
    use std::fmt::Write as _;

    let mut out = String::from(
        "## Load benchmarks\n\n\
        | Scenario | Endpoint | Requests | Failed | Mean | p95 | Max | Max mean | Max failed | |\n\
        |---|---|--:|--:|--:|--:|--:|--:|--:|---|\n",
    );
    for r in results {
        for s in &r.stats {
            let t = r.thresholds_of(s.endpoint);
            let over = t.max_mean_ms.is_some_and(|max| s.mean_ms > max)
                || t.max_error_pct.is_some_and(|max| s.error_pct() > max);
            let _ = writeln!(
                out,
                "| {} | `{}` | {} | {:.2} % | {:.0} ms | {:.0} ms | {:.0} ms | {} | {} | {} |",
                r.name,
                s.endpoint.path(),
                s.count,
                s.error_pct(),
                s.mean_ms,
                s.p95_ms,
                s.max_ms,
                fmt_threshold(t.max_mean_ms, " ms"),
                fmt_threshold(t.max_error_pct, " %"),
                if over { "❌" } else { "✅" },
            );
        }
    }

    let failures = results
        .iter()
        .flat_map(|r| r.stats.iter().map(move |s| (r.name, s)))
        .filter(|(_, s)| !s.failures.is_empty())
        .collect::<Vec<_>>();
    if !failures.is_empty() {
        out.push_str("\n### Failures\n\n");
        for (name, s) in failures {
            for (failure, n) in s.failures.iter().take(5) {
                let _ = writeln!(out, "- {name}, `{}`: {n} × {failure}", s.endpoint.path());
            }
        }
    }

    out
}

fn to_json(results: &[ScenarioResult]) -> serde_json::Value {
    serde_json::Value::Array(
        results
            .iter()
            .map(|r| {
                serde_json::json!({
                    "scenario": r.name,
                    "wall_ms": r.wall.as_secs_f64() * 1000.,
                    "concurrency": r.concurrency,
                    "violations": r.violations,
                    "endpoints": r.stats.iter().map(|s| serde_json::json!({
                        "endpoint": s.endpoint.path(),
                        "count": s.count,
                        "failed": s.failed,
                        "error_pct": s.error_pct(),
                        "mean_ms": s.mean_ms,
                        "p50_ms": s.p50_ms,
                        "p95_ms": s.p95_ms,
                        "p99_ms": s.p99_ms,
                        "max_ms": s.max_ms,
                        "failures": s.failures.iter().map(|(f, n)| serde_json::json!({
                            "failure": f.to_string(),
                            "count": n,
                        })).collect::<Vec<_>>(),
                    })).collect::<Vec<_>>(),
                })
            })
            .collect(),
    )
}

/// Load benchmarks of `/overview` and `/player/finished`.
#[derive(Parser)]
#[command(
    name = "load",
    bin_name = "cargo bench -p game-api -F mysql --bench load --"
)]
struct Args {
    /// Only run the scenarios whose name contains one of these strings.
    filters: Vec<String>,

    /// List the scenarios and exit.
    #[arg(long)]
    list: bool,

    /// Multiplier applied to every scenario's request count.
    #[arg(long, env = "BENCH_SCALE", default_value_t = 1.)]
    scale: f64,

    /// Maximum number of requests in flight. By default, all of a scenario's requests are sent at
    /// once.
    #[arg(long, env = "BENCH_CONCURRENCY")]
    concurrency: Option<usize>,

    /// Path of a JSON file to write the results to, to compare runs.
    #[arg(long, env = "BENCH_JSON")]
    json: Option<PathBuf>,

    /// Path of a file to append a Markdown report of the results to, like the
    /// `$GITHUB_STEP_SUMMARY` of a GitHub Actions job.
    #[arg(long)]
    markdown: Option<PathBuf>,

    /// Only check the failure thresholds, not the mean response times. The time thresholds were
    /// measured on one machine, and don't apply to another one, like a CI runner.
    #[arg(long)]
    no_time_thresholds: bool,

    /// Drop each scenario's test database even when the scenario fails. Read by `test-env`, which
    /// otherwise leaves it for inspection.
    #[arg(long)]
    force_drop_db: bool,

    /// Passed by `cargo bench`.
    #[arg(long, hide = true)]
    bench: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<ExitCode> {
    let args = Args::parse();

    if args.list {
        for s in SCENARIOS {
            println!("{}: {}", s.name, s.description);
        }
        return Ok(ExitCode::SUCCESS);
    }

    // Installed before `test-env` installs its own, which logs every request. Failed requests
    // are already counted and grouped in the report.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("error,tracing_actix_web=off")
            }),
        )
        .with_writer(std::io::stderr)
        .try_init();

    let selected = SCENARIOS
        .iter()
        .filter(|s| {
            args.filters.is_empty() || args.filters.iter().any(|f| s.name.contains(f.as_str()))
        })
        .collect::<Vec<_>>();
    anyhow::ensure!(
        !selected.is_empty(),
        "no scenario matches {:?}",
        args.filters
    );

    let mut results = Vec::new();
    for scenario in selected {
        let thresholds = scenario
            .thresholds
            .iter()
            .map(|&(endpoint, t)| {
                let t = Thresholds {
                    max_mean_ms: t.max_mean_ms.filter(|_| !args.no_time_thresholds),
                    ..t
                };
                (endpoint, t)
            })
            .collect();
        let result = run_scenario(scenario, thresholds, args.scale, args.concurrency).await?;
        print_result(&result);
        results.push(result);
    }

    if let Some(path) = &args.json {
        std::fs::write(path, serde_json::to_string_pretty(&to_json(&results))?)
            .with_context(|| format!("couldn't write {}", path.display()))?;
    }

    if let Some(path) = &args.markdown {
        use std::io::Write as _;

        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut file| file.write_all(to_markdown(&results).as_bytes()))
            .with_context(|| format!("couldn't write {}", path.display()))?;
    }

    let failed = results
        .iter()
        .filter(|r| !r.violations.is_empty())
        .map(|r| r.name)
        .collect::<Vec<_>>();
    if failed.is_empty() {
        eprintln!("\nAll scenarios are within their thresholds.");
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!("\nScenarios over their thresholds: {}", failed.join(", "));
        Ok(ExitCode::FAILURE)
    }
}
