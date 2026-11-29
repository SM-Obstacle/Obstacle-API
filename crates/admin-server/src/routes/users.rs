use actix_web::{Scope, web};
use admin_proto::{
    Permission,
    key::PublicKey,
    users::{CreateUser, User},
};

use crate::{
    AppState,
    admin_db::users,
    auth::Session,
    error::{ServerError, ServerResult},
};

pub fn scope() -> Scope {
    web::scope("/users")
        .route("", web::get().to(list))
        .route("", web::post().to(create))
}

async fn to_proto(state: &AppState, user: users::User) -> ServerResult<User> {
    let keys = users::count_keys(&state.admin_db, user.id).await?;
    Ok(User {
        name: user.name,
        role: user.role,
        created_at: user.created_at,
        keys: keys as u32,
    })
}

async fn list(state: web::Data<AppState>, session: Session) -> ServerResult<web::Json<Vec<User>>> {
    session.require(Permission::ManageUsers)?;
    let mut out = Vec::new();
    for user in users::list(&state.admin_db).await? {
        out.push(to_proto(&state, user).await?);
    }
    Ok(web::Json(out))
}

async fn create(
    state: web::Data<AppState>,
    session: Session,
    web::Json(body): web::Json<CreateUser>,
) -> ServerResult<web::Json<User>> {
    session.require(Permission::ManageUsers)?;
    let key = PublicKey::from_base64(&body.public_key)
        .map_err(|e| ServerError::bad_request(format!("invalid public key: {e}")))?;
    let user = users::create(&state.admin_db, &body.name, body.role, &key).await?;
    tracing::info!(by = %session.user.name, user = %user.name, role = %user.role, "created user");
    Ok(web::Json(to_proto(&state, user).await?))
}
