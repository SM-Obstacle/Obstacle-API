//! The maps of the event editions.

use std::collections::{HashMap, HashSet};

use admin_proto::maps::{EditionMap, EditionMapInput, MapRef, MedalTimes};
use entity::{event, event_edition, event_edition_maps, maps};
use mx_layer::{MxLayer, maps::MxMap};
use records_lib::{
    Database, map,
    mappack::{self, AnyMappackId, MappackRetention},
    must,
    opt_event::OptEvent,
    redis_key::mappack_key,
};
use sea_orm::{
    ActiveValue::{NotSet, Set},
    ColumnTrait as _, ConnectionTrait, EntityTrait as _, ExprTrait as _, QueryFilter as _,
    QueryOrder as _,
    prelude::Expr,
};

use crate::{
    error::{ServerError, ServerResult},
    operation::Tx,
};

/// The maps of MX an operation needs, fetched before it starts.
pub type MxMaps = HashMap<i64, MxMap>;

/// Returns the MX IDs the inputs refer to.
pub fn mx_ids_of(inputs: &[EditionMapInput]) -> Vec<i64> {
    inputs
        .iter()
        .flat_map(|input| [Some(&input.map), input.original_map.as_ref()])
        .flatten()
        .filter_map(|map| match map {
            MapRef::MxId(id) => Some(*id),
            MapRef::Uid(_) => None,
        })
        .collect()
}

