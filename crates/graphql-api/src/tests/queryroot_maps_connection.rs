use async_graphql::connection::CursorType;
use deadpool_redis::redis::{self, ToSingleRedisArg};
use entity::{map_ranking_score, maps, players};
use mkenv::Layer as _;
use rand::RngExt;
use records_lib::RedisConnection;
use sea_orm::{ActiveValue::Set, EntityTrait};

use crate::{
    config::InitError,
    cursors::{ConnectionParameters, F64Cursor},
    objects::{
        root::{PlayerMapRankingCursor, get_maps_connection},
        sort::PlayerMapRankingSort,
        sort_order::SortOrder,
        sortable_fields::PlayerMapRankingSortableField,
    },
    utils::connection_input::ConnectionInputBuilder,
};

fn setup() {
    match crate::init_config() {
        Ok(_) | Err(InitError::ConfigAlreadySet) => (),
        Err(InitError::Config(e)) => {
            panic!("error during test setup: {e}");
        }
    }
}

#[derive(Debug)]
struct Map {
    cursor: String,
    rank: i32,
    id: u32,
    uid: String,
    name: String,
    score: f64,
}

impl PartialEq for Map {
    fn eq(&self, other: &Self) -> bool {
        const ALLOWED_ERROR: f64 = 0.05;
        self.cursor == other.cursor
            && self.rank == other.rank
            && self.id == other.id
            && self.uid == other.uid
            && self.name == other.name
            && (self.score - other.score).abs() < ALLOWED_ERROR
    }
}

fn gen_map_ranking_key() -> String {
    "__test_map_ranking_"
        .chars()
        .chain(
            rand::rng()
                .sample_iter(rand::distr::Alphabetic)
                .take(20)
                .map(char::from),
        )
        .collect()
}

async fn fill_redis_lb<I, M, S>(
    redis_conn: &mut RedisConnection,
    key: impl ToSingleRedisArg,
    iter: I,
) -> anyhow::Result<()>
where
    I: IntoIterator<Item = (M, S)>,
    M: ToSingleRedisArg,
    S: ToSingleRedisArg,
{
    let mut pipe = redis::pipe();
    pipe.atomic();
    pipe.del(&key);
    for (member, score) in iter {
        pipe.zadd(&key, member, score);
    }
    pipe.exec_async(redis_conn).await?;
    Ok(())
}

#[tokio::test]
async fn default_page() -> anyhow::Result<()> {
    setup();

    let default_limit = crate::config().cursor_default_limit.get();
    let map_amount = default_limit * 2;

    let author = players::ActiveModel {
        id: Set(1),
        login: Set("boogalogin".to_owned()),
        name: Set("booganame".to_owned()),
        role: Set(0),
        ..Default::default()
    };

    let maps = (0..map_amount).map(|i| maps::ActiveModel {
        id: Set((i + 1) as _),
        game_id: Set(format!("map_{i}_uid")),
        name: Set(format!("map_{i}_name")),
        player_id: Set(1),
        ..Default::default()
    });

    let map_scores = (0..map_amount)
        .map(|i| map_ranking_score::ActiveModel {
            is_global: Set(false),
            map_id: Set((i + 1) as _),
            score: Set((map_amount - i) as _),
        })
        // The global scores, which must be ignored
        .chain((0..map_amount).map(|i| map_ranking_score::ActiveModel {
            is_global: Set(true),
            map_id: Set((i + 1) as _),
            score: Set(f64::MAX),
        }));

    let source = gen_map_ranking_key();

    test_env::wrap(async |db| {
        players::Entity::insert(author).exec(&db.sql_conn).await?;
        maps::Entity::insert_many(maps).exec(&db.sql_conn).await?;
        map_ranking_score::Entity::insert_many(map_scores)
            .exec(&db.sql_conn)
            .await?;

        let mut redis_conn = db.redis_pool.get().await?;
        fill_redis_lb(
            &mut redis_conn,
            &source,
            (1..=map_amount).zip((0..map_amount).rev()),
        )
        .await?;

        let result = get_maps_connection(
            &db.sql_conn,
            &mut redis_conn,
            ConnectionInputBuilder::default().build(source),
        )
        .await?;

        itertools::assert_equal(
            result.edges.into_iter().map(|edge| Map {
                cursor: edge.cursor.0,
                rank: edge.node.rank,
                id: edge.node.map.inner.id,
                uid: edge.node.map.inner.game_id,
                name: edge.node.map.inner.name,
                score: edge.node.score,
            }),
            (0..default_limit).map(|i| Map {
                cursor: F64Cursor {
                    score: (map_amount - i) as _,
                    data: (i + 1),
                }
                .encode_cursor(),
                id: (i + 1) as _,
                uid: format!("map_{i}_uid"),
                name: format!("map_{i}_name"),
                rank: (i + 1) as _,
                score: (map_amount - i) as _,
            }),
        );

        anyhow::Ok(())
    })
    .await
}

