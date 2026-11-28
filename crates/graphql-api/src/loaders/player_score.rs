use std::collections::HashMap;

use async_graphql::dataloader::Loader;
use entity::player_ranking_score;
use sea_orm::{
    ColumnTrait, DbConn, EntityTrait as _, ExprTrait as _, QueryFilter as _, QuerySelect,
};

use crate::error::ApiGqlError;

pub struct PlayerScoreLoader(pub DbConn);

impl Loader<u32> for PlayerScoreLoader {
    type Value = f64;
    type Error = ApiGqlError;

    async fn load(&self, keys: &[u32]) -> Result<HashMap<u32, Self::Value>, Self::Error> {
        // A player without a row has a score of 0, so it's left out of the returned map.
        let hashmap = player_ranking_score::Entity::find()
            .select_only()
            .columns([
                player_ranking_score::Column::PlayerId,
                player_ranking_score::Column::Score,
            ])
            .filter(
                player_ranking_score::Column::PlayerId
                    .is_in(keys.iter().copied())
                    .and(player_ranking_score::Column::IsGlobal.eq(false)),
            )
            .into_tuple()
            .all(&self.0)
            .await?
            .into_iter()
            .collect();

        Ok(hashmap)
    }
}
