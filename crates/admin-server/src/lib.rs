//! The administration server.
//!
//! It exposes business routes to manage the Obstacle API (create an event, set the maps of an
//! edition, ...), for the graphical client, in place of a command-line tool with direct access to
//! the databases. See [`admin_proto::routes`] for the routes.
//!
//! - The users log in with a key pair: see [`auth`].
//! - What they may do depends on their role: see [`admin_proto::Permission`].
//! - Every change is an operation, which happens entirely or not at all, even when it fails or is
//!   cancelled halfway: see [`operation`].
//! - The users and sessions live in a database of their own: see [`admin_db`].

pub mod admin_db;
pub mod auth;
pub mod env;
pub mod error;
pub mod operation;
pub mod routes;
pub mod service;

use mx_layer::MxLayer;
use records_lib::Database;
use sea_orm::DbConn;

/// The state shared by the routes.
pub struct AppState {
    /// The databases of the API, which the server administrates.
    pub api_db: Database,
    /// The database of the administration server.
    pub admin_db: DbConn,
    /// The access to ManiaExchange.
    pub mx: MxLayer,
    /// The pending login challenges.
    pub challenges: auth::Challenges,
    /// The running operations.
    pub operations: operation::OperationRegistry,
    /// The time-to-live of a session.
    pub session_ttl: chrono::Duration,
    /// How long the destructive operations wait before they start, so that their users can still
    /// cancel them.
    pub operation_grace: std::time::Duration,
}

impl AppState {
    /// Builds the state.
    ///
    /// This must be called from within a Tokio runtime.
    pub fn new(api_db: Database, admin_db: DbConn, session_ttl: chrono::Duration) -> Self {
        Self {
            api_db,
            admin_db,
            // Every request to ManiaExchange goes through this layer, so that it stays as polite
            // as the API is.
            mx: MxLayer::new(reqwest::Client::new(), ()),
            challenges: Default::default(),
            operations: Default::default(),
            session_ttl,
            operation_grace: std::time::Duration::ZERO,
        }
    }
}
