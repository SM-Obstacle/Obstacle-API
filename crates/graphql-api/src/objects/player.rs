use async_graphql::dataloader::DataLoader;
use async_graphql::{Enum, ID, connection};
use entity::{event_edition, event_edition_records, global_records, players, records, role};
use records_lib::{Database, ranks};
use records_lib::{RedisPool, error::RecordsError, opt_event::OptEvent, sync};
use sea_orm::{
    ColumnTrait as _, ConnectionTrait, EntityTrait as _, FromQueryResult, JoinType,
    QueryFilter as _, QueryOrder as _, QuerySelect as _, StreamTrait, TransactionTrait,
    sea_query::{Asterisk, Expr, ExprTrait as _, Func, SelectStatement},
};

use crate::cursors::RecordDateCursor;
use crate::loaders::player_role::PlayerRoleLoader;
use crate::loaders::player_score::PlayerScoreLoader;
use crate::objects::records_filter::RecordsFilter;
use crate::objects::root::{RankScanLimits, get_records_connection_impl};
use crate::objects::sort::UnorderedRecordSort;
use crate::utils::records_filter::apply_filter;
use crate::{
    cursors::ConnectionParameters,
    error::GqlResult,
    objects::{ranked_record::RankedRecord, sort_state::SortState},
};

use crate::error;

#[derive(Copy, Clone, Default, Eq, PartialEq, Enum)]
#[repr(u8)]
enum PlayerRole {
    #[default]
    Player = 0,
    Moderator = 1,
    Admin = 2,
}

impl TryFrom<role::Model> for PlayerRole {
    type Error = RecordsError;

    fn try_from(role: role::Model) -> Result<Self, Self::Error> {
        if role.id < 3 {
            // SAFETY: enum is repr(u8) and role id is in range
            Ok(unsafe { std::mem::transmute::<u8, PlayerRole>(role.id) })
        } else {
            Err(RecordsError::UnknownRole(role.id, role.role_name))
        }
    }
}

pub(crate) async fn get_player_records_amount<C: ConnectionTrait>(
    conn: &C,
    player_id: u32,
) -> GqlResult<usize> {
    // This counts the rows of the `global_records` view for the player, without going through the
    // view. The view finds personal bests with two anti-joins of `records` on itself, and the plan
    // MariaDB picks for them depends on the sampled index statistics: when it joins on the map
    // index alone, it reads every record of each map the player played for each of their records,
    // which took over 30 seconds for players with thousands of attempts on a few maps.
    //
    // Here, every access to `records` is a lookup on the player prefix of
    // `idx_records_on_player_map_time`, so the cost only grows with the player's own records.
    // Like in the view, a personal best made in an event edition on its original maps is left out.
    use event_edition as ee;
    use event_edition_records as eer;

    // The lowest time of the player on each map.
    let best_times = SelectStatement::new()
        .column(records::Column::MapId)
        .expr_as(Func::min(Expr::col(records::Column::Time)), "time")
        .from(records::Entity)
        .and_where(records::Column::RecordPlayerId.eq(player_id))
        .group_by_col(records::Column::MapId)
        .take();

    // The personal best of the player on each map: the latest record with the lowest time.
    let pbs = SelectStatement::new()
        .column(("r", records::Column::MapId))
        .expr_as(
            Func::max(Expr::col(("r", records::Column::RecordId))),
            "record_id",
        )
        .from_as(records::Entity, "r")
        .join_subquery(
            JoinType::InnerJoin,
            best_times,
            "best",
            Expr::col(("best", records::Column::MapId))
                .equals(("r", records::Column::MapId))
                .and(Expr::col(("best", "time")).equals(("r", records::Column::Time))),
        )
        .and_where(Expr::col(("r", records::Column::RecordPlayerId)).eq(player_id))
        .group_by_col(("r", records::Column::MapId))
        .take();

    // Whether the personal best was made in an event edition on its original maps.
    let in_original_event = SelectStatement::new()
        .expr(Expr::val(1))
        .from(eer::Entity)
        .inner_join(
            ee::Entity,
            Expr::col((ee::Entity, ee::Column::EventId))
                .equals((eer::Entity, eer::Column::EventId))
                .and(
                    Expr::col((ee::Entity, ee::Column::Id))
                        .equals((eer::Entity, eer::Column::EditionId)),
                ),
        )
        .and_where(Expr::col((eer::Entity, eer::Column::RecordId)).equals(("pb", "record_id")))
        .and_where(Expr::col((ee::Entity, ee::Column::NonOriginalMaps)).eq(0))
        .take();

    let count = SelectStatement::new()
        .expr_as(Func::count(Expr::col(Asterisk)), "num_items")
        .from_subquery(pbs, "pb")
        .and_where(Expr::exists(in_original_event).not())
        .take();

    let amount = conn
        .query_one(&count)
        .await?
        .map(|row| row.try_get::<i64>("", "num_items"))
        .transpose()?
        .unwrap_or(0);
    Ok(amount as usize)
}

