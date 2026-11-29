//! The operations, and how to cancel them.
//!
//! Every route that changes something is an operation: either all of it happens, or none of it.
//! It doesn't happen at all when it fails, or when it is cancelled before it commits.
//!
//! To be able to cancel an operation, the client gives it an ID, in the [`OPERATION_ID_HEADER`]
//! header of the request. While the request runs, `POST /operations/{id}/cancel` cancels it. The
//! request then fails with [`ErrorCode::Cancelled`](crate::ErrorCode::Cancelled), and nothing it
//! did remains.
//!
//! Dropping the connection cancels the operation as well, but the server only notices when it
//! next writes to the connection: the explicit cancellation is the reliable way.
//!
//! An operation that has started to commit can't be cancelled anymore: it commits, or fails and
//! restores the previous state.

use serde::{Deserialize, Serialize};

/// The header carrying the ID of an operation, chosen by the client.
pub const OPERATION_ID_HEADER: &str = "Obstacle-Operation-Id";

/// The maximum length of an operation ID.
pub const OPERATION_ID_MAX_LEN: usize = 64;

/// The response of `POST /operations/{id}/cancel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelOutcome {
    /// The operation is cancelled: nothing it did remains.
    Cancelled,
    /// The operation was already committing, so it couldn't be cancelled anymore.
    TooLate,
    /// No running operation of this user has this ID: it may have finished already.
    NotFound,
}

/// Generates a random operation ID.
pub fn new_operation_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}
