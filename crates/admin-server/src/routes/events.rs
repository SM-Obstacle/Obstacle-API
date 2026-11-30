use actix_web::{HttpRequest, Scope, web};
use admin_proto::{
    Permission,
    events::{CreateEdition, CreateEvent, Edition, Event},
    maps::{EditionMap, EditionMapsChanged, ImportMxMappack, SetEditionMaps},
};

use crate::{
    AppState,
    auth::Session,
    error::ServerResult,
    service::{edition_maps, events},
};

pub fn scope() -> Scope {
    web::scope("/events")
        .route("", web::get().to(list))
        .route("", web::post().to(create))
        .route("/{handle}", web::get().to(get))
        .route("/{handle}/editions", web::post().to(create_edition))
        .route("/{handle}/editions/{id}/maps", web::get().to(list_maps))
        .route("/{handle}/editions/{id}/maps", web::put().to(set_maps))
        .route("/{handle}/editions/{id}/maps", web::delete().to(clear_maps))
        .route(
            "/{handle}/editions/{id}/maps/import-mx",
            web::post().to(import_mx),
        )
}

async fn list(state: web::Data<AppState>, session: Session) -> ServerResult<web::Json<Vec<Event>>> {
    session.require(Permission::ReadEvents)?;
    Ok(web::Json(events::list(&state.api_db.sql_conn).await?))
}

async fn get(
    state: web::Data<AppState>,
    session: Session,
    handle: web::Path<String>,
) -> ServerResult<web::Json<Event>> {
    session.require(Permission::ReadEvents)?;
    Ok(web::Json(
        events::get(&state.api_db.sql_conn, &handle).await?,
    ))
}

async fn create(
    state: web::Data<AppState>,
    session: Session,
    req: HttpRequest,
    web::Json(body): web::Json<CreateEvent>,
) -> ServerResult<web::Json<Event>> {
    session.require(Permission::ManageEvents)?;
    let op = state.operations.start(&session, &req)?;
    let event = op
        .atomic(&state.api_db, async |tx| {
            events::create(tx.sql(), body).await
        })
        .await?;
    tracing::info!(user = %session.user.name, event = %event.handle, "created event");
    Ok(web::Json(event))
}

async fn create_edition(
    state: web::Data<AppState>,
    session: Session,
    req: HttpRequest,
    handle: web::Path<String>,
    web::Json(body): web::Json<CreateEdition>,
) -> ServerResult<web::Json<Edition>> {
    session.require(Permission::ManageEvents)?;
    let op = state.operations.start(&session, &req)?;
    let edition = op
        .atomic(&state.api_db, async |tx| {
            events::create_edition(tx.sql(), &handle, body).await
        })
        .await?;
    tracing::info!(user = %session.user.name, event = %handle, edition = edition.id, "created edition");
    Ok(web::Json(edition))
}

async fn list_maps(
    state: web::Data<AppState>,
    session: Session,
    path: web::Path<(String, u32)>,
) -> ServerResult<web::Json<Vec<EditionMap>>> {
    session.require(Permission::ReadEvents)?;
    let (handle, id) = path.into_inner();
    let conn = &state.api_db.sql_conn;
    let (event, edition) = events::find_edition(conn, &handle, id).await?;
    Ok(web::Json(edition_maps::list(conn, &event, &edition).await?))
}

/// Replaces the maps of an edition, and returns them.
///
/// With `grace`, the operation first waits for [`AppState::operation_grace`], so that the user can
/// still cancel it.
async fn replace_maps(
    state: &AppState,
    session: &Session,
    req: &HttpRequest,
    (handle, id): (String, u32),
    grace: bool,
    fetch: impl AsyncFnOnce(
        &entity::event_edition::Model,
    ) -> ServerResult<(
        Vec<admin_proto::maps::EditionMapInput>,
        edition_maps::MxMaps,
    )>,
) -> ServerResult<web::Json<EditionMapsChanged>> {
    session.require(Permission::ManageEvents)?;
    let op = state.operations.start(session, req)?;
    let conn = &state.api_db.sql_conn;

    let (event, edition) = events::find_edition(conn, &handle, id).await?;
    if grace {
        op.grace(state.operation_grace).await?;
    }
    // ManiaExchange is asked before the transaction starts, so that it isn't held open while
    // waiting for MX.
    let (inputs, mx_maps) = op.cancellable(fetch(&edition)).await?;
    let count = inputs.len();

    let (warnings, maps) = op
        .atomic(&state.api_db, async |tx| {
            let warnings = edition_maps::replace(tx, &mx_maps, &event, &edition, inputs).await?;
            let maps = edition_maps::list(tx.sql(), &event, &edition).await?;
            Ok((warnings, maps))
        })
        .await?;

    tracing::info!(
        user = %session.user.name,
        event = %handle,
        edition = id,
        count,
        operation = op.id(),
        "replaced the maps of the edition"
    );
    edition_maps::refresh_scores(state.api_db.clone(), event, edition);

    Ok(web::Json(EditionMapsChanged { maps, warnings }))
}

async fn set_maps(
    state: web::Data<AppState>,
    session: Session,
    req: HttpRequest,
    path: web::Path<(String, u32)>,
    web::Json(body): web::Json<SetEditionMaps>,
) -> ServerResult<web::Json<EditionMapsChanged>> {
    let mx = state.mx.clone();
    replace_maps(
        &state,
        &session,
        &req,
        path.into_inner(),
        false,
        async |_| {
            let mx_maps =
                edition_maps::fetch_mx_maps(&mx, &edition_maps::mx_ids_of(&body.maps)).await?;
            Ok((body.maps, mx_maps))
        },
    )
    .await
}

async fn import_mx(
    state: web::Data<AppState>,
    session: Session,
    req: HttpRequest,
    path: web::Path<(String, u32)>,
    web::Json(body): web::Json<ImportMxMappack>,
) -> ServerResult<web::Json<EditionMapsChanged>> {
    let mx = state.mx.clone();
    replace_maps(
        &state,
        &session,
        &req,
        path.into_inner(),
        true,
        async |edition| {
            let tracks = edition_maps::fetch_mx_mappack(&mx, edition, body.mx_id).await?;
            Ok(edition_maps::inputs_of_mappack(tracks))
        },
    )
    .await
}

async fn clear_maps(
    state: web::Data<AppState>,
    session: Session,
    req: HttpRequest,
    path: web::Path<(String, u32)>,
) -> ServerResult<web::Json<EditionMapsChanged>> {
    replace_maps(
        &state,
        &session,
        &req,
        path.into_inner(),
        true,
        async |_| Ok((Vec::new(), edition_maps::MxMaps::new())),
    )
    .await
}
