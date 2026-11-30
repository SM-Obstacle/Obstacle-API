use async_graphql::{
    ID,
    connection::{self, CursorType},
    dataloader::DataLoader,
};
use deadpool_redis::redis::AsyncCommands as _;
use entity::{
    event_edition, event_edition_maps, global_event_records, global_records, maps, records,
};
use mx_layer::maps::MxIdProvider;
use records_lib::{
    Database, RedisPool, internal,
    opt_event::OptEvent,
    ranks::{self, update_leaderboard},
    redis_key::map_key,
    sync,
};
use sea_orm::{
    ColumnTrait as _, ConnectionTrait, DbConn, EntityTrait as _, ExprTrait as _, FromQueryResult,
    PaginatorTrait as _, QueryFilter as _, QueryOrder as _, QuerySelect as _, StreamTrait,
    prelude::Expr,
    sea_query::{Asterisk, Query, ValueTuple},
};

use crate::{
    cursors::{
        ConnectionParameters, RecordDateCursor, RecordRankCursor, expr_tuple::IntoExprTuple,
        query_trait::CursorPaginable,
    },
    error::{self, ApiGqlError, CursorDecodeError, CursorDecodeErrorKind, GqlResult},
    loaders::{
        map::MapLoader, map_average_cps_times::MapAverageCpsTimesLoader,
        map_average_rating::MapAverageRatingLoader, map_mx_id::MapMxIdLoader,
        map_score::MapScoreLoader, player::PlayerLoader,
    },
    objects::{
        best_time_history::{BestTimeHistoryEntry, get_best_time_history},
        checkpoint_time::CheckpointTime,
        event_edition::EventEdition,
        mx_id_status::MxIdStatus,
        player::Player,
        player_rating::PlayerRating,
        ranked_record::RankedRecord,
        records_filter::RecordsFilter,
        related_edition::RelatedEdition,
        sort::MapRecordSort,
        sort_order::SortOrder,
        sort_state::SortState,
        sortable_fields::MapRecordSortableField,
    },
    utils::{
        page_input::{PaginationInput, apply_cursor_input},
        pagination_result::{PaginationResult, get_paginated},
        records_filter::{apply_filter, apply_rank_filter_on_map},
    },
};

#[derive(FromQueryResult)]
struct RawRelatedEdition {
    map_id: u32,
    #[sea_orm(nested)]
    edition: event_edition::Model,
}

#[derive(Debug, Clone, FromQueryResult)]
pub struct Map {
    #[sea_orm(nested)]
    pub inner: maps::Model,
}

impl From<maps::Model> for Map {
    fn from(inner: maps::Model) -> Self {
        Self { inner }
    }
}

pub(crate) async fn get_map_records_amount<C: ConnectionTrait>(
    conn: &C,
    map_id: u32,
) -> GqlResult<usize> {
    let amount = global_records::Entity::find()
        .filter(global_records::Column::MapId.eq(map_id))
        .count(conn)
        .await?;
    Ok(amount as usize)
}

