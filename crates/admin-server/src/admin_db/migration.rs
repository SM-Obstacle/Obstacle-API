//! The migrations of the administration database.

use sea_orm_migration::{prelude::*, sea_orm::Schema};

use super::entities::{session, user, user_key};

/// The migrator of the administration database.
pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migration_table_name() -> DynIden {
        // The API has its own `seaql_migrations` table: in case both databases are ever the same,
        // they must not share it.
        "admin_seaql_migrations".into_iden()
    }

    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(Initial)]
    }
}

struct Initial;

impl MigrationName for Initial {
    fn name(&self) -> &str {
        "m20261129_000001_admin_initial"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Initial {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = Schema::new(manager.get_database_backend());
        manager
            .create_table(schema.create_table_from_entity(user::Entity))
            .await?;
        manager
            .create_table(schema.create_table_from_entity(user_key::Entity))
            .await?;
        manager
            .create_table(schema.create_table_from_entity(session::Entity))
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_admin_session_expires_at")
                    .table(session::Entity)
                    .col(session::Column::ExpiresAt)
                    .to_owned(),
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(session::Entity).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(user_key::Entity).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(user::Entity).to_owned())
            .await?;
        Ok(())
    }
}