struct FirstXAfterYParams {
    map_amount: usize,
    first: Option<usize>,
    after_idx: usize,
}

#[tracing::instrument(
    skip(params),
    fields(
        map_amount = params.map_amount,
        first = params.first,
        after_idx = params.after_idx,
    )
)]
async fn test_first_x_after_y(
    params: FirstXAfterYParams,
    has_next_page: bool,
    expected_len: usize,
) -> anyhow::Result<()> {
    let limit = params
        .first
        .unwrap_or_else(|| crate::config().cursor_default_limit.get());

    let computed_has_next_page = params.after_idx + 1 + limit < params.map_amount;
    if has_next_page != computed_has_next_page {
        tracing::warn!(
            computed_has_next_page = computed_has_next_page,
            "wrong has_next_page",
        );
    }
    let computed_expected_len = limit.min(
        params
            .map_amount
            .saturating_sub(params.after_idx)
            .saturating_sub(1),
    );
    if expected_len != computed_expected_len {
        tracing::warn!(
            computed_expected_len = computed_expected_len,
            "wrong expected_len",
        );
    }

    let author = players::ActiveModel {
        id: Set(1),
        login: Set("boogalogin".to_owned()),
        name: Set("booganame".to_owned()),
        role: Set(0),
        ..Default::default()
    };

    let maps = (0..params.map_amount).map(|i| maps::ActiveModel {
        id: Set((i + 1) as _),
        game_id: Set(format!("map_{i}_uid")),
        name: Set(format!("map_{i}_name")),
        player_id: Set(1),
        ..Default::default()
    });

    let map_scores = (0..params.map_amount)
        .map(|i| map_ranking_score::ActiveModel {
            is_global: Set(true),
            map_id: Set((i + 1) as _),
            score: Set(f64::MAX),
        })
        .chain(
            (0..params.map_amount).map(|i| map_ranking_score::ActiveModel {
                is_global: Set(false),
                map_id: Set((i + 1) as _),
                score: Set((params.map_amount - i) as _),
            }),
        );

    let source = gen_map_ranking_key();

    test_env::wrap(async |db| {
        players::Entity::insert(author).exec(&db.sql_conn).await?;
        maps::Entity::insert_many(maps).exec(&db.sql_conn).await?;
        map_ranking_score::Entity::insert_many(map_scores)
            .exec(&db.sql_conn)
            .await?;

        let mut redis_conn = db.redis_pool.get().await?;
        fill_redis_lb(
            &mut redis_conn,
            &source,
            (1..=params.map_amount).zip((0..params.map_amount).rev()),
        )
        .await?;

        let result = get_maps_connection(
            &db.sql_conn,
            &mut redis_conn,
            ConnectionInputBuilder::new(ConnectionParameters {
                first: params.first,
                after: Some(
                    F64Cursor {
                        score: (params.map_amount - params.after_idx) as _,
                        data: params.after_idx as u32 + 1,
                    }
                    .into(),
                ),
                ..Default::default()
            })
            .build(source),
        )
        .await?;

        itertools::assert_equal(
            result.edges.into_iter().map(|edge| Map {
                cursor: edge.cursor.0,
                rank: edge.node.rank,
                id: edge.node.map.inner.id,
                uid: edge.node.map.inner.game_id,
                name: edge.node.map.inner.name,
                score: edge.node.score,
            }),
            (0..expected_len).map(|i| {
                let i = params.after_idx + 1 + i;
                Map {
                    cursor: F64Cursor {
                        score: (params.map_amount - i) as _,
                        data: (i + 1),
                    }
                    .encode_cursor(),
                    id: (i + 1) as _,
                    uid: format!("map_{i}_uid"),
                    name: format!("map_{i}_name"),
                    rank: (i + 1) as _,
                    score: (params.map_amount - i) as _,
                }
            }),
        );

        anyhow::Ok(())
    })
    .await
}