pub(crate) async fn get_map_records<C: ConnectionTrait + StreamTrait>(
    conn: &C,
    redis_pool: &RedisPool,
    map_id: u32,
    event: OptEvent<'_>,
    rank_sort_by: Option<SortState>,
    date_sort_by: Option<SortState>,
) -> GqlResult<Vec<RankedRecord>> {
    let key = map_key(map_id, event);

    // A single Redis connection for the whole function: holding one while asking the pool for
    // another lets concurrent requests take every slot and wait on each other until the pool times
    // out.
    let mut redis_conn = redis_pool.get().await?;
    update_leaderboard(conn, &mut redis_conn, map_id, event).await?;

    let to_reverse = matches!(rank_sort_by, Some(SortState::Reverse));
    let record_ids: Vec<i32> = {
        if to_reverse {
            redis_conn.zrevrange(&key, 0, 99)
        } else {
            redis_conn.zrange(&key, 0, 99)
        }
        .await?
    };

    if record_ids.is_empty() {
        return Ok(Vec::new());
    }

    let mut select = Query::select();

    let select = match event.get() {
        Some((ev, ed)) => select.from_as(global_event_records::Entity, "r").and_where(
            Expr::col(("r", global_event_records::Column::EventId))
                .eq(ev.id)
                .and(Expr::col(("r", global_event_records::Column::EditionId)).eq(ed.id)),
        ),
        None => select.from_as(global_records::Entity, "r"),
    }
    .column(Asterisk)
    .and_where(Expr::col(("r", records::Column::MapId)).eq(map_id));

    if let Some(ref s) = date_sort_by {
        select.order_by_expr(
            Expr::col(("r", records::Column::RecordDate)),
            match s {
                SortState::Sort => sea_orm::Order::Desc,
                SortState::Reverse => sea_orm::Order::Asc,
            },
        );
    } else {
        select
            .and_where(Expr::col(("r", records::Column::RecordPlayerId)).is_in(record_ids))
            .order_by_expr(
                Expr::col(("r", records::Column::Time)),
                if to_reverse {
                    sea_orm::Order::Desc
                } else {
                    sea_orm::Order::Asc
                },
            )
            .order_by_expr(
                Expr::col(("r", records::Column::RecordDate)),
                sea_orm::Order::Asc,
            );
    }

    if date_sort_by.is_some() {
        select.limit(100);
    }

    let records = conn
        .query_all(&*select)
        .await?
        .into_iter()
        .map(|result| records::Model::from_query_result(&result, ""))
        .collect::<Result<Vec<_>, _>>()?;

    let ranks = ranks::get_ranks(
        conn,
        &mut redis_conn,
        records.iter().map(|record| (map_id, record.time)),
        event,
    )
    .await?;

    let ranked_records = records
        .into_iter()
        .zip(ranks)
        .map(|(record, rank)| records::RankedRecord { rank, record }.into())
        .collect();

    Ok(ranked_records)
}

pub(crate) enum MapRecordCursor {
    Date(RecordDateCursor),
    Rank(RecordRankCursor),
}

impl From<RecordDateCursor> for MapRecordCursor {
    #[inline]
    fn from(value: RecordDateCursor) -> Self {
        Self::Date(value)
    }
}

impl From<RecordRankCursor> for MapRecordCursor {
    #[inline]
    fn from(value: RecordRankCursor) -> Self {
        Self::Rank(value)
    }
}

impl CursorType for MapRecordCursor {
    type Error = CursorDecodeError;

