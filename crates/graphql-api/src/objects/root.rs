use std::borrow::Cow;

use async_graphql::{
    ID,
    connection::{self, CursorType},
};
use deadpool_redis::redis::{self, ToSingleRedisArg};
use entity::{
    event as event_entity, event_edition, event_edition_records, global_records, map_ranking_score,
    maps, player_ranking_score, players, records,
};
use records_lib::{
    Database, RedisConnection, RedisPool, internal, must,
    opt_event::OptEvent,
    ranks,
    redis_key::{MapRanking, PlayerRanking, map_ranking, player_ranking},
    sync,
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbBackend, DbConn, DeriveIden, DynIden, EntityTrait,
    FromQueryResult, Identity, Iterable as _, QueryFilter as _, QueryOrder as _, QuerySelect,
    QueryTrait, RelationTrait as _, Select, SelectModel, StreamTrait, TransactionTrait,
    prelude::{Expr, SeaRc},
    sea_query::{
        Alias, Asterisk, ExprTrait as _, Func, IntoIden, SelectStatement, SimpleExpr, ValueTuple,
    },
};

use crate::{
    cursors::{
        ConnectionParameters, F64Cursor, RecordDateCursor, RecordDatePosition, ScanResume,
        TextCursor, expr_tuple::IntoExprTuple, query_builder::CursorQueryBuilder,
        query_trait::CursorPaginable,
    },
    error::{self, ApiGqlError, CursorDecodeError, CursorDecodeErrorKind, GqlResult},
    objects::{
        event::Event,
        event_edition::EventEdition,
        map::Map,
        map_filter::MapsFilter,
        map_with_score::MapWithScore,
        mappack::{self, Mappack},
        player::Player,
        player_filter::PlayersFilter,
        player_with_score::PlayerWithScore,
        ranked_record::RankedRecord,
        record::Record,
        records_filter::RecordsFilter,
        sort::{PlayerMapRankingSort, UnorderedRecordSort},
        sort_order::SortOrder,
        sort_state::SortState,
        sortable_fields::{PlayerMapRankingSortableField, UnorderedRecordSortableField},
    },
    utils::{
        connection_input::{ConnectionInput, ConnectionInputBuilder},
        page_input::{PaginationDirection, PaginationInput, apply_cursor_input},
        pagination_result::{PaginationResult, get_paginated},
        records_filter::apply_filter,
    },
};

pub struct QueryRoot;

async fn get_record<C: ConnectionTrait + StreamTrait>(
    conn: &C,
    redis_pool: &RedisPool,
    record_id: u32,
    event: OptEvent<'_>,
) -> GqlResult<RankedRecord> {
    let record = records::Entity::find_by_id(record_id).one(conn).await?;

    let Some(record) = record else {
        return Err(ApiGqlError::from_record_not_found_error(record_id));
    };

    let mut redis_conn = redis_pool.get().await?;

    let out = records::RankedRecord {
        rank: ranks::get_rank(conn, &mut redis_conn, record.map_id, record.time, event).await?,
        record,
    }
    .into();

    Ok(out)
}

async fn get_records<C: ConnectionTrait + StreamTrait>(
    conn: &C,
    redis_pool: &RedisPool,
    date_sort_by: Option<SortState>,
    event: OptEvent<'_>,
) -> GqlResult<Vec<RankedRecord>> {
    let records = global_records::Entity::find()
        .order_by(
            global_records::Column::RecordDate,
            match date_sort_by {
                Some(SortState::Reverse) => sea_orm::Order::Asc,
                _ => sea_orm::Order::Desc,
            },
        )
        .limit(100)
        .all(conn)
        .await?;

    let mut redis_conn = redis_pool.get().await?;

    let ranks = ranks::get_ranks(
        conn,
        &mut redis_conn,
        records.iter().map(|record| (record.map_id, record.time)),
        event,
    )
    .await?;

    let ranked_records = records
        .into_iter()
        .zip(ranks)
        .map(|(record, rank)| {
            records::RankedRecord {
                rank,
                record: record.into(),
            }
            .into()
        })
        .collect();

    Ok(ranked_records)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn get_records_connection_impl<C: ConnectionTrait + TransactionTrait>(
    conn: &C,
    redis_pool: &RedisPool,
    connection_parameters: ConnectionParameters<RecordDateCursor>,
    event: OptEvent<'_>,
    sort: Option<UnorderedRecordSort>,
    base_query: Select<global_records::Entity>,
    filter: Option<&RecordsFilter>,
    scan_limits: RankScanLimits,
) -> GqlResult<connection::Connection<ID, RankedRecord>> {
    let pagination_input = PaginationInput::try_from_input(connection_parameters)?;

    // Record dates are ordered by desc by default
    let is_sort_asc = matches!(
        sort,
        Some(UnorderedRecordSort {
            field: UnorderedRecordSortableField::Date,
            order: Some(SortOrder::Descending),
        })
    );

    if let Some(filter) = filter.filter(|f| f.has_rank_filter()) {
        // The scan queries SQL between the Redis lookups, so it runs in a transaction taken
        // before the Redis connection: a request must never wait for a connection of one pool
        // while it holds one of the other.
        return sync::transaction_with_config(
            conn,
            None,
            Some(sea_orm::AccessMode::ReadOnly),
            async |txn| {
                let mut redis_conn = redis_pool.get().await?;
                get_rank_filtered_records_connection(
                    txn,
                    &mut redis_conn,
                    base_query,
                    &pagination_input,
                    is_sort_asc,
                    event,
                    filter,
                    scan_limits,
                )
                .await
            },
        )
        .await;
    }

    let mut query = base_query.paginate_cursor_by((
        global_records::Column::RecordDate,
        global_records::Column::RecordId,
    ));

    apply_cursor_input(&mut query, &pagination_input);

    if is_sort_asc {
        query.asc();
    } else {
        query.desc();
    }

    // inline get_paginated
    let PaginationResult {
        mut connection,
        iter: records,
    } = get_paginated(conn, query, &pagination_input).await?;

    let records = records.collect::<Vec<_>>();

    let ranks = ranks::get_ranks_with_pools(
        conn,
        redis_pool,
        records.iter().map(|record| (record.map_id, record.time)),
        event,
    )
    .await?;

    connection
        .edges
        .extend(records.into_iter().zip(ranks).map(|(record, rank)| {
            connection::Edge::new(
                ID(RecordDateCursor {
                    record_date: record.record_date.and_utc(),
                    data: record.record_id,
                    scan: None,
                }
                .encode_cursor()),
                records::RankedRecord {
                    rank,
                    record: record.into(),
                }
                .into(),
            )
        }));

    Ok(connection)
}

fn record_date_position(record: &global_records::Model) -> RecordDatePosition {
    RecordDatePosition {
        record_date: record.record_date.and_utc(),
        data: record.record_id,
    }
}

fn record_date_edge(
    record: global_records::Model,
    rank: i32,
    scan: Option<ScanResume>,
) -> connection::Edge<ID, RankedRecord, connection::EmptyFields> {
    connection::Edge::new(
        ID(RecordDateCursor {
            record_date: record.record_date.and_utc(),
            data: record.record_id,
            scan,
        }
        .encode_cursor()),
        records::RankedRecord {
            rank,
            record: record.into(),
        }
        .into(),
    )
}

/// How a rank-filtered connection scans the records (see [`get_rank_filtered_records_connection`]).
///
/// Only the tests use other values than [`RankScanLimits::DEFAULT`], to reach the scan limit
/// with a few records.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RankScanLimits {
    /// The size of the first batch of scanned records, relative to the page size. Each
    /// following batch doubles, up to `max_batch_size`.
    pub first_batch_factor: usize,
    pub max_batch_size: usize,
    /// The amount of records scanned at most for a single page.
    pub max_scanned: usize,
}

