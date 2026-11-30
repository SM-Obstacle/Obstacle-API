//! The key files that identify the users.
//!
//! A user is identified by an Ed25519 key pair. The server only knows the public key; the private
//! key stays in a key file, given to the client, which proves it holds the key by signing the
//! challenge of the server (see [`crate::auth`]).

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use ed25519_dalek::{Signature, Signer as _, SigningKey, Verifier as _, VerifyingKey};
use serde::{Deserialize, Serialize};

/// The current version of the key file format.
pub const KEY_FILE_VERSION: u32 = 1;

/// The errors raised when reading a key or a signature.
#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    /// The base64 is invalid.
    #[error("invalid base64: {0}")]
    Base64(#[from] base64::DecodeError),
    /// The decoded bytes don't have the length of a key or a signature.
    #[error("expected {expected} bytes, got {got}")]
    Length {
        /// The expected length.
        expected: usize,
        /// The actual length.
        got: usize,
    },
    /// The bytes aren't a valid public key.
    #[error("invalid public key")]
    InvalidPublicKey,
    /// The key file was written by a newer version.
    #[error("unsupported key file version {0}, expected {KEY_FILE_VERSION}")]
    UnsupportedVersion(u32),
    /// The key file isn't valid JSON.
    #[error("invalid key file: {0}")]
    Json(#[from] serde_json::Error),
}

fn decode_array<const N: usize>(s: &str) -> Result<[u8; N], KeyError> {
    let bytes = B64.decode(s.trim())?;
    let got = bytes.len();
    bytes
        .try_into()
        .map_err(|_| KeyError::Length { expected: N, got })
}

/// A public key, as the server stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicKey(VerifyingKey);

impl PublicKey {
    /// Parses a public key from its base64 form.
    pub fn from_base64(s: &str) -> Result<Self, KeyError> {
        let bytes = decode_array::<32>(s)?;
        VerifyingKey::from_bytes(&bytes)
            .map(Self)
            .map_err(|_| KeyError::InvalidPublicKey)
    }

    /// Returns the base64 form of the key.
    pub fn to_base64(&self) -> String {
        B64.encode(self.0.as_bytes())
    }

    /// Checks that the base64 `signature` is the signature of `message` by this key.
    pub fn verify(&self, message: &[u8], signature: &str) -> Result<bool, KeyError> {
        let signature = Signature::from_bytes(&decode_array::<64>(signature)?);
        Ok(self.0.verify(message, &signature).is_ok())
    }
}

/// A private key, which signs the challenges of the server.
#[derive(Clone)]
pub struct SecretKey(SigningKey);

impl SecretKey {
    /// Generates a new random key.
    pub fn generate() -> Self {
        let seed: [u8; 32] = rand::random();
        Self(SigningKey::from_bytes(&seed))
    }

    /// Parses a private key from its base64 form.
    pub fn from_base64(s: &str) -> Result<Self, KeyError> {
        Ok(Self(SigningKey::from_bytes(&decode_array::<32>(s)?)))
    }

    /// Returns the base64 form of the key.
    pub fn to_base64(&self) -> String {
        B64.encode(self.0.to_bytes())
    }

    /// Returns the public key that goes with this key.
    pub fn public_key(&self) -> PublicKey {
        PublicKey(self.0.verifying_key())
    }

    /// Signs the message, and returns the signature in base64.
    pub fn sign(&self, message: &[u8]) -> String {
        B64.encode(self.0.sign(message).to_bytes())
    }
}

impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretKey")
            .field("public_key", &self.public_key().to_base64())
            .finish_non_exhaustive()
    }
}

/// The content of a key file, given to the client to log in.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyFile {
    /// The version of the format.
    pub version: u32,
    /// The name of the user.
    pub user: String,
    /// The URL of the administration server, so the client knows where to connect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    /// The private key, in base64.
    pub secret_key: String,
}

impl KeyFile {
    /// Builds a key file.
    pub fn new(user: String, server_url: Option<String>, key: &SecretKey) -> Self {
        Self {
            version: KEY_FILE_VERSION,
            user,
            server_url,
            secret_key: key.to_base64(),
        }
    }

    /// Parses the JSON content of a key file.
    pub fn parse(content: &str) -> Result<Self, KeyError> {
        let file: Self = serde_json::from_str(content)?;
        if file.version != KEY_FILE_VERSION {
            return Err(KeyError::UnsupportedVersion(file.version));
        }
        Ok(file)
    }

    /// Returns the JSON content of the key file.
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("a key file always serializes")
    }

    /// Returns the private key of the file.
    pub fn secret_key(&self) -> Result<SecretKey, KeyError> {
        SecretKey::from_base64(&self.secret_key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_verify_with_the_matching_key_only() {
        let key = SecretKey::generate();
        let other = SecretKey::generate();
        let signature = key.sign(b"hello");

        assert!(key.public_key().verify(b"hello", &signature).unwrap());
        assert!(!key.public_key().verify(b"hellO", &signature).unwrap());
        assert!(!other.public_key().verify(b"hello", &signature).unwrap());
    }

    #[test]
    fn keys_round_trip_through_base64() {
        let key = SecretKey::generate();
        let parsed = SecretKey::from_base64(&key.to_base64()).unwrap();
        assert_eq!(parsed.public_key(), key.public_key());

        let public = PublicKey::from_base64(&key.public_key().to_base64()).unwrap();
        assert_eq!(public, key.public_key());

        assert!(matches!(
            PublicKey::from_base64("AAAA"),
            Err(KeyError::Length { expected: 32, .. })
        ));
    }

    #[test]
    fn key_files_round_trip() {
        let key = SecretKey::generate();
        let file = KeyFile::new("alice".into(), Some("https://admin.example".into()), &key);
        let parsed = KeyFile::parse(&file.to_json()).unwrap();
        assert_eq!(parsed.user, "alice");
        assert_eq!(parsed.secret_key().unwrap().public_key(), key.public_key());

        let future = file.to_json().replace("\"version\": 1", "\"version\": 2");
        assert!(matches!(
            KeyFile::parse(&future),
            Err(KeyError::UnsupportedVersion(2))
        ));
    }
}
