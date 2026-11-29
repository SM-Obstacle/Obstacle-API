use entity::{global_event_records, global_records, maps, players, records};
use records_lib::{RedisConnection, opt_event::OptEvent, ranks};
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, JoinType, QueryFilter as _, QuerySelect as _,
    RelationDef, RelationTrait as _, Select,
    prelude::Expr,
    sea_query::{Condition, ExprTrait as _},
};

use crate::{error::GqlResult, objects::records_filter::RecordsFilter};

pub trait RecordsTableFilterConstructor {
    type Column: ColumnTrait;

    const COL_RECORD_DATE: Self::Column;
    const COL_TIME: Self::Column;

    fn get_players_relation() -> RelationDef;

    fn get_maps_relation() -> RelationDef;
}

impl RecordsTableFilterConstructor for global_records::Entity {
    type Column = global_records::Column;

    const COL_RECORD_DATE: Self::Column = global_records::Column::RecordDate;
    const COL_TIME: Self::Column = global_records::Column::Time;

    fn get_players_relation() -> RelationDef {
        global_records::Relation::Players.def()
    }

    fn get_maps_relation() -> RelationDef {
        global_records::Relation::Maps.def()
    }
}

impl RecordsTableFilterConstructor for records::Entity {
    type Column = records::Column;

    const COL_RECORD_DATE: Self::Column = records::Column::RecordDate;

    const COL_TIME: Self::Column = records::Column::Time;

    fn get_players_relation() -> RelationDef {
        records::Relation::Players.def()
    }

    fn get_maps_relation() -> RelationDef {
        records::Relation::Maps.def()
    }
}

impl RecordsTableFilterConstructor for global_event_records::Entity {
    type Column = global_event_records::Column;

    const COL_RECORD_DATE: Self::Column = global_event_records::Column::RecordDate;

    const COL_TIME: Self::Column = global_event_records::Column::Time;

    fn get_players_relation() -> RelationDef {
        global_event_records::Relation::Players.def()
    }

    fn get_maps_relation() -> RelationDef {
        global_event_records::Relation::Maps.def()
    }
}

/// Applies every filter of the [`RecordsFilter`] that maps to plain SQL.
///
/// The rank bounds aren't among them, because ranks live in Redis: see
/// [`apply_rank_filter_on_map`] for the records of a single map, and the records connection
/// for the ones spanning many maps.
pub fn apply_filter<E>(mut query: Select<E>, filter: Option<&RecordsFilter>) -> Select<E>
where
    E: RecordsTableFilterConstructor + EntityTrait,
{
    let Some(filter) = filter else {
        return query;
    };

    // Join with players table if needed for player filters
    if filter.player.is_some() {
        query = query.join_as(JoinType::InnerJoin, E::get_players_relation(), "p");
    }

    // Join with maps table if needed for map filters
    if let Some(m) = &filter.map {
        query = query.join_as(JoinType::InnerJoin, E::get_maps_relation(), "m");

        // Join again with players table if filtering on map author
        if m.author.is_some() {
            query = query.join_as(
                JoinType::InnerJoin,
                maps::Relation::Players.def().from_alias("m"),
                "p2",
            );
        }
    }

    if let Some(filter) = &filter.player {
        // Apply player login filter
        if let Some(login) = &filter.player_login {
            query = query.filter(login.to_condition(Expr::col(("p", players::Column::Login))));
        }

        // Apply player name filter
        if let Some(name) = &filter.player_name {
            query =
                query.filter(name.to_condition(Expr::col(("p", players::Column::UnstyledName))));
        }
    }

    if let Some(filter) = &filter.map {
        // Apply map UID filter
        if let Some(uid) = &filter.map_uid {
            query = query.filter(uid.to_condition(Expr::col(("m", maps::Column::GameId))));
        }

        // Apply map name filter
        if let Some(name) = &filter.map_name {
            query = query.filter(name.to_condition(Expr::col(("m", maps::Column::UnstyledName))));
        }

        if let Some(filter) = &filter.author {
            // Apply player login filter
            if let Some(login) = &filter.player_login {
                query = query.filter(login.to_condition(Expr::col(("p2", players::Column::Login))));
            }

            // Apply player name filter
            if let Some(name) = &filter.player_name {
                query = query
                    .filter(name.to_condition(Expr::col(("p2", players::Column::UnstyledName))));
            }
        }
    }

    // Apply date filters
    if let Some(before_date) = filter.before_date {
        query = query.filter(E::COL_RECORD_DATE.lt(before_date));
    }

    if let Some(after_date) = filter.after_date {
        query = query.filter(E::COL_RECORD_DATE.gt(after_date));
    }

    // Apply time filters
    if let Some(time_gt) = filter.time_gt {
        query = query.filter(E::COL_TIME.gt(time_gt));
    }

    if let Some(time_lt) = filter.time_lt {
        query = query.filter(E::COL_TIME.lt(time_lt));
    }

    query
}

/// Applies the rank bounds of the filter to a query on the records of a single map.
///
/// On a single map, the rank is a non-decreasing function of the time, so a rank bound is
/// exactly a time bound, which the database can serve from an index. The time thresholds are
/// read from the map's Redis leaderboard, at the positions matching the bounds (see
/// [`ranks::get_times_at_positions`]).
///
/// The query must only select records of the map with the provided ID, in the provided event.
pub async fn apply_rank_filter_on_map<E, C>(
    query: Select<E>,
    conn: &C,
    redis_conn: &mut RedisConnection,
    map_id: u32,
    event: OptEvent<'_>,
    filter: Option<&RecordsFilter>,
) -> GqlResult<Select<E>>
where
    E: RecordsTableFilterConstructor + EntityTrait,
    C: ConnectionTrait,
{
    let Some(filter) = filter.filter(|f| f.has_rank_filter()) else {
        return Ok(query);
    };

    // `rank < lt` is `rank <= lt - 1`, and `rank > gt` is read at the position `gt`.
    let le_position = filter.rank_lt.map(|lt| lt as i64 - 1);
    let gt_position = filter.rank_gt.map(|gt| gt as i64);

    let positions = [le_position, gt_position]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let mut times =
        ranks::get_times_at_positions(conn, redis_conn, map_id, &positions, event).await?;
    let gt_time = gt_position.and_then(|_| times.pop()).flatten();
    let le_time = le_position.and_then(|_| times.pop()).flatten();

    let mut condition = Condition::all();

    match le_position {
        // No rank is below 1.
        Some(position) if position < 1 => return Ok(query.filter(Expr::val(1).eq(0))),
        Some(_) => {
            // An empty position is past the end of the leaderboard, so every record ranks
            // below it.
            if let Some(time) = le_time {
                condition = condition.add(E::COL_TIME.lte(time));
            }
        }
        None => (),
    }

    match gt_position {
        // Every rank is above 0.
        Some(position) if position < 1 => (),
        // Nobody can rank past the end of the leaderboard.
        Some(_) => match gt_time {
            Some(time) => condition = condition.add(E::COL_TIME.gt(time)),
            None => return Ok(query.filter(Expr::val(1).eq(0))),
        },
        None => (),
    }

    Ok(query.filter(condition))
}