impl RankScanLimits {
    pub(crate) const DEFAULT: Self = Self {
        first_batch_factor: 2,
        max_batch_size: 1000,
        max_scanned: 5_000,
    };
}

/// Returns a page of records spanning many maps, filtered by rank.
///
/// Across maps, there is no single time threshold matching a rank bound: rank 10 is a different
/// time on every map. So the records are scanned in the order of the connection, in batches
/// that grow, their ranks are read from Redis (one pipelined round trip per batch), and only
/// the ones within the bounds are kept, until the page is full.
///
/// The scan stops after [`RankScanLimits::max_scanned`] records. The page is then returned as
/// it is, telling that more may follow, so the client can continue from its last record. If no
/// record at all was found by then, there is no cursor to continue from, and an error asks for
/// narrower filters instead.
///
/// The records read but filtered out belong to no page, so the edges at both ends of a page
/// carry in their cursor where its scan started and stopped (see [`ScanResume`]). The
/// neighbor pages then continue from there, and paginating back and forth always returns the
/// same pages.
#[allow(clippy::too_many_arguments)]
async fn get_rank_filtered_records_connection<C: ConnectionTrait>(
    conn: &C,
    redis_conn: &mut RedisConnection,
    base_query: Select<global_records::Entity>,
    pagination_input: &PaginationInput<RecordDateCursor>,
    is_sort_asc: bool,
    event: OptEvent<'_>,
    filter: &RecordsFilter,
    limits: RankScanLimits,
) -> GqlResult<connection::Connection<ID, RankedRecord>> {
    let is_backward = matches!(pagination_input.dir, PaginationDirection::Before { .. });
    // One more record than the page size tells whether there is a next page.
    let wanted = pagination_input.limit + 1;

    // The last record scanned so far, from which the next batch starts.
    let mut boundary = pagination_input
        .get_cursor()
        .map(|cursor| cursor.scan_start(is_backward));
    let mut next_batch_size = Ord::min(wanted * limits.first_batch_factor, limits.max_batch_size);
    let mut scanned = 0;
    let mut exhausted = false;
    // The first and last records scanned, in scan order.
    let mut first_scanned = None;
    let mut last_scanned = None;
    // In scan order, so reversed when paginating backward.
    let mut matched = Vec::with_capacity(wanted);

    while matched.len() < wanted {
        if scanned >= limits.max_scanned {
            break;
        }
        let batch_size = Ord::min(next_batch_size, limits.max_scanned - scanned);

        let mut query = base_query.clone().paginate_cursor_by((
            global_records::Column::RecordDate,
            global_records::Column::RecordId,
        ));
        if is_sort_asc {
            query.asc();
        } else {
            query.desc();
        }
        // One more record than the batch tells whether the scan reached the end, even when it
        // stops at its limit.
        if is_backward {
            query.last(batch_size as u64 + 1);
            if let Some(boundary) = &boundary {
                query.before(boundary);
            }
        } else {
            query.first(batch_size as u64 + 1);
            if let Some(boundary) = &boundary {
                query.after(boundary);
            }
        }

        // The rows come in the order of the connection, whatever the direction.
        let mut rows = query.all(conn).await?;
        if is_backward {
            rows.reverse();
        }
        exhausted = rows.len() <= batch_size;
        rows.truncate(batch_size);
        scanned += rows.len();

        let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
            break;
        };
        first_scanned.get_or_insert_with(|| record_date_position(first));
        let last = record_date_position(last);
        boundary = Some(last.clone().into());
        last_scanned = Some(last);

        let ranks = ranks::get_ranks(
            conn,
            redis_conn,
            rows.iter().map(|record| (record.map_id, record.time)),
            event,
        )
        .await?;

        matched.extend(
            rows.into_iter()
                .zip(ranks)
                .filter(|(_, rank)| filter.rank_matches(*rank))
                .take(wanted - matched.len()),
        );

        if exhausted {
            break;
        }
        next_batch_size = Ord::min(batch_size * 2, limits.max_batch_size);
    }

    let is_full = matched.len() > pagination_input.limit;
    let has_more = is_full || !exhausted;

    if matched.is_empty() && !exhausted {
        return Err(ApiGqlError::from_gql_error(async_graphql::Error::new(
            format!(
                "no record matched the rank filter among the {scanned} records scanned; \
            narrow the query with other filters (player, map, date or time)"
            ),
        )));
    }

    matched.truncate(pagination_input.limit);

    // The page coming before, in scan order, ends where this scan started.
    let near_resume = first_scanned
        .filter(|_| pagination_input.get_cursor().is_some())
        .filter(|position| {
            matched
                .first()
                .is_none_or(|(record, _)| record_date_position(record) != *position)
        });
    // The page coming after, in scan order, starts where this scan stopped. When the page is
    // full, the scan stopped at its last record: what it read past it belongs to the next page.
    let far_resume = last_scanned
        .filter(|_| !is_full && !exhausted)
        .filter(|position| {
            matched
                .last()
                .is_none_or(|(record, _)| record_date_position(record) != *position)
        });

    let last_index = matched.len().saturating_sub(1);
    let mut edges = matched
        .into_iter()
        .enumerate()
        .map(|(i, (record, rank))| {
            let near = if i == 0 { near_resume.clone() } else { None };
            let far = if i == last_index {
                far_resume.clone()
            } else {
                None
            };
            // In scan order, `near` comes before the page and `far` after it, which is the
            // other way around when paginating backward.
            let (after, before) = if is_backward {
                (near, far)
            } else {
                (far, near)
            };
            let scan =
                (after.is_some() || before.is_some()).then_some(ScanResume { after, before });
            record_date_edge(record, rank, scan)
        })
        .collect::<Vec<_>>();

    if is_backward {
        edges.reverse();
    }

    let mut connection = if is_backward {
        connection::Connection::new(has_more, true)
    } else {
        connection::Connection::new(pagination_input.get_cursor().is_some(), has_more)
    };
    connection.edges.extend(edges);

    Ok(connection)
}

