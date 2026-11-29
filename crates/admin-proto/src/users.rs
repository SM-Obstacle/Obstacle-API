//! The users of the administration server.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::Role;

/// A user, as `GET /users` lists them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    /// The name of the user.
    pub name: String,
    /// The role of the user.
    pub role: Role,
    /// When the user was created.
    pub created_at: DateTime<Utc>,
    /// The number of keys the user can log in with.
    pub keys: u32,
}

/// The body of `POST /users`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateUser {
    /// The name of the new user.
    pub name: String,
    /// The role of the new user.
    pub role: Role,
    /// The base64 public key the user logs in with.
    ///
    /// The user generates the key pair on their side, and only sends the public key: the server
    /// never sees the private key.
    pub public_key: String,
}

/// The maximum length of a user name.
pub const USER_NAME_MAX_LEN: usize = 64;

/// Whether a user name is valid: 1 to 64 ASCII letters, digits, `-`, `_` or `.`.
pub fn is_valid_user_name(name: &str) -> bool {
    (1..=USER_NAME_MAX_LEN).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}
