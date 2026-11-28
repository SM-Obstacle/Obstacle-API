//! Replaces the per-period snapshots of the player/map ranking scores with:
//!
//! * a "current" table per kind of item (`player_ranking_score`, `map_ranking_score`), holding
//!   the latest score of each item for the global ranking and for the periodic one,
//! * a history table per kind of item (`player_ranking_score_history`,
//!   `map_ranking_score_history`), holding only the scores that changed at each ranking period.
//!
//! A score of 0 is never stored in the current tables: a missing row means a score of 0. In the
//! history tables, a row with a score of 0 means that the item dropped to 0 at that period.
//!
//! The old snapshot tables (`player_periodic_ranking`, `map_periodic_ranking`) are converted then
//! dropped. The conversion is lossless, so the down migration rebuilds them from the history.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// Describes the tables of one kind of ranked item (players or maps).
struct Item {
    /// The table of the items, like `players`.
    items: &'static str,
    /// The old snapshot table, like `player_periodic_ranking`.
    snapshot: &'static str,
    /// The new current scores table, like `player_ranking_score`.
    current: &'static str,
    /// The new history table, like `player_ranking_score_history`.
    history: &'static str,
    /// The column referencing the item, like `player_id`.
    id: &'static str,
}

const ITEMS: [Item; 2] = [
    Item {
        items: "players",
        snapshot: "player_periodic_ranking",
        current: "player_ranking_score",
        history: "player_ranking_score_history",
        id: "player_id",
    },
    Item {
        items: "maps",
        snapshot: "map_periodic_ranking",
        current: "map_ranking_score",
        history: "map_ranking_score_history",
        id: "map_id",
    },
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        for item in &ITEMS {
            manager.create_table(create_current_table(item)).await?;
            manager
                .create_index(
                    Index::create()
                        .name(format!("idx_{}_on_kind_score", item.current))
                        .table(Alias::new(item.current))
                        .col(Columns::IsGlobal)
                        .col(Columns::Score)
                        .col(Alias::new(item.id))
                        .take(),
                )
                .await?;
            manager.create_table(create_history_table(item)).await?;

            let Item {
                snapshot,
                current,
                history,
                id,
                ..
            } = item;

            // The history keeps a row only when the score of an item differs from its score at
            // the previous period of the same kind (global or periodic). The first score of an
            // item is kept only if it isn't 0, as a missing row means 0.
            db.execute_unprepared(&format!(
                "insert into {history} (period_id, {id}, score) \
                select period_id, {id}, score from ( \
                    select s.period_id, s.{id}, s.score, \
                        lag(s.score) over ( \
                            partition by s.{id}, p.is_global \
                            order by p.period_date, p.period_id \
                        ) as previous_score \
                    from {snapshot} s \
                    inner join ranking_period p on p.period_id = s.period_id \
                ) scores \
                where (previous_score is null and score <> 0) or previous_score <> score"
            ))
            .await?;

            // The current scores are the non-zero scores of the latest period of each kind.
            db.execute_unprepared(&format!(
                "insert into {current} (is_global, {id}, score) \
                select p.is_global, s.{id}, s.score \
                from {snapshot} s \
                inner join ranking_period p on p.period_id = s.period_id \
                where s.score <> 0 and p.period_id = ( \
                    select latest.period_id from ranking_period latest \
                    where latest.is_global = p.is_global \
                    order by latest.period_date desc, latest.period_id desc \
                    limit 1 \
                )"
            ))
            .await?;

            manager
                .drop_table(Table::drop().table(Alias::new(*snapshot)).take())
                .await?;
        }

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        for item in &ITEMS {
            manager.create_table(create_snapshot_table(item)).await?;

            let Item {
                items,
                snapshot,
                current,
                history,
                id,
            } = item;

            // Each period gets a row for every item, holding the latest score of the item in the
            // history, up to that period and for the same kind of period, or 0 if there is none.
            //
            // The old tables only had rows for the items that existed when each period was
            // saved, which isn't recorded anywhere, so the rebuilt periods include every item.
            db.execute_unprepared(&format!(
                "insert into {snapshot} (score, period_id, {id}) \
                select coalesce(( \
                    select h.score from {history} h \
                    inner join ranking_period hp on hp.period_id = h.period_id \
                    where h.{id} = i.id and hp.is_global = p.is_global \
                        and (hp.period_date < p.period_date \
                            or (hp.period_date = p.period_date and hp.period_id <= p.period_id)) \
                    order by hp.period_date desc, hp.period_id desc \
                    limit 1 \
                ), 0), p.period_id, i.id \
                from ranking_period p \
                cross join {items} i"
            ))
            .await?;

            manager
                .drop_table(Table::drop().table(Alias::new(*history)).take())
                .await?;
            manager
                .drop_table(Table::drop().table(Alias::new(*current)).take())
                .await?;
        }

        Ok(())
    }
}

#[derive(DeriveIden)]
enum Columns {
    IsGlobal,
    PeriodId,
    Score,
}

#[derive(DeriveIden)]
enum RankingPeriod {
    Table,
    PeriodId,
}

fn item_foreign_key(table: &'static str, item: &Item) -> ForeignKeyCreateStatement {
    ForeignKey::create()
        .from(Alias::new(table), Alias::new(item.id))
        .to(Alias::new(item.items), Alias::new("id"))
        .on_delete(ForeignKeyAction::Cascade)
        .take()
}

fn period_foreign_key(table: &'static str) -> ForeignKeyCreateStatement {
    ForeignKey::create()
        .from(Alias::new(table), Columns::PeriodId)
        .to(RankingPeriod::Table, RankingPeriod::PeriodId)
        .on_delete(ForeignKeyAction::Cascade)
        .take()
}

fn create_current_table(item: &Item) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(item.current))
        .col(ColumnDef::new(Columns::IsGlobal).boolean().not_null())
        .col(ColumnDef::new(Alias::new(item.id)).unsigned().not_null())
        .col(ColumnDef::new(Columns::Score).double().not_null())
        .primary_key(
            Index::create()
                .col(Columns::IsGlobal)
                .col(Alias::new(item.id)),
        )
        .foreign_key(&mut item_foreign_key(item.current, item))
        .take()
}

fn create_history_table(item: &Item) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(item.history))
        .col(ColumnDef::new(Columns::PeriodId).integer().not_null())
        .col(ColumnDef::new(Alias::new(item.id)).unsigned().not_null())
        .col(ColumnDef::new(Columns::Score).double().not_null())
        .primary_key(
            Index::create()
                .col(Alias::new(item.id))
                .col(Columns::PeriodId),
        )
        .foreign_key(&mut item_foreign_key(item.history, item))
        .foreign_key(&mut period_foreign_key(item.history))
        .take()
}

/// The definition of the old snapshot tables, as in
/// `m20260817_085814_explicit_table_players_maps_score`.
fn create_snapshot_table(item: &Item) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(item.snapshot))
        .col(ColumnDef::new(Columns::Score).double().not_null())
        .col(ColumnDef::new(Columns::PeriodId).integer().not_null())
        .col(ColumnDef::new(Alias::new(item.id)).unsigned().not_null())
        .foreign_key(&mut item_foreign_key(item.snapshot, item))
        .foreign_key(&mut period_foreign_key(item.snapshot))
        .primary_key(
            Index::create()
                .col(Alias::new(item.id))
                .col(Columns::PeriodId),
        )
        .take()
}
