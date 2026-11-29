//! The administration server program.
//!
//! - `admin-server serve` (the default) runs the server.
//! - `admin-server user ...` manages the users from the command line. It is how the first admin
//!   is created, since creating a user through the server requires to be one.

use std::{path::PathBuf, time::Duration};

use actix_web::{App, HttpServer, web};
use admin_proto::{
    Role,
    key::{KeyFile, PublicKey, SecretKey},
};
use admin_server::{AppState, admin_db, auth, env::Env, routes};
use anyhow::Context as _;
use mkenv::prelude::*;
use records_lib::Database;
use sea_orm_migration::MigratorTrait as _;
use tracing::level_filters::LevelFilter;
use tracing_actix_web::TracingLogger;
use tracing_subscriber::EnvFilter;

#[derive(clap::Parser)]
#[command(about = "The administration server of the Obstacle API")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Runs the server (the default).
    Serve,
    /// Manages the users.
    #[command(subcommand)]
    User(UserCommand),
}

#[derive(clap::Subcommand)]
enum UserCommand {
    /// Creates a user.
    ///
    /// Without `--public-key`, a key pair is generated, and the key file to give to the user is
    /// written to `--out`.
    Create {
        /// The name of the user.
        name: String,
        /// The role of the user: admin or organizer.
        #[arg(long, default_value = "organizer")]
        role: Role,
        /// The base64 public key of the user, when they generated their key pair themselves.
        #[arg(long, conflicts_with = "out")]
        public_key: Option<String>,
        /// Where to write the generated key file.
        #[arg(long, required_unless_present = "public_key")]
        out: Option<PathBuf>,
    },
    /// Adds a public key to a user.
    AddKey {
        /// The name of the user.
        name: String,
        /// The base64 public key.
        public_key: String,
    },
    /// Lists the users.
    List,
    /// Deletes a user, with their keys and sessions.
    Delete {
        /// The name of the user.
        name: String,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // The .env file is optional: the environment can also be set by the container runtime.
    if let Err(e) = dotenvy::dotenv()
        && !e.not_found()
    {
        return Err(e.into());
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::builder()
                .with_default_directive(LevelFilter::INFO.into())
                .from_env_lossy(),
        )
        .try_init()
        .map_err(|e| anyhow::anyhow!("unable to init tracing_subscriber: {e}"))?;

    let cli = <Cli as clap::Parser>::parse();

    let env = Env::define();
    env.init();

    let admin_db = sea_orm::Database::connect(env.admin_db.admin_db_url.get())
        .await
        .context("Cannot connect to the administration database")?;
    admin_db::migration::Migrator::up(&admin_db, None)
        .await
        .context("Cannot migrate the administration database")?;

    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => serve(env, admin_db).await,
        Command::User(cmd) => user(&env, &admin_db, cmd).await,
    }
}

async fn serve(env: Env, admin_db: sea_orm::DbConn) -> anyhow::Result<()> {
    records_lib::init_env(env.lib_env);
    let api_db = Database::from_db_url(
        env.db_env.db_url.db_url.get(),
        env.db_env.redis_url.redis_url.get(),
    )
    .await
    .context("Cannot connect to the databases of the API")?;

    let session_ttl = chrono::Duration::seconds(env.server.session_ttl.get().into());
    let mut state = AppState::new(api_db, admin_db, session_ttl);
    state.operation_grace = Duration::from_secs(env.server.operation_grace.get().into());
    let state = web::Data::new(state);

    // The expired sessions are refused anyway: this only keeps the table small.
    let purge_state = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(3600));
        loop {
            interval.tick().await;
            match auth::purge_expired_sessions(&purge_state.admin_db).await {
                Ok(0) => (),
                Ok(n) => tracing::info!("purged {n} expired session(s)"),
                Err(e) => tracing::warn!("couldn't purge the expired sessions: {e}"),
            }
        }
    });

    let port = env.server.port.get();
    tracing::info!("Listening on port {port}");

    HttpServer::new(move || {
        App::new()
            .wrap(TracingLogger::default())
            .app_data(state.clone())
            .configure(routes::configure)
    })
    .bind(("0.0.0.0", port))
    .context("Cannot bind the port")?
    .run()
    .await
    .context("The server failed")
}

async fn user(env: &Env, admin_db: &sea_orm::DbConn, cmd: UserCommand) -> anyhow::Result<()> {
    use admin_db::users;

    match cmd {
        UserCommand::Create {
            name,
            role,
            public_key,
            out,
        } => {
            let (key, secret) = match public_key {
                Some(key) => (PublicKey::from_base64(&key)?, None),
                None => {
                    let secret = SecretKey::generate();
                    (secret.public_key(), Some(secret))
                }
            };
            if let (Some(out), true) = (&out, secret.is_some())
                && out.exists()
            {
                anyhow::bail!("{} already exists, refusing to overwrite it", out.display());
            }

            let user = users::create(admin_db, &name, role, &key)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "Created the user `{}` with the role {}",
                user.name, user.role
            );

            if let (Some(secret), Some(out)) = (secret, out) {
                let public_url = Some(env.server.public_url.get()).filter(|url| !url.is_empty());
                let file = KeyFile::new(user.name, public_url, &secret);
                write_secret_file(&out, &file.to_json())
                    .with_context(|| format!("Cannot write {}", out.display()))?;
                println!(
                    "Wrote the key file to {}: give it to the user, it is their password",
                    out.display()
                );
            }
        }
        UserCommand::AddKey { name, public_key } => {
            let key = PublicKey::from_base64(&public_key)?;
            let user = users::find_by_name(admin_db, &name)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .with_context(|| format!("No user `{name}`"))?;
            users::add_key(admin_db, user.id, &key)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("Added the key to `{name}`");
        }
        UserCommand::List => {
            for user in users::list(admin_db)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
            {
                let keys = users::count_keys(admin_db, user.id)
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                println!(
                    "{}\t{}\t{} key(s)\tcreated {}",
                    user.name, user.role, keys, user.created_at
                );
            }
        }
        UserCommand::Delete { name } => {
            if users::delete(admin_db, &name)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
            {
                println!("Deleted `{name}`");
            } else {
                anyhow::bail!("No user `{name}`");
            }
        }
    }
    Ok(())
}

/// Writes a file only its owner can read.
fn write_secret_file(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    use std::io::Write as _;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)?.write_all(content.as_bytes())
}
