//! The operations: the changes that happen entirely, or not at all.
//!
//! An operation changes the API in two places: its SQL database, and its Redis database. Redis has
//! no transactions to speak of, so an operation never touches the live Redis keys while it runs:
//!
//! 1. **The body** runs in an SQL transaction, and *stages* its Redis changes: the new content of
//!    a key goes to a temporary key, which expires by itself. The body can be cancelled at any
//!    point: the SQL transaction is rolled back, the temporary keys are deleted (or expire), and
//!    nothing was changed. The same happens when the body fails.
//! 2. **The commit** starts once the body succeeded, and can't be cancelled anymore: it runs in
//!    its own task, which finishes even if the client goes away. It backs up the live Redis keys,
//!    swaps the staged keys in, then commits the SQL transaction. If anything fails along the way,
//!    the backups are put back, and the SQL transaction is rolled back.
//!
//! The only state the API can see in between is the new Redis content with the previous SQL
//! content, for the time of the SQL commit; the Redis keys staged here are derived from the SQL
//! content (they are caches), so the API tolerates it.
//!
//! The SQL connection is always taken before the Redis one, and every SQL query of the body goes
//! through the transaction, so an operation never waits on a pool while holding the other.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use actix_web::HttpRequest;
use admin_proto::operation::{
    CancelOutcome, OPERATION_ID_HEADER, OPERATION_ID_MAX_LEN, new_operation_id,
};
use deadpool_redis::redis::{self, AsyncCommands as _};
use records_lib::{Database, RedisConnection, redis_key::cached_key};
use sea_orm::{DatabaseTransaction, TransactionTrait as _};
use tokio_util::sync::CancellationToken;

use crate::{
    auth::Session,
    error::{ServerError, ServerResult},
};

/// How long a staged or backed-up Redis key lives if nobody deletes it, e.g. because the server
/// crashed in the middle of an operation.
const TEMP_KEY_TTL_SECS: i64 = 3600;

#[derive(Debug)]
struct Entry {
    token: CancellationToken,
    committing: bool,
}

type Key = (u32, String);

/// The running operations, so that their users can cancel them.
#[derive(Clone, Default)]
pub struct OperationRegistry {
    running: Arc<Mutex<HashMap<Key, Entry>>>,
}

impl OperationRegistry {
    /// Starts an operation for the session, with the ID found in the headers of the request, or a
    /// random one.
    pub fn start(&self, session: &Session, req: &HttpRequest) -> ServerResult<Operation> {
        let id = match req.headers().get(OPERATION_ID_HEADER) {
            Some(value) => {
                let id = value
                    .to_str()
                    .ok()
                    .filter(|id| (1..=OPERATION_ID_MAX_LEN).contains(&id.len()))
                    .ok_or_else(|| {
                        ServerError::bad_request(format!(
                            "the `{OPERATION_ID_HEADER}` header must be 1 to \
                            {OPERATION_ID_MAX_LEN} visible ASCII characters"
                        ))
                    })?;
                id.to_owned()
            }
            None => new_operation_id(),
        };
        self.start_with_id(session.user.id, id)
    }

    /// Starts an operation with the provided ID.
    pub fn start_with_id(&self, user_id: u32, id: String) -> ServerResult<Operation> {
        let token = CancellationToken::new();
        let key = (user_id, id);
        let mut running = self.running.lock().unwrap();
        if running.contains_key(&key) {
            return Err(ServerError::conflict(format!(
                "an operation with the ID `{}` is already running",
                key.1
            )));
        }
        running.insert(
            key.clone(),
            Entry {
                token: token.clone(),
                committing: false,
            },
        );
        Ok(Operation {
            registry: self.clone(),
            key,
            token,
        })
    }

    /// Cancels the operation of the user with this ID.
    pub fn cancel(&self, user_id: u32, id: &str) -> CancelOutcome {
        let running = self.running.lock().unwrap();
        match running.get(&(user_id, id.to_owned())) {
            None => CancelOutcome::NotFound,
            Some(entry) if entry.committing => CancelOutcome::TooLate,
            Some(entry) => {
                entry.token.cancel();
                CancelOutcome::Cancelled
            }
        }
    }
}

/// A running operation.
///
/// It is unregistered when dropped.
pub struct Operation {
    registry: OperationRegistry,
    key: Key,
    token: CancellationToken,
}

impl Drop for Operation {
    fn drop(&mut self) {
        self.registry.running.lock().unwrap().remove(&self.key);
    }
}

