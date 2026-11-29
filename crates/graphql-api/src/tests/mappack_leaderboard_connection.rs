//! Tests of `Mappack.leaderboardConnection`.
//!
//! The leaderboard is read from the latest snapshot of the mappack, ordered by rank, with ties
//! broken by player ID.

use async_graphql::{connection::CursorType as _, dataloader::DataLoader};
use entity::{
    mappack_periodic_ranking, mappack_player_periodic_ranking, mappack_ranking_period, mappacks,
    players,
};
use itertools::Itertools as _;
use sea_orm::{ActiveValue::Set, EntityTrait as _};

use crate::{
    config::InitError,
    cursors::{ConnectionParameters, RankCursor},
    loaders::player::PlayerLoader,
    objects::mappack::Mappack,
};

fn setup() {
    match crate::init_config() {
        Ok(_) | Err(InitError::ConfigAlreadySet) => (),
        Err(InitError::Config(e)) => {
            panic!("error during test setup: {e}");
        }
    }
}

const MAPPACK_ID: &str = "4242";

/// Ranks of the players in the latest snapshot, player `i + 1` having `RANKS[i]`.
///
/// Players are inserted in an order that differs from the expected one, and some ranks are
/// tied, so the test checks the `(rank, player_id)` ordering rather than the insertion order.
const RANKS: [u32; 9] = [5, 1, 2, 9, 2, 5, 7, 5, 8];

/// The player IDs in the expected leaderboard order.
fn expected_order() -> Vec<u32> {
    (1..=RANKS.len() as u32)
        .sorted_by_key(|&id| (RANKS[id as usize - 1], id))
        .collect()
}

async fn insert_leaderboard(db: &records_lib::Database) -> anyhow::Result<()> {
    players::Entity::insert_many((1..=RANKS.len() as u32 + 1).map(|id| players::ActiveModel {
        id: Set(id),
        login: Set(format!("player_{id}_login")),
        name: Set(format!("player_{id}_name")),
        role: Set(0),
        ..Default::default()
    }))
    .exec(&db.sql_conn)
    .await?;

    mappacks::Entity::insert(mappacks::ActiveModel {
        id: Set(MAPPACK_ID.to_owned()),
        ..Default::default()
    })
    .exec(&db.sql_conn)
    .await?;

    let now = chrono::Utc::now().naive_utc();
    mappack_ranking_period::Entity::insert_many([1, 2].map(|period_id| {
        mappack_ranking_period::ActiveModel {
            period_id: Set(period_id),
            period_date: Set(now),
        }
    }))
    .exec(&db.sql_conn)
    .await?;

    mappack_periodic_ranking::Entity::insert_many([1, 2].map(|period_id| {
        mappack_periodic_ranking::ActiveModel {
            period_id: Set(period_id),
            mappack_id: Set(MAPPACK_ID.to_owned()),
            event_id: Set(None),
            edition_id: Set(None),
            maps_count: Set(3),
        }
    }))
    .exec(&db.sql_conn)
    .await?;

    let score = |period_id, player_id, rank| mappack_player_periodic_ranking::ActiveModel {
        period_id: Set(period_id),
        mappack_id: Set(MAPPACK_ID.to_owned()),
        player_id: Set(player_id),
        rank: Set(rank),
        rank_average: Set(rank as f64 + 0.5),
        maps_finished: Set(3),
        worst_rank: Set(rank + 1),
    };

    // An older snapshot, with a player absent from the latest one, which must be ignored.
    let old = (1..=RANKS.len() as u32 + 1).map(|id| score(1, id, id));
    let latest = RANKS
        .iter()
        .enumerate()
        .map(|(i, &rank)| score(2, i as u32 + 1, rank));

    mappack_player_periodic_ranking::Entity::insert_many(old.chain(latest))
        .exec(&db.sql_conn)
        .await?;

    Ok(())
}

struct Page {
    player_ids: Vec<u32>,
    cursors: Vec<String>,
    has_previous_page: bool,
    has_next_page: bool,
}

