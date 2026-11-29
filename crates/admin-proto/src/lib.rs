//! The protocol spoken between the administration server and its clients.
//!
//! The server (`admin-server`) and the graphical client both depend on this crate, so the shape
//! of every request and response is written once, and the client never needs the database
//! dependencies of the server.
//!
//! Every route is described in [`routes`], with the types it takes and returns.

pub mod auth;
pub mod error;
pub mod events;
pub mod key;
pub mod maps;
pub mod operation;
pub mod permission;
pub mod routes;
pub mod users;

pub use error::{ApiError, ErrorCode};
pub use permission::{Permission, Role};
