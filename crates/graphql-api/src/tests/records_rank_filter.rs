//! Tests of the `rankGt` and `rankLt` filters of the records connections.
//!
//! On a single map, they are turned into time bounds read off the Redis leaderboard. Across
//! maps, records are filtered by rank while being scanned. Both must agree with the rank each
//! record is reported with.

use std::time::Duration;

use async_graphql::connection::CursorType as _;
use chrono::SubsecRound;
use entity::{maps, players, records};
use itertools::Itertools;
use sea_orm::{ActiveValue::Set, EntityTrait};

use crate::{
    config::InitError,
    cursors::{ConnectionParameters, RecordDateCursor},
    objects::{
        map::get_map_records_connection, records_filter::RecordsFilter,
        root::get_records_connection,
    },
};

fn setup() {
    match crate::init_config() {
        Ok(_) | Err(InitError::ConfigAlreadySet) => (),
        Err(InitError::Config(e)) => {
            panic!("error during test setup: {e}");
        }
    }
}

fn rank_filter(rank_gt: Option<i32>, rank_lt: Option<i32>) -> Option<RecordsFilter> {
    Some(RecordsFilter {
        rank_gt,
        rank_lt,
        ..Default::default()
    })
}

/// Inserts one record per time on each map, by distinct players, and returns the map IDs.
///
/// Record dates strictly decrease along the maps then the times, so a connection ordered by
/// date descending yields them in insertion order.
async fn insert_maps(db: &records_lib::Database, times: &[i32], map_amount: usize) -> Vec<u32> {
    let map_ids = (0..map_amount)
        .map(|_| test_env::get_map_id())
        .collect_vec();
    let record_amount = map_amount * times.len();
    let now = chrono::Utc::now().naive_utc().trunc_subsecs(0);

    players::Entity::insert_many((0..record_amount).map(|i| players::ActiveModel {
        id: Set((i + 1) as _),
        login: Set(format!("player_{i}_login")),
        name: Set(format!("player_{i}_name")),
        role: Set(0),
        ..Default::default()
    }))
    .exec(&db.sql_conn)
    .await
    .unwrap();

    maps::Entity::insert_many(
        map_ids
            .iter()
            .enumerate()
            .map(|(i, map_id)| maps::ActiveModel {
                id: Set(*map_id),
                game_id: Set(format!("map_uid_{i}")),
                name: Set(format!("map_name_{i}")),
                player_id: Set(1),
                ..Default::default()
            }),
    )
    .exec(&db.sql_conn)
    .await
    .unwrap();

    records::Entity::insert_many((0..record_amount).map(|i| records::ActiveModel {
        record_id: Set((i + 1) as _),
        map_id: Set(map_ids[i / times.len()]),
        record_player_id: Set((i + 1) as _),
        flags: Set(682),
        time: Set(times[i % times.len()]),
        respawn_count: Set(0),
        record_date: Set(now - Duration::from_secs(3600 * (i as u64 + 1))),
        ..Default::default()
    }))
    .exec(&db.sql_conn)
    .await
    .unwrap();

    map_ids
}

async fn map_ranks(
    db: &records_lib::Database,
    map_id: u32,
    filter: Option<RecordsFilter>,
) -> anyhow::Result<Vec<i32>> {
    let result = get_map_records_connection(
        &db.sql_conn,
        &db.redis_pool,
        map_id,
        Default::default(),
        Default::default(),
        Default::default(),
        filter,
    )
    .await?;

    Ok(result
        .edges
        .into_iter()
        .map(|edge| edge.node.inner.rank)
        .collect())
}

#[tokio::test]
async fn map_rank_filter_distinct_times() -> anyhow::Result<()> {
    setup();

    test_env::wrap(async |db| {
        let map_ids = insert_maps(&db, &[1000, 2000, 3000, 4000, 5000], 1).await;
        let map_id = map_ids[0];

        let cases: &[(Option<i32>, Option<i32>, &[i32])] = &[
            (None, None, &[1, 2, 3, 4, 5]),
            (None, Some(3), &[1, 2]),
            (Some(3), None, &[4, 5]),
            (Some(1), Some(5), &[2, 3, 4]),
            (None, Some(1), &[]),
            (None, Some(0), &[]),
            (Some(5), None, &[]),
            (Some(0), None, &[1, 2, 3, 4, 5]),
            (Some(-4), Some(100), &[1, 2, 3, 4, 5]),
            (Some(3), Some(3), &[]),
        ];

        for &(gt, lt, expected) in cases {
            let ranks = map_ranks(&db, map_id, rank_filter(gt, lt)).await?;
            assert_eq!(ranks, expected, "rank_gt = {gt:?}, rank_lt = {lt:?}");
        }

        anyhow::Ok(())
    })
    .await
}

