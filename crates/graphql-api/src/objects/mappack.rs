use async_graphql::{
    ID,
    connection::{self, CursorType as _},
    dataloader::DataLoader,
};
use entity::{
    event, event_edition, mappack_maps, mappack_periodic_ranking, mappack_player_periodic_ranking,
    mappacks,
};
use mx_layer::mappacks::MappackProvider;
use records_lib::{
    Database, Expirable,
    error::{RecordsError, RecordsResult},
    internal,
    mappack::{self, AnyMappackId, MappackRetention, update_mappack},
    must,
    opt_event::OptEvent,
};
use sea_orm::{
    ActiveValue::Set, ColumnTrait as _, ConnectionTrait, DbConn, EntityTrait as _, ExprTrait as _,
    PaginatorTrait as _, QueryFilter as _, QueryOrder as _, QuerySelect, TransactionSession as _,
    TransactionTrait,
};

use crate::{
    cursors::{ConnectionParameters, RankCursor, query_trait::CursorPaginable as _},
    error::{self, GqlResult},
    loaders::player::PlayerLoader,
    objects::mappack_player::{MappackPlayer, latest_snapshot},
    utils::{
        page_input::{PaginationInput, apply_cursor_input},
        pagination_result::{PaginationResult, get_paginated},
    },
};

/// Stores a mappack and what ManiaExchange says about it in SQL.
///
/// The two questions are asked side by side, and both go through the
/// [MX layer](mx_layer::mappacks), so a mappack several people land on at the same moment costs
/// ManiaExchange one request instead of one per visitor.
async fn fill_mappack<C: ConnectionTrait + TransactionTrait>(
    conn: &C,
    mx: &MappackProvider,
    mappack: AnyMappackId<'_>,
    mappack_id: u32,
) -> RecordsResult<()> {
    let (maps, info) = tokio::join!(mx.tracks(mappack_id, None), mx.info(mappack_id));

    let missing = || internal!("ManiaExchange has no mappack with ID {mappack_id}");
    let maps = maps?.ok_or_else(missing)?;
    let info = info?.ok_or_else(missing)?;

    let mappack_id = mappack.mappack_id().to_string();
    let txn = conn.begin().await?;
    mappacks::Entity::insert(mappacks::ActiveModel {
        id: Set(mappack_id.clone()),
        mx_author: Set(Some(info.creator.name)),
        mx_name: Set(Some(info.name)),
        mx_created_at: Set(Some(info.created)),
        ..Default::default()
    })
    .on_conflict(
        sea_orm::sea_query::OnConflict::column(mappacks::Column::Id)
            .update_columns([
                mappacks::Column::MxAuthor,
                mappacks::Column::MxName,
                mappacks::Column::MxCreatedAt,
            ])
            .to_owned(),
    )
    .exec(&txn)
    .await?;
    mappack_maps::Entity::delete_many()
        .filter(mappack_maps::Column::MappackId.eq(&mappack_id))
        .exec(&txn)
        .await?;
    let mut map_rows = Vec::with_capacity(maps.len());
    for (map_order, mx_map) in maps.into_iter().enumerate() {
        // We check that the map exists in our database
        let map = must::have_map(&txn, &mx_map.map_uid).await?;
        map_rows.push(mappack_maps::ActiveModel {
            mappack_id: Set(mappack_id.clone()),
            map_id: Set(map.id),
            map_order: Set(map_order as u32),
        });
    }
    mappack_maps::Entity::insert_many(map_rows)
        .exec(&txn)
        .await?;
    txn.commit().await?;

    Ok(())
}

pub struct Mappack {
    pub(crate) event_has_expired: bool,
    pub(crate) mappack_id: String,
}

impl From<String> for Mappack {
    fn from(mappack_id: String) -> Self {
        Self {
            mappack_id,
            event_has_expired: false,
        }
    }
}

/// Filters the player scores of a leaderboard snapshot.
fn snapshot_scores(snapshot: &mappack_periodic_ranking::Model) -> sea_orm::Condition {
    sea_orm::Condition::all()
        .add(mappack_player_periodic_ranking::Column::PeriodId.eq(snapshot.period_id))
        .add(mappack_player_periodic_ranking::Column::MappackId.eq(&snapshot.mappack_id))
}