struct LastXBeforeYParams {
    map_amount: usize,
    last: Option<usize>,
    before_idx: usize,
}

#[tracing::instrument(
    skip(params),
    fields(
        map_amount = params.map_amount,
        last = params.last,
        before_idx = params.before_idx,
    )
)]
async fn test_last_x_before_y(
    params: LastXBeforeYParams,
    has_previous_page: bool,
    expected_len: usize,
) -> anyhow::Result<()> {
    let limit = params
        .last
        .unwrap_or_else(|| crate::config().cursor_default_limit.get());

    let computed_has_previous_page = limit < params.before_idx;
    if has_previous_page != computed_has_previous_page {
        tracing::warn!(
            computed_has_previous_page = computed_has_previous_page,
            "wrong has_previous_page",
        );
    }
    let computed_expected_len = limit.min(params.before_idx).min(params.map_amount);
    if expected_len != computed_expected_len {
        tracing::warn!(
            computed_expected_len = computed_expected_len,
            "wrong expected_len",
        );
    }

    let author = players::ActiveModel {
        id: Set(1),
        login: Set("boogalogin".to_owned()),
        name: Set("booganame".to_owned()),
        role: Set(0),
        ..Default::default()
    };

    let maps = (0..params.map_amount).map(|i| maps::ActiveModel {
        id: Set((i + 1) as _),
        game_id: Set(format!("map_{i}_uid")),
        name: Set(format!("map_{i}_name")),
        player_id: Set(1),
        ..Default::default()
    });

    let map_scores = (0..params.map_amount)
        .map(|i| map_ranking_score::ActiveModel {
            is_global: Set(true),
            map_id: Set((i + 1) as _),
            score: Set(f64::MAX),
        })
        .chain(
            (0..params.map_amount).map(|i| map_ranking_score::ActiveModel {
                is_global: Set(false),
                map_id: Set((i + 1) as _),
                score: Set((params.map_amount - i) as _),
            }),
        );

    let source = gen_map_ranking_key();

    test_env::wrap(async |db| {
        players::Entity::insert(author).exec(&db.sql_conn).await?;
        maps::Entity::insert_many(maps).exec(&db.sql_conn).await?;
        map_ranking_score::Entity::insert_many(map_scores)
            .exec(&db.sql_conn)
            .await?;

        let mut redis_conn = db.redis_pool.get().await?;
        fill_redis_lb(
            &mut redis_conn,
            &source,
            (1..=params.map_amount).zip((0..params.map_amount).rev()),
        )
        .await?;

        let result = get_maps_connection(
            &db.sql_conn,
            &mut redis_conn,
            ConnectionInputBuilder::new(ConnectionParameters {
                last: params.last,
                before: Some(
                    F64Cursor {
                        score: (params.map_amount - params.before_idx) as _,
                        data: params.before_idx as u32 + 1,
                    }
                    .into(),
                ),
                ..Default::default()
            })
            .build(source),
        )
        .await?;

        itertools::assert_equal(
            result.edges.into_iter().map(|edge| Map {
                cursor: edge.cursor.0,
                rank: edge.node.rank,
                id: edge.node.map.inner.id,
                uid: edge.node.map.inner.game_id,
                name: edge.node.map.inner.name,
                score: edge.node.score,
            }),
            (0..expected_len).map(|i| {
                let i = i + params.before_idx - expected_len;
                Map {
                    cursor: F64Cursor {
                        score: (params.map_amount - i) as _,
                        data: (i + 1),
                    }
                    .encode_cursor(),
                    id: (i + 1) as _,
                    uid: format!("map_{i}_uid"),
                    name: format!("map_{i}_name"),
                    rank: (i + 1) as _,
                    score: (params.map_amount - i) as _,
                }
            }),
        );

        anyhow::Ok(())
    })
    .await
}

