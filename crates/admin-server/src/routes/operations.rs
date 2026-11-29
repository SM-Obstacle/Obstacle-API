use actix_web::{Scope, web};
use admin_proto::operation::CancelOutcome;

use crate::{AppState, auth::Session};

pub fn scope() -> Scope {
    web::scope("/operations").route("/{id}/cancel", web::post().to(cancel))
}

async fn cancel(
    state: web::Data<AppState>,
    session: Session,
    id: web::Path<String>,
) -> web::Json<CancelOutcome> {
    let outcome = state.operations.cancel(session.user.id, &id);
    tracing::info!(user = %session.user.name, operation = %id, ?outcome, "cancel requested");
    web::Json(outcome)
}
