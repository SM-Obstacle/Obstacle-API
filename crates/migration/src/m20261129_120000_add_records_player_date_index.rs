use entity::records;
use sea_orm_migration::prelude::*;

/// Name of the index serving the records of a player ordered by date.
const INDEX_NAME: &str = "idx_records_on_player_date";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // `Player.recordsConnection` lists the records of a player ordered by
        // `(record_date, record_id)`. The indexes starting with `record_player_id` all have
        // `map_id` second, so none can deliver that order, and MariaDB walks the global
        // `record_date` index instead, filtering on the player: the cost grows with how far back
        // the page is, up to a whole-table walk (~0.8 s past the first 100 records of a player
        // with records on 5k maps). This index makes it a range scan in the right order.
        manager
            .create_index(
                Index::create()
                    .name(INDEX_NAME)
                    .table(records::Entity)
                    .col(records::Column::RecordPlayerId)
                    .col(records::Column::RecordDate)
                    .col(records::Column::RecordId)
                    .take(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_index(
                Index::drop()
                    .name(INDEX_NAME)
                    .table(records::Entity)
                    .to_owned(),
            )
            .await
    }
}
