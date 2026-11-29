//! Module which contains utility functions used to update maps leaderboards and get players ranks.

use std::collections::{HashMap, HashSet};

use crate::{
    RedisConnection, RedisPool,
    error::RecordsResult,
    opt_event::OptEvent,
    redis_key::{map_key, map_sync_key},
    sync,
};
use deadpool_redis::redis;
use entity::{event_edition_records, records};
use sea_orm::{
    AccessMode, ColumnTrait as _, ConnectionTrait, EntityTrait, ExprTrait as _, QueryFilter as _,
    QuerySelect, QueryTrait as _, Select, TransactionTrait, sea_query::expr,
};

/// Selects the records of the provided maps, restricted to the optional event.
fn find_records_of<I>(map_ids: I, event: OptEvent<'_>) -> Select<records::Entity>
where
    I: IntoIterator<Item = u32>,
{
    records::Entity::find()
        .filter(records::Column::MapId.is_in(map_ids))
        .apply_if(event.get(), |query, (ev, ed)| {
            query.reverse_join(event_edition_records::Entity).filter(
                event_edition_records::Column::EventId
                    .eq(ev.id)
                    .and(event_edition_records::Column::EditionId.eq(ed.id)),
            )
        })
}

/// Selects the best time of each player on each of the provided maps, restricted to the
/// optional event, as `(map_id, record_player_id, time)` rows.
///
/// This is exactly the content a map's Redis leaderboard is supposed to hold.
fn best_times_of<I>(map_ids: I, event: OptEvent<'_>) -> Select<records::Entity>
where
    I: IntoIterator<Item = u32>,
{
    find_records_of(map_ids, event)
        .select_only()
        .column(records::Column::MapId)
        .column(records::Column::RecordPlayerId)
        .column_as(expr::Expr::col(records::Column::Time).min(), "time")
        .group_by(records::Column::MapId)
        .group_by(records::Column::RecordPlayerId)
}

/// The state of the database a map leaderboard gets built from: the amount of records of the
/// map and the highest record ID among them, restricted to the optional event.
///
/// Every new record raises the highest ID, and every deleted record lowers the count (or the
/// highest ID, when it was the last one). So a leaderboard stored along with the state it was
/// built from holds the right best times exactly when that state is still the database's one:
/// a lost Redis update, or a Redis restored from an older snapshot, leaves an old state behind.
///
/// Both values are read off the `map_id` index alone, as InnoDB secondary indexes carry the
/// primary key, which is several times cheaper than recomputing every player's best time.
///
/// The one change it doesn't see is a record whose time gets edited in place, which only
/// manual maintenance does. Delete the map's [`map_sync_key`] after such an edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct LeaderboardState {
    records_count: u64,
    max_record_id: u32,
}

impl LeaderboardState {
    fn encode(self) -> String {
        format!("{}:{}", self.records_count, self.max_record_id)
    }

    fn decode(value: &str) -> Option<Self> {
        let (records_count, max_record_id) = value.split_once(':')?;
        Some(Self {
            records_count: records_count.parse().ok()?,
            max_record_id: max_record_id.parse().ok()?,
        })
    }
}

/// Reads the [`LeaderboardState`] of each of the provided maps, from the database.
///
/// Maps without any record are absent from the returned map.
async fn db_states<C, I>(
    conn: &C,
    map_ids: I,
    event: OptEvent<'_>,
) -> RecordsResult<HashMap<u32, LeaderboardState>>
where
    C: ConnectionTrait,
    I: IntoIterator<Item = u32>,
{
    let rows = find_records_of(map_ids, event)
        .select_only()
        .column(records::Column::MapId)
        // MariaDB answers `COUNT` with a signed `BIGINT`.
        .column_as(expr::Expr::cust("COUNT(*)"), "records_count")
        // Qualified, as the event version joins another table with a `record_id` column.
        .column_as(
            expr::Expr::col((records::Entity, records::Column::RecordId)).max(),
            "max_record_id",
        )
        .group_by(records::Column::MapId)
        .into_tuple::<(u32, i64, u32)>()
        .all(conn)
        .await?;

    Ok(rows
        .into_iter()
        .map(|(map_id, records_count, max_record_id)| {
            (
                map_id,
                LeaderboardState {
                    records_count: records_count as u64,
                    max_record_id,
                },
            )
        })
        .collect())
}

/// The amount of leaderboard entries a single Redis transaction of a rebuild writes, roughly:
/// a map is never split, so a transaction may exceed it by one map.
const REBUILD_TRANSACTION_MAX_ENTRIES: usize = 20_000;

/// Rebuilds the Redis leaderboards of the provided maps from the database, unconditionally,
/// and stores the provided state along with each.
///
/// The states must have been read *before* calling this. A record inserted in between then
/// ends up in the leaderboard but not in its stored state, which only costs another rebuild on
/// the next check. The other way around, the stored state would cover a record the
/// leaderboard misses, and the check would never notice.
///
/// It returns the number of entries of each rebuilt leaderboard.
async fn force_update_leaderboards<C: ConnectionTrait>(
    conn: &C,
    redis_conn: &mut RedisConnection,
    map_ids: &[u32],
    states: &HashMap<u32, LeaderboardState>,
    event: OptEvent<'_>,
) -> RecordsResult<HashMap<u32, u64>> {
    let rows = best_times_of(map_ids.iter().copied(), event)
        .into_tuple::<(u32, u32, i32)>()
        .all(conn)
        .await?;

    let mut entries: HashMap<u32, Vec<(i32, u32)>> =
        map_ids.iter().map(|&map_id| (map_id, Vec::new())).collect();
    for (map_id, player_id, time) in rows {
        entries.entry(map_id).or_default().push((time, player_id));
    }

    let counts = entries
        .iter()
        .map(|(&map_id, entries)| (map_id, entries.len() as u64))
        .collect();

    // Rebuilding many maps at once, like on a page of records spanning many maps, may mean
    // hundreds of thousands of entries. Sent as one transaction, it blocks Redis for that long
    // and outlasts the response timeout, so the maps are spread over several transactions of
    // bounded size. Each map lies within a single one, so it stays atomic per map.
    let mut pipe = redis::pipe();
    pipe.atomic();
    let mut pipe_entries = 0;

    for (map_id, entries) in entries {
        let key = map_key(map_id, event);
        // Drop the stale leaderboard first, so that a map whose records all disappeared doesn't
        // keep its entries. A sorted set orders itself by score, so the entries need no ordering.
        pipe.del(&key);
        if !entries.is_empty() {
            pipe.zadd_multiple(&key, &entries);
        }
        // In the same transaction, so that a leaderboard and its state never disagree.
        let state = states.get(&map_id).copied().unwrap_or_default();
        pipe.set(map_sync_key(map_id, event), state.encode());

        pipe_entries += entries.len() + 1;
        if pipe_entries >= REBUILD_TRANSACTION_MAX_ENTRIES {
            let _: () = pipe.query_async(redis_conn).await?;
            pipe = redis::pipe();
            pipe.atomic();
            pipe_entries = 0;
        }
    }

    if pipe_entries > 0 {
        let _: () = pipe.query_async(redis_conn).await?;
    }

    Ok(counts)
}

/// Checks whether the Redis leaderboards of the provided maps were built from the current
/// content of the database, and rebuilds the ones that weren't.
///
/// Each leaderboard is stored along with the [`LeaderboardState`] of the database it was built
/// from, under its [`map_sync_key`], and that state is compared with the database's current
/// one. A leaderboard without a stored state, like one that was never built, gets rebuilt.
///
/// This is both a repair of any drift between MariaDB and Redis, and the guarantee that a map
/// has a leaderboard at all: Redis answers `ZCOUNT` with `0` on a missing key, which is
/// indistinguishable from a player being first, so ranks read off an unpopulated map would all
/// come back as 1.
///
/// Whatever the number of maps, this costs one index-only database query and one Redis round
/// trip, plus a database query and a Redis round trip when some leaderboard actually needs
/// rebuilding.
///
/// It returns the number of entries of the leaderboard of each map, which is its number of
/// players.
pub async fn update_leaderboards<C, I>(
    conn: &C,
    redis_conn: &mut RedisConnection,
    map_ids: I,
    event: OptEvent<'_>,
) -> RecordsResult<HashMap<u32, u64>>
where
    C: ConnectionTrait,
    I: IntoIterator<Item = u32>,
{
    let map_ids: Vec<u32> = map_ids
        .into_iter()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    if map_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let db_states = db_states(conn, map_ids.iter().copied(), event).await?;

    let mut pipe = redis::pipe();
    for &map_id in &map_ids {
        pipe.get(map_sync_key(map_id, event))
            .zcard(map_key(map_id, event));
    }
    let redis_states: Vec<(Option<String>, u64)> = pipe.query_async(redis_conn).await?;

    let mut counts = HashMap::with_capacity(map_ids.len());
    let mut stale = Vec::new();

    for (&map_id, (stored_state, count)) in map_ids.iter().zip(redis_states) {
        let db_state = db_states.get(&map_id).copied().unwrap_or_default();
        if stored_state.as_deref().and_then(LeaderboardState::decode) == Some(db_state) {
            counts.insert(map_id, count);
        } else {
            stale.push(map_id);
        }
    }

    if !stale.is_empty() {
        counts
            .extend(force_update_leaderboards(conn, redis_conn, &stale, &db_states, event).await?);
    }

    Ok(counts)
}

/// Checks whether the Redis leaderboard of the map with the provided ID was built from the
/// current content of the database, and rebuilds it if not. See [`update_leaderboards`].
///
/// It returns the number of entries of the leaderboard, which is the number of players who
/// finished the map.
pub async fn update_leaderboard<C: ConnectionTrait>(
    conn: &C,
    redis_conn: &mut RedisConnection,
    map_id: u32,
    event: OptEvent<'_>,
) -> RecordsResult<u64> {
    let counts = update_leaderboards(conn, redis_conn, [map_id], event).await?;

    Ok(counts.get(&map_id).copied().unwrap_or(0))
}

/// Gets the ranks of many times at once, in the order they were provided.
///
/// Every lookup is sent in a single pipelined round trip, instead of one round trip per record.
/// Prefer it whenever the ranks of a whole set of records are needed, like when filling a
/// leaderboard or a page of records, as a sequential version makes the latency grow with the
/// page size.
///
/// Each item is a `(map_id, time)` pair. They may refer to different maps, but they all belong
/// to the same optional `event`. The leaderboards of every map involved are brought in sync
/// with the database first, with [`update_leaderboards`].
///
/// ## Example
///
/// ```ignore
/// let ranks = ranks::get_ranks(
///     conn,
///     &mut redis_conn,
///     records.iter().map(|record| (record.map_id, record.time)),
///     Default::default(),
/// )
/// .await?;
///
/// for (record, rank) in records.into_iter().zip(ranks) {
///     // ...
/// }
/// ```
pub async fn get_ranks<C, I>(
    conn: &C,
    redis_conn: &mut RedisConnection,
    times: I,
    event: OptEvent<'_>,
) -> RecordsResult<Vec<i32>>
where
    C: ConnectionTrait,
    I: IntoIterator<Item = (u32, i32)>,
{
    let times: Vec<(u32, i32)> = times.into_iter().collect();

    // Querying an empty pipeline still costs a round trip, and Redis has nothing to answer.
    if times.is_empty() {
        return Ok(Vec::new());
    }

    update_leaderboards(
        conn,
        redis_conn,
        times.iter().map(|(map_id, _)| *map_id),
        event,
    )
    .await?;

    let mut pipe = redis::pipe();
    for &(map_id, time) in &times {
        pipe.zcount(map_key(map_id, event), "-inf", time - 1);
    }

    let counts: Vec<i32> = pipe.query_async(redis_conn).await?;

    Ok(counts.into_iter().map(|count| count + 1).collect())
}

/// Gets the rank of the time of a player on a map.
///
/// This is the single-record counterpart of [`get_ranks`], and shares its guarantee that the
/// map's leaderboard is in sync with the database before being read.
///
/// ## Example
///
/// ```ignore
/// let rank1 = ranks::get_rank(conn, &mut redis_conn, map_id, time1, Default::default()).await?;
/// let rank2 = ranks::get_rank(conn, &mut redis_conn, map_id, time2, Default::default()).await?;
/// ```
pub async fn get_rank<C: ConnectionTrait>(
    conn: &C,
    redis_conn: &mut RedisConnection,
    map_id: u32,
    time: i32,
    event: OptEvent<'_>,
) -> RecordsResult<i32> {
    let ranks = get_ranks(conn, redis_conn, [(map_id, time)], event).await?;

    // `get_ranks` yields exactly one rank per provided time.
    Ok(ranks.into_iter().next().unwrap_or(1))
}

/// Gets the ranks of many times at once, like [`get_ranks`], with connections taken from the
/// pools and released before it returns.
///
/// Bringing the leaderboards in sync runs SQL queries while holding a Redis connection, so this
/// runs in a read-only transaction: the SQL connection is taken before the Redis one. A request
/// must never wait for a connection of one pool while it holds one of the other, or under load
/// the requests that hold every Redis connection wait on those that hold every SQL connection,
/// and the other way round, until the pools time out.
///
/// Prefer it over [`get_ranks`] when `conn` is a pool rather than a connection the caller holds.
pub async fn get_ranks_with_pools<C, I>(
    conn: &C,
    redis_pool: &RedisPool,
    times: I,
    event: OptEvent<'_>,
) -> RecordsResult<Vec<i32>>
where
    C: TransactionTrait,
    I: IntoIterator<Item = (u32, i32)>,
{
    let times: Vec<(u32, i32)> = times.into_iter().collect();

    if times.is_empty() {
        return Ok(Vec::new());
    }

    sync::transaction_with_config(conn, None, Some(AccessMode::ReadOnly), async |txn| {
        let mut redis_conn = redis_pool.get().await?;
        get_ranks(txn, &mut redis_conn, times, event).await
    })
    .await
}

/// Gets the time held at each of the provided 1-based leaderboard positions of a map, in the
/// order they were provided.
///
/// The position `n` holds the `n`-th smallest best time of the map, ties included: with the
/// times `[10, 20, 20, 30]`, the positions 2 and 3 both hold `20`. A position past the end of the
/// leaderboard, or below 1, yields `None`.
///
/// As a rank is one plus the number of players strictly faster, the rank of a time `t` relates
/// to these positions in the following way, which lets a rank bound be turned into a time bound
/// on a single map:
///
/// * `rank(t) <= n` if and only if the position `n` is empty or `t <= time_at(n)`;
/// * `rank(t) > n` if and only if the position `n` is filled and `t > time_at(n)`.
///
/// The map's leaderboard is brought in sync with the database first, with
/// [`update_leaderboards`].
pub async fn get_times_at_positions<C: ConnectionTrait>(
    conn: &C,
    redis_conn: &mut RedisConnection,
    map_id: u32,
    positions: &[i64],
    event: OptEvent<'_>,
) -> RecordsResult<Vec<Option<i32>>> {
    if positions.is_empty() {
        return Ok(Vec::new());
    }

    update_leaderboards(conn, redis_conn, [map_id], event).await?;

    let key = map_key(map_id, event);
    let mut pipe = redis::pipe();
    for &position in positions {
        // Redis would read a negative index from the end of the set, so that one is skipped.
        let index = Ord::max(position - 1, 0) as isize;
        pipe.cmd("ZRANGE")
            .arg(&key)
            .arg(index)
            .arg(index)
            .arg("WITHSCORES");
    }
    let entries: Vec<Vec<(u32, i32)>> = pipe.query_async(redis_conn).await?;

    Ok(positions
        .iter()
        .zip(entries)
        .map(|(&position, entry)| {
            (position >= 1)
                .then(|| entry.first().map(|(_, time)| *time))
                .flatten()
        })
        .collect())
}