pub(crate) async fn get_records_connection<C: ConnectionTrait + TransactionTrait>(
    conn: &C,
    redis_pool: &RedisPool,
    connection_parameters: ConnectionParameters<RecordDateCursor>,
    event: OptEvent<'_>,
    sort: Option<UnorderedRecordSort>,
    filter: Option<RecordsFilter>,
) -> GqlResult<connection::Connection<ID, RankedRecord>> {
    // Across all the records, a rank filter can only be applied by scanning them (see
    // `get_rank_filtered_records_connection`), which is too slow without a player or a map to
    // narrow the scan.
    if filter.as_ref().is_some_and(RecordsFilter::has_rank_filter) {
        return Err(ApiGqlError::from_gql_error(async_graphql::Error::new(
            "the rankGt and rankLt filters are only supported by the records connections of a \
            player or a map",
        )));
    }

    let base_query = apply_filter(global_records::Entity::find(), filter.as_ref());

    get_records_connection_impl(
        conn,
        redis_pool,
        connection_parameters,
        event,
        sort,
        base_query,
        filter.as_ref(),
        RankScanLimits::DEFAULT,
    )
    .await
}

/// Returns a page of all the records of a player on a map, not only their personal best.
///
/// A player can have thousands of records on a single map (more than 5000 for the most active
/// ones), hence the pagination. The records are ordered by date like the other records
/// connections, using the `(record_player_id, map_id, record_date)` index.
pub(crate) async fn get_records_history_connection<C>(
    conn: &C,
    player_id: u32,
    map_id: u32,
    connection_parameters: ConnectionParameters<RecordDateCursor>,
    sort: Option<UnorderedRecordSort>,
) -> GqlResult<connection::Connection<ID, Record>>
where
    C: ConnectionTrait + TransactionTrait,
{
    let pagination_input = PaginationInput::try_from_input(connection_parameters)?;

    // Same convention as the other records connections: the most recent records come first by
    // default.
    let is_sort_asc = matches!(
        sort,
        Some(UnorderedRecordSort {
            field: UnorderedRecordSortableField::Date,
            order: Some(SortOrder::Descending),
        })
    );

    // The PB and the page are read in the same snapshot, so a record saved in between can't
    // leave the page without any PB.
    sync::transaction_with_config(
        conn,
        None,
        Some(sea_orm::AccessMode::ReadOnly),
        async |txn| {
            // Same rule as `global_records`: on equal times, the most recent record is the PB.
            // The best time is looked up first: it's a single read of the
            // `(record_player_id, map_id, time)` index, and only the few records with that
            // time are sorted then, instead of all the records of the player on the map.
            let best_time = records::Entity::find()
                .select_only()
                .expr(records::Column::Time.min())
                .filter(records::Column::RecordPlayerId.eq(player_id))
                .filter(records::Column::MapId.eq(map_id))
                .into_query();

            let pb_id: Option<u32> = records::Entity::find()
                .select_only()
                .column(records::Column::RecordId)
                .filter(records::Column::RecordPlayerId.eq(player_id))
                .filter(records::Column::MapId.eq(map_id))
                .filter(records::Column::Time.in_subquery(best_time))
                .order_by_desc(records::Column::RecordDate)
                .order_by_desc(records::Column::RecordId)
                .into_tuple()
                .one(txn)
                .await?;

            let mut query = records::Entity::find()
                .filter(records::Column::RecordPlayerId.eq(player_id))
                .filter(records::Column::MapId.eq(map_id))
                .paginate_cursor_by((records::Column::RecordDate, records::Column::RecordId));

            apply_cursor_input(&mut query, &pagination_input);

            if is_sort_asc {
                query.asc();
            } else {
                query.desc();
            }

            let PaginationResult {
                mut connection,
                iter: records,
            } = get_paginated(txn, query, &pagination_input).await?;

            connection.edges.extend(records.map(|record| {
                connection::Edge::new(
                    ID(RecordDateCursor {
                        record_date: record.record_date.and_utc(),
                        data: record.record_id,
                        scan: None,
                    }
                    .encode_cursor()),
                    Record {
                        is_pb: pb_id == Some(record.record_id),
                        inner: record,
                    },
                )
            }));

            Ok(connection)
        },
    )
    .await
}