    fn decode_cursor(s: &str) -> Result<Self, Self::Error> {
        match RecordRankCursor::decode_cursor(s) {
            Ok(rank) => Ok(rank.into()),
            Err(CursorDecodeError {
                kind: CursorDecodeErrorKind::InvalidPrefix,
            }) => match RecordDateCursor::decode_cursor(s) {
                Ok(date) => Ok(date.into()),
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        }
    }

    fn encode_cursor(&self) -> String {
        match self {
            MapRecordCursor::Date(record_date_cursor) => record_date_cursor.encode_cursor(),
            MapRecordCursor::Rank(record_rank_cursor) => record_rank_cursor.encode_cursor(),
        }
    }
}

impl IntoExprTuple for &MapRecordCursor {
    fn into_expr_tuple(self) -> crate::cursors::expr_tuple::ExprTuple {
        match self {
            MapRecordCursor::Date(record_date_cursor) => {
                IntoExprTuple::into_expr_tuple(record_date_cursor)
            }
            MapRecordCursor::Rank(record_rank_cursor) => {
                IntoExprTuple::into_expr_tuple(record_rank_cursor)
            }
        }
    }
}

impl From<&MapRecordCursor> for ValueTuple {
    fn from(value: &MapRecordCursor) -> Self {
        match value {
            MapRecordCursor::Date(record_date_cursor) => ValueTuple::from(record_date_cursor),
            MapRecordCursor::Rank(record_rank_cursor) => ValueTuple::from(record_rank_cursor),
        }
    }
}

pub(crate) async fn get_map_records_connection<
    C: ConnectionTrait + StreamTrait + sea_orm::TransactionTrait,
>(
    conn: &C,
    redis_pool: &RedisPool,
    map_id: u32,
    event: OptEvent<'_>,
    connection_parameters: ConnectionParameters<MapRecordCursor>,
    sort: Option<MapRecordSort>,
    filter: Option<RecordsFilter>,
) -> GqlResult<connection::Connection<ID, RankedRecord>> {
    let pagination_input = PaginationInput::try_from_input(connection_parameters)?;
    let cursor_encoder = match sort.map(|s| s.field) {
        Some(MapRecordSortableField::Date) => |record: &records::Model| {
            RecordDateCursor {
                record_date: record.record_date.and_utc(),
                data: record.record_id,
                scan: None,
            }
            .encode_cursor()
        },
        _ => |record: &records::Model| {
            RecordRankCursor {
                time: record.time,
                record_date: record.record_date.and_utc(),
                data: record.record_id,
            }
            .encode_cursor()
        },
    };

    // The SQL connection is taken before the Redis one, which is then used for the rank
    // thresholds of the filter and for the ranks of the page: a request must never wait for a
    // connection of one pool while it holds one of the other.
    sync::transaction_with_config(
        conn,
        None,
        Some(sea_orm::AccessMode::ReadOnly),
        async |txn| {
            let mut redis_conn = redis_pool.get().await?;

            let mut query =
                match event.get() {
                    Some((ev, ed)) => {
                        let base_query = apply_filter(
                            global_event_records::Entity::find().filter(
                                global_event_records::Column::MapId
                                    .eq(map_id)
                                    .and(global_event_records::Column::EventId.eq(ev.id))
                                    .and(global_event_records::Column::EditionId.eq(ed.id)),
                            ),
                            filter.as_ref(),
                        );
                        let base_query = apply_rank_filter_on_map(
                            base_query,
                            txn,
                            &mut redis_conn,
                            map_id,
                            event,
                            filter.as_ref(),
                        )
                        .await?;

                        match (pagination_input.get_cursor(), sort.map(|s| s.field)) {
                            (Some(MapRecordCursor::Date(_)), _)
                            | (_, Some(MapRecordSortableField::Date)) => base_query
                                .paginate_cursor_by((
                                    global_event_records::Column::RecordDate,
                                    global_event_records::Column::RecordId,
                                )),
                            _ => base_query.paginate_cursor_by((
                                global_event_records::Column::Time,
                                global_event_records::Column::RecordDate,
                                global_event_records::Column::RecordId,
                            )),
                        }
                        .into_model::<records::Model>()
                    }

                    None => {
                        let base_query = apply_filter(
                            global_records::Entity::find()
                                .filter(global_records::Column::MapId.eq(map_id)),
                            filter.as_ref(),
                        );
                        let base_query = apply_rank_filter_on_map(
                            base_query,
                            txn,
                            &mut redis_conn,
                            map_id,
                            event,
                            filter.as_ref(),
                        )
                        .await?;

                        match (pagination_input.get_cursor(), sort.map(|s| s.field)) {
                            (Some(MapRecordCursor::Date(_)), _)
                            | (_, Some(MapRecordSortableField::Date)) => base_query
                                .paginate_cursor_by((
                                    global_event_records::Column::RecordDate,
                                    global_event_records::Column::RecordId,
                                )),
                            _ => base_query.paginate_cursor_by((
                                global_records::Column::Time,
                                global_records::Column::RecordDate,
                                global_records::Column::RecordId,
                            )),
                        }
                        .into_model::<records::Model>()
                    }
                };

            apply_cursor_input(&mut query, &pagination_input);

            match sort.and_then(|s| s.order) {
                Some(SortOrder::Descending) => query.desc(),
                _ => query.asc(),
            };

            let PaginationResult {
                mut connection,
                iter: records,
            } = get_paginated(txn, query, &pagination_input).await?;

            let records = records.collect::<Vec<_>>();

            let ranks = ranks::get_ranks(
                txn,
                &mut redis_conn,
                records.iter().map(|record| (record.map_id, record.time)),
                event,
            )
            .await?;

            connection
                .edges
                .extend(records.into_iter().zip(ranks).map(|(record, rank)| {
                    connection::Edge::new(
                        ID((cursor_encoder)(&record)),
                        records::RankedRecord { rank, record }.into(),
                    )
                }));

            Ok(connection)
        },
    )
    .await
}

impl Map {
    pub(super) async fn get_records(
        &self,
        gql_ctx: &async_graphql::Context<'_>,
        event: OptEvent<'_>,
        rank_sort_by: Option<SortState>,
        date_sort_by: Option<SortState>,
    ) -> GqlResult<Vec<RankedRecord>> {
        let db = gql_ctx.data_unchecked::<Database>();

        records_lib::assert_future_send(sync::transaction(&db.sql_conn, async |txn| {
            get_map_records(
                txn,
                &db.redis_pool,
                self.inner.id,
                event,
                rank_sort_by,
                date_sort_by,
            )
            .await
        }))
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn get_records_connection(
        &self,
        gql_ctx: &async_graphql::Context<'_>,
        event: OptEvent<'_>,
        after: Option<String>,
        before: Option<String>,
        first: Option<i32>,
        last: Option<i32>,
        sort: Option<MapRecordSort>,
        filter: Option<RecordsFilter>,
    ) -> GqlResult<connection::Connection<ID, RankedRecord>> {
        let db = gql_ctx.data_unchecked::<Database>();

        connection::query_with(
            after,
            before,
            first,
            last,
            |after, before, first, last| async move {
                get_map_records_connection(
                    &db.sql_conn,
                    &db.redis_pool,
                    self.inner.id,
                    event,
                    ConnectionParameters {
                        after,
                        before,
                        first,
                        last,
                    },
                    sort,
                    filter,
                )
                .await
            },
        )
        .await
        .map_err(error::map_gql_err)
    }
}

#[async_graphql::Object]
impl Map {
    async fn id(&self) -> ID {
        ID(format!("v0:Map:{}", self.inner.id))
    }