impl Operation {
    /// The ID of the operation.
    pub fn id(&self) -> &str {
        &self.key.1
    }

    /// Runs the future until it finishes or the operation is cancelled.
    ///
    /// This is for the work that changes nothing, done before the body of the operation, like
    /// asking ManiaExchange about the maps.
    pub async fn cancellable<T>(
        &self,
        f: impl Future<Output = ServerResult<T>>,
    ) -> ServerResult<T> {
        tokio::select! {
            biased;
            () = self.token.cancelled() => Err(ServerError::cancelled()),
            result = f => result,
        }
    }

    /// Waits for the delay, unless the operation is cancelled meanwhile.
    ///
    /// The destructive operations wait a little before they start, so that their users can still
    /// change their mind. Nothing is held while waiting: no transaction, no connection.
    pub async fn grace(&self, delay: Duration) -> ServerResult<()> {
        if delay.is_zero() {
            return Ok(());
        }
        self.cancellable(async {
            tokio::time::sleep(delay).await;
            Ok(())
        })
        .await
    }

    /// Marks the operation as committing, unless it was cancelled.
    fn begin_commit(&self) -> ServerResult<()> {
        let mut running = self.registry.running.lock().unwrap();
        // The lock is held: `cancel` sees either a cancelled operation, or a committing one.
        if self.token.is_cancelled() {
            return Err(ServerError::cancelled());
        }
        if let Some(entry) = running.get_mut(&self.key) {
            entry.committing = true;
        }
        Ok(())
    }

    /// Runs the body in a transaction, then commits it, as described in the [module](self).
    pub async fn atomic<T>(
        &self,
        db: &Database,
        body: impl for<'a> AsyncFnOnce(&'a mut Tx) -> ServerResult<T>,
    ) -> ServerResult<T> {
        let mut tx = self.cancellable(Tx::begin(db)).await?;

        let result = self.cancellable(body(&mut tx)).await;
        let result = result.and_then(|value| self.begin_commit().map(|()| value));

        match result {
            Ok(value) => {
                // From here, the operation goes to its end even if the client goes away: dropping
                // the handle of a task doesn't cancel it.
                tokio::spawn(tx.commit())
                    .await
                    .map_err(|e| ServerError::internal(format!("the commit task failed: {e}")))??;
                Ok(value)
            }
            Err(error) => {
                tx.abort().await;
                Err(error)
            }
        }
    }
}

#[derive(Debug)]
struct StagedKey {
    /// The key the API reads.
    live: String,
    /// The temporary key holding its new content, or `None` if the key is deleted.
    temp: Option<String>,
}

fn temp_key() -> String {
    cached_key(format!("admin-op:{}", records_lib::gen_random_str(16))).to_string()
}

/// The transaction of an operation, see the [module](self).
pub struct Tx {
    sql: DatabaseTransaction,
    redis: RedisConnection,
    staged: Vec<StagedKey>,
}

impl Tx {
    async fn begin(db: &Database) -> ServerResult<Self> {
        // The SQL connection first, then the Redis one.
        let sql = db.sql_conn.begin().await?;
        let redis = db.redis_pool.get().await?;
        Ok(Self {
            sql,
            redis,
            staged: Vec::new(),
        })
    }

    /// The SQL transaction: every query of the body goes through it.
    pub fn sql(&self) -> &DatabaseTransaction {
        &self.sql
    }

    /// The Redis connection, to read the live keys.
    ///
    /// Writing to a live key through it would escape the operation: use the `stage_*` methods.
    pub fn redis(&mut self) -> &mut RedisConnection {
        &mut self.redis
    }

    async fn unstage(&mut self, live: &str) -> ServerResult<()> {
        if let Some(pos) = self.staged.iter().position(|k| k.live == live) {
            let staged = self.staged.remove(pos);
            if let Some(temp) = staged.temp {
                let _: () = self.redis.del(temp).await?;
            }
        }
        Ok(())
    }

    /// Stages the replacement of a Redis set by the provided members.
    ///
    /// An empty set doesn't exist in Redis: replacing a set by no member deletes it.
    pub async fn stage_set_replace(
        &mut self,
        live: impl ToString,
        members: &[String],
    ) -> ServerResult<()> {
        let live = live.to_string();
        self.unstage(&live).await?;

        if members.is_empty() {
            self.staged.push(StagedKey { live, temp: None });
            return Ok(());
        }

        let temp = temp_key();
        // The temporary key is recorded before it is written, so that it's deleted even if
        // writing it fails halfway.
        self.staged.push(StagedKey {
            live,
            temp: Some(temp.clone()),
        });
        let _: () = redis::pipe()
            .atomic()
            .sadd(&temp, members)
            .ignore()
            .expire(&temp, TEMP_KEY_TTL_SECS)
            .ignore()
            .query_async(&mut self.redis)
            .await?;
        Ok(())
    }

