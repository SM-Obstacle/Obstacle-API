//! The ranking scores of the players that changed at each ranking period.
//!
//! The score of a player at a period is its latest row up to that period, among the periods of the
//! same kind (global or periodic), or 0 if there is none.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "player_ranking_score_history")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub player_id: u32,
    #[sea_orm(primary_key, auto_increment = false)]
    pub period_id: i32,
    #[sea_orm(column_type = "Double")]
    pub score: f64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::players::Entity",
        from = "Column::PlayerId",
        to = "super::players::Column::Id",
        on_update = "Restrict",
        on_delete = "Cascade"
    )]
    Players,
    #[sea_orm(
        belongs_to = "super::ranking_period::Entity",
        from = "Column::PeriodId",
        to = "super::ranking_period::Column::PeriodId",
        on_update = "Restrict",
        on_delete = "Cascade"
    )]
    RankingPeriod,
}

impl Related<super::players::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Players.def()
    }
}

impl Related<super::ranking_period::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::RankingPeriod.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