    async fn mx_id(&self, ctx: &async_graphql::Context<'_>) -> GqlResult<Option<i32>> {
        if let Some(mx_id) = self.inner.mx_id {
            return Ok(Some(mx_id));
        }

        // Ask MX for it. Saving it in our database is the provider's job; if it isn't there yet,
        // this returns null and the next query has it.
        let loader = ctx.data_unchecked::<DataLoader<MapMxIdLoader>>();
        loader.load_one(self.inner.game_id.clone()).await
    }

    /// What we know about the MX ID of this map, to tell apart a map ManiaExchange doesn't have
    /// from one we haven't got an answer for yet.
    async fn mx_id_status(&self, ctx: &async_graphql::Context<'_>) -> MxIdStatus {
        if self.inner.mx_id.is_some() {
            return MxIdStatus::Known;
        }

        ctx.data_unchecked::<MxIdProvider>()
            .status_of(&self.inner.game_id)
            .await
            .into()
    }

    async fn game_id(&self) -> &str {
        &self.inner.game_id
    }

    async fn player_id(&self) -> ID {
        ID(format!("v0:Player:{}", self.inner.player_id))
    }

    async fn cps_number(&self) -> Option<u32> {
        self.inner.cps_number
    }

    async fn player(&self, ctx: &async_graphql::Context<'_>) -> GqlResult<Player> {
        ctx.data_unchecked::<DataLoader<PlayerLoader>>()
            .load_one(self.inner.player_id)
            .await?
            .ok_or_else(|| {
                ApiGqlError::from(internal!(
                    "author of map {} couldn't be found: {}",
                    self.inner.id,
                    self.inner.player_id
                ))
            })
    }

    async fn name(&self) -> &str {
        &self.inner.name
    }

    async fn records_amount(&self, ctx: &async_graphql::Context<'_>) -> GqlResult<usize> {
        let conn = ctx.data_unchecked::<DbConn>();
        get_map_records_amount(conn, self.inner.id).await
    }