impl Mappack {
    /// Attaches its player to each score, keeping the order of the scores.
    async fn scores_with_players<'a>(
        &'a self,
        player_loader: &DataLoader<PlayerLoader>,
        scores: Vec<mappack_player_periodic_ranking::Model>,
    ) -> GqlResult<impl Iterator<Item = MappackPlayer<'a>>> {
        let mut players = player_loader
            .load_many(scores.iter().map(|score| score.player_id))
            .await?;
        let out = scores
            .into_iter()
            .map(|score| {
                let inner = players.remove(&score.player_id).ok_or_else(|| {
                    internal!(
                        "player {} in mappack_player_periodic_ranking should exist",
                        score.player_id
                    )
                })?;
                Ok(MappackPlayer {
                    inner,
                    mappack: self,
                    score: Some(score),
                })
            })
            .collect::<GqlResult<Vec<_>>>()?;
        Ok(out.into_iter())
    }

    /// The latest leaderboard of the mappack, paginated by `(rank, player_id)`.
    pub(crate) async fn get_leaderboard_connection<'a, C: ConnectionTrait>(
        &'a self,
        conn: &C,
        player_loader: &DataLoader<PlayerLoader>,
        connection_parameters: ConnectionParameters<RankCursor>,
    ) -> GqlResult<connection::Connection<ID, MappackPlayer<'a>>> {
        let pagination_input = PaginationInput::try_from_input(connection_parameters)?;

        let Some(snapshot) = latest_snapshot(conn, AnyMappackId::Id(&self.mappack_id)).await?
        else {
            return Ok(connection::Connection::new(false, false));
        };

        let mut query = mappack_player_periodic_ranking::Entity::find()
            .filter(snapshot_scores(&snapshot))
            .paginate_cursor_by((
                mappack_player_periodic_ranking::Column::Rank,
                mappack_player_periodic_ranking::Column::PlayerId,
            ));
        apply_cursor_input(&mut query, &pagination_input);
        query.asc();

        let PaginationResult {
            mut connection,
            iter: scores,
        } = get_paginated(conn, query, &pagination_input).await?;

        let players = self
            .scores_with_players(player_loader, scores.collect())
            .await?;
        connection.edges.extend(players.map(|player| {
            let score = player
                .score
                .as_ref()
                .expect("scores_with_players always sets the score");
            connection::Edge::new(
                ID(RankCursor {
                    rank: score.rank,
                    data: score.player_id,
                }
                .encode_cursor()),
                player,
            )
        }));

        Ok(connection)
    }
}

#[async_graphql::Object]
impl Mappack {
    async fn nb_maps(&self, ctx: &async_graphql::Context<'_>) -> GqlResult<usize> {
        let conn = ctx.data_unchecked::<DbConn>();
        let nb_map = mappack_maps::Entity::find()
            .filter(mappack_maps::Column::MappackId.eq(&self.mappack_id))
            .count(conn)
            .await?;
        Ok(nb_map as usize)
    }

    async fn mx_author(&self, ctx: &async_graphql::Context<'_>) -> GqlResult<Option<String>> {
        let conn = ctx.data_unchecked::<DbConn>();
        let author = mappacks::Entity::find_by_id(&self.mappack_id)
            .one(conn)
            .await?;
        Ok(author.and_then(|m| m.mx_author))
    }

    async fn mx_created_at(
        &self,
        ctx: &async_graphql::Context<'_>,
    ) -> GqlResult<Option<chrono::NaiveDateTime>> {
        let conn = ctx.data_unchecked::<DbConn>();
        let created_at = mappacks::Entity::find_by_id(&self.mappack_id)
            .one(conn)
            .await?;
        let parsed_date = created_at
            .and_then(|m| m.mx_created_at)
            .map(|s| {
                s.parse().map_err(|e| {
                    internal!(
                        "create timestamp of mappack {} is an invalid timestamp: {e}. got `{s}`",
                        self.mappack_id
                    )
                })
            })
            .transpose()?;

        Ok(parsed_date)
    }

    async fn mx_name(&self, ctx: &async_graphql::Context<'_>) -> GqlResult<Option<String>> {
        let conn = ctx.data_unchecked::<DbConn>();
        let name = mappacks::Entity::find_by_id(&self.mappack_id)
            .one(conn)
            .await?;
        Ok(name.and_then(|m| m.mx_name))
    }