#[tokio::test]
async fn first_x_after_y() -> anyhow::Result<()> {
    setup();

    test_first_x_after_y(
        FirstXAfterYParams {
            map_amount: 10,
            first: Some(3),
            after_idx: 2,
        },
        true,
        3,
    )
    .await?;
    test_first_x_after_y(
        FirstXAfterYParams {
            map_amount: 10,
            first: Some(10),
            after_idx: 2,
        },
        false,
        7,
    )
    .await?;
    test_first_x_after_y(
        FirstXAfterYParams {
            map_amount: 10,
            first: Some(6),
            after_idx: 2,
        },
        true,
        6,
    )
    .await?;

    Ok(())
}

#[tokio::test]
async fn after_x() -> anyhow::Result<()> {
    setup();

    let default_limit = crate::config().cursor_default_limit.get();
    let map_amount = default_limit * 2;

    test_first_x_after_y(
        FirstXAfterYParams {
            map_amount,
            first: None,
            after_idx: 2,
        },
        true,
        default_limit,
    )
    .await?;
    test_first_x_after_y(
        FirstXAfterYParams {
            map_amount,
            first: None,
            after_idx: default_limit + 7,
        },
        false,
        default_limit - 8,
    )
    .await?;
    test_first_x_after_y(
        FirstXAfterYParams {
            map_amount,
            first: None,
            after_idx: default_limit - 1,
        },
        true,
        default_limit,
    )
    .await?;

    Ok(())
}

#[tokio::test]
async fn last_x_before_y() -> anyhow::Result<()> {
    setup();

    test_last_x_before_y(
        LastXBeforeYParams {
            map_amount: 10,
            last: Some(3),
            before_idx: 6,
        },
        true,
        3,
    )
    .await?;
    test_last_x_before_y(
        LastXBeforeYParams {
            map_amount: 10,
            last: Some(6),
            before_idx: 6,
        },
        false,
        6,
    )
    .await?;
    test_last_x_before_y(
        LastXBeforeYParams {
            map_amount: 10,
            last: Some(7),
            before_idx: 6,
        },
        false,
        6,
    )
    .await?;

    Ok(())
}

#[tokio::test]
async fn last_x() -> anyhow::Result<()> {
    setup();

    let default_limit = crate::config().cursor_default_limit.get();
    let map_amount = default_limit * 2;

    test_last_x_before_y(
        LastXBeforeYParams {
            map_amount,
            last: None,
            before_idx: default_limit + 1,
        },
        true,
        default_limit,
    )
    .await?;
    test_last_x_before_y(
        LastXBeforeYParams {
            map_amount,
            last: None,
            before_idx: default_limit,
        },
        false,
        default_limit,
    )
    .await?;
    test_last_x_before_y(
        LastXBeforeYParams {
            map_amount,
            last: None,
            before_idx: default_limit - 3,
        },
        false,
        default_limit - 3,
    )
    .await?;

    Ok(())
}

