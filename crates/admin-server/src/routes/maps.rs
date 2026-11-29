use actix_web::{Scope, web};
use admin_proto::{
    Permission,
    maps::{MapSearchQuery, MapSearchResult},
};

use crate::{AppState, auth::Session, error::ServerResult, service};

pub fn scope() -> Scope {
    web::scope("/maps").route("/search", web::get().to(search))
}

async fn search(
    state: web::Data<AppState>,
    session: Session,
    web::Query(query): web::Query<MapSearchQuery>,
) -> ServerResult<web::Json<Vec<MapSearchResult>>> {
    session.require(Permission::ReadEvents)?;
    let maps = service::maps::search(&state.api_db.sql_conn, &query.q, query.limit).await?;
    Ok(web::Json(maps))
}