    async fn score(&self, ctx: &async_graphql::Context<'_>) -> f64 {
        let loader = ctx.data_unchecked::<DataLoader<MapScoreLoader>>();
        loader
            .load_one(self.inner.id)
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    async fn related_event_editions(
        &self,
        ctx: &async_graphql::Context<'_>,
    ) -> GqlResult<Vec<RelatedEdition<'_>>> {
        let conn = ctx.data_unchecked::<DbConn>();
        let map_loader = ctx.data_unchecked::<DataLoader<MapLoader>>();

        let raw_editions = event_edition::Entity::find()
            .reverse_join(event_edition_maps::Entity)
            .filter(
                event_edition_maps::Column::MapId
                    .eq(self.inner.id)
                    .or(event_edition_maps::Column::OriginalMapId.eq(self.inner.id)),
            )
            .order_by_desc(event_edition::Column::StartDate)
            .column(event_edition_maps::Column::MapId)
            .into_model::<RawRelatedEdition>()
            .all(conn)
            .await?;

        let mut out = Vec::with_capacity(raw_editions.len());

        let mut maps = map_loader
            .load_many(raw_editions.iter().map(|e| e.map_id))
            .await?;

        for edition in raw_editions {
            let map = maps
                .remove(&edition.map_id)
                .ok_or_else(|| internal!("unknown map id: {}", edition.map_id))?;
            out.push(RelatedEdition {
                map,
                // We want to redirect to the event map page if the edition saves any records
                // on its maps, doesn't have any original map like campaign, or if the map
                // isn't the original one.
                // TODO: this shouldn't be decided by the API actually
                redirect_to_event: edition.edition.is_transparent == 0
                    && edition.edition.save_non_event_record != 0
                    && (edition.edition.non_original_maps != 0 || self.inner.id == edition.map_id),
                edition: EventEdition::from_inner(conn, edition.edition).await?,
            });
        }

        Ok(out)
    }

    async fn average_cps_times(
        &self,
        ctx: &async_graphql::Context<'_>,
    ) -> GqlResult<Vec<CheckpointTime>> {
        let times = ctx
            .data_unchecked::<DataLoader<MapAverageCpsTimesLoader>>()
            .load_one(self.inner.id)
            .await?;

        // A map without any checkpoint is legitimate.
        Ok(times.unwrap_or_default())
    }

    async fn average_rating(
        &self,
        ctx: &async_graphql::Context<'_>,
    ) -> GqlResult<Vec<PlayerRating>> {
        let ratings = ctx
            .data_unchecked::<DataLoader<MapAverageRatingLoader>>()
            .load_one(self.inner.id)
            .await?;

        // A map nobody rated yet has no average.
        Ok(ratings.unwrap_or_default())
    }

    /// The history of the best time of the map: every record that beat the R1 at the moment it
    /// was made.
    ///
    /// The entries are sorted by date, oldest first unless `order` is `DESCENDING`.
    async fn best_time_history(
        &self,
        ctx: &async_graphql::Context<'_>,
        order: Option<SortOrder>,
    ) -> GqlResult<Vec<BestTimeHistoryEntry>> {
        let conn = ctx.data_unchecked::<DbConn>();
        get_best_time_history(conn, self.inner.id, Default::default(), order).await
    }

    async fn records(
        &self,
        ctx: &async_graphql::Context<'_>,
        rank_sort_by: Option<SortState>,
        date_sort_by: Option<SortState>,
    ) -> GqlResult<Vec<RankedRecord>> {
        self.get_records(ctx, Default::default(), rank_sort_by, date_sort_by)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn records_connection(
        &self,
        ctx: &async_graphql::Context<'_>,
        #[graphql(desc = "Cursor to fetch records after (for forward pagination)")] after: Option<
            String,
        >,
        #[graphql(desc = "Cursor to fetch records before (for backward pagination)")]
        before: Option<String>,
        #[graphql(desc = "Number of records to fetch (default: 50, max: 100)")] first: Option<i32>,
        #[graphql(desc = "Number of records to fetch from the end (for backward pagination)")] last: Option<i32>,
        sort: Option<MapRecordSort>,
        filter: Option<RecordsFilter>,
    ) -> GqlResult<connection::Connection<ID, RankedRecord>> {
        self.get_records_connection(
            ctx,
            Default::default(),
            after,
            before,
            first,
            last,
            sort,
            filter,
        )
        .await
    }
}
