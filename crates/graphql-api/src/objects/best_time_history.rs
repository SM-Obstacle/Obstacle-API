//! The history of the best time of a map, globally or in an event edition.
//!
//! Each entry is a record that beat the best time of the map at the moment it was made, i.e. a
//! record that became the new R1. The history is derived from the `records` table, which keeps
//! every finish of the players, PB or not.
//!
//! The history is returned as a plain list rather than a paginated connection: a map's best time
//! is beaten rarely, and less and less often as it gets closer to the limit. On the production
//! data (~1M records over ~20k maps), the longest history has 28 entries and the average is about
//! 3; the map with the most records (11k) has 8. In event editions, the longest has 20 entries.
//!
//! The history isn't computed with a `MIN(time) OVER (ORDER BY record_date)` window function:
//! MariaDB recomputes the frame for every row, which made it quadratic (~1.6s for a map with 11k
//! records). The records of the map are instead streamed in chronological order, and the running
//! minimum is computed here (~10ms for the same map). Only the ID, time and date of the records
//! are read during this scan; the full rows are fetched for the entries of the history.

use std::collections::HashMap;

use async_graphql::{Context, dataloader::DataLoader};
use entity::{event_edition, event_edition_maps, event_edition_records, records};
use futures::StreamExt as _;
use records_lib::{internal, opt_event::OptEvent};
use sea_orm::{
    ColumnTrait as _, ConnectionTrait, EntityTrait as _, ExprTrait as _, QueryFilter as _,
    QueryOrder as _, QuerySelect as _, RelationTrait as _, StreamTrait,
    prelude::Expr,
    sea_query::{Query, SelectStatement},
};

use crate::{
    error::GqlResult,
    loaders::player::PlayerLoader,
    objects::{player::Player, sort_order::SortOrder},
};

/// A record that became the best time of a map when it was made.
#[derive(Debug, Clone)]
pub struct BestTimeHistoryEntry {
    pub record: records::Model,
    /// The best time of the map just before this record, if any.
    pub previous_time: Option<i32>,
    /// The date of the record that beat this one, if any.
    pub beaten_date: Option<chrono::NaiveDateTime>,
}

#[async_graphql::Object]
impl BestTimeHistoryEntry {
    /// The ID of the record.
    async fn id(&self) -> u32 {
        self.record.record_id
    }

    /// The player who made the record.
    async fn player(&self, ctx: &Context<'_>) -> GqlResult<Player> {
        let player = ctx
            .data_unchecked::<DataLoader<PlayerLoader>>()
            .load_one(self.record.record_player_id)
            .await?
            .ok_or_else(|| {
                internal!(
                    "player of record {} not found: {}",
                    self.record.record_id,
                    self.record.record_player_id
                )
            })?;

        Ok(player)
    }

    /// The time of the record, in milliseconds.
    async fn time(&self) -> i32 {
        self.record.time
    }

    /// The best time of the map just before this record, in milliseconds.
    ///
    /// This is null for the first record of the map.
    async fn previous_time(&self) -> Option<i32> {
        self.previous_time
    }

    async fn respawn_count(&self) -> i32 {
        self.record.respawn_count
    }

    /// The date of the record, which is when it became the best time of the map.
    async fn record_date(&self) -> chrono::DateTime<chrono::Utc> {
        self.record.record_date.and_utc()
    }

    /// The date when this record stopped being the best time of the map.
    ///
    /// This is null for the current best time.
    async fn beaten_date(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.beaten_date.map(|date| date.and_utc())
    }

    async fn flags(&self) -> u32 {
        self.record.flags
    }
}

