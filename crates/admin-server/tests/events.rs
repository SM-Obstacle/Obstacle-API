use actix_web::http::StatusCode;
use admin_proto::{
    ErrorCode, Role,
    events::{CreateEdition, CreateEvent, Edition, Event},
    maps::{
        EditionMap, EditionMapInput, EditionMapsChanged, MapRef, MapSearchResult, MedalTimes,
        SetEditionMaps,
    },
};
use admin_server::AppState;
use deadpool_redis::redis::AsyncCommands as _;
use entity::{event_edition_maps, maps, players};
use sea_orm::{ActiveValue::Set, ColumnTrait as _, EntityTrait as _, QueryFilter as _};

mod common;
use common::*;

fn edition(name: &str, mx_id: Option<i32>) -> CreateEdition {
    CreateEdition {
        id: None,
        name: name.into(),
        subtitle: None,
        start_date: chrono::Utc::now(),
        banner_img_url: None,
        banner2_img_url: None,
        mx_id,
        mx_secret: None,
        ttl: None,
        save_non_event_record: false,
        non_original_maps: false,
        is_transparent: false,
    }
}

#[tokio::test]
async fn create_events_and_editions() -> anyhow::Result<()> {
    with_state(async |state| {
        let admin = create_user(&state, "alice", Role::Admin).await?;
        let organizer = create_user(&state, "bob", Role::Organizer).await?;
        let app = app(state).await;
        let admin = login(&app, "alice", &admin).await;
        let organizer = login(&app, "bob", &organizer).await;

        let body = CreateEvent {
            handle: "winter".into(),
            cooldown: Some(10),
        };

        // Organizers can't create events yet.
        let (status, _) = err(
            &app,
            post("/events", &organizer).set_json(&body).to_request(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let event: Event = ok(&app, post("/events", &admin).set_json(&body).to_request()).await;
        assert_eq!(event.handle, "winter");
        let (status, _) = err(&app, post("/events", &admin).set_json(&body).to_request()).await;
        assert_eq!(status, StatusCode::CONFLICT);

        let invalid = CreateEvent {
            handle: "Not Valid".into(),
            cooldown: None,
        };
        let (status, _) = err(
            &app,
            post("/events", &admin).set_json(&invalid).to_request(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let first: Edition = ok(
            &app,
            post("/events/winter/editions", &admin)
                .set_json(edition("2025", None))
                .to_request(),
        )
        .await;
        assert_eq!(first.id, 1);
        let second: Edition = ok(
            &app,
            post("/events/winter/editions", &admin)
                .set_json(edition("2026", None))
                .to_request(),
        )
        .await;
        assert_eq!(second.id, 2);

        let (status, _) = err(
            &app,
            post("/events/nope/editions", &admin)
                .set_json(edition("x", None))
                .to_request(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Organizers can read.
        let events: Vec<Event> = ok(&app, get("/events", &organizer).to_request()).await;
        assert_eq!(events.len(), 1);
        let names: Vec<_> = events[0].editions.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["2026", "2025"]);
        Ok(())
    })
    .await
}

/// Adds a player and maps to the API.
async fn seed_maps(state: &AppState, uids: &[&str]) -> anyhow::Result<()> {
    let conn = &state.api_db.sql_conn;
    players::Entity::insert(players::ActiveModel {
        id: Set(1),
        login: Set("author".into()),
        name: Set("Author".into()),
        role: Set(0),
        ..Default::default()
    })
    .exec(conn)
    .await?;
    for uid in uids {
        maps::Entity::insert(maps::ActiveModel {
            player_id: Set(1),
            game_id: Set((*uid).to_owned()),
            name: Set(format!("$f00Map {uid}")),
            ..Default::default()
        })
        .exec(conn)
        .await?;
    }
    Ok(())
}

fn map(uid: &str) -> EditionMapInput {
    EditionMapInput::new(MapRef::Uid(uid.into()))
}

async fn mappack_members(state: &AppState, mx_id: i32) -> anyhow::Result<Vec<String>> {
    let mut redis = state.api_db.redis_pool.get().await?;
    let mut members: Vec<String> = redis.smembers(format!("v3:mappack:{mx_id}")).await?;
    members.sort();
    Ok(members)
}

#[tokio::test]
async fn replace_the_maps_of_an_edition() -> anyhow::Result<()> {
    with_state(async |state| {
        seed_maps(&state, &["a", "b", "c"]).await?;
        let key = create_user(&state, "alice", Role::Admin).await?;
        // The mappack key of an edition with an MX ID is named after it: a random one keeps the
        // tests, which share the Redis database, apart.
        let mx_id = rand::random_range(1_000_000..i32::MAX);
        let state2 = state.clone();
        let app = app(state).await;
        let token = login(&app, "alice", &key).await;

        let _: Event = ok(
            &app,
            post("/events", &token)
                .set_json(CreateEvent {
                    handle: "camp".into(),
                    cooldown: None,
                })
                .to_request(),
        )
        .await;
        let _: Edition = ok(
            &app,
            post("/events/camp/editions", &token)
                .set_json(edition("1", Some(mx_id)))
                .to_request(),
        )
        .await;

        let medals = MedalTimes {
            champion: 10_000,
            gold: 9_000, // better than the champion time: a warning
            silver: 30_000,
            bronze: 40_000,
        };
        let body = SetEditionMaps {
            maps: vec![
                EditionMapInput {
                    medals: Some(medals),
                    ..map("b")
                },
                map("a"),
            ],
        };
        let changed: EditionMapsChanged = ok(
            &app,
            put("/events/camp/editions/1/maps", &token)
                .set_json(&body)
                .to_request(),
        )
        .await;
        let uids: Vec<_> = changed.maps.iter().map(|m| m.uid.as_str()).collect();
        assert_eq!(uids, ["b", "a"]);
        assert_eq!(changed.maps[0].medals, Some(medals));
        assert_eq!(changed.warnings.len(), 1, "{:?}", changed.warnings);
        assert_eq!(mappack_members(&state2, mx_id).await?, ["a", "b"]);

        // A replacement that fails halfway (the third map doesn't exist) changes nothing, in SQL
        // as in Redis.
        let failing = SetEditionMaps {
            maps: vec![map("c"), map("a"), map("unknown")],
        };
        let (status, error) = err(
            &app,
            put("/events/camp/editions/1/maps", &token)
                .set_json(&failing)
                .to_request(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{error:?}");
        let maps: Vec<EditionMap> = ok(
            &app,
            get("/events/camp/editions/1/maps", &token).to_request(),
        )
        .await;
        let uids: Vec<_> = maps.iter().map(|m| m.uid.as_str()).collect();
        assert_eq!(uids, ["b", "a"]);
        assert_eq!(mappack_members(&state2, mx_id).await?, ["a", "b"]);

        // The same map twice is refused.
        let twice = SetEditionMaps {
            maps: vec![map("a"), map("a")],
        };
        let (status, _) = err(
            &app,
            put("/events/camp/editions/1/maps", &token)
                .set_json(&twice)
                .to_request(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Clearing removes the rows and the Redis key.
        let changed: EditionMapsChanged = ok(
            &app,
            delete("/events/camp/editions/1/maps", &token).to_request(),
        )
        .await;
        assert!(changed.maps.is_empty());
        let rows = event_edition_maps::Entity::find()
            .filter(event_edition_maps::Column::EditionId.eq(1))
            .all(&state2.api_db.sql_conn)
            .await?;
        assert!(rows.is_empty());
        assert!(mappack_members(&state2, mx_id).await?.is_empty());

        // The maps can be searched.
        let found: Vec<MapSearchResult> =
            ok(&app, get("/maps/search?q=Map%20b", &token).to_request()).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].uid, "b");
        assert_eq!(found[0].author_login, "author");
        let (status, error) = err(&app, get("/maps/search?q=", &token).to_request()).await;
        assert_eq!(
            (status, error.code),
            (StatusCode::BAD_REQUEST, ErrorCode::BadRequest)
        );
        Ok(())
    })
    .await
}
