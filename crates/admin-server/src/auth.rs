//! The login by challenge-response, and the sessions.
//!
//! See [`admin_proto::auth`] for the procedure.

use std::{future::Future, pin::Pin, time::Duration};

use actix_web::{FromRequest, HttpRequest, dev::Payload, http::header, web};
use admin_proto::{
    ErrorCode, Permission,
    auth::{ChallengeResponse, Me, login_message},
};
use chrono::Utc;
use sea_orm::{
    ActiveValue::Set, ColumnTrait as _, ConnectionTrait, EntityTrait as _, QueryFilter as _,
};

use crate::{
    AppState,
    admin_db::{
        entities::session,
        users::{self, User},
    },
    error::{ServerError, ServerResult},
};

/// How long a challenge stays valid.
pub const CHALLENGE_TTL: Duration = Duration::from_secs(120);

/// The maximum number of pending challenges, so that asking for challenges can't fill the memory.
const MAX_PENDING_CHALLENGES: u64 = 10_000;

/// A challenge waiting for its signature.
#[derive(Clone)]
struct PendingChallenge {
    user: String,
    nonce: String,
}

/// The challenges waiting for their signature.
///
/// They are kept in memory: a challenge lives for 2 minutes, so losing them on a restart only
/// means logging in again. Each challenge can only be answered once.
pub struct Challenges(moka::future::Cache<String, PendingChallenge>);

impl Default for Challenges {
    fn default() -> Self {
        Self(
            moka::future::Cache::builder()
                .max_capacity(MAX_PENDING_CHALLENGES)
                .time_to_live(CHALLENGE_TTL)
                .build(),
        )
    }
}

fn random_hex<const N: usize>() -> String {
    let bytes: [u8; N] = rand::random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hash_token(token: &str) -> String {
    sha256::digest(token)
}

impl Challenges {
    /// Issues a challenge for the user.
    ///
    /// The challenge is issued whether the user exists or not, so that the response doesn't tell
    /// who has an account.
    pub async fn issue(&self, user: String) -> ChallengeResponse {
        let challenge_id = random_hex::<16>();
        let nonce = random_hex::<32>();
        self.0
            .insert(
                challenge_id.clone(),
                PendingChallenge {
                    user,
                    nonce: nonce.clone(),
                },
            )
            .await;
        ChallengeResponse {
            challenge_id,
            nonce,
            expires_in: CHALLENGE_TTL.as_secs(),
        }
    }
}

/// An open session, along with its token.
pub struct NewSession {
    /// The token to send to the client.
    pub token: String,
    /// When the session expires.
    pub expires_at: chrono::DateTime<Utc>,
    /// The user of the session.
    pub user: User,
}

fn login_failed() -> ServerError {
    // The same error for every failure, so that it doesn't tell what was wrong.
    ServerError::unauthorized("login failed: unknown or expired challenge, or invalid signature")
}

/// Checks the signature of a challenge, and opens a session.
pub async fn login(
    state: &AppState,
    challenge_id: &str,
    signature: &str,
) -> ServerResult<NewSession> {
    let challenge = state
        .challenges
        .0
        .remove(challenge_id)
        .await
        .ok_or_else(login_failed)?;

    let user = users::find_by_name(&state.admin_db, &challenge.user)
        .await?
        .ok_or_else(login_failed)?;

    let message = login_message(&challenge.user, &challenge.nonce);
    let mut verified = false;
    for key in users::keys_of(&state.admin_db, user.id).await? {
        if key
            .verify(&message, signature)
            .map_err(|_| login_failed())?
        {
            verified = true;
            break;
        }
    }
    if !verified {
        tracing::warn!(user = %user.name, "login failed: invalid signature");
        return Err(login_failed());
    }

    let token = random_hex::<32>();
    let now = Utc::now();
    let expires_at = now + state.session_ttl;
    session::Entity::insert(session::ActiveModel {
        token_hash: Set(hash_token(&token)),
        user_id: Set(user.id),
        created_at: Set(now),
        expires_at: Set(expires_at),
    })
    .exec(&state.admin_db)
    .await?;

    tracing::info!(user = %user.name, "logged in");

    Ok(NewSession {
        token,
        expires_at,
        user,
    })
}

/// Removes the expired sessions.
pub async fn purge_expired_sessions<C: ConnectionTrait>(conn: &C) -> ServerResult<u64> {
    let result = session::Entity::delete_many()
        .filter(session::Column::ExpiresAt.lte(Utc::now()))
        .exec(conn)
        .await?;
    Ok(result.rows_affected)
}

/// The session of a request, extracted from its `Authorization: Bearer` header.
///
/// A route which takes it as a parameter requires a valid session.
#[derive(Debug, Clone)]
pub struct Session {
    /// The user of the session.
    pub user: User,
    token_hash: String,
}

impl Session {
    /// Fails with a 403 if the user lacks the permission.
    pub fn require(&self, permission: Permission) -> ServerResult<()> {
        if self.user.role.has(permission) {
            Ok(())
        } else {
            Err(ServerError::new(
                ErrorCode::Forbidden,
                format!(
                    "this requires the `{}` permission",
                    permission_name(permission)
                ),
            ))
        }
    }

    /// Returns what the client knows of its user.
    pub fn me(&self) -> Me {
        me_of(&self.user)
    }

    /// Closes the session.
    pub async fn logout<C: ConnectionTrait>(self, conn: &C) -> ServerResult<()> {
        session::Entity::delete_by_id(self.token_hash)
            .exec(conn)
            .await?;
        Ok(())
    }
}

fn permission_name(permission: Permission) -> String {
    serde_json::to_value(permission)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{permission:?}"))
}

/// Returns what the client knows of a user.
pub fn me_of(user: &User) -> Me {
    Me {
        user: user.name.clone(),
        role: user.role,
        permissions: user.role.permissions().to_vec(),
    }
}

async fn find_session(state: &AppState, token: &str) -> ServerResult<Session> {
    let invalid = || ServerError::unauthorized("invalid or expired session, log in again");

    let token_hash = hash_token(token);
    let session = session::Entity::find_by_id(token_hash.clone())
        .filter(session::Column::ExpiresAt.gt(Utc::now()))
        .one(&state.admin_db)
        .await?
        .ok_or_else(invalid)?;
    let user = users::find_by_id(&state.admin_db, session.user_id)
        .await?
        .ok_or_else(invalid)?;

    Ok(Session { user, token_hash })
}

impl FromRequest for Session {
    type Error = ServerError;
    type Future = Pin<Box<dyn Future<Output = ServerResult<Self>>>>;

    fn from_request(req: &HttpRequest, _: &mut Payload) -> Self::Future {
        let state = req.app_data::<web::Data<AppState>>().cloned();
        let token = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .map(|token| token.trim().to_owned());

        Box::pin(async move {
            let state = state.ok_or_else(|| ServerError::internal("missing app state"))?;
            let token = token.ok_or_else(|| {
                ServerError::unauthorized("missing `Authorization: Bearer <token>` header")
            })?;
            find_session(&state, &token).await
        })
    }
}