/// Asks MX about the maps, and fails if it doesn't know one of them.
pub async fn fetch_mx_maps(mx: &MxLayer, mx_ids: &[i64]) -> ServerResult<MxMaps> {
    if mx_ids.is_empty() {
        return Ok(MxMaps::new());
    }
    let found = mx.mx_maps.get_maps_of_mx_ids(mx_ids).await?;
    let mut missing: Vec<_> = mx_ids.iter().filter(|id| !found.contains_key(id)).collect();
    if !missing.is_empty() {
        missing.sort_unstable();
        missing.dedup();
        return Err(ServerError::bad_request(format!(
            "ManiaExchange has no map with the ID {}",
            missing
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    Ok(found)
}

/// Returns the maps of an MX mappack.
pub async fn fetch_mx_mappack(
    mx: &MxLayer,
    edition: &event_edition::Model,
    mx_id: Option<i64>,
) -> ServerResult<Vec<MxMap>> {
    let mx_id = mx_id
        .or(edition.mx_id.map(i64::from))
        .ok_or_else(|| ServerError::bad_request("the edition has no MX mappack, provide its ID"))?;
    let mx_id = u32::try_from(mx_id)
        .map_err(|_| ServerError::bad_request(format!("invalid MX mappack ID {mx_id}")))?;
    mx.mappacks
        .tracks(mx_id, edition.mx_secret.as_deref())
        .await?
        .ok_or_else(|| {
            ServerError::bad_request(format!(
                "ManiaExchange has no mappack with the ID {mx_id}, or its secret is wrong"
            ))
        })
}

/// Returns the maps of the edition, by category then in order, the maps without category last.
pub async fn list<C: ConnectionTrait>(
    conn: &C,
    event: &event::Model,
    edition: &event_edition::Model,
) -> ServerResult<Vec<EditionMap>> {
    let rows = event_edition_maps::Entity::find()
        .filter(event_edition_maps::Column::EventId.eq(event.id))
        .filter(event_edition_maps::Column::EditionId.eq(edition.id))
        // MariaDB sorts NULL first: the maps without category would come before the others.
        .order_by_asc(Expr::col(event_edition_maps::Column::CategoryId).is_null())
        .order_by_asc(event_edition_maps::Column::CategoryId)
        .order_by_asc(event_edition_maps::Column::Order)
        .all(conn)
        .await?;

    let map_ids: HashSet<u32> = rows
        .iter()
        .flat_map(|row| [Some(row.map_id), row.original_map_id])
        .flatten()
        .collect();
    let maps: HashMap<u32, maps::Model> = maps::Entity::find()
        .filter(maps::Column::Id.is_in(map_ids))
        .all(conn)
        .await?
        .into_iter()
        .map(|map| (map.id, map))
        .collect();
    let categories: HashMap<u32, String> =
        records_lib::event::get_categories_by_edition_id(conn, event.id, edition.id)
            .await?
            .into_iter()
            .map(|category| (category.id, category.handle))
            .collect();

    rows.into_iter()
        .map(|row| {
            let map = maps
                .get(&row.map_id)
                .ok_or_else(|| ServerError::internal(format!("missing map {}", row.map_id)))?;
            let medals = match (
                row.author_time,
                row.gold_time,
                row.silver_time,
                row.bronze_time,
            ) {
                (Some(champion), Some(gold), Some(silver), Some(bronze)) => Some(MedalTimes {
                    champion,
                    gold,
                    silver,
                    bronze,
                }),
                _ => None,
            };
            Ok(EditionMap {
                uid: map.game_id.clone(),
                name: map.name.clone(),
                mx_id: row.mx_id,
                category: row.category_id.and_then(|id| categories.get(&id).cloned()),
                order: row.order,
                medals,
                original_map_uid: row
                    .original_map_id
                    .and_then(|id| maps.get(&id))
                    .map(|map| map.game_id.clone()),
                transitive_save: row.transitive_save.unwrap_or(1) != 0,
                source: row.source,
                thumbnail_source: row.thumbnail_source,
                is_available: row.is_available,
                is_disabled: row.is_disabled,
            })
        })
        .collect()
}

/// Returns the map in the API, adding it from MX if it's referenced by its MX ID and the API
/// doesn't know it yet.
async fn resolve<C: ConnectionTrait>(
    conn: &C,
    mx_maps: &MxMaps,
    map_ref: &MapRef,
) -> ServerResult<(Option<i64>, maps::Model)> {
    match map_ref {
        MapRef::Uid(uid) => {
            let map = map::get_map_from_uid(conn, uid).await?.ok_or_else(|| {
                ServerError::not_found(format!(
                    "the API doesn't know the map `{uid}`: refer to it by its MX ID to add it"
                ))
            })?;
            Ok((None, map))
        }
        MapRef::MxId(mx_id) => {
            let mx_map = mx_maps
                .get(mx_id)
                .ok_or_else(|| ServerError::internal(format!("MX map {mx_id} wasn't fetched")))?;
            if let Some(map) = map::get_map_from_uid(conn, &mx_map.map_uid).await? {
                return Ok((Some(*mx_id), map));
            }
            let author = must::have_player(conn, &mx_map.author_login).await?;
            let map = maps::Entity::insert(maps::ActiveModel {
                game_id: Set(mx_map.map_uid.clone()),
                player_id: Set(author.id),
                name: Set(mx_map.name.clone()),
                mx_id: Set(i32::try_from(*mx_id).ok()),
                ..Default::default()
            })
            .exec_with_returning(conn)
            .await?;
            tracing::info!(uid = %map.game_id, mx_id, "added map from MX");
            Ok((Some(*mx_id), map))
        }
    }
}

fn describe(map_ref: &MapRef) -> String {
    match map_ref {
        MapRef::Uid(uid) => format!("`{uid}`"),
        MapRef::MxId(id) => format!("MX {id}"),
    }
}

/// Replaces the maps of the edition, in the transaction of an operation.
///
/// Returns the warnings about the maps.
pub async fn replace(
    tx: &mut Tx,
    mx_maps: &MxMaps,
    event: &event::Model,
    edition: &event_edition::Model,
    inputs: Vec<EditionMapInput>,
) -> ServerResult<Vec<String>> {
    let mut warnings = Vec::new();

    let categories: HashMap<String, u32> =
        records_lib::event::get_categories_by_edition_id(tx.sql(), event.id, edition.id)
            .await?
            .into_iter()
            .map(|category| (category.handle, category.id))
            .collect();

    let mut rows = Vec::with_capacity(inputs.len());
    let mut uids = Vec::with_capacity(inputs.len());
    let mut seen = HashSet::new();
    let mut next_order: HashMap<Option<u32>, u32> = HashMap::new();

    for input in inputs {
        let what = describe(&input.map);

        if input.is_available == Some(true) && input.is_disabled {
            return Err(ServerError::bad_request(format!(
                "the map {what} can't be both available and disabled"
            )));
        }

        let category_id = match input.category.as_deref().filter(|c| !c.is_empty()) {
            Some(handle) => Some(*categories.get(handle).ok_or_else(|| {
                ServerError::bad_request(format!(
                    "the map {what} is in the category `{handle}`, which the edition doesn't have"
                ))
            })?),
            None => {
                if !categories.is_empty() {
                    warnings.push(format!("the map {what} has no category"));
                }
                None
            }
        };

        if let Some(medals) = input.medals {
            for (worse, better) in medals.inconsistencies() {
                warnings.push(format!(
                    "the map {what} has a {worse} time lower than its {better} time"
                ));
            }
        }

        let (mx_id, map) = resolve(tx.sql(), mx_maps, &input.map).await?;
        if !seen.insert(map.id) {
            return Err(ServerError::bad_request(format!(
                "the map {what} appears twice in the edition"
            )));
        }
        let (original_mx_id, original_map) = match &input.original_map {
            Some(original) => {
                let (mx_id, map) = resolve(tx.sql(), mx_maps, original).await?;
                (mx_id, Some(map))
            }
            None => (None, None),
        };

        let order = next_order.entry(category_id).or_default();
        rows.push(event_edition_maps::ActiveModel {
            event_id: Set(event.id),
            edition_id: Set(edition.id),
            map_id: Set(map.id),
            category_id: Set(category_id),
            mx_id: Set(mx_id),
            order: Set(*order),
            original_map_id: Set(original_map.map(|m| m.id)),
            original_mx_id: Set(original_mx_id),
            transitive_save: Set(Some(input.transitive_save.into())),
            bronze_time: Set(input.medals.map(|m| m.bronze)),
            silver_time: Set(input.medals.map(|m| m.silver)),
            gold_time: Set(input.medals.map(|m| m.gold)),
            author_time: Set(input.medals.map(|m| m.champion)),
            source: Set(input.source),
            thumbnail_source: Set(input.thumbnail_source),
            is_available: match input.is_available {
                Some(v) => Set(Some(v)),
                None => NotSet,
            },
            is_disabled: Set(input.is_disabled),
        });
        *order += 1;
        uids.push(map.game_id);
    }

    event_edition_maps::Entity::delete_many()
        .filter(event_edition_maps::Column::EventId.eq(event.id))
        .filter(event_edition_maps::Column::EditionId.eq(edition.id))
        .exec(tx.sql())
        .await?;
    if !rows.is_empty() {
        event_edition_maps::Entity::insert_many(rows)
            .exec_without_returning(tx.sql())
            .await?;
    }

    tx.stage_set_replace(mappack_key(AnyMappackId::Event(event, edition)), &uids)
        .await?;

    Ok(warnings)
}

/// Turns the maps of an MX mappack into the inputs of [`replace`].
pub fn inputs_of_mappack(tracks: Vec<MxMap>) -> (Vec<EditionMapInput>, MxMaps) {
    let inputs = tracks
        .iter()
        .map(|track| EditionMapInput::new(MapRef::MxId(track.mx_id)))
        .collect();
    let mx_maps = tracks
        .into_iter()
        .map(|track| (track.mx_id, track))
        .collect();
    (inputs, mx_maps)
}

/// Recomputes the scores of the edition, in the background.
///
/// The scores derive from the maps and the records, and the cache manager recomputes them
/// regularly anyway: this only makes the change visible sooner, and isn't part of the operation.
pub fn refresh_scores(db: Database, event: event::Model, edition: event_edition::Model) {
    tokio::spawn(async move {
        let result = mappack::update_mappack(
            &db.sql_conn,
            &db.redis_pool,
            AnyMappackId::Event(&event, &edition),
            OptEvent::new(&event, &edition),
            MappackRetention::Permanent,
        )
        .await;
        if let Err(e) = result {
            tracing::warn!(event = %event.handle, edition = edition.id, "couldn't refresh the scores: {e}");
        }
    });
}