#[async_graphql::Object]
impl QueryRoot {
    async fn event_edition_from_mx_id(
        &self,
        ctx: &async_graphql::Context<'_>,
        mx_id: i64,
    ) -> GqlResult<Option<EventEdition<'_>>> {
        let conn = ctx.data_unchecked::<DbConn>();

        let edition = event_edition::Entity::find()
            .filter(event_edition::Column::MxId.eq(mx_id))
            .one(conn)
            .await?;

        Ok(match edition {
            Some(edition) => Some(EventEdition::from_inner(conn, edition).await?),
            None => None,
        })
    }

    async fn mappack(
        &self,
        ctx: &async_graphql::Context<'_>,
        mappack_id: String,
    ) -> GqlResult<Mappack> {
        let res = mappack::get_mappack(ctx, mappack_id).await?;
        Ok(res)
    }

    async fn event(&self, ctx: &async_graphql::Context<'_>, handle: String) -> GqlResult<Event> {
        let conn = ctx.data_unchecked::<DbConn>();
        let event = must::have_event_handle(conn, &handle).await?;

        Ok(event.into())
    }

    async fn events(&self, ctx: &async_graphql::Context<'_>) -> GqlResult<Vec<Event>> {
        let conn = ctx.data_unchecked::<DbConn>();

        let r = event_entity::Entity::find()
            .reverse_join(event_edition::Entity)
            .filter(
                Expr::col(event_edition::Column::StartDate)
                    .lt(Func::cust("SYSDATE"))
                    .and(
                        event_edition::Column::Ttl
                            .is_null()
                            .or(Func::cust("SYSDATE").lt(Func::cust("TIMESTAMPADD")
                                .arg(Expr::custom_keyword("SECOND"))
                                .arg(Expr::col(event_edition::Column::Ttl))
                                .arg(Expr::col(event_edition::Column::StartDate)))),
                    ),
            )
            .group_by(event_entity::Column::Id)
            .into_model()
            .all(conn)
            .await?;

        Ok(r)
    }

    async fn trending_event_editions(
        &self,
        ctx: &async_graphql::Context<'_>,
        last_days: Option<u8>,
        limit: Option<u64>,
    ) -> GqlResult<Vec<EventEdition<'_>>> {
        let conn = ctx.data_unchecked::<DbConn>();

        let limit = Ord::min(limit.unwrap_or(3), 5);
        let last_days = last_days.map(|d| Ord::min(d, 30));

        let editions = event_edition::Entity::find()
            .reverse_join(event_edition_records::Entity)
            .join(
                sea_orm::JoinType::InnerJoin,
                event_edition_records::Relation::Records.def(),
            )
            .apply_if(last_days, |query, last_days| {
                query.filter(
                    Expr::current_timestamp().lt(Func::cust("TIMESTAMPADD")
                        .arg(Expr::custom_keyword("DAY"))
                        .arg(last_days)
                        .arg(Expr::col((records::Entity, records::Column::RecordDate)))),
                )
            })
            .find_also_related(event_entity::Entity)
            .expr_as(Expr::col(Asterisk).count(), "records_count")
            .group_by(event_edition::Column::EventId)
            .group_by(event_edition::Column::Id)
            .order_by_desc(Expr::col("records_count"))
            .limit(limit)
            .all(conn)
            .await?
            .into_iter()
            .map(|(edition, event)| {
                GqlResult::Ok(EventEdition {
                    event: Cow::Owned(
                        event
                            .ok_or_else(|| {
                                internal!("event {} should be present", edition.event_id)
                            })?
                            .into(),
                    ),
                    inner: edition,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        Ok(editions)
    }

    async fn record(
        &self,
        ctx: &async_graphql::Context<'_>,
        record_id: u32,
    ) -> GqlResult<RankedRecord> {
        let db = ctx.data_unchecked::<Database>();
        let conn = ctx.data_unchecked::<DbConn>();

        sync::transaction(conn, async |txn| {
            get_record(txn, &db.redis_pool, record_id, Default::default()).await
        })
        .await
    }

    async fn map(&self, ctx: &async_graphql::Context<'_>, game_id: String) -> GqlResult<Map> {
        let conn = ctx.data_unchecked::<DbConn>();

        let opt_map = records_lib::map::get_map_from_uid(conn, &game_id).await?;

        opt_map
            .ok_or_else(|| ApiGqlError::from_map_not_found_error(game_id))
            .map(From::from)
    }

    async fn player(&self, ctx: &async_graphql::Context<'_>, login: String) -> GqlResult<Player> {
        let conn = ctx.data_unchecked::<DbConn>();

        let opt_player = players::Entity::find()
            .filter(players::Column::Login.eq(&login))
            .one(conn)
            .await?;

        opt_player
            .ok_or_else(|| ApiGqlError::from_player_not_found_error(login))
            .map(From::from)
    }

    async fn records(
        &self,
        ctx: &async_graphql::Context<'_>,
        date_sort_by: Option<SortState>,
    ) -> GqlResult<Vec<RankedRecord>> {
        let db = ctx.data_unchecked::<Database>();
        let conn = ctx.data_unchecked::<DbConn>();

        sync::transaction(conn, async |txn| {
            get_records(txn, &db.redis_pool, date_sort_by, Default::default()).await
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn players(
        &self,
        ctx: &async_graphql::Context<'_>,
        after: Option<String>,
        before: Option<String>,
        first: Option<i32>,
        last: Option<i32>,
        filter: Option<PlayersFilter>,
        sort: Option<PlayerMapRankingSort>,
    ) -> GqlResult<connection::Connection<ID, PlayerWithScore>> {
        let db = ctx.data_unchecked::<Database>();

        connection::query_with(
            after,
            before,
            first,
            last,
            |after, before, first, last| async move {
                let input = ConnectionInputBuilder::new(ConnectionParameters {
                    after,
                    before,
                    first,
                    last,
                })
                .with_filter(filter)
                .with_sort(sort)
                .build(player_ranking());

                // The SQL connection is taken before the Redis one: a request must never wait
                // for a connection of one pool while it holds one of the other.
                sync::transaction_with_config(
                    &db.sql_conn,
                    None,
                    Some(sea_orm::AccessMode::ReadOnly),
                    async |txn| {
                        let mut redis_conn = db.redis_pool.get().await?;
                        get_players_connection(txn, &mut redis_conn, input).await
                    },
                )
                .await
            },
        )
        .await
        .map_err(error::map_gql_err)
    }

    #[allow(clippy::too_many_arguments)]
    async fn maps(
        &self,
        ctx: &async_graphql::Context<'_>,
        after: Option<String>,
        before: Option<String>,
        first: Option<i32>,
        last: Option<i32>,
        filter: Option<MapsFilter>,
        sort: Option<PlayerMapRankingSort>,
    ) -> GqlResult<connection::Connection<ID, MapWithScore>> {
        let db = ctx.data_unchecked::<Database>();

        connection::query_with(
            after,
            before,
            first,
            last,
            |after, before, first, last| async move {
                let input = ConnectionInputBuilder::new(ConnectionParameters {
                    after,
                    before,
                    first,
                    last,
                })
                .with_filter(filter)
                .with_sort(sort)
                .build(map_ranking());

                // The SQL connection is taken before the Redis one: a request must never wait
                // for a connection of one pool while it holds one of the other.
                sync::transaction_with_config(
                    &db.sql_conn,
                    None,
                    Some(sea_orm::AccessMode::ReadOnly),
                    async |txn| {
                        let mut redis_conn = db.redis_pool.get().await?;
                        get_maps_connection(txn, &mut redis_conn, input).await
                    },
                )
                .await
            },
        )
        .await
        .map_err(error::map_gql_err)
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
        sort: Option<UnorderedRecordSort>,
        filter: Option<RecordsFilter>,
    ) -> GqlResult<connection::Connection<ID, RankedRecord>> {
        let db = ctx.data_unchecked::<Database>();

        connection::query_with(
            after,
            before,
            first,
            last,
            |after, before, first, last| async move {
                get_records_connection(
                    &db.sql_conn,
                    &db.redis_pool,
                    ConnectionParameters {
                        after,
                        before,
                        first,
                        last,
                    },
                    Default::default(),
                    sort,
                    filter,
                )
                .await
            },
        )
        .await
        .map_err(error::map_gql_err)
    }

    /// Returns the history of the records of a player on a map.
    ///
    /// Unlike the other records connections, it isn't limited to the personal best of the
    /// player: it also returns the records they made before and after it.
    #[allow(clippy::too_many_arguments)]
    async fn records_history(
        &self,
        ctx: &async_graphql::Context<'_>,
        #[graphql(desc = "The login of the player")] login: String,
        #[graphql(desc = "The UID of the map")] map_uid: String,
        #[graphql(desc = "Cursor to fetch records after (for forward pagination)")] after: Option<
            String,
        >,
        #[graphql(desc = "Cursor to fetch records before (for backward pagination)")]
        before: Option<String>,
        #[graphql(desc = "Number of records to fetch (default: 50, max: 100)")] first: Option<i32>,
        #[graphql(desc = "Number of records to fetch from the end (for backward pagination)")] last: Option<i32>,
        sort: Option<UnorderedRecordSort>,
    ) -> GqlResult<connection::Connection<ID, Record>> {
        let conn = ctx.data_unchecked::<DbConn>();

        connection::query_with(
            after,
            before,
            first,
            last,
            |after, before, first, last| async move {
                let player = players::Entity::find()
                    .filter(players::Column::Login.eq(&login))
                    .one(conn)
                    .await?
                    .ok_or_else(|| ApiGqlError::from_player_not_found_error(login))?;

                let map = records_lib::map::get_map_from_uid(conn, &map_uid)
                    .await?
                    .ok_or_else(|| ApiGqlError::from_map_not_found_error(map_uid))?;

                get_records_history_connection(
                    conn,
                    player.id,
                    map.id,
                    ConnectionParameters {
                        after,
                        before,
                        first,
                        last,
                    },
                    sort,
                )
                .await
            },
        )
        .await
        .map_err(error::map_gql_err)
    }
}

pub(crate) enum PlayerMapRankingCursor {
    Name(TextCursor),
    Score(F64Cursor),
}

impl From<TextCursor> for PlayerMapRankingCursor {
    #[inline]
    fn from(value: TextCursor) -> Self {
        Self::Name(value)
    }
}

impl From<F64Cursor> for PlayerMapRankingCursor {
    #[inline]
    fn from(value: F64Cursor) -> Self {
        Self::Score(value)
    }
}

impl CursorType for PlayerMapRankingCursor {
    type Error = CursorDecodeError;

    fn decode_cursor(s: &str) -> Result<Self, Self::Error> {
        match F64Cursor::decode_cursor(s) {
            Ok(score) => Ok(score.into()),
            Err(CursorDecodeError {
                kind: CursorDecodeErrorKind::InvalidPrefix,
            }) => match TextCursor::decode_cursor(s) {
                Ok(text) => Ok(text.into()),
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        }
    }

    fn encode_cursor(&self) -> String {
        match self {
            PlayerMapRankingCursor::Name(text_cursor) => text_cursor.encode_cursor(),
            PlayerMapRankingCursor::Score(f64_cursor) => f64_cursor.encode_cursor(),
        }
    }
}

impl IntoExprTuple for &PlayerMapRankingCursor {
    fn into_expr_tuple(self) -> crate::cursors::expr_tuple::ExprTuple {
        match self {
            PlayerMapRankingCursor::Name(name) => IntoExprTuple::into_expr_tuple(name),
            PlayerMapRankingCursor::Score(score) => IntoExprTuple::into_expr_tuple(score),
        }
    }
}

impl From<&PlayerMapRankingCursor> for ValueTuple {
    fn from(value: &PlayerMapRankingCursor) -> Self {
        match value {
            PlayerMapRankingCursor::Name(name) => ValueTuple::from(name),
            PlayerMapRankingCursor::Score(score) => ValueTuple::from(score),
        }
    }
}

/// Returns the rank of each member in the player or map ranking at `key`.
///
/// The members come with their score in the DB.
///
/// Members with equal scores share the same rank, which is the number of members with a strictly
/// higher score, plus one. This is the same convention as the [records ranks][records_lib::ranks].
///
/// Unlike the records leaderboards, the player/map rankings are only filled by the SOCC, so a
/// member missing from Redis (or the key being absent) is reported as an error, rather than
/// silently ranking everyone first. The exception is a member with a score of 0 in the DB, which
/// may have been created after the last ranking update: it's ranked with a score of 0.
async fn get_ranking_ranks<S, I>(
    redis_conn: &mut RedisConnection,
    key: &S,
    members: I,
) -> GqlResult<Vec<i32>>
where
    S: ToSingleRedisArg + Send + Sync,
    I: IntoIterator<Item = (u32, f64)>,
{
    let members = members.into_iter().collect::<Vec<_>>();
    if members.is_empty() {
        return Ok(Vec::new());
    }

    let mut pipe = redis::pipe();
    for (member, _) in &members {
        pipe.zscore(key, member);
    }
    let scores: Vec<Option<f64>> = pipe.query_async(redis_conn).await?;

    let has_unranked_zero = members
        .iter()
        .zip(&scores)
        .any(|((_, db_score), score)| score.is_none() && *db_score == 0.);
    if has_unranked_zero {
        let key_exists: bool = redis::cmd("EXISTS")
            .arg(key)
            .query_async(redis_conn)
            .await?;
        if !key_exists {
            return Err(internal!("the player/map ranking should exist").into());
        }
    }

    let mut pipe = redis::pipe();
    for ((member, db_score), score) in members.iter().zip(scores) {
        let score = match score {
            Some(score) => score,
            None if *db_score == 0. => 0.,
            None => {
                return Err(internal!(
                    "member {member} should be present in the player/map ranking"
                )
                .into());
            }
        };
        pipe.zcount(key, format!("({score}"), "+inf");
    }
    let counts: Vec<i32> = pipe.query_async(redis_conn).await?;

    Ok(counts.into_iter().map(|count| count + 1).collect())
}

/// The columns shared by the tables of the current ranking scores of the players and the maps.
#[derive(DeriveIden)]
enum RankingScoreColumn {
    IsGlobal,
    Score,
}

/// Describes the tables of one kind of ranked item (players or maps).
struct RankedItemTables {
    /// The table of the items, like `players`.
    items: DynIden,
    /// The columns of the items to select.
    columns: Vec<DynIden>,
    /// The table of their current ranking scores, like `player_ranking_score`.
    scores: DynIden,
    /// The column referencing the item in the scores table, like `player_id`.
    item_id: DynIden,
}

impl RankedItemTables {
    fn players() -> Self {
        Self {
            items: players::Entity.into_iden(),
            columns: players::Column::iter().map(IntoIden::into_iden).collect(),
            scores: player_ranking_score::Entity.into_iden(),
            item_id: player_ranking_score::Column::PlayerId.into_iden(),
        }
    }

    fn maps() -> Self {
        Self {
            items: maps::Entity.into_iden(),
            columns: maps::Column::iter().map(IntoIden::into_iden).collect(),
            scores: map_ranking_score::Entity.into_iden(),
            item_id: map_ranking_score::Column::MapId.into_iden(),
        }
    }

    fn item_columns(&self) -> impl Iterator<Item = (DynIden, DynIden)> + '_ {
        self.columns
            .iter()
            .map(|col| (self.items.clone(), col.clone()))
    }

    fn score_matches_item(&self) -> SimpleExpr {
        Expr::col((self.scores.clone(), self.item_id.clone()))
            .equals((self.items.clone(), Alias::new("id")))
            .and(Expr::col((self.scores.clone(), RankingScoreColumn::IsGlobal)).eq(false))
    }

    /// The items with a non-zero score in the periodic ranking, with their score.
    ///
    /// When sorting by score, the rows must be read from the `(is_global, score, id)` index of
    /// the scores table, so the scan can stop after the page instead of sorting every item.
    /// MariaDB prefers scanning the items table followed by a filesort otherwise, so the join
    /// order is forced on MySQL.
    fn scored(&self, backend: DbBackend) -> SelectStatement {
        let join_type = if backend == DbBackend::MySql {
            sea_orm::JoinType::StraightJoin
        } else {
            sea_orm::JoinType::InnerJoin
        };

        SelectStatement::new()
            .columns(self.item_columns())
            .expr_as(
                Expr::col((self.scores.clone(), RankingScoreColumn::Score)),
                "score",
            )
            .from(self.scores.clone())
            .join(join_type, self.items.clone(), self.score_matches_item())
            .take()
    }

    /// The items with a score of 0 in the periodic ranking, which have no row in the scores
    /// table.
    fn unscored(&self) -> SelectStatement {
        SelectStatement::new()
            .columns(self.item_columns())
            .expr_as(Expr::val(0f64), "score")
            .from(self.items.clone())
            .and_where(
                Expr::exists(
                    SelectStatement::new()
                        .expr(Expr::val(1))
                        .from(self.scores.clone())
                        .and_where(self.score_matches_item())
                        .take(),
                )
                .not(),
            )
            .take()
    }

    /// All the items, with their score in the periodic ranking.
    fn all(&self) -> SelectStatement {
        SelectStatement::new()
            .columns(self.item_columns())
            .expr_as(
                Func::coalesce([
                    Expr::col((self.scores.clone(), RankingScoreColumn::Score)),
                    Expr::val(0f64),
                ]),
                "score",
            )
            .from(self.items.clone())
            .join(
                sea_orm::JoinType::LeftJoin,
                self.scores.clone(),
                self.score_matches_item(),
            )
            .take()
    }
}

/// Whether the players/maps should be returned in ascending order of the cursor columns.
fn is_ranking_sort_ascending(sort: Option<PlayerMapRankingSort>) -> bool {
    match sort {
        Some(PlayerMapRankingSort {
            field: PlayerMapRankingSortableField::Rank,
            order: Some(SortOrder::Descending),
        }) => true,
        Some(PlayerMapRankingSort {
            field: PlayerMapRankingSortableField::Rank,
            ..
        })
        | None => false,
        Some(PlayerMapRankingSort {
            field: PlayerMapRankingSortableField::Name,
            order: Some(SortOrder::Descending),
        }) => false,
        Some(PlayerMapRankingSort {
            field: PlayerMapRankingSortableField::Name,
            ..
        }) => true,
    }
}

/// How to fetch a page of players or maps, with their score in the periodic ranking.
struct RankedItemsPage<'a, F> {
    tables: RankedItemTables,
    /// The alias of the items in the query, which the filter and the cursor columns refer to.
    alias: &'static str,
    /// Applies the filters of the request to a query selecting the items as `alias`.
    filter: F,
    /// The column holding the name of the items.
    name_column: DynIden,
    sorts_by_name: bool,
    ascending: bool,
    pagination_input: &'a PaginationInput<PlayerMapRankingCursor>,
}

impl<F> RankedItemsPage<'_, F>
where
    F: Fn(&mut SelectStatement),
{
    /// Selects the items from `inner` as `alias`, and filters them.
    fn filtered(&self, inner: SelectStatement) -> SelectStatement {
        let mut query = SelectStatement::new()
            .expr(Expr::col((self.alias, Asterisk)))
            .from_subquery(inner, self.alias)
            .take();
        (self.filter)(&mut query);
        query
    }

    fn paginated<M>(&self, query: SelectStatement) -> CursorQueryBuilder<SelectModel<M>>
    where
        M: FromQueryResult,
    {
        let order_columns = if self.sorts_by_name {
            Identity::Binary(
                SeaRc::clone(&self.name_column),
                Alias::new("id").into_iden(),
            )
        } else {
            Identity::Binary("score".into_iden(), Alias::new("id").into_iden())
        };
        let mut query =
            CursorQueryBuilder::<SelectModel<M>>::new(query, self.alias.into_iden(), order_columns);
        apply_cursor_input(&mut query, self.pagination_input);
        if self.ascending {
            query.asc();
        } else {
            query.desc();
        }
        query
    }

    /// One page of `inner`, as a subquery to combine with another page.
    fn page_of<M>(&self, inner: SelectStatement, alias: &'static str) -> SelectStatement
    where
        M: FromQueryResult,
    {
        // `get_paginated` fetches one more row to know if there's another page.
        let limit = self.pagination_input.limit as u64 + 1;
        let mut query = self.paginated::<M>(self.filtered(inner));
        match self.pagination_input.dir {
            PaginationDirection::After { .. } => query.first(limit),
            PaginationDirection::Before { .. } => query.last(limit),
        };
        SelectStatement::new()
            .column(Asterisk)
            .from_subquery(query.into_statement(), alias)
            .take()
    }

    async fn fetch<C, M, T>(self, conn: &C) -> GqlResult<(connection::Connection<ID, T>, Vec<M>)>
    where
        C: ConnectionTrait,
        M: FromQueryResult + Send + Sync,
        T: async_graphql::OutputType,
    {
        let query = if self.sorts_by_name {
            self.paginated::<M>(self.filtered(self.tables.all()))
        } else {
            // The items with a score of 0 aren't stored in the scores table, and rank after all
            // the others. So the page is taken out of a page of the scored items, followed by
            // a page of the other ones, which are both cheap to read in order.
            let pages = self
                .page_of::<M>(self.tables.scored(conn.get_database_backend()), "scored")
                .union(
                    sea_orm::sea_query::UnionType::All,
                    self.page_of::<M>(self.tables.unscored(), "unscored"),
                )
                .take();
            self.paginated::<M>(
                SelectStatement::new()
                    .expr(Expr::col((self.alias, Asterisk)))
                    .from_subquery(pages, self.alias)
                    .take(),
            )
        };

        let PaginationResult { connection, iter } =
            get_paginated(conn, query, self.pagination_input).await?;
        Ok((connection, iter.collect()))
    }
}

pub(crate) type PlayersConnectionInput<S = PlayerRanking> =
    ConnectionInput<PlayerMapRankingCursor, PlayersFilter, PlayerMapRankingSort, S>;

#[derive(FromQueryResult)]
struct PlayerWithScoreRow {
    #[sea_orm(nested)]
    player: players::Model,
    score: f64,
}

pub(crate) async fn get_players_connection<C, S>(
    conn: &C,
    redis_conn: &mut RedisConnection,
    input: PlayersConnectionInput<S>,
) -> GqlResult<connection::Connection<ID, PlayerWithScore>>
where
    C: ConnectionTrait,
    S: ToSingleRedisArg + Send + Sync,
{
    let pagination_input = PaginationInput::try_from_input(input.connection_parameters)?;
    let cursor_encoder = match input.sort.map(|s| s.field) {
        Some(PlayerMapRankingSortableField::Name) => |player: &PlayerWithScoreRow| {
            TextCursor {
                text: player.player.unstyled_name.clone(),
                data: player.player.id,
            }
            .encode_cursor()
        },
        _ => |player: &PlayerWithScoreRow| {
            F64Cursor {
                score: player.score,
                data: player.player.id,
            }
            .encode_cursor()
        },
    };

    let sorts_by_name = matches!(
        (
            pagination_input.get_cursor(),
            input.sort.as_ref().map(|s| s.field),
        ),
        (Some(PlayerMapRankingCursor::Name(_)), _)
            | (None, Some(PlayerMapRankingSortableField::Name))
    );

    let filter = input.filter;
    let (mut connection, players) = RankedItemsPage {
        tables: RankedItemTables::players(),
        alias: "player",
        filter: |query: &mut SelectStatement| {
            let Some(filter) = &filter else {
                return;
            };
            if let Some(login) = &filter.player_login {
                query.and_where(login.to_condition(Expr::col(("player", players::Column::Login))));
            }
            if let Some(name) = &filter.player_name {
                query.and_where(
                    name.to_condition(Expr::col(("player", players::Column::UnstyledName))),
                );
            }
        },
        name_column: players::Column::UnstyledName.into_iden(),
        sorts_by_name,
        ascending: is_ranking_sort_ascending(input.sort),
        pagination_input: &pagination_input,
    }
    .fetch::<_, PlayerWithScoreRow, PlayerWithScore>(conn)
    .await?;

    connection.edges.reserve(players.len());

    let ranks = get_ranking_ranks(
        redis_conn,
        &input.source,
        players
            .iter()
            .map(|player| (player.player.id, player.score)),
    )
    .await?;

    for (player, rank) in players.into_iter().zip(ranks) {
        connection.edges.push(connection::Edge::new(
            ID((cursor_encoder)(&player)),
            PlayerWithScore {
                rank,
                player: player.player.into(),
                score: player.score,
            },
        ));
    }

    Ok(connection)
}

pub(crate) type MapsConnectionInput<S = MapRanking> =
    ConnectionInput<PlayerMapRankingCursor, MapsFilter, PlayerMapRankingSort, S>;

#[derive(FromQueryResult)]
struct MapWithScoreRow {
    #[sea_orm(nested)]
    map: maps::Model,
    score: f64,
}

pub(crate) async fn get_maps_connection<C, S>(
    conn: &C,
    redis_conn: &mut RedisConnection,
    input: MapsConnectionInput<S>,
) -> GqlResult<connection::Connection<ID, MapWithScore>>
where
    C: ConnectionTrait,
    S: ToSingleRedisArg + Send + Sync,
{
    let pagination_input = PaginationInput::try_from_input(input.connection_parameters)?;
    let cursor_encoder = match input.sort.map(|s| s.field) {
        Some(PlayerMapRankingSortableField::Name) => |map: &MapWithScoreRow| {
            TextCursor {
                text: map.map.unstyled_name.clone(),
                data: map.map.id,
            }
            .encode_cursor()
        },
        _ => |map: &MapWithScoreRow| {
            F64Cursor {
                score: map.score,
                data: map.map.id,
            }
            .encode_cursor()
        },
    };

    let sorts_by_name = matches!(
        pagination_input.get_cursor(),
        Some(PlayerMapRankingCursor::Name(_))
    ) || matches!(
        input.sort.as_ref().map(|s| s.field),
        Some(PlayerMapRankingSortableField::Name)
    );

    let filter = input.filter;
    let (mut connection, maps) = RankedItemsPage {
        tables: RankedItemTables::maps(),
        alias: "map",
        filter: |query: &mut SelectStatement| {
            let Some(filter) = &filter else {
                return;
            };
            if let Some(author) = &filter.author {
                query.join_as(
                    sea_orm::JoinType::InnerJoin,
                    players::Entity,
                    "author",
                    Expr::col(("author", players::Column::Id))
                        .eq(Expr::col(("map", maps::Column::PlayerId))),
                );
                if let Some(login) = &author.player_login {
                    query.and_where(
                        login.to_condition(Expr::col(("author", players::Column::Login))),
                    );
                }
                if let Some(name) = &author.player_name {
                    query.and_where(
                        name.to_condition(Expr::col(("author", players::Column::UnstyledName))),
                    );
                }
            }
            if let Some(uid) = &filter.map_uid {
                query.and_where(uid.to_condition(Expr::col(("map", maps::Column::GameId))));
            }
            if let Some(name) = &filter.map_name {
                query.and_where(name.to_condition(Expr::col(("map", maps::Column::UnstyledName))));
            }
        },
        name_column: maps::Column::UnstyledName.into_iden(),
        sorts_by_name,
        ascending: is_ranking_sort_ascending(input.sort),
        pagination_input: &pagination_input,
    }
    .fetch::<_, MapWithScoreRow, MapWithScore>(conn)
    .await?;

    connection.edges.reserve(maps.len());

    let ranks = get_ranking_ranks(
        redis_conn,
        &input.source,
        maps.iter().map(|map| (map.map.id, map.score)),
    )
    .await?;

    for (map, rank) in maps.into_iter().zip(ranks) {
        connection.edges.push(connection::Edge::new(
            ID((cursor_encoder)(&map)),
            MapWithScore {
                rank,
                map: map.map.into(),
                score: map.score,
            },
        ));
    }

    Ok(connection)
}
