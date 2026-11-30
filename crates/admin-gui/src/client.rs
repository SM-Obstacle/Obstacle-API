//! The HTTP client of the administration server.

use admin_proto::{
    ApiError,
    auth::{ChallengeRequest, ChallengeResponse, LoginRequest, LoginResponse, Me, login_message},
    events::{CreateEdition, CreateEvent, Edition, Event},
    key::{KeyError, KeyFile},
    maps::{
        EditionMap, EditionMapsChanged, ImportMxMappack, MapSearchQuery, MapSearchResult,
        SetEditionMaps,
    },
    operation::{CancelOutcome, OPERATION_ID_HEADER},
};
use reqwest::{Method, RequestBuilder};
use serde::{Serialize, de::DeserializeOwned};

/// What can go wrong when talking to the server.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ClientError {
    /// The server answered with an error.
    #[error("{0}")]
    Api(ApiError),
    /// The server couldn't be reached, or answered something unexpected.
    #[error("couldn't talk to the server: {0}")]
    Http(String),
    /// The key file is invalid.
    #[error("invalid key file: {0}")]
    Key(String),
}

impl ClientError {
    /// Whether the operation was cancelled.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Api(e) if e.code == admin_proto::ErrorCode::Cancelled)
    }

    /// Whether the session is gone, and the user must log in again.
    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Api(e) if e.code == admin_proto::ErrorCode::Unauthorized)
    }
}

impl From<reqwest::Error> for ClientError {
    fn from(e: reqwest::Error) -> Self {
        Self::Http(e.to_string())
    }
}

impl From<KeyError> for ClientError {
    fn from(e: KeyError) -> Self {
        Self::Key(e.to_string())
    }
}

/// The result of a call.
pub type ClientResult<T> = Result<T, ClientError>;

fn join(base: &str, path: &str) -> String {
    format!("{}{path}", base.trim_end_matches('/'))
}

async fn parse<T: DeserializeOwned>(request: RequestBuilder) -> ClientResult<T> {
    let response = request.send().await?;
    let status = response.status();
    let body = response.bytes().await?;
    if status.is_success() {
        let body: &[u8] = if body.is_empty() { b"null" } else { &body };
        serde_json::from_slice(body)
            .map_err(|e| ClientError::Http(format!("unexpected response ({status}): {e}")))
    } else {
        match serde_json::from_slice::<ApiError>(&body) {
            Ok(error) => Err(ClientError::Api(error)),
            Err(_) => Err(ClientError::Http(format!(
                "{status}: {}",
                String::from_utf8_lossy(&body)
            ))),
        }
    }
}

/// Logs in with the key file, and returns the session.
pub async fn login(server_url: &str, key_file: &KeyFile) -> ClientResult<Session> {
    let http = reqwest::Client::new();
    let key = key_file.secret_key()?;

    let challenge: ChallengeResponse = parse(http.post(join(server_url, "/auth/challenge")).json(
        &ChallengeRequest {
            user: key_file.user.clone(),
        },
    ))
    .await?;
    let signature = key.sign(&login_message(&key_file.user, &challenge.nonce));
    let login: LoginResponse = parse(http.post(join(server_url, "/auth/login")).json(
        &LoginRequest {
            challenge_id: challenge.challenge_id,
            signature,
        },
    ))
    .await?;

    Ok(Session {
        http,
        base: server_url.to_owned(),
        token: login.token,
        me: login.me,
        operation_grace: std::time::Duration::from_secs(login.operation_grace_secs),
    })
}

/// An open session on the server.
///
/// It is cheap to clone: the clones share the connections.
#[derive(Clone)]
pub struct Session {
    http: reqwest::Client,
    base: String,
    token: String,
    /// The logged-in user.
    pub me: Me,
    /// How long the destructive operations wait before they start, so they can still be cancelled.
    pub operation_grace: std::time::Duration,
}

impl Session {
    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.http
            .request(method, join(&self.base, path))
            .bearer_auth(&self.token)
    }

    fn operation(&self, method: Method, path: &str, operation_id: &str) -> RequestBuilder {
        self.request(method, path)
            .header(OPERATION_ID_HEADER, operation_id)
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> ClientResult<T> {
        parse(self.request(Method::GET, path)).await
    }

    /// The URL of the server.
    pub fn server_url(&self) -> &str {
        &self.base
    }

    /// Closes the session.
    pub async fn logout(&self) -> ClientResult<()> {
        parse::<()>(self.request(Method::POST, "/auth/logout")).await
    }

    /// Every event, with its editions.
    pub async fn events(&self) -> ClientResult<Vec<Event>> {
        self.get("/events").await
    }

    /// Creates an event.
    pub async fn create_event(&self, op: &str, body: &CreateEvent) -> ClientResult<Event> {
        parse(self.operation(Method::POST, "/events", op).json(body)).await
    }

    /// Creates an edition.
    pub async fn create_edition(
        &self,
        op: &str,
        handle: &str,
        body: &CreateEdition,
    ) -> ClientResult<Edition> {
        let path = format!("/events/{}/editions", encode(handle));
        parse(self.operation(Method::POST, &path, op).json(body)).await
    }

    fn maps_path(handle: &str, edition: u32) -> String {
        format!("/events/{}/editions/{edition}/maps", encode(handle))
    }

    /// The maps of an edition.
    pub async fn edition_maps(&self, handle: &str, edition: u32) -> ClientResult<Vec<EditionMap>> {
        self.get(&Self::maps_path(handle, edition)).await
    }

    /// Replaces the maps of an edition.
    pub async fn set_edition_maps(
        &self,
        op: &str,
        handle: &str,
        edition: u32,
        body: &SetEditionMaps,
    ) -> ClientResult<EditionMapsChanged> {
        self.send_maps(
            Method::PUT,
            op,
            Self::maps_path(handle, edition),
            Some(body),
        )
        .await
    }

    /// Replaces the maps of an edition by the maps of an MX mappack.
    pub async fn import_mx_mappack(
        &self,
        op: &str,
        handle: &str,
        edition: u32,
        body: &ImportMxMappack,
    ) -> ClientResult<EditionMapsChanged> {
        let path = format!("{}/import-mx", Self::maps_path(handle, edition));
        self.send_maps(Method::POST, op, path, Some(body)).await
    }

    /// Removes every map of an edition.
    pub async fn clear_edition_maps(
        &self,
        op: &str,
        handle: &str,
        edition: u32,
    ) -> ClientResult<EditionMapsChanged> {
        self.send_maps::<()>(Method::DELETE, op, Self::maps_path(handle, edition), None)
            .await
    }

    async fn send_maps<B: Serialize>(
        &self,
        method: Method,
        op: &str,
        path: String,
        body: Option<&B>,
    ) -> ClientResult<EditionMapsChanged> {
        let mut request = self.operation(method, &path, op);
        if let Some(body) = body {
            request = request.json(body);
        }
        parse(request).await
    }

    /// Searches the maps of the API.
    pub async fn search_maps(&self, q: &str) -> ClientResult<Vec<MapSearchResult>> {
        parse(
            self.request(Method::GET, "/maps/search")
                .query(&MapSearchQuery {
                    q: q.to_owned(),
                    limit: Some(30),
                }),
        )
        .await
    }

    /// Cancels an operation.
    pub async fn cancel(&self, op: &str) -> ClientResult<CancelOutcome> {
        parse(self.request(Method::POST, &format!("/operations/{}/cancel", encode(op)))).await
    }
}

/// Percent-encodes a path segment.
fn encode(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for b in segment.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
