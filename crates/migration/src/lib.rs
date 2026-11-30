mod m20250806_183646_initial;
mod m20250806_191853_first;
mod m20250806_191954_create_views;
mod m20250806_202048_populate;
mod m20250918_132016_add_event_edition_maps_source;
mod m20250918_135135_add_event_edition_maps_thumbnail_source;
mod m20250918_215914_add_event_edition_maps_availability;
mod m20250918_222203_add_event_edition_maps_disability;
mod m20251002_100827_add_rm_mp_style_func;
mod m20251004_214656_add_maps_medal_times;
mod m20260103_142202_players_maps_score;
mod m20260109_101455_refactor_rm_mp_style;
mod m20260817_085814_explicit_table_players_maps_score;
mod m20260818_235037_add_records_player_map_time_index;
mod m20260819_005446_add_unstyled_name;
mod m20260820_081712_add_map_mx_id;
mod m20260926_215938_mappack_scores;
mod m20260929_000000_temporary_mappacks;
mod m20261015_230631_add_checkpoint_times_index;
mod m20261119_120000_add_ranking_period_is_global;
mod m20261127_120000_ranking_scores_current_and_history;
mod m20261129_120000_add_records_player_date_index;
mod m20261130_120000_global_records_current_tables;

use sea_orm_migration::prelude::*;

pub use sea_orm_migration::MigratorTrait;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20250806_183646_initial::Migration),
            Box::new(m20250806_191853_first::Migration),
            Box::new(m20250806_191954_create_views::Migration),
            Box::new(m20250806_202048_populate::Migration),
            Box::new(m20250918_132016_add_event_edition_maps_source::Migration),
            Box::new(m20250918_135135_add_event_edition_maps_thumbnail_source::Migration),
            Box::new(m20250918_215914_add_event_edition_maps_availability::Migration),
            Box::new(m20250918_222203_add_event_edition_maps_disability::Migration),
            Box::new(m20251002_100827_add_rm_mp_style_func::Migration),
            Box::new(m20251004_214656_add_maps_medal_times::Migration),
            Box::new(m20260103_142202_players_maps_score::Migration),
            Box::new(m20260109_101455_refactor_rm_mp_style::Migration),
            Box::new(m20260817_085814_explicit_table_players_maps_score::Migration),
            Box::new(m20260818_235037_add_records_player_map_time_index::Migration),
            Box::new(m20260819_005446_add_unstyled_name::Migration),
            Box::new(m20260820_081712_add_map_mx_id::Migration),
            Box::new(m20260926_215938_mappack_scores::Migration),
            Box::new(m20260929_000000_temporary_mappacks::Migration),
            Box::new(m20261015_230631_add_checkpoint_times_index::Migration),
            Box::new(m20261119_120000_add_ranking_period_is_global::Migration),
            Box::new(m20261127_120000_ranking_scores_current_and_history::Migration),
            Box::new(m20261129_120000_add_records_player_date_index::Migration),
            Box::new(m20261130_120000_global_records_current_tables::Migration),
        ]
    }
}
