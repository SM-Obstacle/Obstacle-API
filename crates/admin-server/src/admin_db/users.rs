//! The users and their keys.

use admin_proto::{Role, key::PublicKey, users::is_valid_user_name};
use sea_orm::{
    ActiveValue::Set, ColumnTrait as _, ConnectionTrait, EntityTrait as _, PaginatorTrait as _,
    QueryFilter as _, QueryOrder as _, TransactionTrait,
};

use super::entities::{user, user_key};
use crate::error::{ServerError, ServerResult};

/// A user with the role parsed.
#[derive(Debug, Clone)]
pub struct User {
    /// The ID of the user.
    pub id: u32,
    /// The name of the user.
    pub name: String,
    /// The role of the user.
    pub role: Role,
    /// When the user was created.
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl TryFrom<user::Model> for User {
    type Error = ServerError;

    fn try_from(model: user::Model) -> Result<Self, Self::Error> {
        let role = model
            .role
            .parse()
            .map_err(|e| ServerError::internal(format!("user {}: {e}", model.name)))?;
        Ok(Self {
            id: model.id,
            name: model.name,
            role,
            created_at: model.created_at,
        })
    }
}

/// Returns the user with this name.
pub async fn find_by_name<C: ConnectionTrait>(conn: &C, name: &str) -> ServerResult<Option<User>> {
    user::Entity::find()
        .filter(user::Column::Name.eq(name))
        .one(conn)
        .await?
        .map(User::try_from)
        .transpose()
}

/// Returns the user with this ID.
pub async fn find_by_id<C: ConnectionTrait>(conn: &C, id: u32) -> ServerResult<Option<User>> {
    user::Entity::find_by_id(id)
        .one(conn)
        .await?
        .map(User::try_from)
        .transpose()
}

/// Returns the public keys of the user.
pub async fn keys_of<C: ConnectionTrait>(conn: &C, user_id: u32) -> ServerResult<Vec<PublicKey>> {
    user_key::Entity::find()
        .filter(user_key::Column::UserId.eq(user_id))
        .all(conn)
        .await?
        .into_iter()
        .map(|key| {
            PublicKey::from_base64(&key.public_key).map_err(|e| {
                ServerError::internal(format!("key {} of user {user_id}: {e}", key.id))
            })
        })
        .collect()
}

/// Returns the number of keys of the user.
pub async fn count_keys<C: ConnectionTrait>(conn: &C, user_id: u32) -> ServerResult<u64> {
    Ok(user_key::Entity::find()
        .filter(user_key::Column::UserId.eq(user_id))
        .count(conn)
        .await?)
}

/// Returns every user, by name.
pub async fn list<C: ConnectionTrait>(conn: &C) -> ServerResult<Vec<User>> {
    user::Entity::find()
        .order_by_asc(user::Column::Name)
        .all(conn)
        .await?
        .into_iter()
        .map(User::try_from)
        .collect()
}

async fn ensure_key_is_free<C: ConnectionTrait>(conn: &C, key: &PublicKey) -> ServerResult<()> {
    let taken = user_key::Entity::find()
        .filter(user_key::Column::PublicKey.eq(key.to_base64()))
        .count(conn)
        .await?
        > 0;
    if taken {
        return Err(ServerError::conflict(
            "this public key already belongs to a user",
        ));
    }
    Ok(())
}

/// Adds a public key to a user.
pub async fn add_key<C: ConnectionTrait>(
    conn: &C,
    user_id: u32,
    key: &PublicKey,
) -> ServerResult<()> {
    ensure_key_is_free(conn, key).await?;
    user_key::Entity::insert(user_key::ActiveModel {
        user_id: Set(user_id),
        public_key: Set(key.to_base64()),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    })
    .exec(conn)
    .await?;
    Ok(())
}

/// Creates a user with one public key, in a single transaction.
pub async fn create<C: TransactionTrait>(
    conn: &C,
    name: &str,
    role: Role,
    key: &PublicKey,
) -> ServerResult<User> {
    if !is_valid_user_name(name) {
        return Err(ServerError::bad_request(
            "a user name is 1 to 64 ASCII letters, digits, `-`, `_` or `.`",
        ));
    }

    records_lib::sync::transaction(conn, async |txn| {
        if find_by_name(txn, name).await?.is_some() {
            return Err(ServerError::conflict(format!(
                "the user `{name}` already exists"
            )));
        }

        let model = user::Entity::insert(user::ActiveModel {
            name: Set(name.to_owned()),
            role: Set(role.as_str().to_owned()),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        })
        .exec_with_returning(txn)
        .await?;

        add_key(txn, model.id, key).await?;
        User::try_from(model)
    })
    .await
}

/// Deletes a user, with their keys and sessions. Returns whether the user existed.
pub async fn delete<C: ConnectionTrait>(conn: &C, name: &str) -> ServerResult<bool> {
    let result = user::Entity::delete_many()
        .filter(user::Column::Name.eq(name))
        .exec(conn)
        .await?;
    Ok(result.rows_affected > 0)
}
