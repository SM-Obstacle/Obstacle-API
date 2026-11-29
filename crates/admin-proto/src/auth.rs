//! The login procedure.
//!
//! 1. The client asks for a challenge for its user ([`ChallengeRequest`]).
//! 2. The server answers with a random nonce, valid for a short time and only once
//!    ([`ChallengeResponse`]).
//! 3. The client signs [`login_message`] with the private key of its key file, and sends the
//!    signature ([`LoginRequest`]).
//! 4. The server checks the signature against the public keys of the user, and opens a session
//!    ([`LoginResponse`]). The client then sends its token in the `Authorization: Bearer` header
//!    of every request.
//!
//! The private key never leaves the client, and a signature can't be replayed: it covers a nonce
//! the server issued once, the user name, and a fixed prefix, so it can't be used for anything
//! else either.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{Permission, Role};

/// The prefix of every signed login message.
pub const LOGIN_MESSAGE_PREFIX: &[u8] = b"obstacle-admin-login-v1\0";

/// Returns the message to sign to answer a challenge.
pub fn login_message(user: &str, nonce: &str) -> Vec<u8> {
    let mut message = Vec::with_capacity(LOGIN_MESSAGE_PREFIX.len() + user.len() + 1 + nonce.len());
    message.extend_from_slice(LOGIN_MESSAGE_PREFIX);
    message.extend_from_slice(user.as_bytes());
    message.push(0);
    message.extend_from_slice(nonce.as_bytes());
    message
}

/// The body of `POST /auth/challenge`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChallengeRequest {
    /// The name of the user who logs in.
    pub user: String,
}

/// The response of `POST /auth/challenge`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChallengeResponse {
    /// The ID of the challenge, sent back with the signature.
    pub challenge_id: String,
    /// The nonce to sign, see [`login_message`].
    pub nonce: String,
    /// The number of seconds the challenge stays valid.
    pub expires_in: u64,
}

/// The body of `POST /auth/login`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginRequest {
    /// The ID of the challenge.
    pub challenge_id: String,
    /// The base64 signature of [`login_message`].
    pub signature: String,
}

/// The response of `POST /auth/login`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginResponse {
    /// The session token, to send in the `Authorization: Bearer` header.
    pub token: String,
    /// When the session expires.
    pub expires_at: DateTime<Utc>,
    /// Who logged in.
    pub me: Me,
    /// How long the destructive operations wait before they start, in seconds, so that the
    /// client can show how long is left to cancel them.
    #[serde(default)]
    pub operation_grace_secs: u64,
}

/// The response of `GET /auth/me`: the user of the session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Me {
    /// The name of the user.
    pub user: String,
    /// The role of the user.
    pub role: Role,
    /// The permissions of the user, so the client knows what to show.
    pub permissions: Vec<Permission>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_user_name_is_delimited() {
        // Without the separator, "ab" + "c..." and "a" + "bc..." would sign the same bytes.
        assert_ne!(login_message("ab", "cd"), login_message("a", "bcd"));
    }
}
