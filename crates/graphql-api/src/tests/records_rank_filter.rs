//! Tests of the `rankGt` and `rankLt` filters of the records connections.
//!
//! On a single map, they are turned into time bounds read off the Redis leaderboard. Across
//! maps, for the records of a player, records are filtered by rank while being scanned. Both
//! must agree with the rank each record is reported with. The root records connection, which
//! would scan every record, rejects them.
//!
//! The scan tests run on records of many players, to have many records across maps to scan.

use std::time::Duration;

use async_graphql::connection::CursorType as _;
use chrono::SubsecRound;
use entity::{global_records, maps, players, records};
use itertools::Itertools;
use sea_orm::{ActiveValue::Set, EntityTrait};

use crate::{
    config::InitError,
    cursors::{ConnectionParameters, RecordDateCursor},
    objects::{
        map::get_map_records_connection,
        player::get_player_records_connection,
        records_filter::RecordsFilter,
        root::{RankScanLimits, get_records_connection, get_records_connection_impl},
        sort::UnorderedRecordSort,
        sort_order::SortOrder,
        sortable_fields::UnorderedRecordSortableField,
    },
    utils::records_filter::apply_filter,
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

async fn across_maps_page(
    db: &records_lib::Database,
    params: ConnectionParameters<RecordDateCursor>,
    filter: Option<RecordsFilter>,
) -> anyhow::Result<Page> {
    let result = get_records_connection_impl(
        &db.sql_conn,
        &db.redis_pool,
        params,
        Default::default(),
        None,
        apply_filter(global_records::Entity::find(), filter.as_ref()),
        filter.as_ref(),
        RankScanLimits::DEFAULT,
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
async fn scan_rank_filter_across_maps() -> anyhow::Result<()> {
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
            across_maps_page(&db, first(100, None), rank_filter(None, Some(2))).await?;
        assert_eq!(records, [(1, 1), (6, 1), (11, 1), (16, 1)]);
        assert!(!has_next);

        let (records, _, _, _) =
            across_maps_page(&db, first(100, None), rank_filter(Some(3), Some(5))).await?;
        assert_eq!(records, [(4, 4), (9, 4), (14, 4), (19, 4)]);

        // Forward pagination, two by two.
        let (records, has_prev, has_next, cursors) =
            across_maps_page(&db, first(2, None), rank_filter(None, Some(2))).await?;
        assert_eq!(records, [(1, 1), (6, 1)]);
        assert!(!has_prev);
        assert!(has_next);

        let after = RecordDateCursor::decode_cursor(&cursors[1]).unwrap();
        let (records, has_prev, has_next, cursors) =
            across_maps_page(&db, first(2, Some(after)), rank_filter(None, Some(2))).await?;
        assert_eq!(records, [(11, 1), (16, 1)]);
        assert!(has_prev);
        assert!(!has_next);

        // And backward, from the last one.
        let before = RecordDateCursor::decode_cursor(&cursors[1]).unwrap();
        let (records, has_prev, has_next, _) = across_maps_page(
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
            across_maps_page(&db, first(100, None), rank_filter(Some(5), None)).await?;
        assert!(records.is_empty());
        assert!(!has_next);

        anyhow::Ok(())
    })
    .await
}

/// A page of a rank-filtered connection, as a client sees it.
#[derive(Debug, Clone, PartialEq)]
struct ScanPage {
    record_ids: Vec<u32>,
    has_previous_page: bool,
    has_next_page: bool,
    start_cursor: Option<String>,
    end_cursor: Option<String>,
}

/// Fetches a page of the records connection through the rank-filtered scan, with the provided
/// scan limits.
async fn scan_page(
    db: &records_lib::Database,
    params: ConnectionParameters<RecordDateCursor>,
    filter: &RecordsFilter,
    sort: Option<UnorderedRecordSort>,
    limits: RankScanLimits,
) -> anyhow::Result<ScanPage> {
    let result = get_records_connection_impl(
        &db.sql_conn,
        &db.redis_pool,
        params,
        Default::default(),
        sort,
        apply_filter(global_records::Entity::find(), Some(filter)),
        Some(filter),
        limits,
    )
    .await?;

    Ok(ScanPage {
        record_ids: result
            .edges
            .iter()
            .map(|edge| edge.node.inner.record.record_id)
            .collect(),
        has_previous_page: result.has_previous_page,
        has_next_page: result.has_next_page,
        start_cursor: result.edges.first().map(|edge| edge.cursor.0.clone()),
        end_cursor: result.edges.last().map(|edge| edge.cursor.0.clone()),
    })
}

fn forward(page_size: usize, after: Option<&str>) -> ConnectionParameters<RecordDateCursor> {
    ConnectionParameters {
        first: Some(page_size),
        after: after.map(|c| RecordDateCursor::decode_cursor(c).unwrap()),
        last: None,
        before: None,
    }
}

fn backward(page_size: usize, before: &str) -> ConnectionParameters<RecordDateCursor> {
    ConnectionParameters {
        first: None,
        after: None,
        last: Some(page_size),
        before: Some(RecordDateCursor::decode_cursor(before).unwrap()),
    }
}

/// Walks the whole connection forward, then checks that it reads the same both ways.
///
/// * The forward pages list every expected record exactly once, in order.
/// * Going back from a page (`before` its start cursor) returns exactly the previous page.
/// * Going forward again from that page (`after` its end cursor) returns the page we came
///   from.
///
/// This must hold whether the scan fills the pages or stops at its limit, leaving them partly
/// filled.
async fn check_pagination_round_trips(
    db: &records_lib::Database,
    filter: &RecordsFilter,
    sort: Option<UnorderedRecordSort>,
    page_size: usize,
    limits: RankScanLimits,
    expected: &[u32],
) -> anyhow::Result<()> {
    let ctx = format!("page size {page_size}, sort {sort:?}, {limits:?}");

    let mut pages = Vec::<ScanPage>::new();
    loop {
        let after = pages.last().map(|page| {
            page.end_cursor
                .as_deref()
                .unwrap_or_else(|| panic!("{ctx}: a page with a next page has no end cursor"))
        });
        let page = scan_page(db, forward(page_size, after), filter, sort, limits).await?;
        assert!(
            page.record_ids.len() <= page_size,
            "{ctx}: page {} is too long",
            pages.len()
        );
        assert_eq!(
            page.has_previous_page,
            !pages.is_empty(),
            "{ctx}: hasPreviousPage of forward page {}",
            pages.len()
        );
        let has_next = page.has_next_page;
        pages.push(page);
        if !has_next {
            break;
        }
        assert!(
            pages.len() <= expected.len() + 1,
            "{ctx}: pagination never ends"
        );
    }

    let walked = pages
        .iter()
        .flat_map(|page| page.record_ids.iter().copied())
        .collect_vec();
    assert_eq!(walked, expected, "{ctx}: forward walk");
    // A scan stopping at its limit cannot tell whether the records it did not read match, so
    // the page after it may be empty, but only at the end, where the scan then runs out.
    if pages.last().is_some_and(|page| page.record_ids.is_empty()) {
        pages.pop();
    }
    assert!(
        pages.iter().all(|page| !page.record_ids.is_empty()),
        "{ctx}: forward walk returned an empty page: {pages:#?}"
    );

    for (i, pair) in pages.windows(2).enumerate() {
        let [previous, next] = pair else {
            unreachable!()
        };

        let back = scan_page(
            db,
            backward(page_size, next.start_cursor.as_deref().unwrap()),
            filter,
            sort,
            limits,
        )
        .await?;
        assert_eq!(
            back.record_ids,
            previous.record_ids,
            "{ctx}: going back from page {} must return page {i}",
            i + 1
        );
        assert_eq!(
            back.has_previous_page,
            i > 0,
            "{ctx}: hasPreviousPage going back to page {i}"
        );
        assert!(
            back.has_next_page,
            "{ctx}: hasNextPage going back to page {i}"
        );

        let again = scan_page(
            db,
            forward(page_size, back.end_cursor.as_deref()),
            filter,
            sort,
            limits,
        )
        .await?;
        assert_eq!(
            again.record_ids,
            next.record_ids,
            "{ctx}: going forward again from page {i} must return page {}",
            i + 1
        );
    }

    anyhow::Ok(())
}

/// Scan limits small enough for a page to stop before it is full, with a few dozen records.
const TIGHT_SCAN_LIMITS: RankScanLimits = RankScanLimits {
    first_batch_factor: 1,
    max_batch_size: 4,
    max_scanned: 12,
};

/// Regression test: with `rankGt` matching few records, a page stopped at the scan limit with
/// fewer records than asked for. Going back from the next page then scanned from that page's
/// first record instead of where the previous scan stopped, so it returned a different, shorter
/// page, the missing records being pushed to yet another previous page.
#[tokio::test]
async fn scan_rank_filter_pagination_round_trips() -> anyhow::Result<()> {
    setup();

    test_env::wrap(async |db| {
        // 16 maps of 5 records, listed in record ID order by date descending (the default).
        insert_maps(&db, &[1000, 2000, 3000, 4000, 5000], 16).await;
        let all_ids = (1..=80).collect_vec();

        let desc = None;
        let asc = Some(UnorderedRecordSort {
            field: UnorderedRecordSortableField::Date,
            order: Some(SortOrder::Descending),
        });

        // Only the last record of each map: one match every 5 scanned records.
        let last_on_map = rank_filter(Some(4), None).unwrap();
        let last_ids = all_ids
            .iter()
            .copied()
            .filter(|id| id % 5 == 0)
            .collect_vec();
        // The first 3 of each map: 3 matches, then a gap of 2.
        let podium = rank_filter(None, Some(4)).unwrap();
        let podium_ids = all_ids
            .iter()
            .copied()
            .filter(|id| (id - 1) % 5 < 3)
            .collect_vec();

        for (filter, expected) in [(&last_on_map, &last_ids), (&podium, &podium_ids)] {
            let reversed = expected.iter().rev().copied().collect_vec();
            for (sort, expected) in [(desc, expected), (asc, &reversed)] {
                for page_size in [2, 7] {
                    for limits in [TIGHT_SCAN_LIMITS, RankScanLimits::DEFAULT] {
                        check_pagination_round_trips(
                            &db, filter, sort, page_size, limits, expected,
                        )
                        .await?;
                    }
                }
            }
        }

        anyhow::Ok(())
    })
    .await
}

/// When the scan stops at its limit right at the end of the records, there is nothing left to
/// read, so the page must not announce a next one.
#[tokio::test]
async fn scan_rank_filter_scan_limit_at_the_end() -> anyhow::Result<()> {
    setup();

    test_env::wrap(async |db| {
        // 12 records, as many as the scan reads at most: the scan reads them all.
        insert_maps(&db, &[1000, 2000, 3000, 4000], 3).await;
        let filter = rank_filter(Some(3), None).unwrap();

        let page = scan_page(&db, forward(10, None), &filter, None, TIGHT_SCAN_LIMITS).await?;
        assert_eq!(page.record_ids, [4, 8, 12]);
        assert!(!page.has_previous_page);
        assert!(!page.has_next_page);

        let back = scan_page(
            &db,
            backward(10, page.end_cursor.as_deref().unwrap()),
            &filter,
            None,
            TIGHT_SCAN_LIMITS,
        )
        .await?;
        assert_eq!(back.record_ids, [4, 8]);
        assert!(!back.has_previous_page);
        assert!(back.has_next_page);

        anyhow::Ok(())
    })
    .await
}

/// The scenario reported on the PR: a page stops at the scan limit with fewer records than
/// asked for, and going back from the next page must return that same page.
#[tokio::test]
async fn scan_rank_filter_back_from_partial_page() -> anyhow::Result<()> {
    setup();

    test_env::wrap(async |db| {
        // 24 records on a single map, listed in record ID order. Records 1, 2, 11, 12 and 21
        // have the 5 slowest times, so they rank above 19.
        let slowest = [1, 2, 11, 12, 21];
        let times = (1..=24)
            .map(|id| {
                if slowest.contains(&id) {
                    100_000 + id
                } else {
                    id
                }
            })
            .collect_vec();
        insert_maps(&db, &times, 1).await;
        let filter = rank_filter(Some(19), None).unwrap();

        // The scan stops after 12 records: 4 of them match, fewer than the 10 asked for.
        let page_1 = scan_page(&db, forward(10, None), &filter, None, TIGHT_SCAN_LIMITS).await?;
        assert_eq!(page_1.record_ids, [1, 2, 11, 12]);
        assert!(!page_1.has_previous_page);
        assert!(page_1.has_next_page);

        let page_2 = scan_page(
            &db,
            forward(10, page_1.end_cursor.as_deref()),
            &filter,
            None,
            TIGHT_SCAN_LIMITS,
        )
        .await?;
        assert_eq!(page_2.record_ids, [21]);
        assert!(page_2.has_previous_page);
        assert!(!page_2.has_next_page);

        // Going back must return the whole first page, not only the records within 12 of 21
        // ([11, 12]), with 1 and 2 pushed to yet another previous page.
        let back = scan_page(
            &db,
            backward(10, page_2.start_cursor.as_deref().unwrap()),
            &filter,
            None,
            TIGHT_SCAN_LIMITS,
        )
        .await?;
        assert_eq!(back.record_ids, page_1.record_ids);
        assert!(!back.has_previous_page);
        assert!(back.has_next_page);

        // And forward again from there returns the second page.
        let again = scan_page(
            &db,
            forward(10, back.end_cursor.as_deref()),
            &filter,
            None,
            TIGHT_SCAN_LIMITS,
        )
        .await?;
        assert_eq!(again, page_2);

        anyhow::Ok(())
    })
    .await
}

/// Without a player or a map to narrow it, a rank filter would scan every record, so the root
/// records connection rejects it.
#[tokio::test]
async fn queryroot_rejects_rank_filter() -> anyhow::Result<()> {
    setup();

    test_env::wrap(async |db| {
        insert_maps(&db, &[1000, 2000, 3000], 2).await;

        for (gt, lt) in [(Some(1), None), (None, Some(3)), (Some(1), Some(3))] {
            let result = get_records_connection(
                &db.sql_conn,
                &db.redis_pool,
                Default::default(),
                Default::default(),
                None,
                rank_filter(gt, lt),
            )
            .await;
            assert!(
                result.is_err(),
                "rank_gt = {gt:?}, rank_lt = {lt:?} must be rejected"
            );
        }

        // The other filters still work.
        let result = get_records_connection(
            &db.sql_conn,
            &db.redis_pool,
            Default::default(),
            Default::default(),
            None,
            Some(RecordsFilter {
                time_lt: Some(2000),
                ..Default::default()
            }),
        )
        .await?;
        let ids = result
            .edges
            .iter()
            .map(|edge| edge.node.inner.record.record_id)
            .collect_vec();
        assert_eq!(ids, [1, 4]);

        anyhow::Ok(())
    })
    .await
}

/// The records of a player span many maps, and are filtered by the rank on each of them.
#[tokio::test]
async fn player_rank_filter_across_maps() -> anyhow::Result<()> {
    setup();

    test_env::wrap(async |db| {
        // 3 players on 4 maps. On map `m`, the player `m % 3 + 1` is first, and the others
        // follow in order: player 1 ranks 1, 3, 2, 1 on the maps 0 to 3.
        let map_ids = (0..4).map(|_| test_env::get_map_id()).collect_vec();
        let now = chrono::Utc::now().naive_utc().trunc_subsecs(0);

        players::Entity::insert_many((1..=3).map(|id| players::ActiveModel {
            id: Set(id),
            login: Set(format!("player_{id}_login")),
            name: Set(format!("player_{id}_name")),
            role: Set(0),
            ..Default::default()
        }))
        .exec(&db.sql_conn)
        .await?;

        maps::Entity::insert_many(map_ids.iter().enumerate().map(|(i, map_id)| {
            maps::ActiveModel {
                id: Set(*map_id),
                game_id: Set(format!("map_uid_{i}")),
                name: Set(format!("map_name_{i}")),
                player_id: Set(1),
                ..Default::default()
            }
        }))
        .exec(&db.sql_conn)
        .await?;

        let rows = map_ids
            .iter()
            .enumerate()
            .flat_map(|(m, map_id)| {
                (0..3u32).map(move |position| {
                    let player_id = (m as u32 + position) % 3 + 1;
                    (*map_id, m, player_id, position)
                })
            })
            .collect_vec();
        records::Entity::insert_many(rows.iter().enumerate().map(
            |(i, &(map_id, m, player_id, position))| records::ActiveModel {
                record_id: Set(i as u32 + 1),
                map_id: Set(map_id),
                record_player_id: Set(player_id),
                flags: Set(682),
                time: Set(1000 * (position as i32 + 1)),
                respawn_count: Set(0),
                // Player 1's records are listed by map, by date descending.
                record_date: Set(now - Duration::from_secs(3600 * (m as u64 + 1))),
                ..Default::default()
            },
        ))
        .exec(&db.sql_conn)
        .await?;

        let ranks_of_player_1 = async |filter| {
            let result = get_player_records_connection(
                &db.sql_conn,
                &db.redis_pool,
                1,
                Default::default(),
                Default::default(),
                None,
                filter,
            )
            .await?;
            anyhow::Ok(
                result
                    .edges
                    .into_iter()
                    .map(|edge| {
                        let ranked = edge.node.inner;
                        (ranked.record.map_id, ranked.rank)
                    })
                    .collect_vec(),
            )
        };

        let [m0, m1, m2, m3] = map_ids[..] else {
            unreachable!()
        };
        assert_eq!(
            ranks_of_player_1(None).await?,
            [(m0, 1), (m1, 3), (m2, 2), (m3, 1)]
        );
        assert_eq!(
            ranks_of_player_1(rank_filter(None, Some(2))).await?,
            [(m0, 1), (m3, 1)]
        );
        assert_eq!(
            ranks_of_player_1(rank_filter(Some(1), None)).await?,
            [(m1, 3), (m2, 2)]
        );
        assert_eq!(
            ranks_of_player_1(rank_filter(Some(1), Some(3))).await?,
            [(m2, 2)]
        );

        anyhow::Ok(())
    })
    .await
}
