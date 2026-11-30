//! Tests for the history of the best time of maps and event edition maps.

use entity::{event, event_edition};
use records_lib::opt_event::OptEvent;
use sea_orm::{ConnectionTrait, EntityTrait as _};

use super::records_amount::{
    Record, date, insert_event, insert_event_records, insert_maps, insert_players, insert_records,
};
use crate::objects::{
    best_time_history::{BestTimeHistoryEntry, get_best_time_history},
    sort_order::SortOrder,
};

/// `(record_id, player_id, time, previous_time, hour, beaten_hour)`
type Entry = (u32, u32, i32, Option<i32>, u32, Option<u32>);

fn entries(history: Vec<BestTimeHistoryEntry>) -> Vec<Entry> {
    history
        .into_iter()
        .map(|entry| {
            (
                entry.record.record_id,
                entry.record.record_player_id,
                entry.record.time,
                entry.previous_time,
                hour_of(entry.record.record_date),
                entry.beaten_date.map(hour_of),
            )
        })
        .collect()
}

fn hour_of(record_date: chrono::NaiveDateTime) -> u32 {
    (0..24)
        .find(|hour| date(*hour) == record_date)
        .expect("record dates are built with the `date` function")
}

async fn history<C: ConnectionTrait + sea_orm::StreamTrait>(
    conn: &C,
    map_id: u32,
    event: OptEvent<'_>,
    order: Option<SortOrder>,
) -> anyhow::Result<Vec<Entry>> {
    Ok(entries(
        get_best_time_history(conn, map_id, event, order).await?,
    ))
}

async fn load_edition<C: ConnectionTrait>(
    conn: &C,
) -> anyhow::Result<(event::Model, event_edition::Model)> {
    let event = event::Entity::find_by_id(1u32)
        .one(conn)
        .await?
        .expect("event must exist");
    let edition = event_edition::Entity::find_by_id((1u32, 1u32))
        .one(conn)
        .await?
        .expect("edition must exist");
    Ok((event, edition))
}

/// Only the records beating every record made before them are part of the history, whatever
/// their ID or their player.
#[tokio::test]
async fn regular_map() -> anyhow::Result<()> {
    test_env::wrap(async |db| {
        let conn = &db.sql_conn;

        insert_players(conn, 3).await?;
        insert_maps(conn, &["map_uid", "other_map_uid", "empty_map_uid"]).await?;
        insert_records(
            conn,
            vec![
                // The IDs don't follow the dates: the history is based on the dates.
                Record::new(5, 1, 1, 150, 10),
                Record::new(1, 2, 1, 160, 11),
                // Player 1 improves their own best time
                Record::new(2, 1, 1, 140, 12),
                // Player 3 equalizes the best time: it doesn't become the R1
                Record::new(3, 3, 1, 140, 13),
                // Player 2 beats it
                Record::new(4, 2, 1, 120, 14),
                // A slower record of player 1 after that
                Record::new(6, 1, 1, 130, 15),
                // Player 3 beats it again
                Record::new(7, 3, 1, 110, 16),
                // A faster record on another map doesn't count
                Record::new(8, 1, 2, 50, 17),
            ],
        )
        .await?;

        let expected = vec![
            (5, 1, 150, None, 10, Some(12)),
            (2, 1, 140, Some(150), 12, Some(14)),
            (4, 2, 120, Some(140), 14, Some(16)),
            (7, 3, 110, Some(120), 16, None),
        ];

        assert_eq!(history(conn, 1, Default::default(), None).await?, expected);
        assert_eq!(
            history(conn, 1, Default::default(), Some(SortOrder::Ascending)).await?,
            expected
        );
        assert_eq!(
            history(conn, 1, Default::default(), Some(SortOrder::Descending)).await?,
            expected.into_iter().rev().collect::<Vec<_>>()
        );

        assert_eq!(
            history(conn, 2, Default::default(), None).await?,
            vec![(8, 1, 50, None, 17, None)]
        );

        // A map without any record
        assert_eq!(history(conn, 3, Default::default(), None).await?, vec![]);

        anyhow::Ok(())
    })
    .await
}

