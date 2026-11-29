use actix_web::{HttpResponse, Scope, web};
use admin_proto::auth::{ChallengeRequest, LoginRequest, LoginResponse};

use crate::{
    AppState,
    auth::{self, Session, me_of},
    error::ServerResult,
};

pub fn scope() -> Scope {
    web::scope("/auth")
        .route("/challenge", web::post().to(challenge))
        .route("/login", web::post().to(login))
        .route("/logout", web::post().to(logout))
        .route("/me", web::get().to(me))
}

async fn challenge(
    state: web::Data<AppState>,
    web::Json(body): web::Json<ChallengeRequest>,
) -> HttpResponse {
    HttpResponse::Ok().json(state.challenges.issue(body.user).await)
}

async fn login(
    state: web::Data<AppState>,
    web::Json(body): web::Json<LoginRequest>,
) -> ServerResult<web::Json<LoginResponse>> {
    let session = auth::login(&state, &body.challenge_id, &body.signature).await?;
    Ok(web::Json(LoginResponse {
        token: session.token,
        expires_at: session.expires_at,
        me: me_of(&session.user),
        operation_grace_secs: state.operation_grace.as_secs(),
    }))
}

async fn logout(state: web::Data<AppState>, session: Session) -> ServerResult<HttpResponse> {
    session.logout(&state.admin_db).await?;
    Ok(HttpResponse::NoContent().finish())
}

async fn me(session: Session) -> HttpResponse {
    HttpResponse::Ok().json(session.me())
}
