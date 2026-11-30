use async_graphql::{Context, dataloader::DataLoader};
use entity::records;
use records_lib::internal;

use crate::{
    error::GqlResult,
    loaders::{checkpoint_times::CheckpointTimesLoader, map::MapLoader, player::PlayerLoader},
    objects::{checkpoint_time::CheckpointTime, map::Map, player::Player},
};

/// A record of the history of a player on a map, which isn't necessarily their personal best.
///
/// Unlike [`RankedRecord`][super::ranked_record::RankedRecord], it has no rank: a record that
/// was beaten afterwards has no place in the leaderboard.
#[derive(Debug, Clone)]
pub struct Record {
    pub inner: records::Model,
    pub is_pb: bool,
}

#[async_graphql::Object]
impl Record {
    async fn id(&self) -> u32 {
        self.inner.record_id
    }

    /// Whether this record is the current personal best of the player on the map.
    async fn is_pb(&self) -> bool {
        self.is_pb
    }

    async fn map(&self, ctx: &Context<'_>) -> GqlResult<Map> {
        let opt_map = ctx
            .data_unchecked::<DataLoader<MapLoader>>()
            .load_one(self.inner.map_id)
            .await?;

        let map = opt_map.ok_or_else(|| {
            internal!(
                "map of record {} not found: {}",
                self.inner.record_id,
                self.inner.map_id
            )
        })?;

        Ok(map)
    }

    async fn player(&self, ctx: &Context<'_>) -> GqlResult<Player> {
        let opt_player = ctx
            .data_unchecked::<DataLoader<PlayerLoader>>()
            .load_one(self.inner.record_player_id)
            .await?;

        let player = opt_player.ok_or_else(|| {
            internal!(
                "player of record {} not found: {}",
                self.inner.record_id,
                self.inner.record_player_id
            )
        })?;

        Ok(player)
    }

    async fn cps_times(&self, ctx: &Context<'_>) -> GqlResult<Vec<CheckpointTime>> {
        let times = ctx
            .data_unchecked::<DataLoader<CheckpointTimesLoader>>()
            .load_one((self.inner.record_id, self.inner.map_id))
            .await?;

        // A record without any checkpoint time is legitimate,
        // usually because it's an old record
        Ok(times.unwrap_or_default())
    }

    async fn time(&self) -> i32 {
        self.inner.time
    }

    async fn respawn_count(&self) -> i32 {
        self.inner.respawn_count
    }

    /// The amount of tries saved with this record, if any.
    ///
    /// Old and recent records may not have it.
    async fn try_count(&self) -> Option<u32> {
        self.inner.try_count
    }

    async fn record_date(&self) -> chrono::DateTime<chrono::Utc> {
        self.inner.record_date.and_utc()
    }

    async fn flags(&self) -> u32 {
        self.inner.flags
    }
}