    /// Stages the deletion of a Redis key.
    pub async fn stage_delete(&mut self, live: impl ToString) -> ServerResult<()> {
        let live = live.to_string();
        self.unstage(&live).await?;
        self.staged.push(StagedKey { live, temp: None });
        Ok(())
    }

    /// Rolls the SQL transaction back, and deletes the staged keys.
    ///
    /// Dropping the transaction does the same, except for the staged keys, which then expire.
    async fn abort(mut self) {
        let temps: Vec<_> = self.staged.iter().filter_map(|k| k.temp.clone()).collect();
        if !temps.is_empty()
            && let Err(e) = self.redis.del::<_, ()>(temps).await
        {
            tracing::warn!("couldn't delete the staged keys, they will expire: {e}");
        }
        if let Err(e) = self.sql.rollback().await {
            tracing::warn!("couldn't roll the transaction back: {e}");
        }
    }

    async fn commit(mut self) -> ServerResult<()> {
        if self.staged.is_empty() {
            self.sql.commit().await?;
            return Ok(());
        }

        let backups: Vec<String> = self.staged.iter().map(|_| temp_key()).collect();

        // 1. Back the live keys up. Nothing visible changes yet.
        let mut pipe = redis::pipe();
        pipe.atomic();
        for (staged, backup) in self.staged.iter().zip(&backups) {
            pipe.cmd("COPY")
                .arg(&staged.live)
                .arg(backup)
                .arg("REPLACE");
        }
        for backup in &backups {
            pipe.expire(backup, TEMP_KEY_TTL_SECS).ignore();
        }
        let existed: Vec<bool> = match pipe.query_async(&mut self.redis).await {
            Ok(existed) => existed,
            Err(e) => {
                self.abort().await;
                return Err(e.into());
            }
        };

        let backed_up = Backups {
            keys: self
                .staged
                .iter()
                .zip(backups)
                .zip(existed)
                .map(|((staged, backup), existed)| (staged.live.clone(), existed.then_some(backup)))
                .collect(),
        };

        // 2. Swap the staged keys in.
        let mut pipe = redis::pipe();
        pipe.atomic();
        for staged in &self.staged {
            match &staged.temp {
                Some(temp) => pipe.rename(temp, &staged.live).ignore(),
                None => pipe.del(&staged.live).ignore(),
            };
        }
        if let Err(e) = pipe.query_async::<()>(&mut self.redis).await {
            tracing::error!("couldn't swap the staged keys in, restoring: {e}");
            backed_up.restore(&mut self.redis).await?;
            self.abort().await;
            return Err(e.into());
        }

        // 3. Commit the SQL transaction.
        if let Err(e) = self.sql.commit().await {
            tracing::error!("couldn't commit the transaction, restoring the Redis keys: {e}");
            backed_up.restore(&mut self.redis).await?;
            return Err(e.into());
        }

        backed_up.discard(&mut self.redis).await;
        Ok(())
    }
}

/// The backups of the live keys an operation replaced.
struct Backups {
    /// The live key, with its backup if it existed.
    keys: Vec<(String, Option<String>)>,
}

impl Backups {
    async fn restore(&self, redis: &mut RedisConnection) -> ServerResult<()> {
        let mut pipe = redis::pipe();
        pipe.atomic();
        for (live, backup) in &self.keys {
            match backup {
                Some(backup) => pipe.rename(backup, live).ignore(),
                None => pipe.del(live).ignore(),
            };
        }
        pipe.query_async::<()>(redis).await.map_err(|e| {
            ServerError::internal(format!(
                "couldn't restore the Redis keys {:?}, they must be rebuilt: {e}",
                self.keys.iter().map(|(live, _)| live).collect::<Vec<_>>()
            ))
        })
    }

    async fn discard(&self, redis: &mut RedisConnection) {
        let backups: Vec<_> = self.keys.iter().filter_map(|(_, b)| b.as_ref()).collect();
        if !backups.is_empty()
            && let Err(e) = redis.del::<_, ()>(backups).await
        {
            tracing::warn!("couldn't delete the backups, they will expire: {e}");
        }
    }
}
