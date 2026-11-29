#[cfg(auth)]
mod with_auth;
#[cfg(auth)]
use with_auth as imp;

#[cfg(not(auth))]
mod without_auth;
#[cfg(not(auth))]
use without_auth as imp;

/// Checks for a successful authentication for the player with its login and ManiaPlanet token.
///
/// # Arguments
///
/// * `_: AuthHeader`: the authentication headers retrieved from the HTTP request.
/// * `required: Role` the required role to be authorized.
///
/// # Returns
///
/// * If the token is invalid, it returns an `Unauthorized` error
/// * If it is valid, but the player doesn't exist in the database, it returns a `PlayerNotFound` error
/// * If the player hasn't the required role, or is banned, it returns a `Forbidden` error
/// * Otherwise, it returns Ok(())
pub use imp::check_auth_for;

/// Checks the authentication like [`check_auth_for`], with connections taken from the pools and
/// released before it returns.
///
/// The check runs SQL queries while holding a Redis connection, so it runs in a read-only
/// transaction: the SQL connection is taken before the Redis one. A request must never wait for
/// a connection of one pool while it holds one of the other, or under load the pools wait on each
/// other until they time out.
pub async fn check_auth<C: sea_orm::TransactionTrait>(
    conn: &C,
    redis_pool: &records_lib::RedisPool,
    login: &str,
    token: Option<&str>,
    required: super::privilege::Flags,
) -> crate::RecordsResult<u32> {
    use crate::RecordsResultExt as _;

    records_lib::sync::transaction_with_config(
        conn,
        None,
        Some(sea_orm::AccessMode::ReadOnly),
        async |txn| {
            let mut redis_conn = redis_pool.get().await.with_api_err()?;
            check_auth_for(txn, &mut redis_conn, login, token, required).await
        },
    )
    .await
}
