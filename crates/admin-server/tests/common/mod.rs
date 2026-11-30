#![allow(dead_code)]

use actix_web::{
    App, Error,
    body::MessageBody,
    dev::{Service, ServiceResponse},
    http::StatusCode,
    test, web,
};
use admin_proto::{
    ApiError, Role,
    auth::{ChallengeRequest, ChallengeResponse, LoginRequest, LoginResponse, login_message},
    key::SecretKey,
};
use admin_server::{AppState, admin_db, routes};
use mkenv::prelude::*;
use records_lib::{Database, DbEnv, LibEnv};
use sea_orm::{ConnectionTrait as _, DbConn};
use sea_orm_migration::MigratorTrait as _;

pub use actix_http::Request;

/// Runs the test with the databases of the API, and a fresh administration database.
pub async fn with_state<F>(test: F) -> anyhow::Result<()>
where
    F: AsyncFnOnce(web::Data<AppState>) -> anyhow::Result<()>,
{
    test_env::wrap(async |api_db: Database| {
        let lib_env = LibEnv::define();
        lib_env.try_init().map_err(|e| anyhow::anyhow!("{e}"))?;
        records_lib::init_env(lib_env);

        let url = DbEnv::define().db_url.db_url.get();
        let (server_url, _) = url
            .rsplit_once('/')
            .ok_or_else(|| anyhow::anyhow!("DATABASE_URL has no database name"))?;
        let name = format!(
            "_test_admin_{}",
            records_lib::gen_random_str(10).to_lowercase()
        );
        let master = sea_orm::Database::connect(&url).await?;
        master
            .execute_unprepared(&format!("create database {name}"))
            .await?;

        let result = async {
            let admin_db: DbConn =
                sea_orm::Database::connect(format!("{server_url}/{name}")).await?;
            admin_db::migration::Migrator::up(&admin_db, None).await?;
            let state = web::Data::new(AppState::new(api_db, admin_db, chrono::Duration::hours(1)));
            test(state).await
        }
        .await;

        master
            .execute_unprepared(&format!("drop database {name}"))
            .await?;
        result
    })
    .await
}

pub async fn app(
    state: web::Data<AppState>,
) -> impl Service<Request, Response = ServiceResponse<impl MessageBody>, Error = Error> {
    test::init_service(App::new().app_data(state).configure(routes::configure)).await
}

/// Creates a user with a new key.
pub async fn create_user(state: &AppState, name: &str, role: Role) -> anyhow::Result<SecretKey> {
    let key = SecretKey::generate();
    admin_db::users::create(&state.admin_db, name, role, &key.public_key())
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(key)
}

/// Sends the request, and returns the status with the JSON body.
pub async fn call<S, B>(app: &S, req: Request) -> (StatusCode, serde_json::Value)
where
    S: Service<Request, Response = ServiceResponse<B>, Error = Error>,
    B: MessageBody,
{
    let res = test::call_service(app, req).await;
    let status = res.status();
    let body = test::read_body(res).await;
    let json = if body.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&body)
            .unwrap_or_else(|e| panic!("invalid JSON ({e}): {}", String::from_utf8_lossy(&body)))
    };
    (status, json)
}

/// Sends the request and parses the successful response.
pub async fn ok<S, B, T>(app: &S, req: Request) -> T
where
    S: Service<Request, Response = ServiceResponse<B>, Error = Error>,
    B: MessageBody,
    T: serde::de::DeserializeOwned,
{
    let (status, json) = call(app, req).await;
    assert!(status.is_success(), "{status}: {json}");
    serde_json::from_value(json).expect("unexpected response")
}

/// Sends the request and parses the error response.
pub async fn err<S, B>(app: &S, req: Request) -> (StatusCode, ApiError)
where
    S: Service<Request, Response = ServiceResponse<B>, Error = Error>,
    B: MessageBody,
{
    let (status, json) = call(app, req).await;
    assert!(
        !status.is_success(),
        "expected an error, got {status}: {json}"
    );
    (
        status,
        serde_json::from_value(json).expect("not an error body"),
    )
}

/// Logs in and returns the token.
pub async fn login<S, B>(app: &S, user: &str, key: &SecretKey) -> String
where
    S: Service<Request, Response = ServiceResponse<B>, Error = Error>,
    B: MessageBody,
{
    let challenge: ChallengeResponse = ok(
        app,
        test::TestRequest::post()
            .uri("/auth/challenge")
            .set_json(ChallengeRequest { user: user.into() })
            .to_request(),
    )
    .await;
    let signature = key.sign(&login_message(user, &challenge.nonce));
    let login: LoginResponse = ok(
        app,
        test::TestRequest::post()
            .uri("/auth/login")
            .set_json(LoginRequest {
                challenge_id: challenge.challenge_id,
                signature,
            })
            .to_request(),
    )
    .await;
    login.token
}

pub fn get(uri: &str, token: &str) -> test::TestRequest {
    test::TestRequest::get()
        .uri(uri)
        .insert_header(("Authorization", format!("Bearer {token}")))
}

pub fn post(uri: &str, token: &str) -> test::TestRequest {
    test::TestRequest::post()
        .uri(uri)
        .insert_header(("Authorization", format!("Bearer {token}")))
}

pub fn put(uri: &str, token: &str) -> test::TestRequest {
    test::TestRequest::put()
        .uri(uri)
        .insert_header(("Authorization", format!("Bearer {token}")))
}

pub fn delete(uri: &str, token: &str) -> test::TestRequest {
    test::TestRequest::delete()
        .uri(uri)
        .insert_header(("Authorization", format!("Bearer {token}")))
}