async fn fetch(
    db: &records_lib::Database,
    params: ConnectionParameters<RankCursor>,
) -> anyhow::Result<Page> {
    let loader = DataLoader::new(PlayerLoader(db.sql_conn.clone()), tokio::spawn);
    let mappack = Mappack::from(MAPPACK_ID.to_owned());
    let connection = mappack
        .get_leaderboard_connection(&db.sql_conn, &loader, params)
        .await?;

    for edge in &connection.edges {
        let score = edge.node.score.as_ref().expect("the score should be cached");
        assert_eq!(score.period_id, 2, "only the latest snapshot should be read");
        assert_eq!(score.rank, RANKS[score.player_id as usize - 1]);
        assert_eq!(edge.node.inner.inner.id, score.player_id);
        assert_eq!(
            edge.cursor.0,
            RankCursor {
                rank: score.rank,
                data: score.player_id,
            }
            .encode_cursor()
        );
    }

    Ok(Page {
        player_ids: connection
            .edges
            .iter()
            .map(|edge| edge.node.inner.inner.id)
            .collect(),
        cursors: connection.edges.into_iter().map(|e| e.cursor.0).collect(),
        has_previous_page: connection.has_previous_page,
        has_next_page: connection.has_next_page,
    })
}

fn cursor(s: &str) -> RankCursor {
    RankCursor::decode_cursor(s).expect("cursor should be valid")
}

#[tokio::test]
async fn whole_leaderboard() -> anyhow::Result<()> {
    setup();
    test_env::wrap(async |db| {
        insert_leaderboard(&db).await?;

        let page = fetch(&db, Default::default()).await?;
        assert_eq!(page.player_ids, expected_order());
        assert!(!page.has_previous_page);
        assert!(!page.has_next_page);

        anyhow::Ok(())
    })
    .await
}

#[tokio::test]
async fn forward_pages() -> anyhow::Result<()> {
    setup();
    test_env::wrap(async |db| {
        insert_leaderboard(&db).await?;
        let expected = expected_order();

        let mut seen: Vec<u32> = Vec::new();
        let mut after = None;
        loop {
            let page = fetch(
                &db,
                ConnectionParameters {
                    after: after.take(),
                    first: Some(2),
                    ..Default::default()
                },
            )
            .await?;
            assert_eq!(page.has_previous_page, !seen.is_empty());
            seen.extend(&page.player_ids);
            assert_eq!(page.has_next_page, seen.len() < expected.len());
            if !page.has_next_page {
                break;
            }
            after = Some(cursor(page.cursors.last().unwrap()));
        }
        assert_eq!(seen, expected);

        anyhow::Ok(())
    })
    .await
}

#[tokio::test]
async fn backward_pages() -> anyhow::Result<()> {
    setup();
    test_env::wrap(async |db| {
        insert_leaderboard(&db).await?;
        let expected = expected_order();

        // Starts from the last player, then walks back to the top.
        let all = fetch(&db, Default::default()).await?;
        let mut before = Some(cursor(all.cursors.last().unwrap()));
        let mut seen = vec![*expected.last().unwrap()];
        while let Some(b) = before.take() {
            let page = fetch(
                &db,
                ConnectionParameters {
                    before: Some(b),
                    last: Some(3),
                    ..Default::default()
                },
            )
            .await?;
            assert!(page.has_next_page);
            seen.splice(0..0, page.player_ids.iter().copied());
            assert_eq!(page.has_previous_page, seen.len() < expected.len());
            if page.has_previous_page {
                before = Some(cursor(page.cursors.first().unwrap()));
            }
        }
        assert_eq!(seen, expected);

        anyhow::Ok(())
    })
    .await
}

#[tokio::test]
async fn no_snapshot() -> anyhow::Result<()> {
    setup();
    test_env::wrap(async |db| {
        let page = fetch(&db, Default::default()).await?;
        assert!(page.player_ids.is_empty());
        assert!(!page.has_previous_page);
        assert!(!page.has_next_page);

        anyhow::Ok(())
    })
    .await
}
