use actix_web::{http::StatusCode, test};
use admin_proto::{
    ErrorCode, Permission, Role,
    auth::{ChallengeRequest, ChallengeResponse, LoginRequest, Me, login_message},
    key::SecretKey,
    users::{CreateUser, User},
};

mod common;
use common::*;

#[tokio::test]
async fn login_opens_a_session() -> anyhow::Result<()> {
    with_state(async |state| {
        let key = create_user(&state, "alice", Role::Admin).await?;
        let app = app(state).await;

        let token = login(&app, "alice", &key).await;
        let me: Me = ok(&app, get("/auth/me", &token).to_request()).await;
        assert_eq!(me.user, "alice");
        assert_eq!(me.role, Role::Admin);
        assert!(me.permissions.contains(&Permission::ManageUsers));

        // After logging out, the token is refused.
        let (status, _) = call(&app, post("/auth/logout", &token).to_request()).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, error) = err(&app, get("/auth/me", &token).to_request()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(error.code, ErrorCode::Unauthorized);
        Ok(())
    })
    .await
}

async fn challenge<S, B>(app: &S, user: &str) -> ChallengeResponse
where
    S: actix_web::dev::Service<
            Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = actix_web::Error,
        >,
    B: actix_web::body::MessageBody,
{
    ok(
        app,
        test::TestRequest::post()
            .uri("/auth/challenge")
            .set_json(ChallengeRequest { user: user.into() })
            .to_request(),
    )
    .await
}

fn login_req(challenge_id: String, signature: String) -> Request {
    test::TestRequest::post()
        .uri("/auth/login")
        .set_json(LoginRequest {
            challenge_id,
            signature,
        })
        .to_request()
}

#[tokio::test]
async fn login_refuses_wrong_keys_and_replays() -> anyhow::Result<()> {
    with_state(async |state| {
        let key = create_user(&state, "alice", Role::Admin).await?;
        let app = app(state).await;

        // Signed by another key.
        let c = challenge(&app, "alice").await;
        let other = SecretKey::generate();
        let signature = other.sign(&login_message("alice", &c.nonce));
        let (status, _) = err(&app, login_req(c.challenge_id.clone(), signature)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // A failed attempt consumes the challenge as well.
        let signature = key.sign(&login_message("alice", &c.nonce));
        let (status, _) = err(&app, login_req(c.challenge_id, signature)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // A valid signature works once.
        let c = challenge(&app, "alice").await;
        let signature = key.sign(&login_message("alice", &c.nonce));
        let (status, _) = call(&app, login_req(c.challenge_id.clone(), signature.clone())).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = err(&app, login_req(c.challenge_id, signature)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // An unknown user gets a challenge too, which can't be answered.
        let c = challenge(&app, "nobody").await;
        let signature = key.sign(&login_message("nobody", &c.nonce));
        let (status, _) = err(&app, login_req(c.challenge_id, signature)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // No token at all.
        let (status, _) = err(&app, test::TestRequest::get().uri("/events").to_request()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn only_admins_manage_users() -> anyhow::Result<()> {
    with_state(async |state| {
        let admin = create_user(&state, "alice", Role::Admin).await?;
        let organizer = create_user(&state, "bob", Role::Organizer).await?;
        let app = app(state).await;
        let admin = login(&app, "alice", &admin).await;
        let organizer = login(&app, "bob", &organizer).await;

        let new_key = SecretKey::generate();
        let body = CreateUser {
            name: "carol".into(),
            role: Role::Organizer,
            public_key: new_key.public_key().to_base64(),
        };

        let (status, error) = err(
            &app,
            post("/users", &organizer).set_json(&body).to_request(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(error.code, ErrorCode::Forbidden);

        let carol: User = ok(&app, post("/users", &admin).set_json(&body).to_request()).await;
        assert_eq!(carol.name, "carol");
        assert_eq!(carol.keys, 1);

        // The new user logs in with their own key.
        let token = login(&app, "carol", &new_key).await;
        let me: Me = ok(&app, get("/auth/me", &token).to_request()).await;
        assert_eq!(me.role, Role::Organizer);

        // Names and keys are unique.
        let (status, _) = err(&app, post("/users", &admin).set_json(&body).to_request()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let reused_key = CreateUser {
            name: "dave".into(),
            ..body
        };
        let (status, _) = err(
            &app,
            post("/users", &admin).set_json(&reused_key).to_request(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let users: Vec<User> = ok(&app, get("/users", &admin).to_request()).await;
        let names: Vec<_> = users.iter().map(|u| u.name.as_str()).collect();
        assert_eq!(names, ["alice", "bob", "carol"]);
        Ok(())
    })
    .await
}