/// Tied times share a rank, and the next rank skips accordingly: `[1, 2, 2, 4, 5]`.
#[tokio::test]
async fn map_rank_filter_tied_times() -> anyhow::Result<()> {
    setup();

    test_env::wrap(async |db| {
        let map_ids = insert_maps(&db, &[1000, 2000, 2000, 3000, 4000], 1).await;
        let map_id = map_ids[0];

        let cases: &[(Option<i32>, Option<i32>, &[i32])] = &[
            (None, None, &[1, 2, 2, 4, 5]),
            (None, Some(3), &[1, 2, 2]),
            (None, Some(2), &[1]),
            (Some(2), None, &[4, 5]),
            (Some(1), None, &[2, 2, 4, 5]),
            (Some(1), Some(4), &[2, 2]),
            (Some(2), Some(4), &[]),
        ];

        for &(gt, lt, expected) in cases {
            let ranks = map_ranks(&db, map_id, rank_filter(gt, lt)).await?;
            assert_eq!(ranks, expected, "rank_gt = {gt:?}, rank_lt = {lt:?}");
        }

        anyhow::Ok(())
    })
    .await
}

type Page = (Vec<(u32, i32)>, bool, bool, Vec<String>);

async fn queryroot_page(
    db: &records_lib::Database,
    params: ConnectionParameters<RecordDateCursor>,
    filter: Option<RecordsFilter>,
) -> anyhow::Result<Page> {
    let result = get_records_connection(
        &db.sql_conn,
        &db.redis_pool,
        params,
        Default::default(),
        None,
        filter,
    )
    .await?;

    Ok((
        result
            .edges
            .iter()
            .map(|edge| (edge.node.inner.record.record_id, edge.node.inner.rank))
            .collect(),
        result.has_previous_page,
        result.has_next_page,
        result.edges.into_iter().map(|edge| edge.cursor.0).collect(),
    ))
}

/// Across maps, the filter is applied while scanning, and pagination keeps working both ways.
#[tokio::test]
async fn queryroot_rank_filter_across_maps() -> anyhow::Result<()> {
    setup();

    test_env::wrap(async |db| {
        // 4 maps of 5 records each: record IDs 1, 6, 11 and 16 are first on their map, and
        // 5, 10, 15 and 20 are last.
        insert_maps(&db, &[1000, 2000, 3000, 4000, 5000], 4).await;

        let first = |first, after| ConnectionParameters {
            first: Some(first),
            after,
            last: None,
            before: None,
        };

        let (records, _, has_next, _) =
            queryroot_page(&db, first(100, None), rank_filter(None, Some(2))).await?;
        assert_eq!(records, [(1, 1), (6, 1), (11, 1), (16, 1)]);
        assert!(!has_next);

        let (records, _, _, _) =
            queryroot_page(&db, first(100, None), rank_filter(Some(3), Some(5))).await?;
        assert_eq!(records, [(4, 4), (9, 4), (14, 4), (19, 4)]);

        // Forward pagination, two by two.
        let (records, has_prev, has_next, cursors) =
            queryroot_page(&db, first(2, None), rank_filter(None, Some(2))).await?;
        assert_eq!(records, [(1, 1), (6, 1)]);
        assert!(!has_prev);
        assert!(has_next);

        let after = RecordDateCursor::decode_cursor(&cursors[1]).unwrap();
        let (records, has_prev, has_next, cursors) =
            queryroot_page(&db, first(2, Some(after)), rank_filter(None, Some(2))).await?;
        assert_eq!(records, [(11, 1), (16, 1)]);
        assert!(has_prev);
        assert!(!has_next);

        // And backward, from the last one.
        let before = RecordDateCursor::decode_cursor(&cursors[1]).unwrap();
        let (records, has_prev, has_next, _) = queryroot_page(
            &db,
            ConnectionParameters {
                first: None,
                after: None,
                last: Some(2),
                before: Some(before),
            },
            rank_filter(None, Some(2)),
        )
        .await?;
        assert_eq!(records, [(6, 1), (11, 1)]);
        assert!(has_prev);
        assert!(has_next);

        // Nothing ranks past the end of a leaderboard.
        let (records, _, has_next, _) =
            queryroot_page(&db, first(100, None), rank_filter(Some(5), None)).await?;
        assert!(records.is_empty());
        assert!(!has_next);

        anyhow::Ok(())
    })
    .await
}