#[derive(Debug, Clone, FromQueryResult)]
pub struct Player {
    #[sea_orm(nested)]
    pub inner: players::Model,
}

impl From<players::Model> for Player {
    fn from(inner: players::Model) -> Self {
        Self { inner }
    }
}

#[async_graphql::Object]
impl Player {
    pub async fn id(&self) -> ID {
        ID(format!("v0:Player:{}", self.inner.id))
    }

    async fn login(&self) -> &str {
        &self.inner.login
    }

    async fn name(&self) -> &str {
        &self.inner.name
    }

    async fn join_date(&self) -> Option<chrono::NaiveDateTime> {
        self.inner.join_date
    }

    async fn records_amount(&self, ctx: &async_graphql::Context<'_>) -> GqlResult<usize> {
        let conn = ctx.data_unchecked::<sea_orm::DbConn>();
        get_player_records_amount(conn, self.inner.id).await
    }

    async fn zone_path(&self) -> Option<&str> {
        self.inner.zone_path.as_deref()
    }

    async fn score(&self, ctx: &async_graphql::Context<'_>) -> f64 {
        let loader = ctx.data_unchecked::<DataLoader<PlayerScoreLoader>>();
        loader
            .load_one(self.inner.id)
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    async fn role(&self, ctx: &async_graphql::Context<'_>) -> GqlResult<PlayerRole> {
        let role_loader = ctx.data_unchecked::<DataLoader<PlayerRoleLoader>>();
        let role = role_loader
            .load_one(self.inner.role)
            .await?
            .map(TryFrom::try_from)
            .transpose()?
            .unwrap_or_default();
        Ok(role)
    }

    async fn records(
        &self,
        ctx: &async_graphql::Context<'_>,
        date_sort_by: Option<SortState>,
    ) -> GqlResult<Vec<RankedRecord>> {
        let db = ctx.data_unchecked::<Database>();

        records_lib::assert_future_send(sync::transaction(&db.sql_conn, async |txn| {
            get_player_records(
                txn,
                &db.redis_pool,
                self.inner.id,
                Default::default(),
                date_sort_by,
            )
            .await
        }))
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
                get_player_records_connection(
                    &db.sql_conn,
                    &db.redis_pool,
                    self.inner.id,
                    Default::default(),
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

async fn get_player_records<C: ConnectionTrait + StreamTrait>(
    conn: &C,
    redis_pool: &RedisPool,
    player_id: u32,
    event: OptEvent<'_>,
    date_sort_by: Option<SortState>,
) -> GqlResult<Vec<RankedRecord>> {
    // Query the records with these ids

    let records = global_records::Entity::find()
        .filter(global_records::Column::RecordPlayerId.eq(player_id))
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

pub(crate) async fn get_player_records_connection<C>(
    conn: &C,
    redis_pool: &RedisPool,
    player_id: u32,
    event: OptEvent<'_>,
    connection_parameters: ConnectionParameters<RecordDateCursor>,
    sort: Option<UnorderedRecordSort>,
    filter: Option<RecordsFilter>,
) -> GqlResult<connection::Connection<ID, RankedRecord>>
where
    C: ConnectionTrait + TransactionTrait,
{
    let base_query = apply_filter(
        global_records::Entity::find().filter(global_records::Column::RecordPlayerId.eq(player_id)),
        filter.as_ref(),
    );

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
