//! The HTTP routes, see [`admin_proto::routes`].

use actix_web::{HttpResponse, web};

use crate::error::ServerError;

mod auth;
mod events;
mod maps;
mod operations;
mod users;

/// Registers every route.
pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.app_data(
        web::JsonConfig::default().error_handler(|e, _| {
            ServerError::bad_request(format!("invalid JSON body: {e}")).into()
        }),
    )
    .app_data(
        web::QueryConfig::default()
            .error_handler(|e, _| ServerError::bad_request(format!("invalid query: {e}")).into()),
    )
    .app_data(
        web::PathConfig::default()
            .error_handler(|e, _| ServerError::bad_request(format!("invalid path: {e}")).into()),
    )
    .route(
        "/health",
        web::get().to(async || HttpResponse::Ok().json("ok")),
    )
    .service(auth::scope())
    .service(operations::scope())
    .service(users::scope())
    .service(events::scope())
    .service(maps::scope())
    .default_service(web::to(async || {
        Err::<HttpResponse, _>(ServerError::not_found("no such route"))
    }));
}
