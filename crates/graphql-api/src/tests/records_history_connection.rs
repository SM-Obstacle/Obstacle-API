use std::time::Duration;

use async_graphql::{ID, connection};
use chrono::SubsecRound;
use entity::{maps, players, records};
use itertools::Itertools;
use sea_orm::{ActiveValue::Set, EntityTrait};

use crate::{
    config::InitError,
    cursors::ConnectionParameters,
    objects::{
        record::Record, root::get_records_history_connection, sort::UnorderedRecordSort,
        sort_order::SortOrder, sortable_fields::UnorderedRecordSortableField,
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

const PLAYER_ID: u32 = 1;
const OTHER_PLAYER_ID: u32 = 2;
const MAP_ID: u32 = 1;
const OTHER_MAP_ID: u32 = 2;

/// The amount of records of the player on the map.
const RECORD_AMOUNT: u32 = 30;
/// The records of IDs `PB_ID` and `PB_ID - 1` share the best time. `PB_ID` is the most recent
/// of both, so it's the PB, although it isn't the most recent record.
const PB_ID: u32 = 20;

fn player(id: u32) -> players::ActiveModel {
    players::ActiveModel {
        id: Set(id),
        login: Set(format!("player_{id}_login")),
        name: Set(format!("player_{id}_name")),
        role: Set(0),
        ..Default::default()
    }
}

fn map(id: u32) -> maps::ActiveModel {
    maps::ActiveModel {
        id: Set(id),
        game_id: Set(format!("map_{id}_uid")),
        name: Set(format!("map_{id}_name")),
        player_id: Set(PLAYER_ID),
        ..Default::default()
    }
}

/// Inserts the records, and returns the record IDs of the player on the map, from the oldest
/// to the most recent.
async fn insert_records(conn: &sea_orm::DbConn) -> anyhow::Result<Vec<u32>> {
    players::Entity::insert_many([player(PLAYER_ID), player(OTHER_PLAYER_ID)])
        .exec(conn)
        .await?;
    maps::Entity::insert_many([map(MAP_ID), map(OTHER_MAP_ID)])
        .exec(conn)
        .await?;

    let now = chrono::Utc::now().naive_utc().trunc_subsecs(0);
    let record = |record_id: u32, player_id, map_id, time, hours_ago: u32| records::ActiveModel {
        record_id: Set(record_id),
        record_player_id: Set(player_id),
        map_id: Set(map_id),
        time: Set(time),
        respawn_count: Set(0),
        flags: Set(682),
        record_date: Set(now - Duration::from_secs(3600 * hours_ago as u64)),
        ..Default::default()
    };

    // The higher the record ID, the more recent the record.
    let player_records = (1..=RECORD_AMOUNT).map(|id| {
        let time = if id == PB_ID || id == PB_ID - 1 {
            1000
        } else {
            2000 + id as i32
        };
        record(id, PLAYER_ID, MAP_ID, time, RECORD_AMOUNT + 1 - id)
    });

    // Records interleaved with the others, which must never show up.
    let other_records = (1..=5).flat_map(|i| {
        [
            record(1000 + i, OTHER_PLAYER_ID, MAP_ID, 500, i),
            record(2000 + i, PLAYER_ID, OTHER_MAP_ID, 500, i),
        ]
    });

    records::Entity::insert_many(player_records.chain(other_records))
        .exec(conn)
        .await?;

    Ok((1..=RECORD_AMOUNT).collect())
}

fn ids(connection: &connection::Connection<ID, Record>) -> Vec<u32> {
    connection
        .edges
        .iter()
        .map(|edge| edge.node.inner.record_id)
        .collect()
}

fn params(
    first: Option<usize>,
    after: Option<&ID>,
    last: Option<usize>,
    before: Option<&ID>,
) -> anyhow::Result<ConnectionParameters<crate::cursors::RecordDateCursor>> {
    use async_graphql::connection::CursorType as _;
    let decode = |id: Option<&ID>| {
        id.map(|id| crate::cursors::RecordDateCursor::decode_cursor(&id.0))
            .transpose()
    };
    Ok(ConnectionParameters {
        first,
        after: decode(after)?,
        last,
        before: decode(before)?,
    })
}

#[tokio::test]
async fn records_history_pages() -> anyhow::Result<()> {
    setup();

    test_env::wrap(async |db| {
        let oldest_first = insert_records(&db.sql_conn).await?;
        let most_recent_first = oldest_first.iter().rev().copied().collect_vec();

        // Default page: every record of the player on the map, the most recent first.
        let page = get_records_history_connection(
            &db.sql_conn,
            PLAYER_ID,
            MAP_ID,
            params(None, None, None, None)?,
            None,
        )
        .await?;
        assert_eq!(ids(&page), most_recent_first);
        assert!(!page.has_next_page);
        assert!(!page.has_previous_page);

        // Only one PB, which isn't the most recent record.
        let pbs = page
            .edges
            .iter()
            .filter(|edge| edge.node.is_pb)
            .map(|edge| edge.node.inner.record_id)
            .collect_vec();
        assert_eq!(pbs, [PB_ID]);

        // Forward pagination.
        let first_page = get_records_history_connection(
            &db.sql_conn,
            PLAYER_ID,
            MAP_ID,
            params(Some(12), None, None, None)?,
            None,
        )
        .await?;
        assert_eq!(ids(&first_page), most_recent_first[..12]);
        assert!(first_page.has_next_page);
        assert!(!first_page.has_previous_page);

        let second_page = get_records_history_connection(
            &db.sql_conn,
            PLAYER_ID,
            MAP_ID,
            params(Some(12), Some(&first_page.edges[11].cursor), None, None)?,
            None,
        )
        .await?;
        assert_eq!(ids(&second_page), most_recent_first[12..24]);
        assert!(second_page.has_next_page);
        assert!(second_page.has_previous_page);

        let third_page = get_records_history_connection(
            &db.sql_conn,
            PLAYER_ID,
            MAP_ID,
            params(Some(12), Some(&second_page.edges[11].cursor), None, None)?,
            None,
        )
        .await?;
        assert_eq!(ids(&third_page), most_recent_first[24..]);
        assert!(!third_page.has_next_page);
        assert!(third_page.has_previous_page);

        // Backward pagination, from the first record of the third page.
        let back_page = get_records_history_connection(
            &db.sql_conn,
            PLAYER_ID,
            MAP_ID,
            params(None, None, Some(12), Some(&third_page.edges[0].cursor))?,
            None,
        )
        .await?;
        assert_eq!(ids(&back_page), most_recent_first[12..24]);
        assert!(back_page.has_previous_page);
        assert!(back_page.has_next_page);

        // Same convention as the other records connections: `Descending` returns the oldest
        // records first.
        let reversed = get_records_history_connection(
            &db.sql_conn,
            PLAYER_ID,
            MAP_ID,
            params(Some(10), None, None, None)?,
            Some(UnorderedRecordSort {
                field: UnorderedRecordSortableField::Date,
                order: Some(SortOrder::Descending),
            }),
        )
        .await?;
        assert_eq!(ids(&reversed), oldest_first[..10]);
        assert!(reversed.has_next_page);

        // No record of the other player on the other map.
        let empty = get_records_history_connection(
            &db.sql_conn,
            OTHER_PLAYER_ID,
            OTHER_MAP_ID,
            params(None, None, None, None)?,
            None,
        )
        .await?;
        assert!(empty.edges.is_empty());
        assert!(!empty.has_next_page);

        anyhow::Ok(())
    })
    .await
}
