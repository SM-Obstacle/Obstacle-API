//! The events and their editions.

use std::collections::HashMap;

use admin_proto::events::{
    Category, CreateEdition, CreateEvent, Edition, Event, is_valid_event_handle,
};
use entity::{event, event_category, event_edition, event_edition_categories, event_edition_maps};
use sea_orm::{
    ActiveValue::Set, ColumnTrait as _, ConnectionTrait, EntityTrait as _, QueryFilter as _,
    QueryOrder as _, QuerySelect as _,
};

use crate::error::{ServerError, ServerResult};

/// The number of maps of each edition, by `(event_id, edition_id)`.
async fn map_counts<C: ConnectionTrait>(
    conn: &C,
    event_id: Option<u32>,
) -> ServerResult<HashMap<(u32, u32), u32>> {
    let mut query = event_edition_maps::Entity::find()
        .select_only()
        .column(event_edition_maps::Column::EventId)
        .column(event_edition_maps::Column::EditionId)
        .column_as(event_edition_maps::Column::MapId.count(), "n")
        .group_by(event_edition_maps::Column::EventId)
        .group_by(event_edition_maps::Column::EditionId);
    if let Some(event_id) = event_id {
        query = query.filter(event_edition_maps::Column::EventId.eq(event_id));
    }
    let rows: Vec<(u32, u32, i64)> = query.into_tuple().all(conn).await?;
    Ok(rows
        .into_iter()
        .map(|(event_id, edition_id, n)| ((event_id, edition_id), n as u32))
        .collect())
}

/// The categories of each edition, by `(event_id, edition_id)`.
async fn categories<C: ConnectionTrait>(
    conn: &C,
    event_id: Option<u32>,
) -> ServerResult<HashMap<(u32, u32), Vec<Category>>> {
    let mut query = event_edition_categories::Entity::find()
        .find_also_related(event_category::Entity)
        .order_by_asc(event_category::Column::Id);
    if let Some(event_id) = event_id {
        query = query.filter(event_edition_categories::Column::EventId.eq(event_id));
    }
    let mut out: HashMap<(u32, u32), Vec<Category>> = HashMap::new();
    for (link, category) in query.all(conn).await? {
        let Some(category) = category else { continue };
        out.entry((link.event_id, link.edition_id))
            .or_default()
            .push(Category {
                handle: category.handle,
                name: category.name,
                hex_color: category.hex_color,
            });
    }
    Ok(out)
}

fn to_edition(model: event_edition::Model, map_count: u32, categories: Vec<Category>) -> Edition {
    Edition {
        id: model.id,
        name: model.name,
        subtitle: model.subtitle,
        start_date: model.start_date.and_utc(),
        banner_img_url: model.banner_img_url,
        banner2_img_url: model.banner2_img_url,
        mx_id: model.mx_id,
        ttl: model.ttl,
        save_non_event_record: model.save_non_event_record != 0,
        non_original_maps: model.non_original_maps != 0,
        is_transparent: model.is_transparent != 0,
        map_count,
        categories,
    }
}

async fn editions_of<C: ConnectionTrait>(
    conn: &C,
    event_id: Option<u32>,
) -> ServerResult<HashMap<u32, Vec<Edition>>> {
    let counts = map_counts(conn, event_id).await?;
    let mut categories = categories(conn, event_id).await?;
    let mut query = event_edition::Entity::find()
        .order_by_asc(event_edition::Column::EventId)
        .order_by_desc(event_edition::Column::Id);
    if let Some(event_id) = event_id {
        query = query.filter(event_edition::Column::EventId.eq(event_id));
    }
    let mut out: HashMap<u32, Vec<Edition>> = HashMap::new();
    for model in query.all(conn).await? {
        let count = counts
            .get(&(model.event_id, model.id))
            .copied()
            .unwrap_or_default();
        out.entry(model.event_id).or_default().push({
            let categories = categories
                .remove(&(model.event_id, model.id))
                .unwrap_or_default();
            to_edition(model, count, categories)
        });
    }
    Ok(out)
}

/// Returns every event, with its editions.
pub async fn list<C: ConnectionTrait>(conn: &C) -> ServerResult<Vec<Event>> {
    let mut editions = editions_of(conn, None).await?;
    Ok(event::Entity::find()
        .order_by_asc(event::Column::Handle)
        .all(conn)
        .await?
        .into_iter()
        .map(|event| Event {
            editions: editions.remove(&event.id).unwrap_or_default(),
            handle: event.handle,
            cooldown: event.cooldown,
        })
        .collect())
}

