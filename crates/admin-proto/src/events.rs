//! The events and their editions.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The maximum length of an event handle.
pub const EVENT_HANDLE_MAX_LEN: usize = 255;

/// Whether an event handle is valid: 1 to 255 lowercase ASCII letters, digits, `-` or `_`.
///
/// The handle appears in the URLs of the API and of the website.
pub fn is_valid_event_handle(handle: &str) -> bool {
    (1..=EVENT_HANDLE_MAX_LEN).contains(&handle.len())
        && handle
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

/// An event, as `GET /events` lists them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    /// The handle of the event, which identifies it.
    pub handle: String,
    /// The optional cooldown of the event.
    pub cooldown: Option<u32>,
    /// The editions of the event, the most recent first.
    pub editions: Vec<Edition>,
}

/// An edition of an event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Edition {
    /// The ID of the edition, which identifies it within its event.
    pub id: u32,
    /// The name of the edition.
    pub name: String,
    /// The optional subtitle of the edition.
    pub subtitle: Option<String>,
    /// When the edition starts.
    pub start_date: DateTime<Utc>,
    /// The URL to the main banner image.
    pub banner_img_url: Option<String>,
    /// The URL to the small banner image.
    pub banner2_img_url: Option<String>,
    /// The ID of the related MX mappack.
    pub mx_id: Option<i32>,
    /// The time-to-live of the edition, in seconds.
    pub ttl: Option<u32>,
    /// Whether the records made outside the event are saved for the edition.
    pub save_non_event_record: bool,
    /// Whether the edition has no original map.
    pub non_original_maps: bool,
    /// Whether every record on the maps of the edition counts for the edition.
    pub is_transparent: bool,
    /// The number of maps in the edition.
    pub map_count: u32,
    /// The categories the maps of the edition can be in.
    #[serde(default)]
    pub categories: Vec<Category>,
}

/// A category of maps in an edition, such as White, Green, ...
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Category {
    /// The handle of the category, which identifies it.
    pub handle: String,
    /// The name of the category.
    pub name: String,
    /// The hex color of the category, e.g. `fff`.
    pub hex_color: Option<String>,
}

/// The body of `POST /events`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateEvent {
    /// The handle of the new event, see [`is_valid_event_handle`].
    pub handle: String,
    /// The optional cooldown of the event.
    #[serde(default)]
    pub cooldown: Option<u32>,
}

/// The body of `POST /events/{handle}/editions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateEdition {
    /// The ID of the edition, by default the one after the last edition of the event.
    #[serde(default)]
    pub id: Option<u32>,
    /// The name of the edition.
    pub name: String,
    /// The optional subtitle of the edition.
    #[serde(default)]
    pub subtitle: Option<String>,
    /// When the edition starts.
    pub start_date: DateTime<Utc>,
    /// The URL to the main banner image.
    #[serde(default)]
    pub banner_img_url: Option<String>,
    /// The URL to the small banner image.
    #[serde(default)]
    pub banner2_img_url: Option<String>,
    /// The ID of the related MX mappack.
    #[serde(default)]
    pub mx_id: Option<i32>,
    /// The secret of the related MX mappack, when it is unlisted.
    #[serde(default)]
    pub mx_secret: Option<String>,
    /// The time-to-live of the edition, in seconds.
    #[serde(default)]
    pub ttl: Option<u32>,
    /// Whether the records made outside the event are saved for the edition.
    #[serde(default)]
    pub save_non_event_record: bool,
    /// Whether the edition has no original map.
    #[serde(default)]
    pub non_original_maps: bool,
    /// Whether every record on the maps of the edition counts for the edition.
    #[serde(default)]
    pub is_transparent: bool,
}