/// The condition matching the event versions of an original map, in an edition with
/// `non_original_maps = 0` (like the `_benchmark` maps of the Benchmark 2).
///
/// Their records are already saved on the original maps, so they don't have any regular records,
/// as for the `global_records` table.
fn is_excluded_map(map_id: u32) -> SelectStatement {
    Query::select()
        .expr(Expr::val(1))
        .from(event_edition_maps::Entity)
        .inner_join(
            event_edition::Entity,
            Expr::col((event_edition::Entity, event_edition::Column::EventId))
                .equals((
                    event_edition_maps::Entity,
                    event_edition_maps::Column::EventId,
                ))
                .and(
                    Expr::col((event_edition::Entity, event_edition::Column::Id)).equals((
                        event_edition_maps::Entity,
                        event_edition_maps::Column::EditionId,
                    )),
                ),
        )
        .and_where(
            Expr::col((
                event_edition_maps::Entity,
                event_edition_maps::Column::MapId,
            ))
            .eq(map_id),
        )
        .and_where(
            Expr::col((
                event_edition_maps::Entity,
                event_edition_maps::Column::OriginalMapId,
            ))
            .is_not_null(),
        )
        .and_where(
            Expr::col((
                event_edition_maps::Entity,
                event_edition_maps::Column::OriginalMapId,
            ))
            .ne(map_id),
        )
        .and_where(
            Expr::col((
                event_edition::Entity,
                event_edition::Column::NonOriginalMaps,
            ))
            .eq(0),
        )
        .to_owned()
}

/// Returns the history of the best time of the map, in the provided order of the record dates
/// (ascending by default).
///
/// A record is part of the history if its time is strictly lower than the time of every record
/// made before it on the map. A record equalizing the best time doesn't become the R1, the
/// earliest one stays the reference.
pub(crate) async fn get_best_time_history<C: ConnectionTrait + StreamTrait>(
    conn: &C,
    map_id: u32,
    event: OptEvent<'_>,
    order: Option<SortOrder>,
) -> GqlResult<Vec<BestTimeHistoryEntry>> {
    let query = records::Entity::find().filter(records::Column::MapId.eq(map_id));

    let query = match event.get() {
        Some((ev, ed)) => query
            .join(
                sea_orm::JoinType::InnerJoin,
                records::Relation::EventEditionRecords.def(),
            )
            .filter(
                event_edition_records::Column::EventId
                    .eq(ev.id)
                    .and(event_edition_records::Column::EditionId.eq(ed.id)),
            ),
        None => query.filter(Expr::exists(is_excluded_map(map_id)).not()),
    };

    // Only the columns needed to find the history are read from every record of the map: the
    // full rows are then fetched for the few records of the history.
    let mut scan = query
        .select_only()
        .columns([
            records::Column::RecordId,
            records::Column::Time,
            records::Column::RecordDate,
        ])
        .order_by_asc(records::Column::RecordDate)
        .order_by_asc(records::Column::RecordId)
        .into_tuple::<(u32, i32, chrono::NaiveDateTime)>()
        .stream(conn)
        .await?;

    // (record_id, time, previous_time, beaten_date)
    let mut bests: Vec<(u32, i32, Option<i32>, Option<chrono::NaiveDateTime>)> = Vec::new();

    while let Some(row) = scan.next().await {
        let (record_id, time, record_date) = row?;
        let previous_time = bests.last().map(|(_, best, ..)| *best);
        if previous_time.is_some_and(|best| time >= best) {
            continue;
        }

        if let Some((.., beaten_date)) = bests.last_mut() {
            *beaten_date = Some(record_date);
        }

        bests.push((record_id, time, previous_time, None));
    }

    drop(scan);

    if bests.is_empty() {
        return Ok(Vec::new());
    }

    let mut records = records::Entity::find()
        .filter(records::Column::RecordId.is_in(bests.iter().map(|(id, ..)| *id)))
        .all(conn)
        .await?
        .into_iter()
        .map(|record| (record.record_id, record))
        .collect::<HashMap<_, _>>();

    let mut history = bests
        .into_iter()
        .map(|(record_id, _, previous_time, beaten_date)| {
            let record = records
                .remove(&record_id)
                .ok_or_else(|| internal!("record {record_id} of the history not found"))?;
            Ok(BestTimeHistoryEntry {
                record,
                previous_time,
                beaten_date,
            })
        })
        .collect::<GqlResult<Vec<_>>>()?;

    if let Some(SortOrder::Descending) = order {
        history.reverse();
    }

    Ok(history)
}
