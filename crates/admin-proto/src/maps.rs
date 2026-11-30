//! The maps, and the maps of the event editions.

use serde::{Deserialize, Serialize};

/// A reference to a map, by its UID or by its MX ID.
///
/// A map referenced by its MX ID which the API doesn't know yet is fetched from MX, and added to
/// the API.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MapRef {
    /// The UID of the map, as the game knows it.
    Uid(String),
    /// The ID of the map on ManiaExchange.
    MxId(i64),
}

/// The medal times of a map, in milliseconds.
///
/// The lower the time, the better: the champion time is the lowest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MedalTimes {
    /// The champion (author) time.
    pub champion: i32,
    /// The gold time.
    pub gold: i32,
    /// The silver time.
    pub silver: i32,
    /// The bronze time.
    pub bronze: i32,
}

impl MedalTimes {
    /// Returns the medals whose time is lower than the time of a better medal, as
    /// `(worse, better)` pairs of names.
    ///
    /// Such times are allowed, but they are probably a mistake.
    pub fn inconsistencies(&self) -> Vec<(&'static str, &'static str)> {
        let ordered = [
            ("bronze", self.bronze),
            ("silver", self.silver),
            ("gold", self.gold),
            ("champion", self.champion),
        ];
        ordered
            .windows(2)
            .filter(|w| w[0].1 < w[1].1)
            .map(|w| (w[0].0, w[1].0))
            .collect()
    }
}

fn default_true() -> bool {
    true
}

/// A map in an event edition, as the client sends it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditionMapInput {
    /// The map.
    pub map: MapRef,
    /// The handle of the category of the map, among the categories of the edition.
    #[serde(default)]
    pub category: Option<String>,
    /// The medal times of the map in the edition.
    #[serde(default)]
    pub medals: Option<MedalTimes>,
    /// The original map, for an edition which remakes existing maps.
    #[serde(default)]
    pub original_map: Option<MapRef>,
    /// Whether a record on the original map is also saved on this map.
    #[serde(default = "default_true")]
    pub transitive_save: bool,
    /// The URL to the map file, by default it is downloaded from MX.
    #[serde(default)]
    pub source: Option<String>,
    /// The URL to the thumbnail of the map, by default it is downloaded from MX.
    #[serde(default)]
    pub thumbnail_source: Option<String>,
    /// Whether the map is shown as available to play; by default it is.
    #[serde(default)]
    pub is_available: Option<bool>,
    /// Whether the records on the map are refused.
    #[serde(default)]
    pub is_disabled: bool,
}

impl EditionMapInput {
    /// A map with the default settings.
    pub fn new(map: MapRef) -> Self {
        Self {
            map,
            category: None,
            medals: None,
            original_map: None,
            transitive_save: true,
            source: None,
            thumbnail_source: None,
            is_available: None,
            is_disabled: false,
        }
    }
}

/// The body of `PUT /events/{handle}/editions/{id}/maps`.
///
/// It replaces all the maps of the edition. In each category, the maps are played in the order
/// of the list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetEditionMaps {
    /// The new maps of the edition.
    pub maps: Vec<EditionMapInput>,
}

/// The body of `POST /events/{handle}/editions/{id}/maps/import-mx`.
///
/// It replaces all the maps of the edition with the maps of an MX mappack.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportMxMappack {
    /// The ID of the MX mappack, by default the one of the edition.
    #[serde(default)]
    pub mx_id: Option<i64>,
}

/// A map in an event edition, as the server returns it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditionMap {
    /// The UID of the map.
    pub uid: String,
    /// The name of the map, with its ManiaPlanet style codes.
    pub name: String,
    /// The MX ID of the map in the edition.
    pub mx_id: Option<i64>,
    /// The handle of the category of the map.
    pub category: Option<String>,
    /// The 0-based index of the map in its category.
    pub order: u32,
    /// The medal times of the map in the edition.
    pub medals: Option<MedalTimes>,
    /// The UID of the original map.
    pub original_map_uid: Option<String>,
    /// Whether a record on the original map is also saved on this map.
    pub transitive_save: bool,
    /// The URL to the map file.
    pub source: Option<String>,
    /// The URL to the thumbnail of the map.
    pub thumbnail_source: Option<String>,
    /// Whether the map is shown as available to play.
    pub is_available: Option<bool>,
    /// Whether the records on the map are refused.
    pub is_disabled: bool,
}

/// The response of the routes which change the maps of an edition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditionMapsChanged {
    /// The maps of the edition, now.
    pub maps: Vec<EditionMap>,
    /// The things that look wrong but didn't prevent the change, such as inconsistent medal
    /// times.
    pub warnings: Vec<String>,
}

/// A map found by `GET /maps/search`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MapSearchResult {
    /// The UID of the map.
    pub uid: String,
    /// The name of the map, with its ManiaPlanet style codes.
    pub name: String,
    /// The login of the author of the map.
    pub author_login: String,
    /// The MX ID of the map, when we know it.
    pub mx_id: Option<i32>,
}

/// The query of `GET /maps/search`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MapSearchQuery {
    /// Part of the name (without style codes) or of the UID of the map.
    pub q: String,
    /// The maximum number of maps to return, at most 100.
    #[serde(default)]
    pub limit: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn medal_inconsistencies() {
        let ok = MedalTimes {
            champion: 10,
            gold: 20,
            silver: 30,
            bronze: 40,
        };
        assert!(ok.inconsistencies().is_empty());

        let wrong = MedalTimes { gold: 35, ..ok };
        assert_eq!(wrong.inconsistencies(), [("silver", "gold")]);
    }

    #[test]
    fn map_refs_serialize_as_tagged_values() {
        let json = serde_json::to_string(&MapRef::MxId(42)).unwrap();
        assert_eq!(json, r#"{"mx_id":42}"#);
        let input: EditionMapInput = serde_json::from_str(r#"{"map":{"uid":"abc"}}"#).unwrap();
        assert_eq!(input.map, MapRef::Uid("abc".into()));
        assert!(input.transitive_save);
    }
}
