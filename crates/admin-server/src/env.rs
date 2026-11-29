//! The configuration of the server, read from the environment.

use records_lib::{DbEnv, LibEnv};

#[cfg(debug_assertions)]
mkenv::make_config! {
    /// The connection to the database of the administration server.
    pub struct AdminDbUrlEnv {
        /// The URL to the database.
        pub admin_db_url: {
            var_name: "ADMIN_DATABASE_URL",
            description: "The URL to the MySQL/MariaDB database of the administration server",
        }
    }
}

#[cfg(not(debug_assertions))]
mkenv::make_config! {
    /// The connection to the database of the administration server.
    pub struct AdminDbUrlEnv {
        /// The path to the file containing the URL to the database.
        pub admin_db_url: {
            var_name: "ADMIN_DATABASE_URL",
            layers: [file_read()],
            description: "The path to the file containing the URL to the MySQL/MariaDB database \
                of the administration server",
        }
    }
}

mkenv::make_config! {
    /// The settings of the server itself.
    pub struct ServerEnv {
        /// The port the server listens on.
        pub port: {
            var_name: "ADMIN_SERVER_PORT",
            layers: [
                parsed_from_str<u16>(),
                or_default_val(|| 3100),
            ],
            description: "The port the administration server listens on",
            default_val_fmt: "3100",
        },

        /// The URL the clients reach the server at.
        pub public_url: {
            var_name: "ADMIN_SERVER_PUBLIC_URL",
            layers: [or_default()],
            description: "The URL the clients reach the administration server at, written in the \
                key files it generates",
            default_val_fmt: "empty",
        },

        /// The time-to-live of a session.
        pub session_ttl: {
            var_name: "ADMIN_SESSION_TTL",
            layers: [
                parsed_from_str<u32>(),
                or_default_val(|| 12 * 3600),
            ],
            description: "The time-to-live of a session on the administration server, in seconds",
            default_val_fmt: "12 hours",
        },

        /// How long the destructive operations wait before they start.
        pub operation_grace: {
            var_name: "ADMIN_OPERATION_GRACE",
            layers: [
                parsed_from_str<u32>(),
                or_default_val(|| 3),
            ],
            description: "How long the destructive operations (importing an MX mappack, removing \
                all the maps of an edition) wait before they start, in seconds, so that their \
                users can still cancel them. 0 disables it",
            default_val_fmt: "3",
        },
    }
}

mkenv::make_config! {
    /// The whole configuration.
    pub struct Env {
        /// The databases of the API.
        pub db_env: { DbEnv },
        /// The settings of the records library.
        pub lib_env: { LibEnv },
        /// The database of the administration server.
        pub admin_db: { AdminDbUrlEnv },
        /// The server.
        pub server: { ServerEnv },
    }
}
