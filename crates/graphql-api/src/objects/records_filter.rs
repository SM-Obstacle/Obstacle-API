use async_graphql::InputObject;
use chrono::NaiveDateTime;

use crate::objects::{map_filter::MapsFilter, player_filter::PlayersFilter};

/// Filter options for querying records
#[derive(InputObject, Clone, Default)]
pub struct RecordsFilter {
    /// Filter by player who made the record
    pub player: Option<PlayersFilter>,

    /// Filter by map on which the record is made
    pub map: Option<MapsFilter>,

    /// Filter records made before this date (ISO 8601 format)
    pub before_date: Option<NaiveDateTime>,

    /// Filter records made after this date (ISO 8601 format)
    pub after_date: Option<NaiveDateTime>,

    /// Filter records with time greater than this value (in milliseconds)
    pub time_gt: Option<i32>,

    /// Filter records with time less than this value (in milliseconds)
    pub time_lt: Option<i32>,

    /// Filter records with a rank strictly greater than this value.
    ///
    /// Only supported by the records connections of a player or a map.
    pub rank_gt: Option<i32>,

    /// Filter records with a rank strictly less than this value.
    ///
    /// Only supported by the records connections of a player or a map.
    pub rank_lt: Option<i32>,
}

impl RecordsFilter {
    pub(crate) fn has_rank_filter(&self) -> bool {
        self.rank_gt.is_some() || self.rank_lt.is_some()
    }

    /// Returns whether the provided rank passes the rank bounds of the filter.
    pub(crate) fn rank_matches(&self, rank: i32) -> bool {
        self.rank_gt.is_none_or(|gt| rank > gt) && self.rank_lt.is_none_or(|lt| rank < lt)
    }
}