/// Records made at the same date are ordered by their ID.
#[tokio::test]
async fn same_date() -> anyhow::Result<()> {
    test_env::wrap(async |db| {
        let conn = &db.sql_conn;

        insert_players(conn, 2).await?;
        insert_maps(conn, &["map_uid"]).await?;
        insert_records(
            conn,
            vec![Record::new(2, 2, 1, 100, 10), Record::new(1, 1, 1, 120, 10)],
        )
        .await?;

        assert_eq!(
            history(conn, 1, Default::default(), None).await?,
            vec![
                (1, 1, 120, None, 10, Some(10)),
                (2, 2, 100, Some(120), 10, None)
            ]
        );

        anyhow::Ok(())
    })
    .await
}

/// A map registered to an event without an original map: the event history only contains the
/// records saved in the edition, while the regular history contains all of them.
#[tokio::test]
async fn event_map_without_original_map() -> anyhow::Result<()> {
    test_env::wrap(async |db| {
        let conn = &db.sql_conn;

        insert_players(conn, 3).await?;
        insert_maps(conn, &["map_uid"]).await?;
        insert_event(conn, true, true, &[(1, None)]).await?;
        insert_records(
            conn,
            vec![
                // Player 3 finished the map before it was in the event
                Record::new(1, 3, 1, 90, 9),
                Record::new(2, 1, 1, 150, 11),
                Record::new(3, 2, 1, 130, 12),
                Record::new(4, 1, 1, 100, 13),
            ],
        )
        .await?;
        insert_event_records(conn, &[2, 3, 4]).await?;

        let (event, edition) = load_edition(conn).await?;

        assert_eq!(
            history(conn, 1, Default::default(), None).await?,
            vec![(1, 3, 90, None, 9, None)]
        );
        assert_eq!(
            history(conn, 1, OptEvent::new(&event, &edition), None).await?,
            vec![
                (2, 1, 150, None, 11, Some(12)),
                (3, 2, 130, Some(150), 12, Some(13)),
                (4, 1, 100, Some(130), 13, None),
            ]
        );

        anyhow::Ok(())
    })
    .await
}

/// An event map with an original map, like Benchmark 2: the event records are copied to the
/// original map, so the event map itself has no regular history.
#[tokio::test]
async fn event_map_with_original_map() -> anyhow::Result<()> {
    test_env::wrap(async |db| {
        let conn = &db.sql_conn;

        insert_players(conn, 3).await?;
        // Map 1 is the original map, map 2 is the event map
        insert_maps(conn, &["X", "X_benchmark"]).await?;
        insert_event(conn, false, false, &[(2, Some(1))]).await?;
        insert_records(
            conn,
            vec![
                Record::new(1, 1, 1, 150, 9),
                Record::new(2, 1, 2, 140, 11),
                Record::new(3, 1, 1, 140, 11).copied_from(2),
                Record::new(4, 2, 2, 130, 12),
                Record::new(5, 2, 1, 130, 12).copied_from(4),
                Record::new(6, 3, 1, 120, 13),
            ],
        )
        .await?;
        insert_event_records(conn, &[2, 4]).await?;

        let (event, edition) = load_edition(conn).await?;

        assert_eq!(
            history(conn, 1, Default::default(), None).await?,
            vec![
                (1, 1, 150, None, 9, Some(11)),
                (3, 1, 140, Some(150), 11, Some(12)),
                (5, 2, 130, Some(140), 12, Some(13)),
                (6, 3, 120, Some(130), 13, None),
            ]
        );
        assert_eq!(history(conn, 2, Default::default(), None).await?, vec![]);
        assert_eq!(
            history(conn, 2, OptEvent::new(&event, &edition), None).await?,
            vec![
                (2, 1, 140, None, 11, Some(12)),
                (4, 2, 130, Some(140), 12, None),
            ]
        );
        // The original map isn't in the event
        assert_eq!(
            history(conn, 1, OptEvent::new(&event, &edition), None).await?,
            vec![]
        );

        anyhow::Ok(())
    })
    .await
}
