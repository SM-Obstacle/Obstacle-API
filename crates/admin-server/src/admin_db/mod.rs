//! The database of the administration server.
//!
//! It is separate from the database of the API: it holds who may administrate the API, not the
//! API itself. It lives on the same kind of server (MariaDB), in its own schema, and its own
//! migrations run when the server starts.

pub mod entities;
pub mod migration;
pub mod users;