/// Returns the event with this handle.
pub async fn find<C: ConnectionTrait>(conn: &C, handle: &str) -> ServerResult<event::Model> {
    event::Entity::find()
        .filter(event::Column::Handle.eq(handle))
        .one(conn)
        .await?
        .ok_or_else(|| ServerError::not_found(format!("the event `{handle}` doesn't exist")))
}

/// Returns the edition of the event.
pub async fn find_edition<C: ConnectionTrait>(
    conn: &C,
    handle: &str,
    edition_id: u32,
) -> ServerResult<(event::Model, event_edition::Model)> {
    let event = find(conn, handle).await?;
    let edition = event_edition::Entity::find_by_id((edition_id, event.id))
        .one(conn)
        .await?
        .ok_or_else(|| {
            ServerError::not_found(format!("the event `{handle}` has no edition {edition_id}"))
        })?;
    Ok((event, edition))
}

/// Returns the event with this handle, with its editions.
pub async fn get<C: ConnectionTrait>(conn: &C, handle: &str) -> ServerResult<Event> {
    let event = find(conn, handle).await?;
    let editions = editions_of(conn, Some(event.id))
        .await?
        .remove(&event.id)
        .unwrap_or_default();
    Ok(Event {
        handle: event.handle,
        cooldown: event.cooldown,
        editions,
    })
}

/// Creates an event.
pub async fn create<C: ConnectionTrait>(conn: &C, input: CreateEvent) -> ServerResult<Event> {
    if !is_valid_event_handle(&input.handle) {
        return Err(ServerError::bad_request(
            "an event handle is 1 to 255 lowercase ASCII letters, digits, `-` or `_`",
        ));
    }
    let taken = event::Entity::find()
        .filter(event::Column::Handle.eq(&input.handle))
        .one(conn)
        .await?
        .is_some();
    if taken {
        return Err(ServerError::conflict(format!(
            "the event `{}` already exists",
            input.handle
        )));
    }

    event::Entity::insert(event::ActiveModel {
        handle: Set(input.handle.clone()),
        cooldown: Set(input.cooldown),
        ..Default::default()
    })
    .exec(conn)
    .await?;

    Ok(Event {
        handle: input.handle,
        cooldown: input.cooldown,
        editions: Vec::new(),
    })
}

/// Creates an edition of the event.
pub async fn create_edition<C: ConnectionTrait>(
    conn: &C,
    handle: &str,
    input: CreateEdition,
) -> ServerResult<Edition> {
    let event = find(conn, handle).await?;

    if input.name.trim().is_empty() {
        return Err(ServerError::bad_request("the name of the edition is empty"));
    }

    let id = match input.id {
        Some(id) => {
            let taken = event_edition::Entity::find_by_id((id, event.id))
                .one(conn)
                .await?
                .is_some();
            if taken {
                return Err(ServerError::conflict(format!(
                    "the event `{handle}` already has an edition {id}"
                )));
            }
            id
        }
        None => {
            let last: Option<u32> = event_edition::Entity::find()
                .select_only()
                .column_as(event_edition::Column::Id.max(), "id")
                .filter(event_edition::Column::EventId.eq(event.id))
                .into_tuple()
                .one(conn)
                .await?
                .flatten();
            last.map_or(1, |id| id + 1)
        }
    };

    let model = event_edition::ActiveModel {
        id: Set(id),
        event_id: Set(event.id),
        name: Set(input.name),
        subtitle: Set(input.subtitle),
        start_date: Set(input.start_date.naive_utc()),
        banner_img_url: Set(input.banner_img_url),
        banner2_img_url: Set(input.banner2_img_url),
        mx_id: Set(input.mx_id),
        mx_secret: Set(input.mx_secret),
        ttl: Set(input.ttl),
        save_non_event_record: Set(input.save_non_event_record.into()),
        non_original_maps: Set(input.non_original_maps.into()),
        ingame_params_id: Set(None),
        is_transparent: Set(input.is_transparent.into()),
    };
    event_edition::Entity::insert(model)
        .exec_without_returning(conn)
        .await?;

    let model = event_edition::Entity::find_by_id((id, event.id))
        .one(conn)
        .await?
        .ok_or_else(|| ServerError::internal("the inserted edition is missing"))?;
    Ok(to_edition(model, 0, Vec::new()))
}