#[tokio::test]
async fn paginate_through_equal_scores() -> anyhow::Result<()> {
    setup();

    // Map 1 is first, maps 2 to 10 are tied, so the tie spans several pages.
    // Real-world values: the tied score has many significant digits.
    let (top, tied) = (13999.519237788329, 13999.050807630227);
    let scores = [top, tied, tied, tied, tied, tied, tied, tied, tied, tied];
    let page_size = 3;

    let author = players::ActiveModel {
        id: Set(1),
        login: Set("boogalogin".to_owned()),
        name: Set("booganame".to_owned()),
        role: Set(0),
        ..Default::default()
    };

    let maps = (0..scores.len()).map(|i| maps::ActiveModel {
        id: Set((i + 1) as _),
        game_id: Set(format!("map_{i}_uid")),
        name: Set(format!("map_{i}_name")),
        player_id: Set(1),
        ..Default::default()
    });

    let map_scores = scores
        .iter()
        .enumerate()
        .map(|(i, score)| map_ranking_score::ActiveModel {
            is_global: Set(false),
            map_id: Set((i + 1) as _),
            score: Set(*score),
        });

    let source = gen_map_ranking_key();

    test_env::wrap(async |db| {
        players::Entity::insert(author).exec(&db.sql_conn).await?;
        maps::Entity::insert_many(maps).exec(&db.sql_conn).await?;
        map_ranking_score::Entity::insert_many(map_scores)
            .exec(&db.sql_conn)
            .await?;

        let mut redis_conn = db.redis_pool.get().await?;
        fill_redis_lb(
            &mut redis_conn,
            &source,
            scores.iter().enumerate().map(|(i, score)| (i + 1, *score)),
        )
        .await?;

        let mut visited = Vec::new();
        let mut after = None;
        loop {
            let result = get_maps_connection(
                &db.sql_conn,
                &mut redis_conn,
                ConnectionInputBuilder::new(ConnectionParameters {
                    first: Some(page_size),
                    after: after.take(),
                    ..Default::default()
                })
                .build(&source),
            )
            .await?;

            visited.extend(
                result
                    .edges
                    .iter()
                    .map(|edge| (edge.node.map.inner.id, edge.node.rank)),
            );

            if !result.has_next_page || visited.len() > scores.len() {
                break;
            }
            let last = result
                .edges
                .last()
                .expect("a page with a next one isn't empty");
            after = Some(F64Cursor::decode_cursor(&last.cursor.0)?.into());
        }

        // Tied maps are sorted by descending ID, like the cursor.
        itertools::assert_equal(
            visited,
            [
                (1, 1),
                (10, 2),
                (9, 2),
                (8, 2),
                (7, 2),
                (6, 2),
                (5, 2),
                (4, 2),
                (3, 2),
                (2, 2),
            ],
        );

        anyhow::Ok(())
    })
    .await
}

/// A map of a page, as `(id, score, rank)`.
type PageMap = (u32, f64, i32);

/// Fetches all the pages of maps, 2 maps at a time.
///
/// It paginates forward from the start if `before` is `None`, otherwise backward from `before`.
/// Returns the maps in the order of the ranking, with their cursor.
async fn fetch_all_pages(
    db: &records_lib::Database,
    redis_conn: &mut RedisConnection,
    source: &str,
    sort: Option<PlayerMapRankingSort>,
    before: Option<PlayerMapRankingCursor>,
) -> anyhow::Result<Vec<(PageMap, String)>> {
    const PAGE_SIZE: usize = 2;

    let backward = before.is_some();
    let mut maps = Vec::new();
    let mut cursor = before;
    loop {
        let params = if backward {
            ConnectionParameters {
                last: Some(PAGE_SIZE),
                before: cursor.take(),
                ..Default::default()
            }
        } else {
            ConnectionParameters {
                first: Some(PAGE_SIZE),
                after: cursor.take(),
                ..Default::default()
            }
        };
        let page = get_maps_connection(
            &db.sql_conn,
            redis_conn,
            ConnectionInputBuilder::new(params)
                .with_sort(sort)
                .build(source.to_owned()),
        )
        .await?;

        let has_more = if backward {
            page.has_previous_page
        } else {
            page.has_next_page
        };
        let edges = page
            .edges
            .into_iter()
            .map(|edge| {
                (
                    (edge.node.map.inner.id, edge.node.score, edge.node.rank),
                    edge.cursor.0,
                )
            })
            .collect::<Vec<_>>();
        let next_cursor = if backward {
            edges.first()
        } else {
            edges.last()
        }
        .map(|(_, cursor)| PlayerMapRankingCursor::decode_cursor(cursor))
        .transpose()?;

        if backward {
            maps.splice(0..0, edges);
        } else {
            maps.extend(edges);
        }

        match next_cursor {
            Some(next) if has_more => cursor = Some(next),
            _ => break,
        }
    }

    Ok(maps)
}