    #[graphql(deprecation = "Use `leaderboardConnection` instead, which is paginated")]
    async fn leaderboard<'a>(
        &'a self,
        ctx: &async_graphql::Context<'_>,
        limit: Option<u64>,
    ) -> GqlResult<Vec<MappackPlayer<'a>>> {
        let db = ctx.data_unchecked::<Database>();
        let player_loader = ctx.data_unchecked::<DataLoader<PlayerLoader>>();
        let Some(snapshot) =
            latest_snapshot(&db.sql_conn, AnyMappackId::Id(&self.mappack_id)).await?
        else {
            return Ok(Vec::new());
        };
        let scores = mappack_player_periodic_ranking::Entity::find()
            .filter(snapshot_scores(&snapshot))
            .order_by_asc(mappack_player_periodic_ranking::Column::Rank)
            .order_by_asc(mappack_player_periodic_ranking::Column::PlayerId)
            .limit(limit)
            .all(&db.sql_conn)
            .await?;

        Ok(self
            .scores_with_players(player_loader, scores)
            .await?
            .collect())
    }

    /// The players of the latest leaderboard of the mappack, ordered by rank.
    #[allow(clippy::too_many_arguments)]
    async fn leaderboard_connection<'a>(
        &'a self,
        ctx: &async_graphql::Context<'_>,
        #[graphql(desc = "Cursor to fetch players after (for forward pagination)")] after: Option<
            String,
        >,
        #[graphql(desc = "Cursor to fetch players before (for backward pagination)")]
        before: Option<String>,
        #[graphql(desc = "Number of players to fetch (default: 50, max: 100)")] first: Option<i32>,
        #[graphql(desc = "Number of players to fetch from the end (for backward pagination)")]
        last: Option<i32>,
    ) -> GqlResult<connection::Connection<ID, MappackPlayer<'a>>> {
        let db = ctx.data_unchecked::<Database>();
        let player_loader = ctx.data_unchecked::<DataLoader<PlayerLoader>>();

        connection::query_with(
            after,
            before,
            first,
            last,
            |after, before, first, last| async move {
                self.get_leaderboard_connection(
                    &db.sql_conn,
                    player_loader,
                    ConnectionParameters {
                        after,
                        before,
                        first,
                        last,
                    },
                )
                .await
            },
        )
        .await
        .map_err(error::map_gql_err)
    }

    async fn player<'a>(
        &'a self,
        ctx: &async_graphql::Context<'_>,
        login: String,
    ) -> GqlResult<MappackPlayer<'a>> {
        let conn = ctx.data_unchecked::<DbConn>();

        let player = must::have_player(conn, &login).await?;

        Ok(MappackPlayer {
            inner: player.into(),
            mappack: self,
            score: None,
        })
    }

    async fn next_update_in(&self, ctx: &async_graphql::Context<'_>) -> GqlResult<Option<u64>> {
        if self.event_has_expired {
            return Ok(None);
        }

        let db = ctx.data_unchecked::<Database>();
        let last_updated_at = mappacks::Entity::find_by_id(&self.mappack_id)
            .one(&db.sql_conn)
            .await?;
        let last_updated_at = last_updated_at.and_then(|m| m.last_updated_at);
        Ok(mappack::next_update_in(last_updated_at))
    }
}

pub async fn get_mappack(
    ctx: &async_graphql::Context<'_>,
    raw_mappack_id: String,
) -> RecordsResult<Mappack> {
    let db = ctx.data_unchecked::<Database>();
    let Ok(mappack_id_int) = raw_mappack_id.parse() else {
        return Err(RecordsError::InvalidMappackId(raw_mappack_id));
    };

    if let Some(edition) = event_edition::Entity::find()
        .filter(event_edition::Column::MxId.eq(mappack_id_int))
        .one(&db.sql_conn)
        .await?
    {
        if edition.has_expired() {
            let has_scores = mappack_periodic_ranking::Entity::find()
                .filter(
                    mappack_periodic_ranking::Column::MappackId
                        .eq(&raw_mappack_id)
                        .and(mappack_periodic_ranking::Column::EventId.eq(edition.event_id))
                        .and(mappack_periodic_ranking::Column::EditionId.eq(edition.id)),
                )
                .one(&db.sql_conn)
                .await?
                .is_some();

            if !has_scores {
                let event = event::Entity::find_by_id(edition.event_id)
                    .one(&db.sql_conn)
                    .await?
                    .ok_or_else(|| {
                        internal!(
                            "event of edition {}/{} should exist",
                            edition.event_id,
                            edition.id
                        )
                    })?;
                update_mappack(
                    &db.sql_conn,
                    &db.redis_pool,
                    AnyMappackId::Event(&event, &edition),
                    OptEvent::new(&event, &edition),
                    MappackRetention::Temporary,
                )
                .await?;
            }
        }
    } else {
        let registered_mappack = mappacks::Entity::find_by_id(&raw_mappack_id)
            .one(&db.sql_conn)
            .await?;
        let is_registered = registered_mappack.is_some();
        let should_update = registered_mappack
            .and_then(|mappack| mappack.last_updated_at)
            .map(mappack::is_update_due)
            .unwrap_or(true);

        if should_update {
            let mappack_id = AnyMappackId::Id(&raw_mappack_id);
            if !is_registered {
                let mx = ctx.data_unchecked::<MappackProvider>();
                fill_mappack(&db.sql_conn, mx, mappack_id, mappack_id_int).await?;
            }

            update_mappack(
                &db.sql_conn,
                &db.redis_pool,
                mappack_id,
                Default::default(),
                MappackRetention::Temporary,
            )
            .await?;
        }
    }

    Ok(From::from(raw_mappack_id))
}