/// The maps without a row in the scores table have a score of 0, and are listed after the
/// others, with every pagination direction and sort order.
#[tokio::test]
async fn unscored_maps() -> anyhow::Result<()> {
    setup();

    let author = players::ActiveModel {
        id: Set(1),
        login: Set("boogalogin".to_owned()),
        name: Set("booganame".to_owned()),
        role: Set(0),
        ..Default::default()
    };

    let maps = (1..=6).map(|id| maps::ActiveModel {
        id: Set(id),
        game_id: Set(format!("map_{id}_uid")),
        name: Set(format!("map_{id}_name")),
        player_id: Set(1),
        ..Default::default()
    });

    // Maps 1 to 3 have a periodic score, maps 4 to 6 don't. Map 5 has a global score, which
    // must be ignored.
    let map_scores = [(1, 30.), (2, 20.), (3, 10.)]
        .into_iter()
        .map(|(id, score)| map_ranking_score::ActiveModel {
            is_global: Set(false),
            map_id: Set(id),
            score: Set(score),
        })
        .chain([map_ranking_score::ActiveModel {
            is_global: Set(true),
            map_id: Set(5),
            score: Set(50.),
        }]);

    let source = gen_map_ranking_key();

    test_env::wrap(async |db| {
        players::Entity::insert(author).exec(&db.sql_conn).await?;
        maps::Entity::insert_many(maps).exec(&db.sql_conn).await?;
        map_ranking_score::Entity::insert_many(map_scores)
            .exec(&db.sql_conn)
            .await?;

        // Map 6 was created after the last ranking update, so it's missing from Redis.
        let mut redis_conn = db.redis_pool.get().await?;
        fill_redis_lb(
            &mut redis_conn,
            &source,
            [(1, 30.), (2, 20.), (3, 10.), (4, 0.), (5, 0.)],
        )
        .await?;

        let by_rank: Vec<PageMap> = vec![
            (1, 30., 1),
            (2, 20., 2),
            (3, 10., 3),
            (6, 0., 4),
            (5, 0., 4),
            (4, 0., 4),
        ];
        let by_rank_reversed = by_rank.iter().rev().copied().collect::<Vec<_>>();
        let by_name = by_rank[..3]
            .iter()
            .copied()
            .chain([(4, 0., 4), (5, 0., 4), (6, 0., 4)])
            .collect::<Vec<_>>();

        let sort = |field, order| Some(PlayerMapRankingSort { field, order });
        let cases = [
            (None, by_rank),
            (
                sort(
                    PlayerMapRankingSortableField::Rank,
                    Some(SortOrder::Descending),
                ),
                by_rank_reversed,
            ),
            (sort(PlayerMapRankingSortableField::Name, None), by_name),
        ];

        for (sort, expected) in cases {
            let forward = fetch_all_pages(&db, &mut redis_conn, &source, sort, None).await?;
            assert_eq!(
                forward.iter().map(|(map, _)| *map).collect::<Vec<_>>(),
                expected,
                "forward, sort: {sort:?}"
            );

            // Paginate backward from the last map, which isn't included.
            let (_, last_cursor) = forward.last().expect("there should be maps");
            let backward = fetch_all_pages(
                &db,
                &mut redis_conn,
                &source,
                sort,
                Some(PlayerMapRankingCursor::decode_cursor(last_cursor)?),
            )
            .await?;
            assert_eq!(
                backward.iter().map(|(map, _)| *map).collect::<Vec<_>>(),
                expected[..expected.len() - 1],
                "backward, sort: {sort:?}"
            );
        }

        anyhow::Ok(())
    })
    .await
}
